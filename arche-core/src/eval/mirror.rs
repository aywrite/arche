// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! The pair term and the whole evaluation read against the file mirror.
//!
//! With no castling right left, a position and its left to right mirror are
//! the same chess, so an evaluation that scores them apart is wrong about one
//! of them. Nothing in a fitted table makes the two agree. This reads how far
//! apart they are over every suite position with no right left, and by which
//! pairs of pieces.

use super::{eval, factors, pieces_of, suite_fens};
use crate::board::Board;
use crate::misc::{Color, Piece};
use crate::tune::pairs_of;
use std::fmt::Write;

/// The file mirror of a fen that has no castling right.
fn mirrored(fen: &str) -> String {
    let mut fields: Vec<String> = fen.split(' ').map(str::to_string).collect();
    assert_eq!(fields[2], "-", "{fen} has a castling right");
    let ranks: Vec<String> = fields[0]
        .split('/')
        .map(|rank| rank.chars().rev().collect())
        .collect();
    fields[0] = ranks.join("/");
    if let [file, rank] = *fields[3].as_bytes() {
        fields[3] = format!("{}{}", (b'a' + b'h' - file) as char, rank as char);
    }
    fields.join(" ")
}

/// Every suite position with no castling right, beside its mirror.
fn suite_pairs() -> Vec<(Board, Board)> {
    suite_fens()
        .iter()
        .filter(|fen| fen.split(' ').nth(2) == Some("-"))
        .map(|fen| {
            let mirror = mirrored(fen);
            (
                Board::from_fen(fen).unwrap(),
                Board::from_fen(&mirror).unwrap(),
            )
        })
        .collect()
}

/// The pair term, white relative.
fn term(board: &Board) -> i32 {
    factors::Machine::of(pieces_of(board)).score()
}

/// The evaluation, white relative like the term.
fn whole(board: &Board) -> i32 {
    let score = i32::from(eval(board));
    match board.active_color {
        Color::White => score,
        Color::Black => -score,
    }
}

/// What the pairs `keep` takes come to, in centipawns and not truncated, so
/// that the families sum to the term.
fn family(board: &Board, keep: impl Fn(Piece, Piece) -> bool) -> f64 {
    pairs_of(board, keep) as f64 / factors::DIVISOR as f64
}

/// One line of the report: a reading of each position beside the same
/// reading of its mirror.
///
/// `share` is the antisymmetric part's share of the variance: a reading is
/// half its sum with its mirror's plus half its difference from it, and the
/// share is what the second half holds of the two halves' variances.
fn line(name: &str, pairs: &[(Board, Board)], read: impl Fn(&Board) -> f64) -> String {
    let read: Vec<(f64, f64)> = pairs.iter().map(|(a, b)| (read(a), read(b))).collect();
    let count = read.len() as f64;
    let mean =
        |of: &dyn Fn(f64, f64) -> f64| read.iter().map(|&(a, b)| of(a, b)).sum::<f64>() / count;
    let (first, second) = (mean(&|a, _| a), mean(&|_, b| b));
    let covariance = mean(&|a, b| (a - first) * (b - second));
    let variances = (
        mean(&|a, _| (a - first) * (a - first)),
        mean(&|_, b| (b - second) * (b - second)),
    );
    let correlation = covariance / (variances.0 * variances.1).sqrt();
    let share = 0.5 - covariance / (variances.0 + variances.1);
    let opposite = read.iter().filter(|&&(a, b)| a * b < 0.0).count();
    let apart = read.iter().filter(|&&(a, b)| a != b).count();
    let difference = mean(&|a, b| (a - b).abs());
    let largest = read
        .iter()
        .fold(0.0_f64, |most, &(a, b)| most.max((a - b).abs()));
    format!(
        "{name:<18} {correlation:>6.3} {share:>6.3} {opposite:>8} {apart:>6} {difference:>6.1} {largest:>6.1}"
    )
}

fn report() -> String {
    let pairs = suite_pairs();
    let pawns = |a, b| a == Piece::Pawn && b == Piece::Pawn;
    let king = |a, b| a == Piece::King || b == Piece::King;
    let king_pawn = |a, b| king(a, b) && (a == Piece::Pawn || b == Piece::Pawn);
    let mut out = format!("mirror positions {}\n", pairs.len());
    writeln!(
        out,
        "{:<18} {:>6} {:>6} {:>8} {:>6} {:>6} {:>6}",
        "reading", "corr", "share", "opposite", "apart", "mean", "most"
    )
    .unwrap();
    let mut add = |line: String| writeln!(out, "{line}").unwrap();
    add(line("evaluation", &pairs, |b| f64::from(whole(b))));
    add(line("without the term", &pairs, |b| {
        // drawn material scores a zero the term has no part in
        if b.drawn_by_material() {
            0.0
        } else {
            f64::from(whole(b) - term(b))
        }
    }));
    add(line("pair term", &pairs, |b| f64::from(term(b))));
    add(line("pawn with pawn", &pairs, |b| family(b, pawns)));
    add(line("king with pawn", &pairs, |b| family(b, king_pawn)));
    add(line("the rest", &pairs, |b| {
        family(b, |x, y| !pawns(x, y) && !king_pawn(x, y))
    }));
    add(line("kings left out", &pairs, |b| {
        family(b, |x, y| !king(x, y))
    }));
    out
}

