// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! What each side's pawns stand as, and what that is worth.
//!
//! A pawn that moves changes which of the pawns behind and beside it are
//! passed, isolated or doubled, so there is nothing here for
//! `Accumulator::count` to add and take away a pawn at a time. Only a pawn
//! move changes it at all, which is what the memo in [`super::Caches`] is
//! built on.

use super::weigh;
use crate::bitboard::squares;
#[cfg(test)]
use crate::board::Board;
use crate::board::Position;
use crate::misc::Color;
use crate::psqt::pack;

/// How many ranks the passed pawn count is split over: a pawn's relative
/// second through its relative seventh. A table by rank rather than one
/// weight times the rank, because what a passer is worth is convex in how far
/// it has come and a ramp cannot say so.
const PASSED_RANKS: usize = 6;

/// How many counts the pawn structure is measured in, in the order
/// [`PAWN_STRUCTURE`] and [`counts_of`] are indexed by: the passed pawns by
/// relative rank, then the isolated pawns, then the doubled ones.
pub(crate) const COUNTS: usize = PASSED_RANKS + 2;

/// The squares ahead of a pawn on its own file, ahead meaning the way its
/// colour pushes, by `Color`'s discriminant and then the square.
static FILE_AHEAD: [[u64; 64]; 2] = {
    let mut ahead = [[0; 64]; 2];
    let mut square = 0;
    while square < 64 {
        ahead[Color::White as usize][square] = ahead_of(1 << square, Color::White);
        ahead[Color::Black as usize][square] = ahead_of(1 << square, Color::Black);
        square += 1;
    }
    ahead
};

/// A set of files put back on the board, every square on every file the byte
/// names: what [`files_of`] undoes. One multiply by the a file lands a copy of
/// the byte on each rank.
const fn spread(files: u8) -> u64 {
    (files as u64) * 0x0101_0101_0101_0101
}

/// Every square strictly in front of one of `pawns`, on that pawn's own file.
/// Seeded with the pawns shifted one rank rather than the pawns themselves,
/// so a pawn is never in its own fill and a lone pawn is undoubled.
const fn ahead_of(pawns: u64, color: Color) -> u64 {
    match color {
        Color::White => {
            let mut filled = pawns << 8;
            filled |= filled << 8;
            filled |= filled << 16;
            filled |= filled << 32;
            filled
        }
        Color::Black => {
            let mut filled = pawns >> 8;
            filled |= filled >> 8;
            filled |= filled >> 16;
            filled |= filled >> 32;
            filled
        }
    }
}

/// Which files a set of pawns stands on, as a bit per file: the board folded
/// in half three times. Nothing here says how many pawns a file holds. The
/// shelter reads it too; it lives here because [`spread`] is its inverse.
pub(super) const fn files_of(pawns: u64) -> u8 {
    let folded = pawns | (pawns >> 32);
    let folded = folded | (folded >> 16);
    let folded = folded | (folded >> 8);
    folded as u8
}

/// What one of those eight counts is worth, as the packed pairs the taper is
/// read from.
///
/// Refitted 2026-09-26 with every weight but material, in the joint fit
/// whose figures the tables' comment in `psqt.rs` gives. The fit before this
/// one, which held every other weight, is 5c3175b.
///
/// Three readings are not what the term was built to say and are left as
/// the fit gave them. A passed pawn on the seventh is worth less than one on
/// the sixth at both ends, in this fit and the one before it: a position
/// with a passer on the seventh is rarely quiet unless the pawn is blockaded
/// or about to be lost, so those are the rows that reach the fit. It is also
/// the count with the fewest rows, so it is where a fit without a ridge puts
/// its error: 5c3175b records 239 there in the midgame at no ridge. Passed
/// pawns on the second through the fourth are a midgame penalty, and a
/// doubled pawn is worth 4 in the midgame.
///
/// One pawn can be passed, isolated and doubled at once, but no count exceeds
/// eight and the six passed counts share the eight pawns, so this term stays
/// far inside the 32,767 a half has to stay inside. `tune.py::bounds_hold`
/// charges eight of every count, which is the looser screen.
static PAWN_STRUCTURE: [i32; COUNTS] = [
    pack(-20, 20),
    pack(-27, 18),
    pack(-21, 37),
    pack(9, 44),
    pack(60, 50),
    pack(50, 19),
    pack(-13, -7),
    pack(4, -17),
];

/// The weight of one count, as the packed pair, read through
/// [`super::TERMS`] so that a slot names the live weight rather than a copy.
pub(crate) fn weight(index: usize) -> i32 {
    PAWN_STRUCTURE[index]
}

