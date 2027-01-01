// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! The order the search tries moves in: the table's move, the captures
//! `Board::see` prices as winning or even, the killers, the quiet moves by
//! history, and the losing captures last.
//!
//! The list is ordered in two stages. `order_split` sorts the table's move
//! and the captures and leaves the quiet moves in generated order between
//! the two capture bands. The search keys the quiet moves
//! (`key_quiets_and_pick`) only when it reaches the first of them, and
//! orders them only as far as it reads: the keying makes the first pick,
//! `pick` selects the next few, then `sort_rest` sorts what is left, or
//! once a shallow skip rule turns on, `keep_unskippable` keeps only the
//! moves it would still search. Where such a rule is already on when the
//! search reaches the quiets, `keep_and_order` keeps those moves first and
//! keys them alone. A node the reduction ledger watches has its
//! quiets sorted whole by `order_quiets` instead, and the two paths search
//! the same tree (the ledger's `recording_leaves_the_measured_search_where_it_was`
//! holds them to it). Generation order breaks every tie, since each key carries
//! the move's place in its low bits. The quiets are scored by the memories
//! as they stand when the search reaches them, so the node count tests pin
//! when the scoring happens as well as the order.
//!
//! Three memories carry across nodes: the killers, the quiet moves that cut
//! a node off at each distance from the root, and the two tables of the
//! history, how often each quiet move has cut off against how often it was
//! tried and did not. The butterfly table keys a move by its
//! squares alone, and the continuation table keys it by its piece and to
//! square under the move that reached the node, so a reply is scored
//! against what it replies to. A quiet's history is the two entries
//! summed. The search fills the memories, `SearchConfig::move_memory` says
//! whether a node consults them, and `SearchConfig::continuation_history`
//! whether the search tells the continuation table what it played.
//!
//! `the_bands_do_not_overlap` checks the constants. The root's
//! aborted-answer swap is sound only because the table's move sorts first,
//! so nothing may outrank that bonus at the root; the deepening loop says
//! why.

use crate::board::{MOVE_LIST_INLINE, MoveList, Position};
use crate::engine::MAX_PLY;
use crate::misc::{Color, Piece};
use crate::play::Play;

/// The table's move, ahead of every capture, even one whose swap loses
/// the king's whole price.
const TABLE_MOVE_BONUS: i64 = 1_000_000_000_000;
/// Where the winning and even captures start, above the killers, ordered
/// within the band by SEE. An even exchange still opens lines and forces
/// replies, so it ranks with the winners. A losing capture takes no base,
/// and its negative SEE carries it below every quiet move, least losing
/// first.
const WINNING_CAPTURE_BASE: i64 = 20_000_000;
/// The unit a point of SEE is counted in, leaving room under one point
/// for the MVV-LVA tiebreak between captures the swap prices alike.
const SEE_UNIT: i64 = 2_000;
/// The two killers, in the order they are tried. Both sit under the
/// smallest even capture, and above the quiet moves themselves.
const KILLER_BONUS: [i64; 2] = [9_000_000, 8_000_000];
/// The bound `gravitate` holds a history entry to, either way. A quiet
/// sums two entries, and twice the bound is still two orders under the
/// second killer, and under the least losing capture's `SEE_UNIT * 100`
/// less the largest tiebreak, so a marked down quiet stays ahead of every
/// losing capture on the spilled list path. `the_bands_do_not_overlap`
/// checks both.
const HISTORY_MAX: i32 = 8_192;

/// Most valuable victim: what taking each piece is worth.
const VICTIM_SCORES: [i64; 6] = [100, 250, 300, 400, 500, 1000];
/// Least valuable attacker: what taking it with each piece is worth.
const ATTACKER_SCORES: [i64; 6] = [6, 5, 4, 3, 2, 1];

/// How many low bits of a sort key hold the place the move was generated
/// in. Six, since a list wider than the buffer takes the other sort.
const PLACE_BITS: u32 = 6;
const PLACE_MASK: i64 = (1 << PLACE_BITS) - 1;
/// The widest a quiet's history can be either way: the butterfly entry and
/// the continuation entry, each held to `HISTORY_MAX`.
const QUIET_HISTORY_MAX: i32 = 2 * HISTORY_MAX;
/// The killers' ranks in the quiet run's 32 bit keys: the two just over
/// the summed history's bound, so the keys order as the 64 bit bonuses do.
const QUIET_KILLER: [i32; 2] = [QUIET_HISTORY_MAX + 2, QUIET_HISTORY_MAX + 1];
/// A quiet run's keys and a vector's width of padding after the run, which
/// `key_quiets` fills with `i32::MAX`.
const QUIET_KEYS: usize = MOVE_LIST_INLINE + 4;
/// The buffer's width has been moved before, and moving it past the place
/// field would reorder moves quietly.
const _: () = assert!(MOVE_LIST_INLINE <= 1 << PLACE_BITS);
/// A second bound, not the same one: a place has to fit the word of bits
/// the sort is handed as well, and widening the place field alone would
/// not widen that.
const _: () = assert!(MOVE_LIST_INLINE <= u64::BITS as usize);

/// Cutoffs against tries for each quiet move, by the side that played it
/// and the from and to squares (a butterfly table: the piece is not part
/// of the index, so two pieces that can make the same journey share an
/// entry). Signed, since a move tried more often than it cuts is worth
/// ordering behind one the search knows nothing about.
type History = [[[i32; 64]; 64]; 2];

/// The previous moves the continuation table keys by: each piece and to
/// square.
const CONTINUATION_PREVIOUS: usize = 6 * 64;
/// The least depth a node has to have left, any reduction and the check
/// extension included, to read the continuation table and to teach it. On
/// the games suite 65% of the quiets keyed are keyed at depth one, where
/// the order decides little, and the read is most of what the table costs
/// a node: at two the table costs 2.6% of the suite's instructions in
/// play against 5.1% read everywhere.
pub(crate) const CONTINUATION_MIN_DEPTH: u8 = 2;

/// One block of the continuation table: the entries of every piece and to
/// square under one previous move by one side, and a seventh row of zeros
/// that an empty from square reads, so the read needs no branch. Nothing
/// writes that row: an update needs a piece.
const CONTINUATION_BLOCK: usize = 7 * 64;
/// Under each side to move, a block for each previous move.
const CONTINUATION_LEN: usize = 2 * CONTINUATION_PREVIOUS * CONTINUATION_BLOCK;
/// What a node with no previous move reads in place of a block.
static NO_CONTINUATION: [i16; CONTINUATION_BLOCK] = [0; CONTINUATION_BLOCK];
/// What `line` holds at a ply whose move the table does not key: a pass,
/// or a search that does not tell the table what it played.
const NO_PREVIOUS: u16 = u16::MAX;
/// What a debug build leaves in `line` at a ply whose node wrote nothing
/// (`played_unread`). No piece and square packs to it, and
/// `continuation_base` asserts it never reads one.
const UNWRITTEN: u16 = u16::MAX - 1;

/// What `order` worked out about the list while it keyed it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Ordered {
    /// How many moves the front holds: the table's move, when the list
    /// has it, and the captures the swap prices as winning or even.
    pub(crate) front: usize,
    /// Where the table's move sorted, or none when the list does not
    /// hold it. The search plays that move before the list exists, so
    /// this is the place its loop passes over.
    pub(crate) table_at: Option<usize>,
    /// How many captures the swap prices as losing, at the end of the
    /// list. The quiet run is what lies between them and the front.
    pub(crate) losing: usize,
}

pub(crate) struct MoveOrdering {
    /// Scratch for the keys, reused by every sort rather than a five
    /// hundred byte local per list. No two uses are alive at once, since a
    /// sort finishes before the search recurses.
    keys: [i64; MOVE_LIST_INLINE],
    /// A copy of the list, read while the sorted order is written over it.
    sorted: [Play; MOVE_LIST_INLINE],
    /// The two most recent quiet cutoffs at each distance from the root.
    /// A killer not legal at the node reading it is simply not in that
    /// node's list.
    killers: [[Option<Play>; 2]; MAX_PLY as usize],
    /// Each ply's killers as the quiet keying compares them, written when
    /// a cutoff changes the killers and read at every keying.
    killer_keys: [KillerKeys; MAX_PLY as usize],
    history: History,
    /// The continuation table, cutoffs against tries as `history` keeps
    /// them, indexed by the side to move, the previous move's piece and to
    /// square, then this move's piece and to square. Sixteen bits, since
    /// an entry is held to `HISTORY_MAX`, so the table is 672 kilobytes and
    /// the block one node reads is 896 bytes.
    continuation: Box<[i16]>,
    /// The piece and to square of the move played at each ply, as the
    /// continuation table indexes a previous move, or `NO_PREVIOUS`. A node
    /// reads the entry one ply above its own.
    line: [u16; MAX_PLY as usize],
    /// The quiet run's packed keys at each ply, kept as the search picks
    /// from it, each beside its move: the key at a place of the run is the
    /// key of the move there. Per ply because the picking spans the node's
    /// child searches.
    quiet_keys: Box<[[i32; QUIET_KEYS]; MAX_PLY as usize]>,
}

impl MoveOrdering {
    pub(crate) fn new() -> Self {
        Self {
            keys: [0; MOVE_LIST_INLINE],
            sorted: [Play::NOWHERE; MOVE_LIST_INLINE],
            killers: [[None; 2]; MAX_PLY as usize],
            killer_keys: [KillerKeys::NONE; MAX_PLY as usize],
            history: [[[0; 64]; 64]; 2],
            continuation: vec![0; CONTINUATION_LEN].into_boxed_slice(),
            line: [NO_PREVIOUS; MAX_PLY as usize],
            quiet_keys: Box::new([[0; QUIET_KEYS]; MAX_PLY as usize]),
        }
    }

    /// Forget the three memories, and the line the continuation table is read
    /// under. Each `go` starts with this: the memories describe the tree
    /// being searched now, and the iterations of one deepening share them.
    pub(crate) fn forget(&mut self) {
        self.killers.fill([None; 2]);
        self.killer_keys.fill(KillerKeys::NONE);
        for side in self.history.iter_mut() {
            for from in side.iter_mut() {
                from.fill(0);
            }
        }
        self.continuation.fill(0);
        self.line.fill(NO_PREVIOUS);
    }

    /// The move about to be made at `ply` by a node with `depth` left, for
    /// the continuation table of the node it leads to. `mover` is the piece
    /// on the move's from square, read before the move is made. A parent at the
    /// table's least depth or under writes no move: its children are
    /// shallower than the least depth unless they are in check, and a child
    /// the check extension brings back up to it keys by the butterfly entry
    /// alone and teaches the table nothing.
    #[inline(always)]
    pub(crate) fn played(&mut self, mover: Option<Piece>, m: &Play, ply: usize, depth: u8) {
        if let Some(slot) = self.line.get_mut(ply) {
            *slot = if depth > CONTINUATION_MIN_DEPTH {
                mover.map_or(NO_PREVIOUS, |piece| piece_square(piece, m.to) as u16)
            } else {
                NO_PREVIOUS
            };
        }
    }

    /// A move made at `ply` by a node under `CONTINUATION_MIN_DEPTH`, which
    /// writes nothing: `played` would write that there is no move to key
    /// by, and no child of such a node is deep enough to read the entry.
    #[inline(always)]
    pub(crate) fn played_unread(&mut self, ply: usize) {
        if cfg!(debug_assertions) {
            if let Some(slot) = self.line.get_mut(ply) {
                *slot = UNWRITTEN;
            }
        }
    }

    /// A pass at `ply`, which leaves the node under it nothing to key by.
    #[inline(always)]
    pub(crate) fn passed(&mut self, ply: usize) {
        if let Some(slot) = self.line.get_mut(ply) {
            *slot = NO_PREVIOUS;
        }
    }

    /// Where the block a node at `ply` with `depth` left reads for `color`
    /// starts, or none at the root, under a move the line does not hold and
    /// under the table's least depth.
    #[inline(always)]
    fn continuation_base(&self, color: Color, ply: usize, depth: u8) -> Option<usize> {
        if depth < CONTINUATION_MIN_DEPTH {
            return None;
        }
        let previous = *self.line.get(ply.checked_sub(1)?)?;
        debug_assert_ne!(
            previous, UNWRITTEN,
            "a node read an entry its parent did not write"
        );
        (previous != NO_PREVIOUS).then(|| {
            (color as usize * CONTINUATION_PREVIOUS + usize::from(previous)) * CONTINUATION_BLOCK
        })
    }

