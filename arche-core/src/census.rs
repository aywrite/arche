// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! The cutoff census: which move cuts a full width node off, and what
//! company it cut ahead of.
//!
//! A cutoff censors: every move ordered after the one that cut is never
//! searched, so a raw history count says how often a move cut among the
//! moves it was tried on, not how good it is. The census is the data that
//! censoring is quantified from. One event per sampled node of the default
//! search, taken where a node returns out of `alpha_beta`'s move loop, at
//! the cutoff and at the loop's end. Held nodes are recorded at the same
//! rate as cut ones, since a cut-only stream reproduces the censoring being
//! measured. Quiescence and the root are out of scope: quiescence cuts on
//! capture order, and the root searches every move.
//!
//! There is no reference and no replay.

use crate::bench::Position;
use crate::engine::SearchConfig;
use crate::play::Play;
use crate::recorder::{self, Window, share};
use std::fmt;

/// The key a node's answer is sampled by.
pub fn sample_key(position_key: u64, depth: u8) -> u64 {
    recorder::sample_key(position_key, recorder::CENSUS_LANE, depth)
}

/// About one record in every this many events, unless the command says
/// otherwise. Every full width node past its table probe and its shortcuts
/// offers an event, so the stream is denser than the residual sampler's.
pub const DEFAULT_EVERY: u32 = 1_000;

/// What kind of move cut a node off, in the ordering's own precedence:
/// material first, so a capture that is also a killer is a capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// The table's move, searched before anything was generated.
    Table,
    /// A move with a victim, wherever the swap priced it.
    Capture,
    /// A promotion with no victim.
    Promotion,
    /// A quiet move standing in one of the node's killer slots.
    Killer,
    /// Any other quiet move.
    Quiet,
}

impl Class {
    /// In the order the summary reports them.
    pub const KINDS: [Class; 5] = [
        Class::Table,
        Class::Capture,
        Class::Promotion,
        Class::Killer,
        Class::Quiet,
    ];

    pub fn word(self) -> &'static str {
        match self {
            Class::Table => "table",
            Class::Capture => "capture",
            Class::Promotion => "promotion",
            Class::Killer => "killer",
            Class::Quiet => "quiet",
        }
    }

    /// From the move and the killer slots as they stood at the cutoff.
    /// `table` is the caller's to say, being where the move came from.
    pub fn of(m: &Play, table: bool, killers: [Option<Play>; 2]) -> Class {
        if table {
            return Class::Table;
        }
        if m.capture.is_some() {
            return Class::Capture;
        }
        if m.promote.is_some() {
            return Class::Promotion;
        }
        if killers.contains(&Some(*m)) {
            return Class::Killer;
        }
        Class::Quiet
    }
}

/// What the node's table probe had given it. A probe that cut answered the
/// node before the move loop, so no event carries it. Never probed again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Miss,
    /// The probe returned a move and the node put it first.
    Move,
    /// The probe hit, and its move was not one this position could play
    /// before generating (a collision's foreign move, or a castle, which
    /// `is_pseudo_legal` refuses).
    ScoreOnly,
}

impl Table {
    pub fn word(self) -> &'static str {
        match self {
            Table::Miss => "miss",
            Table::Move => "move",
            Table::ScoreOnly => "score_only",
        }
    }

    pub fn of(hit: bool, usable: bool) -> Table {
        match (hit, usable) {
            (false, _) => Table::Miss,
            (true, true) => Table::Move,
            (true, false) => Table::ScoreOnly,
        }
    }
}

/// What the engine hands the recorder about a cutting move.
#[derive(Clone, Copy, Debug)]
pub struct Cutting<'a> {
    pub play: &'a Play,
    pub reduced: bool,
    pub table: bool,
}