/// What this side's pawns stand as, in the eight counts [`COUNTS`] names.
///
/// The passed pawns are [`passers`], by relative rank. The square in front of
/// the pawn is not read, so a passer a knight has blockaded is counted as a
/// passer: the stop square reads the pieces, and a term that reads the pieces
/// cannot sit behind a key over the pawns.
///
/// A pawn is isolated when no pawn of ours stands on either file beside it,
/// and doubled when a pawn of ours stands behind it on its own file. Both are
/// counted per pawn rather than per file, so an isolated pair on one file
/// pays the isolated weight twice and a tripled file is doubled two.
///
/// Relative rank is the rank a pawn has come: a white pawn's rank, and nine
/// less for a black pawn. The relative second is a real bucket: a pawn still
/// at home is passed the moment the enemy pawns on its three files are gone.
///
/// Pawns and nothing else is read, so two positions whose pawns agree agree
/// on all eight counts and `Board::pawn_key` stands for that agreement. The
/// evaluation and the tuner's walk both read this, so the hand counts in the
/// tests below are what pin it.
#[inline]
pub(crate) fn counts_of(board: &Position, color: Color) -> [i32; COUNTS] {
    let (ours, _) = board.sides(color);
    let our_pawns = board.pawns() & ours;
    let mut counts = [0; COUNTS];
    for square in squares(passers(board, color)) {
        let square = square as usize;
        let relative = match color {
            Color::White => square / 8,
            Color::Black => 7 - square / 8,
        };
        // from_fen accepts a pawn on either back rank and the search has to
        // survive one. It has come no ranks or all eight, so it names none of
        // the six buckets and is left out of the passed count; the two file
        // counts below still read it
        if (1..PASSED_RANKS + 1).contains(&relative) {
            counts[relative - 1] += 1;
        }
    }
    let files = files_of(our_pawns);
    let beside = (files << 1) | (files >> 1);
    counts[PASSED_RANKS] = (our_pawns & spread(files & !beside)).count_ones() as i32;
    counts[PASSED_RANKS + 1] = (our_pawns & ahead_of(our_pawns, color)).count_ones() as i32;
    counts
}

/// This side's passed pawns as a set, on every rank: no pawn of theirs stands
/// ahead of it on its file or a file beside it, and no pawn of ours ahead of
/// it on its own file. The second clause leaves the rear of a doubled pair
/// out. A pawn on an edge file has one file beside it and not two.
#[inline]
pub(crate) fn passers(board: &Position, color: Color) -> u64 {
    const FILE_A: u64 = 0x0101_0101_0101_0101;
    const FILE_H: u64 = FILE_A << 7;
    let (ours, theirs) = board.sides(color);
    let pawns = board.pawns();
    let (our_pawns, their_pawns) = (pawns & ours, pawns & theirs);
    // every square behind one of their pawns, as they move, is a square
    // where a pawn of ours has that pawn ahead of it on the same file
    let behind = ahead_of(their_pawns, !color);
    let stopped = behind | ((behind & !FILE_H) << 1) | ((behind & !FILE_A) >> 1);
    our_pawns & !stopped & !ahead_of(our_pawns, !color)
}

/// The squares in front of a pawn of this colour on its own file.
#[inline]
pub(crate) fn file_ahead(square: u8, color: Color) -> u64 {
    FILE_AHEAD[color as usize][square as usize]
}

/// The eight counts, written into `into`, which is what [`super::TERMS`] hands
/// the tuner's walk.
pub(crate) fn counts(board: &Position, color: Color, into: &mut [i32]) {
    into.copy_from_slice(&counts_of(board, color));
}

/// What white's pawn structure stands ahead by, as a packed pair on the scale
/// the piece square pair is on.
#[inline]
pub(crate) fn fold(board: &Position) -> i32 {
    weigh(
        &PAWN_STRUCTURE,
        counts_of(board, Color::White),
        counts_of(board, Color::Black),
    )
}

/// How wide a table the pawn structure is remembered in, under
/// `Board::pawn_key` with nothing folded in, so a king move does not miss. An
/// empty entry is key zero holding zero, and here that is exact: a board with
/// no pawns has a pawn key of zero, which `a_board_with_no_pawns_has_no_key`
/// pins, and the structure of no pawns is eight zero counts.
///
/// Half the shelter's table, which is what this key predicted: the same pawns
/// under two pairs of king squares are two entries there and one here.
/// Callgrind over the bench at 5c3175b, cache simulated, at eleven to
/// fourteen bits: last level misses of 287,010, 287,113, 290,125 and 294,220,
/// with instructions inside three tenths of a percent across the range.
/// Twelve is the last size the memory does not notice; the constant is not
/// load bearing and a later working set can move it.
pub(super) const CACHE_BITS: usize = 12;

