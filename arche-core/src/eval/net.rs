// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrew Wright

//! A small neural net, added to material and the piece square tables.
//!
//! One hidden layer of [`WIDTH`] lanes, kept for each side of the board. An
//! input is a piece of one colour on one square, seen from one side
//! ([`feature`]). A side whose own king is on files e to h sees the board
//! mirrored left to right, so its king is always on a to d and one set of
//! weights serves both wings. A lane is its bias and the weights of the pieces
//! standing, so a move adds and subtracts a few rows, and only a king that
//! crosses the middle has its side counted again. The leaf reads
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
//! The weights are fitted on the engine's own games, on material and the
//! tables plus the answer, so a change to either leaves them fitted to
//! something else. [`FILE`] is written by the trainer, little endian and with
//! no header: the input weights by feature, the biases, the output weights by
//! row and side and then an `i32` output bias a row.

use crate::bitboard::squares;
use crate::misc::{Color, Piece};

/// A piece of a colour on a square.
pub(crate) type Standing = (u8, Piece, Color);

/// Own and other side, six pieces, sixty four squares.
const FEATURES: usize = 2 * 6 * 64;

/// Lanes a side.
const WIDTH: usize = 128;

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

/// A static on a cache line, for weights read 32 bytes at a time.
#[repr(align(64))]
struct Aligned<T>(T);

/// By feature. Aligned as the outputs are, since a make adds these straight
/// from memory.
static INPUTS: Aligned<[[i16; WIDTH]; FEATURES]> = {
    let mut out = [[0; WIDTH]; FEATURES];
    let mut at = 0;
    while at < FEATURES * WIDTH {
        out[at / WIDTH][at % WIDTH] = i16_at(at);
        at += 1;
    }
    Aligned(out)
};

