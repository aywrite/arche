// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! The evaluation: what a position scores, and every number that opinion is
//! built from. The board hosts an [`Accumulator`] and tells it about each
//! piece placed, removed and moved; the search asks [`eval`] for the score. A
//! term cheap enough to keep incrementally belongs in the accumulator; one
//! computed at the leaf belongs in a module of its own beside this one.
//!
//! This file holds what the terms share, including [`TERMS`], the list the
//! tuner reads the leaf terms through. Each leaf term owns its counts, its
//! weights, and its memo's key and table width where it has one. Mobility and
//! the king attack zone are weighed here, in one shared walk.

mod bishop_knight;
mod cache;
pub(crate) mod factors;
mod king_attack;
mod mobility;
mod net;
mod passer_squares;
mod pawn_structure;
mod shelter;
mod tempo;

use cache::Cache;

use crate::bitboard::squares;
#[cfg(test)]
use crate::board::Board;
use crate::board::{Position, king_attacks, knight_attacks, pawn_attacks};
use crate::magic::MAGIC;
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
    /// The piece's factors from white's side and black's, added and
    /// subtracted, as `factors::Machine` keeps them.
    pub(crate) lanes: [[i16; factors::RANK]; 2],
    /// White's diagonal less black's.
    pub(crate) diagonal: [i32; factors::LIVE],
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
        lanes: [[0; factors::RANK]; 2],
        diagonal: [0; factors::LIVE],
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
            let white = factors::feature(Color::White, square as u8, piece, color);
            let black = factors::feature(Color::Black, square as u8, piece, color);
            let mut lane = 0;
            while lane < factors::RANK {
                let (w, b) = (factors::FACTORS[white][lane], factors::FACTORS[black][lane]);
                row.lanes[0][lane] = w.wrapping_add(b);
                row.lanes[1][lane] = w.wrapping_sub(b);
                lane += 1;
            }
            let mut slot = 0;
            while slot < factors::LIVE {
                row.diagonal[slot] =
                    factors::DIAGONAL[white][slot].wrapping_sub(factors::DIAGONAL[black][slot]);
                slot += 1;
            }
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

/// The material weight of one piece, which the board's seeding walk, the
/// delta margin in quiescence and the tuner read.
pub(crate) fn material(piece: Piece) -> u32 {
    MATERIAL[piece as usize]
}

/// What one piece leaves on the board, on the scale the taper is read at, for
/// the tuner's walk.
pub(crate) fn phase_weight(piece: Piece) -> i32 {
    PHASE_WEIGHTS[piece as usize]
}

/// One leaf term, as everything outside its own file sees it: what the tuner
/// needs to lay a term out, price it and read its coefficients off a
/// position. The evaluation does not go through here: [`sum`] names the walk
/// and the folds directly, so the hot path costs no indirect call.
pub(crate) struct Term {
    /// What the layout line calls the term, which is the name
    /// `scripts/tune.py` keys its bounds and its holds by.
    pub(crate) name: &'static str,
    /// How many counts the term is measured in, per side and per half of the
    /// taper. It occupies twice this in the weight vector, the midgame half
    /// first.
    pub(crate) width: usize,
    /// The packed weight pair of one count, read out of the live array rather
    /// than a copy of it.
    pub(crate) weight: fn(usize) -> i32,
    /// One side's counts, written into the first `width` entries of the
    /// slice.
    pub(crate) counts: fn(&Position, Color, &mut [i32]),
}

/// The leaf terms, in the order the weight vector holds them.
///
/// A term is appended, never inserted, so adding one moves no slot a fit has
/// been written against. `tune::SLOTS`, `Terms::of` and the run's layout line
/// all follow from this one list.
pub(crate) const TERMS: &[Term] = &[
    Term {
        name: "mobility",
        width: mobility::COUNTS,
        weight: mobility::weight,
        counts: mobility::counts,
    },
    Term {
        name: "shelter",
        width: shelter::COUNTS,
        weight: shelter::weight,
        counts: shelter::counts,
    },
    Term {
        name: "pawn_structure",
        width: pawn_structure::COUNTS,
        weight: pawn_structure::weight,
        counts: pawn_structure::counts,
    },
    Term {
        name: "king_attack",
        width: king_attack::COUNTS,
        weight: king_attack::weight,
        counts: king_attack::counts,
    },
    Term {
        name: "tempo",
        width: tempo::COUNTS,
        weight: tempo::weight,
        counts: tempo::counts,
    },
    Term {
        name: "passer_squares",
        width: passer_squares::COUNTS,
        weight: passer_squares::weight,
        counts: passer_squares::counts,
    },
];

/// The widest term, which is how long a buffer the tuner's walk needs to ask
/// any of them for its counts.
pub(crate) const WIDEST: usize = widest();