    /// A move that cut a node off, `ply` from the root with `depth` left,
    /// and the moves the node made and searched before it. It becomes this
    /// ply's first killer. Its history entries gain the square of the depth
    /// and every quiet in `tried` loses the same: the maluses are the
    /// denominator a count of cutoffs lacks, without which an entry
    /// rewards a move for being ordered early. The continuation entries
    /// are taught only under a previous move the line holds, and `board`,
    /// the node's position, says which piece each move is.
    ///
    /// A capture is dropped, cutting or tried, since the swap orders the
    /// captures already. The caller passes the moves it has rather than
    /// sorting the quiets out first.
    pub(crate) fn cutoff<'a>(
        &mut self,
        board: &Position,
        color: Color,
        m: &Play,
        tried: impl IntoIterator<Item = &'a Play>,
        ply: usize,
        depth: u8,
    ) {
        debug_assert!(ply < MAX_PLY as usize, "no killers past the rail");
        if m.capture.is_some() {
            return;
        }
        let killers = &mut self.killers[ply];
        // the old first killer shifts down unless the move is already it,
        // which keeps one move out of both slots
        if killers[0] != Some(*m) {
            killers[1] = killers[0];
            killers[0] = Some(*m);
            self.killer_keys[ply].push(m);
        }
        // d², held to the bound: a step wider than the bound would carry
        // an entry past it. Only the rail plus a chain of check extensions
        // reaches such a depth, but both bands rest on the bound holding
        let bonus = (i32::from(depth) * i32::from(depth)).min(HISTORY_MAX);
        let base = self.continuation_base(color, ply, depth);
        for t in tried {
            if t.capture.is_none() {
                gravitate(
                    &mut self.history[color as usize][t.from as usize][t.to as usize],
                    -bonus,
                );
                self.continue_from(base, board, t, -bonus);
            }
        }
        gravitate(
            &mut self.history[color as usize][m.from as usize][m.to as usize],
            bonus,
        );
        self.continue_from(base, board, m, bonus);
    }

    /// One continuation entry's update, when the node has a block and the
    /// board a piece on the move's from square.
    #[inline(always)]
    fn continue_from(&mut self, base: Option<usize>, board: &Position, m: &Play, bonus: i32) {
        let (Some(base), Some(piece)) = (base, board.get_piece_index(m.from)) else {
            return;
        };
        let entry = &mut self.continuation[base + piece_square(piece, m.to)];
        let mut wide = i32::from(*entry);
        gravitate(&mut wide, bonus);
        *entry = wide as i16;
    }

    /// Test-only. Signed, so a side taught nothing and a side whose
    /// maluses outweigh its bonuses are told apart.
    #[cfg(test)]
    pub(crate) fn history_total(&self, color: Color) -> i64 {
        self.history[color as usize]
            .iter()
            .flatten()
            .map(|&e| i64::from(e))
            .sum()
    }

    /// Test-only: the side's entries below zero, which only a malus can
    /// produce, so this says the tried moves reached the table at all.
    #[cfg(test)]
    pub(crate) fn history_marked_down(&self, color: Color) -> usize {
        self.history[color as usize]
            .iter()
            .flatten()
            .filter(|&&e| e < 0)
            .count()
    }

    /// Test-only: the side's entries above zero, which only a cutoff's bonus
    /// can produce.
    #[cfg(test)]
    pub(crate) fn history_credited(&self, color: Color) -> usize {
        self.history[color as usize]
            .iter()
            .flatten()
            .filter(|&&e| e > 0)
            .count()
    }

    /// The killers standing at a ply, for the instruments' rows.
    pub(crate) fn killers_at(&self, ply: usize) -> [Option<Play>; 2] {
        self.killers[ply]
    }

    /// The butterfly table's score for one of `color`'s moves, read without
    /// teaching anything. The instruments read this one table: the
    /// continuation entry the order adds depends on the line, which their
    /// rows do not carry.
    pub(crate) fn history_score(&self, color: Color, m: &Play) -> i32 {
        self.history[color as usize][m.from as usize][m.to as usize]
    }

    /// The butterfly score of a quiet move, and none for a capture or a
    /// promotion: the memories score quiet moves alone.
    #[inline]
    pub(crate) fn quiet_history(&self, color: Color, m: &Play) -> Option<i32> {
        (m.capture.is_none() && m.promote.is_none()).then(|| self.history_score(color, m))
    }

    /// The first stage: the table's move, if there is one, then the
    /// winning and even captures, sorted, at the front of the list; the
    /// quiet moves behind them in generated order; the losing captures,
    /// sorted, at the end. The search keys the quiets only when it passes
    /// the front, so a node the front cuts off never scores a quiet move.
    ///
    /// The table's move keeps its bonus even when the search already
    /// played it: one it declined to play early is still in this list and
    /// still has to be tried first. `table_at` is where the loop passes
    /// over the one it did play.
    ///
    /// `ply` is the node's distance from the root when the quiet memories
    /// are consulted, and none when they are not (quiescence, the root,
    /// and every node under a configuration with `move_memory` off).
    ///
    /// Quiescence reads `front` for its losing capture skip, which needs
    /// every capture from there on to be one the swap priced as losing;
    /// the front holds no losing capture but the table's move. A list that
    /// spilled the buffer is ordered whole, memories included, and its
    /// whole length comes back as the front, which the skip reads as
    /// nothing to skip.
    ///
    /// The list has to be one a generator made, its captures first: this
    /// counts them from the head, and `order_split` is the same with the
    /// count given.
    pub(crate) fn order(
        &mut self,
        board: &Position,
        moves: &mut MoveList,
        table_move: Option<Play>,
        ply: Option<usize>,
        depth: u8,
    ) -> Ordered {
        let captures = moves.iter().take_while(|m| m.capture.is_some()).count();
        self.order_split(board, moves, captures, table_move, ply, depth)
    }

    /// `order` for a list whose first `captures` moves are its captures,
    /// each part in generated order, as the generators leave it. Only the
    /// captures are keyed: the quiets key zero and keep their order, so
    /// they move only as a block, behind the front and ahead of the losing
    /// captures, and around a quiet table's move taken out to the head.
    /// No capture keys what a quiet does, so this is the stable sort of
    /// the list in generated order.
    #[inline(always)]
    pub(crate) fn order_split(
        &mut self,
        board: &Position,
        moves: &mut MoveList,
        captures: usize,
        table_move: Option<Play>,
        ply: Option<usize>,
        depth: u8,
    ) -> Ordered {
        // no capture and no quiet table's move: nothing is keyed and nothing
        // moves, which 29% of the lists came to on the games suite
        // (376a2c5), so the call is not made
        let quiet_table_move = table_move.is_some_and(|m| m.capture.is_none());
        if captures == 0 && !quiet_table_move && moves.len() <= MOVE_LIST_INLINE {
            debug_assert_eq!(
                self.order_by_sort(board, &mut moves.clone(), table_move, ply, depth),
                Ordered {
                    front: 0,
                    table_at: None,
                    losing: 0,
                }
            );
            return Ordered {
                front: 0,
                table_at: None,
                losing: 0,
            };
        }
        self.order_keyed(board, moves, captures, table_move, ply, depth)
    }

    #[inline(never)]
    fn order_keyed(
        &mut self,
        board: &Position,
        moves: &mut MoveList,
        captures: usize,
        table_move: Option<Play>,
        ply: Option<usize>,
        depth: u8,
    ) -> Ordered {
        debug_assert!(moves[..captures].iter().all(|m| m.capture.is_some()));
        debug_assert!(moves[captures..].iter().all(|m| m.capture.is_none()));
        #[cfg(debug_assertions)]
        let expected = {
            let mut copy = moves.clone();
            let ordered = self.order_by_sort(board, &mut copy, table_move, ply, depth);
            (copy, ordered)
        };
        let ordered = self.order_split_inner(board, moves, captures, table_move, ply, depth);
        #[cfg(debug_assertions)]
        {
            assert_eq!(expected.1, ordered, "the split order's counts");
            assert_eq!(&expected.0[..], &moves[..], "the split order");
        }
        ordered
    }

    #[inline(always)]
    fn order_split_inner(
        &mut self,
        board: &Position,
        moves: &mut MoveList,
        captures: usize,
        table_move: Option<Play>,
        ply: Option<usize>,
        depth: u8,
    ) -> Ordered {
        if moves.len() > MOVE_LIST_INLINE {
            return self.order_by_sort(board, moves, table_move, ply, depth);
        }
        let len = moves.len();
        let keys = &mut self.keys;
        let mut front = 0;
        let mut table_at = None;
        for i in 0..captures {
            let m = &moves[i];
            let is_table_move = table_move == Some(*m);
            if is_table_move {
                table_at = Some(0);
            }
            let key = keyed(board, m, is_table_move, None);
            front += usize::from(key < 0);
            keys[i] = pack(key, i);
        }
        // a quiet table's move is found by its squares first, one compare
        // a quiet, and only then as a whole
        let mut quiet_table = None;
        if let Some(table_move) = table_move {
            if table_move.capture.is_none() {
                let squares = squares_of(&table_move);
                for (j, m) in moves.iter().enumerate().skip(captures) {
                    if squares_of(m) == squares && *m == table_move {
                        quiet_table = Some(j);
                        break;
                    }
                }
            }
        }
        let losing = captures - front;
        if captures == 0 && quiet_table.is_none() {
            return Ordered {
                front: 0,
                table_at: None,
                losing: 0,
            };
        }
        // a list of `FIXED_CAPTURES` or fewer is held in a small array and
        // placed by a fixed set of compares, so neither the copy nor the
        // ranking runs a loop whose end varies with the count. A slot past
        // the last capture repeats it, and writes it to its own place a
        // second time
        let few = (1..=FIXED_CAPTURES).contains(&captures);
        let mut held = [Play::NOWHERE; FIXED_CAPTURES];
        let sorted = &mut self.sorted;
        if few {
            for (j, slot) in held.iter_mut().enumerate() {
                *slot = moves[j.min(captures - 1)];
            }
        } else {
            sorted[..captures].copy_from_slice(&moves[..captures]);
        }
        // the head the front captures are written from: one place in when a
        // quiet table's move goes ahead of them
        let head = match quiet_table {
            None => {
                // quiescence's lists are mostly captures alone, with no
                // block to move
                if losing > 0 && captures < len {
                    moves.copy_within(captures..len, front);
                }
                0
            }
            Some(at) => {
                let table = moves[at];
                let before = at - captures;
                if captures != front + 1 {
                    moves.copy_within(captures..at, front + 1);
                }
                if losing > 0 {
                    moves.copy_within(at + 1..len, front + 1 + before);
                }
                moves[0] = table;
                table_at = Some(0);
                1
            }
        };
        // each capture straight to its place by rank: the count of the keys
        // under its own, which are distinct since each carries its place. A
        // rank under `front` is a front capture, behind the head; the rest
        // are the losing tail at the end of the list
        let gap = len - losing - head - front;
        if few {
            let mut padded = [i64::MAX; FIXED_CAPTURES];
            for (j, slot) in padded.iter_mut().enumerate() {
                *slot = if j < captures { keys[j] } else { i64::MAX };
            }
            for (i, held) in held.iter().enumerate() {
                let key = padded[i.min(captures - 1)];
                let rank = padded
                    .iter()
                    .map(|&other| usize::from(other < key))
                    .sum::<usize>();
                let place = head + rank + usize::from(rank >= front) * gap;
                moves[place] = *held;
            }
        } else {
            let keys = &keys[..captures];
            for (i, &key) in keys.iter().enumerate() {
                let rank = keys
                    .iter()
                    .map(|&other| usize::from(other < key))
                    .sum::<usize>();
                let place = head + rank + usize::from(rank >= front) * gap;
                moves[place] = sorted[i];
            }
        }
        Ordered {
            front: front + head,
            table_at,
            losing,
        }
    }

    /// A list that spilled the order's buffer, ordered whole in one stable
    /// sort with the memories read here: everything is front, and no losing
    /// capture is held back. `sort_by_cached_key` allocates on every call,
    /// which costs more than sorting a short list, so it is kept for these.
    /// The search calls it itself for a list that spilled before the node
    /// took its excluded move out, which is ordered as it was with the move
    /// in it.
    #[cold]
    #[inline(never)]
    pub(crate) fn order_whole(
        &mut self,
        board: &Position,
        moves: &mut MoveList,
        table_move: Option<Play>,
        ply: Option<usize>,
        depth: u8,
    ) -> Ordered {
        let quiet = ply.map(|ply| Quiet {
            killers: self.killers[ply],
            history: &self.history[board.active_color as usize],
            continuation: self
                .continuation_base(board.active_color, ply, depth)
                .map(|base| &self.continuation[base..base + CONTINUATION_BLOCK]),
            board,
        });
        moves.sort_by_cached_key(|m| keyed(board, m, table_move == Some(*m), quiet.as_ref()));
        // the same key orders this path, so the table's move is at
        // the head here too. It is rare enough to read the place off
        // the sorted list rather than carry it out of the closure
        let table_at = table_move
            .is_some_and(|table_move| moves.first() == Some(&table_move))
            .then_some(0);
        Ordered {
            front: moves.len(),
            table_at,
            losing: 0,
        }
    }

    /// The first stage as one stable sort over the whole list, whatever
    /// order it comes in: the spilled path, and the debug build's check of
    /// the split one.
    #[cold]
    #[inline(never)]
    fn order_by_sort(
        &mut self,
        board: &Position,
        moves: &mut MoveList,
        table_move: Option<Play>,
        ply: Option<usize>,
        depth: u8,
    ) -> Ordered {
        if moves.len() > MOVE_LIST_INLINE {
            return self.order_whole(board, moves, table_move, ply, depth);
        }
        let keys = &mut self.keys;
        let sorted = &mut self.sorted;
        // a quiet move keys zero, between the front (negative keys) and
        // the losing captures (positive)
        let mut front = 0;
        let mut scored = 0;
        let mut plain = 0;
        let mut table_at = None;
        for (i, m) in moves.iter().enumerate() {
            let is_table_move = table_move == Some(*m);
            let key = if is_table_move {
                // nothing else reaches its bonus, so it sorts to the head
                table_at = Some(0);
                keyed(board, m, true, None)
            } else if m.capture.is_some() {
                keyed(board, m, false, None)
            } else {
                0
            };
            if key == 0 {
                plain |= 1 << i;
            } else {
                front += usize::from(key < 0);
                keys[scored] = pack(key, i);
                scored += 1;
            }
        }
        sort_on_the_stack(moves, &mut keys[..scored], plain, front, sorted);
        if let Some(at) = table_at {
            debug_assert_eq!(
                Some(moves[at]),
                table_move,
                "the table's move did not sort to the place reported"
            );
        }
        // every key that is not negative is a losing capture: a quiet
        // move keys zero and is counted in `plain` rather than here
        Ordered {
            front,
            table_at,
            losing: scored - front,
        }
    }

    /// The second stage sorted whole, for a node the reduction ledger
    /// watches; every other node's quiets are ordered lazily with
    /// `key_quiets` and the three beside it. `rest` starts at the first
    /// move past the front, and `losing` is how many losing captures end
    /// it. The quiets are keyed killers first and the rest by history, so a
    /// move the history has marked down goes behind the quiets nothing is
    /// known about and still ahead of every losing capture.
    pub(crate) fn order_quiets(
        &mut self,
        board: &Position,
        rest: &mut [Play],
        losing: usize,
        ply: usize,
        depth: u8,
    ) {
        debug_assert!(ply < MAX_PLY as usize, "no killers past the rail");
        // `order` hands back the whole length of a list that spilled
        debug_assert!(
            rest.len() <= MOVE_LIST_INLINE,
            "the run has to fit the buffer"
        );
        let run = rest.len() - losing;
        // the subtraction rests on the bands, and this checks they hold
        debug_assert_eq!(
            run,
            rest.iter().take_while(|m| m.capture.is_none()).count(),
            "the quiet run does not end where the losing captures start"
        );
        let quiets = &mut rest[..run];
        let quiet = Quiet {
            killers: self.killers[ply],
            history: &self.history[board.active_color as usize],
            continuation: self
                .continuation_base(board.active_color, ply, depth)
                .map(|base| &self.continuation[base..base + CONTINUATION_BLOCK]),
            board,
        };
        let keys = &mut self.keys;
        let sorted = &mut self.sorted;
        let mut front = 0;
        let mut scored = 0;
        let mut plain = 0;
        for (i, m) in quiets.iter().enumerate() {
            let key = -quiet.bonus(m);
            if key == 0 {
                plain |= 1 << i;
            } else {
                // a marked down move keys positive and goes behind the
                // plain quiets
                front += usize::from(key < 0);
                keys[scored] = pack(key, i);
                scored += 1;
            }
        }
        sort_on_the_stack(quiets, &mut keys[..scored], plain, front, sorted);
    }
}

