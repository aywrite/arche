// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrew Wright

//! Which positions of a suite are quiet, for the program that trains the net.
//!
//! A net is fitted on positions whose score does not turn on a capture, and
//! only the engine can say which those are. The run also turns away what the
//! evaluation answers by a rule rather than by the net: material that cannot
//! mate, and the bishop and knight mate.

use crate::bench::Position;
use crate::board::Board;
use crate::engine::{AlphaBeta, SearchConfig};
use crate::eval;
use crate::misc::Score;
use std::fmt;

/// Small, and cleared before every position, so no answer depends on the
/// positions asked about before it.
const TABLE_BYTES: usize = 64 * 1024;

/// The reference, not the default: the default's quiescence skips captures
/// on guesses, and a corpus whose quietness was decided by a guess would
/// carry it into every weight fitted on it.
fn filter_engine() -> AlphaBeta {
    AlphaBeta::with_config(Board::new(), TABLE_BYTES, SearchConfig::reference())
}

/// Whether neither side has anything to win by capturing. A one sided test
/// would keep a position where the side to move is about to lose a hanging
/// queen.
///
/// The caller has already refused a position in check, so the position
/// after a pass is well formed.
fn settled(engine: &mut AlphaBeta, board: &Board) -> bool {
    if !nothing_to_capture(engine, board.clone()) {
        return false;
    }
    let mut passed = board.clone();
    passed.make_null_move();
    nothing_to_capture(engine, passed)
}

/// Whether the side to move's capture search comes back at the static
/// evaluation. Quiescence scores a side with only pawns and a king and no
/// move at zero, so a position whose capture search turns on such a
/// stalemate is refused as well.
fn nothing_to_capture(engine: &mut AlphaBeta, board: Board) -> bool {
    engine.board = board;
    engine.clear_transpositions();
    engine.quiescence_value() == eval::eval(&engine.board)
}

/// One quiet position and the engine's static evaluation of it, from the side
/// to move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub eval: Score,
    pub fen: String,
}

#[derive(Clone, Debug)]
pub struct Report {
    /// The file the positions were read from, or none for the bench's own.
    pub suite: Option<String>,
    pub positions: usize,
    /// A checked position's static evaluation is not a thing to fit.
    pub in_check: usize,
    /// A capture search moved the evaluation for one side or the other.
    pub unsettled: usize,
    /// The material cannot mate, so the evaluation is a hard zero.
    pub drawn: usize,
    /// The bishop and knight mate, which a term scores in place of the net.
    pub adjusted: usize,
    pub rows: Vec<Row>,
}

/// Every quiet position in the suite. `suite` is for the header alone.
pub fn run(positions: &[Position], suite: Option<&str>) -> Report {
    let mut engine = filter_engine();
    let mut report = Report {
        suite: suite.map(str::to_string),
        positions: positions.len(),
        in_check: 0,
        unsettled: 0,
        drawn: 0,
        adjusted: 0,
        rows: Vec::new(),
    };
    for position in positions {
        let board = position.board("quiet");
        let eval = eval::eval(&board);
        if board.in_check() {
            report.in_check += 1;
        } else if !settled(&mut engine, &board) {
            report.unsettled += 1;
        } else if board.drawn_by_material() {
            report.drawn += 1;
        } else if eval::is_bishop_and_knight_mate(&board) {
            report.adjusted += 1;
        } else {
            report.rows.push(Row {
                id: position.id.clone(),
                eval,
                fen: board.to_fen(),
            });
        }
    }
    report
}

