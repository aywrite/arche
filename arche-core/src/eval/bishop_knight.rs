// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! The bishop and knight mate: how far the bare king stands from a corner of
//! the bishop's colour, and how far the kings stand from each other.
//!
//! Mate can be forced only in a corner the bishop attacks, and from the middle
//! of the board that is up to thirty three moves away. The piece square tables
//! drive the king to an edge but say nearly the same of all four corners, and
//! they hold the mating king in the middle.

use crate::board::{LIGHT_SQUARES, Position};
use crate::misc::Color;

/// What each step of the bare king towards the corner is worth, by hand. Of
/// 0, 10, 20, 30, 40 and 80, tried on 24 starts drawn apart from the ones the
/// tests play, 40 and 80 mated most often and 40 is the smaller. That was under
/// the evaluation of a34dd89, before the net.
const STEP: i32 = 40;

/// What each step of one king towards the other is worth, by hand. Only 20 was
/// tried, on the same 24 starts. Zero turns it off.
const APPROACH: i32 = 20;

/// The most steps [`distance`] counts, and the most between two kings.
const FURTHEST: i32 = 7;

/// How far a king on `king` stands from the nearer corner of one colour, in
/// files and ranks added together. So counted, each step along an edge
/// towards the corner brings it nearer, from seven in the corners of the
/// other colour to none.
fn distance(king: u8, light: bool) -> i32 {
    let (file, rank) = (i32::from(king % 8), i32::from(king / 8));
    // a1 and h8 are the dark corners, and a mirror of the board swaps them
    // with the light ones
    let file = if light { 7 - file } else { file };
    (file + rank).min(14 - file - rank)
}

/// The king distance between two squares: the more of the rank and file
/// steps between them.
fn steps(a: u8, b: u8) -> i32 {
    let files = (a % 8).abs_diff(b % 8);
    let ranks = (a / 8).abs_diff(b / 8);
    files.max(ranks).into()
}

/// The side with a bishop and a knight against a bare king, and nothing for
/// any other material.
fn mating(board: &Position) -> Option<Color> {
    let (bishops, knights) = (board.bishops(), board.knights());
    if board.pawns() | board.rooks() | board.queens() != 0
        || bishops.count_ones() != 1
        || knights.count_ones() != 1
    {
        return None;
    }
    [Color::White, Color::Black]
        .into_iter()
        .find(|&color| (bishops | knights) & board.sides(color).1 == 0)
}