impl MoveOrdering {
    /// The second stage, keyed but not sorted: every quiet of the run gets
    /// its packed key, a zero key included, and the search takes them in
    /// order with `pick`, `sort_rest` and `keep_unskippable`. Returns the
    /// run's length. `pick` and `sort_rest` have to be handed exactly this
    /// run, since their vector forms read the padding after it.
    #[inline]
    pub(crate) fn key_quiets(
        &mut self,
        board: &Position,
        rest: &mut [Play],
        losing: usize,
        ply: usize,
        depth: u8,
    ) -> usize {
        self.key_run(board, rest, losing, ply, depth, false)
    }

    /// `key_quiets` and then `pick` at the run's first place, as one pass:
    /// the least key is kept as the keys are made, and a key just made
    /// holds its own place in its low bits, so the first pick scans
    /// nothing.
    #[inline]
    pub(crate) fn key_quiets_and_pick(
        &mut self,
        board: &Position,
        rest: &mut [Play],
        losing: usize,
        ply: usize,
        depth: u8,
    ) -> usize {
        self.key_run(board, rest, losing, ply, depth, true)
    }

    /// The keying behind `key_quiets` and `key_quiets_and_pick`, which
    /// differ in the one exchange at its end.
    #[inline(never)]
    fn key_run(
        &mut self,
        board: &Position,
        rest: &mut [Play],
        losing: usize,
        ply: usize,
        depth: u8,
        pick: bool,
    ) -> usize {
        let run = rest.len() - losing;
        let ranks = self.killer_keys[ply];
        #[cfg(debug_assertions)]
        assert_eq!(ranks, KillerKeys::of(self.killers[ply]));
        #[cfg(debug_assertions)]
        let killers = self.killers[ply];
        let mut least;
        let history = &self.history[board.active_color as usize];
        let continuation = self
            .continuation_base(board.active_color, ply, depth)
            .map(|base| &self.continuation[base..base + CONTINUATION_BLOCK]);
        // the zeros stand in where a node has no block
        let block = continuation.unwrap_or(&NO_CONTINUATION);
        let keys = &mut self.quiet_keys[ply];
        // a quiet is a killer when its squares, its promotion and its castle
        // flag are the killer's, which is the whole move for a quiet. Its
        // key is then the killer's rank, else its entries: three reads
        // under a block or one without. The history is read and never
        // written here
        let flat = history.as_flattened();
        // a node with no block keys the butterfly entries alone, in a loop
        // that reads nothing else
        if continuation.is_some() {
            let (fours, under) =
                key_fours::<true>(flat, block, board, &ranks, &rest[..run], &mut keys[..run]);
            least = under;
            for i in fours..run {
                let key = pack_quiet(ranks.entry::<true>(flat, block, board, &rest[i]), i);
                keys[i] = key;
                least = least.min(key);
            }
        } else {
            let (fours, under) =
                key_fours::<false>(flat, block, board, &ranks, &rest[..run], &mut keys[..run]);
            least = under;
            for i in fours..run {
                let key = pack_quiet(ranks.entry::<false>(flat, block, board, &rest[i]), i);
                keys[i] = key;
                least = least.min(key);
            }
        }
        keys[run..run + 4].fill(i32::MAX);
        #[cfg(debug_assertions)]
        {
            // every key against the 64 bit bonus
            let quiet = Quiet {
                killers,
                history: &self.history[board.active_color as usize],
                continuation,
                board,
            };
            for (i, m) in rest[..run].iter().enumerate() {
                let wide = pack(-quiet.bonus(m), i);
                let bonus = match -(wide >> PLACE_BITS) {
                    b if b == KILLER_BONUS[0] => QUIET_KILLER[0],
                    b if b == KILLER_BONUS[1] => QUIET_KILLER[1],
                    b => i32::try_from(b).expect("a history entry fits 32 bits"),
                };
                assert_eq!(keys[i], pack_quiet(bonus, i), "{m} at {i}");
            }
            assert_eq!(
                Some(least),
                keys[..run].iter().copied().min().or(Some(i32::MAX)),
                "the least key kept while keying"
            );
        }
        // the first pick: a key's low bits are the place it was made at
        if pick && run > 1 {
            let best = (least & PLACE_MASK as i32) as usize;
            debug_assert_eq!(
                Some(best),
                (0..run).min_by_key(|&j| keys[j]),
                "the first pick is not the least key"
            );
            keys.swap(0, best);
            rest.swap(0, best);
        }
        run
    }

    /// Put the best of the run's moves from `t` on at `t`. The keys are
    /// distinct, so the pick is the one the full sort would put there.
    // always inline: the compiler's choice here moves with unrelated changes
    // to the node, and the call costs more than the scan it holds
    #[inline(always)]
    pub(crate) fn pick(&mut self, run: &mut [Play], t: usize, ply: usize) {
        let keys = &mut self.quiet_keys[ply];
        let best = least_from(keys, t, run.len());
        debug_assert_eq!(
            Some(best),
            (t..run.len()).min_by_key(|&j| keys[j]),
            "the pick is not the least key"
        );
        keys.swap(t, best);
        run.swap(t, best);
    }

    /// Sort the run from `t` on whole. Each key from `t` on has to stand
    /// at its move's place, as the keying, the picks and the keepers leave
    /// them. The moves are read from a copy of the rest taken here and not
    /// at the keying, since most keyed runs are never sorted.
    #[inline(never)]
    pub(crate) fn sort_rest(&mut self, run: &mut [Play], t: usize, ply: usize) {
        let len = run.len();
        let held = &mut self.sorted;
        #[cfg(debug_assertions)]
        let expected = {
            let mut pairs: Vec<(i32, Play)> = self.quiet_keys[ply][t..len]
                .iter()
                .copied()
                .zip(run[t..].iter().copied())
                .collect();
            pairs.sort_unstable_by_key(|pair| pair.0);
            pairs
        };
        // a short rest goes by rank: a key's place is the count of the keys
        // under it. Nothing reads the keys after this, so they are left
        // unsorted
        if len - t <= RANK_SORT_MAX {
            let keys = &self.quiet_keys[ply];
            let rest = &mut run[t..];
            let held = &mut held[..rest.len()];
            held.copy_from_slice(rest);
            for (m, &key) in held.iter().zip(&keys[t..len]) {
                rest[keys_under(keys, key, t, len)] = *m;
            }
        } else {
            // a long one sorts its keys, and a key's low bits name the
            // place its move is held at
            let keys = &mut self.quiet_keys[ply][t..len];
            for (m, key) in run[t..].iter().zip(keys.iter()) {
                held[(key & PLACE_MASK as i32) as usize] = *m;
            }
            for i in 1..keys.len() {
                let k = keys[i];
                let mut j = i;
                while j > 0 && keys[j - 1] > k {
                    keys[j] = keys[j - 1];
                    j -= 1;
                }
                keys[j] = k;
            }
            for (slot, key) in run[t..].iter_mut().zip(keys.iter()) {
                *slot = held[(key & PLACE_MASK as i32) as usize];
            }
        }
        #[cfg(debug_assertions)]
        for (m, pair) in run[t..].iter().zip(&expected) {
            assert_eq!(*m, pair.1, "the sorted rest");
        }
    }

    /// A run no move has been taken from, with the moves `survives` accepts
    /// moved to its front in their order and those alone keyed and sorted:
    /// what `key_quiets` and then `keep_unskippable` leave there, without
    /// the keys of the moves dropped. A key carries its move's place in the
    /// run it was keyed in, and the kept moves stand in the order they had,
    /// so equal bonuses rank as they did. Returns where the kept moves end.
    #[inline(never)]
    pub(crate) fn keep_and_order(
        &mut self,
        board: &Position,
        run: &mut [Play],
        ply: usize,
        depth: u8,
        survives: impl Fn(&Play) -> bool,
    ) -> usize {
        #[cfg(debug_assertions)]
        let expected = kept_one_by_one(run, 0, &survives);
        let mut kept = 0;
        let mut left = surviving(run, 0, &survives);
        while left != 0 {
            let j = left.trailing_zeros() as usize;
            left &= left - 1;
            run.swap(kept, j);
            kept += 1;
        }
        #[cfg(debug_assertions)]
        assert_eq!(
            (&expected.0[..], expected.1),
            (&run[..], kept),
            "the kept run"
        );
        if kept > 1 {
            let run = &mut run[..kept];
            self.key_quiets(board, run, 0, ply, depth);
            self.sort_rest(run, 0, ply);
        }
        kept
    }

    /// Move the moves of the run from `t` on that `survives` accepts to the
    /// front of that part, in key order, and the rest behind them in any
    /// order. Returns where the survivors end.
    #[inline(never)]
    pub(crate) fn keep_unskippable(
        &mut self,
        run: &mut [Play],
        t: usize,
        ply: usize,
        survives: impl Fn(&Play) -> bool,
    ) -> usize {
        let keys = &mut self.quiet_keys[ply];
        // survivors to the front of [t..), carrying their keys
        #[cfg(debug_assertions)]
        let expected = kept_one_by_one(run, t, &survives);
        let mut kept = t;
        let mut left = surviving(run, t, &survives);
        while left != 0 {
            let j = left.trailing_zeros() as usize;
            left &= left - 1;
            keys.swap(kept, j);
            run.swap(kept, j);
            kept += 1;
        }
        #[cfg(debug_assertions)]
        assert_eq!(
            (&expected.0[..], expected.1),
            (&run[..], kept),
            "the kept run"
        );
        // the survivors in key order
        for i in t + 1..kept {
            let k = keys[i];
            let m = run[i];
            let mut j = i;
            while j > t && keys[j - 1] > k {
                keys[j] = keys[j - 1];
                run[j] = run[j - 1];
                j -= 1;
            }
            keys[j] = k;
            run[j] = m;
        }
        kept
    }
}