#[cfg(test)]
mod tests {
    use super::{Board, COUNTS, Color, FILE_AHEAD, ahead_of, counts_of, files_of, passers};
    use pretty_assertions::assert_eq;

    /// The counts by hand, because nothing else pins them: `eval` and the
    /// tuner's walk read this same helper, so the identity between them moves
    /// with whatever it answers. Each case names the eight counts in the
    /// helper's order; the other king stands out of the way.
    #[test]
    fn pawns_count_as_a_hand_count_says_they_do() {
        for (fen, counts, why) in [
            // a pawn with nothing in front of it anywhere is passed, and a
            // pawn with no pawn beside it is isolated. The lone pawn is both
            (
                "4k3/8/8/8/4P3/8/8/4K3 w - - 0 1",
                [0, 0, 1, 0, 0, 0, 1, 0],
                "a white pawn on e4 and no black pawn",
            ),
            // an enemy pawn on an adjacent file ahead of it stops it
            (
                "4k3/8/8/3p4/4P3/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 0, 1, 0],
                "the same against a black pawn on d5",
            ),
            // level is not ahead. A black pawn beside the white one has
            // already been passed
            (
                "4k3/8/8/8/3pP3/8/8/4K3 w - - 0 1",
                [0, 0, 1, 0, 0, 0, 1, 0],
                "the same against a black pawn on d4",
            ),
            // the whole file ahead is read and not the next rank or two
            (
                "4k3/5p2/8/8/4P3/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 0, 1, 0],
                "the same against a black pawn on f7",
            ),
            // a pawn of ours in front of it stops it too, which is what
            // leaves the rear of a doubled pair out of the passed count
            (
                "4k3/8/8/4P3/4P3/8/8/4K3 w - - 0 1",
                [0, 0, 0, 1, 0, 0, 2, 1],
                "white pawns on e4 and e5",
            ),
            // a tripled file is two doubled pawns and not one or three
            (
                "4k3/8/8/8/4P3/4P3/4P3/4K3 w - - 0 1",
                [0, 0, 1, 0, 0, 0, 3, 2],
                "white pawns on e2, e3 and e4",
            ),
            // the relative second is a real bucket. A pawn still at home is
            // passed once the enemy pawns on its three files are gone
            (
                "4k3/8/8/8/8/8/4P3/4K3 w - - 0 1",
                [1, 0, 0, 0, 0, 0, 1, 0],
                "a white pawn on e2 with no black pawn",
            ),
            (
                "4k3/4P3/8/8/8/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 1, 1, 0],
                "a white pawn on e7",
            ),
            // the stop square is not read, so a blockaded passer is a passer
            (
                "4k3/4n3/4P3/8/8/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 1, 0, 1, 0],
                "a white pawn on e6 behind a black knight on e7",
            ),
            // a pawn two files away is no company
            (
                "4k3/8/8/8/8/8/P1P5/4K3 w - - 0 1",
                [2, 0, 0, 0, 0, 0, 2, 0],
                "white pawns on a2 and c2",
            ),
            (
                "4k3/8/8/8/8/8/PP6/4K3 w - - 0 1",
                [2, 0, 0, 0, 0, 0, 0, 0],
                "white pawns on a2 and b2",
            ),
            // the two edge files at once. The file mask is a shift and not a
            // rotate, which would make each of these the other's neighbour
            (
                "4k3/8/8/8/8/8/P6P/4K3 w - - 0 1",
                [2, 0, 0, 0, 0, 0, 2, 0],
                "white pawns on a2 and h2",
            ),
            // a pawn on the a file is read against the a and b files and not
            // the c file, so stepping the mask in the way the shelter's
            // `king_files` does would let the pawn on c5 stop this one
            (
                "4k3/8/8/1p6/P7/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 0, 1, 0],
                "a white pawn on a4 against a black pawn on b5",
            ),
            (
                "4k3/8/8/2p5/P7/8/8/4K3 w - - 0 1",
                [0, 0, 1, 0, 0, 0, 1, 0],
                "a white pawn on a4 against a black pawn on c5",
            ),
            (
                "4k3/8/8/6p1/7P/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 0, 1, 0],
                "a white pawn on h4 against a black pawn on g5",
            ),
            // a pawn on either back rank, which from_fen accepts, names none
            // of the six passed buckets and still counts toward the two that
            // read its file
            (
                "4k3/8/8/8/8/8/8/3K1P2 w - - 0 1",
                [0, 0, 0, 0, 0, 0, 1, 0],
                "a white pawn on f1",
            ),
            (
                "4k1P1/8/8/8/8/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 0, 1, 0],
                "a white pawn on g8",
            ),
        ] {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(counts_of(&board, Color::White), counts, "{}", why);
        }
    }

