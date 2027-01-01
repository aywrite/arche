// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

use super::bitboard::{BitBoard, squares};
use super::misc::{
    CastlePermissions, Color, Coordinate, File, Piece, PromotePiece, coordinate_to_index, rank_of,
};
use super::play::Play;
use crate::eval::{self, Accumulator, Net};
use crate::magic::MAGIC;
use crate::swap_table;
use crate::zobrist::Zobrist;
use smallvec::SmallVec;
use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;

// A list's inline capacity, and the size of the ordering module's key
// buffer, so every list short of a spill sorts on the stack. The value is
// measured and settled: docs/ROADMAP.md lists the sizes already rejected.
pub(crate) const MOVE_LIST_INLINE: usize = 64;
pub type MoveList = SmallVec<[Play; MOVE_LIST_INLINE]>;

/// The widest a generated list can be. No legal position has been shown to
/// offer more than 218 moves, but `from_fen` bounds neither the number of
/// pieces nor what they are (nine queens is accepted and played from). No
/// piece has more than 27 moves (a queen in the centre of an empty board)
/// and a side has at most 63 pieces besides its king, which `from_fen`
/// requires, so this bounds any parsed position and the quiet buffer needs no
/// check on a push. The buffer is uninitialised, so the width costs stack
/// and nothing else.
const MAX_GENERATED: usize = 64 * 27;

/// See `Board::check_info`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CheckInfo {
    king: u8,
    squares: [u64; 6],
    blockers: u64,
}

impl CheckInfo {
    /// Whether a shielding piece's move takes it off the line it shields.
    /// `gives_check_from` makes the same two tests inline.
    #[cold]
    #[inline(never)]
    fn leaves_the_line(&self, m: &Play) -> bool {
        BETWEEN[self.king as usize][m.to as usize] & (1u64 << m.from) == 0
            && BETWEEN[self.king as usize][m.from as usize] & (1u64 << m.to) == 0
    }
}

/// The captures of a list while it is generated, written straight into the
/// list. The cursor and the count are kept apart from any buffer so that
/// they stay in registers.
///
/// The list is held as a raw pointer, and the cursor is taken from it. A
/// list short of a spill keeps its moves inside itself, so a `&mut` to it
/// moved or reborrowed after the cursor was taken would invalidate the
/// cursor (Miri reports it).
struct Front<'a> {
    out: *mut MoveList,
    at: *mut Play,
    len: usize,
    cap: usize,
    _out: PhantomData<&'a mut MoveList>,
}

impl<'a> Front<'a> {
    #[inline(always)]
    fn new(out: &'a mut MoveList) -> Self {
        // the captures lead the list only if it starts empty
        debug_assert!(out.is_empty());
        let cap = out.capacity();
        let out: *mut MoveList = out;
        // SAFETY: `out` comes from a `&mut` that `Front` holds for `'a`, and
        // nothing else reaches the list while it lives
        let at = unsafe { (*out).as_mut_ptr() };
        Self {
            out,
            at,
            len: 0,
            cap,
            _out: PhantomData,
        }
    }

    #[inline(always)]
    fn push(&mut self, play: Play) {
        if self.len == self.cap {
            (self.at, self.cap) = grow(self.out, self.len, 1);
        }
        // SAFETY: `len < cap`, and `at` is the list's buffer of `cap` slots,
        // taken from `out` after any growth
        unsafe { self.at.add(self.len).write(play) };
        self.len += 1;
    }

    /// Close the list with the quiet moves behind the captures, and return
    /// how many captures lead it.
    #[inline(always)]
    fn finish(self, quiets: &Back) -> usize {
        let captures = self.len;
        let len = captures + quiets.len;
        let mut at = self.at;
        if len > self.cap {
            (at, _) = grow(self.out, captures, quiets.len);
        }
        // SAFETY: the first `captures` slots were written by `push`, the
        // list has room for `len`, and the quiet buffer's first `quiets.len`
        // entries are written. The buffer is on the stack and the list is
        // apart from it, so the two do not overlap. `set_len` covers only
        // written slots, and `out` is live as in `new`.
        unsafe {
            std::ptr::copy_nonoverlapping(quiets.at, at.add(captures), quiets.len);
            (*self.out).set_len(len);
        }
        captures
    }

    /// Close a list that has nothing behind what was pushed.
    #[inline(always)]
    fn close(self) {
        // SAFETY: the first `len` slots were written by `push`, and `out` is
        // live as in `new`
        unsafe { (*self.out).set_len(self.len) };
    }
}

/// Make room in `out` for `additional` more than the `len` written into it,
/// and return its buffer and capacity.
#[cold]
#[inline(never)]
fn grow(out: *mut MoveList, len: usize, additional: usize) -> (*mut Play, usize) {
    // SAFETY: `out` is a `Front`'s list, live as in `Front::new`. The first
    // `len` slots are written, and `len` is at most the capacity, since the
    // cursor grows the list before it writes past it.
    unsafe {
        (*out).set_len(len);
        (*out).reserve(additional);
        ((*out).as_mut_ptr(), (*out).capacity())
    }
}

/// The quiet moves of a list while it is generated, in a buffer of
/// `MAX_GENERATED` that no list can fill. The captures door has no quiet
/// moves and gives a `Back` with no room, which nothing may push to.
struct Back {
    at: *mut Play,
    len: usize,
    /// The room behind `at`, checked in a debug build.
    #[cfg(debug_assertions)]
    room: usize,
}

impl Back {
    #[inline(always)]
    fn push(&mut self, play: Play) {
        #[cfg(debug_assertions)]
        assert!(self.len < self.room, "a quiet move past the buffer");
        // SAFETY: `at` is the full and evasions doors' buffer of
        // `MAX_GENERATED`, which no list fills (see there); the captures
        // door's `Back` is never pushed to
        unsafe { self.at.add(self.len).write(play) };
        self.len += 1;
    }
}

const FILE_A: u64 = 0x0101_0101_0101_0101;
const FILE_H: u64 = FILE_A << 7;
const RANK_2: u64 = 0xFF << 8;
const RANK_3: u64 = 0xFF << 16;
const RANK_6: u64 = 0xFF << 40;
const RANK_7: u64 = 0xFF << 48;

/// Which probe a made move needs before it stands: whether it could have
/// exposed its own king, and along which kind of line if so.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Exposure {
    None,
    Straight,
    Diagonal,
    Whole,
}

// Plies of keys the board records for the repetition test, as a ring. Only
// the fifty move window is ever read back, so this has to cover that plus the
// depth of a search, not the whole game. Every board carries it, so it is no
// longer than that.
const HISTORY_PLIES: usize = 256;
const _: () = assert!(HISTORY_PLIES > 100 + crate::engine::MAX_PLY as usize + 1);

/// Where a ply is recorded. A game past HISTORY_PLIES plies, or a position
/// parsed at a move number past it, wraps rather than running off the end.
fn history_index(ply: usize) -> usize {
    ply % HISTORY_PLIES
}

/// The value a position key starts from, before any piece or right is folded
/// into it. Arbitrary, it only has to be the same everywhere.
const INITIAL_KEY: u64 = 2_340_980_257_093;

/// Plies of position the board holds, as a ring indexed by ply. A make writes
/// the child into the next slot and the unmake steps back, so a move can be
/// taken back only within this many plies: the depth of a search
/// (`MAX_PLY`), not the fifty move window the keys cover.
const STACK_PLIES: usize = 256;
const _: () = assert!(STACK_PLIES > crate::engine::MAX_PLY as usize + 1);
/// How many 16 byte lanes `Board::copy_slot` moves for one position.
const POSITION_LANES: usize = std::mem::size_of::<Position>() / 16;
// the size is stated in the docs, and a board is a stack of these, so one that
// grows is a thing to notice
const _: () = assert!(std::mem::size_of::<Position>() == 704);
// Where the net's lanes sit among the slot's 16 byte lanes. A make copies
// the lanes either side of them and writes these itself.
const NET_FIRST: usize = std::mem::offset_of!(Position, net) / 16;
const NET_END: usize = NET_FIRST + std::mem::size_of::<Net>() / 16;
// whole cache lines, so no load of the net's lanes crosses one
const _: () = assert!(std::mem::offset_of!(Position, net) % 64 == 0);
const _: () = assert!(std::mem::size_of::<Net>() % 64 == 0);
// the AVX2 make copies the slot's lanes in pairs
const _: () = assert!(POSITION_LANES % 2 == 0);
const _: () = assert!(u8::MAX as usize == HISTORY_PLIES - 1);

const A1: u8 = 0;
const B1: u8 = 1;
const C1: u8 = 2;
const D1: u8 = 3;
const E1: u8 = 4;
const F1: u8 = 5;
const G1: u8 = 6;
const H1: u8 = 7;

const A8: u8 = 56;
const B8: u8 = 57;
const C8: u8 = 58;
const D8: u8 = 59;
const E8: u8 = 60;
const F8: u8 = 61;
const G8: u8 = 62;
const H8: u8 = 63;

/// The light squares: a square is light when its file and rank sum to an
/// odd number.
pub(crate) const LIGHT_SQUARES: u64 = 0x55AA_55AA_55AA_55AA;

pub(crate) static ZOBRIST: Zobrist = Zobrist::TABLE;

/// The part of a guessed key that is the position's and not the move's
/// (`Board::guess_base`): the key with the side turned and a standing en
/// passant square taken out, and each side's rows of piece keys. A node
/// builds it once and each child's guess reads it.
#[derive(Clone, Copy)]
pub(crate) struct GuessBase {
    key: u64,
    own: &'static [[u64; 64]; 6],
    theirs: &'static [[u64; 64]; 6],
}

impl GuessBase {
    /// The guess for `play`, made by the piece `mover` that stands on its
    /// from square. `Board::key_after_guess` says where it is wrong.
    #[inline(always)]
    pub(crate) fn key_after(&self, play: &Play, mover: Option<Piece>) -> u64 {
        // masked so neither row read carries a bounds check
        let to = (play.to & 63) as usize;
        let mut key = self.key;
        if let Some(piece) = mover {
            let row = &self.own[piece as usize];
            key ^= row[(play.from & 63) as usize] ^ row[to];
        }
        if let Some(capture) = play.capture {
            key ^= self.theirs[capture as usize][to];
        }
        key
    }
}

/// What each square leaves of the castling rights, as the word
/// `CastlePermissions` holds them in. A right is lost when a king or rook
/// leaves its square or a rook is taken on one, and which right depends on
/// the square alone, so the from and to entries are masked into the rights
/// together.
///
/// The tables differ on e1 and e8 alone: leaving one takes both of that
/// side's rights, landing on one takes neither, because in a position that
/// holds the rights the king stands there and a move taking it would have
/// ended the game. `from_fen` drops a right whose king or rook is elsewhere,
/// so that holds of a parsed position too.
static CASTLE_LEAVING: [u8; 64] = castle_masks(true);
static CASTLE_LANDING: [u8; 64] = castle_masks(false);

const fn castle_masks(leaving: bool) -> [u8; 64] {
    use CastlePermissions as C;
    let mut masks = [C::ALL; 64];
    masks[A1 as usize] = C::ALL & !C::WHITE_QUEEN_SIDE;
    masks[H1 as usize] = C::ALL & !C::WHITE_KING_SIDE;
    masks[A8 as usize] = C::ALL & !C::BLACK_QUEEN_SIDE;
    masks[H8 as usize] = C::ALL & !C::BLACK_KING_SIDE;
    if leaving {
        masks[E1 as usize] = C::ALL & !(C::WHITE_KING_SIDE | C::WHITE_QUEEN_SIDE);
        masks[E8 as usize] = C::ALL & !(C::BLACK_KING_SIDE | C::BLACK_QUEEN_SIDE);
    }
    masks
}

static ATTACK_MASKS: AttackMasks = AttackMasks::new();
// the squares strictly between two aligned squares, empty for a pair that
// shares no line: what blocks a slider on one checking a king on the other
static BETWEEN: [[u64; 64]; 64] = between_masks();

const fn between_masks() -> [[u64; 64]; 64] {
    let mut between = [[0u64; 64]; 64];
    let mut a = 0u8;
    while a < 64 {
        let mut b = 0u8;
        while b < 64 {
            between[a as usize][b as usize] = between_squares(a, b);
            b += 1;
        }
        a += 1;
    }
    between
}

/// One step from `from` towards `to` along the axis they are measured on, and
/// none when they already agree on it.
const fn towards(from: i8, to: i8) -> i8 {
    if to > from {
        1
    } else if to < from {
        -1
    } else {
        0
    }
}

/// Walk from `a` towards `b` collecting what is passed over. Only an aligned
/// pair is ever landed on; any other walk steps off the board first, which
/// gives the empty answer. Built without the magic tables so it can be a
/// `const`; `a_ray_walk_finds_what_the_sliders_do` holds the two together.
const fn between_squares(a: u8, b: u8) -> u64 {
    if a == b {
        return 0;
    }
    let (target_rank, target_file) = ((b / 8) as i8, (b % 8) as i8);
    let (mut rank, mut file) = ((a / 8) as i8, (a % 8) as i8);
    let rank_step = towards(rank, target_rank);
    let file_step = towards(file, target_file);
    let mut mask = 0u64;
    loop {
        rank += rank_step;
        file += file_step;
        if !(rank >= 0 && rank < 8 && file >= 0 && file < 8) {
            return 0;
        }
        if rank == target_rank && file == target_file {
            return mask;
        }
        mask |= 1u64 << ((rank * 8 + file) as u32);
    }
}

// the squares that have to be empty for each castle
const B1_C1_D1: u64 = 1 << B1 | 1 << C1 | 1 << D1;
const F1_G1: u64 = 1 << F1 | 1 << G1;
const B8_C8_D8: u64 = 1 << B8 | 1 << C8 | 1 << D8;
const F8_G8: u64 = 1 << F8 | 1 << G8;

/// One castle: the squares that must be empty, the squares the king may not
/// be attacked on as it goes, and the square it lands on.
type Castle = (u64, [u8; 2], u8);

/// Each colour's two castles, queen's side first, which is the order the
/// generator produces them in and so part of the order the search sees.
const WHITE_CASTLES: [Castle; 2] = [(B1_C1_D1, [C1, D1], C1), (F1_G1, [F1, G1], G1)];
const BLACK_CASTLES: [Castle; 2] = [(B8_C8_D8, [C8, D8], C8), (F8_G8, [F8, G8], G8)];

/// What a piece on each square attacks with nothing in the way.
///
/// The two slider entries are the whole lines through the square, edges and
/// the square itself included: they are only asked whether two squares share
/// a line, to rule a slider out before the blocker-aware probe in `magic`.
struct AttackMasks {
    black_pawns: [u64; 64],
    white_pawns: [u64; 64],
    knights: [u64; 64],
    straight: [u64; 64], // rooks and queens
    diagonal: [u64; 64], // bishops and queens
    kings: [u64; 64],
}

impl AttackMasks {
    /// Where a pawn of `color` stands when it attacks `square`. The pawn
    /// tables are laid out by the attacked square, which is why the squares
    /// a pawn attacks are read from the other colour's table below.
    #[inline(always)]
    fn pawn_attackers_of(&self, square: u8, color: Color) -> u64 {
        match color {
            Color::White => self.white_pawns[square as usize],
            Color::Black => self.black_pawns[square as usize],
        }
    }

    /// The squares a pawn of `color` on `square` attacks.
    #[inline(always)]
    fn pawn_attacks_from(&self, square: u8, color: Color) -> u64 {
        match color {
            Color::White => self.black_pawns[square as usize],
            Color::Black => self.white_pawns[square as usize],
        }
    }
}

/// The square behind `square` from `color`'s side of the board: the one a
/// pawn of that colour has just stepped over on a double push, and where
/// the pawn taken en passant stands when `square` is the capturer's landing.
#[inline(always)]
const fn behind(square: u8, color: Color) -> u8 {
    match color {
        Color::White => square - 8,
        Color::Black => square + 8,
    }
}

/// The squares one step from `from` in each of `steps`, a step that leaves
/// the board dropped. Steps are a rank and a file, so a step off the side
/// is caught by the file going out of range.
const fn stepped(from: u8, steps: &[(i8, i8)]) -> u64 {
    let rank = (from / 8) as i8;
    let file = (from % 8) as i8;
    let mut mask = 0u64;
    let mut i = 0;
    while i < steps.len() {
        let (rank_step, file_step) = steps[i];
        let (r, f) = (rank + rank_step, file + file_step);
        if r >= 0 && r < 8 && f >= 0 && f < 8 {
            mask |= 1u64 << ((r * 8 + f) as u32);
        }
        i += 1;
    }
    mask
}

/// Every square reached from `from` by repeating each of `steps` until the
/// board runs out, the square itself included.
const fn rayed(from: u8, steps: &[(i8, i8)]) -> u64 {
    let mut mask = 1u64 << from;
    let mut i = 0;
    while i < steps.len() {
        let (rank_step, file_step) = steps[i];
        let mut r = (from / 8) as i8 + rank_step;
        let mut f = (from % 8) as i8 + file_step;
        while r >= 0 && r < 8 && f >= 0 && f < 8 {
            mask |= 1u64 << ((r * 8 + f) as u32);
            r += rank_step;
            f += file_step;
        }
        i += 1;
    }
    mask
}

/// The directions each leaper moves in, as a rank step and a file step. A
/// pawn's are the squares it must stand on to attack the one indexed, the
/// mirror of what it attacks: a white pawn takes upwards, so it stands one
/// rank below.
#[rustfmt::skip]
const KING_STEPS: [(i8, i8); 8] = [
    (1, -1), (1, 0), (1, 1), (0, -1), (0, 1), (-1, -1), (-1, 0), (-1, 1),
];
#[rustfmt::skip]
const KNIGHT_STEPS: [(i8, i8); 8] = [
    (2, -1), (2, 1), (1, -2), (1, 2), (-1, -2), (-1, 2), (-2, -1), (-2, 1),
];
const WHITE_PAWN_STEPS: [(i8, i8); 2] = [(-1, -1), (-1, 1)];
const BLACK_PAWN_STEPS: [(i8, i8); 2] = [(1, -1), (1, 1)];
const STRAIGHT_STEPS: [(i8, i8); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];
const DIAGONAL_STEPS: [(i8, i8); 4] = [(1, 1), (1, -1), (-1, 1), (-1, -1)];

impl AttackMasks {
    const fn new() -> Self {
        let mut masks = AttackMasks {
            black_pawns: [0; 64],
            white_pawns: [0; 64],
            knights: [0; 64],
            straight: [0; 64],
            diagonal: [0; 64],
            kings: [0; 64],
        };
        let mut square = 0u8;
        while square < 64 {
            let i = square as usize;
            masks.kings[i] = stepped(square, &KING_STEPS);
            masks.knights[i] = stepped(square, &KNIGHT_STEPS);
            masks.white_pawns[i] = stepped(square, &WHITE_PAWN_STEPS);
            masks.black_pawns[i] = stepped(square, &BLACK_PAWN_STEPS);
            masks.straight[i] = rayed(square, &STRAIGHT_STEPS);
            masks.diagonal[i] = rayed(square, &DIAGONAL_STEPS);
            square += 1;
        }
        masks
    }
}

/// The squares a king on `from` attacks, whatever stands on them. The king's
/// own square is not in it.
#[inline]
fn king_attacks(from: u8) -> u64 {
    ATTACK_MASKS.kings[from as usize]
}

/// Every square a side's pawns attack, as one span. The file masks stop the
/// shift carrying a bit around into the next rank.
const fn pawn_attacks(pawns: u64, color: Color) -> u64 {
    match color {
        Color::White => ((pawns & !FILE_A) << 7) | ((pawns & !FILE_H) << 9),
        Color::Black => ((pawns & !FILE_H) >> 7) | ((pawns & !FILE_A) >> 9),
    }
}

/// What each piece is worth to `see`, indexed by `Piece`. An ordering
/// oracle, separate from `eval::material` so either can move without
/// dragging the other along. The king's price has to dwarf every exchange
/// the swap can build without overflowing one; the ordering module reads
/// the table's bounds to prove its bands apart.
pub(crate) const SEE_VALUES: [i32; 6] = [100, 300, 300, 500, 900, 10_000];

/// Why `Board::play_by_name` refused a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unplayable {
    /// No move of that name exists in this position.
    NoSuchMove,
    /// The move exists and would leave the mover's king in check.
    LeavesKingInCheck,
}

/// The reason as a short phrase, for the protocol to put after the move.
impl fmt::Display for Unplayable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unplayable::NoSuchMove => "no such move here",
            Unplayable::LeavesKingInCheck => "leaves the king in check",
        })
    }
}

/// One position, 704 bytes aligned to a cache line: what `Board` holds a
/// slot of for each ply, and what the evaluation and the ordering read.
///
/// `squares`, `king_squares`, `key`, `eval`, `net` and `checkers` restate
/// the piece boards and are kept in step with them by every move made. `key`
/// also folds in the side to move, the castle rights and the en passant
/// square. In a debug build `debug_assert_state_in_step` recomputes the first
/// five after every move made and taken back, and `make_move` checks
/// `checkers` beside it.
#[derive(Debug, PartialEq, Clone, Copy, Eq)]
#[repr(align(64))]
pub struct Position {
    // Indexed by `Piece` rather than a field each: as fields, the pick in
    // `place_bare` was a six way jump table the branch predictor
    // missed a quarter of the time.
    pieces: [u64; 6],

    white: u64,
    black: u64,

    // what stands on each square, written wherever a piece is placed,
    // lifted or moved. Not called a mailbox because `magic` already calls its
    // sentinel grid that.
    squares: [Option<Piece>; 64],

    pub(crate) active_color: Color,
    // each side's king square, indexed by `Color`: set by `from_fen` and
    // kept by `shift` through `relocate_bare`, the only thing that moves a
    // king
    king_squares: [u8; 2],
    castle: CastlePermissions,
    en_passant: Option<Coordinate>,
    // the pieces giving check to the side to move, maintained by make_move.
    // Holding the checkers rather than the fact of check lets the generator
    // drop moves that cannot answer one
    checkers: u64,

    fifty_move_rule: usize,
    // plies since the last pass, held at its ceiling when there was none.
    // The ceiling is the longest window the repetition test reads, so
    // saturating loses nothing
    plies_since_pass: u8,

    // the evaluation's incremental state. The eval module owns what it
    // means; the board only keeps it in step
    pub(crate) eval: Accumulator,
    // the net's hidden layer, which the eval module owns as well. Apart from
    // `eval` because a make copies that and does not copy this: it writes
    // the child's lanes from the parent's and the pieces that moved. Its
    // alignment puts it on cache lines of its own
    pub(crate) net: Net,

    pub(crate) key: u64,
}

/// The position stack with the keys before it, about 182 kilobytes. The
/// current position is the slot at the ply, which the board derefs to; a make
/// copies it into the next slot and plays the move there, and the unmake
/// steps the ply back. The search makes and unmakes moves on the one board,
/// and `pv_line_from` plays its line on a `detached` copy. Outside the crate
/// the position is read through the accessors and moved on through
/// `play_by_name`, which has no counterpart that takes a move back.
#[derive(Clone)]
pub struct Board {
    // the slot at the ply and those below it back to where the board was
    // parsed or detached are written; a slot above the ply is scratch until
    // a make copies into it
    stack: [MaybeUninit<Position>; STACK_PLIES],
    ply: usize,
    // plies since the root of the search, zeroed by `start_line`: what a
    // mate score's distance is measured in
    pub(crate) line_ply: usize,
    // the key of the position at each ply before the current one, for the
    // repetition test
    keys: [u64; HISTORY_PLIES],
}

impl std::ops::Deref for Board {
    type Target = Position;
    #[inline(always)]
    fn deref(&self) -> &Position {
        self.slot(self.ply % STACK_PLIES)
    }
}

// test only: a position written through it leaves the keys before it behind
#[cfg(test)]
impl std::ops::DerefMut for Board {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Position {
        self.slot_mut(self.ply % STACK_PLIES)
    }
}

/// A board made by `Board::detached`: it holds its root's position and the
/// keys before it, and the slots below the root were never written. It
/// makes moves and cannot take one back, so nothing reads those slots. A
/// slot above the root is written when a make steps onto it.
pub(crate) struct Detached(Box<Board>);

impl Detached {
    pub(crate) fn make_move(&mut self, play: &Play) -> bool {
        // a make copies into its child's slot all but the net's lanes and
        // then takes the slot as a position, so the slot has to have been
        // written. Nothing has written it on a detached board, so the
        // current position is written there whole first
        let next = (self.0.ply + 1) % STACK_PLIES;
        self.0.stack[next] = MaybeUninit::new(**self.0);
        self.0.make_move(play)
    }

    pub(crate) fn has_repeated(&self) -> bool {
        self.0.has_repeated()
    }
}

impl std::ops::Deref for Detached {
    type Target = Position;
    #[inline(always)]
    fn deref(&self) -> &Position {
        &self.0
    }
}

impl PartialEq for Board {
    // the keys compared are the ones the repetition test can read: those
    // further back, or past the ply, are stale slots of the ring
    fn eq(&self, other: &Self) -> bool {
        let window = self.repetition_window();
        **self == **other
            && self.ply == other.ply
            && self.line_ply == other.line_ply
            && (1..=window).all(|back| {
                let at = history_index(self.ply - back);
                self.keys[at] == other.keys[at]
            })
    }
}

impl Eq for Board {}

impl fmt::Debug for Board {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Board")
            .field("position", &**self)
            .field("ply", &self.ply)
            .field("line_ply", &self.line_ply)
            .finish()
    }
}

/// Clippy asks for a `Default` beside a `new` taking no arguments.
impl Default for Board {
    fn default() -> Self {
        Board::new()
    }
}

impl Board {
    pub fn new() -> Board {
        Board::from_fen(crate::STARTING_FEN).unwrap()
    }

    pub fn active_color(&self) -> Color {
        self.active_color
    }

    /// Make this position the root of a search: the line ply starts from
    /// zero here, whatever moves the board was played through to arrive.
    pub(crate) fn start_line(&mut self) {
        self.line_ply = 0;
    }

