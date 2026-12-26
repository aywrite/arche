// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

use crate::misc::Color;
use crate::misc::Piece;

/// Flip a table top to bottom, so that a table written with the eighth rank
/// first reads correctly for a board that indexes a1 as zero.
const fn mirror(array: &[i16; 64]) -> [i16; 64] {
    let mut mirrored: [i16; 64] = [0; 64];
    let mut rank = 0;
    while rank < 8 {
        let mut file = 0;
        while file < 8 {
            mirrored[rank * 8 + file] = array[(7 - rank) * 8 + file];
            file += 1;
        }
        rank += 1;
    }
    mirrored
}

/// Both halves of a tapered score in one word: the midgame value in the low
/// sixteen bits and the endgame value in the high ones, so summing a boardful
/// is one add rather than two. A negative midgame value borrows from the
/// endgame half, which `eg_value` undoes by adding the borrow back before it
/// shifts. Negating the sum negates both halves, so the accumulator subtracts
/// a black piece packed.
///
/// The halves are only independent while each stays inside an `i16`, which
/// `a_boardful_stays_inside_the_packed_halves` holds a boardful to.
pub const fn pack(mg: i16, eg: i16) -> i32 {
    ((eg as i32) << 16) + mg as i32
}

/// The midgame half, which is the low bits as they stand.
#[inline]
pub const fn mg_value(score: i32) -> i32 {
    score as u16 as i16 as i32
}

/// The endgame half, taken after adding back what a negative midgame half
/// borrowed from it.
#[inline]
pub const fn eg_value(score: i32) -> i32 {
    ((score as u32).wrapping_add(0x8000) >> 16) as u16 as i16 as i32
}

/// One table's worth of the two phases packed together.
const fn packed(mg: [i16; 64], eg: [i16; 64]) -> [i32; 64] {
    let mut out: [i32; 64] = [0; 64];
    let mut i = 0;
    while i < 64 {
        out[i] = pack(mg[i], eg[i]);
        i += 1;
    }
    out
}

// These started as https://www.chessprogramming.org/Simplified_Evaluation_Function
// and were fitted from there. The first fit's ridge pulled toward the page's
// numbers rather than toward zero, and each refit's pulls toward the weights
// it replaces.
//
// They are written the way the page prints them, eighth rank first, so the
// first entry is a8 and the last h1. The board counts a1 as index zero, which
// is why black takes the tables as written and white takes them mirrored.
//
// Refitted 2026-09-26 over 59,049 archived strength-run games at 10+0.1,
// 3,372,298 quiet rows extracted at 54d85b9, with every weight but material
// fitted at once: these tables and the four leaf terms the evaluation had
// then, at a ridge of 1e-7 toward the weights these replace. Every table but
// the king's midgame one is folded left to right; castling is not mirrored,
// so that one is not. Five fold cross validation with whole pairs of games held
// out scores 0.083124 at the weights these replace and 0.082291 at these,
// -0.000832 against a standard error of 0.000040 over pairs. No sealed group
// was opened. The fit before this one, over 1,812 games, is 96bad35.
// Material was held at its shipped values because the delta margin in
// quiescence reads it, and moving it would change the search tree for a
// reason that is not the evaluation's accuracy.
//
// The tests below pin the shapes rather than the entries.

#[rustfmt::skip]
const PAWNS: [i16; 64] = [
       0,    0,    0,    0,    0,    0,    0,    0,
     -80,  -50,  -58,  -62,  -57,   22,  -50,  -44,
     -98,  -99,  -57,  -78,  -60,  -45,  -22, -103,
     -85,  -99,  -75,  -76,  -17,  -84,  -48,  -91,
     -97,  -78,  -73,  -76,  -67,  -61,  -54,  -90,
     -95,  -81,  -88,  -70,  -85,  -89,  -71,  -86,
    -100,  -77,  -81, -102,  -90,  -90,  -75,  -95,
       0,    0,    0,    0,    0,    0,    0,    0,
];