/// The moves of the run from `t` on that `survives` accepts, a bit a place.
/// The answers are taken in one pass that moves nothing, so the pass holds
/// only what the test reads, and the few survivors are moved after it.
#[inline(never)]
fn surviving(run: &[Play], t: usize, survives: &impl Fn(&Play) -> bool) -> u64 {
    debug_assert!(run.len() <= MOVE_LIST_INLINE);
    let mut bits = 0;
    for (j, m) in run.iter().enumerate().skip(t) {
        if survives(m) {
            bits |= 1 << (j & 63);
        }
    }
    bits
}

/// What the two keepers leave of the run before any sort, with each move
/// asked and moved in turn: the debug build's check of `surviving`.
#[cfg(debug_assertions)]
fn kept_one_by_one(
    run: &[Play],
    t: usize,
    survives: &impl Fn(&Play) -> bool,
) -> (Vec<Play>, usize) {
    let mut run = run.to_vec();
    let mut kept = t;
    for j in t..run.len() {
        let m = run[j];
        if survives(&m) {
            run.swap(kept, j);
            kept += 1;
        }
    }
    (run, kept)
}

/// What the memories say at one node: this ply's killers, the side to
/// move's half of the butterfly history, and the continuation block under
/// the move that reached the node, with the position it names pieces in.
struct Quiet<'a> {
    killers: [Option<Play>; 2],
    history: &'a [[i32; 64]; 64],
    continuation: Option<&'a [i16]>,
    board: &'a Position,
}

impl Quiet<'_> {
    /// What a quiet move is worth here: zero for a move nothing is known
    /// about, under zero for one tried more often than it has cut, and
    /// never past the capture bands either side.
    ///
    /// The squares are masked to six bits, measured to pay when this read
    /// keyed every quiet (docs/ROADMAP.md). Since 8f9dafe `key_quiets` makes
    /// that read and this one serves only the ledger's sort, a spilled list
    /// and the debug check. The write in `cutoff` keeps its check, which
    /// panics where a mask would read a different square.
    #[inline(always)]
    fn bonus(&self, m: &Play) -> i64 {
        if self.killers[0] == Some(*m) {
            return KILLER_BONUS[0];
        }
        if self.killers[1] == Some(*m) {
            return KILLER_BONUS[1];
        }
        let butterfly = self.history[(m.from & 63) as usize][(m.to & 63) as usize];
        let continued = self
            .continuation
            .map_or(0, |block| continued(block, self.board, m));
        i64::from(butterfly + continued)
    }
}

/// A piece and a square as one index into a continuation block, and as a
/// previous move's index into the blocks.
#[inline(always)]
fn piece_square(piece: Piece, to: u8) -> usize {
    (piece as usize) << 6 | usize::from(to & 63)
}

/// A quiet's entry in a node's continuation block. A move whose from
/// square is empty reads the zero row, which only a test's made up move
/// can do.
#[inline(always)]
fn continued(block: &[i16], board: &Position, m: &Play) -> i32 {
    continued_at(block, board, history_index(m))
}

/// The same read by the move's butterfly index, from times sixty four
/// plus to, which is what the vector keying holds.
#[inline(always)]
fn continued_at(block: &[i16], board: &Position, index: usize) -> i32 {
    let row = board
        .get_piece_index((index >> 6) as u8)
        .map_or(6, |piece| piece as usize);
    i32::from(block[row << 6 | index & 63])
}

/// A quiet's key: the bonus above its place, smallest first.
#[inline(always)]
fn pack_quiet(bonus: i32, place: usize) -> i32 {
    debug_assert!(place < 1 << PLACE_BITS, "a place has to fit its field");
    debug_assert!(
        bonus.abs() <= QUIET_HISTORY_MAX + 2,
        "the bonus outgrew its band"
    );
    place as i32 - (bonus << PLACE_BITS)
}

/// Where the least key of `keys[t..len]` stands. The keys are distinct and
/// the four after `len` are `i32::MAX`, so a lane that reads past the run
/// never records a place, and the one lane whose least is the whole run's
/// holds it.
#[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
#[inline(always)]
fn least_from(keys: &[i32; QUIET_KEYS], t: usize, len: usize) -> usize {
    use core::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_blendv_epi8, _mm_castsi128_ps, _mm_cmpeq_epi32,
        _mm_cmpgt_epi32, _mm_loadu_si128, _mm_min_epi32, _mm_movemask_ps, _mm_set1_epi32,
        _mm_setr_epi32, _mm_shuffle_epi32, _mm_storeu_si128,
    };
    assert!(t < len && len + 4 <= QUIET_KEYS);
    // SAFETY: the build enables sse4.1, which the cfg on this function
    // checks, every load starts under `len`, whose four lanes the assert
    // above keeps inside the array, and the one store fills `places`, which
    // is four lanes wide and needs no alignment
    unsafe {
        let at = |j: usize| _mm_loadu_si128(keys.as_ptr().add(j).cast::<__m128i>());
        // each lane keeps its least key and where it stood, so the place
        // comes out of the one pass rather than a second search for it
        let mut least = _mm_set1_epi32(i32::MAX);
        let mut place = _mm_set1_epi32(0);
        let first = t as i32;
        let mut here = _mm_setr_epi32(first, first + 1, first + 2, first + 3);
        let step = _mm_set1_epi32(4);
        let mut j = t;
        while j < len {
            let four = at(j);
            let lower = _mm_cmpgt_epi32(least, four);
            least = _mm_min_epi32(least, four);
            place = _mm_blendv_epi8(place, here, lower);
            here = _mm_add_epi32(here, step);
            j += 4;
        }
        let mut whole = _mm_min_epi32(least, _mm_shuffle_epi32::<0b01_00_11_10>(least));
        whole = _mm_min_epi32(whole, _mm_shuffle_epi32::<0b10_11_00_01>(whole));
        // the keys are distinct, so one lane holds the least
        let lane = _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(least, whole))).trailing_zeros()
            as usize;
        let mut places = [0i32; 4];
        _mm_storeu_si128(places.as_mut_ptr().cast::<__m128i>(), place);
        places[lane & 3] as usize
    }
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "sse4.1")))]
#[inline(always)]
fn least_from(keys: &[i32; QUIET_KEYS], t: usize, len: usize) -> usize {
    let mut best = t;
    let mut key = keys[t];
    for (j, &k) in keys[t + 1..len].iter().enumerate() {
        if k < key {
            key = k;
            best = t + 1 + j;
        }
    }
    best
}

/// Key the run's quiets four at a time, as far as whole fours go, by their
/// two history entries or a killer's rank, and return how many were keyed
/// and the least of their keys (`i32::MAX` for none). The entries are read
/// one by one; only the indexes are computed four at a time.
#[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
#[inline(always)]
fn key_fours<const CONTINUED: bool>(
    history: &[i32],
    block: &[i16],
    board: &Position,
    ranks: &KillerKeys,
    quiets: &[Play],
    keys: &mut [i32],
) -> (usize, i32) {
    use core::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_and_si128, _mm_blendv_epi8, _mm_cmpeq_epi32, _mm_cvtsi128_si32,
        _mm_extract_epi32, _mm_loadu_si128, _mm_maddubs_epi16, _mm_min_epi32, _mm_or_si128,
        _mm_set1_epi16, _mm_set1_epi32, _mm_setr_epi8, _mm_setr_epi32, _mm_shuffle_epi8,
        _mm_shuffle_epi32, _mm_slli_epi32, _mm_storeu_si128, _mm_sub_epi32,
    };
    // the moves are read as bytes, so a move has to be six of them with
    // no padding, and the squares are found where the compiler put them
    const _: () = assert!(size_of::<Play>() == 6);
    const _: () = assert!(align_of::<Play>() == 1);
    const F: i8 = CODE_BYTES[0] as i8;
    const T: i8 = CODE_BYTES[1] as i8;
    const P: i8 = CODE_BYTES[2] as i8;
    const C: i8 = CODE_BYTES[3] as i8;
    assert!(keys.len() >= quiets.len());
    assert!(history.len() == 64 * 64);
    let table = history.as_ptr();
    let mut i = 0;
    let least;
    // SAFETY: the cfg on this function checks that the build enables
    // sse4.1, which implies the ssse3 the byte shuffle and the multiply-add
    // need. Each step reads the 24 bytes of four moves of `quiets` (at the
    // first move and eight bytes on) and writes four keys, both inside the
    // slices while `i + 4` is within them; a move is six initialised bytes
    // (the asserts above). An index is a from square times 64 and a to
    // square, each masked to six bits, so under 4,096, the table's size
    unsafe {
        // each move's code, a lane a move: the first two moves' bytes from
        // the low sixteen, the other two from the sixteen that start eight
        // bytes in
        let low = _mm_setr_epi8(
            F,
            T,
            P,
            C,
            F + 6,
            T + 6,
            P + 6,
            C + 6,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
        );
        let high = _mm_setr_epi8(
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            -1,
            F + 4,
            T + 4,
            P + 4,
            C + 4,
            F + 10,
            T + 10,
            P + 10,
            C + 10,
        );
        // the two squares of each lane, six bits each
        let square = _mm_set1_epi32(0x3f3f);
        // from times 64 plus to, for each lane's low byte pair; the high
        // pair is masked to zero, so the lane is the index
        let weights = _mm_set1_epi16(0x0140);
        let four = _mm_set1_epi32(4);
        let killer_code = ranks.code.map(|code| _mm_set1_epi32(code as i32));
        let killer_rank = QUIET_KILLER.map(|rank| _mm_set1_epi32(rank));
        let mut place = _mm_setr_epi32(0, 1, 2, 3);
        let mut under = _mm_set1_epi32(i32::MAX);
        while i + 4 <= quiets.len() {
            let at = quiets.as_ptr().add(i).cast::<u8>();
            let first = _mm_loadu_si128(at.cast::<__m128i>());
            let last = _mm_loadu_si128(at.add(8).cast::<__m128i>());
            let code = _mm_or_si128(_mm_shuffle_epi8(first, low), _mm_shuffle_epi8(last, high));
            let index = _mm_maddubs_epi16(_mm_and_si128(code, square), weights);
            let lanes = [
                _mm_cvtsi128_si32(index) as usize,
                _mm_extract_epi32::<1>(index) as usize,
                _mm_extract_epi32::<2>(index) as usize,
                _mm_extract_epi32::<3>(index) as usize,
            ];
            let entry = |lane: usize| {
                if CONTINUED {
                    *table.add(lane) + continued_at(block, board, lane)
                } else {
                    *table.add(lane)
                }
            };
            let mut entries = _mm_setr_epi32(
                entry(lanes[0]),
                entry(lanes[1]),
                entry(lanes[2]),
                entry(lanes[3]),
            );
            // a lane whose code is a killer's takes the killer's rank; the
            // two killers are two moves, so no lane is both
            for k in (0..2).rev() {
                let is_killer = _mm_cmpeq_epi32(code, killer_code[k]);
                entries = _mm_blendv_epi8(entries, killer_rank[k], is_killer);
            }
            // the place less the entry above it, as `pack_quiet` makes it
            let key = _mm_sub_epi32(place, _mm_slli_epi32::<6>(entries));
            _mm_storeu_si128(keys.as_mut_ptr().add(i).cast::<__m128i>(), key);
            under = _mm_min_epi32(under, key);
            place = _mm_add_epi32(place, four);
            i += 4;
        }
        under = _mm_min_epi32(under, _mm_shuffle_epi32::<0b01_00_11_10>(under));
        under = _mm_min_epi32(under, _mm_shuffle_epi32::<0b10_11_00_01>(under));
        least = _mm_cvtsi128_si32(under);
    }
    (i, least)
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "sse4.1")))]
#[inline(always)]
fn key_fours<const CONTINUED: bool>(
    _: &[i32],
    _: &[i16],
    _: &Position,
    _: &KillerKeys,
    _: &[Play],
    _: &mut [i32],
) -> (usize, i32) {
    (0, i32::MAX)
}

/// Where the four bytes of a quiet's code stand in a move: the from square,
/// the to square, the promotion and the castle flag.
const CODE_BYTES: [usize; 4] = [
    core::mem::offset_of!(Play, from),
    core::mem::offset_of!(Play, to),
    core::mem::offset_of!(Play, promote),
    core::mem::offset_of!(Play, castle),
];

/// A quiet's code: its squares, its promotion and its castle flag as the
/// move holds them, a byte each. Two quiets with one code are one move,
/// since a quiet captures nothing and is not en passant.
#[inline(always)]
fn quiet_code(m: &Play) -> u32 {
    const _: () = assert!(size_of::<Play>() == 6);
    const _: () = assert!(align_of::<Play>() == 1);
    // SAFETY: a move is six fields of one byte each (the asserts above), so
    // it has no padding and every byte is initialised
    let bytes: [u8; 6] = unsafe { core::mem::transmute(*m) };
    u32::from_le_bytes(CODE_BYTES.map(|at| bytes[at]))
}