    /// The move of this name (coordinate notation) here, or none. Case is
    /// ignored: the protocol writes the promotion piece in lower case and
    /// some interfaces send it in upper.
    ///
    /// Read from the whole pseudo legal list, so a move that leaves the king
    /// in check is still found and can be refused for that reason. `evasions`
    /// would report it as no move at all.
    pub(crate) fn move_named(&self, name: &str) -> Option<Play> {
        self.generate_moves()
            .iter()
            .find(|m| m.to_string().eq_ignore_ascii_case(name))
            .copied()
    }

    /// Play the move of this name, or say why not. A refused move leaves the
    /// board as it was.
    ///
    /// A name is the only way in from outside the crate, because `make_move`
    /// reads a move's capture, castle and promotion as a description of this
    /// board, and a `Play` carried over from another position would corrupt
    /// it. The move a name finds is always this board's own.
    pub fn play_by_name(&mut self, name: &str) -> Result<(), Unplayable> {
        let play = self.move_named(name).ok_or(Unplayable::NoSuchMove)?;
        // a false from make_move is a move that would expose its own king,
        // and the board is as it was
        if self.make_move(&play) {
            Ok(())
        } else {
            Err(Unplayable::LeavesKingInCheck)
        }
    }
}

impl Position {
    /// The fifty move counter, as the fen prints it.
    pub fn halfmove_clock(&self) -> usize {
        self.fifty_move_rule
    }

    /// Whether the fifty move counter has run out. Not the same as drawn: a
    /// mate delivered on the hundredth half move ends the game before the
    /// side mated has a move to claim the draw with, so a caller that can
    /// tell a mate asks `has_legal_move` as well.
    pub fn fifty_move_expired(&self) -> bool {
        self.fifty_move_rule >= 100
    }

    /// Whether the fifty move counter stands within four plies of expiry:
    /// the horizon behind which the rule50 taint policy refuses every
    /// transposition cutoff, as Stockfish does in its main search, and here
    /// in quiescence besides.
    pub fn fifty_move_near_expiry(&self) -> bool {
        self.fifty_move_rule >= 96
    }

    /// Whether this move is one `generate_moves` would produce here.
    ///
    /// A table hit is this position's entry, except on a key collision (the
    /// slot in `transposition` gives the odds), when its move belongs to
    /// another position. Ordering passes such a move over because it matches
    /// nothing generated; playing it is worse, since `make_move` reads the
    /// capture, promotion, en passant and castling fields as a description
    /// of this board and a foreign move corrupts the position.
    ///
    /// A false no costs nothing (the caller generates anyway), so a castle
    /// is refused rather than checked: it needs the rights, the empty
    /// squares and the unattacked passes the generator reads, for a move the
    /// table rarely holds. A promotion is checked, since the table holds one
    /// at every node of a race to queen, and an en passant capture because
    /// its check is a square compare. This is also `make_move`'s
    /// precondition: keep it stated over the move and the position alone.
    // pinned for the two copies of the node (`AlphaBeta::alpha_beta`)
    #[inline(always)]
    pub fn is_pseudo_legal(&self, m: &Play) -> bool {
        if m.castle {
            return false;
        }

        let color_mask = match self.active_color {
            Color::Black => self.black,
            Color::White => self.white,
        };
        if !color_mask.is_bit_set(m.from) || color_mask.is_bit_set(m.to) {
            return false;
        }
        let Some(piece) = self.get_piece_index(m.from) else {
            return false;
        };
        let attack_masks = &ATTACK_MASKS;
        // the pawn taken en passant does not stand on the to square, so
        // the capture test below would refuse the move. The square is the
        // one a double push just passed over, which is empty, and the pawn
        // that takes has to attack it
        if m.en_passant {
            let attacks = attack_masks.pawn_attacks_from(m.from, self.active_color);
            return piece == Piece::Pawn
                && m.capture == Some(Piece::Pawn)
                && m.promote.is_none()
                && self
                    .en_passant
                    .is_some_and(|square| square.as_index() == m.to)
                && attacks.is_bit_set(m.to);
        }
        // make_move clears exactly the piece the move names
        if m.capture != self.get_piece_index(m.to) {
            return false;
        }
        if piece != Piece::Pawn && m.promote.is_some() {
            return false;
        }

        let all_pieces = self.black | self.white;
        let magic = &MAGIC;
        match piece {
            Piece::Knight => attack_masks.knights[m.from as usize].is_bit_set(m.to),
            Piece::King => attack_masks.kings[m.from as usize].is_bit_set(m.to),
            Piece::Rook => magic.get_straight_move(m.from, all_pieces).is_bit_set(m.to),
            Piece::Bishop => magic.get_diagonal_move(m.from, all_pieces).is_bit_set(m.to),
            Piece::Queen => {
                magic.get_straight_move(m.from, all_pieces).is_bit_set(m.to)
                    || magic.get_diagonal_move(m.from, all_pieces).is_bit_set(m.to)
            }
            Piece::Pawn => {
                let rank = rank_of(m.from);
                // a pawn one step from the far rank only ever promotes, and
                // no other pawn does
                let promotes = match self.active_color {
                    Color::White => rank == 7,
                    Color::Black => rank == 2,
                };
                if promotes != m.promote.is_some() {
                    return false;
                }
                if m.capture.is_some() {
                    return attack_masks
                        .pawn_attacks_from(m.from, self.active_color)
                        .is_bit_set(m.to);
                }
                let one = match self.active_color {
                    Color::White => m.from as isize + 8,
                    Color::Black => m.from as isize - 8,
                };
                if !(0..64).contains(&one) || all_pieces.is_bit_set(one as u8) {
                    return false;
                }
                if m.to as isize == one {
                    return true;
                }
                let from_start = match self.active_color {
                    Color::White => rank == 2,
                    Color::Black => rank == 7,
                };
                let two = match self.active_color {
                    Color::White => one + 8,
                    Color::Black => one - 8,
                };
                from_start && m.to as isize == two && !all_pieces.is_bit_set(two as u8)
            }
        }
    }

    /// The subset of generate_moves that changes material, the captures and
    /// the promoting pushes, in the same order.
    pub fn generate_captures(&self) -> MoveList {
        let mut moves = MoveList::new();
        self.generate::<true, false>(&mut moves);
        moves
    }

    /// `generate_captures` into an empty list, returning how many captures
    /// lead it (the promoting pushes follow them).
    #[inline]
    pub(crate) fn generate_captures_into(&self, moves: &mut MoveList) -> usize {
        self.generate::<true, false>(moves)
    }

    /// Every pseudo legal move, less those that cannot answer a check when
    /// there is one; out of check it is `generate_moves`. In check it is the
    /// list `retain_evasions` returns, move for move.
    #[inline]
    pub fn evasions(&self) -> MoveList {
        let mut moves = MoveList::new();
        self.evasions_into(&mut moves);
        moves
    }

    /// `evasions` into an empty list, returning how many captures lead it.
    // pinned for the two copies of the node (`AlphaBeta::alpha_beta`)
    #[inline(always)]
    pub(crate) fn evasions_into(&self, moves: &mut MoveList) -> usize {
        if self.in_check() {
            self.generate::<false, true>(moves)
        } else {
            self.generate_moves_into(moves)
        }
    }

    pub fn generate_moves(&self) -> MoveList {
        let mut moves = MoveList::new();
        self.generate::<false, false>(&mut moves);
        moves
    }

    /// `generate_moves` into an empty list, returning how many captures
    /// lead it.
    #[inline]
    pub(crate) fn generate_moves_into(&self, moves: &mut MoveList) -> usize {
        self.generate::<false, false>(moves)
    }

    /// The squares a piece other than the king must land on to answer the
    /// check: the sole checker or its line, and nothing under a double check.
    /// En passant is left unmasked, since the captured pawn does not stand on
    /// the to square and the mask would misread it.
    fn evasion_targets(&self) -> u64 {
        debug_assert!(self.checkers != 0, "asked of a position not in check");
        if self.checkers.count_ones() > 1 {
            return 0;
        }
        let checker = self.checkers.trailing_zeros() as usize;
        let king = self.king_index(self.active_color) as usize;
        self.checkers | BETWEEN[king][checker]
    }

    /// The one generator behind the three lists. Each list holds its
    /// captures first and then its other moves, each part in the order the
    /// pieces and their targets are walked, and the count of captures comes
    /// back so the ordering need not look for them.
    fn generate<const CAPTURES_ONLY: bool, const EVASIONS: bool>(
        &self,
        out: &mut MoveList,
    ) -> usize {
        let mut front = Front::new(out);
        if CAPTURES_ONLY {
            // the promoting pushes follow the captures in `front` itself
            let mut back = Back {
                at: std::ptr::NonNull::dangling().as_ptr(),
                len: 0,
                #[cfg(debug_assertions)]
                room: 0,
            };
            let captures = self.walk::<CAPTURES_ONLY, EVASIONS>(&mut front, &mut back);
            debug_assert_eq!(back.len, 0);
            front.close();
            captures
        } else {
            let mut quiets = [const { MaybeUninit::<Play>::uninit() }; MAX_GENERATED];
            let mut back = Back {
                at: quiets.as_mut_ptr().cast::<Play>(),
                len: 0,
                #[cfg(debug_assertions)]
                room: MAX_GENERATED,
            };
            self.walk::<CAPTURES_ONLY, EVASIONS>(&mut front, &mut back);
            front.finish(&back)
        }
    }

    /// `generate`'s walk over the pieces: the captures into `front`, the
    /// other moves into `back` (in the captures door, the promoting pushes
    /// into `front` behind the captures). Returns the count of captures.
    #[inline(always)]
    fn walk<const CAPTURES_ONLY: bool, const EVASIONS: bool>(
        &self,
        front: &mut Front,
        back: &mut Back,
    ) -> usize {
        let (color_mask, capture_mask) = self.sides(self.active_color);
        let all_pieces = self.black | self.white;
        let attack_masks = &ATTACK_MASKS;
        let magic = &MAGIC;
        // the king takes this filter as it stands: it answers a check by
        // leaving, not by landing on the checker's line
        let king_filter = if CAPTURES_ONLY {
            capture_mask
        } else {
            !color_mask
        };
        let evasion_filter = if EVASIONS { self.evasion_targets() } else { !0 };
        let target_filter = king_filter & evasion_filter;
        let push = |front: &mut Front, back: &mut Back, from: u8, targets: u64| {
            for to in squares(targets & capture_mask) {
                front.push(Play::new(
                    from,
                    to,
                    self.get_piece_index(to),
                    None,
                    false,
                    false,
                ));
            }
            if !CAPTURES_ONLY {
                for to in squares(targets & !capture_mask) {
                    back.push(Play::new(from, to, None, None, false, false));
                }
            }
        };
        for from in squares(self.knights() & color_mask) {
            let targets = attack_masks.knights[from as usize] & target_filter;
            push(front, back, from, targets);
        }
        for from in squares((self.queens() | self.rooks()) & color_mask) {
            let targets = magic.get_straight_move(from, all_pieces) & target_filter;
            push(front, back, from, targets);
        }
        for from in squares((self.queens() | self.bishops()) & color_mask) {
            let targets = magic.get_diagonal_move(from, all_pieces) & target_filter;
            push(front, back, from, targets);
        }
        for from in squares(self.kings() & color_mask) {
            let targets = attack_masks.kings[from as usize] & king_filter;
            push(front, back, from, targets);
            if CAPTURES_ONLY {
                continue;
            }
            let (king_square, opponent, held, castles) = match self.active_color {
                Color::White => (
                    E1,
                    Color::Black,
                    [
                        self.castle.holds(CastlePermissions::WHITE_QUEEN_SIDE),
                        self.castle.holds(CastlePermissions::WHITE_KING_SIDE),
                    ],
                    &WHITE_CASTLES,
                ),
                Color::Black => (
                    E8,
                    Color::White,
                    [
                        self.castle.holds(CastlePermissions::BLACK_QUEEN_SIDE),
                        self.castle.holds(CastlePermissions::BLACK_KING_SIDE),
                    ],
                    &BLACK_CASTLES,
                ),
            };
            if (held[0] || held[1]) && !self.square_attacked(king_square, opponent) {
                for (i, &(empty, passes, king_to)) in castles.iter().enumerate() {
                    if held[i]
                        && (empty & all_pieces) == 0
                        && !passes.iter().any(|s| self.square_attacked(*s, opponent))
                    {
                        back.push(Play::new(from, king_to, None, None, false, true));
                    }
                }
            }
        }
        // The pawns are walked as sets: the pawns with a capture or an en
        // passant capture, and then the pawns with a push, each from its
        // lowest square. A pawn with nothing to give is never visited. The
        // two walks write to the two parts of the list, so each part holds
        // the pawns in square order, each pawn's captures before its en
        // passant capture and its single push before its double push.
        let pawns = self.pawns() & color_mask;
        let taken = capture_mask & evasion_filter;
        let empty = !all_pieces;
        // `seventh` is the rank a pawn promotes from, `takers` the pawns
        // with a capture, `singles` and `doubles` the pawns whose single or
        // double push is open (and, in check, blocks). The takers are read
        // backwards: the squares the other colour's pawns would attack from
        // the pieces to be taken
        let (seventh, takers, singles, doubles, en_passant_from) = match self.active_color {
            Color::White => {
                let one = (pawns << 8) & empty;
                let two = ((one & RANK_3) << 8) & empty & evasion_filter;
                (
                    RANK_7,
                    pawn_attacks(taken, Color::Black) & pawns,
                    (one & evasion_filter) >> 8,
                    two >> 16,
                    self.en_passant
                        .map_or(0, |s| attack_masks.white_pawns[s.as_index() as usize]),
                )
            }
            Color::Black => {
                let one = (pawns >> 8) & empty;
                let two = ((one & RANK_6) >> 8) & empty & evasion_filter;
                (
                    RANK_2,
                    pawn_attacks(taken, Color::White) & pawns,
                    (one & evasion_filter) << 8,
                    two << 16,
                    self.en_passant
                        .map_or(0, |s| attack_masks.black_pawns[s.as_index() as usize]),
                )
            }
        };
        let en_passant_from = en_passant_from & pawns;
        for from in squares(takers | en_passant_from) {
            let attacks = match self.active_color {
                Color::White => attack_masks.black_pawns[from as usize],
                Color::Black => attack_masks.white_pawns[from as usize],
            };
            let targets = attacks & taken;
            if seventh.is_bit_set(from) {
                for to in squares(targets) {
                    let capture = self.get_piece_index(to);
                    for p in PromotePiece::VARIANTS {
                        front.push(Play::new(from, to, capture, Some(p), false, false));
                    }
                }
            } else {
                for to in squares(targets) {
                    front.push(Play::new(
                        from,
                        to,
                        self.get_piece_index(to),
                        None,
                        false,
                        false,
                    ));
                }
            }
            if en_passant_from.is_bit_set(from) {
                let to = self.en_passant.map_or(0, |s| s.as_index());
                front.push(Play::new(from, to, Some(Piece::Pawn), None, true, false));
            }
        }
        let captures = front.len;
        // the captures list keeps the promoting pushes: quiescence would
        // otherwise stand a pawn on the seventh and score it as a pawn
        let pushing = if CAPTURES_ONLY {
            singles & seventh
        } else {
            singles | doubles
        };
        for from in squares(pushing) {
            let to = match self.active_color {
                Color::White => from + 8,
                Color::Black => from - 8,
            };
            if seventh.is_bit_set(from) {
                for p in PromotePiece::VARIANTS {
                    let play = Play::new(from, to, None, Some(p), false, false);
                    if CAPTURES_ONLY {
                        front.push(play);
                    } else {
                        back.push(play);
                    }
                }
            } else if !CAPTURES_ONLY {
                // the evasion mask is asked of each push and not of the step
                // they share: a double push can block a check the single
                // push does not reach
                if singles.is_bit_set(from) {
                    back.push(Play::new(from, to, None, None, false, false));
                }
                if doubles.is_bit_set(from) {
                    let to = match self.active_color {
                        Color::White => to + 8,
                        Color::Black => to - 8,
                    };
                    back.push(Play::new(from, to, None, None, false, false));
                }
            }
        }
        captures
    }

    /// Check everything maintained a piece at a time against the position it
    /// describes. Perft looks at none of it, so without this a mistake leaves
    /// every count correct and shows up as the engine evaluating or
    /// transposing wrongly.
    ///
    /// Each recompute (the ones below and `Accumulator::recomputed`) is a
    /// second implementation on purpose. Factoring shared code out of a
    /// recompute and the path it checks would leave both wrong together and
    /// this passing: do not tidy them into each other.
    fn debug_assert_state_in_step(&self) {
        debug_assert_eq!(
            self.eval,
            Accumulator::recomputed(self),
            "evaluation out of step"
        );
        debug_assert_eq!(
            self.net,
            eval::recomputed_net(self),
            "the net's lanes out of step"
        );
        debug_assert_eq!(self.key, self.recompute_key(), "key out of step");
        debug_assert_eq!(
            self.squares,
            self.recompute_squares(),
            "squares out of step"
        );
        for color in [Color::White, Color::Black] {
            let (ours, _) = self.sides(color);
            debug_assert_eq!(
                self.king_squares[color as usize] as u32,
                (self.kings() & ours).trailing_zeros(),
                "king square out of step"
            );
        }
        // the key recompute reads the rights and the en passant square as
        // they stand, so it cannot tell a field set against the rule: assert
        // the rules themselves. Both hold of a played position, and
        // `from_fen` drops what a fen states past them.
        debug_assert_eq!(
            self.castle,
            self.rights_the_pieces_bear_out(),
            "a castle right without the king and rook for it"
        );
        if let Some(en_passant) = self.en_passant {
            debug_assert!(
                self.en_passant_can_be_played(en_passant.as_index()),
                "en passant square the position does not bear out"
            );
        }
    }

    /// The position key computed from the board, built the way `from_fen`
    /// builds it. `key` is meant to equal this at all times.
    fn recompute_key(&self) -> u64 {
        let mut key = INITIAL_KEY;
        for index in squares(self.white | self.black) {
            if let Some((piece, color)) = self.get_piece_and_color_index(index) {
                key ^= ZOBRIST.get_piece_key(index, piece, color);
            }
        }
        if self.active_color == Color::Black {
            key ^= ZOBRIST.side;
        }
        key ^= ZOBRIST.castle_key(self.castle);
        if let Some(en_passant) = self.en_passant {
            key ^= ZOBRIST.en_passant_key(en_passant.as_index());
        }
        key
    }

    /// The occupied squares. The evaluation counts them to choose the net's
    /// output row, and its recompute walks them.
    pub(crate) fn occupied(&self) -> u64 {
        self.white | self.black
    }

    /// What stands on each square according to the piece boards. `squares`
    /// is meant to equal this at all times, over all sixty four squares: an
    /// entry left behind on a square since emptied is the drift worth
    /// catching, and a walk of the occupied squares would never look at it.
    fn recompute_squares(&self) -> [Option<Piece>; 64] {
        // popped off the piece boards rather than asked of each square: this
        // runs on every move of every debug test, and the per-square walk
        // took the debug half of ci from under five minutes to fourteen
        let mut standing = [None; 64];
        for (index, board) in self.pieces.iter().enumerate() {
            let piece = Piece::PIECES[index];
            for square in squares(*board) {
                standing[square as usize] = Some(piece);
            }
        }
        standing
    }

    pub fn square_attacked(&self, index: u8, color: Color) -> bool {
        self.square_attacked_through(index, color, self.black | self.white)
    }

    /// Whether `color` attacks the square a king steps to from `from`, with
    /// the king taken off `from`: the step's legality, asked before it is made.
    #[inline(always)]
    fn king_step_attacked(&self, from: u8, to: u8, color: Color) -> bool {
        self.square_attacked_through(to, color, (self.black | self.white) & !(1u64 << from))
    }

    /// `square_attacked` with the sliders read through `all`.
    #[inline(always)]
    fn square_attacked_through(&self, index: u8, color: Color, all: u64) -> bool {
        let attack_masks = &ATTACK_MASKS;
        let magic = &MAGIC;
        let (color_mask, _) = self.sides(color);
        if (attack_masks.pawn_attackers_of(index, color) & self.pawns() & color_mask) > 0 {
            return true;
        }

        if (attack_masks.knights[index as usize] & self.knights() & color_mask) > 0 {
            return true;
        }

        let bishop_or_queen = (self.bishops() | self.queens()) & color_mask;
        if (attack_masks.diagonal[index as usize] & bishop_or_queen) > 0 {
            let move_mask = magic.get_diagonal_move(index, all);
            if (move_mask & bishop_or_queen) > 0 {
                return true;
            }
        }

        let rook_or_queen = (self.rooks() | self.queens()) & color_mask;
        if (attack_masks.straight[index as usize] & rook_or_queen) > 0 {
            let move_mask = magic.get_straight_move(index, all);
            if (move_mask & rook_or_queen) > 0 {
                return true;
            }
        }

        (attack_masks.kings[index as usize] & self.kings() & color_mask) > 0
    }

    /// Whether a rook line (`STRAIGHT`) or a bishop line of `color`'s reaches
    /// `index` through the occupancy as it stands: the one slider kind of
    /// `square_attacked`, for the legality probe that knows which kind a
    /// move could have opened.
    #[inline(always)]
    fn slider_reaches<const STRAIGHT: bool>(&self, index: u8, color: Color) -> bool {
        let (theirs, _) = self.sides(color);
        let all = self.black | self.white;
        let magic = &MAGIC;
        if STRAIGHT {
            magic.get_straight_move(index, all) & (self.rooks() | self.queens()) & theirs != 0
        } else {
            magic.get_diagonal_move(index, all) & (self.bishops() | self.queens()) & theirs != 0
        }
    }

    /// Every piece of either colour bearing on `index` through `occupied`.
    /// `square_attacked` keeps its own reading, which stops at the first
    /// attacker it finds: written over this it measured 0.36% more
    /// instructions (cdffd6d).
    #[inline]
    fn attackers_to(&self, index: u8, occupied: u64) -> u64 {
        (self.steppers_onto(index) | self.sliders_onto(index, occupied)) & occupied
    }

    /// The pawns, knights and kings bearing on `index`: the half of
    /// `attackers_to` that does not depend on the occupancy.
    #[inline]
    fn steppers_onto(&self, index: u8) -> u64 {
        let attack_masks = &ATTACK_MASKS;
        let i = index as usize;
        let pawns = ((attack_masks.white_pawns[i] & self.white)
            | (attack_masks.black_pawns[i] & self.black))
            & self.pawns();
        pawns | (attack_masks.knights[i] & self.knights()) | (attack_masks.kings[i] & self.kings())
    }

    /// The bishops, rooks and queens bearing on `index` through `occupied`.
    #[inline]
    fn sliders_onto(&self, index: u8, occupied: u64) -> u64 {
        let attack_masks = &ATTACK_MASKS;
        let magic = &MAGIC;
        let i = index as usize;
        let mut attackers = 0;
        let diagonal = self.bishops() | self.queens();
        if attack_masks.diagonal[i] & diagonal != 0 {
            attackers |= magic.get_diagonal_move(index, occupied) & diagonal;
        }
        let straight = self.rooks() | self.queens();
        if attack_masks.straight[i] & straight != 0 {
            attackers |= magic.get_straight_move(index, occupied) & straight;
        }
        attackers
    }

    /// The least valuable piece of `set`: the bit of one such piece and what
    /// it is. `set` is a subset of one side's pieces.
    fn least_valuable(&self, set: u64) -> Option<(u64, Piece)> {
        // every swap ends by asking this of an empty set
        if set == 0 {
            return None;
        }
        for piece in Piece::PIECES {
            let subset = set & self.pieces[piece as usize];
            if subset != 0 {
                return Some((subset & subset.wrapping_neg(), piece));
            }
        }
        None
    }

    /// Static exchange evaluation: what this capture wins, in centipawns,
    /// once every profitable recapture on its square has been traded through.
    ///
    /// En passant is played exactly: the pawn taken is lifted from its own
    /// square, so a slider it was blocking joins the swap. A promotion is
    /// counted as the pawn it was on both sides of the exchange, which
    /// undervalues promoting captures; the ordering promotions get is theirs
    /// to fix. Pins are ignored. A move with no victim is worth zero.
    ///
    /// Most swaps are answered at an early exit or from `swap_table`, which
    /// give what the walk would. A swap a slider can join, or with a side of
    /// more than three attackers, is walked.
    pub(crate) fn see(&self, m: &Play) -> i32 {
        let Some(victim) = m.capture else {
            return 0;
        };
        let won = SEE_VALUES[victim as usize];
        let mut occupied = self.white | self.black;
        occupied &= !(1u64 << m.from);
        if m.en_passant {
            occupied &= !(1u64 << behind(m.to, self.active_color));
        }
        let (ours, theirs) = self.sides(self.active_color);
        let bearing = self.attackers_to(m.to, occupied);
        let defenders = bearing & theirs;
        if defenders == 0 {
            debug_assert_eq!(won, self.swap_walk(m), "{m}: an undefended capture");
            return won;
        }
        // the sliders on the square's lines that do not bear on it yet: the
        // only pieces a capture could uncover
        let i = (m.to & 63) as usize;
        let behind = occupied & !bearing;
        let lined = ((ATTACK_MASKS.diagonal[i] & (self.bishops() | self.queens()))
            | (ATTACK_MASKS.straight[i] & (self.rooks() | self.queens())))
            & behind;
        let attackers = bearing & ours;
        let capturer = self.squares[(m.from & 63) as usize].map_or(6, |p| p as usize);
        if attackers == 0 && lined & ours == 0 {
            // the defender takes back and nothing of ours can follow
            let after = won - SEE_VALUES.get(capturer).copied().unwrap_or(0);
            debug_assert_eq!(after, self.swap_walk(m), "{m}: one recapture");
            return after;
        }
        // a slider that bears through the occupancy with every direct
        // attacker gone is the only kind that can join as they leave, so
        // none there means none at all
        if lined != 0 && self.sliders_onto(m.to, behind) & behind != 0 {
            return self.swap_walk(m);
        }
        let at = swap_table::CAPTURER_BLOCK[capturer]
            + usize::from(swap_table::OURS[self.attacker_code(attackers)])
            + usize::from(swap_table::THEIRS[self.attacker_code(defenders)]);
        // a side with more than three attackers reads past the table
        match swap_table::TABLE.get(at) {
            Some(&back) => {
                let after = won - 100 * i32::from(back);
                debug_assert_eq!(after, self.swap_walk(m), "{m}: the swap table");
                after
            }
            None => self.swap_walk(m),
        }
    }