#[rustfmt::skip]
const KNIGHTS: [i16; 64] = [
    -296, -326, -278, -311, -257, -263, -264, -364,
    -290, -302, -274, -245, -271, -246, -304, -292,
    -283, -245, -239, -253, -226, -268, -261, -323,
    -258, -279, -266, -279, -264, -280, -283, -295,
    -270, -278, -268, -275, -274, -279, -290, -282,
    -280, -264, -287, -273, -277, -278, -287, -278,
    -285, -257, -273, -276, -280, -273, -284, -287,
    -267, -289, -270, -288, -274, -280, -286, -254,
];

#[rustfmt::skip]
const BISHOPS: [i16; 64] = [
    -312, -303, -295, -296, -273, -280, -274, -286,
    -301, -308, -262, -267, -290, -270, -255, -303,
    -260, -275, -256, -266, -262, -240, -276, -279,
    -291, -272, -268, -280, -275, -278, -289, -288,
    -267, -270, -285, -274, -270, -278, -287, -274,
    -266, -275, -280, -274, -277, -286, -272, -279,
    -265, -280, -264, -288, -276, -269, -274, -277,
    -290, -270, -291, -273, -285, -273, -288, -291,
];

#[rustfmt::skip]
const ROOKS: [i16; 64] = [
    -497, -484, -463, -461, -460, -464, -456, -471,
    -499, -510, -490, -484, -508, -497, -507, -504,
    -503, -507, -495, -494, -477, -501, -501, -502,
    -517, -507, -507, -514, -498, -493, -491, -478,
    -511, -508, -508, -502, -503, -505, -483, -474,
    -501, -515, -499, -505, -500, -504, -475, -467,
    -508, -507, -494, -504, -491, -495, -483, -471,
    -503, -504, -504, -507, -500, -506, -481, -460,
];

#[rustfmt::skip]
const QUEENS: [i16; 64] = [
    -884, -859, -874, -846, -856, -844, -885, -887,
    -857, -884, -865, -849, -878, -909, -876, -859,
    -847, -859, -859, -853, -881, -853, -865, -843,
    -856, -843, -863, -868, -883, -853, -856, -846,
    -846, -845, -849, -868, -855, -857, -853, -838,
    -839, -837, -850, -842, -843, -847, -831, -826,
    -836, -849, -831, -839, -836, -828, -821, -857,
    -847, -844, -840, -843, -838, -839, -819, -822,
];

// The king is the piece the two phases disagree about most, and the page gives
// a table for each: hidden behind its own pawns while there are pieces to
// hide from, in the middle of the board once there are not.

#[rustfmt::skip]
const KING: [i16; 64] = [
      66,  -34,  -26,  -61,  -91,  -84,  -74,  -66,
       2,   51,  -20,  -76, -101,  -32,  -71,  -27,
      14,    0,   -8,  -47,  -83,  -46,  -21,  -27,
     -51,  -25,  -61,  -74, -117,  -69,  -50,  -35,
     -19,  -48,  -47,  -68,  -86,  -81,  -53,  -39,
      -1,  -13,  -31,  -43,  -44,  -36,  -19,   -9,
      40,   28,    7,    5,   -9,    0,   15,   37,
      44,   64,   46,   -4,  -11,    1,   33,   45,
];

#[rustfmt::skip]
const KING_END: [i16; 64] = [
      18,  -10,    3,    8,   -3,  -13,   -9,  -23,
      -3,  -14,    1,    5,   -7,  -10,  -20,  -11,
     -12,   -9,    3,   22,   23,   11,    6,  -18,
     -28,   -8,    4,   20,   15,   13,    3,   -7,
     -24,  -18,    9,   17,   21,   12,   -1,   -7,
     -29,  -13,    5,   16,   11,    6,   -9,   -7,
     -31,  -14,   12,   13,   14,    0,  -16,  -15,
       4,  -11,    3,   20,  -23,   -4,  -13,  -22,
];

