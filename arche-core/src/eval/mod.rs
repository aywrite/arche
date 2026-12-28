// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! The evaluation: what a position scores, and every number that opinion is
//! built from. The board hosts an [`Accumulator`] and tells it about each
//! piece placed, removed and moved; the search asks [`eval`] for the score.
//!
//! The score is material, the piece square tables tapered between a
//! middlegame and an endgame half, and the answer of a small neural net
//! ([`net`]). The net was fitted on top of the other two, so it carries
//! everything a position is worth beyond where each piece stands.

mod bishop_knight;
mod net;

use crate::bitboard::squares;
#[cfg(test)]
use crate::board::Board;
use crate::board::Position;
use crate::misc::{Color, Piece, Score};
use crate::psqt::{PieceSquareTables, eg_value, mg_value};

/// What each piece leaves on the board, in `Piece` order, on the scale the
/// two halves of a tapered score are interpolated on: a queen four, a rook
/// two and a minor one, so the opening's pieces come to `TOTAL_PHASE`. Pawns
/// count for nothing because an ending is an ending whether or not there are
/// pawns in it.
static PHASE_WEIGHTS: [i32; 6] = [0, 1, 1, 2, 4, 0];
/// What the opening's pieces add up to under `PHASE_WEIGHTS`.
pub(crate) const TOTAL_PHASE: i32 = 24;

/// A table rather than a match: the match compiled to a jump table, and most
/// of the search's indirect mispredicts were this dispatch.
const MATERIAL: [u32; 6] = [100, 310, 320, 500, 900, 10000];

/// Everything a make reads for one piece of one colour on one square, so one
/// index finds all of it. Indexed as `Zobrist` and `PieceSquareTables` index
/// their rows; `psqt` is signed from white's side. `Accumulator::recomputed`
/// and the key recompute read the source tables rather than these rows.
#[derive(Debug, Clone, Copy)]
#[repr(C, align(32))]
pub(crate) struct Row {
    pub(crate) psqt: i32,
    /// The piece's material, signed from white's side like `psqt`.
    pub(crate) material: i32,
    pub(crate) key: u64,
    /// The net's input weights as black sees the piece and as white does.
    pub(crate) net: [[i16; net::WIDTH]; 2],
}

pub(crate) static ROWS: [Row; 768] = rows();

const fn rows() -> [Row; 768] {
    let empty = Row {
        psqt: 0,
        material: 0,
        key: 0,
        net: [[0; net::WIDTH]; 2],
    };
    let mut out = [empty; 768];
    let mut table = 0;
    while table < 12 {
        let color = if table < 6 {
            Color::White
        } else {
            Color::Black
        };
        let piece = Piece::PIECES[table % 6];
        let mut square = 0;
        while square < 64 {
            let row = &mut out[table * 64 + square];
            let value = PieceSquareTables::TABLES.value_at(table, square);
            row.psqt = match color {
                Color::White => value,
                Color::Black => -value,
            };
            let material = MATERIAL[piece as usize] as i32;
            row.material = match color {
                Color::White => material,
                Color::Black => -material,
            };
            row.net = net::weights(square as u8, piece, color);
            row.key = crate::zobrist::Zobrist::TABLE.piece_key_at(table, square);
            square += 1;
        }
        table += 1;
    }
    out
}

/// The row of a piece on a square.
#[inline(always)]
pub(crate) fn row(index: u8, piece: Piece, color: Color) -> &'static Row {
    &ROWS[piece.table_index(color) * 64 + (index & 63) as usize]
}

/// The material weight of one piece, which the board's seeding walk and the
/// delta margin in quiescence read.
pub(crate) fn material(piece: Piece) -> u32 {
    MATERIAL[piece as usize]
}

/// The score of the position from the side to move's point of view.
///
/// Material that cannot mate reads zero, and the bishop and knight mate has a
/// term in place of the net, both in [`minors_alone`]. The checks sit here
/// rather than at the node because the late move gate and the instruments read
/// this function too.
#[inline]
pub(crate) fn eval(board: &Position) -> Score {
    if board.pawns() | board.rooks() | board.queens() == 0 {
        return minors_alone(board);
    }
    fitted(board)
}