/// The cutting move's half of an event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    /// Always `searched - 1`, printed so a row is read without re-deriving
    /// it.
    pub index: usize,
    pub class: Class,
    /// The butterfly history's score at the cutoff, quiets only and 0
    /// otherwise. The continuation entry the order adds is not in it.
    /// Signed: a move tried more often than it cuts sits below zero. Read as
    /// a fraction of `history_max`, since the raw number moves with what the
    /// search has learned.
    pub history: i32,
    pub reduced: bool,
}

/// One node of the move loop answering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub fen: String,
    /// The depth the node was searched to, the check extension and the
    /// internal iterative reduction included.
    pub depth: u8,
    pub window: Window,
    pub in_check: bool,
    /// What the move list held, since legality is unknown until a move is
    /// made; 0 where the table move cut before generation.
    pub generated: usize,
    /// The moves made and searched, the cutting move among them. What the
    /// cutoff censored is `generated - searched` less the illegal ones.
    pub searched: usize,
    /// None when the loop ran out.
    pub cut: Option<Cut>,
    /// The largest butterfly score among the generated quiets, clamped at
    /// zero: what `Cut::history` is read against.
    pub history_max: i32,
    /// Whether the staged ordering scored the quiet band before the node
    /// answered. A list too long for the stack is sorted whole and still
    /// reads unscored; such a node shows itself by its generated count.
    pub quiets_scored: bool,
    pub tt: Table,
    /// The static evaluation less beta, computed for kept events alone,
    /// which keeps it off the measured path.
    pub eval_beta: i32,
    /// Nodes spent under this node.
    pub cost: u64,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub depth: u8,
    pub every: u32,
    pub cap: usize,
    pub positions: usize,
    /// Every node offered, kept or not: the denominator.
    pub events: u64,
    pub overflowed: u64,
    pub rows: Vec<Event>,
}

/// Search the suite with the census armed, under the default configuration
/// the engine plays with.
pub fn run(positions: &[Position], depth: u8, every: u32, cap: usize) -> Report {
    let depth = depth.max(1);
    // what the sampler keeps to, so the header states the run that happened
    let every = every.max(1);
    let sampled = recorder::record(positions, depth, every, cap, SearchConfig::default());
    Report {
        depth,
        every,
        cap,
        positions: positions.len(),
        events: sampled.events,
        overflowed: sampled.overflowed,
        rows: sampled.taken,
    }
}

/// The events of one depth. Not pooled, for `residual::Summary`'s reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub depth: u8,
    pub records: usize,
    pub cuts: usize,
    /// Cuts at index 0, at indices 1 to 3, and at 4 and past.
    pub at_first: usize,
    pub early: usize,
    pub late: usize,
    /// Summed; the line prints each as a mean over its own rows.
    pub searched_at_cuts: usize,
    pub searched_at_held: usize,
    /// In `Class::KINDS` order.
    pub classes: [usize; 5],
    /// Cut rows whose quiet band was never scored.
    pub unscored_cuts: usize,
}

impl Report {
    pub fn summary(&self, depth: u8) -> Option<Summary> {
        let rows: Vec<&Event> = self.rows.iter().filter(|row| row.depth == depth).collect();
        if rows.is_empty() {
            return None;
        }
        let mut counted = Summary {
            depth,
            records: rows.len(),
            cuts: 0,
            at_first: 0,
            early: 0,
            late: 0,
            searched_at_cuts: 0,
            searched_at_held: 0,
            classes: [0; 5],
            unscored_cuts: 0,
        };
        for row in rows {
            let Some(cut) = &row.cut else {
                counted.searched_at_held += row.searched;
                continue;
            };
            counted.cuts += 1;
            counted.searched_at_cuts += row.searched;
            match cut.index {
                0 => counted.at_first += 1,
                1..=3 => counted.early += 1,
                _ => counted.late += 1,
            }
            counted.classes[Class::KINDS
                .iter()
                .position(|class| *class == cut.class)
                .expect("every class is in KINDS")] += 1;
            counted.unscored_cuts += usize::from(!row.quiets_scored);
        }
        Some(counted)
    }