/// White's counts less black's, count by count, against `weights`, as a
/// packed pair on the scale the piece square pair is on. The shelter and the
/// pawn structure are read through it, and the tests read mobility and the
/// king attack zone through it to check the walk.
#[inline]
fn weigh<const N: usize>(weights: &[i32; N], white: [i32; N], black: [i32; N]) -> i32 {
    let mut packed = 0;
    for ((weight, white), black) in weights.iter().zip(white).zip(black) {
        packed += weight * (white - black);
    }
    packed
}

const fn widest() -> usize {
    let mut widest = 0;
    let mut index = 0;
    while index < TERMS.len() {
        if TERMS[index].width > widest {
            widest = TERMS[index].width;
        }
        index += 1;
    }
    widest
}

/// What the two remembered terms answer, asked of whatever the caller is
/// carrying, so the cached evaluation and the uncached one are one [`sum`]
/// rather than two kept saying the same thing. A term that learns to remember
/// itself is added into `tables` in each of the two below, and can share the
/// shelter's entry only if the shelter's key covers everything it reads.
trait Memo {
    /// The shelter and the pawn structure, added.
    fn tables(&mut self, board: &Position) -> i32;
    /// Both sides' passers on the squares [`passer_squares`] reads them on,
    /// which the pawns alone decide.
    fn passers(&mut self, board: &Position) -> u64;
}

/// The memo that remembers nothing, which is what [`eval`] hands the sum.
struct NoMemo;

impl Memo for NoMemo {
    #[inline]
    fn tables(&mut self, board: &Position) -> i32 {
        shelter::fold(board) + pawn_structure::fold(board)
    }

    #[inline]
    fn passers(&mut self, board: &Position) -> u64 {
        passer_squares::passers(board)
    }
}

/// What a searcher carries so that the two remembered terms are not computed
/// again at every leaf. One value, so a term that learns to remember itself
/// is a field here rather than a parameter everywhere a score is asked for.
///
/// The shelter's table holds the two terms added, under the shelter's key,
/// which covers everything either reads, so a hit there is the one probe.
/// The pawn table stays behind it: a key of the shelter's alone would
/// recompute the pawn structure on every king move, the half of the
/// shelter's key that term does not need. Measured on the fitted build.
///
/// The passed pawn squares read the pieces and are not remembered, but which
/// pawns they read is the pawns' alone, so that set has a table of its own
/// under the pawn key.
#[derive(Default)]
pub(crate) struct Caches {
    shelter: ShelterCache,
    pawns: PawnCache,
    passers: PasserCache,
}

/// The shelter's table, as wide as that term measured it wants.
type ShelterCache = Cache<{ 1 << shelter::CACHE_BITS }>;
/// The pawn structure's, on its own key and its own measurement.
type PawnCache = Cache<{ 1 << pawn_structure::CACHE_BITS }>;
/// The passers the passed pawn squares read, under the same key at the same
/// width as the pawn structure's.
type PasserCache = Cache<{ 1 << pawn_structure::CACHE_BITS }, u64>;

impl Memo for Caches {
    #[inline]
    fn tables(&mut self, board: &Position) -> i32 {
        let pawns = &mut self.pawns;
        self.shelter.get(shelter::key(board), || {
            shelter::fold(board) + pawns.get(board.pawn_key, || pawn_structure::fold(board))
        })
    }

    #[inline]
    fn passers(&mut self, board: &Position) -> u64 {
        self.passers
            .get(board.pawn_key, || passer_squares::passers(board))
    }
}

/// The score of the position from the side to move's point of view, with the
/// two remembered terms taken from `memo`.
///
/// The leaf terms are packed pairs on the accumulator's scale, summed before
/// the one divide in `Accumulator::score`. Mobility and the king attack zone
/// come off one walk over each side's pieces, [`attack_score`].
///
/// The king attack zone is behind [`king_attack::SCORED`]. llvm does not take
/// the walk out for a zero weight, so at a constant false the walk neither
/// counts nor weighs the ring.
///
/// The net's answer is added last, outside the taper.
///
/// Material that cannot mate reads zero before any of it, and the bishop and
/// knight mate has a term added after it, in [`minors_alone`]. Neither is a
/// sum over the weights, so `tune::run` turns such positions away. The net is
/// not asked where only minors are left, so the zero and the mate stay as they
/// are. The checks sit here rather than at the node because the late move gate, the tuner's
/// walk and the instruments all read this function.
#[inline]
fn sum(board: &Position, memo: &mut impl Memo) -> Score {
    if board.pawns() | board.rooks() | board.queens() == 0 {
        return minors_alone(board);
    }
    let pieces = board.occupied().count_ones();
    let net = board.eval.net.score(board.active_color, pieces) as Score;
    // wraps for a fen of more pieces than a game can have, as `terms` does
    terms(board, memo).wrapping_add(net)
}