    /// A side's direct attackers packed as `swap_table` counts them, masked to
    /// its code tables' length.
    #[inline(always)]
    fn attacker_code(&self, set: u64) -> usize {
        let mut code = 0;
        for index in squares(set) {
            let at = (index & 63) as usize;
            code += swap_table::PLACE_VALUE[self.squares[at].map_or(6, |p| p as usize)];
        }
        code & (swap_table::CODES - 1)
    }

    /// The swap walked: the least valuable attacker captures on each side in
    /// turn, sliders behind a capturer joining as the line opens, and a
    /// negamax fold over the recorded gains lets either side stop where
    /// continuing stands worse. `see` comes here for the exchanges a slider
    /// can join and for a side with more than three attackers.
    #[inline(never)]
    fn swap_walk(&self, m: &Play) -> i32 {
        let Some(victim) = m.capture else {
            return 0;
        };
        // more slots than pieces that could join one square's swap from a
        // legal position. A parsed one can bring more (`from_fen` bounds
        // neither the number of pieces nor what they are), so the loop
        // stops at the last slot rather than write past it. Every slot is
        // written before it is read: `d` counts the swap up and the fold
        // reads it down
        let mut gain = [const { MaybeUninit::<i32>::uninit() }; 32];
        gain[0].write(SEE_VALUES[victim as usize]);
        let mut occupied = self.white | self.black;
        occupied &= !(1u64 << m.from);
        if m.en_passant {
            occupied &= !(1u64 << behind(m.to, self.active_color));
        }
        let mut on_square = self
            .get_piece_index(m.from)
            .expect("a capture moves a piece of ours");
        let mut side = !self.active_color;
        let mut d = 0;
        // masking by `occupied` drops the steppers that have already captured
        let steppers = self.steppers_onto(m.to);
        loop {
            let side_mask = match side {
                Color::White => self.white,
                Color::Black => self.black,
            };
            let attackers = (steppers | self.sliders_onto(m.to, occupied)) & occupied & side_mask;
            let Some((bit, piece)) = self.least_valuable(attackers) else {
                break;
            };
            // a swap the slots cannot hold ends where they run out, as
            // though the next capturer had declined
            if d + 1 == gain.len() {
                break;
            }
            d += 1;
            // SAFETY: slot `d - 1` was written before `d` reached this
            // value, slot zero above and every later one here
            let taken = unsafe { gain[d - 1].assume_init() };
            gain[d].write(SEE_VALUES[on_square as usize] - taken);
            // taking a king ends the swap: the side whose king would be
            // taken could not legally have captured here, which the fold
            // reads off the king's price
            if matches!(on_square, Piece::King) {
                break;
            }
            occupied &= !bit;
            on_square = piece;
            side = !side;
        }
        // at each step the side to move keeps the better of stopping and
        // the exchange it recorded
        while d > 0 {
            // SAFETY: the loop above wrote every slot up to the `d` it left
            let (stop, go_on) = unsafe { (gain[d - 1].assume_init(), gain[d].assume_init()) };
            gain[d - 1].write(-(-stop).max(go_on));
            d -= 1;
        }
        // SAFETY: slot zero was written before the swap began
        unsafe { gain[0].assume_init() }
    }
}

impl Board {
    /// How many times this position has already appeared, not counting the
    /// position itself, stopping once `enough` have been found.
    ///
    /// Every other ply is looked at: a key carries the side to move and
    /// every ply hands the move over, so an entry an odd number of plies
    /// back can never equal this key.
    fn prior_occurrences(&self, enough: usize) -> usize {
        let window = self.repetition_window();
        let mut found = 0;
        let mut back = 2;
        while back <= window {
            if self.keys[history_index(self.ply - back)] == self.key {
                found += 1;
                if found >= enough {
                    return found;
                }
            }
            back += 2;
        }
        found
    }

    /// How many plies back a repetition can be found. Only the fifty move
    /// window can hold one, since a pawn move or a capture puts the position
    /// out of reach for good, and a fen can claim a count longer than the
    /// history or the game. Nothing before a pass counts either: `has_repeated`
    /// says why.
    fn repetition_window(&self) -> usize {
        self.fifty_move_rule
            .min(self.ply)
            .min(self.plies_since_pass as usize)
            .min(HISTORY_PLIES - 1)
    }

    /// The move number, as the fen prints it: `from_fen` starts the ply at
    /// twice the number it read, one more with black to move, so the number
    /// is the ply halved and needs no keeping.
    pub(crate) fn move_number(&self) -> usize {
        self.ply / 2
    }

    /// True on the third occurrence, which is when a game is actually drawn.
    /// Nothing in the search calls it; it is the rule `has_repeated` is
    /// measured against, and what the tests contrast it with.
    #[allow(dead_code)]
    pub(crate) fn is_repetition(&self) -> bool {
        self.prior_occurrences(2) >= 2
    }

    /// True once this position has come up before. Inside a search that is
    /// enough to call it a draw: a position reached twice can be reached a
    /// third time by whichever side wants it, and waiting for the third
    /// costs four plies of depth to see what is available now.
    ///
    /// A claim here is a claim that a legal path came back to this position,
    /// which is why the window stops at the last pass. A pass is not a move
    /// either side has, so a position before it reached again after it was
    /// reached by a line no game can play. Counted, it lets the pass take a
    /// draw no rule grants, and a side that is losing then fails high on it.
    pub fn has_repeated(&self) -> bool {
        self.prior_occurrences(1) >= 1
    }

    /// Whether the side to move has a legal move at all. Asked where a draw
    /// rule and a mate could coincide, and behind the king test at pawn-only
    /// quiescence nodes, so it plays the moves rather than keeping anything
    /// incremental.
    pub fn has_legal_move(&mut self) -> bool {
        let moves = self.evasions();
        for m in &moves {
            if self.make_move(m) {
                self.undo_move();
                return true;
            }
        }
        false
    }

    /// `has_legal_move` for a side not in check, asked at quiescence nodes
    /// where it would cost a move generation each. The king is tried first
    /// from the boards: out of check, a square the king can step to that no
    /// enemy piece attacks is a legal move, since no line runs through the
    /// king to be opened by its leaving. Only a king with no such square has
    /// its side's moves played out.
    pub(crate) fn has_legal_move_out_of_check(&mut self) -> bool {
        debug_assert!(!self.in_check());
        let (ours, _) = self.sides(self.active_color);
        let enemy = !self.active_color;
        let steps = king_attacks(self.king_index(self.active_color)) & !ours;
        let king_can_move = squares(steps).any(|to| !self.square_attacked(to, enemy));
        debug_assert!(!king_can_move || self.has_legal_move());
        king_can_move || self.has_legal_move()
    }

    /// A guess at the key the position has after `play`, from the squares
    /// alone and before anything is copied, for fetching the child's table
    /// bucket while the move is made (`TranspositionTable::prefetch`).
    /// Nothing may read it as the key.
    ///
    /// It is the key exactly for a move that takes or leaves a piece on its
    /// two squares and changes nothing else. It is wrong for a castle, a
    /// promotion, an en passant capture, a move that changes the castle
    /// rights and a double push a pawn can answer, which together are few
    /// enough that pricing them here would cost more than the buckets they
    /// miss. An en passant square standing before the move is taken out,
    /// since every reply to such a push would otherwise miss.
    #[inline(always)]
    pub(crate) fn key_after_guess(&self, play: &Play) -> u64 {
        self.guess_base()
            .key_after(play, self.get_piece_index(play.from))
    }

    /// What `key_after_guess` reads of the position alone, for a node that
    /// guesses once a child: every child is made from the same position, so
    /// the base built before the first stands for them all.
    #[inline(always)]
    pub(crate) fn guess_base(&self) -> GuessBase {
        let position: &Position = self;
        let color = position.active_color;
        let mut key = position.key ^ ZOBRIST.side;
        if let Some(en_passant) = position.en_passant {
            key ^= ZOBRIST.en_passant_key(en_passant.as_index());
        }
        GuessBase {
            key,
            own: ZOBRIST.piece_rows(color),
            theirs: ZOBRIST.piece_rows(!color),
        }
    }

    /// Make a move, with 32 byte registers where the processor has them.
    ///
    /// The build plays on processors without AVX2, so the make asks as it
    /// runs, as the net's leaf does. The whole make is compiled twice rather
    /// than its vector loops alone: a function compiled for AVX2 cannot be
    /// inlined into one that is not, so the loops alone would each be a call
    /// out of the make. Out of line, so that the search's callers hold a
    /// call and not the test.
    #[inline(never)]
    pub(crate) fn make_move(&mut self, play: &Play) -> bool {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has been asked for the one feature the
            // function needs
            return unsafe { self.make_move_avx2(play) };
        }
        self.make_move_plain(play)
    }

    #[inline(never)]
    fn make_move_plain(&mut self, play: &Play) -> bool {
        self.make_move_impl::<true, false>(play)
    }

    /// `make_move_plain` compiled for AVX2: the copy and the net's lanes
    /// take half the vectors, from the same source.
    ///
    /// # Safety
    ///
    /// The processor has to have AVX2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn make_move_avx2(&mut self, play: &Play) -> bool {
        self.make_move_impl::<true, true>(play)
    }

    /// Perft counts with MAINTAIN_CHECKERS off: the legality probe then runs
    /// unconditionally, since the stale checkers cannot be consulted, and
    /// `checkers_given` is skipped. The walk's moves are played on copies,
    /// so the board's checkers are intact once it unwinds.
    ///
    /// `WIDE` copies the slot 32 bytes at a time, and only `make_move_avx2`
    /// may ask for it. Inlined into each of its callers, so that each is one
    /// function compiled for its own registers.
    #[inline(always)]
    fn make_move_impl<const MAINTAIN_CHECKERS: bool, const WIDE: bool>(
        &mut self,
        play: &Play,
    ) -> bool {
        // A king step is legal exactly when its landing square is unattacked
        // with the king lifted off its own square, so it is settled from the
        // boards before anything moves. An illegal one (most illegal moves
        // are king steps) then costs no copy. A walk that keeps no checkers
        // skips this test and takes the probe after the move; the debug build
        // checks every refused step against that probe.
        //
        // The guard compares the from square with the kept king square, so a
        // castle takes the test too, and the probe after the move as well,
        // since its rook changes the lines. The test cannot refuse a castle
        // the generator offers, which it offers only over unattacked squares,
        // and its answer would be right if it did: the rook's move can only
        // block a line through the king's own square, where an attack is a
        // check that no castle may leave.
        let here = self.ply % STACK_PLIES;
        if MAINTAIN_CHECKERS
            && play.from == self.slot(here).king_squares[self.slot(here).active_color as usize]
            && self
                .slot(here)
                .king_step_attacked(play.from, play.to, !self.slot(here).active_color)
        {
            debug_assert!(
                !{ *self.slot(here) }.play_in_place::<false>(play, &self.slot(here).net),
                "the king step test refused a legal {}",
                play
            );
            return false;
        }
        self.keys[history_index(self.ply)] = self.slot(here).key;
        let next = (self.ply + 1) % STACK_PLIES;
        self.copy_slot::<false, WIDE>(here, next);
        let (parent, child) = self.parent_and_child(here, next);
        if child.play_in_place::<MAINTAIN_CHECKERS>(play, &parent.net) {
            self.ply += 1;
            self.line_ply += 1;
            true
        } else {
            false
        }
    }

    #[inline(always)]
    fn slot(&self, index: usize) -> &Position {
        // SAFETY: every caller names the slot at the ply, or one a make has
        // just copied into. Both are written: a parse writes every slot, a
        // make writes the one it steps onto, and a detached board, which
        // writes only the slot at its root and each slot it then steps
        // onto, cannot take a move back (`Detached`), so its ply never falls
        // below the root's slot
        unsafe { self.stack[index].assume_init_ref() }
    }

    #[inline(always)]
    fn slot_mut(&mut self, index: usize) -> &mut Position {
        // SAFETY: as `slot`
        unsafe { self.stack[index].assume_init_mut() }
    }

    /// The slot a make reads and the one it writes.
    #[inline(always)]
    fn parent_and_child(&mut self, here: usize, next: usize) -> (&Position, &mut Position) {
        debug_assert!(here < STACK_PLIES && next == (here + 1) % STACK_PLIES);
        // SAFETY: both indices are inside the stack and they differ, since
        // `next` follows `here` in a ring of more than one slot, so the
        // shared borrow and the exclusive one do not overlap. Both slots are
        // written. The parent is as `slot` says. The child has been written
        // by a parse, which writes every slot, or by `Detached::make_move`,
        // and the make's copy has since written all of it but the net's
        // lanes. Those are still the lanes of whatever position stood there
        // last, which is a valid `Net`, and `play_in_place` writes them
        // before anything reads them
        unsafe {
            let base = self.stack.as_mut_ptr();
            // Miri passes a reference to a slot nobody has written, so under
            // it the child's slot is read as a value, which it does report.
            // That is what holds `Detached::make_move` to its write
            #[cfg(miri)]
            let _: Position = (*base.add(next)).assume_init_read();
            (
                (*base.add(here)).assume_init_ref(),
                (*base.add(next)).assume_init_mut(),
            )
        }
    }

    /// A copy of the board that holds the current position and the keys
    /// before it, and none of the positions below it. A whole clone copies
    /// the stack, 180 KB, where this copies 704 bytes and the keys, and
    /// allocates rather than moving a board through the stack.
    pub(crate) fn detached(&self) -> Detached {
        let mut board = Box::<Board>::new_uninit();
        let at = board.as_mut_ptr();
        // SAFETY: the stack's slots are `MaybeUninit`, so a board is valid
        // with the other three fields written and one slot, the one at its
        // ply, which every read of a slot names
        unsafe {
            std::ptr::addr_of_mut!((*at).stack[self.ply % STACK_PLIES])
                .write(MaybeUninit::new(**self));
            std::ptr::addr_of_mut!((*at).ply).write(self.ply);
            std::ptr::addr_of_mut!((*at).line_ply).write(self.line_ply);
            std::ptr::addr_of_mut!((*at).keys).write(self.keys);
            Detached(board.assume_init())
        }
    }

    /// One slot of the stack copied into another, aligned loads and
    /// stores of [`POSITION_LANES`] lanes. An assignment compiles to a call to
    /// `memmove`, since the compiler cannot tell the two slots apart.
    ///
    /// Without `NET` the net's lanes are left out, for a make, which writes
    /// them from the parent's (`play_in_place`). They are 512 of the slot's
    /// 704 bytes. `WIDE` takes the lanes in pairs, 32 bytes at a time, and
    /// is for a caller compiled for AVX2.
    #[inline(always)]
    fn copy_slot<const NET: bool, const WIDE: bool>(&mut self, from: usize, to: usize) {
        debug_assert!(from < STACK_PLIES && to < STACK_PLIES);
        #[cfg(target_arch = "x86_64")]
        // SAFETY: both callers reduce the indices modulo the stack's length,
        // so both pointers fall inside the array, and a slot is aligned to
        // 64 and is POSITION_LANES whole lanes long, an even count, so each
        // lane and each pair of lanes is aligned and inside it. Each is read
        // before it is written. The 32 byte moves are AVX instructions only
        // inside `make_move_avx2`, the one caller that asks for them
        unsafe {
            use std::arch::x86_64::{__m128i, __m256i};
            let base = self.stack.as_mut_ptr();
            if WIDE {
                let src = base.add(from) as *const MaybeUninit<__m256i>;
                let dst = base.add(to) as *mut MaybeUninit<__m256i>;
                for pair in 0..POSITION_LANES / 2 {
                    if NET || !(NET_FIRST / 2..NET_END / 2).contains(&pair) {
                        dst.add(pair).write(src.add(pair).read());
                    }
                }
            } else {
                let src = base.add(from) as *const MaybeUninit<__m128i>;
                let dst = base.add(to) as *mut MaybeUninit<__m128i>;
                for lane in 0..POSITION_LANES {
                    if NET || !(NET_FIRST..NET_END).contains(&lane) {
                        dst.add(lane).write(src.add(lane).read());
                    }
                }
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.stack[to] = self.stack[from];
        }
    }

    /// Take back a move or a pass: the ply steps back to the parent's slot.
    #[inline(always)]
    pub(crate) fn undo_move(&mut self) {
        self.ply -= 1;
        self.line_ply -= 1;
        self.debug_assert_state_in_step();
    }

    /// Hand the move to the other side without touching a piece. Not a
    /// chess move: the search passes to ask what a position is worth to a
    /// side that does nothing.
    ///
    /// The fifty move counter runs on, so near the horizon passing does not
    /// buy the side to move its way out of a draw. The repetition window
    /// starts again at the pass; `has_repeated` has the reasoning.
    pub(crate) fn make_null_move(&mut self) {
        debug_assert!(!self.in_check(), "a side in check cannot pass");
        let here = self.ply % STACK_PLIES;
        self.keys[history_index(self.ply)] = self.slot(here).key;
        let next = (self.ply + 1) % STACK_PLIES;
        self.copy_slot::<true, false>(here, next);
        self.ply += 1;
        self.line_ply += 1;
        let child = self.slot_mut(next);
        if let Some(en_passant) = child.en_passant {
            child.key ^= ZOBRIST.en_passant_key(en_passant.as_index());
            child.en_passant = None;
        }
        child.active_color = !child.active_color;
        child.key ^= ZOBRIST.side;
        child.fifty_move_rule += 1;
        child.plies_since_pass = 0;
        child.checkers = 0;

        self.debug_assert_state_in_step();
        debug_assert_eq!(
            self.checkers,
            self.recompute_checkers(),
            "checkers out of step after a pass"
        );
    }

    /// Take the pass back, as `undo_move` takes back a move.
    pub(crate) fn undo_null_move(&mut self) {
        self.undo_move();
    }
}

impl Position {
    /// The move played on this position where it stands, the child's slot
    /// already holding a copy of its parent in everything but the net's
    /// lanes. Those are written here from `parent`, the parent's lanes, and
    /// nothing reads the child's before that. False if the move exposes its
    /// own king, and the slot is then left as scratch.
    #[inline(always)]
    fn play_in_place<const MAINTAIN_CHECKERS: bool>(&mut self, play: &Play, parent: &Net) -> bool {
        let opposing_color = !self.active_color;
        let old_castle = self.castle;
        let bits = old_castle.bits()
            & CASTLE_LEAVING[play.from as usize]
            & CASTLE_LANDING[play.to as usize];
        // on most moves the old and new castle keys would cancel
        if bits != old_castle.bits() {
            self.castle = CastlePermissions::from_bits(bits);
            self.key ^= ZOBRIST.castle_key(old_castle) ^ ZOBRIST.castle_key(self.castle);
        }
        if let Some(en_passant) = self.en_passant {
            self.key ^= ZOBRIST.en_passant_key(en_passant.as_index());
        }
        self.en_passant = None;
        self.fifty_move_rule += 1;
        self.plies_since_pass = self.plies_since_pass.saturating_add(1);

        if self.pawns().is_bit_set(play.from) {
            self.fifty_move_rule = 0;
            if (play.from as isize - play.to as isize).abs() == 16 {
                // the square passed over belongs in the key only if a pawn
                // can take on it. Hashing it unconditionally makes one
                // position hash two ways, which costs transposition hits and
                // hides a repetition either side of a double push
                let passed = behind(play.to, self.active_color);
                if self.pawn_can_capture_on(passed, opposing_color) {
                    self.en_passant = Some(Coordinate::from_index(passed));
                    self.key ^= ZOBRIST.en_passant_key(passed);
                }
            }
        }

        // The pieces move, and the child's lanes are written once, from the
        // parent's and the pieces the move touched. Each arm writes them for
        // itself, so that the count of those pieces is known as it compiles.
        let from_piece = self
            .get_piece_index(play.from)
            .expect("The from square must always be occupied");
        let color = self.active_color;
        let landed = if play.promote.is_some() | play.en_passant | play.castle {
            self.play_displacing(play, from_piece, parent)
        } else if let Some(capture) = play.capture {
            self.fifty_move_rule = 0;
            self.lift_or_drop::<false>(play.to, capture, opposing_color);
            self.shift(play.from, play.to, from_piece, color);
            self.net.step(
                parent,
                self.king_squares,
                [(play.to, from_piece, color)],
                [
                    (play.from, from_piece, color),
                    (play.to, capture, opposing_color),
                ],
            );
            from_piece
        } else {
            self.shift(play.from, play.to, from_piece, color);
            self.net.step(
                parent,
                self.king_squares,
                [(play.to, from_piece, color)],
                [(play.from, from_piece, color)],
            );
            from_piece
        };

        if from_piece == Piece::King && eval::crosses_middle(play.from, play.to) {
            self.recount_net(color);
        }

        let king_index = self.king_index(self.active_color);
        // A move can only expose its own king when there was a check to walk
        // back into, the king itself moved, en passant emptied a second
        // square, or a square on a line through the king was vacated. Any
        // other move leaves the king as unattacked as it was. The first
        // three take the full probe, except a king step settled above, which
        // takes none. The fourth takes one slider probe: the king stood
        // unattacked, so the only attack the move can open runs through the
        // square it left, a rook line or a bishop line and never both, and
        // the landing square can only block a line. A probe from the king
        // over the occupancy as it now stands reads every line of that kind
        // at once, and any it finds open is the one the move opened.
        // `checkers` still holds the mover's own checkers here; it is
        // replaced below once the move stands.
        let attack_masks = &ATTACK_MASKS;
        let probe = if MAINTAIN_CHECKERS && from_piece == Piece::King && !play.castle {
            Exposure::None
        } else if !MAINTAIN_CHECKERS
            || self.checkers != 0
            || from_piece == Piece::King
            || play.en_passant
        {
            Exposure::Whole
        } else if attack_masks.straight[king_index as usize].is_bit_set(play.from) {
            Exposure::Straight
        } else if attack_masks.diagonal[king_index as usize].is_bit_set(play.from) {
            Exposure::Diagonal
        } else {
            Exposure::None
        };
        self.active_color = opposing_color;
        self.key ^= ZOBRIST.side;
        self.debug_assert_state_in_step();
        let exposed = match probe {
            Exposure::Whole => self.square_attacked(king_index, opposing_color),
            Exposure::Straight => self.slider_reaches::<true>(king_index, opposing_color),
            Exposure::Diagonal => self.slider_reaches::<false>(king_index, opposing_color),
            Exposure::None => false,
        };
        debug_assert_eq!(
            exposed,
            self.square_attacked(king_index, opposing_color),
            "the line probe and the full probe disagree after {}",
            play
        );
        if exposed {
            false
        } else {
            if MAINTAIN_CHECKERS {
                self.checkers = self.checkers_given(play, landed);
                debug_assert_eq!(
                    self.checkers,
                    self.recompute_checkers(),
                    "checkers out of step after {}",
                    play
                );
            }
            true
        }
    }
}

impl Position {
    /// The pieces and the lanes of a promotion, an en passant capture or a
    /// castle. They are about one move in fifty, so they are kept out of
    /// line and `play_in_place` holds the quiet move and the plain capture.
    /// Answers the piece that stands on the to square afterwards.
    #[inline(never)]
    fn play_displacing(&mut self, play: &Play, from_piece: Piece, parent: &Net) -> Piece {
        let color = self.active_color;
        let mut taken = None;
        if play.en_passant {
            let square = behind(play.to, color);
            self.lift_or_drop::<false>(square, Piece::Pawn, !color);
            taken = Some((square, Piece::Pawn, !color));
        } else if let Some(capture) = play.capture {
            // a capturing promotion, a pawn's move, so the fifty move
            // counter is already zero
            self.lift_or_drop::<false>(play.to, capture, !color);
            taken = Some((play.to, capture, !color));
        }
        let left = (play.from, from_piece, color);
        let landed = match play.promote {
            // a promotion is not a relocation: the material and the phase
            // both change
            Some(promote) => {
                self.lift_or_drop::<false>(play.from, from_piece, color);
                self.lift_or_drop::<true>(play.to, promote.into(), color);
                promote.into()
            }
            None => {
                self.shift(play.from, play.to, from_piece, color);
                from_piece
            }
        };
        let arrived = (play.to, landed, color);
        if play.castle {
            let (from, to) = match play.to {
                C1 => (A1, D1),
                C8 => (A8, D8),
                G1 => (H1, F1),
                G8 => (H8, F8),
                _ => unreachable!(),
            };
            self.shift(from, to, Piece::Rook, color);
            self.net.step(
                parent,
                self.king_squares,
                [arrived, (to, Piece::Rook, color)],
                [left, (from, Piece::Rook, color)],
            );
        } else if let Some(taken) = taken {
            self.net
                .step(parent, self.king_squares, [arrived], [left, taken]);
        } else {
            self.net.step(parent, self.king_squares, [arrived], [left]);
        }
        landed
    }

    /// One side's lanes counted from every piece, once its king stands where
    /// it is going to.
    #[inline(always)]
    fn recount_net(&mut self, side: Color) {
        let king = self.king_squares[side as usize];
        let colors = [self.black, self.white];
        self.net.recount(side, king, &self.pieces, colors);
    }

    /// Move a piece on the boards and `squares` alone. Its caller,
    /// `shift`, keeps the keys and the accumulator.
    #[inline(always)]
    fn relocate_bare(&mut self, from: u8, to: u8, piece: Piece, color: Color) {
        let both = (1u64 << from) | (1u64 << to);
        self.pieces[piece as usize] ^= both;
        match color {
            Color::Black => self.black ^= both,
            Color::White => self.white ^= both,
        }
        self.squares[(from & 63) as usize] = None;
        self.squares[(to & 63) as usize] = Some(piece);
        if piece == Piece::King {
            self.king_squares[color as usize] = to;
        }
    }