/// A header, then `id eval fen` a position. An id is whatever the epd put in
/// the quotes and can hold spaces, so a row is read from its right hand end:
/// the fen is the last six fields and the evaluation the one before them.
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "quiet")?;
        if let Some(suite) = &self.suite {
            write!(f, " epd {}", suite)?;
        }
        writeln!(
            f,
            " positions {} in_check {} unsettled {} drawn {} adjusted {} kept {}",
            self.positions,
            self.in_check,
            self.unsettled,
            self.drawn,
            self.adjusted,
            self.rows.len(),
        )?;
        for row in &self.rows {
            writeln!(f, "{} {} {}", row.id, row.eval, row.fen)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench;
    use pretty_assertions::assert_eq;

    /// In the third fen white is to move and has nothing to take, so a one
    /// sided test would keep it.
    #[test]
    fn a_position_with_a_capture_to_make_is_not_quiet() {
        let quiet = "4k3/8/8/8/8/8/4P3/4K3 w - - 0 1";
        // a black knight the white pawn can take
        let ours = "4k3/8/8/8/8/3n4/4P3/6K1 w - - 0 1";
        // a white knight the black rook can take, with white to move
        let theirs = "r3k3/8/8/N7/8/8/8/4K3 w - - 0 1";
        let mut engine = filter_engine();
        for (fen, expected) in [(quiet, true), (ours, false), (theirs, false)] {
            let board = Board::from_fen(fen).unwrap();
            assert_eq!(settled(&mut engine, &board), expected, "{}", fen);
        }
    }

    #[test]
    fn the_filter_searches_the_reference_and_not_the_default() {
        assert_eq!(filter_engine().config(), SearchConfig::reference());
        assert_ne!(SearchConfig::reference(), SearchConfig::default());
    }

    fn one_position(fen: &str) -> Vec<Position> {
        vec![Position {
            id: fen.to_string(),
            fen: fen.to_string(),
            operations: std::collections::HashMap::new(),
        }]
    }

    /// What the evaluation answers by a rule is counted and not kept, and the
    /// same pieces with a pawn beside them are kept.
    #[test]
    fn a_position_answered_by_a_rule_is_turned_away_and_counted() {
        for (fen, drawn, adjusted) in [
            ("8/8/8/8/8/4k3/8/4K1N1 w - - 0 1", 1, 0),
            ("8/8/8/4p3/8/4k3/8/4K1N1 w - - 0 1", 0, 0),
            ("8/8/8/3k4/8/8/8/1N2KB2 w - - 0 1", 0, 1),
            ("8/8/8/3k4/8/8/P7/1N2KB2 w - - 0 1", 0, 0),
        ] {
            let report = run(&one_position(fen), None);
            assert_eq!(
                (report.drawn, report.adjusted, report.rows.len()),
                (drawn, adjusted, 1 - drawn - adjusted),
                "{}",
                fen
            );
        }
    }

    #[test]
    fn a_run_states_what_it_kept_and_what_it_turned_away() {
        let positions = bench::positions();
        let report = run(&positions, None);
        assert_eq!(report.positions, positions.len());
        assert_eq!(
            report.in_check + report.unsettled + report.drawn + report.adjusted + report.rows.len(),
            positions.len()
        );
        assert!(!report.rows.is_empty(), "the filter kept nothing");
        let text = report.to_string();
        assert_eq!(text.lines().count(), report.rows.len() + 1);
        let mut lines = text.lines();
        assert_eq!(
            lines.next().unwrap(),
            format!(
                "quiet positions {} in_check {} unsettled {} drawn {} adjusted {} kept {}",
                report.positions,
                report.in_check,
                report.unsettled,
                report.drawn,
                report.adjusted,
                report.rows.len()
            )
        );
        // the bench's ids hold spaces, and the row still reads from the right
        assert!(report.rows.iter().any(|row| row.id.contains(' ')));
        for (line, row) in lines.zip(&report.rows) {
            let mut fields: Vec<&str> = line.rsplitn(8, ' ').collect();
            fields.reverse();
            assert_eq!(fields[0], row.id);
            assert_eq!(fields[1], row.eval.to_string());
            assert_eq!(fields[2..].join(" "), row.fen);
            let board = Board::from_fen(&row.fen).unwrap();
            assert_eq!(row.eval, eval::eval(&board), "{}", row.id);
        }
    }

    #[test]
    fn the_header_names_a_suite_that_is_not_the_benchs() {
        let report = run(&bench::positions()[..1], Some("other.epd"));
        assert!(
            report
                .to_string()
                .starts_with("quiet epd other.epd positions 1 "),
            "{}",
            report
        );
    }
}
