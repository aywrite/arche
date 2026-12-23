// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

use crate::misc::{File, coordinate_to_index};

pub trait BitBoard {
    fn set_bit(&mut self, index: u8);
    fn clear_bit(&mut self, index: u8);
    fn is_bit_set(&self, index: u8) -> bool;

    /// Print the board as a rank and file grid.
    ///
    /// Nothing calls this, `Board::attacked_print` or the `Display` on
    /// `BaseConversions`. They are kept for when a bitboard, an attack map or
    /// the mailbox comes out wrong.
    #[allow(dead_code)]
    fn debug_print(&self);
}

impl BitBoard for u64 {
    #[inline(always)]
    fn set_bit(&mut self, index: u8) {
        debug_assert!(index < 64);
        *self |= 1u64 << index;
    }
    #[inline(always)]
    fn clear_bit(&mut self, index: u8) {
        debug_assert!(index < 64);
        *self &= !(1u64 << index);
    }
    #[inline(always)]
    fn is_bit_set(&self, index: u8) -> bool {
        debug_assert!(index < 64);
        (self & (1u64 << index)) > 0
    }

    fn debug_print(&self) {
        println!("    a b c d e f g h");
        println!("  -----------------");
        // eighth rank first, as a diagram is drawn
        for rank in (1..=8).rev() {
            print!("{} |", rank);
            for file in File::VARIANTS {
                if (self & (1u64 << coordinate_to_index(rank, file))) > 0 {
                    print!(" x");
                } else {
                    print!(" .");
                }
            }
            println!();
        }
    }
}

/// The squares of a bitboard, from the lowest. See [`squares`].
pub(crate) struct Squares(u64);

/// Walk the set squares of `set`, from the lowest to the highest. Each is
/// popped off as it is asked for, and nothing is collected first.
#[inline(always)]
pub(crate) fn squares(set: u64) -> Squares {
    Squares(set)
}

impl Iterator for Squares {
    type Item = u8;

    #[inline(always)]
    fn next(&mut self) -> Option<u8> {
        if self.0 == 0 {
            return None;
        }
        let index = self.0.trailing_zeros() as u8;
        self.0 &= self.0 - 1;
        Some(index)
    }
}

#[cfg(test)]
mod walk {
    use super::squares;

    #[test]
    fn the_squares_come_from_the_lowest_and_each_once() {
        assert_eq!(squares(0).next(), None);
        assert!(squares(u64::MAX).eq(0..64));
        assert!(squares(1 | 1 << 9 | 1 << 63).eq([0, 9, 63]));
    }
}