/// White's term less black's, in centipawns, and `None` outside the ending.
/// Not a packed pair: the material never changes, so there is nothing to
/// taper.
pub(crate) fn fold(board: &Position) -> Option<i32> {
    let strong = mating(board)?;
    let light = board.bishops() & LIGHT_SQUARES != 0;
    let (king, bare) = (board.king_index(strong), board.king_index(!strong));
    let corner = FURTHEST - distance(bare, light);
    let kings = FURTHEST - steps(king, bare);
    Some(strong.sign() * (STEP * corner + APPROACH * kings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::TABLE_BYTES;
    use crate::board::Board;
    use crate::engine::{AlphaBeta, Engine, SearchOutcome, SearchParameters};
    use crate::eval::eval;
    use crate::limits::Limits;
    use pretty_assertions::assert_eq;

    /// Each corner, an edge, the centre and the diagonal between the wrong
    /// corners, for a bishop of each colour.
    #[test]
    fn the_distance_is_to_the_nearer_corner_of_the_bishops_colour() {
        for (square, name, dark, light) in [
            (0, "a1", 0, 7),
            (63, "h8", 0, 7),
            (7, "h1", 7, 0),
            (56, "a8", 7, 0),
            (3, "d1", 3, 4),
            (59, "d8", 4, 3),
            (27, "d4", 6, 7),
            (28, "e4", 7, 6),
        ] {
            assert_eq!(distance(square, false), dark, "{name} from a dark corner");
            assert_eq!(distance(square, true), light, "{name} from a light one");
        }
    }

    /// The bare king in a corner of the bishop's colour over one of the other
    /// two, the kings three steps apart in both, and then the mating king a
    /// step nearer. The term reaches the score for whichever side is mating.
    #[test]
    fn the_right_corner_and_the_nearer_king_score_more() {
        for (better, worse, gain) in [
            (
                "7k/8/4K3/8/8/8/8/2B3N1 w",
                "k7/8/3K4/8/8/8/8/2B3N1 w",
                7 * STEP,
            ),
            (
                "2b3n1/8/8/8/8/4k3/8/7K b",
                "2b3n1/8/8/8/8/3k4/8/K7 b",
                7 * STEP,
            ),
            (
                "7k/8/5K2/8/8/8/8/2B3N1 w",
                "7k/8/4K3/8/8/8/8/2B3N1 w",
                APPROACH,
            ),
            (
                "2b3n1/8/8/8/8/5k2/8/7K b",
                "2b3n1/8/8/8/8/4k3/8/7K b",
                APPROACH,
            ),
        ] {
            let [better, worse] =
                [better, worse].map(|fen| Board::from_fen(&format!("{fen} - - 0 1")).unwrap());
            let mating = better.active_color.sign();
            assert_eq!(
                mating * (fold(&better).unwrap() - fold(&worse).unwrap()),
                gain
            );
            assert!(eval(&better) > eval(&worse));
        }
    }

    /// The net is trained on no position of this ending, so it has no say in
    /// it, whichever side is mating and whichever is to move.
    #[test]
    fn the_net_is_left_out_of_the_score() {
        let mut moved = 0;
        for fen in BISHOP_AND_KNIGHT {
            for fen in [fen.to_string(), turned(fen)] {
                let board = Board::from_fen(&fen).unwrap();
                let side = board.active_color;
                let term = side.sign() * fold(&board).unwrap();
                let expected = i32::from(board.eval.score(side)) + term;
                assert_eq!(i32::from(eval(&board)), expected, "{fen}");
                moved += u32::from(board.eval.net.score(side, 4) != 0);
            }
        }
        assert!(moved > 0, "the net says nothing here to leave out");
    }

    /// The same position with the other side to move.
    fn turned(fen: &str) -> String {
        match fen.contains(" w ") {
            true => fen.replace(" w ", " b "),
            false => fen.replace(" b ", " w "),
        }
    }

    #[test]
    fn no_other_material_is_read() {
        for (fen, expected) in [
            ("8/8/3k4/8/8/8/8/1N2KB2 w - - 0 1", Some(Color::White)),
            ("1n2kb2/8/8/8/8/3K4/8/8 w - - 0 1", Some(Color::Black)),
            ("8/8/3k4/8/8/8/7P/1N2KB2 w - - 0 1", None),
            ("8/8/3k4/8/8/8/8/1NR1KB2 w - - 0 1", None),
            ("8/8/3k4/8/8/8/8/1NN1KB2 w - - 0 1", None),
            ("8/8/3k4/8/8/8/8/1N2KBB1 w - - 0 1", None),
            ("8/8/3k4/7n/8/8/8/4KB2 w - - 0 1", None),
        ] {
            assert_eq!(mating(&Board::from_fen(fen).unwrap()), expected, "{fen}");
        }
    }

    /// The nodes a move is given in the bishop and knight games.
    const GAME_NODES: [u64; 2] = [20_000, 200_000];

    /// Where the bishop and knight games start, the stronger side to move and
    /// winning in each. The first is the bare king in the centre and the rest are
    /// drawn from a seed over every legal placement. Five have black mating.
    const BISHOP_AND_KNIGHT: [&str; 24] = [
        "8/8/8/3k4/8/8/8/1N2KB2 w - - 0 1",
        "8/8/B6N/3k4/5K2/8/8/8 w - - 0 1",
        "8/8/2B5/7N/7k/8/1K6/8 w - - 0 1",
        "8/4B3/3N4/6K1/8/8/8/6k1 w - - 0 1",
        "1K6/8/3n4/8/4k3/8/2b5/8 b - - 0 1",
        "1k6/8/8/8/4K2B/2N5/8/8 w - - 0 1",
        "1K6/8/1B6/8/8/1N6/8/3k4 w - - 0 1",
        "3N4/7B/8/8/7K/8/8/2k5 w - - 0 1",
        "6n1/8/1b6/8/8/8/8/k2K4 b - - 0 1",
        "8/1N5K/8/4B3/8/8/6k1/8 w - - 0 1",
        "1K6/8/6k1/8/8/8/N7/2B5 w - - 0 1",
        "N3k1B1/1K6/8/8/8/8/8/8 w - - 0 1",
        "2k5/8/8/8/4K3/8/n3b3/8 b - - 0 1",
        "4k3/6K1/8/N7/8/8/8/2B5 w - - 0 1",
        "8/2K5/8/8/B7/6N1/6k1/8 w - - 0 1",
        "N1B4K/8/8/8/7k/8/8/8 w - - 0 1",
        "8/8/8/8/8/3Kn3/b4k2/8 b - - 0 1",
        "8/1K4k1/6B1/8/2N5/8/8/8 w - - 0 1",
        "3k4/8/8/8/5B2/8/NK6/8 w - - 0 1",
        "8/4B2k/8/8/N7/8/8/3K4 w - - 0 1",
        "k7/8/K7/8/1b6/6n1/8/8 b - - 0 1",
        "8/5k2/8/K5BN/8/8/8/8 w - - 0 1",
        "1B6/8/8/1N1K4/8/8/4k3/8 w - - 0 1",
        "8/2k5/8/8/8/2N4B/3K4/8 w - - 0 1",
    ];

    /// Plays `fen` out at `nodes` a move, each side an engine of its own as in a
    /// match, and says how many plies the mate took. None is a draw.
    fn plies_to_mate(fen: &str, nodes: u64) -> Option<u32> {
        let mut board = Board::from_fen(fen).unwrap();
        let mut engines = [(); 2]
            .map(|()| AlphaBeta::with_table_bytes(Board::from_fen(fen).unwrap(), TABLE_BYTES));
        for ply in 0.. {
            if !board.has_legal_move() {
                return board.in_check().then_some(ply);
            }
            if board.drawn_by_material() || board.fifty_move_expired() || board.is_repetition() {
                return None;
            }
            let parameters = SearchParameters::new(None, Limits::starting_now(None, Some(nodes)));
            let play = match engines[ply as usize % 2]
                .iterative_deepening_search(parameters, |_, _, _, _| {})
            {
                SearchOutcome::Complete(result, _) | SearchOutcome::Aborted(Some(result)) => {
                    result.best_move.to_string()
                }
                other => panic!("no move in {fen}: {other:?}"),
            };
            board.play_by_name(&play).unwrap();
            for engine in &mut engines {
                engine.make_move_str(&play).unwrap();
            }
        }
        unreachable!("the fifty move rule ends the game")
    }

    /// Plays every start at once, each on the stack the binary gives the
    /// engine. A debug build needs most of the two megabytes a thread is given
    /// otherwise.
    fn play_out(starts: &[&str], nodes: u64) -> Vec<Option<u32>> {
        std::thread::scope(|scope| {
            let games: Vec<_> = starts
                .iter()
                .map(|fen| {
                    std::thread::Builder::new()
                        .stack_size(8 * 1024 * 1024)
                        .spawn_scoped(scope, move || plies_to_mate(fen, nodes))
                        .unwrap()
                })
                .collect();
            games.into_iter().map(|game| game.join().unwrap()).collect()
        })
    }

    /// The net scoring this ending too mated from four of these eight. One is
    /// allowed to be missed, since a change to the search can cost one.
    #[test]
    fn the_first_eight_starts_are_mated_but_for_one_at_most() {
        let games = play_out(&BISHOP_AND_KNIGHT[..8], GAME_NODES[0]);
        let mates = games.iter().flatten().count();
        assert!(mates >= 7, "{mates} of 8 mated: {games:?}");
    }

    /// How many of the fixed starts end in mate at each node count, and the plies
    /// each took. With best play none needs more than sixty six.
    #[test]
    #[ignore = "a reading rather than a check: run by name with --nocapture"]
    fn the_bishop_and_knight_mate_is_played() {
        for nodes in GAME_NODES {
            let games = play_out(&BISHOP_AND_KNIGHT, nodes);
            for (fen, plies) in BISHOP_AND_KNIGHT.iter().zip(&games) {
                println!("{plies:>10?}  {fen}");
            }
            let mates: Vec<u32> = games.into_iter().flatten().collect();
            println!(
                "{} nodes a move: {} mated, in {} plies together",
                nodes,
                mates.len(),
                mates.iter().sum::<u32>()
            );
        }
    }
}