/// Material, the tables and the net, which is the score of every position no
/// rule below answers.
#[inline(always)]
fn fitted(board: &Position) -> Score {
    let pieces = board.occupied().count_ones();
    let net = board.eval.net.score(board.active_color, pieces) as Score;
    // wraps for a fen of more pieces than a game can have, as `score` does
    board.eval.score(board.active_color).wrapping_add(net)
}

/// The score where neither side has anything but minors. Out of line, so that
/// every other leaf pays one test for it: written into the sum, the bishop
/// and knight term cost the bench 3.6% more instructions at the same nodes.
#[cold]
#[inline(never)]
fn minors_alone(board: &Position) -> Score {
    if board.drawn_by_material() {
        return 0;
    }
    // the net is trained on no position of this ending (`arche quiet` turns
    // them away), and what it answers there can outweigh the term's steps
    if let Some(mate) = bishop_knight::fold(board) {
        let mate = board.active_color.sign() * mate;
        return board
            .eval
            .score(board.active_color)
            .wrapping_add(mate as Score);
    }
    fitted(board)
}

/// Whether the position is the bishop and knight mate, which a term scores in
/// place of the net.
pub(crate) fn is_bishop_and_knight_mate(board: &Position) -> bool {
    bishop_knight::fold(board).is_some()
}

/// The evaluation's incremental state, hosted by the board. The board's make
/// tells it about every piece placed, removed and relocated, and its unmake
/// copies back the state saved before the move.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct Accumulator {
    /// White's material less black's, the one way the score reads it.
    material: i32,
    /// Piece square score, as the packed pair of midgame and endgame halves
    /// the tables hold (`psqt::pack`), so carrying both phases costs one add.
    psqt: i32,
    /// What is left on the board, on the scale `PHASE_WEIGHTS` measures.
    /// Accumulated rather than counted off the piece boards at every leaf:
    /// four popcounts there measured dearer than one add per piece touched
    /// here.
    phase: i32,
    /// The net's hidden layer.
    net: net::Net,
}

impl Accumulator {
    /// What is left on the board, capped at `TOTAL_PHASE`: promotions can
    /// leave more on the board than the opening had. No weight is negative,
    /// so it needs no floor.
    pub(crate) fn phase(&self) -> i32 {
        self.phase.min(TOTAL_PHASE)
    }

    /// A board with nothing on it scores nothing.
    pub(crate) const EMPTY: Self = Self {
        material: 0,
        psqt: 0,
        phase: 0,
        net: net::Net::EMPTY,
    };

    /// Count a piece on to or off of a square, from its row. The row's pair
    /// is negated whole for black, and negating the sum negates both halves.
    #[inline(always)]
    pub(crate) fn count<const SET: bool>(&mut self, row: &Row, piece: Piece) {
        let phase = PHASE_WEIGHTS[piece as usize];
        if SET {
            self.psqt += row.psqt;
            self.phase += phase;
            self.material += row.material;
        } else {
            self.psqt -= row.psqt;
            self.phase -= phase;
            self.material -= row.material;
        }
        self.net.count::<SET>(row);
    }

    /// A piece moving between two squares, from the two squares' rows:
    /// `count` off one and on to the other, with the material and phase
    /// updates, which cancel, left out. The pair is added and subtracted whole
    /// either way, so a borrow between the two halves cancels here as it does
    /// there.
    #[inline(always)]
    pub(crate) fn relocate(&mut self, left: &Row, arrived: &Row) {
        self.psqt += arrived.psqt - left.psqt;
        self.net.relocate(left, arrived);
    }

