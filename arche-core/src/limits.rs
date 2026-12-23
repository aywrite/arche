// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! What bounds a single search: the clock it may spend and the nodes it may
//! visit, measured from the moment the search began.
//!
//! One value answers every question the search asks about stopping, so
//! that the node count and the time a search reports are read from the
//! same place. A limit reached is what `SearchOutcome::Aborted` means; the
//! depth asked for is not a limit, since reaching it is how a search
//! finishes.

use std::time::{Duration, Instant};

/// How many nodes pass between reads of the clock. Reading it on every node
/// costs more than the few thousand nodes an overrun can add.
const POLL_INTERVAL: u64 = 3000;

/// How many nodes the first depth visits before anything may stop it. A
/// search told to stop before it began still has this much to choose its
/// move with, and an ordinary first depth ends well inside it: the dearest
/// of the 1,910 positions in the suites takes 1,310. With eight queens a
/// side the captures alone can take tens of millions.
pub(crate) const FIRST_DEPTH_NODES: u64 = 20_000;

/// The share of a budget past which another iteration is not begun, as a
/// percentage, before the root has said how settled it is.
///
/// The games keep it here: 55% lost and 65% measured nothing (the roadmap
/// has both). It was first put where an iteration begun at the line would
/// get half of itself done by the end of the budget, before the search had
/// any pruning beyond the transposition table. That took every search to
/// stop at the budget, where one on a game clock now runs on to its limit,
/// so the derivation no longer says where the line should go. Those matches
/// moved the line for every move. The constants below move it a depth at a
/// time, on what the root says, and leave it here where the root's nodes
/// say nothing and the move has been kept for three to five depths.
const SOFT_LIMIT_PERCENT: u128 = 45;

/// Once a depth has been answered the line moves with how much of that
/// depth's nodes went to the move it chose: down to `SETTLED_PERCENT` when
/// the move took `SETTLED_PERMILLE` of them or more, up to
/// `UNSETTLED_PERCENT` when it took from `TABLE_ANSWERED_PERMILLE` up to
/// `UNSETTLED_PERMILLE`, and on a straight line between. A move that took
/// most of the tree has had its alternatives refuted cheaply and seldom
/// changes at the next depth; one that took a minority has rivals that
/// cost as much as it did.
const SETTLED_PERCENT: u128 = 30;
const SETTLED_PERMILLE: u128 = 900;
const UNSETTLED_PERCENT: u128 = 60;
const UNSETTLED_PERMILLE: u128 = 500;

/// Under this many thousandths the chosen move's nodes say nothing either
/// way and the node share leaves the line at `SOFT_LIMIT_PERCENT`. The table takes cutoffs
/// at open windows, so a move it answered from an entry costs a handful of
/// nodes while its rivals cost a search: cheap to confirm, not contested.
/// In 200 games of a 10+0.1 match replayed at a node budget, over the
/// depths ending where the line decides, a move under a tenth kept its
/// answer at the next depth 96% of the time, one over nine tenths 98.5%,
/// and one between a tenth and a half 80% to 85%.
const TABLE_ANSWERED_PERMILLE: u128 = 100;

/// The line after a depth that chose another move than the depth before
/// it, whatever its nodes say. Still under the share.
const CHANGED_PERCENT: u128 = 65;

/// A move kept for one depth since it was last changed sets the line no
/// lower than `KEPT_ONCE_PERCENT`, and one kept for two no lower than
/// `KEPT_TWICE_PERCENT`. Over 1,600 positions from
/// games against other engines, searched to the nodes the game spent, a
/// move just changed was changed again at the next depth 46% of the time,
/// one kept once 31%, one kept twice 24% and one kept six depths or more
/// 6%.
const KEPT_ONCE_PERCENT: u128 = 55;
const KEPT_TWICE_PERCENT: u128 = 50;

/// A move kept for this many depths in a row or more sets the line no
/// higher than `LONG_KEPT_PERCENT`. The cap gives back what the
/// two floors spend: replayed on node clocks over 1,200 of those positions,
/// the three together spend 0.999 of what the line spent without them.
const LONG_KEPT_DEPTHS: u32 = 6;
const LONG_KEPT_PERCENT: u128 = 42;

