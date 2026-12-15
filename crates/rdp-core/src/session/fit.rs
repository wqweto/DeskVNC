//! Finding the size of a guest that does not take the size we ask for.
//!
//! VirtualBox's remote display (VRDE) answers every connection with the
//! desktop size the client asked for and passes that size on to the guest as a
//! wish. A guest whose display driver grants it ends up at that size. One
//! without a working driver, or still in its firmware, keeps its own, and
//! nothing on the wire says so: VRDE centres the guest on the desktop we asked
//! for, black around it, and cuts off what does not fit (issue #148).
//!
//! What gives it away is how VRDE paints. Whenever a client connects or the
//! guest changes mode, it fills the whole desktop with one drawing order and
//! then sends every tile of the guest. The box around those tiles is the guest
//! on each axis where the desktop is the larger of the two, and says nothing
//! on an axis it covers from edge to edge.
//!
//! So a session that is not sure goes through up to three connections:
//!
//! 1. [`Sizing::Ask`] for the size the profile wants, and give the guest
//!    [`SETTLE`] to take it.
//! 2. [`Sizing::Measure`] at a size no guest can be larger than. It is also
//!    more than the video memory of any guest holds, so a driver that works
//!    refuses it and stays where it is. The user does not see this one.
//! 3. [`Sizing::Exact`], at the size that was measured.
//!
//! A server that never fills the desktop with a drawing order, which is every
//! other one, never starts any of this.

use std::time::Duration;

use remote_core::Rect;
use tokio::time::Instant;

/// How long a guest gets to take a size, from VRDE's last clear of the
/// desktop. A Windows guest needs 20 to 150 ms.
const SETTLE: Duration = Duration::from_millis(800);

/// The same once [`MAX_QUICK_REFITS`] is used up, for a guest that keeps
/// changing modes, as one that is booting does. Not shorter than the
/// supervisor's `STABLE_UPTIME`, which is what keeps it from counting these
/// connections as a redirection loop.
const SETTLE_SLOWLY: Duration = Duration::from_secs(6);

/// How many connections in a row may follow each other after [`SETTLE`].
const MAX_QUICK_REFITS: u32 = 6;

/// How long a connection has to last to start that count again.
const CALM: Duration = Duration::from_secs(5);

/// A measurement is over when nothing has grown the box for this long.
const MEASURE_QUIET: Duration = Duration::from_millis(80);

/// And when this has passed without an answer.
const MEASURE_LIMIT: Duration = Duration::from_millis(1500);

/// The desktop [`Sizing::Measure`] asks for: at 16 bits per pixel twice the
/// 256 MB of video memory VirtualBox can give a guest.
pub const MEASURE_DESKTOP: (u16, u16) = (16384, 16384);

/// The size a connection asks for, and why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sizing {
    /// What the profile, the window or the user wants.
    #[default]
    Ask,
    /// [`MEASURE_DESKTOP`], to read the guest's size off it.
    Measure,
    /// The size the guest was measured at.
    Exact(u16, u16),
}

/// What one connection leaves the next about the guest's size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FitState {
    /// What the next connection is for.
    pub sizing: Sizing,
    /// A measurement did not give an answer, so another would not either.
    pub unmeasurable: bool,
    /// Connections made for the sake of the size since the last calm one.
    pub refits: u32,
}

impl FitState {
    /// True for a connection the user should not notice, because it continues
    /// the one before it.
    #[must_use]
    pub const fn is_refit(&self) -> bool {
        self.refits > 0
    }
}

/// What the tiles say about one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Axis {
    /// Painted from edge to edge: the guest is this size or larger.
    Covered,
    /// Centred with black on both sides: the guest is exactly this size.
    Exact(u16),
    /// Neither, so not all of it has been painted yet.
    Partial,
}

impl Axis {
    fn read(start: u16, end: u16, desktop: u16) -> Self {
        let after = desktop.saturating_sub(end);
        if start == 0 && after == 0 {
            Self::Covered
        } else if end > start && start.abs_diff(after) <= 1 {
            Self::Exact(end - start)
        } else {
            Self::Partial
        }
    }
}

/// Watches one connection's painting for the size of the guest.
#[derive(Debug)]
pub struct Fit {
    state: FitState,
    desktop: (u16, u16),
    connected: Instant,
    /// The box around the tiles since the last clear, or `None` before the
    /// first clear, which is for good on any server but VRDE.
    painted: Option<Rect>,
    /// How many times the desktop was cleared. One comes with the connection,
    /// and each one after it is the guest changing mode.
    clears: u32,
    /// When to look at what was painted.
    due: Option<Instant>,
}

impl Fit {
    /// A connection just made for `state`, with the desktop the server named.
    #[must_use]
    pub fn new(state: FitState, desktop: (u16, u16)) -> Self {
        let connected = Instant::now();
        Self {
            state,
            desktop,
            connected,
            painted: None,
            clears: 0,
            due: matches!(state.sizing, Sizing::Measure).then(|| connected + MEASURE_LIMIT),
        }
    }

