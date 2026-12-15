//! Drawing orders, as far as one fill: `OpaqueRect` (MS-RDPEGDI 2.2.2).
//!
//! This client advertises an empty `orderSupport` array and sets
//! `NEGOTIATEORDERSUPPORT`, so no server should send an order at all. The
//! VirtualBox remote display does: among the first updates of a connection is
//! one `OpaqueRect` that paints the whole desktop black, and everything else
//! is an ordinary bitmap update (VirtualBox 7.0, 2026-12-15). Ending the
//! session over that one black rectangle is the wrong trade, so this module
//! reads it.
//!
//! It reads nothing else. A primary order carries no length, so an order this
//! module does not know cannot be skipped, and skipping a secondary order
//! would lose the bitmap a later `MemBlt` draws. Both are
//! [`PduError::Unsupported`], which names the order.
//!
//! [`OrderDecoder`] carries state between updates because the wire format
//! does: a field that has not changed since the last order is left out
//! (MS-RDPEGDI 2.2.2.2.1.1.2).

use crate::io::{Payload, PduError, PduResult, Reader};

/// `controlFlags` of a drawing order (MS-RDPEGDI 2.2.2.2.1).
pub mod control_flags {
    /// `TS_STANDARD`. Alone it is a primary order.
    pub const STANDARD: u8 = 0x01;
    /// `TS_SECONDARY`. With `STANDARD` it is a secondary order, without it an
    /// alternate secondary one.
    pub const SECONDARY: u8 = 0x02;
    /// `TS_BOUNDS`: the order is clipped to a rectangle.
    pub const BOUNDS: u8 = 0x04;
    /// `TS_TYPE_CHANGE`: an `orderType` byte follows.
    pub const TYPE_CHANGE: u8 = 0x08;
    /// `TS_DELTA_COORDINATES`: every coordinate field is one signed byte.
    pub const DELTA_COORDINATES: u8 = 0x10;
    /// `TS_ZERO_BOUNDS_DELTAS`: the bounds are the previous ones and are not
    /// on the wire.
    pub const ZERO_BOUNDS_DELTAS: u8 = 0x20;
    /// `TS_ZERO_FIELD_BYTE_BIT0` and `TS_ZERO_FIELD_BYTE_BIT1`: how many
    /// `fieldFlags` bytes were zero and left out.
    pub const ZERO_FIELD_BYTES: u8 = 0xc0;
}

/// `orderType` values (MS-RDPEGDI 2.2.2.2.1.1.2).
pub mod order_type {
    /// `TS_ENC_PATBLT_ORDER`, which is also the type in force before the
    /// first `TS_TYPE_CHANGE`.
    pub const PATBLT: u8 = 0x01;
    /// `TS_ENC_OPAQUERECT_ORDER`.
    pub const OPAQUE_RECT: u8 = 0x0a;
}

/// The bounds field's own flag byte (MS-RDPEGDI 2.2.2.2.1.1.1.1). The low
/// four bits say which edges are absolute, the high four which are deltas.
const BOUND_DELTA_SHIFT: u8 = 4;

/// An orders update, with the header both paths carry taken off.
///
/// The two paths disagree about that header. The slow path has two pad bytes
/// on each side of `numberOrders` (MS-RDPEGDI 2.2.2.1), the fast path has
/// `numberOrders` alone (2.2.2.2), so the dispatchers read it and this type
/// holds what they agree on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrdersUpdate<'a> {
    /// `numberOrders`.
    pub count: u16,
    /// `orderData`, undecoded: reading it needs the state of every order
    /// before it, which is [`OrderDecoder`]'s.
    pub data: Payload<'a>,
}

impl OrdersUpdate<'_> {
    /// The structure's name in the specification.
    pub const NAME: &'static str = "TS_UPDATE_ORDERS";
}

/// A clipping rectangle, inclusive on every edge (MS-RDPEGDI 2.2.2.2.1.1.1.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrderBounds {
    /// Left edge.
    pub left: i16,
    /// Top edge.
    pub top: i16,
    /// Right edge, inclusive.
    pub right: i16,
    /// Bottom edge, inclusive.
    pub bottom: i16,
}

/// An `OpaqueRect` order, every field resolved against the one before it
/// (MS-RDPEGDI 2.2.2.2.1.1.2.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpaqueRect {
    /// `nLeftRect`.
    pub left: i16,
    /// `nTopRect`.
    pub top: i16,
    /// `nWidth`.
    pub width: i16,
    /// `nHeight`.
    pub height: i16,
    /// The three colour bytes in wire order. What they mean depends on the
    /// session's colour depth: red, green and blue at 24 and 32 bits per
    /// pixel, a little endian pixel at 15 and 16, a palette index at 8.
    pub color: [u8; 3],
    /// The clip, when the order has one.
    pub bounds: Option<OrderBounds>,
}