/// How a completed depth spent its nodes at the root and how long it has
/// kept its move, which is what the soft line reads.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RootNodes {
    /// The nodes searched under the move the depth chose, over every
    /// search of the depth (the aspiration re-searches included).
    pub chosen: u64,
    /// The nodes searched under every root move, over the same searches.
    pub total: u64,
    /// Whether the move chosen differs from the one the depth before chose.
    pub changed: bool,
    /// How many depths in a row before this one chose the same move: zero
    /// at the first depth and at a depth that changed it, one at the depth
    /// after either.
    pub kept: u32,
}

impl RootNodes {
    /// The soft line this depth sets for the next, as a percentage of the
    /// share.
    pub fn soft_line_percent(self) -> u128 {
        if self.changed {
            return CHANGED_PERCENT;
        }
        let line = self.node_share_percent();
        match self.kept {
            1 => line.max(KEPT_ONCE_PERCENT),
            2 => line.max(KEPT_TWICE_PERCENT),
            LONG_KEPT_DEPTHS.. => line.min(LONG_KEPT_PERCENT),
            _ => line,
        }
    }

    /// The line the chosen move's share of the depth's nodes sets.
    fn node_share_percent(self) -> u128 {
        if self.total == 0 {
            return SOFT_LIMIT_PERCENT;
        }
        let permille = self.chosen as u128 * 1000 / self.total as u128;
        if permille < TABLE_ANSWERED_PERMILLE {
            return SOFT_LIMIT_PERCENT;
        }
        let permille = permille.clamp(UNSETTLED_PERMILLE, SETTLED_PERMILLE);
        SETTLED_PERCENT
            + (UNSETTLED_PERCENT - SETTLED_PERCENT) * (SETTLED_PERMILLE - permille)
                / (SETTLED_PERMILLE - UNSETTLED_PERMILLE)
    }
}

/// The clock a search runs under, and what the caller meant by it. A share
/// of a game clock is this side's guess at what the move is worth, so time
/// left unspent is there for the moves after; a move time asked for
/// exactly that much thinking and there is nothing to save it for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Clock {
    /// A share of a running game clock, worked out from what is left of it,
    /// and the limit a depth begun inside the share may run on to.
    Share { share: Duration, limit: Duration },
    /// A time the caller named, spent as named.
    Fixed(Duration),
}

impl Clock {
    /// A share with no room past it.
    pub fn share(share: Duration) -> Self {
        Clock::Share {
            share,
            limit: share,
        }
    }

    /// What the move is planned to take: the share, or the time named. The
    /// soft line is read against it.
    pub fn budget(self) -> Duration {
        match self {
            Clock::Share { share, .. } => share,
            Clock::Fixed(budget) => budget,
        }
    }