/// By row, then the side to move's lanes and the other side's. Aligned
/// because the compiler loads a 32 byte register in two halves from an
/// address it cannot tell is on a 32 byte boundary.
static OUTPUTS: Aligned<[[[i16; WIDTH]; 2]; ROWS]> = {
    let mut out = [[[0; WIDTH]; 2]; ROWS];
    let mut at = 0;
    while at < ROWS * 2 * WIDTH {
        out[at / (2 * WIDTH)][at / WIDTH % 2][at % WIDTH] = i16_at((FEATURES + 1) * WIDTH + at);
        at += 1;
    }
    Aligned(out)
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
            let weight = (OUTPUTS.0[row][at / WIDTH][at % WIDTH] as i64).abs();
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

/// Whether a king on this square has its side's board mirrored: files e to h.
#[inline(always)]
fn mirrored(king: u8) -> bool {
    king & 4 != 0
}

/// Whether a king's step crosses the middle, so that its side sees every
/// piece on another square than before.
#[inline(always)]
pub(crate) fn crosses_middle(from: u8, to: u8) -> bool {
    mirrored(from) != mirrored(to)
}

/// The feature a piece sets, seen from `perspective`, whose own king is on
/// `king`: `(0 if own else 384) + piece × 64 + square`, the square flipped by
/// rank for black and by file for a king on files e to h.
#[inline(always)]
fn feature(perspective: Color, king: u8, index: u8, piece: Piece, color: Color) -> usize {
    let by_rank = match perspective {
        Color::White => 0,
        Color::Black => 56,
    };
    let by_file = if mirrored(king) { 7 } else { 0 };
    let square = ((index ^ by_rank ^ by_file) & 63) as usize;
    let side = if color as usize == perspective as usize {
        0
    } else {
        384
    };
    side + piece as usize * 64 + square
}

/// The hidden layer before it is clipped, for each side of the board, by
/// `Color`.
///
/// The lanes wrap rather than check: a position with more pieces than a
/// legal one can stand (a fen can state one) scores wrongly rather than
/// panicking in a debug build.
///
/// Aligned to a cache line, so a position holds the lanes on eight lines of
/// their own. A make writes them from its parent's and copies the rest of
/// the position (`Board::copy_slot`), and no load of the leaf's crosses a
/// line.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(align(64))]
pub(crate) struct Net([[i16; WIDTH]; 2]);

impl Net {
    pub(crate) const EMPTY: Self = Self([BIASES; 2]);

    /// One side's lanes counted from everything that stands: `pieces` by
    /// `Piece` and `colors` by `Color`. For a parse, and for a king that has
    /// crossed the middle.
    #[inline(always)]
    pub(crate) fn recount(&mut self, side: Color, king: u8, pieces: &[u64; 6], colors: [u64; 2]) {
        let mut lanes = BIASES;
        for color in [Color::Black, Color::White] {
            for piece in Piece::PIECES {
                for square in squares(pieces[piece as usize] & colors[color as usize]) {
                    let weights = &INPUTS.0[feature(side, king, square, piece, color)];
                    for (lane, &weight) in lanes.iter_mut().zip(weights) {
                        *lane = lane.wrapping_add(weight);
                    }
                }
            }
        }
        self.0[side as usize] = lanes;
    }

    /// The lanes after a move, written from `parent`, the lanes before it:
    /// what `arrived` on its square is counted on and what `left` its square
    /// is counted off. A promotion is a pawn that left and a queen that
    /// arrived, and a castle is two of each. `kings` is where they stand
    /// after it, by `Color`. For the side of a king that crossed the middle
    /// the answer is wrong, and the make recounts it.
    ///
    /// This writes every lane and reads none of its own, which is what lets
    /// a make leave the lanes out of its copy. The adds wrap, so the order
    /// they are taken in does not change the sum.
    #[inline(always)]
    pub(crate) fn step<const ARRIVED: usize, const LEFT: usize>(
        &mut self,
        parent: &Self,
        kings: [u8; 2],
        arrived: [Standing; ARRIVED],
        left: [Standing; LEFT],
    ) {
        for side in [Color::Black, Color::White] {
            let weights = |(square, piece, color): Standing| {
                &INPUTS.0[feature(side, kings[side as usize], square, piece, color)]
            };
            let (arrived, left) = (arrived.map(weights), left.map(weights));
            let (lanes, before) = (&mut self.0[side as usize], &parent.0[side as usize]);
            for at in 0..WIDTH {
                let mut lane = before[at];
                for weights in arrived {
                    lane = lane.wrapping_add(weights[at]);
                }
                for weights in left {
                    lane = lane.wrapping_sub(weights[at]);
                }
                lanes[at] = lane;
            }
        }
    }

    /// The state the pieces deserve, read from the file rather than through
    /// `INPUTS`, for `Position::debug_assert_state_in_step`.
    pub(crate) fn of(kings: [u8; 2], pieces: impl Iterator<Item = Standing>) -> Self {
        let mut out = Self::EMPTY;
        for (square, piece, color) in pieces {
            for side in [Color::Black, Color::White] {
                let feature = feature(side, kings[side as usize], square, piece, color);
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
        let total = i64::from(self.total(side, row));
        let answer = total * SCALE / (INPUT_ONE * INPUT_ONE * OUTPUT_ONE);
        answer.clamp(-MOST, MOST) as i32
    }

    /// The leaf's sum. The build plays on processors without AVX2, so the
    /// wider registers are asked for as it runs.
    #[inline(always)]
    fn total(&self, side: Color, row: usize) -> i32 {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has been asked for the one feature the
            // function needs
            return unsafe { self.total_avx2(side, row) };
        }
        self.total_plain(side, row)
    }

    #[inline(always)]
    fn total_plain(&self, side: Color, row: usize) -> i32 {
        let ours = &self.0[side as usize];
        let theirs = &self.0[1 - side as usize];
        let mut total = OUTPUT_BIASES[row];
        for (lanes, weights) in [ours, theirs].into_iter().zip(&OUTPUTS.0[row]) {
            for (&lane, &weight) in lanes.iter().zip(weights) {
                let v = lane.clamp(0, INPUT_ONE as i16);
                // sixteen bits hold `v × weight` (see `in_range`), which is
                // what lets the compiler multiply and add in pairs
                total = total.wrapping_add(i32::from(v.wrapping_mul(weight)) * i32::from(v));
            }
        }
        total
    }

    /// `total_plain` sixteen lanes at a time.
    ///
    /// # Safety
    ///
    /// The processor has to have AVX2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn total_avx2(&self, side: Color, row: usize) -> i32 {
        use std::arch::x86_64::*;
        const { assert!(WIDTH % 16 == 0, "a lane would be left out") };
        let ours = &self.0[side as usize];
        let theirs = &self.0[1 - side as usize];
        // SAFETY: the caller answers for the feature. Each load reads the 32
        // bytes of a chunk of sixteen i16 and asks for no alignment
        unsafe {
            let (zero, one) = (_mm256_setzero_si256(), _mm256_set1_epi16(INPUT_ONE as i16));
            let mut total = zero;
            for (lanes, weights) in [ours, theirs].into_iter().zip(&OUTPUTS.0[row]) {
                for (lanes, weights) in lanes.chunks_exact(16).zip(weights.chunks_exact(16)) {
                    let lane = _mm256_loadu_si256(lanes.as_ptr().cast());
                    let weight = _mm256_loadu_si256(weights.as_ptr().cast());
                    let v = _mm256_min_epi16(_mm256_max_epi16(lane, zero), one);
                    let pairs = _mm256_madd_epi16(_mm256_mullo_epi16(v, weight), v);
                    total = _mm256_add_epi32(total, pairs);
                }
            }
            let four = _mm_add_epi32(
                _mm256_castsi256_si128(total),
                _mm256_extracti128_si256::<1>(total),
            );
            let two = _mm_add_epi32(four, _mm_shuffle_epi32::<0b01_00_11_10>(four));
            let sum = _mm_add_epi32(two, _mm_shuffle_epi32::<0b10_11_00_01>(two));
            OUTPUT_BIASES[row].wrapping_add(_mm_cvtsi128_si32(sum))
        }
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
    use super::{FEATURES, INPUT_ONE, OUTPUT_BIASES, OUTPUTS, feature, input, row_for};
    use crate::board::Board;
    use crate::eval::{pieces_of, recomputed_net, suite_fens};
    use crate::misc::{Color, Piece};
    use pretty_assertions::assert_eq;
    use std::collections::HashSet;

    /// The definition at the head of the file in i64, with no state kept.
    fn stated(board: &Board, side: Color) -> i64 {
        let row = row_for(board.occupied().count_ones());
        let mut total = i64::from(OUTPUT_BIASES[row]);
        for (half, seen_from) in [side, !side].into_iter().enumerate() {
            let king = board.king_index(seen_from);
            for (lane, &weight) in OUTPUTS.0[row][half].iter().enumerate() {
                let standing: i64 = pieces_of(board)
                    .map(|(square, piece, color)| feature(seen_from, king, square, piece, color))
                    .map(|feature| i64::from(input(feature, lane)))
                    .sum();
                let v = (standing + i64::from(input(FEATURES, lane))).clamp(0, INPUT_ONE);
                total += v * v * i64::from(weight);
            }
        }
        (total * 160 / (255 * 255 * 64)).clamp(-2000, 2000)
    }

    /// Four queens against a bare king. The suites stay well inside the
    /// limit on what the net may add, and this reaches it.
    const PAST_THE_LIMIT: &str = "5Q2/8/2k5/7Q/1Q6/7K/8/4Q3 w - - 0 1";

    #[test]
    fn the_leaf_answers_what_the_definition_does() {
        let mut seen = HashSet::new();
        for fen in suite_fens().into_iter().chain([PAST_THE_LIMIT.to_string()]) {
            let board = Board::from_fen(&fen).unwrap();
            let net = recomputed_net(&board);
            for side in [Color::Black, Color::White] {
                let answer = net.score(side, board.occupied().count_ones());
                assert_eq!(i64::from(answer), stated(&board, side), "{}", fen);
                seen.insert(answer);
            }
        }
        assert!(seen.len() > 100, "the net gave {} answers", seen.len());
        assert!(seen.contains(&2000), "no answer reached the limit");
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
                recomputed_net(&board).score(board.active_color, board.occupied().count_ones());
            assert_eq!(ours, theirs, "{}", fen);
        }
    }

    /// Worked by hand from the definition the net was fitted against,
    /// since every path in the engine reads this one function and would agree
    /// with each other about a wrong index.
    #[test]
    fn a_feature_is_the_side_the_piece_and_the_square_seen_from_a_perspective() {
        use Color::{Black, White};
        // a1 is 0, e1 is 4, a8 is 56 and e8 is 60. The kings are on a1 and
        // a8 first, so neither side's board is mirrored
        assert_eq!(feature(Black, 56, 56, Piece::King, Black), 5 * 64);
        assert_eq!(feature(White, 0, 56, Piece::King, Black), 384 + 5 * 64 + 56);
        assert_eq!(feature(White, 0, 0, Piece::King, White), 5 * 64);
        assert_eq!(feature(Black, 56, 0, Piece::King, White), 384 + 5 * 64 + 56);
        // a white pawn on a2 from each side
        assert_eq!(feature(White, 0, 8, Piece::Pawn, White), 8);
        assert_eq!(feature(Black, 56, 8, Piece::Pawn, White), 384 + 48);
        // and from kings on e1 and e8, which see it on the h file
        assert_eq!(feature(White, 4, 8, Piece::Pawn, White), 15);
        assert_eq!(feature(Black, 60, 8, Piece::Pawn, White), 384 + 55);
        assert_eq!(feature(White, 4, 4, Piece::King, White), 5 * 64 + 3);
        assert_eq!(feature(Black, 60, 60, Piece::King, Black), 5 * 64 + 3);
    }

    /// The middle is between files d and e on every rank.
    #[test]
    fn a_board_is_mirrored_for_a_king_on_files_e_to_h() {
        for king in 0..64 {
            assert_eq!(super::mirrored(king), king % 8 >= 4, "{}", king);
        }
        assert!(super::crosses_middle(3, 4) && super::crosses_middle(4, 2));
        assert!(!super::crosses_middle(4, 6) && !super::crosses_middle(3, 11));
    }
}

/// Each form of the leaf's sum against the definition, called by name. The
/// engine takes the form the processor allows, so a test that goes through
/// `total` runs one of them and says nothing about the other. The lanes are
/// made up, since a legal position reaches few of the values one can hold.
#[cfg(test)]
mod leaf_forms {
    use super::{INPUT_ONE, Net, OUTPUT_BIASES, OUTPUTS, WIDTH};
    use crate::misc::Color;
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    /// Either side of both ends of the clip, and the ends of the type.
    const EDGES: [i16; 8] = [i16::MIN, -1, 0, 1, 254, 255, 256, i16::MAX];

    /// Holds one form to the sum at the head of the file, in i64, for both
    /// sides and every row.
    fn check(form: fn(&Net, Color, usize) -> i32, lanes: [[i16; WIDTH]; 2]) {
        let net = Net(lanes);
        for side in [Color::Black, Color::White] {
            let halves = [&lanes[side as usize], &lanes[!side as usize]];
            for (row, (&bias, weights)) in OUTPUT_BIASES.iter().zip(&OUTPUTS.0).enumerate() {
                let mut stated = i64::from(bias);
                for (lanes, weights) in halves.into_iter().zip(weights) {
                    for (&lane, &weight) in lanes.iter().zip(weights) {
                        let v = i64::from(lane).clamp(0, INPUT_ONE);
                        stated += v * v * i64::from(weight);
                    }
                }
                let answer = i64::from(form(&net, side, row));
                assert_eq!(answer, stated, "{:?} to move, row {}", side, row);
            }
        }
    }

    /// The inputs worth naming: each lane alone at each edge, so a lane left
    /// out or read against another's weight shows, and for each row the
    /// lanes that carry the sum furthest either way.
    fn check_the_edges(form: fn(&Net, Color, usize) -> i32) {
        // Miri takes seconds a net, and reads the same memory for each lane
        let lanes_alone = if cfg!(miri) { 1 } else { WIDTH };
        for half in 0..2 {
            for lane in 0..lanes_alone {
                for edge in EDGES {
                    let mut lanes = [[0; WIDTH]; 2];
                    lanes[half][lane] = edge;
                    check(form, lanes);
                }
            }
        }
        for weights in &OUTPUTS.0 {
            for sign in [-1, 1] {
                check(
                    form,
                    weights.map(|half| {
                        half.map(|weight| {
                            if weight * sign > 0 {
                                i16::MAX
                            } else {
                                i16::MIN
                            }
                        })
                    }),
                );
            }
        }
    }

    /// Any lanes at all, half of them drawn from about the clip, which a
    /// draw from the whole of i16 nearly always falls outside.
    fn any_lanes() -> impl Strategy<Value = [[i16; WIDTH]; 2]> {
        let lane = prop_oneof![
            2 => -64i16..320,
            1 => any::<i16>(),
            1 => prop::sample::select(EDGES.to_vec()),
        ];
        prop::collection::vec(lane, 2 * WIDTH)
            .prop_map(|lanes| [0, WIDTH].map(|from| std::array::from_fn(|at| lanes[from + at])))
    }

    #[test]
    fn the_plain_leaf_sums_what_the_definition_does() {
        check_the_edges(Net::total_plain);
        proptest!(|(lanes in any_lanes())| check(Net::total_plain, lanes));
    }

    /// Fails on a processor without AVX2 rather than passing having run
    /// nothing. The engine plays there, so the message says how to leave
    /// this one test out.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_avx2_leaf_sums_what_the_definition_does() {
        assert!(
            std::arch::is_x86_feature_detected!("avx2"),
            "this processor has no AVX2, so the AVX2 leaf is not tested here; \
             `-- --skip the_avx2_leaf` runs the rest"
        );
        // SAFETY: the processor has just been asked
        let form = |net: &Net, side, row| unsafe { net.total_avx2(side, row) };
        check_the_edges(form);
        proptest!(|(lanes in any_lanes())| check(form, lanes));
    }
}
