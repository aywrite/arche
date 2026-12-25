// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrew Wright

//! A small neural net, added to the rest of the evaluation as a correction.
//!
//! One hidden layer of [`WIDTH`] lanes, kept for each side of the board. The
//! inputs are the pair term's features ([`feature`]): a piece of one colour
//! on one square, seen from one side. A lane is its bias and the weights of
//! the pieces standing, so a move adds and subtracts a few rows, and the leaf
//! reads
//!
//! ```text
//!   v = lane held to 0..255
//!   total = output bias + sum over both sides' lanes of v × v × weight
//!   answer = total × 160 / (255 × 255 × 64)
//! ```
//!
//! in centipawns for the side to move, whose lanes come first. Input weights
//! are stored × 255 and output weights × 64.
//!
//! The weights are fitted on the engine's own games, on the evaluation plus
//! the answer, so a change to another term leaves them fitted to something
//! else. [`FILE`] is written by the trainer, little endian and with no header:
//! the input weights by feature, the biases, the output weights by row and
//! side and then an `i32` output bias a row.

use super::factors::{FEATURES, feature};
use crate::misc::{Color, Piece};

/// Lanes a side.
pub(crate) const WIDTH: usize = 64;

/// Rows of output weights. With eight, the count of pieces picks one.
const ROWS: usize = 8;

static FILE: &[u8; 2 * WIDTH * (FEATURES + 1 + 2 * ROWS) + 4 * ROWS] = include_bytes!("net.bin");

/// What an input weight, an output weight and a centipawn are stored times.
const INPUT_ONE: i64 = 255;
const OUTPUT_ONE: i64 = 64;
const SCALE: i64 = 160;

/// The furthest the net moves a score, which is as far as the scores it was
/// fitted on went.
const MOST: i64 = 2000;

/// The most pieces a legal position stands, which is what bounds a lane.
const MOST_PIECES: i64 = 32;

const fn i16_at(index: usize) -> i16 {
    i16::from_le_bytes([FILE[2 * index], FILE[2 * index + 1]])
}

const fn input(feature: usize, lane: usize) -> i16 {
    i16_at(feature * WIDTH + lane)
}

const BIASES: [i16; WIDTH] = {
    let mut out = [0; WIDTH];
    let mut lane = 0;
    while lane < WIDTH {
        out[lane] = input(FEATURES, lane);
        lane += 1;
    }
    out
};

/// By row, then the side to move's lanes and the other side's.
static OUTPUTS: [[[i16; WIDTH]; 2]; ROWS] = {
    let mut out = [[[0; WIDTH]; 2]; ROWS];
    let mut at = 0;
    while at < ROWS * 2 * WIDTH {
        out[at / (2 * WIDTH)][at / WIDTH % 2][at % WIDTH] = i16_at((FEATURES + 1) * WIDTH + at);
        at += 1;
    }
    out
};

static OUTPUT_BIASES: [i32; ROWS] = {
    let mut out = [0; ROWS];
    let mut row = 0;
    while row < ROWS {
        let at = 2 * (FEATURES + 1 + 2 * ROWS) * WIDTH + 4 * row;
        out[row] = i32::from_le_bytes([FILE[at], FILE[at + 1], FILE[at + 2], FILE[at + 3]]);
        row += 1;
    }
    out
};

/// Whether no legal position can overflow the arithmetic: a lane fits i16
/// with [`MOST_PIECES`] of its largest weight standing, `v × weight` fits
/// i16, and the total fits i32 with every lane full.
const fn in_range() -> bool {
    let mut lane = 0;
    while lane < WIDTH {
        let mut largest = 0;
        let mut feature = 0;
        while feature < FEATURES {
            let magnitude = (input(feature, lane) as i64).abs();
            if magnitude > largest {
                largest = magnitude;
            }
            feature += 1;
        }
        if (BIASES[lane] as i64).abs() + MOST_PIECES * largest > i16::MAX as i64 {
            return false;
        }
        lane += 1;
    }
    let mut row = 0;
    while row < ROWS {
        let mut most = (OUTPUT_BIASES[row] as i64).abs();
        let mut at = 0;
        while at < 2 * WIDTH {
            let weight = (OUTPUTS[row][at / WIDTH][at % WIDTH] as i64).abs();
            if weight * INPUT_ONE > i16::MAX as i64 {
                return false;
            }
            most += weight * INPUT_ONE * INPUT_ONE;
            at += 1;
        }
        if most > i32::MAX as i64 {
            return false;
        }
        row += 1;
    }
    true
}

const _: () = assert!(in_range(), "a legal position could overflow the net");

/// The input weights of one piece on one square, as black sees it and as
/// white does, for `eval::Row`.
pub(crate) const fn weights(square: u8, piece: Piece, color: Color) -> [[i16; WIDTH]; 2] {
    let mut out = [[0; WIDTH]; 2];
    let (black, white) = (
        feature(Color::Black, square, piece, color),
        feature(Color::White, square, piece, color),
    );
    let mut lane = 0;
    while lane < WIDTH {
        out[Color::Black as usize][lane] = input(black, lane);
        out[Color::White as usize][lane] = input(white, lane);
        lane += 1;
    }
    out
}

/// The hidden layer before it is clipped, for each side of the board, by
/// `Color`.
///
/// The lanes wrap rather than check, for the reason `factors::Machine` gives.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct Net([[i16; WIDTH]; 2]);

impl Net {
    pub(crate) const EMPTY: Self = Self([BIASES; 2]);