    /// How long the search may run, whichever kind of clock this is.
    pub fn deadline(self) -> Duration {
        match self {
            Clock::Share { limit, .. } => limit,
            Clock::Fixed(budget) => budget,
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Limits {
    /// When the search began. The clock and the elapsed time reported
    /// beside a node count are both measured from here.
    started: Instant,
    /// The clock the search runs under, or none for no clock.
    clock: Option<Clock>,
    /// The most nodes it may visit, u64::MAX for no budget.
    nodes: u64,
    /// The node count at which the limits are first looked at.
    first_check: u64,
}

impl Limits {
    /// A search starting now under the clock and node budget given: what a
    /// protocol adapter calls when a `go` arrives, so the clock starts with
    /// the command.
    pub fn starting_now(clock: Option<Clock>, nodes: Option<u64>) -> Self {
        Self::starting_at(Instant::now(), clock, nodes.unwrap_or(u64::MAX))
    }

    /// The same from a stated moment, which lets a test start a clock in
    /// the past rather than wait for one to run out.
    pub fn starting_at(started: Instant, clock: Option<Clock>, nodes: u64) -> Self {
        Self {
            started,
            clock,
            nodes,
            first_check: 0,
        }
    }

    /// No clock and no node budget: the search runs to the depth asked of
    /// it. Not the protocol's `go infinite`, whose `stop` comes from
    /// another thread and rides on `SearchParameters`, read at the same
    /// poll.
    pub fn unlimited() -> Self {
        Self::starting_at(Instant::now(), None, u64::MAX)
    }

    /// Whether the search must stop now, having visited this many nodes.
    pub fn expired(&self, nodes: u64) -> bool {
        nodes >= self.nodes
            || self
                .clock
                .is_some_and(|clock| self.started.elapsed() >= clock.deadline())
    }

    /// Whether another iteration of a deepening search is worth beginning,
    /// with `expired` as the backstop, given how the last completed depth
    /// spent its nodes at the root. Only a share of a game clock is given
    /// up early, at the line `RootNodes::soft_line_percent` reads, since
    /// only that leaves the rest for the moves after this one. Nothing is
    /// given up before a depth has been answered, which is `None`.
    pub fn worth_another_iteration(&self, last: Option<RootNodes>) -> bool {
        let Some(last) = last else {
            return true;
        };
        match self.clock {
            // nanoseconds in a u128: multiplying the durations themselves
            // panics on a clock large enough to overflow
            Some(Clock::Share { share: budget, .. }) => {
                self.started.elapsed().as_nanos() * 100
                    < budget.as_nanos() * last.soft_line_percent()
            }
            _ => true,
        }
    }

    /// The node count at which to look at the limits for the first time: the
    /// start, except in the first depth of a deepening search.
    pub fn first_check(&self) -> u64 {
        self.first_check
    }

    /// The node count at which to look at the limits again: every
    /// `POLL_INTERVAL` nodes, or the node budget itself if that comes
    /// first, so a fixed node search stops on the node it names.
    pub fn next_check_after(&self, nodes: u64) -> u64 {
        nodes.saturating_add(POLL_INTERVAL).min(self.nodes)
    }

    /// How long the search has been running.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// The clock, for a protocol adapter's tests to read back.
    pub fn clock(&self) -> Option<Clock> {
        self.clock
    }

    /// The node budget, likewise.
    pub fn node_budget(&self) -> u64 {
        self.nodes
    }

    /// The limits one iteration of a deepening search runs under. The clock
    /// applies as it stands, and the budget is what the iterations before
    /// this one left. Until a depth has been answered neither is looked at
    /// for `FIRST_DEPTH_NODES`, so an ordinary first depth always finishes.
    pub fn for_iteration(&self, answered: bool, spent: u64) -> Self {
        Self {
            started: self.started,
            clock: self.clock,
            // a search with no budget keeps none
            nodes: if self.nodes == u64::MAX {
                u64::MAX
            } else {
                self.nodes.saturating_sub(spent)
            },
            first_check: if answered { 0 } else { FIRST_DEPTH_NODES },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Clock, FIRST_DEPTH_NODES, Limits, POLL_INTERVAL, RootNodes, SOFT_LIMIT_PERCENT};
    use pretty_assertions::assert_eq;
    use std::time::{Duration, Instant};

    /// A depth whose chosen move took this many of its thousand nodes, kept
    /// for three depths, which neither floor nor the cap touches.
    fn took(chosen: u64) -> RootNodes {
        RootNodes {
            chosen,
            total: 1000,
            changed: false,
            kept: 3,
        }
    }

    /// A depth answered with the line where it stood before the root was
    /// read.
    fn answered() -> Option<RootNodes> {
        Some(took(700))
    }

    /// A search whose clock ran out before it started.
    fn already_spent() -> Limits {
        Limits::starting_at(
            Instant::now() - Duration::from_secs(1),
            Some(Clock::share(Duration::from_millis(1))),
            u64::MAX,
        )
    }

    /// A search on a budget of a second, that much of it already gone.
    fn a_second_of(kind: fn(Duration) -> Clock, spent: Duration) -> Limits {
        Limits::starting_at(
            Instant::now() - spent,
            Some(kind(Duration::from_secs(1))),
            u64::MAX,
        )
    }

    #[test]
    fn an_unlimited_search_never_expires() {
        let limits = Limits::unlimited();
        assert!(!limits.expired(0));
        assert!(!limits.expired(u64::MAX - 1));
    }

    #[test]
    fn a_spent_clock_expires_before_a_node_is_visited() {
        assert!(already_spent().expired(0));
    }

    #[test]
    fn a_node_budget_expires_on_the_node_it_names() {
        let limits = Limits::starting_at(Instant::now(), None, 100);
        assert!(!limits.expired(99));
        assert!(limits.expired(100));
    }

    #[test]
    fn the_next_check_is_a_poll_interval_away_or_the_budget() {
        let unlimited = Limits::unlimited();
        assert_eq!(unlimited.next_check_after(0), POLL_INTERVAL);
        assert_eq!(unlimited.next_check_after(10), POLL_INTERVAL + 10);

        // the budget lands exactly rather than at the poll after it
        let budgeted = Limits::starting_at(Instant::now(), None, 50);
        assert_eq!(budgeted.next_check_after(0), 50);
    }

    #[test]
    fn the_next_check_does_not_overflow_at_the_end_of_the_count() {
        let limits = Limits::unlimited();
        assert_eq!(limits.next_check_after(u64::MAX), u64::MAX);
    }

    #[test]
    fn the_first_depth_is_not_looked_at_until_it_has_had_its_nodes() {
        let limits = already_spent();
        assert_eq!(limits.first_check(), 0);
        let first = limits.for_iteration(false, 0);
        assert_eq!(first.first_check(), FIRST_DEPTH_NODES);
        assert!(
            first.expired(FIRST_DEPTH_NODES),
            "depth one had no clock to stop it"
        );
        assert_eq!(limits.for_iteration(true, 0).first_check(), 0);
    }

    #[test]
    fn a_spent_clock_is_armed_once_a_depth_has_been_answered() {
        let later = already_spent().for_iteration(true, 0);
        assert!(later.expired(0));
    }

    #[test]
    fn an_iteration_gets_what_the_ones_before_it_left() {
        let limits = Limits::starting_at(Instant::now(), None, 1000);
        assert_eq!(limits.for_iteration(true, 400).node_budget(), 600);
    }

    #[test]
    fn an_iteration_after_the_budget_is_gone_has_none_left() {
        let limits = Limits::starting_at(Instant::now(), None, 100);
        let left = limits.for_iteration(true, 500);
        assert_eq!(left.node_budget(), 0);
        assert!(left.expired(0));
    }

    #[test]
    fn an_iteration_is_not_begun_once_the_soft_share_of_a_clock_has_gone() {
        // well clear of the boundary on both sides: the call reads the
        // clock again, so a test a millisecond from the share would fail on
        // any scheduling stall that long
        let soft = Duration::from_millis(SOFT_LIMIT_PERCENT as u64 * 10);
        assert!(
            a_second_of(Clock::share, soft - Duration::from_millis(50))
                .worth_another_iteration(answered())
        );
        assert!(
            !a_second_of(Clock::share, soft + Duration::from_millis(50))
                .worth_another_iteration(answered())
        );
    }

    #[test]
    fn the_line_falls_as_the_chosen_move_takes_more_of_the_depth() {
        // written out rather than computed, so moving a constant fails here
        let lines: Vec<u128> = [100, 500, 600, 700, 800, 900, 1000]
            .into_iter()
            .map(|chosen| took(chosen).soft_line_percent())
            .collect();
        assert_eq!(lines, vec![60, 60, 52, 45, 37, 30, 30]);
    }

    #[test]
    fn a_move_the_table_answered_leaves_the_node_share_line_where_it_was() {
        for chosen in [0, 1, 99] {
            assert_eq!(took(chosen).soft_line_percent(), SOFT_LIMIT_PERCENT);
        }
    }

    #[test]
    fn a_depth_that_changed_its_move_sets_the_highest_line() {
        for chosen in [0, 50, 700, 1000] {
            let changed = RootNodes {
                changed: true,
                kept: 0,
                ..took(chosen)
            };
            assert_eq!(changed.soft_line_percent(), 65);
        }
    }

    #[test]
    fn a_move_kept_once_or_twice_sets_the_line_no_lower_than_its_floor() {
        let kept = |chosen, kept| RootNodes {
            kept,
            ..took(chosen)
        };
        // written out rather than computed, so moving a constant fails here
        for chosen in [0, 50, 700, 1000] {
            assert_eq!(kept(chosen, 1).soft_line_percent(), 55);
            assert_eq!(kept(chosen, 2).soft_line_percent(), 50);
        }
        // a contested root's line is already above both floors
        assert_eq!(kept(400, 1).soft_line_percent(), 60);
        assert_eq!(kept(400, 2).soft_line_percent(), 60);
        // and from the third depth kept the nodes set it alone
        for depths in 3..6 {
            assert_eq!(kept(1000, depths).soft_line_percent(), 30);
            assert_eq!(kept(700, depths).soft_line_percent(), 45);
        }
    }

    #[test]
    fn a_move_kept_six_depths_sets_the_line_no_higher_than_its_cap() {
        let kept = |chosen, kept| RootNodes {
            kept,
            ..took(chosen)
        };
        for depths in [6, 7, 40] {
            assert_eq!(kept(400, depths).soft_line_percent(), 42);
            assert_eq!(kept(700, depths).soft_line_percent(), 42);
            assert_eq!(kept(50, depths).soft_line_percent(), 42);
            // a settled root's line is already under the cap
            assert_eq!(kept(1000, depths).soft_line_percent(), 30);
        }
        assert_eq!(kept(400, 5).soft_line_percent(), 60);
    }

    #[test]
    fn a_depth_with_no_root_nodes_keeps_the_node_share_line_where_it_was() {
        let empty = RootNodes {
            chosen: 0,
            total: 0,
            changed: false,
            kept: 3,
        };
        assert_eq!(empty.soft_line_percent(), SOFT_LIMIT_PERCENT);
        // the floors and the cap read the count whatever the nodes say
        let kept = |kept| RootNodes { kept, ..empty };
        assert_eq!(
            [1, 2, 6].map(|depths| kept(depths).soft_line_percent()),
            [55, 50, 42]
        );
    }

    #[test]
    fn the_root_moves_the_line_an_iteration_is_begun_under() {
        // each elapsed share sits at least five points from every line it
        // is read against, since the call reads the clock again
        let at = |percent: u64| a_second_of(Clock::share, Duration::from_millis(percent * 10));
        // a settled root gives up where the line before it did not
        assert!(at(38).worth_another_iteration(answered()));
        assert!(!at(38).worth_another_iteration(Some(took(950))));
        // a contested root carries on where the line before it gave up
        assert!(!at(52).worth_another_iteration(answered()));
        assert!(at(52).worth_another_iteration(Some(took(400))));
        assert!(!at(52).worth_another_iteration(Some(took(50))));
        // and a changed move further still, short of the share
        let changed = RootNodes {
            changed: true,
            kept: 0,
            ..took(950)
        };
        assert!(at(60).worth_another_iteration(Some(changed)));
        assert!(!at(70).worth_another_iteration(Some(changed)));
    }

    #[test]
    fn a_named_move_time_is_spent_to_its_deadline() {
        // an elapsed share that a clock budget would refuse is still begun
        let late = Duration::from_millis(990);
        assert!(a_second_of(Clock::Fixed, late).worth_another_iteration(answered()));
        assert!(!a_second_of(Clock::share, late).worth_another_iteration(answered()));
    }

    #[test]
    fn a_depth_under_way_runs_past_the_share_to_its_limit() {
        // a second and a half into a share of a second that may run to two
        let limits = Limits::starting_at(
            Instant::now() - Duration::from_millis(1_500),
            Some(Clock::Share {
                share: Duration::from_secs(1),
                limit: Duration::from_secs(2),
            }),
            u64::MAX,
        );
        assert!(!limits.expired(0), "the share was read as the deadline");
        assert!(
            !limits.worth_another_iteration(answered()),
            "a depth was begun past the share"
        );
    }

    #[test]
    fn every_iteration_keeps_the_limit_past_the_share() {
        let clock = Clock::Share {
            share: Duration::from_secs(1),
            limit: Duration::from_secs(3),
        };
        let limits = Limits::starting_now(Some(clock), None);
        assert_eq!(limits.for_iteration(true, 5_000).clock(), Some(clock));
    }

    #[test]
    fn a_search_on_no_clock_begins_every_iteration_it_is_asked_for() {
        assert!(
            Limits::starting_at(Instant::now(), None, 1_000).worth_another_iteration(answered()),
            "a node budget was cut short by the clock"
        );
        assert!(Limits::unlimited().worth_another_iteration(answered()));
    }

    #[test]
    fn the_first_iteration_is_begun_whatever_the_clock_says() {
        assert!(already_spent().worth_another_iteration(None));
        assert!(!already_spent().worth_another_iteration(answered()));
    }

    #[test]
    fn an_iteration_measures_the_clock_from_when_the_search_began() {
        let started = Instant::now() - Duration::from_secs(1);
        let limits = Limits::starting_at(
            started,
            Some(Clock::share(Duration::from_secs(2))),
            u64::MAX,
        );
        // the second iteration does not start the two seconds again
        assert!(limits.for_iteration(true, 0).elapsed() >= Duration::from_secs(1));
    }

    #[test]
    fn a_search_with_no_node_limit_never_takes_one_from_the_deepening() {
        let limits = Limits::starting_now(Some(Clock::share(Duration::from_secs(1))), None);
        assert_eq!(limits.node_budget(), u64::MAX);
        assert_eq!(limits.for_iteration(true, 5_000).node_budget(), u64::MAX);
    }
}