    /// Put down or pick up a piece on the boards and `squares` alone. Its
    /// callers, `set_piece_index` and `lift_or_drop`, assert that a set lands
    /// on an empty square and a clear on an occupied one, so this never asks
    /// what was standing there.
    #[inline(always)]
    fn place_bare<const SET: bool>(&mut self, index: u8, piece: Piece, color: Color) {
        let board = &mut self.pieces[piece as usize];
        if SET {
            board.set_bit(index);
        } else {
            board.clear_bit(index);
        }
        self.squares[(index & 63) as usize] = if SET { Some(piece) } else { None };
        let side = match color {
            Color::Black => &mut self.black,
            Color::White => &mut self.white,
        };
        if SET {
            side.set_bit(index);
        } else {
            side.clear_bit(index);
        }
    }

    /// Move a piece between two squares in everything but the net's lanes,
    /// which a make writes from the parent's. A lift and a drop would change
    /// the material and the phase and change them back, so this leaves both
    /// alone.
    #[inline(always)]
    fn shift(&mut self, from: u8, to: u8, piece: Piece, color: Color) {
        debug_assert!((self.black | self.white).is_bit_set(from));
        debug_assert!(!(self.black | self.white).is_bit_set(to));
        let left = eval::row(from, piece, color);
        let arrived = eval::row(to, piece, color);
        self.key ^= left.key ^ arrived.key;
        self.eval.relocate(left, arrived);
        self.relocate_bare(from, to, piece, color);
    }

    /// Put down or pick up a piece in everything but the net's lanes, which
    /// a make writes from the parent's.
    #[inline(always)]
    fn lift_or_drop<const SET: bool>(&mut self, index: u8, piece: Piece, color: Color) {
        debug_assert_eq!(
            self.get_piece_and_color_index(index),
            if SET { None } else { Some((piece, color)) }
        );
        let row = eval::row(index, piece, color);
        self.key ^= row.key;
        self.eval.count::<SET>(row, piece);
        self.place_bare::<SET>(index, piece, color);
    }

    /// The castle rights this position has the pieces for: a right whose king
    /// or rook is not on the square the castle moves it from is dropped.
    ///
    /// The generator reads the right rather than the pieces, so a right held
    /// over a king somewhere else is a castle out of that square, and
    /// make_move relocates whatever sits on the rook's corner as though it
    /// were the rook. Only `from_fen` can produce such a right.
    fn rights_the_pieces_bear_out(&self) -> CastlePermissions {
        let holds = |index: u8, piece: Piece, color: Color| {
            self.get_piece_and_color_index(index) == Some((piece, color))
        };
        let white_king = holds(E1, Piece::King, Color::White);
        let black_king = holds(E8, Piece::King, Color::Black);
        let mut borne_out = CastlePermissions::ALL;
        for (right, standing) in [
            (
                CastlePermissions::WHITE_KING_SIDE,
                white_king && holds(H1, Piece::Rook, Color::White),
            ),
            (
                CastlePermissions::WHITE_QUEEN_SIDE,
                white_king && holds(A1, Piece::Rook, Color::White),
            ),
            (
                CastlePermissions::BLACK_KING_SIDE,
                black_king && holds(H8, Piece::Rook, Color::Black),
            ),
            (
                CastlePermissions::BLACK_QUEEN_SIDE,
                black_king && holds(A8, Piece::Rook, Color::Black),
            ),
        ] {
            if !standing {
                borne_out &= !right;
            }
        }
        CastlePermissions::from_bits(self.castle.bits() & borne_out)
    }

    /// Whether an en passant capture on this square is one this position can
    /// actually make: the rank a double push crosses, a pawn of ours placed
    /// to take there, the square itself empty, and the pawn the capture
    /// removes standing behind it.
    ///
    /// The pawn placed to take is make_move's own rule and says whether the
    /// square belongs in the key. The generator emits the capture from the
    /// square alone and checks none of the rest; without them make_move
    /// clears a pawn from a square holding something else, or lands the
    /// capturer on top of a piece nothing took.
    fn en_passant_can_be_played(&self, index: u8) -> bool {
        let rank = rank_of(index);
        let crossed = match self.active_color {
            Color::White => 6,
            Color::Black => 3,
        };
        if rank != crossed {
            return false;
        }
        // the rank check above is what keeps this on the board
        let taken = behind(index, self.active_color);
        self.pawn_can_capture_on(index, self.active_color)
            && !(self.white | self.black).is_bit_set(index)
            && self.get_piece_and_color_index(taken) == Some((Piece::Pawn, !self.active_color))
    }

    /// Whether a pawn of this colour is placed to take on this square.
    fn pawn_can_capture_on(&self, index: u8, capturer: Color) -> bool {
        let (pawns, _) = self.sides(capturer);
        ATTACK_MASKS.pawn_attackers_of(index, capturer) & self.pawns() & pawns != 0
    }

    #[inline]
    pub(crate) fn pawns(&self) -> u64 {
        self.pieces[Piece::Pawn as usize]
    }

    #[inline]
    pub(crate) fn knights(&self) -> u64 {
        self.pieces[Piece::Knight as usize]
    }

    #[inline]
    pub(crate) fn bishops(&self) -> u64 {
        self.pieces[Piece::Bishop as usize]
    }

    #[inline]
    pub(crate) fn rooks(&self) -> u64 {
        self.pieces[Piece::Rook as usize]
    }

    #[inline]
    pub(crate) fn queens(&self) -> u64 {
        self.pieces[Piece::Queen as usize]
    }

    #[inline]
    pub(crate) fn kings(&self) -> u64 {
        self.pieces[Piece::King as usize]
    }

    /// Where this side's king stands. Every board has exactly one king a side,
    /// which is what `from_fen` checks for: without a king this returns 64 and
    /// the attack masks are indexed off the end.
    #[inline]
    pub(crate) fn king_index(&self, color: Color) -> u8 {
        self.king_squares[color as usize]
    }

    /// This side's pieces and the other side's, in that order.
    #[inline]
    pub(crate) fn sides(&self, color: Color) -> (u64, u64) {
        match color {
            Color::White => (self.white, self.black),
            Color::Black => (self.black, self.white),
        }
    }

    /// Whether the side to move stands in check, read from the checkers
    /// `make_move` maintains rather than by probing the king's square.
    pub fn in_check(&self) -> bool {
        self.checkers != 0
    }

    /// Whether the side to move has anything but pawns and its king. A side
    /// that has not is the side zugzwang happens to: every move it has
    /// commits a pawn or the king, so the static eval is no floor there.
    pub fn has_non_pawn_material(&self) -> bool {
        let ours = match self.active_color {
            Color::White => self.white,
            Color::Black => self.black,
        };
        ours & !(self.pawns() | self.kings()) != 0
    }

    /// Whether what stands on the board cannot mate, whoever is to move and
    /// however the pieces are placed. A fact about the material, not the
    /// path.
    ///
    /// Four signatures: two bare kings; a lone minor; two knights against a
    /// bare king, where mate exists but cannot be forced; and bishops all on
    /// one square colour with no knight, whichever side owns them. Two
    /// minors that cancel (a knight each, bishops on opposite colours) are
    /// drawn in practice and left out: the evaluation already reads them
    /// near zero, and pricing the near drawn endings is a longer rule.
    pub fn drawn_by_material(&self) -> bool {
        if self.pawns() | self.rooks() | self.queens() != 0 {
            return false;
        }
        let knights = self.knights();
        let bishops = self.bishops();
        if (knights | bishops).count_ones() < 2 {
            return true;
        }
        if knights == 0 && (bishops & LIGHT_SQUARES == 0 || bishops & !LIGHT_SQUARES == 0) {
            return true;
        }
        bishops == 0
            && knights.count_ones() == 2
            && (knights & self.white == 0 || knights & self.black == 0)
    }

    /// The pieces checking the new side to move, asked of the board after the
    /// move. Answered from the move rather than by a full probe: only the
    /// landed piece can check directly, and a slider check needs the move to
    /// have landed a slider on a line through the king or vacated a square
    /// on one, since the king stood unattacked before it. Castling and en
    /// passant displace a second piece and take the full probe.
    ///
    /// The direct and slider findings accumulate rather than short circuit:
    /// a double check is answered differently to a single one.
    ///
    /// Forced inline: with two instances of the make to go into, the
    /// compiler otherwise leaves it out of both.
    #[inline(always)]
    fn checkers_given(&self, play: &Play, landed: Piece) -> u64 {
        let defender = self.active_color;
        let king = self.king_index(defender);
        if play.castle || play.en_passant {
            return self.recompute_checkers();
        }
        let attack_masks = &ATTACK_MASKS;
        let magic = &MAGIC;
        let to = play.to;
        let from = play.from;
        let mut checkers = 0u64;

        match landed {
            Piece::Pawn => {
                if attack_masks
                    .pawn_attackers_of(king, !defender)
                    .is_bit_set(to)
                {
                    checkers.set_bit(to);
                }
            }
            Piece::Knight if attack_masks.knights[king as usize].is_bit_set(to) => {
                checkers.set_bit(to);
            }
            _ => {}
        }

        let attacker_mask = match defender {
            Color::White => self.black,
            Color::Black => self.white,
        };
        let all = self.black | self.white;
        let diagonal = attack_masks.diagonal[king as usize];
        if (matches!(landed, Piece::Bishop | Piece::Queen) && diagonal.is_bit_set(to))
            || diagonal.is_bit_set(from)
        {
            let attackers = (self.bishops() | self.queens()) & attacker_mask;
            if attackers != 0 {
                checkers |= magic.get_diagonal_move(king, all) & attackers;
            }
        }
        let straight = attack_masks.straight[king as usize];
        if (matches!(landed, Piece::Rook | Piece::Queen) && straight.is_bit_set(to))
            || straight.is_bit_set(from)
        {
            let attackers = (self.rooks() | self.queens()) & attacker_mask;
            if attackers != 0 {
                checkers |= magic.get_straight_move(king, all) & attackers;
            }
        }
        checkers
    }

    /// What `gives_check_with` reads about the other side's king, fixed for
    /// as long as the position is: for each piece kind, the squares a piece
    /// of ours of that kind would check it from, and our pieces that alone
    /// stand between one of our sliders and it.
    ///
    /// Reading the occupancy before the move is exact for a move that is not
    /// a castle, en passant or promotion: the square vacated could change
    /// the answer only if the moving piece already attacked the king, which
    /// is illegal with us to move.
    pub(crate) fn check_info(&self) -> CheckInfo {
        let king = self.king_index(!self.active_color);
        let attack_masks = &ATTACK_MASKS;
        let magic = &MAGIC;
        let occupied = self.white | self.black;
        let (ours, _) = self.sides(self.active_color);
        let pawns = attack_masks.pawn_attackers_of(king, self.active_color);
        let diagonal = magic.get_diagonal_move(king, occupied);
        let straight = magic.get_straight_move(king, occupied);
        let snipers = (attack_masks.diagonal[king as usize] & (self.bishops() | self.queens())
            | attack_masks.straight[king as usize] & (self.rooks() | self.queens()))
            & ours;
        let mut blockers = 0;
        for sniper in squares(snipers) {
            let between = BETWEEN[king as usize][sniper as usize] & occupied;
            if between != 0 && between & (between - 1) == 0 {
                blockers |= between & ours;
            }
        }
        CheckInfo {
            king,
            squares: [
                pawns,
                attack_masks.knights[king as usize],
                diagonal,
                straight,
                diagonal | straight,
                0,
            ],
            blockers,
        }
    }

    /// `gives_check`, answered from what `check_info` read of this position.
    #[inline(always)]
    pub(crate) fn gives_check_with(&self, info: &CheckInfo, m: &Play) -> bool {
        let answer = self.gives_check_from(info, m);
        debug_assert_eq!(
            answer,
            self.gives_check(m),
            "the check table disagrees on {m}"
        );
        answer
    }

    /// `gives_check_with` for a quiet that does not promote, castle or take
    /// en passant: the mover's row of the table read at the to square, and
    /// the lines only where the mover shields one.
    #[inline(always)]
    pub(crate) fn plain_quiet_checks(&self, info: &CheckInfo, m: &Play) -> bool {
        debug_assert!(m.is_plain_quiet());
        let answer = match self.get_piece_index(m.from) {
            None => self.gives_check_unplaced(m),
            Some(piece) => {
                info.squares[piece as usize] >> (m.to & 63) & 1 != 0
                    || info.blockers >> (m.from & 63) & 1 != 0 && info.leaves_the_line(m)
            }
        };
        debug_assert_eq!(
            answer,
            self.gives_check(m),
            "the check table disagrees on {m}"
        );
        answer
    }

    /// `gives_check` for a move whose from square is empty, which only a
    /// test's made up move has.
    #[cold]
    #[inline(never)]
    fn gives_check_unplaced(&self, m: &Play) -> bool {
        self.gives_check(m)
    }

    #[inline(always)]
    fn gives_check_from(&self, info: &CheckInfo, m: &Play) -> bool {
        if m.castle || m.en_passant || m.promote.is_some() {
            return self.gives_check(m);
        }
        let Some(piece) = self.get_piece_index(m.from) else {
            return self.gives_check(m);
        };
        if info.squares[piece as usize] & (1u64 << m.to) != 0 {
            return true;
        }
        // `CheckInfo::leaves_the_line` is these two line tests out of line
        info.blockers & (1u64 << m.from) != 0
            && BETWEEN[info.king as usize][m.to as usize] & (1u64 << m.from) == 0
            && BETWEEN[info.king as usize][m.from as usize] & (1u64 << m.to) == 0
    }

    /// Whether this move checks the opponent, asked of the board before the
    /// move is made, for the pruning and reduction gates that want the
    /// answer without paying for make and unmake.
    ///
    /// The occupancy is edited to what the move leaves, the extra square a
    /// castle or en passant touches included, and the slider probes run
    /// from the king over it against our sliders as the move leaves them,
    /// so a discovered check needs no case of its own. Castling is asked
    /// about the rook's destination, since a king cannot check.
    ///
    /// Exact for any move `generate_moves` produces here, which the oracle
    /// test holds over the legal ones; no test makes a refused move to ask.
    pub fn gives_check(&self, m: &Play) -> bool {
        let king = self.king_index(!self.active_color);
        let attack_masks = &ATTACK_MASKS;
        let magic = &MAGIC;
        let from_bit = 1u64 << m.from;
        let to_bit = 1u64 << m.to;
        let mut occupied = ((self.white | self.black) & !from_bit) | to_bit;

        let ours = match self.active_color {
            Color::White => self.white,
            Color::Black => self.black,
        };
        // our sliders as the move leaves them
        let mut diagonal = (self.bishops() | self.queens()) & ours & !from_bit;
        let mut straight = (self.rooks() | self.queens()) & ours & !from_bit;

        let landed = match m.promote {
            Some(promote) => promote.into(),
            None => self
                .get_piece_index(m.from)
                .expect("a move moves a piece of ours"),
        };
        match landed {
            Piece::Pawn => {
                if attack_masks
                    .pawn_attackers_of(king, self.active_color)
                    .is_bit_set(m.to)
                {
                    return true;
                }
            }
            Piece::Knight => {
                if attack_masks.knights[king as usize].is_bit_set(m.to) {
                    return true;
                }
            }
            Piece::Bishop => diagonal |= to_bit,
            Piece::Rook => straight |= to_bit,
            Piece::Queen => {
                diagonal |= to_bit;
                straight |= to_bit;
            }
            Piece::King => {}
        }

        if m.en_passant {
            occupied &= !(1u64 << behind(m.to, self.active_color));
        } else if m.castle {
            let (rook_from, rook_to) = match m.to {
                C1 => (A1, D1),
                G1 => (H1, F1),
                C8 => (A8, D8),
                G8 => (H8, F8),
                _ => unreachable!(),
            };
            occupied = (occupied & !(1u64 << rook_from)) | (1u64 << rook_to);
            straight = (straight & !(1u64 << rook_from)) | (1u64 << rook_to);
        }

        if attack_masks.diagonal[king as usize] & diagonal != 0
            && magic.get_diagonal_move(king, occupied) & diagonal != 0
        {
            return true;
        }
        attack_masks.straight[king as usize] & straight != 0
            && magic.get_straight_move(king, occupied) & straight != 0
    }

    /// The pieces checking the side to move, computed from the board.
    /// `checkers` is meant to equal this at all times.
    fn recompute_checkers(&self) -> u64 {
        let king = self.king_index(self.active_color);
        let (theirs, _) = self.sides(!self.active_color);
        // a king cannot give check, so there is no king term
        self.attackers_to(king, self.black | self.white) & theirs & !self.kings()
    }

    /// Drop the moves that cannot answer the check the side to move stands
    /// in: everything but a king move, a capture of the sole checker or a
    /// block of its line. En passant is kept unexamined, since the pawn it
    /// takes is not on the to square and the masks would misread it.
    ///
    /// The second statement of the rule the generator's evasion mask
    /// implements, which `the_masked_generator_keeps_what_the_filter_kept`
    /// holds it to: do not fold it into the generator.
    #[cfg(test)]
    fn retain_evasions(&self, moves: &mut MoveList) {
        debug_assert!(self.checkers != 0, "asked of a position not in check");
        let targets = if self.checkers.count_ones() > 1 {
            0
        } else {
            let checker = self.checkers.trailing_zeros() as usize;
            let king = self.king_index(self.active_color) as usize;
            self.checkers | BETWEEN[king][checker]
        };
        let kings = self.kings();
        let list = moves.as_mut_slice();
        let mut kept = 0;
        for i in 0..list.len() {
            let play = list[i];
            if kings.is_bit_set(play.from) || play.en_passant || targets.is_bit_set(play.to) {
                list[kept] = play;
                kept += 1;
            }
        }
        moves.truncate(kept);
    }

    /// Print every square this colour attacks as a grid, for when
    /// `square_attacked` misbehaves. Uncalled on purpose, see
    /// `BitBoard::debug_print`.
    #[allow(dead_code)]
    fn attacked_print(&self, color: Color) {
        println!("   a|b|c|d|e|f|g|h|");
        println!("  ----------------");
        for rank in (1..=8).rev() {
            print!("{} |", rank);
            for file in File::VARIANTS {
                let index = coordinate_to_index(rank, file);
                if self.square_attacked(index, color) {
                    print!("x|");
                } else {
                    print!(".|");
                }
            }
            println!();
        }
        println!();
    }

    /// Put a piece on a square, with the position key and the evaluation's
    /// accumulator following it on. The net's lanes wait for the kings, and
    /// the parse counts them at its end.
    #[inline]
    fn set_piece_index(&mut self, index: u8, piece: Piece, color: Color) {
        debug_assert!(!self.black.is_bit_set(index));
        debug_assert!(!self.white.is_bit_set(index));
        let row = eval::row(index, piece, color);
        self.key ^= row.key;
        self.eval.count::<true>(row, piece);
        self.place_bare::<true>(index, piece, color);
    }

    fn set_piece(&mut self, piece: Piece, color: Color, rank: u8, file: File) {
        let index = coordinate_to_index(rank, file);
        self.set_piece_index(index, piece, color);
    }

    /// What stands on a square, read rather than searched for.
    #[inline]
    pub(crate) fn get_piece_index(&self, index: u8) -> Option<Piece> {
        debug_assert!(index < 64);
        // masked so the read carries no bounds check; the debug assert is
        // what catches a square off the board
        self.squares[(index & 63) as usize]
    }

    /// Walks the six piece boards rather than reading `squares`. The
    /// recomputes reach a piece through here and everything else through
    /// `get_piece_index`, so a mistake in either cannot hide in the state
    /// check.
    #[inline]
    pub(crate) fn get_piece_and_color_index(&self, index: u8) -> Option<(Piece, Color)> {
        let mask = 1u64 << index;
        let piece = if (self.pawns() & mask) > 0 {
            Piece::Pawn
        } else if (self.knights() & mask) > 0 {
            Piece::Knight
        } else if (self.bishops() & mask) > 0 {
            Piece::Bishop
        } else if (self.rooks() & mask) > 0 {
            Piece::Rook
        } else if (self.queens() & mask) > 0 {
            Piece::Queen
        } else if (self.kings() & mask) > 0 {
            Piece::King
        } else {
            return None;
        };
        let color = if (self.black & mask) > 0 {
            Color::Black
        } else if (self.white & mask) > 0 {
            Color::White
        } else {
            return None;
        };
        Some((piece, color))
    }

    fn get_piece(&self, rank: u8, file: File) -> Option<(Piece, Color)> {
        self.get_piece_and_color_index(coordinate_to_index(rank, file))
    }

    /// The material of each side, counted a bitboard at a time. Shares no
    /// code with the eval module's recompute on purpose: `from_fen` seeds
    /// the accumulator from this one and the state check compares it
    /// against that one.
    pub(crate) fn material_value(&self) -> (u32, u32) {
        let mut white_value = 0;
        let mut black_value = 0;
        for (piece, board) in Piece::PIECES.into_iter().zip(self.pieces) {
            let value = eval::material(piece);
            white_value += (board & self.white).count_ones() * value;
            black_value += (board & self.black).count_ones() * value;
        }
        (white_value, black_value)
    }
}

impl Board {
    /// Count the legal moves to a depth, the standard measure of whether
    /// move generation is right.
    pub fn perft(&mut self, depth: u8) -> u64 {
        self.perft_impl::<false, false>(depth)
    }

    /// The same count, walked over `evasions` rather than the whole pseudo
    /// legal list, which holds the evasion mask to the perft suites. The
    /// checkers are maintained, since the mask is read off them.
    #[cfg(test)]
    pub(crate) fn perft_through_evasions(&mut self, depth: u8) -> u64 {
        self.perft_impl::<true, true>(depth)
    }

    /// The same count, walked the way the engine plays: checkers maintained
    /// and the legality probe skipped where they allow. Plain `perft`
    /// compiles `checkers_given` and the skip out, so this is what holds
    /// them to the suites' counts.
    #[cfg(test)]
    pub(crate) fn perft_as_played(&mut self, depth: u8) -> u64 {
        self.perft_impl::<true, false>(depth)
    }

    fn perft_impl<const MAINTAIN_CHECKERS: bool, const THROUGH_EVASIONS: bool>(
        &mut self,
        depth: u8,
    ) -> u64 {
        // Based on pseudocode at https://www.chessprogramming.org/Perft
        let mut nodes = 0;

        if depth == 0 {
            return 1;
        }

        let moves = if THROUGH_EVASIONS {
            self.evasions()
        } else {
            self.generate_moves()
        };
        for m in &moves {
            if self.make_move_impl::<MAINTAIN_CHECKERS, false>(m) {
                nodes += self.perft_impl::<MAINTAIN_CHECKERS, THROUGH_EVASIONS>(depth - 1);
                self.undo_move();
            }
        }
        nodes
    }

    /// The position a fen describes, or what is wrong with the fen.
    ///
    /// Validated only as far as what the search cannot survive; the known
    /// limitations in `docs/ROADMAP.md` say what an illegal position can
    /// still get away with. A castle right or en passant square the pieces
    /// do not bear out is cut back rather than refused.
    pub fn from_fen(fen: &str) -> Result<Self, String> {
        let mut fen_iter = fen.split(' ');
        let position = fen_iter
            .next()
            .ok_or("Error parsing FEN: could not find position block")?;
        let active_color = fen_iter
            .next()
            .ok_or("Error parsing FEN: expected active color token found none")?;
        let active_color_token = match active_color.chars().next() {
            Some(c) if active_color.len() == 1 => c,
            _ => {
                return Err(format!(
                    "Expected a single character token: {}",
                    active_color
                ));
            }
        };
        let castle = fen_iter
            .next()
            .ok_or("Error parsing FEN: Could not find castle permissions")?;
        let en_passant = fen_iter
            .next()
            .ok_or("Error parsing FEN: Could not find en passant square")?;
        // the two counters may be left off, as an epd position leaves them,
        // and read as a game's opening counts
        let half_move_clock = fen_iter.next().unwrap_or("0");
        let full_move_clock = fen_iter.next().unwrap_or("1");
        let move_number = full_move_clock
            .parse::<usize>()
            .map_err(|e| e.to_string())?;

        let mut ply = move_number * 2;
        let mut board = Position {
            pieces: [0; 6],
            white: 0,
            black: 0,
            squares: [None; 64],

            active_color: Color::from_char(active_color_token)
                .ok_or("Failed to parse active color from token")?,
            king_squares: [64; 2],
            castle: CastlePermissions::from_fen(castle)?,

            en_passant: Coordinate::from_string(en_passant)?,
            checkers: 0,
            fifty_move_rule: half_move_clock
                .parse::<usize>()
                .map_err(|e| e.to_string())?,
            plies_since_pass: u8::MAX,
            eval: Accumulator::EMPTY,
            net: Net::EMPTY,

            key: INITIAL_KEY,
        };
        if board.active_color == Color::Black {
            ply += 1;
        }

        let mut rank = 8;
        // a number rather than a File, because a complete rank ends one
        // square past the h file
        let mut file = 0u8;
        for c in position.chars() {
            if rank < 1 {
                return Err("Too many ranks found".to_string());
            }
            if c == '/' {
                rank -= 1;
                file = 0;
                continue;
            }
            let step = match c {
                '1'..='8' => c.to_digit(10).unwrap() as u8,
                _ => 1,
            };
            if file + step > 8 {
                return Err("Too many files found in rank".to_string());
            }
            if !('1'..='8').contains(&c) {
                let piece = Piece::try_from(c)
                    .map_err(|e| format!("unexpected character in fen: {}", e))?;
                let color = if c.is_uppercase() {
                    Color::White
                } else {
                    Color::Black
                };
                board.set_piece(piece, color, rank, File::try_from(file)?);
            }
            file += step;
        }
        // a king a side is what lets king_index return a real square, and
        // the side which just moved being out of check is what stops the
        // search replying by taking the king
        for color in [Color::White, Color::Black] {
            let mask = match color {
                Color::White => board.white,
                Color::Black => board.black,
            };
            if (board.kings() & mask).count_ones() != 1 {
                return Err(format!(
                    "Error parsing FEN: expected exactly one {:?} king",
                    color
                ));
            }
            board.king_squares[color as usize] = (board.kings() & mask).trailing_zeros() as u8;
        }
        if board.square_attacked(board.king_index(!board.active_color), board.active_color) {
            return Err("Error parsing FEN: the side which is not to move is in check".to_string());
        }

        // a right or a square the pieces do not bear out is one the generator
        // would play; each is cut back before the key it belongs in is
        // folded, so the two never disagree
        board.castle = board.rights_the_pieces_bear_out();

        if board.active_color == Color::Black {
            board.key ^= ZOBRIST.side;
        }
        board.key ^= ZOBRIST.castle_key(board.castle);
        // the rule here has to be make_move's own, or a position parsed and
        // the same one played would not hash alike
        if let Some(en_passant) = board.en_passant {
            if board.en_passant_can_be_played(en_passant.as_index()) {
                board.key ^= ZOBRIST.en_passant_key(en_passant.as_index());
            } else {
                board.en_passant = None;
            }
        }
        board.recount_net(Color::Black);
        board.recount_net(Color::White);
        board.eval.seed_material(board.material_value());
        board.checkers = board.recompute_checkers();
        board.debug_assert_state_in_step();
        Ok(Board {
            stack: [MaybeUninit::new(board); STACK_PLIES],
            ply,
            line_ply: 0,
            keys: [0; HISTORY_PLIES],
        })
    }