/// A code no quiet has: a castle flag is zero or one.
const NO_CODE: u32 = u32::MAX;

/// The two killers of a ply as the quiet keying reads them: each one's code
/// and the index its entry has in the side's history, flattened. An empty
/// slot holds a code and an index no move has, so nothing matches it. Each
/// keys at its `QUIET_KILLER` rank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KillerKeys {
    code: [u32; 2],
    index: [i32; 2],
}

/// Past every index a move can have.
const NO_KILLER: i32 = 64 * 64;

impl KillerKeys {
    const NONE: KillerKeys = KillerKeys {
        code: [NO_CODE; 2],
        index: [NO_KILLER; 2],
    };

    /// One killer's code and index. A move marked en passant is no quiet
    /// of any run, and takes the empty slot's.
    #[inline(always)]
    fn one(k: &Play) -> (u32, i32) {
        if k.en_passant || k.capture.is_some() {
            (NO_CODE, NO_KILLER)
        } else {
            (quiet_code(k), history_index(k) as i32)
        }
    }

    /// A new first killer: the old first shifts down, as the killers do.
    #[inline(always)]
    fn push(&mut self, m: &Play) {
        let (code, index) = Self::one(m);
        *self = KillerKeys {
            code: [code, self.code[0]],
            index: [index, self.index[0]],
        };
    }

    /// The keys of a ply's killers from the killers themselves, which is
    /// what the debug build holds the kept ones to.
    #[cfg(debug_assertions)]
    fn of(killers: [Option<Play>; 2]) -> Self {
        let one = |k: Option<Play>| k.map_or((NO_CODE, NO_KILLER), |k| Self::one(&k));
        let (first, second) = (one(killers[0]), one(killers[1]));
        Self {
            code: [first.0, second.0],
            index: [first.1, second.1],
        }
    }

    /// What a quiet keys at: a killer's rank when it is one, else its two
    /// entries. The index is compared first, since it is made for the read
    /// anyway, and the code only where it matches.
    #[inline(always)]
    fn entry<const CONTINUED: bool>(
        &self,
        history: &[i32],
        block: &[i16],
        board: &Position,
        m: &Play,
    ) -> i32 {
        let index = history_index(m);
        if index == self.index[0] as usize && quiet_code(m) == self.code[0] {
            QUIET_KILLER[0]
        } else if index == self.index[1] as usize && quiet_code(m) == self.code[1] {
            QUIET_KILLER[1]
        } else if CONTINUED {
            history[index] + continued_at(block, board, index)
        } else {
            history[index]
        }
    }
}

/// Where a move's entry sits in one side's history, flattened: the from
/// square times sixty four plus the to square. Both are masked to six
/// bits, which is what lets the compiler drop the bounds check.
#[inline(always)]
fn history_index(m: &Play) -> usize {
    usize::from(m.from & 63) << 6 | usize::from(m.to & 63)
}

/// How many captures `order_split_inner` places by a fixed set of compares
/// rather than by loops as long as the list.
const FIXED_CAPTURES: usize = 2;

/// How long a rest `sort_rest` orders by rank. The rank costs a compare
/// for every pair, which outgrows the insertion sort's shifts on a long run.
const RANK_SORT_MAX: usize = 24;

/// How many of `keys[t..len]` are under `key`. The four after `len` are
/// `i32::MAX`, which nothing is over.
#[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
#[inline(always)]
fn keys_under(keys: &[i32; QUIET_KEYS], key: i32, t: usize, len: usize) -> usize {
    use core::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_cmpgt_epi32, _mm_cvtsi128_si32, _mm_loadu_si128,
        _mm_set1_epi32, _mm_setzero_si128, _mm_shuffle_epi32, _mm_sub_epi32,
    };
    assert!(t < len && len + 4 <= QUIET_KEYS);
    // SAFETY: the build enables sse4.1, which the cfg on this function
    // checks, and every load starts under `len`, whose four lanes the
    // assert above keeps inside the array
    unsafe {
        let key = _mm_set1_epi32(key);
        let mut under = _mm_setzero_si128();
        let mut j = t;
        while j < len {
            let four = _mm_loadu_si128(keys.as_ptr().add(j).cast::<__m128i>());
            // a lane under the key compares as -1
            under = _mm_sub_epi32(under, _mm_cmpgt_epi32(key, four));
            j += 4;
        }
        under = _mm_add_epi32(under, _mm_shuffle_epi32::<0b01_00_11_10>(under));
        under = _mm_add_epi32(under, _mm_shuffle_epi32::<0b10_11_00_01>(under));
        _mm_cvtsi128_si32(under) as usize
    }
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "sse4.1")))]
#[inline(always)]
fn keys_under(keys: &[i32; QUIET_KEYS], key: i32, t: usize, len: usize) -> usize {
    keys[t..len].iter().filter(|&&k| k < key).count()
}

/// One update of a history entry: `entry += bonus - entry * |bonus| / MAX`.
/// The step shrinks as the entry nears the bound, so it never passes
/// `HISTORY_MAX` either way and rests at the bound times the net share of
/// its updates that were cutoffs: a rate rather than a count. The same
/// step ages the table, wearing an old cutoff away, which is why nothing
/// halves it.
#[inline]
fn gravitate(entry: &mut i32, bonus: i32) {
    debug_assert!(
        bonus.abs() <= HISTORY_MAX,
        "a step wider than the bound would carry an entry past it"
    );
    *entry += bonus - *entry * bonus.abs() / HISTORY_MAX;
}

/// What a move sorts by, smallest first: a capture by the swap, a quiet
/// move by the memories, and the table's move ahead of everything. The
/// caller says whether the move is the table's, having compared already.
#[inline(always)]
fn keyed(board: &Position, m: &Play, is_table_move: bool, quiet: Option<&Quiet<'_>>) -> i64 {
    let mut score = match m.capture {
        Some(victim) => capture_score(board, m, victim),
        None => match quiet {
            Some(quiet) => quiet.bonus(m),
            None => 0,
        },
    };
    if is_table_move {
        score += TABLE_MOVE_BONUS;
    }
    -score
}

/// Where a capture sorts: the swap's sign picks the band, the SEE value
/// orders within it, and MVV-LVA breaks ties between captures the swap
/// prices alike.
#[inline]
fn capture_score(board: &Position, m: &Play, victim: Piece) -> i64 {
    let see = i64::from(board.see(m));
    let score = see * SEE_UNIT + mvv_lva(board, m, victim);
    if see >= 0 {
        WINNING_CAPTURE_BASE + score
    } else {
        score
    }
}

/// Most valuable victim, least valuable attacker: take the biggest piece
/// with the smallest one first. The scores index by piece rather than
/// matching on it: a match compiled to an indirect jump per capture
/// scored, and the pieces arrive in no order a predictor can learn.
#[inline]
fn mvv_lva(board: &Position, m: &Play, victim: Piece) -> i64 {
    let Some(attacker) = board.get_piece_index(m.from) else {
        return 0;
    };
    VICTIM_SCORES[victim as usize] + ATTACKER_SCORES[attacker as usize]
}

/// A move's two squares in one word.
#[inline(always)]
fn squares_of(m: &Play) -> u16 {
    u16::from(m.from) | u16::from(m.to) << 8
}

/// A key with the place its move was generated in under it. Two moves of
/// equal worth then differ in these bits alone, so comparing packed keys
/// settles the tie the way a stable sort does, and the sort can carry the
/// moves without touching them. The sign survives the packing.
#[inline(always)]
fn pack(key: i64, place: usize) -> i64 {
    debug_assert!(place < 1 << PLACE_BITS, "a place has to fit its field");
    (key << PLACE_BITS) | place as i64
}

/// What sort_by_cached_key does, minus its allocation, for a list that
/// fits the buffer: a stable insertion sort over keys the caller computed
/// once each. `agrees_with_the_stable_sort_it_replaces` holds it to the
/// library sort's order.
///
/// Only the keys that are not zero are sorted. A stable sort leaves the
/// zero keys in generated order between the negative keys and the
/// positive ones, so the caller marks their places in `plain` and the
/// sorted keys go either side of them. In the first stage every quiet
/// keys zero, which is most of the list.
///
/// `front` is how many of the keys are negative.
///
/// Only the keys are shifted, since the place packed into each says which
/// move it belongs to; shifting the six byte moves as well cost four times
/// as much.
#[inline]
fn sort_on_the_stack(
    moves: &mut [Play],
    keys: &mut [i64],
    plain: u64,
    front: usize,
    sorted: &mut [Play; MOVE_LIST_INLINE],
) {
    let len = moves.len();
    debug_assert!(len <= MOVE_LIST_INLINE);
    debug_assert!(
        keys.len() + plain.count_ones() as usize == len,
        "every move is either keyed or marked plain, and not both"
    );
    debug_assert!(front <= keys.len(), "the front is part of the keys");
    // a list with nothing keyed is already in order, and one with a single
    // key is a rotation: the keyed move goes to the head or to the foot
    // and every other move keeps its place. Both are common and would pay
    // the whole copy below for nothing
    match keys.len() {
        0 => return,
        1 => {
            let place = (keys[0] & PLACE_MASK) as usize;
            if front == 1 {
                moves[..=place].rotate_right(1);
            } else {
                moves[place..].rotate_left(1);
            }
            return;
        }
        _ => {}
    }
    for i in 1..keys.len() {
        let k = keys[i];
        let mut j = i;
        while j > 0 && keys[j - 1] > k {
            keys[j] = keys[j - 1];
            j -= 1;
        }
        keys[j] = k;
    }
    sorted[..len].copy_from_slice(moves);
    for (slot, key) in moves[..front].iter_mut().zip(&keys[..front]) {
        *slot = sorted[(key & PLACE_MASK) as usize];
    }
    // the zero keyed places, in generated order. They come in runs, since
    // a generator emits a piece's quiet moves together, and a run is
    // copied whole
    let mut out = front;
    let mut rest = plain;
    while rest != 0 {
        let start = rest.trailing_zeros() as usize;
        // adding one at the run's foot carries through it and stops at
        // the first keyed place above it
        let past = rest & rest.wrapping_add(1 << start);
        let run = (rest ^ past).count_ones() as usize;
        moves[out..out + run].copy_from_slice(&sorted[start..start + run]);
        out += run;
        rest = past;
    }
    for (slot, key) in moves[out..].iter_mut().zip(&keys[front..]) {
        *slot = sorted[(key & PLACE_MASK) as usize];
    }
}

#[cfg(test)]
mod order {
    use super::{CONTINUATION_MIN_DEPTH, MoveOrdering, NO_PREVIOUS};
    use crate::board::Board;
    use crate::misc::Color;
    use crate::play::Play;

    // white to move: the pawn on e4 and the queen on h5 can both take the
    // queen on d5, and the queen can take the pawn on h7, which its king
    // defends
    const CAPTURES: &str = "rn5k/7p/8/3q3Q/4P3/8/8/6K1 w - - 0 1";

    // the two hundred move position with a knight added on c3, so that
    // taking the pawn on a2 loses (against the king alone the swap knows
    // a defended piece cannot be taken back). Long enough to spill the
    // buffer, which is the path where one sort orders the whole list
    const CROWDED: &str = "R6R/3Q4/1Q4Q1/4Q3/2Q4Q/Q1n2Q2/pp1Q4/kBNN1KB1 w - - 0 1";

    fn ordered(fen: &str, table_move: Option<Play>) -> Vec<Play> {
        ordered_by(fen, table_move, &mut MoveOrdering::new())
    }

    /// The same, ordered by an ordering the test has already taught
    /// something, and read at the ply that ordering was taught at.
    fn ordered_by(fen: &str, table_move: Option<Play>, ordering: &mut MoveOrdering) -> Vec<Play> {
        let board = Board::from_fen(fen).unwrap();
        let mut moves = board.generate_moves();
        let ordered = ordering.order(&board, &mut moves, table_move, Some(0), u8::MAX);
        let front = ordered.front;
        ordering.order_quiets(&board, &mut moves[front..], ordered.losing, 0, u8::MAX);
        moves.to_vec()
    }

    fn position_of(moves: &[Play], name: &str) -> usize {
        moves
            .iter()
            .position(|m| m.to_string() == name)
            .unwrap_or_else(|| panic!("{name} was not generated"))
    }

    fn named(moves: &[Play], name: &str) -> Play {
        moves[position_of(moves, name)]
    }

    fn quiets(moves: &[Play]) -> Vec<Play> {
        moves
            .iter()
            .filter(|m| m.capture.is_none())
            .copied()
            .collect()
    }

    // both takings of the queen win her clean, so their SEE agrees and
    // MVV-LVA breaks the tie: the smaller attacker first
    #[test]
    fn the_biggest_victim_and_the_smallest_attacker_go_first() {
        let moves = ordered(CAPTURES, None);
        assert_eq!(position_of(&moves, "e4d5"), 0);
        assert_eq!(position_of(&moves, "h5d5"), 1);
    }