/// The reading itself, pinned like the bench so that a table which moves it
/// says so in its own diff.
#[test]
#[cfg_attr(
    feature = "machine-test",
    ignore = "pins readings of the shipped factor table, which the test rank replaces"
)]
fn the_file_mirror_readings_have_not_moved() {
    let report = report();
    println!("{report}");
    assert_eq!(
        report.lines().collect::<Vec<_>>(),
        [
            "mirror positions 1705",
            "reading              corr  share opposite  apart   mean   most",
            "evaluation          0.999  0.001       31    980    4.3   29.0",
            "without the term    0.998  0.001       26    980    4.3   29.0",
            "pair term           1.000  0.000        0      0    0.0    0.0",
            "pawn with pawn      1.000  0.000        0      0    0.0    0.0",
            "king with pawn      1.000  0.000        0      0    0.0    0.0",
            "the rest            1.000  0.000        0      0    0.0    0.0",
            "kings left out      1.000  0.000        0      0    0.0    0.0",
        ]
    );
}

/// What the fitted table scores a position, before the divide: twice its pairs
/// from white's side less twice them from black's.
fn fitted(board: &Board) -> i64 {
    let pieces: Vec<_> = pieces_of(board).collect();
    let mut total = 0;
    for (perspective, sign) in [(Color::White, 1), (Color::Black, -1)] {
        let row = |&(index, piece, color): &(u8, Piece, Color)| {
            &factors::FITTED[factors::feature(perspective, index, piece, color)]
        };
        for (at, one) in pieces.iter().enumerate() {
            for other in &pieces[at + 1..] {
                let pair = row(one).iter().zip(row(other));
                total += sign
                    * 2
                    * pair
                        .map(|(&a, &b)| i64::from(a) * i64::from(b))
                        .sum::<i64>();
            }
        }
    }
    total
}

/// The averaged term is the mean of what the fitted table scores a position
/// and its mirror, exactly but for the one truncation, on whichever table the
/// build fitted.
#[test]
fn the_averaged_term_is_the_mean_of_the_two_fitted_scores() {
    if !factors::AVERAGED || factors::TIED {
        return;
    }
    let mut apart = 0;
    for (board, mirror) in suite_pairs() {
        let (own, other) = (fitted(&board), fitted(&mirror));
        apart += usize::from(own != other);
        let mean = (own + other) / (4 * factors::Q * factors::Q);
        assert_eq!(i64::from(term(&board)), mean, "{board}");
        assert_eq!(term(&board), term(&mirror), "{board}");
    }
    assert!(apart > 1_000, "the fitted table read {apart} apart");
}

/// A tied row is within the rounding of the mean of the two fitted rows, and a
/// position and its mirror score the same on it.
#[test]
fn a_tied_row_is_the_mean_of_the_two_fitted_rows() {
    if !factors::TIED {
        return;
    }
    for piece in Piece::PIECES {
        for side in [Color::White, Color::Black] {
            for square in 0..64 {
                let own = factors::feature(Color::White, square, piece, side);
                let other = factors::feature(Color::White, square ^ 7, piece, side);
                let fitted = factors::FITTED[own].iter().zip(&factors::FITTED[other]);
                for (&tied, (&a, &b)) in factors::row(own).iter().zip(fitted) {
                    let twice = i32::from(a) + i32::from(b);
                    let off = 2 * i32::from(tied) - twice;
                    assert_eq!(off.abs(), twice & 1, "{a} and {b} tied at {tied}");
                    assert!(off == 0 || tied % 2 == 0, "{a} and {b} tied at {tied}");
                }
                assert_eq!(factors::row(own), factors::row(other));
            }
        }
    }
    for (board, mirror) in suite_pairs() {
        assert_eq!(term(&board), term(&mirror), "{board}");
    }
}

/// Worked by hand, since a mirror that kept the position would read every
/// evaluation as symmetric.
#[test]
fn a_file_mirror_swaps_the_wings_and_the_en_passant_file() {
    assert_eq!(
        mirrored("6k1/1p6/8/2pP4/8/8/P7/R5K1 w - c6 0 2"),
        "1k6/6p1/8/4Pp2/8/8/7P/1K5R w - f6 0 2"
    );
}