    /// The accumulator the position deserves, computed from the board, for
    /// `Position::debug_assert_state_in_step`. A second implementation on
    /// purpose: code shared with `count` would be wrong on both sides at once
    /// and the check would still pass.
    pub(crate) fn recomputed(board: &Position) -> Self {
        let mut recomputed = Self::EMPTY;
        for (index, piece, color) in pieces_of(board) {
            let sign = color.sign();
            let psqt = PieceSquareTables::TABLES.get_value(index as usize, piece, color);
            recomputed.psqt += sign * psqt;
            recomputed.material += sign * MATERIAL[piece as usize] as i32;
            recomputed.phase += PHASE_WEIGHTS[piece as usize];
        }
        recomputed.net = net::Net::of(pieces_of(board));
        recomputed
    }

    /// Material seeded from a recount, which is how `from_fen` fills a parsed
    /// board in; the state check then compares the seeding against an
    /// implementation that did not do it.
    pub(crate) fn seed_material(&mut self, (white, black): (u32, u32)) {
        self.material = white as i32 - black as i32;
    }

    /// What white stands ahead by, for the board's debug print.
    pub(crate) fn material_difference(&self) -> i64 {
        i64::from(self.material)
    }

    /// Material and the piece square score, from `side`'s point of view.
    ///
    /// The piece square half is read at the phase the position is in, so a
    /// king walks out as the pieces come off rather than on the move that
    /// takes the last one. Material is not tapered: an endgame piece value is
    /// a constant added to that piece's endgame table, and the tables are the
    /// place to say it. The divide truncates toward zero.
    #[inline]
    fn score(&self, side: Color) -> Score {
        let phase = self.phase();
        let scaled = (mg_value(self.psqt) * phase + eg_value(self.psqt) * (TOTAL_PHASE - phase))
            / TOTAL_PHASE;
        let eval = (self.material + scaled) as Score;
        match side {
            Color::White => eval,
            Color::Black => -eval,
        }
    }
}

/// Every piece on the board as the square, the piece and its colour.
fn pieces_of(board: &Position) -> impl Iterator<Item = (u8, Piece, Color)> + '_ {
    squares(board.occupied()).filter_map(|index| {
        let (piece, color) = board.get_piece_and_color_index(index)?;
        Some((index, piece, color))
    })
}

/// Every position of the core, bench, tactical and strategic suites, for a
/// test that wants the whole of what the tree holds.
#[cfg(test)]
pub(crate) fn suite_fens() -> Vec<String> {
    let mut fens: Vec<String> = crate::board::fens::CORE
        .iter()
        .map(|f| f.to_string())
        .collect();
    fens.extend(crate::bench::positions().into_iter().map(|p| p.fen));
    fens.extend(crate::tactics::positions().into_iter().map(|p| p.fen));
    fens.extend(crate::strategy::positions().into_iter().map(|p| p.fen));
    fens
}

#[cfg(test)]
mod evaluate {
    use super::{Board, MATERIAL, TOTAL_PHASE, eval, pieces_of, suite_fens};
    use crate::bench;
    use crate::board::fens;
    use crate::psqt::{PieceSquareTables, eg_value, mg_value};
    use crate::value::CHECKMATE_THRESHOLD;
    use pretty_assertions::assert_eq;

    /// What the position scores without the net, for whoever is to move.
    fn without_net(board: &Board) -> i32 {
        i32::from(board.eval.score(board.active_color))
    }

    /// The score worked out from the two sources a piece at a time, with the
    /// halves summed apart: one truncating divide over both, material outside
    /// it and the phase capped at the opening's.
    #[test]
    fn the_score_is_the_material_and_the_tapered_tables() {
        let mut fens = suite_fens();
        // more on the board than the opening has, so the cap is read
        fens.push("qqqqkqqq/8/8/8/8/8/8/4K3 w - - 0 1".to_string());
        let mut capped = 0;
        for fen in fens {
            let board = Board::from_fen(&fen).unwrap();
            let (mut material, mut midgame, mut endgame, mut phase) = (0, 0, 0, 0);
            for (index, piece, color) in pieces_of(&board) {
                let sign = color.sign() * board.active_color.sign();
                let pair = PieceSquareTables::TABLES.get_value(index.into(), piece, color);
                material += sign * MATERIAL[piece as usize] as i32;
                midgame += sign * mg_value(pair);
                endgame += sign * eg_value(pair);
                phase += [0, 1, 1, 2, 4, 0][piece as usize];
            }
            capped += usize::from(phase > 24);
            let phase = phase.min(24);
            let tapered = (midgame * phase + endgame * (24 - phase)) / 24;
            assert_eq!(without_net(&board), material + tapered, "{}", fen);
        }
        assert!(capped > 0, "no position reads the cap");
    }