    // the queen takes a pawn its king defends, which the swap prices at a
    // pawn for a queen: behind every quiet move, history or none
    #[test]
    fn a_losing_capture_waits_behind_the_quiet_moves() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let taught = named(&board.generate_moves(), "g1f1");
        // taught at another ply, so it sorts by history and not as a killer
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &taught, &[], 1, 4);

        let moves = ordered_by(CAPTURES, None, &mut ordering);
        let losing = position_of(&moves, "h5h7");
        assert!(losing > position_of(&moves, "g1f1"));
        for quiet in quiets(&moves) {
            assert!(losing > position_of(&moves, &quiet.to_string()));
        }
    }

    // a reply taught under one previous move ranks by both entries under
    // that move, and by the butterfly entry alone under another move or
    // after a pass. Read at a ply neither move was taught at, so neither is
    // a killer there, and on both the sorted and the keyed path
    #[test]
    fn a_reply_is_ranked_by_the_move_it_replies_to() {
        let board = Board::new();
        let generated = board.generate_moves();
        let (plain, reply) = (named(&generated, "a2a3"), named(&generated, "h2h3"));
        let (asked, other) = (named(&generated, "g1f3"), named(&generated, "b1c3"));
        let mut ordering = MoveOrdering::new();
        // 25 in the butterfly table alone, since the root has no previous move
        ordering.cutoff(&board, Color::White, &plain, &[], 0, 5);
        // 16 in each table, under the knight's move to f3
        ordering.played(board.get_piece_index(asked.from), &asked, 0, u8::MAX);
        ordering.cutoff(&board, Color::White, &reply, &[], 1, 4);
        let mut first = |previous: Option<&Play>, depth: u8| {
            match previous {
                Some(previous) => {
                    ordering.played(board.get_piece_index(previous.from), previous, 2, u8::MAX);
                }
                None => ordering.passed(2),
            }
            let mut sorted = generated.clone();
            ordering.order_quiets(&board, &mut sorted[..], 0, 3, depth);
            let mut keyed = generated.clone();
            let run = ordering.key_quiets(&board, &mut keyed[..], 0, 3, depth);
            ordering.sort_rest(&mut keyed[..run], 0, 3);
            assert_eq!(&sorted[..], &keyed[..], "the two paths disagree");
            sorted[0]
        };
        assert_eq!(first(Some(&asked), u8::MAX), reply);
        assert_eq!(first(Some(&other), u8::MAX), plain);
        assert_eq!(first(None, u8::MAX), plain);
        // the table is read from its least depth and not under it
        assert_eq!(first(Some(&asked), CONTINUATION_MIN_DEPTH), reply);
        assert_eq!(first(Some(&asked), CONTINUATION_MIN_DEPTH - 1), plain);
    }

    // a node under the table's least depth teaches it nothing, and a node
    // at that depth is not told the move that reached its children
    #[test]
    fn the_continuation_table_is_left_alone_under_its_least_depth() {
        let board = Board::new();
        let generated = board.generate_moves();
        let (asked, reply) = (named(&generated, "g1f3"), named(&generated, "h2h3"));
        let mut ordering = MoveOrdering::new();
        ordering.played(board.get_piece_index(asked.from), &asked, 0, u8::MAX);
        ordering.cutoff(
            &board,
            Color::White,
            &reply,
            &[],
            1,
            CONTINUATION_MIN_DEPTH - 1,
        );
        assert!(ordering.continuation.iter().all(|&entry| entry == 0));
        ordering.cutoff(&board, Color::White, &reply, &[], 1, CONTINUATION_MIN_DEPTH);
        assert!(ordering.continuation.iter().any(|&entry| entry != 0));
        ordering.played(
            board.get_piece_index(asked.from),
            &asked,
            0,
            CONTINUATION_MIN_DEPTH,
        );
        assert_eq!(ordering.line[0], NO_PREVIOUS);
        ordering.played(
            board.get_piece_index(asked.from),
            &asked,
            0,
            CONTINUATION_MIN_DEPTH + 1,
        );
        assert_ne!(ordering.line[0], NO_PREVIOUS);
    }

    // a rook for a rook: an even swap ranks with the winning captures,
    // above a killer, not with the losing ones
    #[test]
    fn an_even_capture_ranks_with_the_winners() {
        const ROOKS: &str = "3rr2k/8/8/8/8/8/8/4R2K w - - 0 1";
        let board = Board::from_fen(ROOKS).unwrap();
        let killer = named(&board.generate_moves(), "h1g1");
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &killer, &[], 0, 4);

        let moves = ordered_by(ROOKS, None, &mut ordering);
        assert!(position_of(&moves, "e1e8") < position_of(&moves, "h1g1"));
    }

    // the two takings of the queen, plus a table move whether it is a quiet
    // move or the losing capture itself. The same count with the memories
    // and without, since neither stage scores a capture by them
    #[test]
    fn the_front_is_the_tables_move_and_the_winning_captures() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let generated = board.generate_moves();
        for (table_move, ply) in [
            (None, Some(0)),
            (None, None),
            (Some("e4e5"), Some(0)),
            (Some("h5h7"), Some(0)),
            (Some("h5h7"), None),
        ] {
            let table_move = table_move.map(|name| named(&generated, name));
            let mut moves = generated.clone();
            let ordered = MoveOrdering::new().order(&board, &mut moves, table_move, ply, u8::MAX);
            let front = ordered.front;
            assert_eq!(front, 2 + usize::from(table_move.is_some()));
            // the place the search skips, which it plays without
            // generating and must not play again
            assert_eq!(ordered.table_at.map(|at| moves[at]), table_move);
            for (i, m) in moves.iter().enumerate() {
                let winning = m.capture.is_some() && board.see(m) >= 0;
                assert_eq!(i < front, winning || table_move == Some(*m), "{m} at {i}");
            }
        }
    }

    // every capture from the count on is one the swap prices as losing,
    // and no capture before it is, the table's move aside. A list that
    // spilled the buffer is ordered whole and its length comes back
    #[test]
    fn the_count_returned_is_where_the_losing_captures_start() {
        for (fen, table_move) in [
            (CAPTURES, None),
            (CAPTURES, Some("h5h7")),
            (CROWDED, None),
            (CROWDED, Some("c1a2")),
        ] {
            let board = Board::from_fen(fen).unwrap();
            let mut moves = board.generate_moves();
            let table_move = table_move.map(|name| named(&moves, name));
            let spilled = moves.len() > crate::board::MOVE_LIST_INLINE;
            assert_eq!(spilled, fen == CROWDED, "{fen}");
            let ordered = MoveOrdering::new().order(&board, &mut moves, table_move, None, u8::MAX);
            let front = ordered.front;
            assert_eq!(ordered.table_at.map(|at| moves[at]), table_move, "{fen}");
            if spilled {
                assert_eq!(front, moves.len(), "{fen}");
                continue;
            }
            let captures = moves
                .iter()
                .enumerate()
                .filter(|(_, m)| m.capture.is_some());
            for (i, m) in captures {
                let losing = board.see(m) < 0 && table_move != Some(*m);
                assert_eq!(i >= front, losing, "{fen}: {m} at {i}");
            }
            // the check above was not vacuous: something sorts ahead of the
            // band, and without a table move taking the loser out of it the
            // band is not empty
            assert!(front > 0, "{fen}");
            let band = moves[front..].iter().any(|m| m.capture.is_some());
            assert!(table_move.is_some() || band, "{fen}");
        }
    }

    // the least block there is to move: one quiet, which goes ahead of the
    // losing capture, behind a front or with none
    #[test]
    fn one_quiet_moves_up_ahead_of_a_losing_capture() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let generated = board.generate_moves();
        let [pawn, queen, losing, quiet] =
            ["e4d5", "h5d5", "h5h7", "g1f1"].map(|name| named(&generated, name));
        for front in [&[pawn, queen][..], &[]] {
            let mut moves = crate::board::MoveList::from_slice(front);
            moves.extend_from_slice(&[losing, quiet]);
            let ordered = MoveOrdering::new().order(&board, &mut moves, None, Some(0), u8::MAX);
            assert_eq!((ordered.front, ordered.losing), (front.len(), 1));
            assert_eq!(&moves[..front.len()], front);
            assert_eq!(&moves[front.len()..], &[quiet, losing]);
        }
    }

    // a quiet table move, with and without a killer bonus on top: the
    // root's aborted-answer swap rests on nothing outranking the table
    #[test]
    fn the_tables_move_goes_first_whether_or_not_a_killer_names_it() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let push = named(&board.generate_moves(), "e4e5");
        for killer in [false, true] {
            let mut ordering = MoveOrdering::new();
            if killer {
                ordering.cutoff(&board, Color::White, &push, &[], 0, 4);
            }
            let moves = ordered_by(CAPTURES, Some(push), &mut ordering);
            assert_eq!(moves[0], push, "killer {killer}");
            assert_eq!(position_of(&moves, "e4d5"), 1, "killer {killer}");
        }
    }

    #[test]
    fn quiet_moves_keep_the_order_they_were_generated_in() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let generated = quiets(&board.generate_moves());
        let sorted = quiets(&ordered(CAPTURES, None));
        assert_eq!(generated, sorted);
    }

    /// Filtering a run and keying what is kept leaves what keying the run
    /// and filtering it does, with equal histories ranked by generation
    /// order either way. Every third move is kept, with a killer and a
    /// history among the kept and the dropped.
    #[test]
    fn the_kept_quiets_keyed_alone_are_the_run_keyed_and_then_filtered() {
        let board = Board::new();
        let generated = board.generate_moves();
        let mut ordering = MoveOrdering::new();
        for (name, depth) in [("b1c3", 3), ("e2e4", 5), ("g1h3", 4), ("d2d3", 2)] {
            ordering.cutoff(
                &board,
                Color::White,
                &named(&generated, name),
                &[],
                0,
                depth,
            );
        }
        for keep in 0..3 {
            let survives = |m: &Play| (usize::from(m.from) + usize::from(m.to)) % 3 == keep;
            let mut whole = generated.clone();
            ordering.key_quiets(&board, &mut whole, 0, 0, 3);
            let kept = ordering.keep_unskippable(&mut whole, 0, 0, survives);
            let mut first = generated.clone();
            let kept_first = ordering.keep_and_order(&board, &mut first, 0, 3, survives);
            assert!(kept > 1 && kept < generated.len(), "keep {keep}");
            assert_eq!(&first[..kept_first], &whole[..kept], "keep {keep}");
        }
    }

    // a rest too long for the rank sort, taken after two picks, which have
    // moved two moves away from the places their keys were made at
    #[test]
    fn a_long_rest_sorts_as_the_whole_sort_does() {
        let board = Board::from_fen(crate::board::fens::KIWIPETE).unwrap();
        let generated = quiets(&board.generate_moves());
        assert!(generated.len() > super::RANK_SORT_MAX + 2);
        let mut ordering = MoveOrdering::new();
        for (name, depth) in [("a2a3", 3), ("e2d1", 5), ("h1f1", 4), ("f3g3", 2)] {
            let m = named(&generated, name);
            ordering.cutoff(&board, Color::White, &m, &[], 1, depth);
        }
        let mut sorted = generated.clone();
        ordering.order_quiets(&board, &mut sorted, 0, 0, 3);
        let mut picked = generated.clone();
        let run = ordering.key_quiets(&board, &mut picked, 0, 0, 3);
        for t in 0..2 {
            ordering.pick(&mut picked[..run], t, 0);
        }
        ordering.sort_rest(&mut picked[..run], 2, 0);
        assert_eq!(sorted, picked);
    }

    // the keying's own first pick against the keying and then the pick, on
    // runs of every length the fours and the tail split differently: with
    // nothing known (every key ties but for its place), with a history, and
    // with a killer its squares name and one they do not (the castle)
    #[test]
    fn the_first_pick_the_keying_makes_is_the_pick_at_the_first_place() {
        let board = Board::from_fen(crate::board::fens::KIWIPETE).unwrap();
        let generated = quiets(&board.generate_moves());
        let mut ordering = MoveOrdering::new();
        let mut taught = 0;
        for teach in [
            None,
            Some(("b2b3", 3)),
            Some(("e1g1", 4)),
            Some(("g2g4", 2)),
        ] {
            if let Some((name, depth)) = teach {
                let m = named(&generated, name);
                let tried: Vec<Play> = generated.iter().take(taught).copied().collect();
                ordering.cutoff(&board, Color::White, &m, &tried, 0, depth);
                taught += 3;
            }
            for len in 1..=generated.len() {
                for start in [0, generated.len() - len] {
                    let run = &generated[start..start + len];
                    let mut apart = run.to_vec();
                    ordering.key_quiets(&board, &mut apart, 0, 0, 3);
                    ordering.pick(&mut apart, 0, 0);
                    let keys = ordering.quiet_keys[0][..len].to_vec();
                    let mut fused = run.to_vec();
                    ordering.key_quiets_and_pick(&board, &mut fused, 0, 0, 3);
                    assert_eq!(apart, fused, "{len} from {start}");
                    assert_eq!(keys, ordering.quiet_keys[0][..len], "{len} from {start}");
                }
            }
        }
    }

    // a run of exactly two whose second move is the better one: the keying
    // brings it to the front, and its key with it
    #[test]
    fn the_keying_picks_the_second_of_a_run_of_two() {
        let board = Board::new();
        let generated = board.generate_moves();
        let (first, second) = (named(&generated, "a2a3"), named(&generated, "h2h3"));
        let mut ordering = MoveOrdering::new();
        // taught at another ply, so it ranks by its history
        ordering.cutoff(&board, Color::White, &second, &[], 1, 4);
        let mut run = [first, second];
        assert_eq!(ordering.key_quiets_and_pick(&board, &mut run, 0, 0, 3), 2);
        assert_eq!(run, [second, first]);
        let keys = &ordering.quiet_keys[0];
        assert_eq!(keys[..2], [1 - (16 << super::PLACE_BITS), 0]);
    }

    /// Every quiet of every position of the three suites, and of every
    /// position one move on from each: the shallow filter's answer, which a
    /// plain quiet takes from two bits of the node's check table, is the
    /// promotion test and the board's own check test.
    #[test]
    fn the_shallow_filter_keeps_the_promotions_and_the_checks() {
        let suites = [
            include_str!("../bench.epd"),
            include_str!("../tactics.epd"),
            include_str!("../strategy.epd"),
        ];
        let (mut asked, mut plain, mut kept) = (0, 0, 0);
        let mut ask = |board: &Board| {
            let info = board.check_info();
            for m in quiets(&board.generate_moves()) {
                let survives = crate::late_move::survives_shallow(board, &info, &m);
                assert_eq!(
                    survives,
                    m.promote.is_some() || board.gives_check(&m),
                    "{} {m}",
                    board.to_fen()
                );
                asked += 1;
                plain += usize::from(m.is_plain_quiet());
                kept += usize::from(survives);
            }
        };
        for line in suites.iter().flat_map(|s| s.lines()) {
            let fields: Vec<&str> = line.split_whitespace().take(4).collect();
            if fields.len() < 4 {
                continue;
            }
            let Ok(mut board) = Board::from_fen(&format!("{} 0 1", fields.join(" "))) else {
                continue;
            };
            ask(&board);
            for m in board.generate_moves().iter() {
                if board.make_move(m) {
                    ask(&board);
                    board.undo_move();
                }
            }
        }
        assert!(asked > 400_000, "only {asked} quiets were asked");
        assert!(kept > 10_000 && plain < asked, "{kept} kept, {plain} plain");
    }

    // the answers that are not the mover's own square: a shielding piece
    // that leaves its line and one that steps along it, toward the king
    // and away from it, a castle, whose check is the rook's, and a
    // promotion
    #[test]
    fn the_shallow_filter_answers_for_a_shield_a_castle_and_a_promotion() {
        let kept = |fen: &str, name: &str| {
            let board = Board::from_fen(fen).unwrap();
            let m = named(&board.generate_moves(), name);
            crate::late_move::survives_shallow(&board, &board.check_info(), &m)
        };
        const SHIELD: &str = "4k3/8/8/8/4B3/8/8/4RK2 w - - 0 1";
        assert!(kept(SHIELD, "e4b7"));
        const ALONG: &str = "4k3/8/8/8/4P3/8/8/4RK2 w - - 0 1";
        assert!(!kept(ALONG, "e4e5"));
        assert!(!kept(ALONG, "f1g1"));
        const AWAY: &str = "4R3/8/8/8/4P3/8/8/4k2K w - - 0 1";
        assert!(!kept(AWAY, "e4e5"));
        const CASTLE: &str = "5k2/8/8/8/8/8/8/4K2R w K - 0 1";
        assert!(kept(CASTLE, "e1g1"));
        const PUSH: &str = "8/P6k/8/8/8/8/8/K7 w - - 0 1";
        assert!(kept(PUSH, "a7a8n"));
        assert!(!kept(PUSH, "a1b1"));
    }

    #[test]
    fn a_killer_sorts_between_the_captures_and_the_other_quiet_moves() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let killer = named(&board.generate_moves(), "e4e5");
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &killer, &[], 0, 4);

        let moves = ordered_by(CAPTURES, None, &mut ordering);
        assert!(position_of(&moves, "e4e5") > position_of(&moves, "e4d5"));
        assert!(position_of(&moves, "e4e5") > position_of(&moves, "h5d5"));
        assert_eq!(quiets(&moves)[0], killer);
        assert!(position_of(&moves, "h5h7") > position_of(&moves, "e4e5"));
    }

    #[test]
    fn the_second_killer_waits_behind_the_first() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let generated = board.generate_moves();
        let first = named(&generated, "e4e5");
        let second = named(&generated, "g1f1");
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &second, &[], 0, 4);
        ordering.cutoff(&board, Color::White, &first, &[], 0, 4);

        let moves = quiets(&ordered_by(CAPTURES, None, &mut ordering));
        assert_eq!(moves[0], first);
        assert_eq!(moves[1], second);
    }

    #[test]
    fn history_orders_the_quiet_moves_no_killer_names() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let generated = quiets(&board.generate_moves());
        let last = *generated.last().expect("the position has quiet moves");
        assert_ne!(generated[0], last);
        // taught at another ply, so this ply's killers are empty and what
        // is left to order the two by is the history alone
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &generated[0], &[], 1, 1);
        ordering.cutoff(&board, Color::White, &last, &[], 1, 4);

        let moves = quiets(&ordered_by(CAPTURES, None, &mut ordering));
        assert_eq!(moves[0], last);
        assert_eq!(moves[1], generated[0]);
    }

    // the move that cut goes first, the moves tried before it go last, and
    // the quiets never asked keep their generated order in between. All of
    // them stay ahead of the losing capture
    #[test]
    fn the_moves_tried_before_a_cutoff_sort_behind_the_ones_it_never_asked() {
        let board = Board::from_fen(CAPTURES).unwrap();
        let generated = quiets(&board.generate_moves());
        let cut = *generated.last().expect("the position has quiet moves");
        let tried = [generated[0], generated[1]];
        let untouched = &generated[2..generated.len() - 1];
        assert!(!untouched.is_empty(), "there is a move to leave alone");

        // taught at another ply, so nothing here stands in a killer slot
        // and the history alone orders the band
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &cut, &tried, 1, 4);

        let moves = ordered_by(CAPTURES, None, &mut ordering);
        let mut expected = vec![cut];
        expected.extend_from_slice(untouched);
        expected.extend_from_slice(&tried);
        assert_eq!(quiets(&moves), expected);
        assert!(position_of(&moves, "h5h7") > position_of(&moves, &tried[1].to_string()));
    }

    // the same band on the spilled list path, where one sort orders the
    // quiets and the losing captures together and a marked down quiet keys
    // positive like a losing capture. What keeps the two apart is the
    // distance between twice `HISTORY_MAX` and the least losing capture's key
    #[test]
    fn a_marked_down_quiet_stays_ahead_of_the_losing_captures_on_a_spilled_list() {
        let board = Board::from_fen(CROWDED).unwrap();
        let generated = board.generate_moves();
        assert!(
            generated.len() > crate::board::MOVE_LIST_INLINE,
            "the list has to spill, or the second stage sorts the quiets instead"
        );
        let band = quiets(&generated);
        let (cut, marked) = (band[0], band[1]);

        // taught at another ply, so this ply's killers are empty and the
        // history alone orders the quiet moves
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &cut, &[marked], 1, 4);
        assert!(ordering.history_score(Color::White, &marked) < 0);

        let moves = ordered_by(CROWDED, None, &mut ordering);
        let at = |m: &Play| {
            moves
                .iter()
                .position(|x| x == m)
                .unwrap_or_else(|| panic!("{m} was not generated"))
        };
        let losing = moves
            .iter()
            .position(|m| m.capture.is_some() && board.see(m) < 0)
            .expect("the position has a losing capture");
        assert!(at(&marked) < losing, "a marked down quiet fell behind");
        for m in band.iter().filter(|m| **m != cut && **m != marked) {
            assert!(at(&cut) < at(m) && at(m) < at(&marked), "{m}");
        }
    }
}