    /// What the connection was made for.
    #[must_use]
    pub const fn state(&self) -> FitState {
        self.state
    }

    /// True while the connection is only there to measure, and nothing it
    /// paints is for the user.
    #[must_use]
    pub const fn measuring(&self) -> bool {
        matches!(self.state.sizing, Sizing::Measure)
    }

    /// When [`Self::decide`] wants to be called, if ever.
    #[must_use]
    pub const fn due(&self) -> Option<Instant> {
        self.due
    }

    /// The server filled `rect` with a drawing order.
    pub fn filled(&mut self, rect: Rect) {
        if (rect.x, rect.y) != (0, 0) || (rect.width, rect.height) != self.desktop {
            self.painted(rect);
            return;
        }
        self.painted = Some(Rect::new(0, 0, 0, 0));
        self.clears = self.clears.saturating_add(1);
        if !self.measuring() {
            let settle = if self.quick_refits() < MAX_QUICK_REFITS {
                SETTLE
            } else {
                SETTLE_SLOWLY
            };
            self.due = Some(Instant::now() + settle);
        }
    }

    /// The server sent a bitmap for `rect`.
    pub fn painted(&mut self, rect: Rect) {
        let Some(before) = self.painted else {
            return;
        };
        let after = if before.is_empty() {
            rect
        } else {
            before.union(&rect)
        };
        if after == before {
            return;
        }
        self.painted = Some(after);
        if self.measuring() && self.measured().is_some() {
            let limit = self.connected + MEASURE_LIMIT;
            self.due = Some(limit.min(Instant::now() + MEASURE_QUIET));
        }
    }

    /// What the next connection should be for, or `None` to stay on this one.
    ///
    /// Called when [`Self::due`] has passed, and clears it.
    pub fn decide(&mut self) -> Option<FitState> {
        self.due = None;
        let (across, down) = self.axes();
        let mut unmeasurable = self.state.unmeasurable;
        let sizing = match (self.state.sizing, across, down) {
            (Sizing::Measure, Axis::Exact(w), Axis::Exact(h)) => Sizing::Exact(w, h),
            (Sizing::Measure, ..) => {
                unmeasurable = true;
                Sizing::Ask
            }
            // At the size it was measured at and still there.
            (Sizing::Exact(..), Axis::Covered, Axis::Covered) if self.clears < 2 => return None,
            // The guest changed mode, and may be one that grants sizes now:
            // its driver has loaded, or it has left the firmware.
            (Sizing::Exact(..), ..) => Sizing::Ask,
            // It changed mode while we watched and fills the desktop, which
            // is a guest that did as it was asked.
            (Sizing::Ask, Axis::Covered, Axis::Covered) if self.clears > 1 => return None,
            (Sizing::Ask, Axis::Exact(w), Axis::Exact(h)) => Sizing::Exact(w, h),
            // Covered on an axis without having changed: it was this size
            // already, or it is larger and we are looking at a part of it.
            (Sizing::Ask, ..) if !unmeasurable => Sizing::Measure,
            (Sizing::Ask, ..) => return None,
        };
        Some(FitState {
            sizing,
            unmeasurable,
            refits: self.quick_refits().saturating_add(1),
        })
    }

    fn quick_refits(&self) -> u32 {
        if self.connected.elapsed() >= CALM {
            0
        } else {
            self.state.refits
        }
    }

    fn axes(&self) -> (Axis, Axis) {
        let r = self.painted.unwrap_or(Rect::new(0, 0, 0, 0));
        (
            Axis::read(r.x, r.x.saturating_add(r.width), self.desktop.0),
            Axis::read(r.y, r.y.saturating_add(r.height), self.desktop.1),
        )
    }