    /// A chess judgment asked of the net, in the bare pawn ending where the
    /// evaluation once had it wrong: a white pawn on d4 to d7 and the king on
    /// b2, by how far the other king stands from the queening square. The net
    /// has it wrong once, with that king in the far corner and the pawn a move
    /// from queening, and the fall is pinned: a search of two plies queens.
    #[test]
    fn the_evaluation_orders_the_free_d_pawn_by_rank_as_the_king_goes_away() {
        let mut falls = Vec::new();
        // f6, f5, h4, h3, h2 and h1: two to seven steps from d8
        for (distance, king) in [(2, 45u8), (3, 37), (4, 31), (5, 23), (6, 15), (7, 7)] {
            let scores = [4, 5, 6, 7].map(|rank| {
                let rows: Vec<String> = (0..8u8)
                    .rev()
                    .map(|row| {
                        (0..8u8)
                            .map(|file| match row * 8 + file {
                                9 => 'K',
                                square if square == king => 'k',
                                square if square == (rank - 1) * 8 + 3 => 'P',
                                _ => '1',
                            })
                            .collect()
                    })
                    .collect();
                let fen = format!("{} b - - 0 1", rows.join("/"));
                -eval(&Board::from_fen(&fen).unwrap())
            });
            for (rank, pair) in (5..).zip(scores.windows(2)) {
                if pair[1] < pair[0] {
                    falls.push((distance, rank, pair[0] - pair[1]));
                }
            }
        }
        assert_eq!(falls, [(7, 7, 21)], "king steps, rank reached, fall");
    }

    /// The score is cast to a `Score`, which wraps, and anything over the mate
    /// threshold is read as a forced mate. A board of nothing but queens stays
    /// under both.
    #[test]
    fn an_evaluation_stays_under_the_mate_threshold() {
        let fen = "qqqqkqqq/qqqqqqqq/8/8/8/8/8/4K3 w - - 0 1";
        let score = eval(&Board::from_fen(fen).unwrap());
        assert!(score.abs() < CHECKMATE_THRESHOLD, "{}", score);
    }

    /// Both the accumulator and its recompute read `PHASE_WEIGHTS`, so the
    /// state check holds them to each other and neither to what the weights
    /// should be. This says what they add up to.
    #[test]
    fn a_full_board_is_one_end_of_the_taper_and_a_pawn_ending_the_other() {
        assert_eq!(Board::new().eval.phase, TOTAL_PHASE);
        assert_eq!(
            Board::from_fen("4k3/pppppppp/8/8/8/8/PPPPPPPP/4K3 w - - 0 1")
                .unwrap()
                .eval
                .phase,
            0
        );
        for (fen, phase) in [
            ("4k3/8/8/8/8/8/8/3QK3 w - - 0 1", 4),
            ("4k3/8/8/8/8/8/8/3RK3 w - - 0 1", 2),
            ("4k3/8/8/8/8/8/8/3BK3 w - - 0 1", 1),
            ("4k3/8/8/8/8/8/8/3NK3 w - - 0 1", 1),
        ] {
            assert_eq!(Board::from_fen(fen).unwrap().eval.phase, phase, "{}", fen);
        }
    }