    /// A piece counted on to or off of a square, from the piece's one row.
    #[inline(always)]
    pub(crate) fn count<const SET: bool>(&mut self, row: &super::Row) {
        for (lanes, weights) in self.0.iter_mut().zip(&row.net) {
            for (lane, &weight) in lanes.iter_mut().zip(weights) {
                *lane = if SET {
                    lane.wrapping_add(weight)
                } else {
                    lane.wrapping_sub(weight)
                };
            }
        }
    }

    /// A piece moving between two squares, from the two squares' rows.
    #[inline(always)]
    pub(crate) fn relocate(&mut self, left: &super::Row, arrived: &super::Row) {
        for ((lanes, left), arrived) in self.0.iter_mut().zip(&left.net).zip(&arrived.net) {
            for ((lane, &off), &on) in lanes.iter_mut().zip(left).zip(arrived) {
                *lane = lane.wrapping_add(on.wrapping_sub(off));
            }
        }
    }

    /// The state the pieces deserve, read from the file rather than through
    /// `count`, for `Accumulator::recomputed`.
    pub(crate) fn of(pieces: impl Iterator<Item = (u8, Piece, Color)>) -> Self {
        let mut out = Self::EMPTY;
        for (square, piece, color) in pieces {
            for side in [Color::Black, Color::White] {
                let feature = feature(side, square, piece, color);
                for (index, lane) in out.0[side as usize].iter_mut().enumerate() {
                    *lane = lane.wrapping_add(input(feature, index));
                }
            }
        }
        out
    }

    /// The answer in centipawns from `side`'s point of view, on a board of
    /// `pieces` pieces.
    #[inline(always)]
    pub(crate) fn score(&self, side: Color, pieces: u32) -> i32 {
        let row = row_for(pieces);
        let ours = &self.0[side as usize];
        let theirs = &self.0[1 - side as usize];
        let mut total = OUTPUT_BIASES[row];
        for (lanes, weights) in [ours, theirs].into_iter().zip(&OUTPUTS[row]) {
            for (&lane, &weight) in lanes.iter().zip(weights) {
                let v = lane.clamp(0, INPUT_ONE as i16);
                // sixteen bits hold `v × weight` (see `in_range`), which is
                // what lets the compiler multiply and add in pairs
                total = total.wrapping_add(i32::from(v.wrapping_mul(weight)) * i32::from(v));
            }
        }
        let answer = i64::from(total) * SCALE / (INPUT_ONE * INPUT_ONE * OUTPUT_ONE);
        answer.clamp(-MOST, MOST) as i32
    }
}

#[inline(always)]
fn row_for(pieces: u32) -> usize {
    if ROWS == 1 {
        return 0;
    }
    (pieces.saturating_sub(2) / 4).min(ROWS as u32 - 1) as usize
}

#[cfg(test)]
mod answers {
    use super::{FEATURES, INPUT_ONE, Net, OUTPUT_BIASES, OUTPUTS, feature, input, row_for};
    use crate::board::Board;
    use crate::eval::{pieces_of, suite_fens};
    use crate::misc::Color;
    use pretty_assertions::assert_eq;
    use std::collections::HashSet;

    /// The definition at the head of the file in i64, with no state kept.
    fn stated(board: &Board, side: Color) -> i64 {
        let row = row_for(board.occupied().count_ones());
        let mut total = i64::from(OUTPUT_BIASES[row]);
        for (half, seen_from) in [side, !side].into_iter().enumerate() {
            for (lane, &weight) in OUTPUTS[row][half].iter().enumerate() {
                let standing: i64 = pieces_of(board)
                    .map(|(square, piece, color)| feature(seen_from, square, piece, color))
                    .map(|feature| i64::from(input(feature, lane)))
                    .sum();
                let v = (standing + i64::from(input(FEATURES, lane))).clamp(0, INPUT_ONE);
                total += v * v * i64::from(weight);
            }
        }
        (total * 160 / (255 * 255 * 64)).clamp(-2000, 2000)
    }

    #[test]
    fn the_leaf_answers_what_the_definition_does() {
        let mut seen = HashSet::new();
        for fen in suite_fens() {
            let board = Board::from_fen(&fen).unwrap();
            let net = Net::of(pieces_of(&board));
            for side in [Color::Black, Color::White] {
                let answer = net.score(side, board.occupied().count_ones());
                assert_eq!(i64::from(answer), stated(&board, side), "{}", fen);
                seen.insert(answer);
            }
        }
        assert!(seen.len() > 100, "the net gave {} answers", seen.len());
    }

    /// The trainer computes the net in integers too, in python, and wrote its
    /// answers to every position of the three suites beside the weights. This
    /// is what holds the two statements of the net together.
    #[test]
    fn the_engine_answers_what_the_trainer_did() {
        let mut fens: Vec<String> = Vec::new();
        fens.extend(crate::bench::positions().into_iter().map(|p| p.fen));
        fens.extend(crate::tactics::positions().into_iter().map(|p| p.fen));
        fens.extend(crate::strategy::positions().into_iter().map(|p| p.fen));
        let theirs: Vec<i32> = include_str!("net_answers.txt")
            .lines()
            .map(|line| line.parse().unwrap())
            .collect();
        assert_eq!(theirs.len(), fens.len());
        for (fen, theirs) in fens.iter().zip(theirs) {
            let board = Board::from_fen(fen).unwrap();
            let ours =
                Net::of(pieces_of(&board)).score(board.active_color, board.occupied().count_ones());
            assert_eq!(ours, theirs, "{}", fen);
        }
    }
}