    fn measured(&self) -> Option<(u16, u16)> {
        match self.axes() {
            (Axis::Exact(w), Axis::Exact(h)) => Some((w, h)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(sizing: Sizing) -> FitState {
        FitState {
            sizing,
            unmeasurable: false,
            refits: 1,
        }
    }

    /// A connection VRDE has painted a `guest` on, centred and cut off the way
    /// it does it, `clears` times.
    fn painted(state: FitState, desktop: (u16, u16), guest: (u16, u16), clears: u32) -> Fit {
        let mut fit = Fit::new(state, desktop);
        for _ in 0..clears {
            fit.filled(Rect::new(0, 0, desktop.0, desktop.1));
            let at =
                |desktop: u16, guest: u16| (desktop.saturating_sub(guest) / 2, guest.min(desktop));
            let ((x, w), (y, h)) = (at(desktop.0, guest.0), at(desktop.1, guest.1));
            fit.painted(Rect::new(x, y, w.min(128), h.min(83)));
            fit.painted(Rect::new(x, y, w, h));
        }
        fit
    }

    fn next(fit: &mut Fit) -> Option<Sizing> {
        fit.decide().map(|s| s.sizing)
    }

    #[tokio::test]
    async fn a_server_that_does_not_clear_the_desktop_is_left_alone() {
        let mut fit = Fit::new(FitState::default(), (1024, 768));
        fit.painted(Rect::new(100, 100, 50, 50));
        assert_eq!(fit.due(), None);
        fit.filled(Rect::new(0, 0, 1024, 700));
        assert_eq!(fit.due(), None, "only a fill of the whole desktop counts");
    }

    /// The report: a 1487 by 696 window, a guest stuck at 1024 by 768. The
    /// width shows and the height does not.
    #[tokio::test]
    async fn a_guest_cut_off_on_one_axis_is_measured_and_then_shown_whole() {
        let mut ask = painted(FitState::default(), (1487, 696), (1024, 768), 1);
        assert!(ask.due().is_some());
        let measure = ask.decide().expect("the height is not known");
        assert_eq!(measure.sizing, Sizing::Measure);
        assert!(measure.is_refit());

        let mut fit = painted(measure, MEASURE_DESKTOP, (1024, 768), 1);
        assert!(fit.measuring());
        let exact = fit.decide().expect("measured");
        assert_eq!(exact.sizing, Sizing::Exact(1024, 768));

        assert_eq!(
            next(&mut painted(exact, (1024, 768), (1024, 768), 1)),
            None,
            "and there it stays"
        );
    }

    #[tokio::test]
    async fn a_guest_smaller_on_both_axes_needs_no_measuring() {
        let mut fit = painted(FitState::default(), (1601, 901), (720, 400), 1);
        assert_eq!(next(&mut fit), Some(Sizing::Exact(720, 400)));
    }

    /// A guest larger than the window on both axes covers it just as one that
    /// took the size does.
    #[tokio::test]
    async fn a_guest_that_covers_the_desktop_without_changing_is_measured() {
        let mut fit = painted(FitState::default(), (1000, 700), (1920, 1080), 1);
        assert_eq!(next(&mut fit), Some(Sizing::Measure));
        let mut fit = painted(state(Sizing::Measure), MEASURE_DESKTOP, (1920, 1080), 1);
        assert_eq!(next(&mut fit), Some(Sizing::Exact(1920, 1080)));
    }

    #[tokio::test]
    async fn a_guest_that_takes_the_size_is_left_alone() {
        let mut fit = painted(FitState::default(), (1487, 696), (1024, 768), 1);
        fit.filled(Rect::new(0, 0, 1487, 696));
        fit.painted(Rect::new(0, 0, 1487, 696));
        assert_eq!(next(&mut fit), None);
        assert_eq!(fit.due(), None);
    }

    /// It may have been a driver that loaded, so the window's size is worth
    /// another try.
    #[tokio::test]
    async fn a_guest_that_changes_mode_later_is_asked_again() {
        let mut fit = painted(state(Sizing::Exact(720, 400)), (720, 400), (1024, 768), 2);
        assert_eq!(next(&mut fit), Some(Sizing::Ask));
    }

    /// A guest that took even the measuring size, or painted nothing. Without
    /// the mark the next connection would measure again, for ever.
    #[tokio::test]
    async fn a_measurement_without_an_answer_is_not_repeated() {
        let mut fit = Fit::new(state(Sizing::Measure), MEASURE_DESKTOP);
        assert!(fit.due().is_some(), "it must end even if nothing arrives");
        let after = fit.decide().expect("back to the size that was wanted");
        assert_eq!(after.sizing, Sizing::Ask);
        assert!(after.unmeasurable);
        assert_eq!(
            next(&mut painted(after, (1000, 700), (1920, 1080), 1)),
            None
        );
    }

    #[tokio::test]
    async fn half_a_picture_is_not_a_measurement() {
        let mut fit = Fit::new(state(Sizing::Measure), MEASURE_DESKTOP);
        fit.filled(Rect::new(0, 0, MEASURE_DESKTOP.0, MEASURE_DESKTOP.1));
        let limit = fit.due();
        fit.painted(Rect::new(7680, 7808, 1024, 83));
        assert_eq!(fit.due(), limit, "only the width is known");
        fit.painted(Rect::new(7680, 8493, 1024, 83));
        assert!(fit.due() < limit, "now both are");
    }

    /// A guest that keeps changing modes is followed, and slowly.
    #[tokio::test(start_paused = true)]
    async fn a_restless_guest_is_given_longer() {
        let wait = |refits| {
            let state = FitState {
                refits,
                ..FitState::default()
            };
            let fit = painted(state, (1487, 696), (1024, 768), 1);
            fit.due().expect("cleared") - Instant::now()
        };
        assert_eq!(wait(0), SETTLE);
        assert_eq!(wait(MAX_QUICK_REFITS), SETTLE_SLOWLY);

        let restless = FitState {
            refits: MAX_QUICK_REFITS,
            ..FitState::default()
        };
        let mut fit = Fit::new(restless, (1487, 696));
        tokio::time::advance(CALM).await;
        fit.filled(Rect::new(0, 0, 1487, 696));
        assert_eq!(fit.due(), Some(Instant::now() + SETTLE));
        assert_eq!(fit.decide().map(|s| s.refits), Some(1));
    }
}