    /// The same reading for black, whose pawns are measured down the board
    /// rather than up it. Each case is the reflection of one above, so a
    /// relative rank read the wrong way up shows as a count in the wrong
    /// bucket rather than as no count at all.
    #[test]
    fn a_black_pawn_is_measured_down_the_board() {
        for (fen, counts, why) in [
            (
                "4k3/8/8/4p3/8/8/8/4K3 w - - 0 1",
                [0, 0, 1, 0, 0, 0, 1, 0],
                "a black pawn on e5 and no white pawn",
            ),
            (
                "4k3/8/8/4p3/3P4/8/8/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 0, 1, 0],
                "the same against a white pawn on d4",
            ),
            (
                "4k3/8/8/4p3/4p3/8/8/4K3 w - - 0 1",
                [0, 0, 0, 1, 0, 0, 2, 1],
                "black pawns on e4 and e5",
            ),
            (
                "4k3/8/8/8/8/8/4p3/4K3 w - - 0 1",
                [0, 0, 0, 0, 0, 1, 1, 0],
                "a black pawn on e2",
            ),
            (
                "4k3/4p3/8/8/8/8/8/4K3 w - - 0 1",
                [1, 0, 0, 0, 0, 0, 1, 0],
                "a black pawn on e7",
            ),
        ] {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(counts_of(&board, Color::Black), counts, "{}", why);
        }
    }

    /// The passers against the rule read a square at a time, for a white pawn
    /// and one other pawn of either colour on every pair of squares, and for
    /// black on the same boards reflected. The passers are shifts and fills,
    /// so this is where a file wrapping round an edge would show.
    #[test]
    fn a_passer_has_no_pawn_ahead_that_stops_it() {
        let fen = |pawns: [(usize, char); 2]| {
            let mut squares = ['1'; 64];
            // where no pawn can give check
            (squares[0], squares[63]) = ('k', 'K');
            for (square, pawn) in pawns {
                squares[square] = pawn;
            }
            let ranks: Vec<String> = squares.chunks(8).rev().map(String::from_iter).collect();
            format!("{} w - - 0 1", ranks.join("/"))
        };
        for pawn in 8..56usize {
            for other in (8..56usize).filter(|&other| other != pawn) {
                let ahead = other / 8 > pawn / 8;
                let apart = (other % 8).abs_diff(pawn % 8);
                for (ours, reach) in [(true, 0), (false, 1)] {
                    let passed = !(ahead && apart <= reach);
                    let (white, black) = if ours { ('P', 'p') } else { ('p', 'P') };
                    let up = fen([(pawn, 'P'), (other, white)]);
                    let down = fen([(pawn ^ 56, 'p'), (other ^ 56, black)]);
                    for (fen, color, square) in
                        [(up, Color::White, pawn), (down, Color::Black, pawn ^ 56)]
                    {
                        let board = Board::from_fen(&fen).unwrap();
                        assert_eq!(
                            passers(&board, color) >> square & 1 == 1,
                            passed,
                            "{color:?} on {square}: {fen}"
                        );
                    }
                }
            }
        }
    }

    /// Black's count of a position is white's count of its reflection, so the
    /// two colours are read the same way round.
    #[test]
    fn the_two_colours_count_the_same_way() {
        let white = Board::from_fen("4k3/P4p2/8/3P2p1/3P4/PP2p2p/1P6/4K3 w - - 0 1").unwrap();
        let black = Board::from_fen("4k3/1p6/pp2P2P/3p4/3p2P1/8/p4P2/4K3 w - - 0 1").unwrap();
        assert_eq!(
            counts_of(&white, Color::White),
            counts_of(&black, Color::Black)
        );
        assert_eq!(
            counts_of(&white, Color::Black),
            counts_of(&black, Color::White)
        );
    }

    /// Nothing but the pawns decides the counts, which is what the memo is
    /// keyed on. The same pawns behind different pieces, and with the two
    /// kings somewhere else, count the same.
    #[test]
    fn nothing_but_the_pawns_is_counted() {
        let bare = Board::from_fen("4k3/pp3ppp/8/8/8/8/PPP2PP1/4K3 w - - 0 1").unwrap();
        let full =
            Board::from_fen("r1bq1rk1/pp3ppp/2n5/8/8/2N5/PPP2PP1/R1BQK2R w KQ - 0 1").unwrap();
        for color in [Color::White, Color::Black] {
            assert_eq!(
                counts_of(&bare, color),
                counts_of(&full, color),
                "{:?}",
                color
            );
        }
    }