    /// Shallowest depth first.
    pub fn summaries(&self) -> Vec<Summary> {
        recorder::depths(self.rows.iter().map(|row| row.depth))
            .into_iter()
            .filter_map(|depth| self.summary(depth))
            .collect()
    }
}

/// A mean over some rows, under the same rule as `share`.
fn mean(total: usize, over: usize) -> String {
    if over == 0 {
        "-".to_string()
    } else {
        format!("{:.1}", total as f64 / over as f64)
    }
}

/// A header, a row an event, and a summary line a depth.
///
/// A row is `depth window check outcome generated searched index class
/// history history_max scored tt eval_beta cost reduced fen`, whitespace
/// separated with the fen last. The fields a held row has no value for
/// print `-` rather than moving the columns.
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        recorder::write_settings(f, "cutoffs", self.depth, self.every, self.cap, None)?;
        write!(
            f,
            " positions {} events {} records {}",
            self.positions,
            self.events,
            self.rows.len(),
        )?;
        if self.overflowed > 0 {
            write!(f, " overflow {}", self.overflowed)?;
        }
        writeln!(f)?;
        for row in &self.rows {
            let held = "-".to_string();
            let (outcome, index, class, history, reduced) = match &row.cut {
                Some(cut) => (
                    "cut",
                    cut.index.to_string(),
                    cut.class.word().to_string(),
                    cut.history.to_string(),
                    if cut.reduced { "reduced" } else { "full" }.to_string(),
                ),
                None => ("held", held.clone(), held.clone(), held.clone(), held),
            };
            writeln!(
                f,
                "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}",
                row.depth,
                row.window.word(),
                if row.in_check { "check" } else { "calm" },
                outcome,
                row.generated,
                row.searched,
                index,
                class,
                history,
                row.history_max,
                if row.quiets_scored {
                    "scored"
                } else {
                    "unscored"
                },
                row.tt.word(),
                row.eval_beta,
                row.cost,
                reduced,
                row.fen,
            )?;
        }
        writeln!(f)?;
        writeln!(f, "summary")?;
        let summaries = self.summaries();
        if summaries.is_empty() {
            writeln!(f, "records 0")?;
        }
        for s in summaries {
            let held = s.records - s.cuts;
            write!(
                f,
                "depth {} records {} cuts {} rate {} index0 {} index1-3 {} index4+ {}",
                s.depth,
                s.records,
                s.cuts,
                share(s.cuts, s.records),
                share(s.at_first, s.cuts),
                share(s.early, s.cuts),
                share(s.late, s.cuts),
            )?;
            write!(
                f,
                " searched cut {} held {}",
                mean(s.searched_at_cuts, s.cuts),
                mean(s.searched_at_held, held),
            )?;
            for (class, count) in Class::KINDS.iter().zip(s.classes) {
                write!(f, " {} {}", class.word(), share(count, s.cuts))?;
            }
            writeln!(f, " unscored {}", share(s.unscored_cuts, s.cuts))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Board;
    use crate::late_move::LATE_MOVE_MIN_DEPTH;
    use crate::misc::Piece;
    use crate::recorder::DEFAULT_CAP;
    use crate::recorder::fixtures::{reservoir_leaves_the_search_where_it_was, suite};

    fn quiet(from: u8, to: u8) -> Play {
        Play::new(from, to, None, None, false, false)
    }

    #[test]
    fn a_key_is_the_node_and_nothing_about_the_run() {
        let position = 0x0123_4567_89ab_cdef;
        let key = sample_key(position, 4);
        assert_eq!(key, sample_key(position, 4));
        assert_ne!(key, sample_key(position, 5));
        assert_ne!(key, sample_key(position ^ 1, 4));
        for kind in crate::residual::Shortcut::KINDS {
            assert_ne!(key, crate::residual::sample_key(position, kind, 4));
        }
    }

    #[test]
    fn a_cutting_move_is_classed_material_first() {
        let m = quiet(8, 16);
        let killers = [Some(m), None];
        let take = Play::new(8, 16, Some(Piece::Pawn), None, false, false);
        let promote = Play::new(
            48,
            56,
            None,
            Some(crate::misc::PromotePiece::Queen),
            false,
            false,
        );
        assert_eq!(Class::of(&take, true, killers), Class::Table);
        assert_eq!(Class::of(&take, false, killers), Class::Capture);
        assert_eq!(
            Class::of(&promote, false, [Some(promote), None]),
            Class::Promotion
        );
        assert_eq!(Class::of(&m, false, killers), Class::Killer);
        assert_eq!(Class::of(&m, false, [None, Some(m)]), Class::Killer);
        assert_eq!(Class::of(&m, false, [None, None]), Class::Quiet);
        assert_eq!(
            Class::of(&m, false, [Some(quiet(9, 17)), None]),
            Class::Quiet
        );
    }

    #[test]
    fn the_table_words_say_what_the_probe_gave_the_node() {
        assert_eq!(Table::of(false, false), Table::Miss);
        assert_eq!(Table::of(true, true), Table::Move);
        assert_eq!(Table::of(true, false), Table::ScoreOnly);
        assert_eq!(Table::Miss.word(), "miss");
        assert_eq!(Table::Move.word(), "move");
        assert_eq!(Table::ScoreOnly.word(), "score_only");
    }

    fn made_up(depth: u8, cut: Option<Cut>) -> Event {
        Event {
            fen: "4k3/8/8/8/8/8/8/4K3 w - - 0 1".to_string(),
            depth,
            window: Window::Zero,
            in_check: false,
            generated: 31,
            searched: match &cut {
                Some(cut) => cut.index + 1,
                None => 31,
            },
            cut,
            history_max: 25,
            quiets_scored: true,
            tt: Table::Miss,
            eval_beta: -12,
            cost: 40,
        }
    }

    fn cut_at(index: usize, class: Class) -> Option<Cut> {
        Some(Cut {
            index,
            class,
            history: 16,
            reduced: false,
        })
    }

    fn report_of(rows: Vec<Event>) -> Report {
        Report {
            depth: 4,
            every: 10,
            cap: DEFAULT_CAP,
            positions: 1,
            events: 400,
            overflowed: 0,
            rows,
        }
    }

    #[test]
    fn a_row_reads_left_to_right_with_the_fen_last() {
        let report = report_of(vec![
            Event {
                fen: "4k3/8/8/8/8/8/8/4K3 w - - 0 1".to_string(),
                depth: 3,
                window: Window::Zero,
                in_check: false,
                generated: 31,
                searched: 2,
                cut: Some(Cut {
                    index: 1,
                    class: Class::Killer,
                    history: 16,
                    reduced: true,
                }),
                history_max: 25,
                quiets_scored: true,
                tt: Table::Move,
                eval_beta: -37,
                cost: 214,
            },
            Event {
                fen: "4k3/8/8/8/8/8/8/4K3 b - - 0 1".to_string(),
                depth: 2,
                window: Window::Open,
                in_check: true,
                generated: 5,
                searched: 5,
                cut: None,
                history_max: 0,
                quiets_scored: false,
                tt: Table::Miss,
                eval_beta: 80,
                cost: 12,
            },
        ]);
        let text = report.to_string();
        let row = text.lines().nth(1).expect("a cut row");
        let words: Vec<&str> = row.splitn(16, ' ').collect();
        assert_eq!(
            words,
            vec![
                "3",
                "zw",
                "calm",
                "cut",
                "31",
                "2",
                "1",
                "killer",
                "16",
                "25",
                "scored",
                "move",
                "-37",
                "214",
                "reduced",
                "4k3/8/8/8/8/8/8/4K3 w - - 0 1",
            ]
        );
        let held = text.lines().nth(2).expect("a held row");
        let words: Vec<&str> = held.splitn(16, ' ').collect();
        assert_eq!(
            words,
            vec![
                "2",
                "open",
                "check",
                "held",
                "5",
                "5",
                "-",
                "-",
                "-",
                "0",
                "unscored",
                "miss",
                "80",
                "12",
                "-",
                "4k3/8/8/8/8/8/8/4K3 b - - 0 1",
            ]
        );
        assert!(
            text.starts_with("cutoffs depth 4 every 10 positions 1 events 400 records 2\n"),
            "{}",
            text
        );
    }

    #[test]
    fn the_summary_counts_the_cuts_and_where_they_fell() {
        let mut unscored = made_up(3, cut_at(0, Class::Table));
        unscored.quiets_scored = false;
        let report = report_of(vec![
            unscored,
            made_up(3, cut_at(2, Class::Capture)),
            made_up(3, cut_at(5, Class::Killer)),
            made_up(3, None),
        ]);
        let summary = report.summary(3).expect("four rows at depth three");
        assert_eq!(summary.records, 4);
        assert_eq!(summary.cuts, 3);
        assert_eq!((summary.at_first, summary.early, summary.late), (1, 1, 1));
        // one search each at indices 0, 2 and 5, so 1 + 3 + 6 searched
        // moves over the cuts, and the held row searched all 31
        assert_eq!(summary.searched_at_cuts, 10);
        assert_eq!(summary.searched_at_held, 31);
        assert_eq!(summary.classes, [1, 1, 0, 1, 0]);
        assert_eq!(summary.unscored_cuts, 1);
        assert!(
            report.to_string().contains(
                "depth 3 records 4 cuts 3 rate 75.00% index0 33.33% index1-3 33.33% \
                 index4+ 33.33% searched cut 3.3 held 31.0 table 33.33% capture 33.33% \
                 promotion 0.00% killer 33.33% quiet 0.00% unscored 33.33%"
            ),
            "{}",
            report
        );
    }

    #[test]
    fn each_depth_is_summarised_on_its_own() {
        let report = report_of(vec![
            made_up(1, cut_at(0, Class::Capture)),
            made_up(1, None),
            made_up(3, cut_at(1, Class::Quiet)),
        ]);
        let depths: Vec<u8> = report.summaries().iter().map(|s| s.depth).collect();
        assert_eq!(depths, vec![1, 3]);
        assert!(report.summary(2).is_none());
        let text = report.to_string();
        assert!(
            text.contains("depth 1 records 2 cuts 1 rate 50.00% "),
            "{}",
            text
        );
        assert!(
            text.contains("depth 3 records 1 cuts 1 rate 100.00% "),
            "{}",
            text
        );
    }

    #[test]
    fn a_depth_with_no_cuts_prints_no_cut_shares() {
        let report = report_of(vec![made_up(2, None)]);
        let text = report.to_string();
        assert!(
            text.contains(
                "depth 2 records 1 cuts 0 rate 0.00% index0 - index1-3 - index4+ - \
                 searched cut - held 31.0 table - capture - promotion - killer - quiet - \
                 unscored -"
            ),
            "{}",
            text
        );
    }

    #[test]
    fn the_header_says_when_the_run_was_capped_or_dropped_something() {
        let mut report = report_of(Vec::new());
        let quiet_run = report.to_string();
        assert!(
            quiet_run.starts_with("cutoffs depth 4 every 10 positions 1 events 400 records 0\n"),
            "{}",
            quiet_run
        );
        assert!(!quiet_run.contains("overflow"), "{}", quiet_run);
        assert!(quiet_run.contains("\nrecords 0\n"), "{}", quiet_run);
        report.cap = 25;
        report.overflowed = 12;
        assert!(
            report.to_string().starts_with(
                "cutoffs depth 4 every 10 cap 25 positions 1 events 400 records 0 overflow 12\n"
            ),
            "{}",
            report
        );
    }

    #[test]
    fn a_run_records_rows_that_match_their_positions() {
        let report = run(&suite(), 4, 1, DEFAULT_CAP);
        assert_eq!(report.positions, 2);
        assert!(!report.rows.is_empty(), "nothing was recorded");
        assert!(report.events >= report.rows.len() as u64);
        for row in &report.rows {
            let board = Board::from_fen(&row.fen).unwrap_or_else(|e| panic!("{}: {}", row.fen, e));
            assert_eq!(board.in_check(), row.in_check, "{:?}", row);
            if row.generated == 0 {
                // the one way to answer without generating is the table's
                // move cutting first
                let cut = row.cut.as_ref().expect("an ungenerated node cut");
                assert_eq!(cut.class, Class::Table, "{:?}", row);
                assert_eq!(row.searched, 1, "{:?}", row);
                assert!(!row.quiets_scored, "{:?}", row);
            } else {
                let moves = if row.in_check {
                    board.evasions()
                } else {
                    board.generate_moves()
                };
                assert_eq!(row.generated, moves.len(), "{:?}", row);
                assert!(row.searched <= row.generated, "{:?}", row);
            }
            if let Some(cut) = &row.cut {
                assert_eq!(cut.index, row.searched - 1, "{:?}", row);
                if cut.class == Class::Quiet || cut.class == Class::Killer {
                    assert!(cut.history <= row.history_max, "{:?}", row);
                }
            }
            assert!(row.cost >= row.searched as u64, "{:?}", row);
        }
        assert!(report.rows.iter().any(|row| row.cut.is_some()));
        assert!(report.rows.iter().any(|row| row.cut.is_none()));
        // and a full record of two positions holds a table move cutting
        // before generation
        assert!(
            report.rows.iter().any(|row| row
                .cut
                .as_ref()
                .is_some_and(|cut| cut.class == Class::Table && cut.index == 0)),
            "no table move cutoff was recorded"
        );
    }

    #[test]
    fn a_full_record_holds_a_killer_cutting_late() {
        let report = run(&suite(), 4, 1, DEFAULT_CAP);
        let killer = report
            .rows
            .iter()
            .filter_map(|row| row.cut.as_ref().map(|cut| (row, cut)))
            .find(|(_, cut)| cut.class == Class::Killer && cut.index >= 1)
            .expect("no killer cut past the front");
        assert_eq!(killer.1.index, killer.0.searched - 1);
        assert!(killer.1.history <= killer.0.history_max);
    }

    /// Some cuts are made by a move that was scouted shallower first, and
    /// their rows say so. The first move of a node never is, nor is any
    /// move at a node too shallow to reduce at. Such cuts are few, one in
    /// fifty or a hundred of the late ones, so the search runs deep enough
    /// to hold several.
    #[test]
    fn a_cut_says_whether_its_move_was_reduced() {
        let report = run(&suite(), 7, 1, DEFAULT_CAP);
        let late: Vec<(u8, bool)> = report
            .rows
            .iter()
            .filter_map(|row| row.cut.as_ref().map(|cut| (row.depth, cut)))
            .inspect(|(_, cut)| assert!(cut.index >= 1 || !cut.reduced))
            .filter(|(_, cut)| cut.index >= 1)
            .map(|(depth, cut)| (depth, cut.reduced))
            .collect();
        assert!(late.iter().any(|(_, reduced)| *reduced));
        let shallow = || {
            late.iter()
                .filter(|(depth, _)| *depth < LATE_MOVE_MIN_DEPTH)
        };
        assert!(shallow().count() > 0, "no later move cut at a shallow node");
        assert!(shallow().all(|(_, reduced)| !reduced));
    }

    #[test]
    fn recording_leaves_the_measured_search_where_it_was() {
        reservoir_leaves_the_search_where_it_was::<Event>(4, SearchConfig::default());
    }

    #[test]
    fn a_rate_of_zero_is_reported_as_the_rate_that_ran() {
        let report = run(&suite(), 0, 0, 50);
        assert_eq!(report.depth, 1);
        assert_eq!(report.every, 1);
        assert!(
            report
                .to_string()
                .starts_with("cutoffs depth 1 every 1 cap 50 "),
            "{}",
            report
        );
    }
}