    /// After every legal move in the shared positions, the material
    /// accumulators must equal a recount, and the score must be the negative
    /// of the opponent's view of it. The net is left out: it reads the two
    /// sides through weights of their own, so what it adds is not one side's
    /// the negative of the other's.
    #[test]
    fn material_stays_counted_and_the_eval_stays_antisymmetric() {
        for fen in fens::CORE {
            let mut board = Board::from_fen(fen).unwrap();
            for m in &board.generate_moves() {
                if board.make_move(m) {
                    let (white, black) = board.material_value();
                    assert_eq!(
                        board.eval.material,
                        white as i32 - black as i32,
                        "{} in {}",
                        m,
                        fen
                    );
                    let score = without_net(&board);
                    board.active_color = !board.active_color;
                    let passed = without_net(&board);
                    board.active_color = !board.active_color;
                    assert_eq!(score, -passed, "{} in {}", m, fen);
                    board.undo_move();
                }
            }
        }
    }

    /// The assertions above hold whichever way up the piece square tables are,
    /// because both colours read them the same way and the symmetry survives.
    /// These say which way is up, a colour at a time. The net is left out: it
    /// prices a pawn by the kings too, and on this board a pawn on the
    /// seventh with the other king in front of it reads below one at home.
    #[test]
    fn a_pawn_is_worth_more_the_closer_it_is_to_promoting() {
        for (advanced, home) in [
            (
                "4k3/4P3/8/8/8/8/8/4K3 w - - 0 1",
                "4k3/8/8/8/8/8/4P3/4K3 w - - 0 1",
            ),
            (
                "4k3/8/8/8/8/8/4p3/4K3 b - - 0 1",
                "4k3/4p3/8/8/8/8/8/4K3 b - - 0 1",
            ),
        ] {
            let advanced = Board::from_fen(advanced).unwrap();
            let home = Board::from_fen(home).unwrap();
            assert!(
                without_net(&advanced) > without_net(&home),
                "the advanced pawn scored {} and the one at home {}",
                without_net(&advanced),
                without_net(&home)
            );
        }
    }

    /// Material that cannot mate scores zero from either side. The figures in
    /// the comments are what the evaluation returned before the rule; the
    /// search played every one of them as a win.
    #[test]
    fn material_that_cannot_mate_scores_zero() {
        for fen in [
            "8/8/8/8/8/4k3/8/4K1N1 w - - 0 1", // a knight, read as +320 and a table
            "8/8/8/8/8/4k3/8/4K1N1 b - - 0 1",
            "8/8/8/8/8/4k3/8/4KB2 w - - 0 1", // a bishop, +320 and a table
            "8/8/8/8/8/4k3/8/4KB2 b - - 0 1",
            "8/8/8/8/8/4k3/8/4K1NN w - - 0 1", // two knights, +640 and a table
            "8/8/8/8/8/4k3/8/4K1NN b - - 0 1",
            "4k3/8/8/8/4K3/8/8/8 w - - 0 1", // already zero, by cancellation
            "4k3/8/8/8/4K3/8/8/8 b - - 0 1",
            "4k3/8/8/8/8/B7/8/2B1K3 w - - 0 1",
            "4k3/8/8/8/8/B7/8/2B1K3 b - - 0 1",
            "3bk3/8/8/8/8/8/8/2B1K3 w - - 0 1",
            "3bk3/8/8/8/8/8/8/2B1K3 b - - 0 1",
        ] {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(eval(&board), 0, "{}", fen);
        }
    }

    /// The same signatures with a pawn on the board are outside the rule, so
    /// the test above cannot pass on a rule that answers zero for every
    /// pawnless position, or for every position at all.
    #[test]
    fn a_pawn_takes_a_position_out_of_the_rule() {
        for fen in [
            "8/8/8/4p3/8/4k3/8/4K1N1 w - - 0 1",
            "8/8/8/4p3/8/4k3/8/4KB2 w - - 0 1",
            "8/8/8/4p3/8/4k3/8/4K1NN w - - 0 1",
        ] {
            let board = Board::from_fen(fen).unwrap();
            assert_ne!(eval(&board), 0, "{}", fen);
        }
    }

