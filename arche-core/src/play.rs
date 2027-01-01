// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

use crate::misc::index_to_coordinate;
use crate::misc::{Piece, PromotePiece};
use std::fmt;

/// A move. Six bytes, which the search is tuned around: a move is copied
/// several times per node, into and out of a move list and the
/// transposition table. Widening it has been measured twice and was slower
/// both times. The table's entry size assertion fails if it grows.
///
/// The fields stay in the crate so that a move handed to the board is one
/// this crate generated.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Play {
    pub(crate) from: u8,
    pub(crate) to: u8,
    pub(crate) capture: Option<Piece>,
    pub(crate) promote: Option<PromotePiece>,

    /// The two moves that displace a second piece, and so cannot be read off
    /// the from and to squares alone: the pawn taken en passant does not
    /// stand on the to square, and a castle moves a rook as well as the king.
    pub(crate) en_passant: bool,
    pub(crate) castle: bool,
}

impl Play {
    /// A move no generator produces: what a sort buffer holds before it is
    /// written and what an empty table slot carries. Never read as a move.
    pub(crate) const NOWHERE: Play = Play {
        from: 0,
        to: 0,
        capture: None,
        promote: None,
        en_passant: false,
        castle: false,
    };

    pub(crate) fn new(
        from: u8,
        to: u8,
        capture: Option<Piece>,
        promote: Option<PromotePiece>,
        en_passant: bool,
        castle: bool,
    ) -> Self {
        Play {
            from,
            to,
            capture,
            promote,
            en_passant,
            castle,
        }
    }
}

/// A move's six bytes, the first lowest.
const fn bytes_of(m: Play) -> u64 {
    const _: () = assert!(size_of::<Play>() == 6);
    const _: () = assert!(align_of::<Play>() == 1);
    // SAFETY: a move is six fields of one byte each (the asserts above), so
    // it has no padding and every byte is initialised
    let b: [u8; 6] = unsafe { core::mem::transmute(m) };
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], 0, 0])
}

/// The bytes of a move that are not its squares.
const KIND: u64 = !(bytes_of(Play {
    from: u8::MAX,
    to: u8::MAX,
    ..Play::NOWHERE
}) ^ bytes_of(Play::NOWHERE))
    & 0xffff_ffff_ffff;
/// Those bytes for a quiet that does not promote or castle.
const PLAIN_QUIET: u64 = bytes_of(Play::NOWHERE);
const _: () = assert!(PLAIN_QUIET & !KIND == 0 && KIND.count_ones() == 32);

impl Play {
    /// Whether the move is a quiet that does not promote, castle or take
    /// en passant: one compare of the four bytes that say what kind of
    /// move it is.
    #[inline(always)]
    pub(crate) fn is_plain_quiet(&self) -> bool {
        let at = (self as *const Play).cast::<u8>();
        // SAFETY: a move is six initialised bytes with no padding (the
        // asserts in `bytes_of`), read here as four and two, unaligned
        let (low, high) = unsafe {
            (
                at.cast::<u32>().read_unaligned(),
                at.add(4).cast::<u16>().read_unaligned(),
            )
        };
        // the first byte lowest, as `bytes_of` lays them
        let bytes = u64::from(u32::from_le(low)) | u64::from(u16::from_le(high)) << 32;
        debug_assert_eq!(bytes, bytes_of(*self));
        let plain = bytes & KIND == PLAIN_QUIET;
        debug_assert_eq!(
            plain,
            self.capture.is_none() && self.promote.is_none() && !self.en_passant && !self.castle
        );
        plain
    }
}

impl fmt::Display for Play {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (from_rank, from_file) = index_to_coordinate(self.from);
        let (to_rank, to_file) = index_to_coordinate(self.to);
        write!(f, "{}{}", from_file, from_rank)?;
        write!(f, "{}{}", to_file, to_rank)?;
        if let Some(promote) = self.promote {
            write!(f, "{}", char::from(promote))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Play;
    use crate::misc::{Piece, PromotePiece};

    // the one compare against the four fields it stands for, on every
    // kind of move and at squares that set every bit of the two bytes it
    // has to pass over
    #[test]
    fn a_plain_quiet_is_told_by_the_bytes_that_are_not_its_squares() {
        let captures = [
            None,
            Some(Piece::Pawn),
            Some(Piece::Queen),
            Some(Piece::King),
        ];
        let promotes = [None, Some(PromotePiece::Knight), Some(PromotePiece::Queen)];
        let mut plain = 0;
        for (from, to) in [(0, 0), (63, 63), (0, 63), (63, 0), (12, 28), (255, 255)] {
            for capture in captures {
                for promote in promotes {
                    for en_passant in [false, true] {
                        for castle in [false, true] {
                            let m = Play::new(from, to, capture, promote, en_passant, castle);
                            let expected =
                                capture.is_none() && promote.is_none() && !en_passant && !castle;
                            assert_eq!(m.is_plain_quiet(), expected, "{m:?}");
                            plain += usize::from(expected);
                        }
                    }
                }
            }
        }
        assert_eq!(plain, 6);
    }
}