    /// The position as a fen, all six fields, which `from_fen` reads back.
    /// The path does not travel, so a board parsed back has no history to
    /// find a repetition in. The rights and the en passant square are
    /// printed as `from_fen` cut them back, so a fen parsed and printed may
    /// differ from the one that arrived, and printing it again does not.
    pub fn to_fen(&self) -> String {
        let mut fen = String::new();
        for rank in (1..=8).rev() {
            let mut empty = 0;
            for file in File::VARIANTS {
                match self.get_piece(rank, file) {
                    Some((piece, color)) => {
                        if empty > 0 {
                            fen.push_str(&empty.to_string());
                            empty = 0;
                        }
                        let letter = char::from(piece);
                        fen.push(match color {
                            Color::White => letter.to_ascii_uppercase(),
                            Color::Black => letter,
                        });
                    }
                    None => empty += 1,
                }
            }
            if empty > 0 {
                fen.push_str(&empty.to_string());
            }
            if rank > 1 {
                fen.push('/');
            }
        }
        let active_color = match self.active_color {
            Color::White => 'w',
            Color::Black => 'b',
        };
        let en_passant = match self.en_passant {
            Some(square) => square.to_string(),
            None => "-".to_string(),
        };
        format!(
            "{} {} {} {} {} {}",
            fen,
            active_color,
            self.castle.as_fen(),
            en_passant,
            self.fifty_move_rule,
            self.move_number(),
        )
    }
}

impl fmt::Display for Board {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "    a b c d e f g h")?;
        writeln!(f, "  -----------------")?;
        for rank in (1..=8).rev() {
            write!(f, "{} |", rank)?;
            for file in File::VARIANTS {
                match self.get_piece(rank, file) {
                    Some((piece, Color::White)) => {
                        write!(f, " {}", char::from(piece).to_ascii_uppercase())?
                    }
                    Some((piece, Color::Black)) => write!(f, " {}", char::from(piece))?,
                    None => write!(f, " .")?,
                }
            }
            writeln!(f)?;
        }
        writeln!(f)?;
        writeln!(
            f,
            "{:?} to play.  | {} {:?} ply: {} move: {} fifty: {} material: {}",
            self.active_color,
            self.castle.as_fen(),
            self.en_passant,
            self.ply,
            self.move_number(),
            self.fifty_move_rule,
            self.eval.material_difference(),
        )?;
        writeln!(f)?;
        Ok(())
    }
}

/// Positions the test modules share, named for what they bring within reach,
/// so a fen appears once.
#[cfg(test)]
pub(crate) mod fens {
    /// The starting position.
    pub const START: &str = crate::STARTING_FEN;
    /// Kiwipete, the standard tactical middlegame: checks, pins, castling and
    /// an en passant square all within a move or two.
    pub const KIWIPETE: &str =
        "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1";
    /// A rook and pawn endgame, position 3 of the standard perft suite.
    pub const PAWN_ENDGAME: &str = "8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1";
    /// Promotions for both sides on the next move, position 5 of the standard
    /// perft suite.
    pub const PROMOTIONS: &str = "rnbq1k1r/pp1Pbppp/2p5/8/2B5/8/PPP1NnPP/RNBQK2R w KQ - 1 8";
    /// A black pawn one push from promoting, with an en passant square set.
    pub const EN_PASSANT_PROMOTION: &str =
        "rnbqkbnr/pp1ppppp/8/2p5/3Pp3/8/PPPP1PpP/RNBQKB1R b KQkq e5 0 2";
    /// A symmetric middlegame where both sides have castled, white to move.
    /// Position 6 of the standard perft suite.
    pub const MIDDLEGAME: &str =
        "r4rk1/1pp1qppp/p1np1n2/2b1p1B1/2B1P1b1/P1NP1N2/1PP1QPPP/R4RK1 w - - 0 10";
    /// The same position with black to move, which the repetition tests
    /// shuffle rooks in: a8b8 a1b1 b8a8 b1a1 comes straight back to it.
    pub const SHUFFLE: &str =
        "r4rk1/1pp1qppp/p1np1n2/2b1p1B1/2B1P1b1/P1NP1N2/1PP1QPPP/R4RK1 b - - 3 19";
    /// A node the late move reduction applies to, and the two kinds of move
    /// at it: the rook can take the pawn on e4 and has quiet moves besides,
    /// one of which checks along the rank.
    pub const A_CAPTURE_AND_QUIETS: &str = "7k/8/8/8/R3p3/8/8/7K w - - 0 1";
    /// A sharp middlegame, white's pieces aimed at the castled black king:
    /// sharp enough that a wrongly reused score moves the verdict, which is
    /// what the search tests want of it.
    pub const SHARP_MIDDLEGAME: &str =
        "r1b2rk1/ppp1qppp/4pn2/6N1/Qn1P4/2NBP3/PP3PPP/R3K2R w KQ - 9 12";
    /// The four positions the accumulator and reversibility suites iterate:
    /// between them promotions, castling, en passant and a bare endgame are
    /// all in reach.
    pub const CORE: [&str; 4] = [START, EN_PASSANT_PROMOTION, MIDDLEGAME, PAWN_ENDGAME];
}

/// The move of this name in this position, so a test can name a line the way
/// the rest of the world writes it.
#[cfg(test)]
pub(crate) fn play_named(board: &Board, name: &str) -> Play {
    board
        .move_named(name)
        .unwrap_or_else(|| panic!("{} is not a move here", name))
}

#[cfg(test)]
mod make_move {
    use super::fens;
    use super::{A1, A8, B1, B8, HISTORY_PLIES, STACK_PLIES};
    use super::{Board, Play};
    use pretty_assertions::{assert_eq, assert_ne};

    /// Every legal move must change the position, and unmaking it must give
    /// back a board equal in every field.
    #[test]
    fn every_move_unmakes_back_to_the_position_it_left() {
        for fen in fens::CORE {
            let board = Board::from_fen(fen).unwrap();
            for m in &board.generate_moves() {
                let mut played = board.clone();
                if played.make_move(m) {
                    assert_ne!(board, played, "{} in {}", m, fen);
                    played.undo_move();
                    assert_eq!(board, played, "{} in {}", m, fen);
                }
            }
        }
    }

    /// The captures list is the material changing subset of the full list:
    /// the captures and the promoting pushes, in the same order.
    #[test]
    fn the_captures_list_is_the_material_changing_subset() {
        for fen in fens::CORE {
            let board = Board::from_fen(fen).unwrap();
            let filtered: super::MoveList = board
                .generate_moves()
                .iter()
                .filter(|c| c.capture.is_some() || c.promote.is_some())
                .copied()
                .collect();
            assert_eq!(board.generate_captures(), filtered, "in {}", fen);
        }
    }

    /// The order the pawns' moves are listed in, pinned by the lists the
    /// generator gave when it walked one pawn at a time: promotions with and
    /// without a capture, en passant for either side, single and double
    /// pushes, and pawns on the back ranks, which `from_fen` accepts.
    #[test]
    fn the_pawns_moves_keep_the_one_pawn_at_a_time_order() {
        let cases = [
            (
                "r3k2r/1P4P1/8/2pP4/8/8/P1P1P1P1/R3K2R w KQkq c6 0 1",
                "h1h8 d5c6 b7a8n b7a8b b7a8r b7a8q g7h8n g7h8b g7h8r g7h8q a1b1 a1c1 a1d1 h1f1 \
                 h1g1 h1h2 h1h3 h1h4 h1h5 h1h6 h1h7 e1d1 e1f1 e1d2 e1f2 e1c1 e1g1 a2a3 a2a4 c2c3 \
                 c2c4 e2e3 e2e4 g2g3 g2g4 d5d6 b7b8n b7b8b b7b8r b7b8q g7g8n g7g8b g7g8r g7g8q",
            ),
            (
                "r3k2r/p1p1p1p1/8/8/3pP3/8/1p4p1/R3K2R b KQkq e3 0 1",
                "h8h1 b2a1n b2a1b b2a1r b2a1q g2h1n g2h1b g2h1r g2h1q d4e3 a8b8 a8c8 a8d8 h8h2 \
                 h8h3 h8h4 h8h5 h8h6 h8h7 h8f8 h8g8 e8d7 e8f7 e8d8 e8f8 e8c8 e8g8 b2b1n b2b1b \
                 b2b1r b2b1q g2g1n g2g1b g2g1r g2g1q d4d3 a7a6 a7a5 c7c6 c7c5 e7e6 e7e5 g7g6 g7g5",
            ),
            (
                "P3k3/8/8/8/8/8/8/p3K2P w - - 0 1",
                "e1d1 e1f1 e1d2 e1e2 e1f2 h1h2",
            ),
            (
                "P3k3/8/8/8/8/8/8/p3K2P b - - 0 1",
                "e8d7 e8e7 e8f7 e8d8 e8f8",
            ),
        ];
        for (fen, expected) in cases {
            let board = Board::from_fen(fen).unwrap();
            let names = |list: super::MoveList| -> Vec<String> {
                list.iter().map(|m| m.to_string()).collect()
            };
            let full: Vec<&str> = expected.split_whitespace().collect();
            assert_eq!(
                names(board.generate_moves()),
                full,
                "the full list in {fen}"
            );
            let material: Vec<&str> = full
                .iter()
                .copied()
                .filter(|name| {
                    board.generate_moves().iter().any(|m| {
                        m.to_string() == *name && (m.capture.is_some() || m.promote.is_some())
                    })
                })
                .collect();
            assert_eq!(
                names(board.generate_captures()),
                material,
                "the captures list in {fen}"
            );
        }
    }

    /// A captures list wider than the list's inline capacity grows while the
    /// captures are written, and still holds the full list's captures in its
    /// order.
    #[test]
    fn a_captures_list_wider_than_the_inline_list_grows_in_place() {
        let board =
            Board::from_fen("nnnnnnnn/QQQQQQQQ/nnnnnnnn/QQQQQQQQ/nnnnnnnn/8/8/K6k w - - 0 1")
                .unwrap();
        let captures = board.generate_captures();
        assert!(
            captures.len() > super::MOVE_LIST_INLINE,
            "{}",
            captures.len()
        );
        let filtered: super::MoveList = board
            .generate_moves()
            .iter()
            .filter(|c| c.capture.is_some() || c.promote.is_some())
            .copied()
            .collect();
        assert_eq!(captures, filtered);
    }

    #[test]
    fn a_quiet_promotion_is_in_the_captures_list() {
        // a pawn on the seventh with an empty square ahead: the push captures
        // nothing but changes material like a capture does, and it is the
        // only material changing move here
        let board = Board::from_fen("4k3/P7/8/8/8/8/8/4K3 w - - 0 1").unwrap();
        let captures = board.generate_captures();
        assert_eq!(captures.len(), 4, "one push for each promotion piece");
        for m in &captures {
            assert_eq!(format!("{}", m)[..4].to_string(), "a7a8");
            assert!(m.promote.is_some());
            assert!(m.capture.is_none());
        }
    }

    #[test]
    fn a_long_game_does_not_run_off_the_history() {
        // games which reached about move 175 used to panic in is_repetition
        let mut board = Board::new();
        let cycle = ["g1f3", "b8c6", "f3g1", "c6b8"];
        for i in 0..400 {
            let play = super::play_named(&board, cycle[i % 4]);
            assert!(board.make_move(&play), "failed at ply {}", i);
            board.is_repetition();
        }
    }

    /// The shuffle position one ply short of the end of the history ring.
    const NEAR_THE_WRAP: &str =
        "r4rk1/1pp1qppp/p1np1n2/2b1p1B1/2B1P1b1/P1NP1N2/1PP1QPPP/R4RK1 b - - 3 127";

    /// Four rook moves that bring the shuffle position back to itself.
    const CYCLE: [(u8, u8); 4] = [(A8, B8), (A1, B1), (B8, A8), (B1, A1)];

    #[test]
    fn a_repetition_is_still_seen_when_the_history_wraps() {
        let mut board = Board::from_fen(NEAR_THE_WRAP).unwrap();
        assert_eq!(
            board.ply,
            HISTORY_PLIES - 1,
            "the cycle must cross the wrap"
        );

        for (from, to) in CYCLE {
            assert!(board.make_move(&Play::new(from, to, None, None, false, false)));
        }
        assert!(board.has_repeated());
        for (from, to) in CYCLE {
            assert!(board.make_move(&Play::new(from, to, None, None, false, false)));
        }
        assert!(board.is_repetition());
    }

    #[test]
    fn moves_can_be_unmade_across_the_wrap() {
        let start = Board::from_fen(NEAR_THE_WRAP).unwrap();
        assert_eq!(
            start.ply % STACK_PLIES,
            STACK_PLIES - 1,
            "the cycle must cross the stack's wrap"
        );
        let mut board = start.clone();
        for (from, to) in CYCLE {
            assert!(board.make_move(&Play::new(from, to, None, None, false, false)));
        }
        for _ in CYCLE {
            board.undo_move();
        }
        assert_eq!(board, start);
    }

    /// A detached board carries the keys from before its root, so a line
    /// played on it sees a position the game reached before the root.
    #[test]
    fn a_detached_board_sees_a_repetition_of_the_game_before_it() {
        let mut board = Board::from_fen(fens::SHUFFLE).unwrap();
        let (game, line) = CYCLE.split_at(2);
        for &(from, to) in game {
            assert!(board.make_move(&Play::new(from, to, None, None, false, false)));
        }
        let mut detached = board.detached();
        assert_eq!(detached.has_repeated(), false);
        for &(from, to) in line {
            assert!(detached.make_move(&Play::new(from, to, None, None, false, false)));
        }
        // back where the game started, two plies before the root
        assert_eq!(detached.has_repeated(), true);
    }

    #[test]
    fn a_fifty_move_count_beyond_the_history_is_not_a_repetition() {
        // the fifty move counter from the fen is larger than the history we hold
        let board = Board::from_fen("5k2/1p3p1p/p3pK1P/P1P1P3/4bP2/2B5/8/8 w - - 99 1").unwrap();
        assert_eq!(board.is_repetition(), false);
    }

    #[test]
    fn has_repeated_fires_a_cycle_before_is_repetition() {
        let mut board = Board::from_fen(fens::SHUFFLE).unwrap();
        assert_eq!(board.has_repeated(), false);

        for (from, to) in CYCLE {
            // and no false positives anywhere on the way round
            assert_eq!(board.is_repetition(), false);
            board.make_move(&Play::new(from, to, None, None, false, false));
        }
        // first repeat: a draw is available, so the search stops here
        assert_eq!(board.has_repeated(), true);
        assert_eq!(board.is_repetition(), false);

        for (from, to) in CYCLE {
            assert_eq!(board.is_repetition(), false);
            board.make_move(&Play::new(from, to, None, None, false, false));
        }
        // second repeat: the game is actually drawn
        assert_eq!(board.has_repeated(), true);
        assert_eq!(board.is_repetition(), true);
    }
}

#[cfg(test)]
mod net_lanes {
    use super::{Accumulator, Board, Position, eval, fens};
    use pretty_assertions::assert_eq;

    /// Between them a quiet move, a capture, both castles, an en passant
    /// capture, a promotion and a capturing promotion for each side.
    pub(super) const KINDS: [&str; 3] = [
        "r3k2r/pP1p4/8/2pP4/8/8/8/R3K2R w KQkq c6 0 1",
        "r3k2r/8/8/8/2Pp4/8/Pp1P4/R3K2R b KQkq c3 0 1",
        fens::KIWIPETE,
    ];

    fn assert_in_step(position: &Position, after: &str) {
        assert_eq!(position.net, eval::recomputed_net(position), "{}", after);
        assert_eq!(
            position.eval,
            Accumulator::recomputed(position),
            "{}",
            after
        );
        assert_eq!(position.key, position.recompute_key(), "{}", after);
        assert_eq!(position.squares, position.recompute_squares(), "{}", after);
    }

    /// A make writes its child's lanes from the parent's, one way for each
    /// kind of move, and the release build has no recompute beside it.
    #[test]
    fn every_kind_of_move_leaves_the_lanes_the_pieces_deserve() {
        // by side, then the kind: a castle to each wing, an en passant
        // capture, a promotion, a capturing promotion, a quiet move and a
        // capture
        let mut seen = [[0usize; 7]; 2];
        for fen in KINDS {
            let mut board = Board::from_fen(fen).unwrap();
            let parent = *board;
            let side = parent.active_color as usize;
            for play in &board.generate_moves() {
                let after = format!("{} in {}", play, fen);
                if !board.make_move(play) {
                    assert_eq!(*board, parent, "{}", after);
                    continue;
                }
                assert_in_step(&board, &after);
                let kind = if play.castle {
                    usize::from(play.to % 8 == 2)
                } else if play.en_passant {
                    2
                } else if play.promote.is_some() {
                    3 + usize::from(play.capture.is_some())
                } else {
                    5 + usize::from(play.capture.is_some())
                };
                seen[side][kind] += 1;
                board.undo_move();
                assert_eq!(*board, parent, "{}", after);
            }
        }
        assert!(seen.iter().flatten().all(|&count| count > 0), "{:?}", seen);
    }

    /// A king that crosses the middle has its side's lanes counted again, and
    /// one that stays on its half has them stepped. Each king here can do
    /// both, with and without a capture.
    #[test]
    fn a_king_that_crosses_the_middle_leaves_the_lanes_the_pieces_deserve() {
        // by side, the file the king left (d or e), whether it crossed and
        // whether it took a piece
        let mut seen = [[[[0usize; 2]; 2]; 2]; 2];
        for fen in [
            "4k3/8/8/8/3K4/2p1p3/8/8 w - - 0 1",
            "4k3/8/8/8/4K3/3p1p2/8/8 w - - 0 1",
            "8/8/2P1P3/3k4/8/8/8/4K3 b - - 0 1",
            "8/8/3P1P2/4k3/8/8/8/4K3 b - - 0 1",
        ] {
            let mut board = Board::from_fen(fen).unwrap();
            let side = board.active_color;
            let king = board.king_index(side);
            for play in board.generate_moves().iter().filter(|p| p.from == king) {
                if board.make_move(play) {
                    assert_in_step(&board, &format!("{} in {}", play, fen));
                    let crossed = (play.to % 8 >= 4) != (king % 8 >= 4);
                    seen[side as usize][usize::from(king % 8 == 4)][usize::from(crossed)]
                        [usize::from(play.capture.is_some())] += 1;
                    board.undo_move();
                }
            }
        }
        let all = seen.iter().flatten().flatten().flatten();
        assert!(all.into_iter().all(|&count| count > 0), "{:?}", seen);
    }

    /// The make is compiled twice, and the machine that runs the tests
    /// takes one of the two forms through `make_move`, so each is called by
    /// name. Each board makes every move in turn: the slot a make writes
    /// then holds the child of the move before, and a lane its copy missed
    /// shows. On a board fresh from a parse every slot holds the parent.
    #[test]
    fn the_plain_make_and_the_wide_one_leave_the_same_position() {
        #[cfg(target_arch = "x86_64")]
        assert!(
            std::arch::is_x86_feature_detected!("avx2"),
            "this processor has no AVX2, so the AVX2 make is not tested here; \
             `-- --skip the_wide_one` runs the rest"
        );
        let mut compared = 0;
        for fen in KINDS.into_iter().chain(fens::CORE) {
            let board = Board::from_fen(fen).unwrap();
            let (mut plain, mut either) = (board.clone(), board.clone());
            #[cfg(target_arch = "x86_64")]
            let mut wide = board.clone();
            for play in &board.generate_moves() {
                let stood = plain.make_move_plain(play);
                assert_eq!(either.make_move(play), stood, "{} in {}", play, fen);
                assert_eq!(*either, *plain, "{} in {}", play, fen);
                #[cfg(target_arch = "x86_64")]
                {
                    // SAFETY: the processor was asked above
                    let wide_stood = unsafe { wide.make_move_avx2(play) };
                    assert_eq!(wide_stood, stood, "{} in {}", play, fen);
                    assert_eq!(*wide, *plain, "{} in {}", play, fen);
                    if stood {
                        wide.undo_move();
                    }
                }
                compared += 1;
                if stood {
                    assert_in_step(&plain, fen);
                    plain.undo_move();
                    either.undo_move();
                }
            }
        }
        assert!(compared > 200, "{} makes compared", compared);
    }