    /// The point of tapering: the same king on the same square is scored
    /// differently depending on what is left on the board. Each pair below
    /// differs by the king's square and nothing else, material included, and
    /// the net is left out because it is not tapered, so the difference is what
    /// the phase weighs, and what is pinned is the direction the score moves
    /// in as the board empties, which a phase read the wrong way round would
    /// reverse.
    #[test]
    fn a_king_is_worth_more_in_the_middle_the_emptier_the_board() {
        // two king squares, e4 and g1, at three phases
        fn centre_over_corner(centre: &str, corner: &str) -> i32 {
            let read = |fen| without_net(&Board::from_fen(fen).unwrap());
            read(centre) - read(corner)
        }
        let opening = centre_over_corner(
            "rnbqkbnr/pppppppp/8/8/4K3/8/PPPPPPPP/RNBQ1B1R w kq - 0 1",
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQ1BKR w kq - 0 1",
        );
        // a rook a side, which is a phase of four out of twenty four
        let middlegame = centre_over_corner(
            "r3k3/8/8/8/4K3/8/8/R7 w q - 0 1",
            "r3k3/8/8/8/8/8/8/R5K1 w q - 0 1",
        );
        // a pawn a side, because two bare kings are drawn by material and
        // both fens would read zero. A pawn does not count towards the phase,
        // and the pawns stand on the same squares in both fens, away from
        // either king's files
        let ending = centre_over_corner(
            "4k3/p7/8/8/4K3/8/P7/8 w - - 0 1",
            "4k3/p7/8/8/8/8/P7/6K1 w - - 0 1",
        );
        assert!(
            opening < middlegame && middlegame < ending,
            "e4 over g1 scored {} in the opening, {} with a rook a side and {} bare",
            opening,
            middlegame,
            ending
        );
        assert!(opening < 0 && ending > 0, "{} then {}", opening, ending);
    }

    /// The colour mirror of a fen.
    fn mirrored(fen: &str) -> String {
        let fields: Vec<&str> = fen.split(' ').collect();
        let swap = |c: char| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c.to_ascii_uppercase()
            }
        };
        let board: Vec<String> = fields[0]
            .split('/')
            .rev()
            .map(|rank| rank.chars().map(swap).collect())
            .collect();
        let side = if fields[1] == "w" { "b" } else { "w" };
        let castling = if fields[2] == "-" {
            "-".to_string()
        } else {
            let mut rights: Vec<char> = fields[2].chars().map(swap).collect();
            rights.sort_by_key(|c| "KQkq".find(*c));
            rights.into_iter().collect()
        };
        let passant = match fields[3].as_bytes() {
            [file, b'3'] => format!("{}6", *file as char),
            [file, b'6'] => format!("{}3", *file as char),
            _ => fields[3].to_string(),
        };
        let mut out = vec![board.join("/"), side.to_string(), castling, passant];
        out.extend(fields[4..].iter().map(|f| f.to_string()));
        out.join(" ")
    }

    /// A position and its colour mirror score the same over every suite
    /// position, which needs the divide to truncate toward zero.
    #[test]
    fn a_mirrored_position_scores_the_same_across_the_suites() {
        for fen in suite_fens() {
            let board = Board::from_fen(&fen).unwrap();
            let mirror = Board::from_fen(&mirrored(&fen)).unwrap();
            assert_eq!(eval(&board), eval(&mirror), "{}", fen);
        }
    }

    /// Two plies deep from every bench and core position, each unmake gives
    /// the accumulator back. The board's unmake tests compare it as part of
    /// the whole board; this reaches a ply further over more positions.
    #[test]
    fn unmaking_a_move_restores_the_accumulator() {
        let mut fens: Vec<String> = fens::CORE.iter().map(|f| f.to_string()).collect();
        fens.extend(bench::positions().into_iter().map(|p| p.fen));
        for fen in fens {
            let mut board = Board::from_fen(&fen).unwrap();
            let root = board.eval;
            for play in &board.generate_moves() {
                if !board.make_move(play) {
                    continue;
                }
                let after = board.eval;
                for reply in &board.generate_moves() {
                    if board.make_move(reply) {
                        board.undo_move();
                        assert_eq!(board.eval, after, "{} then {}", fen, play);
                    }
                }
                board.undo_move();
                assert_eq!(board.eval, root, "{} then {}", fen, play);
            }
        }
    }
}