/// The page prints a single pawn table, and it is a middlegame one: it pushes
/// the two centre pawns and holds the rest back to shelter a castled king.
/// With no pieces left to shelter from, only the distance to promotion is
/// true. This started as a ramp, one number a rank and the same on every
/// file. Fitted, it keeps the climb in each rank's total, but the files
/// differ by up to thirteen centipawns on a rank, enough that a pawn on any
/// of the four centre files is worth less on the fourth rank than on the
/// third.
#[rustfmt::skip]
const PAWNS_END: [i16; 64] = [
       0,    0,    0,    0,    0,    0,    0,    0,
    -131,  -84,  -85, -121,  -89,  -52,  -33,  -68,
     -77,  -90,  -38,  -73,  -49,  -51,  -62,  -99,
     -65,  -84,  -70, -105,  -65,  -93,  -69,  -82,
     -70,  -73,  -79,  -77,  -77,  -76,  -72,  -79,
     -78,  -86,  -71,  -56,  -78,  -73,  -86,  -81,
     -72,  -82,  -63,  -73,  -73,  -86,  -92,  -81,
       0,    0,    0,    0,    0,    0,    0,    0,
];

// The other four handed one array to both ends of the taper until d17622f.
// Refitted, each stands under two to about three centipawns rms from its
// midgame twin (1.6 for the queen to 3.2 for the knight), against nineteen
// for the pawn and forty three for the king, and the difference is spread
// over the board rather than near the enemy king or on the seventh, where
// endgame piece placement is supposed to diverge. The games are the engine's
// own, and an engine that could not tell the two ends apart did not play the
// positions that would say so.
//
// Written out and not aliased, so editing one table does not move both.

#[rustfmt::skip]
const KNIGHTS_END: [i16; 64] = [
    -288, -274, -289, -288, -298, -299, -295, -275,
    -292, -308, -310, -309, -300, -295, -290, -275,
    -292, -294, -317, -309, -307, -314, -292, -300,
    -309, -306, -315, -321, -310, -313, -302, -304,
    -299, -310, -308, -300, -310, -304, -319, -306,
    -300, -298, -302, -303, -305, -299, -309, -295,
    -278, -282, -298, -303, -294, -306, -305, -304,
    -282, -292, -283, -284, -285, -297, -296, -302,
];

#[rustfmt::skip]
const BISHOPS_END: [i16; 64] = [
    -320, -290, -309, -299, -306, -305, -310, -318,
    -298, -310, -305, -298, -299, -307, -294, -313,
    -303, -300, -304, -303, -310, -306, -314, -301,
    -307, -311, -298, -320, -312, -320, -304, -310,
    -308, -295, -317, -306, -312, -305, -310, -288,
    -297, -323, -310, -308, -302, -309, -308, -314,
    -327, -307, -302, -306, -306, -310, -315, -297,
    -315, -305, -309, -304, -299, -318, -303, -299,
];

#[rustfmt::skip]
const ROOKS_END: [i16; 64] = [
    -447, -442, -440, -444, -438, -447, -441, -444,
    -443, -442, -438, -442, -434, -443, -437, -441,
    -439, -441, -436, -438, -432, -433, -434, -438,
    -443, -444, -443, -446, -436, -436, -434, -424,
    -436, -439, -433, -434, -428, -432, -420, -414,
    -438, -441, -437, -436, -433, -430, -425, -417,
    -436, -437, -435, -435, -419, -428, -423, -418,
    -445, -445, -439, -442, -437, -452, -423, -420,
];

#[rustfmt::skip]
const QUEENS_END: [i16; 64] = [
    -762, -769, -779, -777, -797, -790, -794, -785,
    -757, -773, -770, -768, -748, -757, -746, -803,
    -761, -760, -753, -746, -763, -767, -762, -762,
    -771, -759, -758, -755, -764, -771, -743, -777,
    -776, -759, -765, -759, -771, -755, -762, -771,
    -776, -778, -768, -758, -753, -765, -779, -781,
    -802, -801, -771, -767, -773, -782, -763, -793,
    -819, -800, -794, -791, -773, -799, -789, -798,
];