    /// The forward fill holds every square in front of a pawn on its file and
    /// never the pawn itself, which is what leaves a lone pawn undoubled.
    #[test]
    fn the_fill_is_the_file_in_front_of_the_pawn() {
        for square in 0..64u8 {
            let on_file = (0..64u8).filter(|other| other % 8 == square % 8);
            let (above, below): (Vec<u8>, Vec<u8>) = on_file
                .filter(|&other| other != square)
                .partition(|&other| other > square);
            for (side, ahead) in [(Color::White, above), (Color::Black, below)] {
                let expected = ahead.iter().fold(0, |set, &other| set | 1u64 << other);
                assert_eq!(
                    ahead_of(1 << square, side),
                    expected,
                    "{side:?} on {square}"
                );
                assert_eq!(
                    FILE_AHEAD[side as usize][square as usize], expected,
                    "{side:?} on {square}"
                );
            }
        }
    }

    /// The fold down to a file a bit answers a walk of the squares, which pins
    /// what the shelter borrows from here as well.
    #[test]
    fn the_file_fold_answers_a_walk_of_the_squares() {
        for square in 0..64u8 {
            assert_eq!(files_of(1u64 << square), 1 << (square % 8), "{}", square);
        }
        let board = Board::from_fen("k7/8/8/5p2/8/6P1/7P/6K1 w - - 0 1").unwrap();
        let (white, black) = board.sides(Color::White);
        // white's pawns stand on g3 and h2, and black's on f5
        assert_eq!(files_of(board.pawns() & white), 0b1100_0000);
        assert_eq!(files_of(board.pawns() & black), 0b0010_0000);
    }

    /// The position the fold test below is read against, and what each side
    /// counts in it, worked out by hand rather than read back off
    /// [`counts_of`].
    ///
    /// The two sides are kept to files that do not meet, white on a, b and d
    /// and black on e, f, g and h, so no pawn of one colour stands in any
    /// pawn of the other's way and every passer here is passed for a reason
    /// a reader can check in one line.
    ///
    /// White has a7, a3, b3, b2, d5 and d4. a7 is passed on the seventh and
    /// a3 is not, because a7 is ahead of it on the file; b3 is passed on the
    /// third and b2 is not; d5 is passed on the fifth and d4 is not. The d
    /// file has no white pawn beside it, so d5 and d4 are the two isolated
    /// pawns. a7, b3 and d5 each have a pawn of their own behind them on
    /// their file, which is the three doubled.
    ///
    /// Black has f7, g5, e3 and h3, one to a file and all four passed: f7 on
    /// its relative second, g5 on its relative fourth, and e3 and h3 on its
    /// relative sixth. The four files run together, so nothing is isolated,
    /// and no file holds two, so nothing is doubled.
    ///
    /// The eight differences are -1, 1, -1, 1, -2, 1, 2 and 3. None is zero,
    /// so every slot does work in the assertion below. They are not all
    /// distinct, so this alone would not tell the first count from the third;
    /// `every_pawn_count_writes_both_ends_of_the_taper` in tune.rs does.
    const STRUCTURED: &str = "3k4/P4p2/8/3P2p1/3P4/PP2p2p/1P6/6K1 w - - 0 1";
    const WHITE_STRUCTURE: [i32; COUNTS] = [0, 1, 0, 1, 0, 1, 2, 3];
    const BLACK_STRUCTURE: [i32; COUNTS] = [1, 0, 1, 0, 2, 0, 0, 0];

    /// The fold is `weigh` (pinned in `eval/mod.rs`) over the two sides'
    /// counts, white less black and against the live weights.
    #[test]
    fn the_pawn_structure_fold_weighs_white_less_black() {
        let board = Board::from_fen(STRUCTURED).unwrap();
        assert_eq!(counts_of(&board, Color::White), WHITE_STRUCTURE);
        assert_eq!(counts_of(&board, Color::Black), BLACK_STRUCTURE);
        let expected = super::weigh(&super::PAWN_STRUCTURE, WHITE_STRUCTURE, BLACK_STRUCTURE);
        assert_ne!(
            expected, 0,
            "the live weights level this position, so the fold's order would not show: \
             pick another position"
        );
        assert_eq!(super::fold(&board), expected);
    }
}