/// The score with the net's answer left out, which is what the tuner's
/// weights are fitted on.
pub(crate) fn without_net(board: &Position) -> Score {
    if board.pawns() | board.rooks() | board.queens() == 0 {
        return minors_alone(board);
    }
    linear(board)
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
    linear(board) + (board.active_color.sign() * bishop_knight::fold(board)) as Score
}

/// The sum the tuner's rows state.
#[inline(always)]
fn terms(board: &Position, memo: &mut impl Memo) -> Score {
    // probed before the walk, where llvm had held the tables across it
    let tables = memo.tables(board);
    let walk =
        |color| attack_score::<{ mobility::SCORED_KINDS }, { king_attack::SCORED }>(board, color);
    // read at the leaf: it reads the pieces, which no memo here is keyed on
    let passers = if passer_squares::SCORED {
        passer_squares::fold(board, memo.passers(board))
    } else {
        0
    };
    let leaf = walk(Color::White) - walk(Color::Black) + tables + tempo::fold(board) + passers;
    board.eval.score(board.active_color, leaf)
}

/// One side's mobility and king attack zone as one packed pair, from one walk
/// over its knights, bishops, rooks and queens. Each piece's two counts are
/// weighed as they are read, so the walk carries one sum rather than a
/// counter per kind and term, sixteen with both sides inlined into [`sum`],
/// which spilled.
///
/// `KINDS` says which kinds mobility counts, as [`mobility::counted`] reads
/// it, and `RING` whether the ring is counted at all. A count not asked for
/// is not compiled and adds nothing.
///
/// A second statement of the two terms, on purpose. Each term keeps its own
/// `counts_of`, which the tuner reads, and
/// `the_shared_walk_counts_what_each_term_counts_alone` holds this walk to
/// their counts weighed.
///
/// Inlined by force, for the reason `mobility::counts_of` gives.
#[inline(always)]
fn attack_score<const KINDS: u8, const RING: bool>(board: &Position, color: Color) -> i32 {
    let occupied = board.occupied();
    let (ours, theirs) = board.sides(color);
    let scope = !(ours | pawn_attacks(board.pawns() & theirs, !color));
    let ring = if RING {
        king_attacks(board.king_index(!color))
    } else {
        0
    };
    let magic = &MAGIC;
    let mut packed = 0;
    let mut read = |index: usize, attacks: u64| {
        if mobility::counted(KINDS, index) {
            packed += mobility::weight(index) * (attacks & scope).count_ones() as i32;
        }
        if RING {
            packed += king_attack::weight(index) * (attacks & ring).count_ones() as i32;
        }
    };
    let walked = |index: usize| mobility::counted(KINDS, index) || RING;
    if walked(0) {
        for from in squares(board.knights() & ours) {
            read(0, knight_attacks(from));
        }
    }
    if walked(1) {
        for from in squares(board.bishops() & ours) {
            read(1, magic.get_diagonal_move(from, occupied));
        }
    }
    if walked(2) {
        for from in squares(board.rooks() & ours) {
            read(2, magic.get_straight_move(from, occupied));
        }
    }
    if walked(3) {
        for from in squares(board.queens() & ours) {
            read(
                3,
                magic.get_straight_move(from, occupied) | magic.get_diagonal_move(from, occupied),
            );
        }
    }
    packed
}

/// The score as the dot product of the weights that a tuner row states, before
/// anything [`sum`] does besides.
pub(crate) fn linear(board: &Position) -> Score {
    terms(board, &mut NoMemo)
}

/// The score with the shelter and the pawn structure computed every time, for
/// the tuner's walk, the instruments and the places in the search that want a
/// score of the position alone. None is hot enough for the difference between
/// the two doors to matter.
#[inline]
pub(crate) fn eval(board: &Position) -> Score {
    sum(board, &mut NoMemo)
}