/// The entries are `i32` rather than a machine word so the tables stay small
/// in L1; each is a packed pair (see `pack`).
///
/// One array picked by arithmetic rather than a table per colour and piece
/// picked by a match. The match compiled to a jump table and was the largest
/// single source of mispredicted indirect branches in the search, missed
/// about half the time.
pub struct PieceSquareTables {
    tables: [[i32; 64]; 12],
}

impl PieceSquareTables {
    /// A packed pair by table row, for building tables at compile time.
    pub(crate) const fn value_at(&self, table: usize, square: usize) -> i32 {
        self.tables[table][square]
    }

    /// The packed pair for a piece on a square, both phases at once.
    #[inline]
    pub fn get_value(&self, index: usize, piece: Piece, color: Color) -> i32 {
        self.tables[piece.table_index(color)][index]
    }

    /// Built at compile time, in the order `Piece::table_index` reads it: the
    /// six pieces as `Piece` declares them for white, then the same six for
    /// black.
    pub const TABLES: PieceSquareTables = PieceSquareTables {
        tables: [
            packed(mirror(&PAWNS), mirror(&PAWNS_END)),
            packed(mirror(&KNIGHTS), mirror(&KNIGHTS_END)),
            packed(mirror(&BISHOPS), mirror(&BISHOPS_END)),
            packed(mirror(&ROOKS), mirror(&ROOKS_END)),
            packed(mirror(&QUEENS), mirror(&QUEENS_END)),
            packed(mirror(&KING), mirror(&KING_END)),
            packed(PAWNS, PAWNS_END),
            packed(KNIGHTS, KNIGHTS_END),
            packed(BISHOPS, BISHOPS_END),
            packed(ROOKS, ROOKS_END),
            packed(QUEENS, QUEENS_END),
            packed(KING, KING_END),
        ],
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::misc::File;
    use crate::misc::coordinate_to_index;

    fn packed_at(piece: Piece, color: Color, file: File, rank: u8) -> i32 {
        let index = coordinate_to_index(rank, file) as usize;
        PieceSquareTables::TABLES.get_value(index, piece, color)
    }

    /// The midgame half of a square, which is what the tables said before
    /// there were two of them and what most of these tests are still about.
    fn value(piece: Piece, color: Color, file: File, rank: u8) -> i32 {
        mg_value(packed_at(piece, color, file, rank))
    }

    fn eg(piece: Piece, color: Color, file: File, rank: u8) -> i32 {
        eg_value(packed_at(piece, color, file, rank))
    }

    /// A whole table the way white reads it, square by square, for the tests
    /// that are about where a piece's best and worst squares are rather than
    /// about what any one of them scores.
    fn white_table(piece: Piece, half: fn(i32) -> i32) -> Vec<(File, u8, i32)> {
        let mut squares = Vec::with_capacity(64);
        for rank in 1..=8 {
            for file in File::VARIANTS {
                squares.push((file, rank, half(packed_at(piece, Color::White, file, rank))));
            }
        }
        squares
    }

    /// Squares, in the order `white_table` walks them.
    type Squares = Vec<(File, u8)>;

    /// The squares a table scores worst and best, as sets, so a test can name
    /// them rather than name the numbers they hold.
    fn extremes(piece: Piece, half: fn(i32) -> i32) -> (Squares, Squares) {
        let squares = white_table(piece, half);
        let least = squares
            .iter()
            .map(|(_, _, v)| *v)
            .min()
            .expect("64 squares");
        let most = squares
            .iter()
            .map(|(_, _, v)| *v)
            .max()
            .expect("64 squares");
        let at = |want: i32| {
            squares
                .iter()
                .filter(|(_, _, v)| *v == want)
                .map(|(file, rank, _)| (*file, *rank))
                .collect()
        };
        (at(least), at(most))
    }

    const CORNERS: [(File, u8); 4] = [(File::A, 1), (File::H, 1), (File::A, 8), (File::H, 8)];

    /// The four squares a table scores lowest, in the order `white_table`
    /// walks them. Four squares rather than the whole tie at the minimum,
    /// which `extremes` gives: a fit breaks a hand written table's tie by a
    /// centipawn, and which four squares a table likes least is the durable
    /// statement.
    fn worst_four(piece: Piece, half: fn(i32) -> i32) -> Squares {
        let mut squares = white_table(piece, half);
        squares.sort_by_key(|(file, rank, value)| (*value, *rank, *file as usize));
        let mut worst: Squares = squares
            .iter()
            .take(4)
            .map(|(file, rank, _)| (*file, *rank))
            .collect();
        worst.sort_by_key(|(file, rank)| (*rank, *file as usize));
        worst
    }

    /// The sixteen squares off the two outer rings, which is what "in the
    /// middle" means for a piece that wants the board in reach.
    fn in_the_middle(file: File, rank: u8) -> bool {
        (3..=6).contains(&rank) && matches!(file, File::C | File::D | File::E | File::F)
    }

    /// One end of the taper: what to call it, and how to read it out of a
    /// packed pair.
    type Half = (&'static str, fn(i32) -> i32);

    /// Both ends, since every piece has a table at each of them. The name is
    /// for the failure message.
    const HALVES: [Half; 2] = [("midgame", mg_value), ("endgame", eg_value)];

    fn on_the_edge(file: File, rank: u8) -> bool {
        rank == 1 || rank == 8 || file == File::A || file == File::H
    }

    /// The tables are written with the eighth rank first and the board indexes
    /// a1 as zero, so it is easy to hand each colour the other one's table.
    /// Both colours are then wrong together and the evaluation still
    /// symmetric, so only an assertion about which way up a table is will
    /// notice. These name the squares and not the numbers: what a square is
    /// worth is something a fit may move, and a pin on the number would fail
    /// every re-tune while saying nothing about whether the table still meant
    /// what it did. White's squares alone, since
    /// `the_two_colours_are_reflections_of_each_other` makes black's follow.
    #[test]
    fn a_white_pawn_is_worth_more_the_closer_it_gets_to_promoting() {
        let e = |rank| value(Piece::Pawn, Color::White, File::E, rank);
        assert!(e(7) > e(4) && e(4) > e(2), "{}, {}, {}", e(2), e(4), e(7));
    }

    /// A pawn cannot stand on either back rank, so those sixteen entries have
    /// no support in any corpus and both tables leave them at nothing.
    #[test]
    fn a_pawn_scores_nothing_on_a_rank_it_cannot_stand_on() {
        for file in File::VARIANTS {
            for rank in [1, 8] {
                assert_eq!(value(Piece::Pawn, Color::White, file, rank), 0);
                assert_eq!(eg(Piece::Pawn, Color::White, file, rank), 0);
            }
        }
    }

    #[test]
    fn a_rook_belongs_on_the_seventh_rank() {
        for (name, half) in HALVES {
            let at = |file, rank| half(packed_at(Piece::Rook, Color::White, file, rank));
            for file in File::VARIANTS {
                let seventh = at(file, 7);
                for rank in [2, 4, 6] {
                    let below = at(file, rank);
                    assert!(
                        seventh > below,
                        "{} {:?}7 is {} and {:?}{} is {}",
                        name,
                        file,
                        seventh,
                        file,
                        rank,
                        below
                    );
                }
            }
            // and the centre files of the back rank beat its corners, which
            // is the open file the rook is put on before there is a seventh
            // to take
            assert!(at(File::D, 1) > at(File::A, 1), "{}", name);
        }
    }

    #[test]
    fn a_knight_is_worth_least_in_the_corners_and_most_in_the_middle() {
        for (name, half) in HALVES {
            let worst = worst_four(Piece::Knight, half);
            assert_eq!(worst, CORNERS, "the worst {} squares are {:?}", name, worst);
            let (_, most) = extremes(Piece::Knight, half);
            for (file, rank) in &most {
                assert!(
                    in_the_middle(*file, *rank),
                    "{:?}{} is the best {} square",
                    file,
                    rank,
                    name
                );
            }
        }
    }

    /// The bishop and the queen are the two the reflection test below cannot
    /// tell apart: both tables are symmetric about the centre, so reading one
    /// into the other's row passes it and every other test here. Each has a
    /// shape of its own below, and the test after them is what says the two
    /// shapes belong to two tables.
    #[test]
    fn a_bishop_is_worth_least_in_the_corners_and_most_on_the_long_diagonals() {
        for (name, half) in HALVES {
            let at = |file, rank| half(packed_at(Piece::Bishop, Color::White, file, rank));
            let worst = worst_four(Piece::Bishop, half);
            assert_eq!(worst, CORNERS, "the worst {} squares are {:?}", name, worst);
            // the fianchetto squares, which are on a long diagonal and next
            // to a corner that is the table's worst
            for (file, corner) in [(File::B, File::A), (File::G, File::H)] {
                assert!(
                    at(file, 2) > at(corner, 1),
                    "{} {:?}2 against {:?}1",
                    name,
                    file,
                    corner
                );
            }
        }
    }

    #[test]
    fn a_queen_is_kept_off_the_edges_but_not_pushed_out() {
        for (name, half) in HALVES {
            let worst = worst_four(Piece::Queen, half);
            assert_eq!(worst, CORNERS, "the worst {} squares are {:?}", name, worst);
            let (_, most) = extremes(Piece::Queen, half);
            // not pushed out: nowhere on the edge is the best a queen can do,
            // and the corners are the only squares the table really refuses
            for (file, rank) in &most {
                assert!(
                    !on_the_edge(*file, *rank),
                    "{:?}{} is the best {} square",
                    file,
                    rank,
                    name
                );
            }
        }
    }

    /// The two are different tables, which nothing above says: each of the
    /// shapes named for them holds of the other's table as well, and the
    /// reflection test walks both colours of one piece rather than two pieces.
    #[test]
    fn a_bishop_and_a_queen_do_not_read_one_table() {
        for (name, half) in HALVES {
            assert_ne!(
                white_table(Piece::Bishop, half),
                white_table(Piece::Queen, half),
                "{}",
                name
            );
        }
    }

    /// Weaker than the tests above, since it holds whether or not the tables
    /// are the right way up, but it is what keeps one colour from being
    /// changed without the other.
    #[test]
    fn the_two_colours_are_reflections_of_each_other() {
        for piece in Piece::PIECES {
            for rank in 1..=8 {
                for file in File::VARIANTS {
                    // the whole pair at once, so a table tapered for one
                    // colour and not the other fails here
                    assert_eq!(
                        packed_at(piece, Color::White, file, rank),
                        packed_at(piece, Color::Black, file, 9 - rank),
                        "{:?} on {:?}{}",
                        piece,
                        file,
                        rank
                    );
                }
            }
        }
    }

    /// The two king tables are the reason the score is tapered at all, so
    /// these say which way round they are: behind its own pawns in the
    /// middlegame, in the middle of the board in the ending.
    #[test]
    fn a_king_hides_in_the_middlegame_and_comes_out_in_the_ending() {
        let castled = |half: fn(i32) -> i32| half(packed_at(Piece::King, Color::White, File::G, 1));
        let centre = |half: fn(i32) -> i32| half(packed_at(Piece::King, Color::White, File::E, 4));
        // the two halves disagree about the same two squares, which is what
        // the taper exists to say
        assert!(castled(mg_value) > centre(mg_value));
        assert!(centre(eg_value) > castled(eg_value));
        // and the ending's worst square is a corner, which is where a king
        // has least of the board in reach
        let (least, most) = extremes(Piece::King, eg_value);
        assert!(
            least.contains(&(File::A, 1)),
            "the worst squares are {:?}",
            least
        );
        for (file, rank) in &most {
            assert!(
                !on_the_edge(*file, *rank),
                "{:?}{} is the best square",
                file,
                rank
            );
        }
    }

    /// The endgame pawn table climbs toward promotion, and more steeply than
    /// the midgame one. The files differ by up to thirteen centipawns around
    /// the climb, so what is asserted is the rank's total across the files.
    #[test]
    fn a_pawn_is_worth_more_the_nearer_it_promotes_in_the_ending() {
        let rank_total = |half: fn(i32) -> i32, rank| {
            File::VARIANTS
                .iter()
                .map(|&file| half(packed_at(Piece::Pawn, Color::White, file, rank)))
                .sum::<i32>()
        };
        for rank in 3..=7 {
            assert!(
                rank_total(eg_value, rank) > rank_total(eg_value, rank - 1),
                "rank {} is {} and rank {} is {}",
                rank,
                rank_total(eg_value, rank),
                rank - 1,
                rank_total(eg_value, rank - 1)
            );
        }
        // and the ending pays for the advance more than the middlegame does
        for rank in 2..=7 {
            assert!(
                rank_total(eg_value, rank) > rank_total(mg_value, rank),
                "rank {}",
                rank
            );
        }
        // the middlegame pays a little for the third rank
        assert!(rank_total(mg_value, 3) > rank_total(mg_value, 2));
        // and it is the centre pawns that are worth moving: d2 and e2 are the
        // lowest of their rank
        let home = |file| mg_value(packed_at(Piece::Pawn, Color::White, file, 2));
        for file in [File::A, File::B, File::C, File::F, File::G, File::H] {
            assert!(home(File::D) < home(file), "{:?}", file);
            assert!(home(File::E) < home(file), "{:?}", file);
        }
    }

    /// The four pieces given an endgame table have one that says something,
    /// however little: a run that left one of the four an exact copy of its
    /// midgame twin would mean the vector never reached the file rather than
    /// that the corpus had nothing to say.
    #[test]
    fn the_four_new_endgame_tables_no_longer_hold_their_midgame_numbers() {
        for piece in [Piece::Knight, Piece::Bishop, Piece::Rook, Piece::Queen] {
            let moved = (1..=8)
                .flat_map(|rank| File::VARIANTS.iter().map(move |&file| (file, rank)))
                .filter(|&(file, rank)| {
                    let packed = packed_at(piece, Color::White, file, rank);
                    mg_value(packed) != eg_value(packed)
                })
                .count();
            assert!(moved > 0, "{:?} still reads one table at both ends", piece);
        }
    }

    /// Every piece reads its own two tables, in the order `Piece::table_index`
    /// asks for them.
    ///
    /// The shape tests mostly cannot see one piece handed another's table: a
    /// bishop's and a queen's pass each other's, and so do three of the four
    /// endgame tables. The bench pins would move, but a commit that re-tunes
    /// rewrites them anyway. Which array a row names is a question about the
    /// source, so this reads the source, the way the aliasing test does, and
    /// pins names rather than numbers; which numbers are in each array is the
    /// test below. Of the 28 ways to exchange two of the eight tables this
    /// fires on all 28, and on the four that exchange a piece's own two
    /// halves it is the only test in this file that does.
    #[test]
    fn every_piece_reads_its_own_two_tables() {
        const PIECES: [&str; 6] = ["PAWNS", "KNIGHTS", "BISHOPS", "ROOKS", "QUEENS", "KING"];
        // .gitattributes lets a windows checkout carry carriage returns, so
        // the line endings are taken out before anything looks for a newline
        let source = include_str!("psqt.rs").replace("\r\n", "\n");
        let written: Vec<&str> = source
            .split_once("tables: [\n")
            .expect("the table array")
            .1
            .split_once("\n        ],")
            .expect("the end of the table array")
            .0
            .lines()
            .map(str::trim)
            .collect();
        let mut wanted: Vec<String> = PIECES
            .iter()
            .map(|piece| format!("packed(mirror(&{piece}), mirror(&{piece}_END)),"))
            .collect();
        wanted.extend(
            PIECES
                .iter()
                .map(|piece| format!("packed({piece}, {piece}_END),")),
        );
        assert_eq!(written, wanted);
    }

    /// Each of the four keeps its own numbers, which the test above cannot
    /// say: exchanging two arrays' contents leaves every name where it was.
    ///
    /// The fits moved each endgame table two or three centipawns rms from its
    /// midgame twin, so a piece's two halves are nearer each other than either
    /// is to any of the other ten tables. The closest pair is the bishop and
    /// the queen: the bishop's halves are 102 apart summed over the sixty four
    /// squares, and the nearer of the two to any other piece's table is 158
    /// from it. A checksum would catch more and is not wanted, for the reason
    /// the shape tests give, and because a re-tune that carries an exchange
    /// would recompute it and bless it. This fires on 24 of the 28 exchanges;
    /// the four it cannot see are a piece's own two halves.
    #[test]
    fn each_of_the_four_stays_nearest_its_own_midgame_twin() {
        let entries = |piece, half: fn(i32) -> i32| -> Vec<i32> {
            white_table(piece, half)
                .into_iter()
                .map(|(_, _, value)| value)
                .collect()
        };
        let apart =
            |a: &[i32], b: &[i32]| -> i32 { a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum() };
        for piece in [Piece::Knight, Piece::Bishop, Piece::Rook, Piece::Queen] {
            let twin = apart(&entries(piece, mg_value), &entries(piece, eg_value));
            for (name, half) in HALVES {
                let mine = entries(piece, half);
                for other in Piece::PIECES.into_iter().filter(|&other| other != piece) {
                    for (other_name, other_half) in HALVES {
                        let away = apart(&mine, &entries(other, other_half));
                        assert!(
                            away > twin,
                            "{:?}'s {} table is {} from the {} {:?} and {} from its own twin",
                            piece,
                            name,
                            away,
                            other_name,
                            other,
                            twin
                        );
                    }
                }
            }
        }
    }

    /// A pair packs and unpacks to itself, negative halves included: a black
    /// piece is subtracted from the accumulator packed, never unpacked first.
    #[test]
    fn a_packed_pair_survives_being_packed() {
        for (mg, eg) in [(0, 0), (50, -50), (-50, 80), (-1, -1), (1600, -1600)] {
            let score = pack(mg, eg);
            assert_eq!(
                (mg_value(score), eg_value(score)),
                (i32::from(mg), i32::from(eg))
            );
            assert_eq!(
                (mg_value(-score), eg_value(-score)),
                (-i32::from(mg), -i32::from(eg))
            );
        }
    }

    /// A boardful and not a legal position: what has to hold is the
    /// arithmetic the accumulator does, and it does not know what is legal.
    #[test]
    fn a_boardful_stays_inside_the_packed_halves() {
        for half in [mg_value, eg_value] {
            let largest = |entry| {
                Piece::PIECES
                    .into_iter()
                    .map(|piece| {
                        half(PieceSquareTables::TABLES.get_value(entry, piece, Color::Black)).abs()
                    })
                    .max()
                    .unwrap_or(0)
            };
            // white reads the other rank's entry, so a square can hold twice
            // what black reads there
            let boardful: i32 = 2 * (0..64).map(largest).sum::<i32>();
            assert!(boardful < i32::from(i16::MAX), "{}", boardful);
        }
    }

    /// Packed pairs add as pairs, which is what the accumulator relies on.
    #[test]
    fn packed_pairs_sum_a_half_at_a_time() {
        let total = pack(50, -50) + pack(-20, 80) + pack(-1, -1);
        assert_eq!((mg_value(total), eg_value(total)), (29, 29));
    }
}