/// The primary order state a session carries between updates
/// (MS-RDPEGDI 3.2.1.1).
#[derive(Debug, Clone)]
pub struct OrderDecoder {
    order_type: u8,
    bounds: OrderBounds,
    opaque_rect: OpaqueRect,
}

impl Default for OrderDecoder {
    fn default() -> Self {
        Self {
            order_type: order_type::PATBLT,
            bounds: OrderBounds::default(),
            opaque_rect: OpaqueRect::default(),
        }
    }
}

impl OrderDecoder {
    /// The name errors from this type carry.
    pub const NAME: &'static str = "PRIMARY_DRAWING_ORDER";

    /// The state a new share starts from.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hand every order of `update` to `fill`, in wire order.
    ///
    /// A callback and not a `Vec`, because two bytes are enough for an order
    /// that repeats the last one and the caller is the one who knows how much
    /// painting is too much.
    ///
    /// # Errors
    ///
    /// [`PduError::Unsupported`] for any order but `OpaqueRect`, and whatever
    /// a short or overlong body produces.
    pub fn decode<E: From<PduError>>(
        &mut self,
        update: &OrdersUpdate<'_>,
        mut fill: impl FnMut(OpaqueRect) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut r = Reader::new(update.data.as_slice());
        for _ in 0..update.count {
            let rect = self.order(&mut r)?;
            fill(rect)?;
        }
        r.expect_empty(OrdersUpdate::NAME)?;
        Ok(())
    }

    /// One order (MS-RDPEGDI 2.2.2.2.1.1.2).
    fn order(&mut self, r: &mut Reader<'_>) -> PduResult<OpaqueRect> {
        let at = r.offset();
        let control = r.u8(Self::NAME)?;
        if control & (control_flags::STANDARD | control_flags::SECONDARY) != control_flags::STANDARD
        {
            return Err(PduError::Unsupported {
                context: Self::NAME,
                kind: "controlFlags",
                value: u64::from(control),
                offset: at,
            });
        }
        if control & control_flags::TYPE_CHANGE != 0 {
            self.order_type = r.u8(Self::NAME)?;
        }
        if self.order_type != order_type::OPAQUE_RECT {
            return Err(PduError::Unsupported {
                context: Self::NAME,
                kind: "orderType",
                value: u64::from(self.order_type),
                offset: at,
            });
        }

        // Seven fields fit one `fieldFlags` byte, so any count of omitted
        // zero bytes means that one.
        let fields = if control & control_flags::ZERO_FIELD_BYTES != 0 {
            0
        } else {
            r.u8(Self::NAME)?
        };
        let clipped = control & control_flags::BOUNDS != 0;
        if clipped && control & control_flags::ZERO_BOUNDS_DELTAS == 0 {
            self.read_bounds(r)?;
        }

        let delta = control & control_flags::DELTA_COORDINATES != 0;
        let rect = &mut self.opaque_rect;
        let coordinates = [
            &mut rect.left,
            &mut rect.top,
            &mut rect.width,
            &mut rect.height,
        ];
        for (bit, field) in coordinates.into_iter().enumerate() {
            if fields & (1 << bit) != 0 {
                read_coordinate(r, delta, field)?;
            }
        }
        for (bit, byte) in rect.color.iter_mut().enumerate() {
            if fields & (0x10 << bit) != 0 {
                *byte = r.u8(Self::NAME)?;
            }
        }
        rect.bounds = clipped.then_some(self.bounds);
        Ok(*rect)
    }

    /// The bounds field (MS-RDPEGDI 2.2.2.2.1.1.1.1).
    fn read_bounds(&mut self, r: &mut Reader<'_>) -> PduResult<()> {
        let flags = r.u8(Self::NAME)?;
        let b = &mut self.bounds;
        for (bit, edge) in [&mut b.left, &mut b.top, &mut b.right, &mut b.bottom]
            .into_iter()
            .enumerate()
        {
            if flags & (1 << bit) != 0 {
                read_coordinate(r, false, edge)?;
            } else if flags & (1 << bit << BOUND_DELTA_SHIFT) != 0 {
                read_coordinate(r, true, edge)?;
            }
        }
        Ok(())
    }
}