/// The same score with those two terms taken from the searcher's caches.
///
/// Equal to [`eval`] for every position, which
/// `the_cache_answers_what_the_full_evaluation_does` holds the two to, so the
/// node counts do not move when the search calls this instead.
#[inline]
pub(crate) fn eval_cached(board: &Position, caches: &mut Caches) -> Score {
    sum(board, caches)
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
    /// The pair term's sums, which take no room when it is off.
    machine: factors::Machine,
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
        machine: factors::Machine::EMPTY,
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
        self.machine.count::<SET>(row);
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
        self.machine.relocate(left, arrived);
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
        recomputed.machine = factors::Machine::of(pieces_of(board));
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

    /// The score from `side`'s point of view.
    ///
    /// The piece square half is read at the phase the position is in, so a
    /// king walks out as the pieces come off rather than on the move that
    /// takes the last one. Material is not tapered: an endgame piece value is
    /// a constant added to that piece's endgame table, and the tables are the
    /// place to say it.
    ///
    /// `leaf` is the leaf terms summed, as a packed pair on the same scale.
    /// It joins the piece square pair before the interpolation, so the two
    /// share one divide. A second divide would answer a centipawn away
    /// wherever a numerator is negative and does not divide evenly, and
    /// `tune::reconstruct` folds a whole row with one.
    #[inline]
    fn score(&self, side: Color, leaf: i32) -> Score {
        let phase = self.phase();
        let tapered = self.psqt + leaf;
        let scaled =
            (mg_value(tapered) * phase + eg_value(tapered) * (TOTAL_PHASE - phase)) / TOTAL_PHASE;
        // the pair term is not tapered, so it joins material outside the
        // divide
        let eval = (self.material + scaled + self.machine.score()) as Score;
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
    use super::{
        Board, Caches, Memo, PawnCache, ShelterCache, TERMS, TOTAL_PHASE, eval, eval_cached,
        factors, king_attack, mobility, passer_squares, pawn_structure, pieces_of, shelter,
        suite_fens, tempo, weigh, without_net,
    };
    use crate::board::fens;
    use crate::misc::{Color, File, Piece, coordinate_to_index};
    use crate::psqt::{PieceSquareTables, eg_value, mg_value, pack};
    use pretty_assertions::assert_eq;
    use std::collections::{HashMap, HashSet};

    /// White's counts less black's, count by count, each half of the pair
    /// summed on its own. Every term's fold is this over its own counts and
    /// weights, and the terms' tests hold each fold to it, so the arithmetic
    /// is pinned here once. The weights differ from each other at both ends
    /// of the taper, so a count read into the wrong slot lands on a
    /// different number: the four differences between the halves are 9, -20,
    /// 8 and -12.
    #[test]
    fn weigh_reads_white_less_black_count_by_count() {
        const TRIAL: [i32; 4] = [pack(11, 2), pack(-7, 13), pack(3, -5), pack(29, 41)];
        const WHITE: [i32; 4] = [3, 2, 7, 10];
        const BLACK: [i32; 4] = [0, 7, 9, 9];
        let midgame: i32 = (0..4)
            .map(|i| mg_value(TRIAL[i]) * (WHITE[i] - BLACK[i]))
            .sum();
        let endgame: i32 = (0..4)
            .map(|i| eg_value(TRIAL[i]) * (WHITE[i] - BLACK[i]))
            .sum();
        assert_ne!(
            midgame, endgame,
            "the two halves would not tell a swap apart"
        );
        assert_ne!(midgame, 0, "black less white would answer the same here");
        let packed = weigh(&TRIAL, WHITE, BLACK);
        assert_eq!((mg_value(packed), eg_value(packed)), (midgame, endgame));
        assert_ne!(
            weigh(&TRIAL, [2, 3, 7, 10], BLACK),
            packed,
            "a permutation shows"
        );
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
    /// of the opponent's view of it but for the tempo. Handing over the move
    /// hands over the tempo, so the two views differ by twice its weight at
    /// the position's phase, and by a centipawn either way where the one
    /// divide truncates the two numerators differently. The net is left out:
    /// it reads the two sides through weights of their own, so what it adds is
    /// not one side's the negative of the other's.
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
                    let score = i32::from(without_net(&board));
                    board.active_color = !board.active_color;
                    let passed = i32::from(without_net(&board));
                    board.active_color = !board.active_color;
                    let phase = board.eval.phase();
                    let tempo = tempo::weight(0);
                    let twice = 2
                        * (mg_value(tempo) * phase + eg_value(tempo) * (TOTAL_PHASE - phase))
                        / TOTAL_PHASE;
                    let handed = score + passed;
                    // material that cannot mate scores zero from both sides
                    let expected = if board.drawn_by_material() { 0 } else { twice };
                    assert!(
                        (handed - expected).abs() <= 1,
                        "{} in {}: {} and {} from the other side",
                        m,
                        fen,
                        score,
                        passed
                    );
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

    /// The endgame half of what a white pawn is worth across the three terms
    /// that price a passer by where it stands: its square, the pawn structure
    /// and the passed pawn squares. `None` where the pawn is not free: a king
    /// on it or ahead of it on its file, or their king beside its stop. The
    /// kings' own table entries are left out, since both sides of a
    /// comparison have them.
    fn free_passer(pawn: u8, own_king: u8, their_king: u8) -> Option<i32> {
        let blocked = |king: u8| king % 8 == pawn % 8 && king >= pawn;
        let beside = |a: u8, b: u8| (a / 8).abs_diff(b / 8).max((a % 8).abs_diff(b % 8)) <= 1;
        if blocked(own_king) || blocked(their_king) || beside(their_king, pawn + 8) {
            return None;
        }
        let mut squares = [None; 64];
        squares[usize::from(pawn)] = Some('P');
        squares[usize::from(own_king)] = Some('K');
        squares[usize::from(their_king)] = Some('k');
        let ranks: Vec<String> = squares
            .chunks(8)
            .rev()
            .map(|rank| rank.iter().map(|s| s.unwrap_or('1')).collect())
            .collect();
        let board = Board::from_fen(&format!("{} b - - 0 1", ranks.join("/"))).unwrap();
        let square = PieceSquareTables::TABLES.get_value(pawn.into(), Piece::Pawn, Color::White);
        let squares = passer_squares::fold(&board, passer_squares::passers(&board));
        Some(eg_value(square + pawn_structure::fold(&board) + squares))
    }

    /// The least a free passer gains in the ending by standing a rank further
    /// on, from relative rank `from` counted from one, over every file and
    /// every placement of the two kings that leaves it free on both ranks,
    /// with how many placements that was.
    fn least_gain(from: u8) -> (i32, usize) {
        let mut least = i32::MAX;
        let mut read = 0;
        for pawn in (from - 1) * 8..from * 8 {
            for own_king in 0..64 {
                for their_king in 0..64 {
                    let apart = (own_king / 8u8).abs_diff(their_king / 8) > 1
                        || (own_king % 8u8).abs_diff(their_king % 8) > 1;
                    if !apart {
                        continue;
                    }
                    if let (Some(behind), Some(ahead)) = (
                        free_passer(pawn, own_king, their_king),
                        free_passer(pawn + 8, own_king, their_king),
                    ) {
                        least = least.min(ahead - behind);
                        read += 1;
                    }
                }
            }
        }
        (least, read)
    }

    /// A free passer is worth no less in the ending on the seventh than on
    /// the sixth, wherever the two kings stand. The terms were fitted one at
    /// a time and none of them is ordered on its own: the pawn structure's
    /// seventh is under its sixth, and the passed pawn squares pay the sixth
    /// more for a distant king. So the order is asked of the three together.
    /// It is exact at zero, which is what makes the free path's 89 the least
    /// weight that does it. The pair term and the king shelter also move with
    /// the pawn and are not in it. In the whole evaluation, before it had
    /// the net, 1,466 of the placements still fell, by up to 50.
    #[test]
    fn a_free_passer_on_the_seventh_is_worth_no_less_than_on_the_sixth() {
        let (least, read) = least_gain(6);
        assert_eq!(read, 23_852);
        assert_eq!(least, 0);
    }

    /// The same down the board, as the weights stand. Two steps still drop a
    /// little and are left as fitted. An a or h pawn loses 2 from the second
    /// to the third, both ranks the passed pawn squares do not read. From the
    /// fourth to the fifth, 302 of 21,510 placements lose up to 10, all with
    /// their king within two steps of the queening square: the pawn walks
    /// toward it and away from its own king, which is what those weights say.
    #[test]
    fn a_free_passer_gains_with_its_rank_but_for_two_small_drops() {
        assert_eq!(
            [2, 3, 4, 5].map(|rank| least_gain(rank).0),
            [-2, 1, -10, 41]
        );
    }

    /// The same order asked of the whole evaluation, for the bare pawn ending
    /// it was found in: a white pawn on d4 to d7 and the king on b2, by how
    /// far the other king stands from the queening square. The pair term is
    /// in this one, which the order above leaves out, so it holds for this
    /// file and this king and not for every placement.
    #[cfg_attr(
        feature = "machine-test",
        ignore = "the order is the fitted pair term's as well"
    )]
    #[test]
    fn the_evaluation_orders_the_free_d_pawn_by_rank_as_the_king_goes_away() {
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
            assert!(
                scores.is_sorted(),
                "the king {distance} steps from d8: {scores:?}"
            );
        }
    }

    /// Material that cannot mate scores zero from either side, through both
    /// entry points, since the search reads the cached one and the tuner and
    /// the instruments read the other. The figures in the
    /// comments are what the evaluation returned before the rule; the search
    /// played every one of them as a win.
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
            let mut caches = Caches::default();
            assert_eq!(eval(&board), 0, "{}", fen);
            assert_eq!(eval_cached(&board, &mut caches), 0, "{}", fen);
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
            let mut caches = Caches::default();
            assert_ne!(eval(&board), 0, "{}", fen);
            assert_eq!(eval_cached(&board, &mut caches), eval(&board), "{}", fen);
        }
    }

    /// The point of tapering: the same king on the same square is scored
    /// differently depending on what is left on the board. Each pair below
    /// differs by the king's square and nothing else, material included, and
    /// the pair term and the net are left out because they are not tapered, so
    /// the difference is what the phase weighs, and what is pinned is the
    /// direction the score moves in as the board empties, which a phase read
    /// the wrong way round would reverse.
    #[test]
    fn a_king_is_worth_more_in_the_middle_the_emptier_the_board() {
        // two king squares, e4 and g1, at three phases. The fitted pair term
        // prefers e4 behind a full board by about eighty centipawns, which
        // hid the opening's sign; it is white relative, as these scores are
        // with white to move
        fn tapered(fen: &str) -> i32 {
            let board = Board::from_fen(fen).unwrap();
            i32::from(without_net(&board)) - factors::Machine::of(pieces_of(&board)).score()
        }
        fn centre_over_corner(centre: &str, corner: &str) -> i32 {
            tapered(centre) - tapered(corner)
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

    /// A position and its reflection, colours swapped, have to score the same
    /// for whoever is to move. This does not catch the tables being upside down,
    /// since that happens to both colours at once, but it does catch one colour
    /// being changed without the other.
    #[test]
    fn a_mirrored_position_scores_the_same() {
        for (white, black) in [
            (
                "4k3/4P3/8/8/8/8/8/4K3 w - - 0 1",
                "4k3/8/8/8/8/8/4p3/4K3 b - - 0 1",
            ),
            (
                "4k3/8/8/8/8/8/8/R3K3 w - - 0 1",
                "r3k3/8/8/8/8/8/8/4K3 b - - 0 1",
            ),
            (
                "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1",
                "rnbqkbnr/pppp1ppp/8/4p3/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            ),
        ] {
            let white = Board::from_fen(white).unwrap();
            let black = Board::from_fen(black).unwrap();
            assert_eq!(eval(&white), eval(&black), "{} against {}", white, black);
        }
    }

    /// Mobility enters the numerator of the one interpolation rather than
    /// being tapered beside it. The position's piece square numerator is
    /// negative and does not divide by twenty four evenly, so a second divide
    /// would truncate each part on its own and answer a centipawn away.
    /// Nothing else pins this, and it is what `tune::reconstruct` folds a row
    /// with.
    #[test]
    fn mobility_joins_the_numerator_rather_than_being_tapered_beside_it() {
        let board = Board::from_fen("4k3/8/8/8/8/8/5P2/1N2K3 w - - 0 1").unwrap();
        let accumulator = board.eval;
        let phase = accumulator.phase();
        let mobility = pack(11, -1);
        let together = accumulator.psqt + mobility;
        let inside =
            (mg_value(together) * phase + eg_value(together) * (TOTAL_PHASE - phase)) / TOTAL_PHASE;
        let beside = (mg_value(accumulator.psqt) * phase
            + eg_value(accumulator.psqt) * (TOTAL_PHASE - phase))
            / TOTAL_PHASE
            + (mg_value(mobility) * phase + eg_value(mobility) * (TOTAL_PHASE - phase))
                / TOTAL_PHASE;
        assert_ne!(
            inside, beside,
            "the two divides agree here, so this position says nothing"
        );
        let material = accumulator.material;
        // the pair term is outside the divide, beside material
        assert_eq!(
            accumulator.score(Color::White, mobility),
            (material + inside + accumulator.machine.score()) as crate::misc::Score
        );
    }

    /// The searcher's caches and the keys a walk saw through them; the keys
    /// are what say whether the run evicted anything.
    #[derive(Default)]
    struct Walk {
        caches: Caches,
        shelter_keys: HashSet<u64>,
        pawn_keys: HashSet<u64>,
        counted: HashMap<u64, [[i32; pawn_structure::COUNTS]; 2]>,
        compared: usize,
    }

    impl Walk {
        /// What the pawn key claims, checked in the counts rather than the
        /// score: two positions under one key that disagree on the eight
        /// counts are one position handed the other's score, whatever the
        /// weights make that worth.
        fn note(&mut self, board: &Board) {
            let counts = [
                pawn_structure::counts_of(board, Color::White),
                pawn_structure::counts_of(board, Color::Black),
            ];
            if let Some(seen) = self.counted.insert(board.pawn_key, counts) {
                self.compared += 1;
                assert_eq!(
                    seen,
                    counts,
                    "two positions share a pawn key and not its counts, at {}",
                    board.to_fen()
                );
            }
        }
    }

    /// How many of `keys` there are and how many slots of a table of `slots`
    /// they land in. The second being the smaller says two keys shared a slot,
    /// so an entry was written over.
    fn filled(keys: &HashSet<u64>, slots: usize) -> (usize, usize) {
        let landed: HashSet<usize> = keys
            .iter()
            .map(|key| (*key as usize) & (slots - 1))
            .collect();
        (keys.len(), landed.len())
    }

    /// Every position reachable inside `budget` moves of `board`, scored both
    /// ways through the caches.
    fn walk(board: &Board, depth: usize, walked: &mut Walk, budget: &mut usize) {
        if depth == 0 || *budget == 0 {
            return;
        }
        for m in &board.generate_moves() {
            if *budget == 0 {
                break;
            }
            let mut played = board.clone();
            if !played.make_move(m) {
                continue;
            }
            *budget -= 1;
            walked.shelter_keys.insert(shelter::key(&played));
            walked.pawn_keys.insert(played.pawn_key);
            walked.note(&played);
            assert_eq!(
                eval_cached(&played, &mut walked.caches),
                eval(&played),
                "a cache and the evaluation part company at {}",
                played.to_fen()
            );
            walk(&played, depth - 1, walked, budget);
        }
    }

    /// The cache answers what the full evaluation does, position for
    /// position.
    ///
    /// A key missing something the term reads would hand one position's
    /// shelter to another, and nothing in a search would say so. The run has
    /// to evict as well as write and read, and counting the positions does not
    /// say it happened, since far fewer keys than positions reach the table:
    /// what says it is two keys sharing a slot, which the test asserts.
    ///
    /// `Walk::note` carries the same claim in the counts rather than the
    /// score, because two wrong counts whose weights cancel would pass the
    /// score and fail the note.
    #[test]
    fn the_cache_answers_what_the_full_evaluation_does() {
        let mut walked = Walk::default();
        let mut budget = 4 * ShelterCache::SLOTS.max(PawnCache::SLOTS);
        for fen in fens::CORE {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(
                eval_cached(&board, &mut walked.caches),
                eval(&board),
                "{}",
                fen
            );
            walked.shelter_keys.insert(shelter::key(&board));
            walked.pawn_keys.insert(board.pawn_key);
            walked.note(&board);
            walk(&board, 3, &mut walked, &mut budget);
        }
        assert!(
            walked.compared > 0,
            "every pawn key here was seen once, so no two positions were held against each other"
        );
        for (name, keys, slots) in [
            ("shelter", &walked.shelter_keys, ShelterCache::SLOTS),
            ("pawn", &walked.pawn_keys, PawnCache::SLOTS),
        ] {
            let (keys, landed) = filled(keys, slots);
            assert!(
                keys > landed,
                "{} keys over {} slots of the {} cache, so no slot was written twice and nothing was evicted",
                keys,
                landed,
                name
            );
        }
    }

    /// A king move leaves the pawn key alone and moves the shelter key, which
    /// is the difference between the two caches and why the pawn structure
    /// could be cached in the commit that introduced it.
    ///
    /// The shelter's table holds the two terms added and the pawn table the
    /// pawn structure, each under its own key. Both hold the position before
    /// the move. After it the pawn table still answers, and the shelter's
    /// table has to fold the shelter again.
    #[test]
    fn a_king_move_keeps_the_pawn_entry_and_loses_the_shelter_one() {
        let board = Board::from_fen("4k3/pppppppp/8/8/8/8/PPPPPPPP/4K3 w - - 0 1").unwrap();
        let from = coordinate_to_index(1, File::E);
        let king = board
            .generate_moves()
            .into_iter()
            .find(|m| m.from == from)
            .expect("the king on e1 has a move here");
        let mut moved = board.clone();
        assert!(moved.make_move(&king));
        assert_eq!(moved.pawn_key, board.pawn_key);
        assert_ne!(shelter::key(&moved), shelter::key(&board));

        // an empty entry is key zero holding zero, so a pawn key of zero
        // would read as a hit wherever it landed
        assert_ne!(board.pawn_key, 0);
        let mut caches = Caches::default();
        let both = |board: &Board| shelter::fold(board) + pawn_structure::fold(board);
        assert_eq!(
            Memo::tables(&mut caches, &board),
            both(&board),
            "the first probe folds"
        );
        assert_eq!(
            caches.shelter.stored(shelter::key(&board)),
            Some(both(&board))
        );
        assert_eq!(
            caches.pawns.stored(board.pawn_key),
            Some(pawn_structure::fold(&board))
        );

        assert_eq!(
            caches.pawns.stored(moved.pawn_key),
            Some(pawn_structure::fold(&moved)),
            "the pawn table answers the position after the king move"
        );
        assert_eq!(
            caches.shelter.stored(shelter::key(&moved)),
            None,
            "and the shelter table does not"
        );
        assert_eq!(Memo::tables(&mut caches, &moved), both(&moved));
        assert_eq!(
            caches.shelter.stored(shelter::key(&moved)),
            Some(both(&moved))
        );
    }

    /// Every term the table names carries a width, a weight and a count
    /// helper that agree, and the helper fills every count the width claims,
    /// since a width that disagrees with the helper would move every slot
    /// after it. The buffer starts at `i32::MIN` and every entry the width
    /// names has to have been written over: a helper writing fewer entries
    /// than `width` leaves the rest where they stood, which a slice cannot
    /// catch, where one writing more panics.
    #[test]
    fn every_term_writes_the_counts_its_width_claims() {
        let board = Board::from_fen(fens::KIWIPETE).unwrap();
        let mut named: HashSet<&str> = HashSet::new();
        for term in TERMS {
            assert!(term.width > 0, "{} is measured in nothing", term.name);
            assert!(
                term.name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_')
            );
            assert!(named.insert(term.name), "two terms called {}", term.name);
            assert!(term.width <= super::WIDEST, "{} is wider", term.name);
            let mut counts = [i32::MIN; super::WIDEST];
            (term.counts)(&board, Color::White, &mut counts[..term.width]);
            assert!(
                counts[..term.width].iter().all(|c| *c != i32::MIN),
                "{} left a count its width claims unwritten",
                term.name
            );
            let priced = (0..term.width).any(|index| {
                mg_value((term.weight)(index)) != 0 || eg_value((term.weight)(index)) != 0
            });
            assert!(priced, "{} is worth nothing at either end", term.name);
        }
    }

    /// The table names the six leaf terms the sum adds. The sum is hand
    /// written rather than a walk over the table, so this is the one place
    /// the two lists are held against each other; a priced term in the table
    /// and not the sum would fail the tuner's identity, and this says which
    /// of the two is wrong.
    #[test]
    fn the_table_names_the_terms_the_sum_adds() {
        let names: Vec<&str> = TERMS.iter().map(|term| term.name).collect();
        assert_eq!(
            names,
            [
                "mobility",
                "shelter",
                "pawn_structure",
                "king_attack",
                "tempo",
                "passer_squares"
            ]
        );
        // two queens and a rook against none, a king in each corner and pawns
        // of both colours on six files, so that no one of the six folds to
        // nothing. The queen on a4 bears on d7 and e8 of the black king's
        // ring
        let board = Board::from_fen("3k4/P4p2/8/3P2p1/Q2P4/PP2p2p/1P6/1Q4KR w - - 0 1").unwrap();
        for (name, term) in [
            ("mobility", mobility::fold(&board)),
            ("shelter", shelter::fold(&board)),
            ("pawn structure", pawn_structure::fold(&board)),
            ("king attack", king_attack::fold(&board)),
            ("tempo", tempo::fold(&board)),
            (
                "passer squares",
                passer_squares::fold(&board, passer_squares::passers(&board)),
            ),
        ] {
            assert_ne!(term, 0, "{} is level here, so it says nothing", name);
        }
        let leaf = mobility::fold(&board)
            + shelter::fold(&board)
            + pawn_structure::fold(&board)
            + king_attack::fold(&board)
            + tempo::fold(&board)
            + passer_squares::fold(&board, passer_squares::passers(&board));
        assert_eq!(
            without_net(&board),
            board.eval.score(board.active_color, leaf)
        );
    }

    /// Holds [`super::attack_score`] to [`mobility::counts_of`] and
    /// [`king_attack::counts_of`] weighed, on one position, for both colours,
    /// with and without each skip. The term tests call this on their hand
    /// count positions.
    pub(super) fn the_shared_walk_agrees(board: &Board, why: &str) {
        fn held<const KINDS: u8, const RING: bool>(board: &Board, color: Color, why: &str) {
            let scope = mobility::counts_of::<{ mobility::ALL_KINDS }>(board, color);
            let ring = king_attack::counts_of(board, color);
            let expected: i32 = (0..mobility::COUNTS)
                .map(|index| {
                    let scoped = if mobility::counted(KINDS, index) {
                        mobility::weight(index) * scope[index]
                    } else {
                        0
                    };
                    let bearing = if RING {
                        king_attack::weight(index) * ring[index]
                    } else {
                        0
                    };
                    scoped + bearing
                })
                .sum();
            assert_eq!(
                super::attack_score::<KINDS, RING>(board, color),
                expected,
                "{} for {:?}, counting kinds {:04b} and the ring {}",
                why,
                color,
                KINDS,
                RING
            );
        }
        for color in [Color::White, Color::Black] {
            held::<{ mobility::ALL_KINDS }, true>(board, color, why);
            held::<{ mobility::SCORED_KINDS }, { king_attack::SCORED }>(board, color, why);
            held::<0b0101, false>(board, color, why);
            held::<0b1010, true>(board, color, why);
            held::<0, false>(board, color, why);
        }
    }

    /// The walk the sum reads mobility and the king attack zone off answers
    /// what the two terms' own counts answer, on every position of the bench,
    /// tactical and strategic suites and the shared fens. The tuner's
    /// identity holds the two together only at the live constants and only
    /// as white less black; this holds each side alone, against each term's
    /// own counts, and under the skips.
    #[test]
    fn the_shared_walk_counts_what_each_term_counts_alone() {
        let fens = suite_fens();
        assert!(fens.len() > 1_500, "{} positions", fens.len());
        for fen in fens {
            let board = Board::from_fen(&fen).unwrap_or_else(|e| panic!("{}: {}", fen, e));
            the_shared_walk_agrees(&board, &fen);
        }
    }
}