#[cfg(test)]
mod memory {
    use super::QUIET_HISTORY_MAX;
    use super::SEE_UNIT;
    use super::{ATTACKER_SCORES, HISTORY_MAX, KILLER_BONUS, MoveOrdering, PLACE_BITS};
    use super::{TABLE_MOVE_BONUS, VICTIM_SCORES, WINNING_CAPTURE_BASE, gravitate};
    use crate::board::Board;
    use crate::board::SEE_VALUES;
    use crate::engine::MAX_PLY;
    use crate::misc::{Color, Piece};
    use crate::play::Play;

    fn quiet(from: u8, to: u8) -> Play {
        Play::new(from, to, None, None, false, false)
    }

    /// Every tiebreak `mvv_lva` can return, worked out from the tables it
    /// reads so that a table edited later is what this test reads.
    fn tiebreaks() -> Vec<i64> {
        let mut scores = Vec::new();
        for victim in VICTIM_SCORES {
            for attacker in ATTACKER_SCORES {
                scores.push(victim + attacker);
            }
        }
        scores
    }

    #[test]
    fn the_bands_do_not_overlap() {
        let ties = tiebreaks();
        let biggest = *ties.iter().max().expect("the tables are not empty");
        let smallest = *ties.iter().min().expect("the tables are not empty");
        // the tiebreak stays inside one point of SEE and never turns a
        // losing capture positive
        assert!(0 < smallest && biggest < SEE_UNIT);
        assert!(-SEE_UNIT + biggest < 0);

        // the swap never wins more than the first victim, a queen at most,
        // and never loses more than the king's price
        let best_swap = i64::from(SEE_VALUES[Piece::Queen as usize]);
        let worst_swap = -i64::from(SEE_VALUES[Piece::King as usize]);
        let best_capture = WINNING_CAPTURE_BASE + best_swap * SEE_UNIT + biggest;
        let worst_capture = worst_swap * SEE_UNIT + smallest;

        // the table's move ahead of the best capture even when it is itself
        // the worst, which the root's aborted answer swap rests on
        assert!(TABLE_MOVE_BONUS + worst_capture > best_capture);
        // the winning and even captures above the killers, the killers in
        // order above the history
        assert!(WINNING_CAPTURE_BASE + smallest > KILLER_BONUS[0]);
        assert!(KILLER_BONUS[0] > KILLER_BONUS[1]);
        assert!(KILLER_BONUS[1] > i64::from(QUIET_HISTORY_MAX));

        // the other side of the history's band: a losing capture loses a
        // pawn at least, so the best it can key is that swap with the
        // largest tiebreak on top, and the worst a quiet can key is both
        // tables' bound. The quiet has to stay ahead on the spilled list path
        let least_losing = -i64::from(SEE_VALUES[Piece::Pawn as usize]) * SEE_UNIT + biggest;
        assert!(-i64::from(QUIET_HISTORY_MAX) > least_losing);

        // the widest key there could be has to survive the place shift; the
        // place half of `pack` has a compile time assert of its own
        let widest = TABLE_MOVE_BONUS + best_capture;
        assert!(
            widest.checked_mul(1 << PLACE_BITS).is_some(),
            "the widest key does not survive being packed"
        );
    }

    #[test]
    fn the_killer_slots_hold_the_two_most_recent_cutoffs() {
        let mut ordering = MoveOrdering::new();
        let first = quiet(8, 16);
        let second = quiet(9, 17);
        // a move already in the first slot is not put in both (the second
        // step), and a move promoted back out of the second does not stay
        // in it (the fourth)
        for (m, killers) in [
            (first, [Some(first), None]),
            (first, [Some(first), None]),
            (second, [Some(second), Some(first)]),
            (first, [Some(first), Some(second)]),
        ] {
            ordering.cutoff(&Board::new(), Color::White, &m, &[], 3, 4);
            assert_eq!(ordering.killers[3], killers, "after {m}");
        }
        // and the ply is what indexes them
        assert_eq!(ordering.killers[4], [None, None]);
    }

    // a quiet's code tells it from every other quiet on its squares: the
    // four promotions of one push, and a castle from the king's own move
    #[test]
    fn a_quiets_code_is_the_whole_move() {
        use super::{NO_CODE, quiet_code};
        use crate::misc::PromotePiece;
        let mut codes = vec![
            quiet_code(&Play::new(52, 60, None, None, false, false)),
            quiet_code(&Play::new(60, 62, None, None, false, false)),
            quiet_code(&Play::new(60, 62, None, None, false, true)),
            quiet_code(&Play::new(62, 60, None, None, false, false)),
        ];
        for promote in PromotePiece::VARIANTS {
            codes.push(quiet_code(&Play::new(
                52,
                60,
                None,
                Some(promote),
                false,
                false,
            )));
        }
        assert!(!codes.contains(&NO_CODE));
        let distinct: std::collections::HashSet<u32> = codes.iter().copied().collect();
        assert_eq!(distinct.len(), codes.len());
        assert_eq!(
            quiet_code(&quiet(12, 28)),
            quiet_code(&Play::new(12, 28, None, None, false, false))
        );
    }