/// One coordinate: two absolute bytes, or one signed byte added to the last
/// value (MS-RDPEGDI 2.2.2.2.1.1.1.1). The sum wraps, as a sixteen bit field
/// does, because a hostile server picks both halves of it.
fn read_coordinate(r: &mut Reader<'_>, delta: bool, value: &mut i16) -> PduResult<()> {
    *value = if delta {
        value.wrapping_add(i16::from(r.i8(OrderDecoder::NAME)?))
    } else {
        r.i16(OrderDecoder::NAME)?
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

    use super::*;

    fn decode(decoder: &mut OrderDecoder, count: u16, data: &[u8]) -> PduResult<Vec<OpaqueRect>> {
        let mut out = Vec::new();
        decoder.decode(
            &OrdersUpdate {
                count,
                data: Payload::new(data),
            },
            |rect| {
                out.push(rect);
                Ok::<(), PduError>(())
            },
        )?;
        Ok(out)
    }

    /// `orderData` of the first update VirtualBox 7.0 sends for a 1024 by 768
    /// desktop, captured 2026-12-15.
    const VRDE: [u8; 12] = [
        0x0d, 0x0a, 0x0c, 0x0c, 0xff, 0x03, 0xff, 0x02, 0x00, 0x04, 0x00, 0x03,
    ];

    #[test]
    fn the_virtualbox_clear_is_a_black_fill_of_the_whole_desktop() {
        let got = decode(&mut OrderDecoder::new(), 1, &VRDE).unwrap();
        assert_eq!(
            got,
            [OpaqueRect {
                left: 0,
                top: 0,
                width: 1024,
                height: 768,
                color: [0, 0, 0],
                bounds: Some(OrderBounds {
                    left: 0,
                    top: 0,
                    right: 1023,
                    bottom: 767,
                }),
            }]
        );
    }

    /// The second order has no type, no field flags and no bounds on the
    /// wire, and the third moves by deltas. Both lean on the first.
    #[test]
    fn a_field_left_out_keeps_its_last_value() {
        let first = [
            0x09, 0x0a, 0x7f, 10, 0, 20, 0, 30, 0, 40, 0, 0x11, 0x22, 0x33,
        ];
        let mut data = first.to_vec();
        data.push(0x41); // STANDARD, one zero fieldFlags byte left out
                         // STANDARD, BOUNDS and DELTA_COORDINATES, only `nLeftRect` present.
                         // The bounds have the right edge absolute and the bottom one a delta.
        data.extend_from_slice(&[0x15, 0x01, 0x84, 0x32, 0x00, 0xfe, 0xfb]);
        let got = decode(&mut OrderDecoder::new(), 3, &data).unwrap();
        let base = OpaqueRect {
            left: 10,
            top: 20,
            width: 30,
            height: 40,
            color: [0x11, 0x22, 0x33],
            bounds: None,
        };
        assert_eq!(got[0], base);
        assert_eq!(got[1], base);
        assert_eq!(
            got[2],
            OpaqueRect {
                left: 5,
                bounds: Some(OrderBounds {
                    left: 0,
                    top: 0,
                    right: 50,
                    bottom: -2,
                }),
                ..base
            }
        );
    }

    /// The state outlives the update it came from.
    #[test]
    fn a_later_update_repeats_the_last_order() {
        let mut decoder = OrderDecoder::new();
        let first = decode(&mut decoder, 1, &VRDE).unwrap();
        // STANDARD, BOUNDS, ZERO_BOUNDS_DELTAS, one zero field byte.
        let second = decode(&mut decoder, 1, &[0x65]).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn any_other_order_is_refused_by_name() {
        // A DstBlt, the type in force before any change, a secondary order and
        // an alternate secondary one.
        for (data, want) in [
            (&[0x09u8, 0x00, 0x1f][..], "orderType"),
            (&[0x01, 0x00], "orderType"),
            (&[0x03, 0x00], "controlFlags"),
            (&[0x02, 0x00], "controlFlags"),
        ] {
            match decode(&mut OrderDecoder::new(), 1, data) {
                Err(PduError::Unsupported { kind, .. }) => assert_eq!(kind, want),
                other => panic!("expected a refusal of {data:02x?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_body_that_does_not_match_its_count_is_an_error() {
        for cut in 0..VRDE.len() {
            assert!(decode(&mut OrderDecoder::new(), 1, &VRDE[..cut]).is_err());
        }
        let mut long = VRDE.to_vec();
        long.push(0);
        assert!(decode(&mut OrderDecoder::new(), 1, &long).is_err());
        assert!(decode(&mut OrderDecoder::new(), 0, &VRDE).is_err());
    }
}