    /// A detached board has written no slot but its root's, and a make
    /// copies everything into the next slot but the lanes, so
    /// `Detached::make_move` writes the slot first. Only Miri can tell that
    /// write from its absence (`parent_and_child` has the read it reports),
    /// and the Miri workflow runs this test for it.
    #[test]
    fn a_detached_board_leaves_the_lanes_the_pieces_deserve() {
        // Miri takes minutes over all three, and the first has every kind
        let fens = if cfg!(miri) { &KINDS[..1] } else { &KINDS[..] };
        for &fen in fens {
            let board = Board::from_fen(fen).unwrap();
            for first in &board.generate_moves() {
                let mut detached = board.detached();
                if !detached.make_move(first) {
                    continue;
                }
                assert_in_step(&detached, fen);
                // a second ply, onto a slot the first make did not write
                for reply in &detached.generate_moves() {
                    if detached.make_move(reply) {
                        assert_in_step(&detached, fen);
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod null_move {
    use super::fens;
    use super::play_named;
    use super::{Accumulator, Board};
    use pretty_assertions::{assert_eq, assert_ne};

    #[test]
    fn a_pass_unmakes_back_to_the_position_it_left() {
        for fen in fens::CORE {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(board.in_check(), false, "{}", fen);
            let mut passed = board.clone();
            passed.make_null_move();
            assert_ne!(board, passed, "{}", fen);
            passed.undo_null_move();
            assert_eq!(board, passed, "{}", fen);
        }
    }

    /// The debug build asserts this inside the pass itself; this says it in
    /// a release build too.
    #[test]
    fn a_pass_leaves_the_derived_state_in_step() {
        for fen in fens::CORE {
            let mut board = Board::from_fen(fen).unwrap();
            // a parse writes the position into every slot, so a move is made
            // and taken back first: the slot the pass writes then holds
            // another position, and anything the pass did not copy shows
            let moves = board.generate_moves();
            assert!(moves.iter().any(|play| board.make_move(play)), "{}", fen);
            board.undo_move();
            board.make_null_move();
            assert_eq!(board.key, board.recompute_key(), "{}", fen);
            assert_eq!(board.eval, Accumulator::recomputed(&board), "{}", fen);
            assert_eq!(board.net, crate::eval::recomputed_net(&board), "{}", fen);
            assert_eq!(board.squares, board.recompute_squares(), "{}", fen);
            assert_eq!(board.checkers, board.recompute_checkers(), "{}", fen);
            assert_eq!(board.checkers, 0, "{}", fen);
        }
    }

    #[test]
    fn a_pass_runs_the_fifty_move_counter_on() {
        let mut board = Board::from_fen("4k3/8/8/8/8/8/8/R3K3 w - - 37 40").unwrap();
        assert_eq!(board.fifty_move_rule, 37);
        board.make_null_move();
        assert_eq!(board.fifty_move_rule, 38);
        board.undo_null_move();
        assert_eq!(board.fifty_move_rule, 37);
    }

    #[test]
    fn a_pass_clears_the_en_passant_square() {
        // white has just pushed d2-d4 past a black pawn on e4, so the square
        // is one black can take on and is in the key
        let board = Board::from_fen("rnbqkbnr/pppp1ppp/8/8/3Pp3/8/PPP1PPPP/RNBQKBNR b KQkq d3 0 3")
            .unwrap();
        assert!(board.en_passant.is_some());
        let mut passed = board.clone();
        passed.make_null_move();
        assert_eq!(passed.en_passant, None);
        passed.undo_null_move();
        assert_eq!(passed.en_passant, board.en_passant);
        assert_eq!(passed.key, board.key);
    }

    /// Coming back to the position a pass was made from is not a draw. One
    /// rook travels home in three moves and the other in two, which is what
    /// lets an odd number of plies undo a pass.
    #[test]
    fn a_pass_is_not_a_prior_occurrence_of_the_position_it_passed_from() {
        let mut board = Board::from_fen("r6k/8/8/8/8/8/8/R6K w - - 0 1").unwrap();
        let key = board.key;
        board.make_null_move();
        for name in ["a8a7", "a1a2", "a7a6", "a2a1", "a6a8"] {
            let play = play_named(&board, name);
            assert!(board.make_move(&play), "{} is not legal here", name);
        }
        assert_eq!(board.key, key, "the line did not come back to the position");
        assert_eq!(board.has_repeated(), false);
    }

    /// Nor is coming back to a position from before the pass. Black moves,
    /// white steps, black passes, and then white steps back in two moves and
    /// black in one. The same line with no pass in it repeats.
    #[test]
    fn a_position_before_a_pass_does_not_repeat_after_it() {
        let fen = "r6k/8/8/8/8/8/8/R3K3 b - - 0 1";
        let line = |pass: bool| {
            let mut board = Board::from_fen(fen).unwrap();
            for name in ["a8a7", "e1e2", "pass", "e2d1", "a7a8", "d1e1"] {
                if name == "pass" {
                    if pass {
                        board.make_null_move();
                    } else {
                        let play = play_named(&board, "h8g8");
                        assert!(board.make_move(&play));
                    }
                    continue;
                }
                let play = play_named(&board, name);
                assert!(board.make_move(&play), "{} is not legal here", name);
            }
            board
        };
        let start = Board::from_fen(fen).unwrap();
        let passed = line(true);
        assert_eq!(passed.key, start.key, "the line did not come back");
        assert_eq!(passed.has_repeated(), false);
        let mut moved = line(false);
        for name in ["g8h8", "e1e2", "h8g8", "e2e1", "g8h8"] {
            let play = play_named(&moved, name);
            assert!(moved.make_move(&play), "{} is not legal here", name);
        }
        assert_eq!(moved.has_repeated(), true);
    }

    /// A repetition wholly after a pass still counts: the window starts at
    /// the pass rather than closing.
    #[test]
    fn a_repetition_after_a_pass_counts() {
        let mut board = Board::from_fen("r6k/8/8/8/8/8/8/R3K3 b - - 0 1").unwrap();
        board.make_null_move();
        let key = board.key;
        for name in ["e1e2", "h8g8", "e2e1", "g8h8"] {
            let play = play_named(&board, name);
            assert!(board.make_move(&play), "{} is not legal here", name);
        }
        assert_eq!(board.key, key, "the line did not come back to the position");
        assert_eq!(board.has_repeated(), true);
    }

    /// Taking the pass back takes the window's start with it.
    #[test]
    fn undoing_a_pass_restores_the_window() {
        let mut board = Board::from_fen("r6k/8/8/8/8/8/8/R3K3 w - - 0 1").unwrap();
        for name in ["e1e2", "h8g8", "e2e1"] {
            let play = play_named(&board, name);
            assert!(board.make_move(&play), "{} is not legal here", name);
        }
        board.make_null_move();
        board.undo_null_move();
        let play = play_named(&board, "g8h8");
        assert!(board.make_move(&play));
        assert_eq!(board.has_repeated(), true);
    }
}

#[cfg(test)]
mod castling_rights {
    use super::CastlePermissions;
    use super::{A1, A8, CASTLE_LANDING, CASTLE_LEAVING, E1, E8, H1, H8};
    use pretty_assertions::assert_eq;

    /// The rule the two tables stand for, written the way make_move wrote it
    /// before them, so the tables are held to a second statement of it.
    fn by_hand(rights: CastlePermissions, from: u8, to: u8) -> CastlePermissions {
        use CastlePermissions as C;
        let taken = match from {
            A1 => C::WHITE_QUEEN_SIDE,
            E1 => C::WHITE_QUEEN_SIDE | C::WHITE_KING_SIDE,
            H1 => C::WHITE_KING_SIDE,
            A8 => C::BLACK_QUEEN_SIDE,
            E8 => C::BLACK_QUEEN_SIDE | C::BLACK_KING_SIDE,
            H8 => C::BLACK_KING_SIDE,
            _ => 0,
        } | match to {
            A1 => C::WHITE_QUEEN_SIDE,
            H1 => C::WHITE_KING_SIDE,
            A8 => C::BLACK_QUEEN_SIDE,
            H8 => C::BLACK_KING_SIDE,
            _ => 0,
        };
        C::from_bits(rights.bits() & !taken)
    }

    #[test]
    fn the_tables_take_what_the_matches_took() {
        for held in 0..16u8 {
            let rights = CastlePermissions::from_bits(held);
            for from in 0..64u8 {
                for to in 0..64u8 {
                    let masked = CastlePermissions::from_bits(
                        rights.bits() & CASTLE_LEAVING[from as usize] & CASTLE_LANDING[to as usize],
                    );
                    assert_eq!(
                        masked.as_fen(),
                        by_hand(rights, from, to).as_fen(),
                        "{} from {} to {}",
                        rights.as_fen(),
                        from,
                        to
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod position_key {
    use super::Board;
    use pretty_assertions::{assert_eq, assert_ne};

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "en passant square the position does not bear out")]
    fn an_en_passant_square_no_pawn_can_take_fails_the_state_check() {
        use super::{Coordinate, ZOBRIST};
        let mut board = Board::new();
        // e6 is out of reach of every white pawn at the start. The bogus
        // square is hashed into the key as well, so the key still matches
        // its recompute and only the rule itself can object
        board.en_passant = Coordinate::from_string("e6").unwrap();
        board.key ^= ZOBRIST.en_passant_key(board.en_passant.unwrap().as_index());
        board.debug_assert_state_in_step();
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a castle right without the king and rook for it")]
    fn a_castle_right_without_its_rook_fails_the_state_check() {
        use super::ZOBRIST;
        let mut board = Board::from_fen("4k3/8/8/8/8/8/8/4K3 w - - 0 1").unwrap();
        // folded into the key as well, for the reason above
        let without = board.castle;
        board.castle = without.with(super::CastlePermissions::WHITE_KING_SIDE);
        board.key ^= ZOBRIST.castle_key(without) ^ ZOBRIST.castle_key(board.castle);
        board.debug_assert_state_in_step();
    }

    fn play_move(board: &mut Board, name: &str) {
        let play = super::play_named(board, name);
        assert!(board.make_move(&play), "failed to play {}", name);
    }

    #[test]
    fn castle_rights_change_key() {
        let all = Board::from_fen("r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1").unwrap();
        let none = Board::from_fen("r3k2r/8/8/8/8/8/8/R3K2R w - - 0 1").unwrap();
        let white_only = Board::from_fen("r3k2r/8/8/8/8/8/8/R3K2R w KQ - 0 1").unwrap();
        assert_ne!(all.key, none.key);
        assert_ne!(all.key, white_only.key);
        assert_ne!(none.key, white_only.key);
    }

    #[test]
    fn en_passant_changes_key_when_a_pawn_can_take_there() {
        // a black pawn on d4 takes on e3, so the square is real and belongs in
        // the key
        let without =
            Board::from_fen("rnbqkbnr/ppp1pppp/8/8/3pP3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1").unwrap();
        let with = Board::from_fen("rnbqkbnr/ppp1pppp/8/8/3pP3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")
            .unwrap();
        assert_ne!(without.key, with.key);
        assert!(with.en_passant.is_some());
    }

    #[test]
    fn en_passant_no_one_can_take_is_not_in_the_key() {
        // every black pawn is still on the seventh, so nothing can take on e3
        let without =
            Board::from_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1").unwrap();
        let with =
            Board::from_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1").unwrap();
        assert_eq!(without.key, with.key);
        assert_eq!(with.en_passant, None);
    }

    #[test]
    fn a_double_push_no_one_can_answer_hashes_like_the_position_without_it() {
        // the same position played and parsed has to hash alike
        let mut played = Board::from_fen("4k3/7p/8/8/8/8/P7/4K3 w - - 0 1").unwrap();
        let a2a4 = super::play_named(&played, "a2a4");
        assert!(played.make_move(&a2a4));
        let parsed = Board::from_fen("4k3/7p/8/8/P7/8/8/4K3 b - - 0 1").unwrap();
        assert_eq!(played.key, parsed.key);
        assert_eq!(played.en_passant, None);
    }

    #[test]
    fn a_double_push_which_can_be_answered_still_records_the_square() {
        let mut played = Board::from_fen("4k3/8/8/8/1p6/8/P7/4K3 w - - 0 1").unwrap();
        let a2a4 = super::play_named(&played, "a2a4");
        assert!(played.make_move(&a2a4));
        let parsed = Board::from_fen("4k3/8/8/8/Pp6/8/8/4K3 b - a3 0 1").unwrap();
        assert_eq!(played.key, parsed.key);
        assert!(played.en_passant.is_some());
    }

    #[test]
    fn active_color_changes_key() {
        let white = Board::from_fen("r3k2r/8/8/8/8/8/8/R3K2R w - - 0 1").unwrap();
        let black = Board::from_fen("r3k2r/8/8/8/8/8/8/R3K2R b - - 0 1").unwrap();
        assert_ne!(white.key, black.key);
    }

    #[test]
    fn key_matches_fen_after_moves() {
        let mut board = Board::new();

        play_move(&mut board, "e2e4");
        let fen =
            Board::from_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1").unwrap();
        assert_eq!(board.key, fen.key);

        // the en passant right expires on the reply (this used to leave a
        // stale en passant key)
        play_move(&mut board, "g8f6");
        let fen = Board::from_fen("rnbqkb1r/pppppppp/5n2/8/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 1 2")
            .unwrap();
        assert_eq!(board.key, fen.key);

        // moving the king drops white's castle rights
        play_move(&mut board, "e1e2");
        let fen =
            Board::from_fen("rnbqkb1r/pppppppp/5n2/8/4P3/8/PPPPKPPP/RNBQ1BNR b kq - 2 2").unwrap();
        assert_eq!(board.key, fen.key);
        // the same pieces with black's rights gone too is a different
        // position. A fen claiming the rights white gave up cannot make the
        // other half of the point, since from_fen drops them again
        let none =
            Board::from_fen("rnbqkb1r/pppppppp/5n2/8/4P3/8/PPPPKPPP/RNBQ1BNR b - - 2 2").unwrap();
        assert_ne!(board.key, none.key);
    }

    #[test]
    fn key_is_path_independent() {
        let mut a = Board::new();
        for m in ["e2e4", "d7d5", "g1f3", "b8c6"] {
            play_move(&mut a, m);
        }
        let mut b = Board::new();
        for m in ["g1f3", "d7d5", "e2e4", "b8c6"] {
            play_move(&mut b, m);
        }
        // both lines end with a knight move, so any en passant right on the
        // way has expired
        assert_eq!(a.key, b.key);
    }
}

#[cfg(test)]
mod key_guess {
    use super::{Board, fens};
    use crate::bench;
    use pretty_assertions::assert_eq;

    /// Two plies from every core and bench position. The guess is the key
    /// for every move outside the kinds its comment gives up, and those
    /// kinds are few. Replies to a double push a pawn can answer have to be
    /// in the walk, since they are where the square taken out of the guess
    /// is read.
    #[test]
    fn the_guess_is_the_key_for_a_move_that_changes_only_its_two_squares() {
        #[derive(Default)]
        struct Counts {
            plain: usize,
            other: usize,
            after_a_push: usize,
        }
        fn walk(board: &mut Board, depth: usize, counts: &mut Counts) {
            let base = board.guess_base();
            for play in &board.generate_moves() {
                let guess = board.key_after_guess(play);
                // the node's part built once gives every child the same guess
                assert_eq!(
                    base.key_after(play, board.get_piece_index(play.from)),
                    guess
                );
                let rights = board.castle;
                let answers_a_push = board.en_passant.is_some();
                if !board.make_move(play) {
                    continue;
                }
                let changes_more = play.castle
                    || play.en_passant
                    || play.promote.is_some()
                    || board.castle != rights
                    || board.en_passant.is_some();
                if changes_more {
                    counts.other += 1;
                } else {
                    counts.plain += 1;
                    counts.after_a_push += usize::from(answers_a_push);
                    assert_eq!(guess, board.key, "{} into {}", play, board.to_fen());
                }
                if depth > 1 {
                    walk(board, depth - 1, counts);
                }
                board.undo_move();
            }
        }
        let mut fens: Vec<String> = fens::CORE.iter().map(|f| f.to_string()).collect();
        fens.extend(bench::positions().into_iter().map(|p| p.fen));
        let mut counts = Counts::default();
        for fen in fens {
            let mut board = Board::from_fen(&fen).unwrap();
            walk(&mut board, 2, &mut counts);
        }
        assert!(
            counts.plain > 9 * counts.other,
            "the guess priced {} moves and gave up {}",
            counts.plain,
            counts.other
        );
        assert!(
            counts.after_a_push > 0,
            "no reply to a double push a pawn could answer was walked"
        );
    }
}

#[cfg(test)]
mod perft {
    use super::{Board, fens};
    use pretty_assertions::assert_eq;

    /// The six standard positions, with their counts from depth one up to the
    /// depth the suite can afford. Positions and results taken from
    /// https://www.chessprogramming.org/Perft_Results
    const CASES: [(&str, &str, &[u64]); 6] = [
        ("the starting position", fens::START, &[20, 400, 8902]),
        (
            "position 2, kiwipete",
            fens::KIWIPETE,
            &[48, 2039, 97_862, 4_085_603],
        ),
        (
            "position 3",
            fens::PAWN_ENDGAME,
            &[14, 191, 2812, 43_238, 674_624, 11_030_083],
        ),
        (
            "position 4",
            "r3k2r/Pppp1ppp/1b3nbN/nP6/BBP1P3/q4N2/Pp1P2PP/R2Q1RK1 w kq - 0 1",
            &[6, 264, 9467, 422_333, 15_833_292],
        ),
        (
            "position 5",
            fens::PROMOTIONS,
            &[44, 1486, 62_379, 2_103_487],
        ),
        (
            "position 6",
            fens::MIDDLEGAME,
            &[46, 2079, 89_890, 3_894_594],
        ),
    ];

    /// Every case at every depth through one of the three walks, `how`
    /// naming the walk in the failure.
    fn counts_exactly(perft: fn(&mut Board, u8) -> u64, how: &str) {
        for (description, fen, counts) in CASES {
            let mut board = Board::from_fen(fen).unwrap();
            for (i, &expected) in counts.iter().enumerate() {
                let depth = i as u8 + 1;
                assert_eq!(
                    perft(&mut board, depth),
                    expected,
                    "{} at depth {}{}",
                    description,
                    depth,
                    how
                );
            }
        }
    }

    #[test]
    fn the_standard_positions_count_exactly() {
        counts_exactly(Board::perft, "");
    }

    /// See `perft_through_evasions`.
    #[test]
    fn the_standard_positions_count_the_same_through_evasions() {
        counts_exactly(Board::perft_through_evasions, ", through evasions");
    }

    /// See `perft_as_played`.
    #[test]
    fn the_standard_positions_count_the_same_as_played() {
        counts_exactly(Board::perft_as_played, ", as played");
    }
}

#[cfg(test)]
mod in_step {
    use super::{Accumulator, Board, Color};
    use proptest::prelude::*;

    /// Everything a board has to satisfy, whether it was played to or
    /// parsed: the recomputes `debug_assert_state_in_step` checks, and the
    /// structural facts make_move never breaks but a parsed string can.
    pub(super) fn prop_assert_in_step(board: &Board) -> Result<(), TestCaseError> {
        let pieces = board.pieces;
        for (i, a) in pieces.iter().enumerate() {
            for b in &pieces[i + 1..] {
                prop_assert_eq!(a & b, 0u64, "a square holds two piece types");
            }
        }
        prop_assert_eq!(board.white & board.black, 0u64, "a square is both colours");
        prop_assert_eq!(
            board.white | board.black,
            pieces.iter().fold(0u64, |all, bb| all | bb),
            "the colour boards and the piece boards disagree"
        );
        for color in [Color::White, Color::Black] {
            let mask = match color {
                Color::White => board.white,
                Color::Black => board.black,
            };
            prop_assert_eq!(
                (board.kings() & mask).count_ones(),
                1,
                "not exactly one king of one colour"
            );
            prop_assert_eq!(
                board.king_squares[color as usize] as u32,
                (board.kings() & mask).trailing_zeros(),
                "king square out of step"
            );
        }
        prop_assert_eq!(
            board.key,
            board.recompute_key(),
            "the key is not this position"
        );
        prop_assert_eq!(
            board.eval,
            Accumulator::recomputed(board),
            "the evaluation drifted"
        );
        prop_assert_eq!(
            board.net,
            crate::eval::recomputed_net(board),
            "the net's lanes drifted"
        );
        prop_assert_eq!(
            board.checkers,
            board.recompute_checkers(),
            "the checkers drifted"
        );
        prop_assert_eq!(
            board.squares,
            board.recompute_squares(),
            "the squares drifted"
        );
        prop_assert!(
            !board.square_attacked(board.king_index(!board.active_color), board.active_color),
            "the side not to move is in check"
        );
        Ok(())
    }
}
#[cfg(test)]
mod fen_parsing {
    use super::{Board, fens};
    use proptest::prelude::*;

    /// A well formed placement field: eight ranks of eight squares with one
    /// king a side. Everything else is random, pawns on the back rank
    /// included, because from_fen accepts those and the search has to
    /// survive one.
    fn placement() -> impl Strategy<Value = String> {
        (
            prop::collection::vec(
                prop_oneof![
                    24 => Just(None),
                    2 => Just(Some('p')),
                    2 => Just(Some('P')),
                    1 => Just(Some('n')),
                    1 => Just(Some('N')),
                    1 => Just(Some('b')),
                    1 => Just(Some('B')),
                    1 => Just(Some('r')),
                    1 => Just(Some('R')),
                    1 => Just(Some('q')),
                    1 => Just(Some('Q')),
                ],
                64,
            ),
            any::<prop::sample::Index>(),
            any::<prop::sample::Index>(),
        )
            .prop_map(|(mut squares, white, black)| {
                // the kings go in last, so nothing above can add a second
                let white = white.index(64);
                let mut black = black.index(64);
                if black == white {
                    black = (black + 1) % 64;
                }
                squares[white] = Some('K');
                squares[black] = Some('k');
                render(&squares)
            })
    }

    /// Sixty four squares as the eight rank strings of a fen.
    fn render(squares: &[Option<char>]) -> String {
        let mut ranks = Vec::with_capacity(8);
        for rank in squares.chunks(8) {
            let mut text = String::new();
            let mut empty = 0;
            for square in rank {
                match square {
                    Some(piece) => {
                        if empty > 0 {
                            text.push_str(&empty.to_string());
                            empty = 0;
                        }
                        text.push(*piece);
                    }
                    None => empty += 1,
                }
            }
            if empty > 0 {
                text.push_str(&empty.to_string());
            }
            ranks.push(text);
        }
        ranks.join("/")
    }

    /// A fen the parser will usually accept, which is what reaches the
    /// coherence checks below; the gives_check oracle borrows it for
    /// positions nobody thought to write down.
    pub(super) fn well_formed_fen() -> impl Strategy<Value = String> {
        (
            placement(),
            prop_oneof![Just("w"), Just("b")],
            prop_oneof![Just("-"), Just("KQkq"), Just("Kq"), Just("Q"), Just("kq")],
            prop_oneof![Just("-"), Just("e3"), Just("e6"), Just("a3"), Just("h6")],
            prop_oneof![Just("0"), Just("50"), Just("99")],
            prop_oneof![Just("1"), Just("40")],
        )
            .prop_map(|(placement, side, castle, en_passant, half, full)| {
                format!(
                    "{} {} {} {} {} {}",
                    placement, side, castle, en_passant, half, full
                )
            })
    }

    /// One rank built of plausible parts that almost never sum to eight.
    fn rank() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                Just("p"),
                Just("k"),
                Just("K"),
                Just("Q"),
                Just("1"),
                Just("4"),
                Just("8"),
                Just("0"),
                Just("9"),
                Just("x"),
            ],
            1..9usize,
        )
        .prop_map(|parts| parts.concat())
    }

    /// A fen whose every field can be wrong in a different way, for the
    /// refusal path.
    fn malformed_fen() -> impl Strategy<Value = String> {
        (
            prop::collection::vec(rank(), 1..10usize),
            prop_oneof![Just("w"), Just("b"), Just("W"), Just("-")],
            prop_oneof![Just("-"), Just("KQkq"), Just("QQ"), Just("KQkqA")],
            prop_oneof![Just("-"), Just("e3"), Just("e9"), Just("i3"), Just("ee")],
            prop_oneof![
                Just("0"),
                Just("-1"),
                Just("99999999999999999999"),
                Just("x")
            ],
            prop_oneof![Just("1"), Just("-3"), Just("y")],
        )
            .prop_map(|(ranks, side, castle, en_passant, half, full)| {
                format!(
                    "{} {} {} {} {} {}",
                    ranks.join("/"),
                    side,
                    castle,
                    en_passant,
                    half,
                    full
                )
            })
    }

    /// A fen that was valid until one edit landed on it, which is nearer to
    /// what a buggy interface sends than anything assembled from parts.
    fn mutated_fen() -> impl Strategy<Value = String> {
        (
            prop::sample::select(&fens::CORE[..]),
            any::<prop::sample::Index>(),
            0u8..4,
        )
            .prop_map(|(fen, index, how)| {
                // every fen here is ascii, so any index is a char boundary
                let mut fen = fen.to_string();
                let at = index.index(fen.len());
                match how {
                    0 => {
                        fen.remove(at);
                        fen
                    }
                    1 => fen[..at].to_string(),
                    2 => {
                        fen.insert(at, 'Z');
                        fen
                    }
                    _ => format!("{} {}", fen, &fen[..at]),
                }
            })
    }

    /// The coherence tests say something only about the fens that are
    /// accepted, so a generator that stopped producing any would leave them
    /// passing vacuously. About a third get through (the rest leave the side
    /// not to move in check), so a floor of a tenth catches a generator that
    /// has collapsed, not one that drifted by a few per cent.
    #[test]
    fn the_generator_reaches_the_parser() {
        use proptest::strategy::ValueTree;
        use proptest::test_runner::TestRunner;
        let mut runner = TestRunner::deterministic();
        let strategy = well_formed_fen();
        let accepted = (0..200)
            .filter(|_| {
                let fen = strategy.new_tree(&mut runner).unwrap().current();
                Board::from_fen(&fen).is_ok()
            })
            .count();
        assert!(
            accepted > 20,
            "only {} of 200 generated fens parsed, so the coherence tests are close to vacuous",
            accepted
        );
    }

    /// No fen here has anything the parser may cut back, so the text comes
    /// back word for word too.
    #[test]
    fn a_printed_position_parses_back_to_itself() {
        for fen in [
            fens::START,
            fens::KIWIPETE,
            fens::PAWN_ENDGAME,
            fens::PROMOTIONS,
            fens::MIDDLEGAME,
            fens::SHUFFLE,
        ] {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(board.to_fen(), fen);
            assert_eq!(Board::from_fen(&board.to_fen()).unwrap(), board, "{}", fen);
        }
    }

    /// The residual sampler needs a position it prints to be scored for the
    /// fifty move rule the way the search that printed it scored it.
    #[test]
    fn the_clocks_travel_with_the_position() {
        let fen = "8/8/4k3/8/8/4K3/8/6R1 w - - 83 62";
        let board = Board::from_fen(fen).unwrap();
        assert_eq!(board.to_fen(), fen);
    }

    proptest! {
        #[test]
        fn random_str_doesnt_crash(s in ".*") {
            _ = Board::from_fen(&s);
        }

        /// The first print of a parsed fen need not match the text that
        /// arrived, since the parser cuts back what the pieces do not bear
        /// out. Printing it again does.
        #[test]
        fn printing_a_parsed_position_is_settled_after_one_pass(fen in well_formed_fen()) {
            if let Ok(board) = Board::from_fen(&fen) {
                let printed = board.to_fen();
                let parsed = Board::from_fen(&printed).expect("what we print, we parse");
                prop_assert_eq!(parsed.to_fen(), printed);
                prop_assert_eq!(parsed.key, board.key);
            }
        }

        /// A refusal is always allowed; accepting a board that is not in
        /// step is not, since the search trusts everything from_fen hands
        /// it.
        #[test]
        fn a_well_formed_fen_is_refused_or_coherent(fen in well_formed_fen()) {
            if let Ok(board) = Board::from_fen(&fen) {
                super::in_step::prop_assert_in_step(&board)?;
            }
        }

        #[test]
        fn a_malformed_fen_is_refused_or_coherent(fen in malformed_fen()) {
            if let Ok(board) = Board::from_fen(&fen) {
                super::in_step::prop_assert_in_step(&board)?;
            }
        }

        #[test]
        fn a_mutated_fen_is_refused_or_coherent(fen in mutated_fen()) {
            if let Ok(board) = Board::from_fen(&fen) {
                super::in_step::prop_assert_in_step(&board)?;
            }
        }

        /// A castle right or an en passant square the position does not
        /// agree with parses into a coherent board and corrupts it one move
        /// later, so every legal move is played and the board asked again.
        #[test]
        fn every_legal_move_of_a_well_formed_fen_leaves_the_board_in_step(fen in well_formed_fen()) {
            if let Ok(mut board) = Board::from_fen(&fen) {
                let before = board.clone();
                for m in &board.generate_moves() {
                    if board.make_move(m) {
                        super::in_step::prop_assert_in_step(&board)?;
                        board.undo_move();
                    }
                    // not prop_assert_eq, which would print two boards and
                    // the plies of history each carries
                    prop_assert!(board == before, "{} did not unmake", m);
                }
            }
        }
    }

    /// The rows `rights_the_pieces_bear_out` is there for, the first being
    /// the position that found it.
    #[test]
    fn a_castle_right_without_the_king_and_rook_for_it_is_dropped() {
        for (fen, left, why) in [
            (
                "3bn2B/Q7/P1R4K/7b/B5k1/PP1q2B1/Rb1P3R/1Prpq3 b KQkq - 51 1",
                "-",
                "neither king stands on its square",
            ),
            (
                "1r2k2r/8/8/8/8/8/8/R3K1R1 w KQkq - 0 1",
                "Qk",
                "a rook stands beside its corner rather than on it",
            ),
            (
                "R2pkb1R/8/8/8/8/8/8/4K3 w kq - 0 1",
                "-",
                "the rooks on the corners are the other colour's",
            ),
            (
                "r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1",
                "KQkq",
                "every right has the pieces for it",
            ),
        ] {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(board.castle.as_fen(), left, "{}: {}", why, fen);
        }
    }

    /// The parser once asked only whether anything could capture there, and
    /// a square with no pawn behind it produced a capture whose make_move
    /// cleared a pawn from a square holding something else.
    #[test]
    fn an_en_passant_square_the_position_does_not_bear_out_is_dropped() {
        for (fen, why) in [
            (
                "4k3/8/8/3Pr3/8/8/8/4K3 w - e6 0 1",
                "a rook stands where the taken pawn should",
            ),
            (
                "4k3/8/8/3P4/8/8/8/4K3 w - e6 0 1",
                "nothing stands where the taken pawn should",
            ),
            (
                "4k3/8/8/3PP3/8/8/8/4K3 w - e6 0 1",
                "the pawn behind the square is our own",
            ),
            (
                "4k3/8/4b3/3Pp3/8/8/8/4K3 w - e6 0 1",
                "the square itself is occupied",
            ),
            (
                "4k3/8/4P3/3Pp3/8/8/8/4K3 w - e6 0 1",
                "the square holds a piece of ours",
            ),
            (
                "4k3/8/8/8/3p4/8/8/4K3 b - e3 0 1",
                "black to move and nothing to take behind the square",
            ),
            (
                "4k3/8/8/8/8/8/Pp6/4K3 b - a1 0 1",
                "no double push crosses the first rank",
            ),
            ("4k3/pP6/8/8/8/8/8/4K3 w - a8 0 1", "nor the eighth"),
        ] {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(board.en_passant, None, "{}: {}", why, fen);
            assert!(
                !board.generate_moves().iter().any(|m| m.en_passant),
                "{}: {}",
                why,
                fen
            );
        }
    }

    #[test]
    fn an_en_passant_square_with_the_pawn_behind_it_is_kept() {
        let board = Board::from_fen("rnbqkbnr/ppp1pppp/8/8/3pP3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")
            .unwrap();
        assert_eq!(board.to_fen().split(' ').nth(3), Some("e3"));
        assert!(board.generate_moves().iter().any(|m| m.en_passant));
    }
    #[test]
    fn the_wikipedia_examples_parse() -> Result<(), String> {
        Board::from_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")?;
        Board::from_fen("rnbqkbnr/pp1ppppp/8/2p5/4P3/8/PPPP1PPP/RNBQKBNR w KQkq c6 0 2")?;
        Board::from_fen("rnbqkbnr/pp1ppppp/8/2p5/4P3/5N2/PPPP1PPP/RNBQKB1R b KQkq - 1 2")?;
        Ok(())
    }

    #[test]
    fn a_fen_without_its_counters_reads_them_as_zero_and_one() {
        // the shape of an epd position, and of the engine's own book
        let four = Board::from_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq -")
            .expect("a fen without its counters");
        assert_eq!(
            four.to_fen(),
            "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1"
        );
    }

    #[test]
    fn a_fen_without_its_move_number_reads_it_as_one() {
        let five = Board::from_fen("4k3/8/8/8/8/8/8/R3K3 w - - 37")
            .expect("a fen without its move number");
        assert_eq!(five.halfmove_clock(), 37);
        assert_eq!(five.to_fen(), "4k3/8/8/8/8/8/8/R3K3 w - - 37 1");
    }

    #[test]
    fn too_many_ranks_are_rejected() {
        assert!(
            Board::from_fen("rnbqkbnr/pppppppp/8/8/8/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")
                .is_err()
        );
    }
    #[test]
    fn a_doubled_slash_is_rejected() {
        assert!(
            Board::from_fen("rnbqkbnr/pppppppp/8/8//4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")
                .is_err()
        );
    }
    /// A ninth file used to wrap back onto the a file and corrupt the square
    /// it landed on, rather than fail to parse.
    #[test]
    fn a_ninth_file_is_rejected() {
        assert!(
            Board::from_fen("rnbqkbnr/ppppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")
                .is_err()
        );
        assert!(
            Board::from_fen("rnbqkbnr/pppppppp/45/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")
                .is_err(),
            "digits which sum past the h file are the same mistake"
        );
    }
    #[test]
    fn an_unknown_piece_letter_is_rejected() {
        assert!(
            Board::from_fen("rnbqkbnar/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1")
                .is_err()
        );
    }

    /// Each of these parsed and then took the engine down on the first
    /// search.
    #[test]
    fn a_position_which_could_not_arise_is_rejected_rather_than_searched() {
        for (fen, why) in [
            ("8/8/8/8/8/8/8/8 w - - 0 1", "no kings at all"),
            ("4k3/8/8/8/8/8/8/8 w - - 0 1", "no white king"),
            ("8/8/8/8/8/8/8/4K3 w - - 0 1", "no black king"),
            ("4k2k/8/8/8/8/8/8/4K3 w - - 0 1", "two black kings"),
            (
                "4k3/8/8/8/8/8/8/4R1K1 w - - 0 1",
                "black is in check with white to move, so white takes the king",
            ),
        ] {
            assert!(Board::from_fen(fen).is_err(), "{}: {}", why, fen);
        }
    }

    #[test]
    fn a_position_where_the_side_to_move_is_in_check_is_accepted() {
        assert!(Board::from_fen("4k3/8/8/8/8/8/8/4R1K1 b - - 0 1").is_ok());
    }
}

#[cfg(test)]
mod perft_edge_cases {
    use super::{Board, fens};
    use pretty_assertions::assert_eq;

    /// Shapes the six standard perft positions do not reach. Each count was
    /// checked against python-chess rather than transcribed. The cases at the
    /// end put the shapes the evasion mask has a rule for at the root: a double
    /// check with pieces able to take a checker, an en passant capture
    /// answering a check, and a promotion that does.
    const CASES: [(&str, u8, u64, &str); 28] = [
        (
            "3k4/3p4/8/K1P4r/8/8/8/8 b - - 0 1",
            6,
            1_134_888,
            "en passant capture is pinned along the rank",
        ),
        (
            "8/8/4k3/8/2p5/8/B2P2K1/8 w - - 0 1",
            6,
            1_015_133,
            "en passant capture is pinned along the diagonal",
        ),
        (
            "8/8/1k6/2b5/2pP4/8/5K2/8 b - d3 0 1",
            6,
            1_440_467,
            "en passant capture gives check",
        ),
        (
            "5k2/8/8/8/8/8/8/4K2R w K - 0 1",
            6,
            661_072,
            "castling short gives check",
        ),
        (
            "3k4/8/8/8/8/8/8/R3K3 w Q - 0 1",
            6,
            803_711,
            "castling long gives check",
        ),
        (
            "r3k2r/1b4bq/8/8/8/8/7B/R3K2R w KQkq - 0 1",
            4,
            1_274_206,
            "castling rights are given up correctly",
        ),
        (
            "r3k2r/8/3Q4/8/8/5q2/8/R3K2R b KQkq - 0 1",
            4,
            1_720_476,
            "castling is prevented by attacked squares",
        ),
        (
            "2K2r2/4P3/8/8/8/8/8/3k4 w - - 0 1",
            6,
            3_821_001,
            "promoting gets out of check",
        ),
        (
            "8/8/1P2K3/8/2n5/1q6/8/5k2 b - - 0 1",
            5,
            1_004_658,
            "discovered check",
        ),
        (
            "4k3/1P6/8/8/8/8/K7/8 w - - 0 1",
            6,
            217_342,
            "promoting gives check",
        ),
        (
            "8/P1k5/K7/8/8/8/8/8 w - - 0 1",
            6,
            92_683,
            "underpromoting gives check",
        ),
        (
            "K1k5/8/P7/8/8/8/8/8 w - - 0 1",
            6,
            2_217,
            "stalemating ourselves",
        ),
        (
            "8/k1P5/8/1K6/8/8/8/8 w - - 0 1",
            7,
            567_584,
            "stalemate and checkmate",
        ),
        (
            "8/8/2k5/5q2/5n2/8/5K2/8 b - - 0 1",
            4,
            23_527,
            "stalemate and checkmate again",
        ),
        (
            fens::START,
            5,
            4_865_609,
            "the start, deeper than the other suite goes",
        ),
        (
            "n1n5/PPPk4/8/8/8/8/4Kppp/5N1N w - - 0 1",
            5,
            3_605_103,
            "promotions of every piece for both sides",
        ),
        (
            "8/8/8/3k4/8/3K4/8/8 w - - 0 1",
            1,
            5,
            "the kings may not stand next to each other",
        ),
        (
            "r6r/1b2k1bq/8/8/7B/8/8/R3K2R b KQ - 3 2",
            1,
            8,
            "moving into check is not legal",
        ),
        (
            // the bishop behind the vacated square misses the king, so the
            // capture stands
            "8/8/8/2k5/2pP4/8/B7/4K3 b - d3 0 3",
            1,
            8,
            "en passant takes the checker with a bishop behind the capturer",
        ),
        (
            "r1bqkbnr/pppppppp/n7/8/8/P7/1PPPPPPP/RNBQKBNR w KQkq - 2 2",
            1,
            19,
            "a quiet position, move count only",
        ),
        (
            "r3k2r/p1pp1pb1/bn2Qnp1/2qPN3/1p2P3/2N5/PPPBBPPP/R3K2R b KQkq - 3 2",
            1,
            5,
            "only check evasions are legal",
        ),
        (
            "2kr3r/p1ppqpb1/bn2Qnp1/3PN3/1p2P3/2N5/PPPBBPPP/R3K2R b KQ - 3 2",
            1,
            44,
            "not in check despite the queen",
        ),
        (
            "rnb2k1r/pp1Pbppp/2p5/q7/2B5/8/PPPQNnPP/RNB1K2R w KQ - 3 9",
            1,
            39,
            "castling with a knight on f2",
        ),
        (
            // the captured pawn's square blocked the bishop's diagonal, and
            // the capturer starts on no line through the king at all
            "1b5k/8/8/3Pp3/8/8/7K/8 w - e6 0 2",
            1,
            6,
            "en passant uncovers a bishop on a diagonal the capturer never stood on",
        ),
        (
            // the knight and the rook check together; the queen could take
            // the rook and the knight the knight, each answering one check
            // and not the other, so only the king may move
            "r3k3/8/8/8/8/5n2/3Nr3/R2QK2R w Qq - 0 1",
            5,
            1_381_393,
            "double check with a piece able to take each checker",
        ),
        (
            // the bishop and the knight check together; the queen could
            // take the knight and the pawn the bishop
            "r2qk2r/8/p4N2/1B6/8/8/8/4K3 b kq - 0 1",
            5,
            1_014_262,
            "double check against black",
        ),
        (
            // the pawn giving check is the one taken en passant, from
            // either side of it
            "4k3/8/1n6/2pPpP2/5K2/8/1R6/8 w - e6 0 1",
            5,
            447_179,
            "en passant takes the checker",
        ),
        (
            // the rook checks along the rank; promoting on a1 takes it and
            // promoting on b1 blocks it. the white version is "promoting
            // gets out of check" above
            "7K/6P1/8/8/8/8/1p6/R3k3 b - - 0 1",
            5,
            306_360,
            "promotion by black takes or blocks the checker",
        ),
    ];

    /// Every case through one of the three walks, `how` naming the walk in
    /// the failure.
    fn counts_exactly(perft: fn(&mut Board, u8) -> u64, how: &str) {
        for (fen, depth, expected, description) in CASES {
            let mut board = Board::from_fen(fen).unwrap();
            assert_eq!(
                perft(&mut board, depth),
                expected,
                "{} ({} at depth {}){}",
                description,
                fen,
                depth,
                how
            );
        }
    }

    #[test]
    fn every_edge_case_counts_exactly() {
        counts_exactly(Board::perft, "");
    }

    /// The shapes most likely to catch the evasion mask out: promotions that
    /// answer a check, the en passant captures the mask does not examine,
    /// and pins that leave a move looking like an answer.
    #[test]
    fn every_edge_case_counts_the_same_through_evasions() {
        counts_exactly(Board::perft_through_evasions, ", through evasions");
    }

    /// The shapes most likely to catch checkers maintenance out.
    #[test]
    fn every_edge_case_counts_the_same_as_played() {
        counts_exactly(Board::perft_as_played, ", as played");
    }
}

#[cfg(test)]
mod pseudo_legal {
    use super::fens;
    use super::{Board, Play};
    use crate::misc::{Piece, PromotePiece};

    /// "d4" to the index the board uses.
    fn sq(name: &str) -> u8 {
        let mut c = name.chars();
        let file = c.next().unwrap() as u8 - b'a';
        let rank = c.next().unwrap() as u8 - b'1';
        rank * 8 + file
    }

    fn quiet(from: &str, to: &str) -> Play {
        Play::new(sq(from), sq(to), None, None, false, false)
    }

    fn takes(from: &str, to: &str, piece: Piece) -> Play {
        Play::new(sq(from), sq(to), Some(piece), None, false, false)
    }

    /// A middlegame where no move can castle, take en passant or promote.
    const OPPOSITE_WINGS: &str =
        "r2q1rk1/1b1nbppp/p2ppn2/1p6/3NPP2/1BN1B3/PPPQ2PP/2KR3R w - - 0 13";

    const POSITIONS: [&str; 5] = [
        fens::START,
        fens::KIWIPETE,
        fens::PAWN_ENDGAME,
        fens::PROMOTIONS,
        OPPOSITE_WINGS,
    ];

    /// A move refused here is one the search has to find again the slow
    /// way; this pins that a castle is the only kind refused.
    #[test]
    fn accepts_every_generated_move_but_a_castle() {
        for fen in POSITIONS {
            let board = Board::from_fen(fen).unwrap();
            for m in &board.generate_moves() {
                assert_eq!(board.is_pseudo_legal(m), !m.castle, "{} in {}", m, fen);
            }
        }
    }

    /// The generated promotions and en passant captures are accepted, and
    /// the shapes a foreign move of either kind takes are refused.
    #[test]
    fn checks_a_promotion_and_an_en_passant_against_the_position() {
        let promotes = |from, to, capture| {
            Play::new(
                sq(from),
                sq(to),
                capture,
                Some(PromotePiece::Queen),
                false,
                false,
            )
        };
        // the pawn on d7 can take the bishop on c8 and is blocked by the
        // queen on d8
        let board = Board::from_fen(fens::PROMOTIONS).unwrap();
        assert!(board.is_pseudo_legal(&promotes("d7", "c8", Some(Piece::Bishop))));
        assert!(!board.is_pseudo_legal(&promotes("d7", "d8", None)));
        // a promotion claimed for a pawn that is not on the seventh
        assert!(!board.is_pseudo_legal(&promotes("g2", "g3", None)));
        // and for a piece that is not a pawn
        assert!(!board.is_pseudo_legal(&Play::new(
            sq("e1"),
            sq("e2"),
            None,
            Some(PromotePiece::Queen),
            false,
            false
        )));
        let push = Board::from_fen("4k3/1P6/8/8/8/8/8/4K3 w - - 0 1").unwrap();
        assert!(push.is_pseudo_legal(&promotes("b7", "b8", None)));
        // a push onto the last rank that names no piece to promote to
        assert!(!push.is_pseudo_legal(&quiet("b7", "b8")));

        let en_passant = "rnbqkbnr/ppp1pppp/8/8/3pP3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1";
        let board = Board::from_fen(en_passant).unwrap();
        let takes_en_passant =
            |from, to| Play::new(sq(from), sq(to), Some(Piece::Pawn), None, true, false);
        assert!(board.is_pseudo_legal(&takes_en_passant("d4", "e3")));
        // a square the pawn does not attack
        assert!(!board.is_pseudo_legal(&takes_en_passant("d4", "c3")));
        // the same move on a board with no en passant square
        let moved =
            Board::from_fen("rnbqkbnr/ppp1pppp/8/8/3pP3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1").unwrap();
        assert!(!moved.is_pseudo_legal(&takes_en_passant("d4", "e3")));
    }

    /// The shapes of foreign move that would corrupt the board if played.
    #[test]
    fn refuses_a_move_that_does_not_belong_to_this_position() {
        let board = Board::from_fen(OPPOSITE_WINGS).unwrap();

        // d3 is empty, so there is nothing there to move
        assert!(!board.is_pseudo_legal(&quiet("d3", "d5")));
        // a6 is a black pawn and it is white to move
        assert!(!board.is_pseudo_legal(&quiet("a6", "a5")));
        // c1 is our king and d1 is our own rook
        assert!(!board.is_pseudo_legal(&quiet("c1", "d1")));
        // a knight on d4 does not reach d5
        assert!(!board.is_pseudo_legal(&quiet("d4", "d5")));
        // the rook on d1 cannot pass through the queen on d2
        assert!(!board.is_pseudo_legal(&quiet("d1", "d5")));
        // claiming a capture on an empty square
        assert!(!board.is_pseudo_legal(&takes("d4", "f5", Piece::Queen)));
        // and naming the wrong piece on an occupied one: e6 holds a pawn
        assert!(!board.is_pseudo_legal(&takes("d4", "e6", Piece::Queen)));
        // a capture that forgets to say it is one
        assert!(!board.is_pseudo_legal(&quiet("d4", "e6")));

        // and the moves those are variations of
        assert!(board.is_pseudo_legal(&quiet("d4", "f5")));
        assert!(board.is_pseudo_legal(&takes("d4", "e6", Piece::Pawn)));
    }

    /// A pawn push turns on squares the move itself never names.
    #[test]
    fn refuses_a_push_the_position_does_not_allow() {
        let board =
            Board::from_fen("rnbqkbnr/pppppppp/8/8/8/5N2/PPPPPPPP/RNBQKB1R w KQkq - 0 1").unwrap();
        // the knight on f3 blocks both the single and the double push
        assert!(!board.is_pseudo_legal(&quiet("f2", "f3")));
        assert!(!board.is_pseudo_legal(&quiet("f2", "f4")));
        // its neighbour is clear
        assert!(board.is_pseudo_legal(&quiet("e2", "e4")));

        // a pawn that has already moved cannot double push again
        let moved =
            Board::from_fen("rnbqkbnr/pppppppp/8/8/8/4P3/PPPP1PPP/RNBQKBNR w KQkq - 0 2").unwrap();
        assert!(!moved.is_pseudo_legal(&quiet("e3", "e5")));
        assert!(moved.is_pseudo_legal(&quiet("e3", "e4")));
    }
}

#[cfg(test)]
mod evasions {
    use super::Board;
    use pretty_assertions::assert_eq;

    /// Everything the filter kept that was not the king moving, by name.
    fn answers(board: &Board) -> Vec<String> {
        let king = board.king_index(board.active_color);
        let mut named: Vec<String> = board
            .evasions()
            .iter()
            .filter(|m| m.from != king)
            .map(|m| m.to_string())
            .collect();
        named.sort();
        named
    }

    #[test]
    fn a_double_check_leaves_only_king_moves() {
        // the knight on f6 and the rook on e1 both check; black has a rook
        // and a pawn with moves of their own for the filter to drop
        let board = Board::from_fen("r3k3/7p/5N2/8/8/8/8/4R1K1 b - - 0 1").unwrap();
        assert_eq!(answers(&board), Vec::<String>::new());
        assert!(
            board.evasions().len() < board.generate_moves().len(),
            "the filter dropped nothing"
        );
    }

    #[test]
    fn a_slider_check_may_be_taken_or_blocked() {
        // the rook on e1 checks up the file: the rook on a1 can take it and
        // the knight can block at e2 or e6
        let board = Board::from_fen("4k3/8/8/8/3n4/8/8/r3R1K1 b - - 0 1").unwrap();
        assert_eq!(answers(&board), vec!["a1e1", "d4e2", "d4e6"]);
    }
}

#[cfg(test)]
mod random_games {
    use super::{Board, fens};
    use proptest::prelude::*;

    /// Starts with different machinery in reach: castling, a tactical
    /// middlegame, a bare endgame and promotions.
    const STARTS: [&str; 4] = [
        fens::START,
        fens::KIWIPETE,
        fens::PAWN_ENDGAME,
        fens::PROMOTIONS,
    ];

    proptest! {
        /// Play a random line, checking every ply against a recompute, then
        /// unmake the whole line. The same walk sweeps is_pseudo_legal and
        /// the evasion filter.
        #[test]
        fn a_random_line_stays_in_step_and_unmakes_exactly(
            start in prop::sample::select(&STARTS[..]),
            picks in prop::collection::vec(any::<prop::sample::Index>(), 0..120),
        ) {
            let mut board = Board::from_fen(start).unwrap();
            let mut line = Vec::new();
            for pick in picks {
                let moves = board.generate_moves();
                if moves.is_empty() {
                    break;
                }
                for m in &moves {
                    prop_assert_eq!(
                        board.is_pseudo_legal(m),
                        !m.castle,
                        "is_pseudo_legal disagrees about {}",
                        m
                    );
                }
                // a legal evasion dropped would read as a mate to the search
                if board.in_check() {
                    let kept = board.evasions();
                    for m in &moves {
                        if !kept.contains(m) {
                            prop_assert!(
                                !board.make_move(m),
                                "the filter dropped a legal evasion {}",
                                m
                            );
                        }
                    }
                }
                let before = board.clone();
                let play = moves[pick.index(moves.len())];
                if board.make_move(&play) {
                    super::in_step::prop_assert_in_step(&board).map_err(|e| {
                        TestCaseError::fail(format!("out of step after {}: {:?}", play, e))
                    })?;
                    line.push(before);
                } else {
                    prop_assert_eq!(&board, &before, "a refused {} left a trace", play);
                }
            }
            for before in line.iter().rev() {
                board.undo_move();
                prop_assert_eq!(&board, before, "unmaking did not restore the position");
            }
        }
    }
}

#[cfg(test)]
mod between {
    use super::{ATTACK_MASKS, BETWEEN, MAGIC};
    use crate::bitboard::BitBoard;
    use pretty_assertions::assert_eq;

    /// The table used to be built by probing the magic tables with only the
    /// two endpoints occupied; the ray walk has to answer identically for
    /// every pair.
    #[test]
    fn a_ray_walk_finds_what_the_sliders_do() {
        let magic = &MAGIC;
        for a in 0..64u8 {
            for b in 0..64u8 {
                let mut probed = 0u64;
                if a != b {
                    let ends = (1u64 << a) | (1u64 << b);
                    if ATTACK_MASKS.straight[a as usize].is_bit_set(b) {
                        probed =
                            magic.get_straight_move(a, ends) & magic.get_straight_move(b, ends);
                    } else if ATTACK_MASKS.diagonal[a as usize].is_bit_set(b) {
                        probed =
                            magic.get_diagonal_move(a, ends) & magic.get_diagonal_move(b, ends);
                    }
                }
                assert_eq!(
                    BETWEEN[a as usize][b as usize], probed,
                    "between {} and {}",
                    a, b
                );
            }
        }
    }
}

#[cfg(test)]
mod see {
    use super::{Board, Color, Piece, Play, SEE_VALUES, behind, play_named};
    use pretty_assertions::assert_eq;

    /// Every capture in every position of the three suites, and in every
    /// position one capture on from each: the answer `see` reads off its
    /// exits and its table is the swap walked.
    #[test]
    fn the_table_and_the_exits_agree_with_the_walk() {
        let suites = [
            include_str!("../bench.epd"),
            include_str!("../tactics.epd"),
            include_str!("../strategy.epd"),
        ];
        let mut compared = 0;
        let mut compare = |board: &Board| {
            for m in board
                .generate_moves()
                .iter()
                .filter(|m| m.capture.is_some())
            {
                assert_eq!(board.see(m), board.swap_walk(m), "{} {m:?}", board.to_fen());
                compared += 1;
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
            compare(&board);
            for m in board
                .generate_moves()
                .iter()
                .filter(|m| m.capture.is_some())
            {
                if board.make_move(m) {
                    compare(&board);
                    board.undo_move();
                }
            }
        }
        assert!(compared > 20_000, "only {compared} captures were compared");
    }

    fn see_of(fen: &str, name: &str) -> i32 {
        let board = Board::from_fen(fen).unwrap();
        board.see(&play_named(&board, name))
    }

    #[test]
    fn a_hanging_piece_is_won_outright() {
        assert_eq!(see_of("4k3/8/8/4p3/8/5N2/8/4K3 w - - 0 1", "f3e5"), 100);
    }

    #[test]
    fn a_defended_pawn_costs_the_rook_that_takes_it() {
        assert_eq!(see_of("4k3/8/4p3/3p4/8/8/8/3RK3 w - - 0 1", "d1d5"), -400);
    }

    /// The rook takes a defended queen and is taken back: queen for rook,
    /// not the queen outright.
    #[test]
    fn a_won_piece_is_still_recaptured() {
        assert_eq!(see_of("3r3k/3q4/8/8/8/8/8/3R3K w - - 0 1", "d1d7"), 400);
    }

    /// Doubled rooks against a defended pawn: without the x-ray the capture
    /// would read as losing the rook.
    #[test]
    fn a_rook_behind_the_capturing_rook_joins_the_exchange() {
        assert_eq!(see_of("3rk3/8/8/3p4/8/8/3R4/3R2K1 w - - 0 1", "d2d5"), 100);
    }

    /// The pawn is defended twice: pressing on with the bishop only feeds
    /// the second defender, so the swap stops at knight for pawn.
    #[test]
    fn the_swap_stops_rather_than_feed_the_second_defender() {
        assert_eq!(
            see_of("4k3/8/3p1p2/4p3/8/5N2/1B6/4K3 w - - 0 1", "f3e5"),
            -200
        );
    }

    /// Plain and defended cases, then a rook backing the capture through
    /// the square the taken pawn left.
    #[test]
    fn en_passant_opens_the_taken_pawns_square() {
        assert_eq!(see_of("4k3/8/8/3pP3/8/8/8/4K3 w - d6 0 1", "e5d6"), 100);
        assert_eq!(see_of("4k3/2p5/8/3pP3/8/8/8/4K3 w - d6 0 1", "e5d6"), 0);
        assert_eq!(see_of("4k3/2p5/8/3pP3/8/8/8/3RK3 w - d6 0 1", "e5d6"), 100);
    }

    /// The queen that appears is counted as the pawn it was, so the knight
    /// takes it back at a pawn's price: rook for pawn.
    #[test]
    fn a_promoting_capture_values_the_piece_taken() {
        assert_eq!(see_of("r3k3/1Pn5/8/8/8/8/8/4K3 w - - 0 1", "b7a8q"), 400);
    }

    /// Every ray from e4 is a chain of one colour's sliders and the knights
    /// stand on every square they can, so thirty five pieces bear on the
    /// pawn, more than the swap has slots for. `from_fen` accepts the
    /// position, and the swap used to write past its buffer pricing it.
    #[test]
    fn a_swap_with_more_attackers_than_slots_ends_at_the_last_slot() {
        let fen = "b3R2K/1b2R2B/2bnRnB1/2nbRBn1/rrrrpRRR/2NbrBN1/2bNrNB1/kb2r2B w - - 0 1";
        let board = Board::from_fen(fen).unwrap();
        let e4 = play_named(&board, "f4e4").to;
        let mut joining = 0;
        let mut occupied = board.white | board.black;
        // the pieces that bear on the square once those ahead of them leave
        while board.attackers_to(e4, occupied) != 0 {
            let piece = board.attackers_to(e4, occupied);
            occupied &= !(piece & piece.wrapping_neg());
            joining += 1;
        }
        assert!(joining > 32, "only {} pieces join the swap", joining);
        for m in &board.generate_captures() {
            assert_eq!(board.see(m), board.swap_walk(m), "{}", m);
        }
    }

    /// With a second rook behind the first the king cannot legally take, so
    /// the pawn is simply won; without it the same capture loses the rook.
    #[test]
    fn a_king_capture_ends_the_sequence() {
        assert_eq!(see_of("8/8/2k5/3p4/8/8/3R4/3R2K1 w - - 0 1", "d2d5"), 100);
        assert_eq!(see_of("8/8/2k5/3p4/8/8/3R4/6K1 w - - 0 1", "d2d5"), -400);
    }

    /// The model `see` answers within, played out in full with free choice
    /// of attacker, where `see` commits to the least valuable: agreement
    /// says the commitment loses nothing.
    fn exhaustive(board: &Board, target: u8, occupied: u64, on_square: Piece, side: Color) -> i32 {
        let side_mask = match side {
            Color::White => board.white,
            Color::Black => board.black,
        };
        let mut set = board.attackers_to(target, occupied) & side_mask;
        let mut best = 0;
        while set != 0 {
            let bit = set & set.wrapping_neg();
            set &= set - 1;
            let value = if matches!(on_square, Piece::King) {
                SEE_VALUES[Piece::King as usize]
            } else {
                let piece = board
                    .get_piece_index(bit.trailing_zeros() as u8)
                    .expect("an attacker stands on its square");
                SEE_VALUES[on_square as usize]
                    - exhaustive(board, target, occupied & !bit, piece, !side)
            };
            best = best.max(value);
        }
        best
    }

    /// `see`'s setup verbatim, handing the first exchange to `exhaustive`.
    fn exhaustive_see(board: &Board, m: &Play) -> i32 {
        let victim = m.capture.expect("only captures are priced");
        let mut occupied = (board.white | board.black) & !(1u64 << m.from);
        if m.en_passant {
            occupied &= !(1u64 << behind(m.to, board.active_color));
        }
        let mover = board
            .get_piece_index(m.from)
            .expect("a capture moves a piece of ours");
        SEE_VALUES[victim as usize] - exhaustive(board, m.to, occupied, mover, !board.active_color)
    }

    fn walk(board: &mut Board, depth: usize, priced: &mut usize) {
        let moves = board.generate_moves();
        for m in &moves {
            if m.capture.is_some() {
                assert_eq!(
                    board.see(m),
                    exhaustive_see(board, m),
                    "{} in {}",
                    m,
                    board.to_fen()
                );
                *priced += 1;
            }
        }
        if depth == 0 {
            return;
        }
        for m in &moves {
            if board.make_move(m) {
                walk(board, depth - 1, priced);
                board.undo_move();
            }
        }
    }

    /// Every capture two plies deep from the core positions and the two
    /// perft positions thick with captures, priced both ways.
    #[test]
    fn the_swap_agrees_with_an_exhaustive_negamax() {
        let mut priced = 0;
        for fen in super::fens::CORE
            .iter()
            .chain([super::fens::KIWIPETE, super::fens::PROMOTIONS].iter())
        {
            let mut board = Board::from_fen(fen).unwrap();
            walk(&mut board, 2, &mut priced);
        }
        assert!(priced > 2000, "only {} captures priced", priced);
    }
}

#[cfg(test)]
mod play_by_name {
    use super::fens;
    use super::play_named;
    use super::{Board, Color, Unplayable};
    use pretty_assertions::assert_eq;

    /// Why the move of this name is refused on this board, having checked
    /// that the refusal left every field of the board as it was.
    fn refused_on(board: &mut Board, name: &str) -> Unplayable {
        let before = board.clone();
        let why = board.play_by_name(name).expect_err("the move was played");
        assert_eq!(*board, before, "{} moved the board", name);
        why
    }

    fn refused(fen: &str, name: &str) -> Unplayable {
        refused_on(&mut Board::from_fen(fen).unwrap(), name)
    }

    /// The board after the moves of a line, each played by name.
    fn after(line: &[&str]) -> Board {
        let mut board = Board::new();
        for name in line {
            assert_eq!(board.play_by_name(name), Ok(()), "{}", name);
        }
        board
    }

    /// The board after the move of this name, held to the one `make_move`
    /// gives for the same move.
    fn played(fen: &str, name: &str) -> Board {
        let mut by_name = Board::from_fen(fen).unwrap();
        let mut made = by_name.clone();
        let play = play_named(&made, name);
        assert!(made.make_move(&play));
        assert_eq!(by_name.play_by_name(name), Ok(()));
        assert_eq!(by_name, made);
        by_name
    }

    #[test]
    fn a_name_no_move_has_is_refused() {
        assert_eq!(refused(fens::START, "e2e5"), Unplayable::NoSuchMove);
        assert_eq!(refused(fens::START, "wibble"), Unplayable::NoSuchMove);
    }

    #[test]
    fn a_move_of_the_side_not_to_move_is_refused() {
        assert_eq!(refused(fens::START, "e7e5"), Unplayable::NoSuchMove);
    }

    #[test]
    fn a_name_plays_this_boards_move_and_not_another_positions() {
        // e2a6 is a bishop taking a bishop in kiwipete and a quiet bishop
        // move here, so the two moves of that name differ in their capture
        let quiet = "4k3/8/8/8/8/8/4B3/4K3 w - - 0 1";
        let elsewhere = play_named(&Board::from_fen(fens::KIWIPETE).unwrap(), "e2a6");
        let here = play_named(&Board::from_fen(quiet).unwrap(), "e2a6");
        assert!(elsewhere.capture.is_some());
        assert_eq!(here.capture, None);
        played(quiet, "e2a6");
    }

    #[test]
    fn a_move_already_played_is_refused_and_changes_nothing() {
        let mut board = after(&["e2e4"]);
        assert_eq!(refused_on(&mut board, "e2e4"), Unplayable::NoSuchMove);
    }

    #[test]
    fn a_pinned_pawn_is_refused_after_a_line_and_changes_nothing() {
        // c2c3 blocked the bishop's check, and c3c4 steps off its line
        let mut board = after(&["e2e4", "e7e5", "d2d4", "f8b4", "c2c3", "g8f6"]);
        assert_eq!(
            refused_on(&mut board, "c3c4"),
            Unplayable::LeavesKingInCheck
        );
    }

    #[test]
    fn a_pinned_piece_leaving_its_line_is_refused() {
        // white's queen is pinned to the king by the rook on e8
        assert_eq!(
            refused("4r1k1/8/8/8/8/8/4Q3/4K3 w - - 0 1", "e2a6"),
            Unplayable::LeavesKingInCheck
        );
    }

    #[test]
    fn a_move_that_ignores_a_check_is_refused_as_leaving_the_king_in_check() {
        // the bishop on b4 checks the king, and a2a3 is still a move here
        // because the lookup reads the whole pseudo legal list
        let checked = "rnbqk1nr/pppp1ppp/8/4p3/1b1PP3/8/PPP2PPP/RNBQKBNR w KQkq - 1 3";
        assert_eq!(refused(checked, "a2a3"), Unplayable::LeavesKingInCheck);
    }

    #[test]
    fn a_move_is_played_as_make_move_plays_it() {
        let board = played(fens::START, "e2e4");
        assert_eq!(board.active_color(), Color::Black);
    }

    #[test]
    fn a_castle_an_en_passant_and_a_promotion_are_played_by_name() {
        // each checked to be the kind of move it is named for before it is
        // played; the castle is the kind `is_pseudo_legal` refuses
        let castle = Board::from_fen(fens::KIWIPETE).unwrap();
        assert!(play_named(&castle, "e1g1").castle);
        played(fens::KIWIPETE, "e1g1");

        let en_passant = "rnbqkbnr/ppp1pppp/8/8/3pP3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1";
        assert!(play_named(&Board::from_fen(en_passant).unwrap(), "d4e3").en_passant);
        played(en_passant, "d4e3");

        let promotion = Board::from_fen(fens::PROMOTIONS).unwrap();
        assert!(play_named(&promotion, "d7c8q").promote.is_some());
        played(fens::PROMOTIONS, "d7c8q");
    }

    #[test]
    fn a_promotion_named_in_upper_case_is_the_same_move() {
        // the protocol writes the piece in lower case and some interfaces
        // send it in upper; refused, the engine would stay a move behind
        let lower = played(fens::PROMOTIONS, "d7c8q");
        let upper = played(fens::PROMOTIONS, "d7c8Q");
        assert_eq!(lower, upper);
        assert_ne!(lower, played(fens::PROMOTIONS, "d7c8N"));
    }
}

#[cfg(test)]
mod gives_check {
    use super::{Board, Play, fens, play_named};

    /// What each claim is held to: the check the board maintains once the
    /// move is made. `None` for a move `make_move` refuses.
    fn made(board: &mut Board, m: &Play) -> Option<bool> {
        if board.make_move(m) {
            let checked = board.in_check();
            board.undo_move();
            Some(checked)
        } else {
            None
        }
    }

    /// Every legal move of every position reached, claimed before the move
    /// is made and held to the made board's answer.
    fn walk(board: &mut Board, depth: usize, asked: &mut usize, checks: &mut usize) {
        let moves = board.generate_moves();
        for m in &moves {
            let claimed = board.gives_check(m);
            if let Some(truth) = made(board, m) {
                assert_eq!(claimed, truth, "{} in {}", m, board.to_fen());
                *asked += 1;
                *checks += usize::from(truth);
            }
        }
        if depth == 0 {
            return;
        }
        for m in &moves {
            if board.make_move(m) {
                walk(board, depth - 1, asked, checks);
                board.undo_move();
            }
        }
    }

    /// The oracle over played positions, two plies deep.
    #[test]
    fn the_claim_agrees_with_making_the_move() {
        let mut asked = 0;
        let mut checks = 0;
        for fen in fens::CORE
            .iter()
            .chain([fens::KIWIPETE, fens::PROMOTIONS].iter())
        {
            let mut board = Board::from_fen(fen).unwrap();
            walk(&mut board, 2, &mut asked, &mut checks);
        }
        assert!(asked > 50_000, "only {} moves asked", asked);
        assert!(checks > 500, "only {} checks met", checks);
    }

    /// The same oracle over positions nobody played to, from the parser's
    /// own generator on the deterministic runner, one ply deep.
    ///
    /// The castle and en passant fields are dropped before parsing: against
    /// a random placement either can license a move that corrupts the
    /// board. Castling and en passant are covered by the played walk above
    /// and the named cases below.
    #[test]
    fn the_claim_agrees_on_a_generated_corpus() {
        use proptest::strategy::{Strategy, ValueTree};
        use proptest::test_runner::TestRunner;
        let mut runner = TestRunner::deterministic();
        let strategy = super::fen_parsing::well_formed_fen();
        let mut positions = 0;
        let mut asked = 0;
        let mut checks = 0;
        for _ in 0..400 {
            let fen = strategy.new_tree(&mut runner).unwrap().current();
            let mut fields: Vec<&str> = fen.split(' ').collect();
            fields[2] = "-";
            fields[3] = "-";
            let fen = fields.join(" ");
            if let Ok(mut board) = Board::from_fen(&fen) {
                positions += 1;
                walk(&mut board, 1, &mut asked, &mut checks);
            }
        }
        assert!(positions > 50, "only {} fens parsed", positions);
        assert!(asked > 50_000, "only {} moves asked", asked);
        assert!(checks > 500, "only {} checks met", checks);
    }

    fn claims(fen: &str, name: &str) -> bool {
        let board = Board::from_fen(fen).unwrap();
        let play = play_named(&board, name);
        let claimed = board.gives_check(&play);
        let mut board = board;
        assert_eq!(
            Some(claimed),
            made(&mut board, &play),
            "the claim for {} in {} disagrees with making it",
            name,
            fen
        );
        claimed
    }

    /// The cases with machinery of their own, named so a failure says which
    /// rule broke. Each is also held to the made board, so a wrong
    /// expectation here cannot stand.
    #[test]
    fn a_direct_check_is_seen_from_the_destination() {
        assert!(claims("3k4/8/8/8/8/8/8/R4K2 w - - 0 1", "a1d1"));
        assert!(!claims("3k4/8/8/8/8/8/8/R4K2 w - - 0 1", "a1b1"));
        // the rook lands on the file by taking the pawn that blocked it
        assert!(claims("3k4/8/8/3p4/8/8/8/3R1K2 w - - 0 1", "d1d5"));
        assert!(claims("8/8/8/2k5/8/8/1P6/4K3 w - - 0 1", "b2b4"));
        assert!(!claims("8/8/8/2k5/8/8/1P6/4K3 w - - 0 1", "b2b3"));
    }

    #[test]
    fn a_discovered_check_is_seen_through_the_vacated_square() {
        // the knight leaves the rook's file, and from f6 checks on its own
        // besides
        assert!(claims("4k3/8/8/8/4N3/8/8/4RK2 w - - 0 1", "e4f6"));
        assert!(claims("4k3/8/8/8/4N3/8/8/4RK2 w - - 0 1", "e4c3"));
        assert!(claims("4k3/8/8/8/4N3/8/8/5K2 w - - 0 1", "e4f6"));
        assert!(!claims("4k3/8/8/8/4N3/8/8/5K2 w - - 0 1", "e4c3"));
    }

    #[test]
    fn a_promotion_checks_as_the_piece_it_becomes() {
        let fen = "4k3/P7/8/8/8/8/8/4K3 w - - 0 1";
        assert!(claims(fen, "a7a8q"));
        assert!(claims(fen, "a7a8r"));
        assert!(!claims(fen, "a7a8b"));
        assert!(!claims(fen, "a7a8n"));
    }

    #[test]
    fn a_castle_checks_with_the_rook() {
        assert!(claims("5k2/8/8/8/8/8/8/4K2R w K - 0 1", "e1g1"));
        assert!(!claims("k7/8/8/8/8/8/8/4K2R w K - 0 1", "e1g1"));
        assert!(claims("3k4/8/8/8/8/8/8/R3K3 w Q - 0 1", "e1c1"));
        assert!(!claims("2k5/8/8/8/8/8/8/R3K3 w Q - 0 1", "e1c1"));
    }

    #[test]
    fn en_passant_vacates_both_squares_at_once() {
        // the rook's line runs through both the capturer's square and the
        // taken pawn's; the plain push empties only the first
        assert!(claims("8/8/8/1k2pP1R/8/8/8/4K3 w - e6 0 1", "f5e6"));
        assert!(!claims("8/8/8/1k2pP1R/8/8/8/4K3 w - e6 0 1", "f5f6"));
        // the bishop's diagonal runs through the taken pawn alone
        assert!(claims("1k6/8/8/3Pp3/8/8/7B/4K3 w - e6 0 1", "d5e6"));
        // and a direct check, the pawn landing beside the king
        assert!(claims("8/2k5/8/3pP3/8/8/8/4K3 w - d6 0 1", "e5d6"));
    }
}

#[cfg(test)]
mod pawn_spans {
    use super::{ATTACK_MASKS, Color, pawn_attacks};
    use pretty_assertions::assert_eq;

    /// The shifts have to answer what the masks generation reads say. The
    /// span of a white pawn on a square is the mask of the black pawns that
    /// could attack it.
    #[test]
    fn the_pawn_span_is_what_the_attack_masks_hold() {
        for square in 0..64u8 {
            let pawn = 1u64 << square;
            assert_eq!(
                pawn_attacks(pawn, Color::White),
                ATTACK_MASKS.black_pawns[square as usize],
                "a white pawn on {}",
                square
            );
            assert_eq!(
                pawn_attacks(pawn, Color::Black),
                ATTACK_MASKS.white_pawns[square as usize],
                "a black pawn on {}",
                square
            );
        }
    }
}

#[cfg(test)]
mod evasion_targets {
    use super::fens;
    use super::{Board, MoveList};
    use pretty_assertions::assert_eq;

    /// Positions with a piece able to reach a square the target mask must
    /// refuse. A case with nothing to refuse passes whatever the mask says,
    /// which is how an earlier double check here let a mask missing its
    /// double check rule through.
    const IN_CHECK: &[(&str, &str)] = &[
        // the only block a pawn can reach is b4, two squares ahead: masking
        // the step the two pushes share would lose b2b4
        ("double push blocks", "4k3/8/8/b7/8/8/1P6/4K3 w - - 0 1"),
        ("knight check", "4k3/8/8/8/8/5n2/8/4K3 w - - 0 1"),
        // the queen can take the rook, which answers one check and not the
        // other, so a mask that read only the first checker would keep it
        ("double check", "4k3/8/8/8/8/5n2/4r3/R2QK2R w KQ - 0 1"),
        ("pawn check", "4k3/8/8/8/8/8/3p4/4K3 w - - 0 1"),
        ("promotion blocks", "r3K3/2P5/8/8/8/8/8/7k w - - 0 1"),
        (
            "promotion takes the checker",
            "r3K3/1P6/8/8/8/8/8/7k w - - 0 1",
        ),
        // the checking pawn is the one taken en passant, which the mask
        // does not examine
        (
            "en passant takes the checker",
            "4k3/8/8/3pP3/4K3/8/8/8 w - d6 0 1",
        ),
        // an en passant that answers nothing, kept unexamined all the same
        // and refused by make_move
        (
            "en passant answers nothing",
            "4k3/8/8/3pP3/8/6b1/8/3RK3 w - d6 0 1",
        ),
    ];

    /// The masked generator and the filter it replaced, on one position.
    fn both_ways(board: &Board) -> (MoveList, MoveList) {
        let masked = board.evasions();
        let mut filtered = board.generate_moves();
        if board.in_check() {
            board.retain_evasions(&mut filtered);
        }
        (masked, filtered)
    }

    /// Every position in check that a walk of `depth` plies reaches, handed
    /// to `visit`.
    fn walk(board: &mut Board, depth: u8, visit: &mut impl FnMut(&Board)) {
        if board.in_check() {
            visit(board);
        }
        if depth == 0 {
            return;
        }
        for m in board.generate_moves() {
            if board.make_move(&m) {
                walk(board, depth - 1, visit);
                board.undo_move();
            }
        }
    }

    #[test]
    fn the_masked_generator_keeps_what_the_filter_kept() {
        for (name, fen) in IN_CHECK {
            let board = Board::from_fen(fen).unwrap();
            assert!(board.in_check(), "{name} is not a position in check");
            let (masked, filtered) = both_ways(&board);
            assert_eq!(masked, filtered, "{name}: {fen}");
        }

        // and over every position in check a short walk reaches
        let mut seen = 0;
        for fen in fens::CORE
            .iter()
            .chain([fens::KIWIPETE, fens::PROMOTIONS].iter())
        {
            let mut board = Board::from_fen(fen).unwrap();
            let mut checked = Vec::new();
            walk(&mut board, 3, &mut |b| checked.push(b.to_fen()));
            for position in &checked {
                let board = Board::from_fen(position).unwrap();
                let (masked, filtered) = both_ways(&board);
                assert_eq!(masked, filtered, "{position}");
            }
            seen += checked.len();
        }
        assert!(seen > 200, "the walk reached only {seen} positions");

        // the walk reaches no double check, no en passant in check and no
        // promotion that answers one, so the named cases have to carry
        // those three
        let mut doubles = 0;
        let mut passing = 0;
        let mut promotions = 0;
        for (_, fen) in IN_CHECK {
            let board = Board::from_fen(fen).unwrap();
            doubles += usize::from(board.checkers.count_ones() > 1);
            passing += usize::from(board.en_passant.is_some());
            promotions += board
                .evasions()
                .iter()
                .filter(|m| m.promote.is_some())
                .count();
        }
        assert!(doubles > 0, "no double check among the named cases");
        assert!(passing > 0, "no en passant among the named cases");
        assert!(promotions > 0, "no promotion answers a check");
    }

    #[test]
    fn out_of_check_the_evasions_are_the_whole_list() {
        for fen in fens::CORE {
            let board = Board::from_fen(fen).unwrap();
            assert!(!board.in_check(), "{fen} is in check");
            assert_eq!(board.evasions(), board.generate_moves(), "{fen}");
        }
    }
}

#[cfg(test)]
mod drawn_by_material {
    use super::{A1, B1, Board, LIGHT_SQUARES};
    use pretty_assertions::assert_eq;

    /// The same position with a named side to move: the rule reads the
    /// material alone, so both sides are asked of every case.
    fn to_move(fen: &str, side: char) -> String {
        let mut fields = fen.split(' ');
        let board = fields.next().unwrap();
        let _ = fields.next();
        let rest: Vec<&str> = fields.collect();
        format!("{} {} {}", board, side, rest.join(" "))
    }

    /// The colour mirror: ranks reversed and piece cases swapped. A vertical
    /// flip puts every bishop on the other square colour, which a rule that
    /// named light or dark rather than agreement on one would fail. The
    /// fields after the side to move are carried over, so no fen here holds
    /// a castling right or an en passant square.
    fn mirrored(fen: &str) -> String {
        let mut fields = fen.split(' ');
        let board = fields.next().unwrap();
        let side = fields.next().unwrap();
        let rest: Vec<&str> = fields.collect();
        assert_eq!(rest[0], "-", "the mirror does not move castling rights");
        let swap = |c: char| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c.to_ascii_uppercase()
            }
        };
        let ranks: Vec<String> = board
            .split('/')
            .rev()
            .map(|rank| rank.chars().map(swap).collect())
            .collect();
        format!("{} {} {}", ranks.join("/"), side, rest.join(" "))
    }

    /// Every signature the rule names and every near neighbour it leaves
    /// out. Nothing else pins these: the evaluation and search tests would
    /// pass on a rule that answered one signature too many.
    #[test]
    fn material_that_cannot_mate_is_drawn_and_material_that_can_is_not() {
        for (fen, drawn, why) in [
            ("4k3/8/8/8/8/8/8/4K3 w - - 0 1", true, "two bare kings"),
            ("4k3/8/8/8/8/8/8/4K1N1 w - - 0 1", true, "a lone knight"),
            ("4k3/8/8/8/8/8/8/4KB2 w - - 0 1", true, "a lone bishop"),
            (
                "4k3/8/8/8/8/8/8/4K1NN w - - 0 1",
                true,
                "two knights, which cannot force mate",
            ),
            (
                "4k3/8/8/8/8/B7/8/2B1K3 w - - 0 1",
                true,
                "a bishop pair on one colour",
            ),
            (
                "3bk3/8/8/8/8/8/8/2B1K3 w - - 0 1",
                true,
                "a bishop each, both on one colour",
            ),
            (
                "3bk3/8/8/8/8/B7/8/2B1K3 w - - 0 1",
                true,
                "three bishops, all on one colour",
            ),
            // a pawn keeps the rule off: KBvKP is usually drawn and KNNvKP
            // is sometimes won
            (
                "4k3/8/8/4p3/8/8/8/4K1N1 w - - 0 1",
                false,
                "a knight and a pawn",
            ),
            (
                "4k3/8/8/4p3/8/8/8/4KB2 w - - 0 1",
                false,
                "a bishop and a pawn",
            ),
            (
                "4k3/8/8/4p3/8/8/8/4K1NN w - - 0 1",
                false,
                "two knights and a pawn",
            ),
            (
                "4k3/8/8/8/8/8/8/2B1KB2 w - - 0 1",
                false,
                "a bishop pair on opposite colours, which mates",
            ),
            (
                "2b1k3/8/8/8/8/8/8/2B1K3 w - - 0 1",
                false,
                "a bishop each on opposite colours",
            ),
            // drawn in practice and outside the rule
            ("4k1n1/8/8/8/8/8/8/4K1N1 w - - 0 1", false, "a knight each"),
            (
                "4k1n1/8/8/8/8/8/8/4KB2 w - - 0 1",
                false,
                "a bishop against a knight",
            ),
            (
                "4k3/8/8/8/8/8/8/4KBN1 w - - 0 1",
                false,
                "a bishop and a knight",
            ),
            // what a promotion can make, which the rule does not reach
            (
                "4k3/8/8/8/8/8/8/3NK1NN w - - 0 1",
                false,
                "three knights, which mate",
            ),
            (
                "4k1n1/8/8/8/8/8/8/4K1NN w - - 0 1",
                false,
                "two knights against one",
            ),
            ("4k3/8/8/8/8/8/8/4K2R w - - 0 1", false, "a rook"),
            ("4k3/8/8/8/8/8/8/4K2Q w - - 0 1", false, "a queen"),
        ] {
            for fen in [fen.to_string(), mirrored(fen)] {
                for side in ['w', 'b'] {
                    let fen = to_move(&fen, side);
                    let board = Board::from_fen(&fen).unwrap();
                    assert_eq!(board.drawn_by_material(), drawn, "{} is {}", fen, why);
                }
            }
        }
    }

    #[test]
    fn the_start_position_is_not_drawn() {
        assert!(!Board::default().drawn_by_material());
    }

    /// a1 is dark and b1 is light, which is what a reader checks the
    /// constant by; the walk says the other sixty two agree.
    #[test]
    fn the_light_squares_are_the_squares_whose_file_and_rank_disagree() {
        assert_eq!(LIGHT_SQUARES & (1 << A1), 0, "a1 is dark");
        assert_ne!(LIGHT_SQUARES & (1 << B1), 0, "b1 is light");
        for square in 0..64u64 {
            let light = (square % 8 + square / 8) % 2 == 1;
            assert_eq!(
                LIGHT_SQUARES & (1 << square) != 0,
                light,
                "square {}",
                square
            );
        }
    }
}