    // a promotion push and a castle as the two killers, each of which
    // shares its squares with other quiets of the list (the push's three
    // other promotions, and none for the castle here): each keys at its
    // rank and the others by their history, on the keyed path as on the
    // sorted one
    #[test]
    fn a_killer_that_shares_its_squares_is_told_whole() {
        const PUSH: &str = "8/P5k1/8/8/8/8/8/R3K2R w KQ - 0 1";
        let board = Board::from_fen(PUSH).unwrap();
        let generated = board.generate_moves();
        let knight = *generated
            .iter()
            .find(|m| m.promote == Some(crate::misc::PromotePiece::Knight))
            .expect("the pawn promotes");
        let castle = *generated.iter().find(|m| m.castle).expect("a castle");
        let mut ordering = MoveOrdering::new();
        ordering.cutoff(&board, Color::White, &castle, &[], 3, 4);
        ordering.cutoff(&board, Color::White, &knight, &[], 3, 4);
        assert_eq!(ordering.killers[3], [Some(knight), Some(castle)]);
        let mut sorted = generated.clone();
        ordering.order_quiets(&board, &mut sorted[..], 0, 3, 1);
        let mut keyed = generated.clone();
        let run = ordering.key_quiets(&board, &mut keyed[..], 0, 3, 1);
        ordering.sort_rest(&mut keyed[..run], 0, 3);
        assert_eq!(&sorted[..], &keyed[..]);
        assert_eq!(&keyed[..2], &[knight, castle]);
        // the same with picks before the sort, which move the keys' moves
        let mut picked = generated.clone();
        let run = ordering.key_quiets(&board, &mut picked[..], 0, 3, 1);
        for t in 0..3 {
            ordering.pick(&mut picked[..run], t, 3);
        }
        ordering.sort_rest(&mut picked[..run], 3, 3);
        assert_eq!(&sorted[..], &picked[..]);
        // the same on parts of the list that split into fours at each of
        // the four places, so that the promotions also fall after the last
        // whole four, where the moves are keyed one by one, and with the
        // push as either killer
        for push_first in [true, false] {
            if !push_first {
                ordering.cutoff(&board, Color::White, &castle, &[], 3, 4);
                assert_eq!(ordering.killers[3], [Some(castle), Some(knight)]);
            }
            for start in 0..4 {
                for end in start + 1..=generated.len() {
                    let mut sorted = generated[start..end].to_vec();
                    ordering.order_quiets(&board, &mut sorted, 0, 3, 1);
                    let mut keyed = generated[start..end].to_vec();
                    let run = ordering.key_quiets(&board, &mut keyed, 0, 3, 1);
                    ordering.sort_rest(&mut keyed[..run], 0, 3);
                    assert_eq!(sorted, keyed, "{start}..{end}, push first {push_first}");
                }
            }
        }
    }

    // four made up quiets with squares past the board key as the squares
    // under them do, four at a time as one by one: the fours mask each
    // square to six bits before their unchecked read of the history
    #[test]
    fn a_square_past_the_board_keys_as_the_square_under_it() {
        let board = Board::new();
        let mut ordering = MoveOrdering::new();
        // taught at another ply, so neither is a killer where they are keyed
        ordering.cutoff(&board, Color::White, &quiet(12, 28), &[], 1, 4);
        ordering.cutoff(&board, Color::White, &quiet(13, 29), &[], 1, 3);
        let four = [
            quiet(64 + 12, 28),
            quiet(13, 64 + 29),
            quiet(128 + 12, 192 + 28),
            quiet(192 + 13, 128 + 29),
        ];
        // each alone, which no build keys in a four
        let alone = four.map(|m| {
            ordering.key_quiets(&board, &mut [m], 0, 0, 1);
            ordering.quiet_keys[0][0]
        });
        assert_eq!(
            alone,
            [
                -16 << PLACE_BITS,
                -9 << PLACE_BITS,
                -16 << PLACE_BITS,
                -9 << PLACE_BITS
            ]
        );
        let mut run = four;
        ordering.key_quiets(&board, &mut run, 0, 0, 1);
        for (place, key) in alone.iter().enumerate() {
            assert_eq!(ordering.quiet_keys[0][place], key + place as i32);
        }
    }

    #[test]
    fn a_capture_cutoff_touches_neither_memory() {
        let mut ordering = MoveOrdering::new();
        let take = Play::new(8, 16, Some(Piece::Pawn), None, false, false);
        let tried = quiet(9, 17);
        ordering.cutoff(&Board::new(), Color::White, &take, &[tried], 0, 4);
        assert_eq!(ordering.killers[0], [None, None]);
        assert_eq!(ordering.history[Color::White as usize][8][16], 0);
        // the moves tried before it are not marked down either
        assert_eq!(ordering.history[Color::White as usize][9][17], 0);
    }

    #[test]
    fn a_cutoff_gains_the_square_of_the_depth_and_the_moves_tried_lose_it() {
        let mut ordering = MoveOrdering::new();
        let m = quiet(8, 16);
        let tried = quiet(9, 17);
        let take = Play::new(10, 18, Some(Piece::Pawn), None, false, false);
        ordering.cutoff(&Board::new(), Color::White, &m, &[tried, take], 0, 5);
        let history = &ordering.history[Color::White as usize];
        // gravity gives back a share of the entry, which is nothing at
        // zero, so a first update is the step itself
        assert_eq!(history[8][16], 25);
        assert_eq!(history[9][17], -25);
        // a capture among the moves tried is passed over
        assert_eq!(history[10][18], 0);
        // the side that played it is part of the index
        assert_eq!(ordering.history[Color::Black as usize][8][16], 0);
    }

    // the closed form the update is: a step of 64 on an entry standing at
    // half the bound gives half of itself back, whichever way it points
    #[test]
    fn gravity_gives_back_the_entry_s_share_of_the_step() {
        for (step, expected) in [(64, 4128), (-64, 4000)] {
            let mut entry = 4096;
            gravitate(&mut entry, step);
            assert_eq!(entry, expected, "a step of {step}");
        }
    }

    // an entry settles against the bound rather than wrapping or being
    // halved back, and it does so from either direction
    #[test]
    fn ten_thousand_steps_leave_an_entry_inside_the_bound() {
        const DEPTH: u8 = 8;
        let mut ordering = MoveOrdering::new();
        let hot = quiet(8, 16);
        let cold = quiet(9, 17);
        for _ in 0..10_000 {
            ordering.cutoff(&Board::new(), Color::White, &hot, &[cold], 0, DEPTH);
        }
        let history = &ordering.history[Color::White as usize];
        assert!(history[8][16] > HISTORY_MAX / 2 && history[8][16] <= HISTORY_MAX);
        assert!(history[9][17] < -HISTORY_MAX / 2 && history[9][17] >= -HISTORY_MAX);
    }

    // a step wider than the bound would carry an entry through it, so d²
    // is held to the bound for any depth `cutoff` is handed
    #[test]
    fn a_depth_whose_square_passes_the_bound_lands_on_it() {
        let mut ordering = MoveOrdering::new();
        let m = quiet(8, 16);
        assert!(i32::from(MAX_PLY) * i32::from(MAX_PLY) > HISTORY_MAX);
        for _ in 0..2 {
            ordering.cutoff(&Board::new(), Color::White, &m, &[], 0, MAX_PLY);
            assert_eq!(ordering.history[Color::White as usize][8][16], HISTORY_MAX);
        }
    }

    #[test]
    fn forgetting_empties_every_memory() {
        let mut ordering = MoveOrdering::new();
        let m = quiet(8, 16);
        let tried = quiet(9, 17);
        // the knight's move before, for the continuation table to key by
        ordering.played(Board::new().get_piece_index(6), &quiet(6, 21), 1, u8::MAX);
        ordering.cutoff(&Board::new(), Color::White, &m, &[tried], 2, 4);
        assert!(ordering.history[Color::White as usize][9][17] < 0);
        assert!(ordering.continuation.iter().any(|entry| *entry != 0));
        ordering.forget();
        assert!(ordering.continuation.iter().all(|entry| *entry == 0));
        assert!(
            ordering
                .line
                .iter()
                .all(|before| *before == super::NO_PREVIOUS)
        );
        assert_eq!(ordering.killers[2], [None, None]);
        assert_eq!(ordering.killer_keys[2], super::KillerKeys::NONE);
        assert_eq!(ordering.history[Color::White as usize][8][16], 0);
        // a marked down entry goes with the rest of them
        assert_eq!(ordering.history[Color::White as usize][9][17], 0);
    }
}

#[cfg(test)]
mod stack_sort {
    use super::{
        KILLER_BONUS, MOVE_LIST_INLINE, SEE_UNIT, TABLE_MOVE_BONUS, WINNING_CAPTURE_BASE, pack,
        sort_on_the_stack,
    };
    use crate::play::Play;
    use proptest::prelude::*;

    /// The stack sort put through the split its two callers make, against
    /// the stable library sort over the same keys. Returns both orders.
    fn both_orders(input: &[i64]) -> (Vec<Play>, Vec<Play>) {
        let moves: Vec<Play> = (0..input.len())
            .map(|i| Play::new(i as u8, 0, None, None, false, false))
            .collect();

        let mut expected: Vec<(i64, Play)> =
            input.iter().copied().zip(moves.iter().copied()).collect();
        expected.sort_by_key(|(key, _)| *key);
        let expected: Vec<Play> = expected.into_iter().map(|(_, m)| m).collect();

        // the split the callers make: a key of zero becomes a bit
        let mut keys = [0i64; MOVE_LIST_INLINE];
        let mut front = 0;
        let mut scored = 0;
        let mut plain = 0;
        for (i, key) in input.iter().enumerate() {
            if *key == 0 {
                plain |= 1 << i;
            } else {
                front += usize::from(*key < 0);
                keys[scored] = pack(*key, i);
                scored += 1;
            }
        }
        let mut scratch = [Play::NOWHERE; MOVE_LIST_INLINE];
        let mut sorted = moves;
        sort_on_the_stack(&mut sorted, &mut keys[..scored], plain, front, &mut scratch);
        (sorted, expected)
    }

    /// A key at the density and the width the search makes them: five in
    /// six zero, which puts long runs through the run copy; small keys for
    /// the ties, which draws from the whole of i64 would never produce;
    /// and the bands' own magnitudes, so a constant that outgrew `pack`'s
    /// shift would show here.
    fn a_key() -> impl Strategy<Value = i64> {
        prop_oneof![
            10 => Just(0i64),
            1 => -8i64..8,
            1 => prop::sample::select(vec![
                TABLE_MOVE_BONUS,
                -TABLE_MOVE_BONUS,
                WINNING_CAPTURE_BASE + SEE_UNIT,
                -(WINNING_CAPTURE_BASE + SEE_UNIT),
                KILLER_BONUS[0],
                -KILLER_BONUS[1],
                SEE_UNIT,
                -SEE_UNIT,
            ]),
        ]
    }

    proptest! {
        // the claim the sort's comment makes: the stack sort and the stable
        // library sort produce the same order for any keys, ties included
        #[test]
        fn agrees_with_the_stable_sort_it_replaces(
            input in prop::collection::vec(a_key(), 0..=MOVE_LIST_INLINE),
        ) {
            let (sorted, expected) = both_orders(&input);
            prop_assert_eq!(sorted, expected);
        }
    }

    /// The edges of the run copy, named rather than left to the generator:
    /// nothing to sort, nothing to pass over, and a run reaching the last
    /// place a word of bits holds.
    #[test]
    fn the_ends_of_the_run_copy_agree_too() {
        let full = MOVE_LIST_INLINE;
        let cases: Vec<Vec<i64>> = vec![
            vec![],
            vec![0],
            vec![-1],
            vec![1],
            vec![1, 0, 0],
            vec![0; full],
            (0..full)
                .map(|i| i as i64 - 32)
                .filter(|k| *k != 0)
                .collect(),
            // one scored key at the foot, the rest a run to the last place
            std::iter::once(-1)
                .chain(std::iter::repeat_n(0, full - 1))
                .collect(),
            // one at the head, so the run ends one short of the last place
            std::iter::repeat_n(0, full - 1)
                .chain(std::iter::once(1))
                .collect(),
            // a run either side of a scored key in the middle
            std::iter::repeat_n(0, 31)
                .chain(std::iter::once(-1))
                .chain(std::iter::repeat_n(0, 32))
                .collect(),
        ];
        for input in cases {
            let (sorted, expected) = both_orders(&input);
            assert_eq!(sorted, expected, "keys {input:?}");
        }
    }
}
