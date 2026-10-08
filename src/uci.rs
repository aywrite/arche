// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

use crate::command::{Command, Keyword};
use crate::params::{Param, Params};
use crate::session::{self, SessionControl, SharedWriter, first_word, report_panics_to};
use crate::time_control::{DEFAULT_MOVE_OVERHEAD_MS, GameMoves, TimeControl};
use arche_core::{
    Color, Engine, Limits, Play, Score, ScoreBound, SearchConfig, SearchOutcome, SearchParameters,
    SearchResult, bench,
};
use std::fmt;
use std::io::{BufRead, Stdout, Write};
use std::ops::RangeInclusive;
use std::path::Path;

/// The `Hash` option's range in megabytes, which `bench hash` shares. The top
/// is 16GiB, or less on a target whose usize cannot address that much.
const HASH_MIN_MB: u64 = 1;
const HASH_MAX_MB: u64 = {
    let addressable = (usize::MAX / (1024 * 1024)) as u64;
    if addressable < 16 * 1024 {
        addressable
    } else {
        16 * 1024
    }
};

/// The engine's own default, so the handshake names the table asked for at
/// startup.
const HASH_DEFAULT_MB: u64 = (arche_core::DEFAULT_TABLE_BYTES / (1024 * 1024)) as u64;

const _: () = assert!(HASH_DEFAULT_MB >= HASH_MIN_MB && HASH_DEFAULT_MB <= HASH_MAX_MB);

/// The `Move Overhead` option's range, in milliseconds. Zero holds
/// nothing back. Five seconds is more than a network needs,
/// and asking for it at 1+0 leaves the floor a spent clock gets.
const OVERHEAD_MIN_MS: u64 = 0;
const OVERHEAD_MAX_MS: u64 = 5_000;

// only the top: a u64 cannot fall below a minimum of zero
const _: () = assert!(DEFAULT_MOVE_OVERHEAD_MS <= OVERHEAD_MAX_MS);

/// Where a spin option's value goes. `set_spin` matches over it, so a
/// variant with no arm fails the build.
#[derive(Clone, Copy)]
enum Setting {
    Hash,
    Threads,
    MoveOverhead,
}

/// What `<empty>` stands for, as the handshake shows it and as a GUI sends it
/// back to clear a string option.
const EMPTY: &str = "<empty>";

/// What kind of thing an option is, as the handshake says it.
enum OptionKind {
    Spin {
        default: u64,
        min: u64,
        max: u64,
        setting: Setting,
    },
    /// Pressed rather than set: no value and no state to advertise.
    Button,
    /// Any text, empty by default.
    Text,
}

struct UciOption {
    name: &'static str,
    kind: OptionKind,
}

/// The options in handshake order. Both the handshake and `setoption` read
/// them from here.
const OPTIONS: &[UciOption] = &[
    UciOption {
        name: "Hash",
        kind: OptionKind::Spin {
            default: HASH_DEFAULT_MB,
            min: HASH_MIN_MB,
            max: HASH_MAX_MB,
            setting: Setting::Hash,
        },
    },
    UciOption {
        name: "Clear Hash",
        kind: OptionKind::Button,
    },
    // a range of one, so an interface reads the engine as single threaded
    // before a match rather than during it
    UciOption {
        name: "Threads",
        kind: OptionKind::Spin {
            default: 1,
            min: 1,
            max: 1,
            setting: Setting::Threads,
        },
    },
    UciOption {
        name: "Move Overhead",
        kind: OptionKind::Spin {
            default: DEFAULT_MOVE_OVERHEAD_MS,
            min: OVERHEAD_MIN_MS,
            max: OVERHEAD_MAX_MS,
            setting: Setting::MoveOverhead,
        },
    },
    // named as Stockfish names it, so an interface that offers the option
    // for one offers it for this
    UciOption {
        name: "Debug Log File",
        kind: OptionKind::Text,
    },
];

impl UciOption {
    fn advert(&self) -> String {
        match self.kind {
            OptionKind::Spin {
                default, min, max, ..
            } => format!(
                "option name {} type spin default {} min {} max {}",
                self.name, default, min, max
            ),
            OptionKind::Button => format!("option name {} type button", self.name),
            OptionKind::Text => format!("option name {} type string default {}", self.name, EMPTY),
        }
    }
}

/// A spin value held to its row's range, and what to say if it had to be.
#[derive(Debug, PartialEq, Eq)]
struct Held {
    value: u64,
    said: Option<String>,
}

/// Reads one spin value and holds it to the row's range.
///
/// Parsed rather than counted, since `count` reads a negative as a spent
/// clock and here a negative is refused. A number outside the range is asking
/// for more than we offer rather than a mistake, so it gets the nearest end
/// and a line quoting the word as sent. A bare `value` is refused like a
/// missing one: either way there is nothing to apply. The range is one
/// argument so that its two ends cannot be swapped.
fn read_spin(name: &str, range: RangeInclusive<u64>, params: &Params) -> Result<Held, String> {
    let Param::Read(word) = params.value("value") else {
        return Err(format!("{} was sent without a value", name));
    };
    let value = word
        .parse::<u64>()
        .map_err(|_| format!("unrecognised {} value: {}", name, word))?;
    let held = value.clamp(*range.start(), *range.end());
    let said = (held != value).then(|| {
        format!(
            "info string {} {} is outside {} to {}, using {}",
            name,
            word,
            range.start(),
            range.end(),
            held
        )
    });
    Ok(Held { value: held, said })
}

pub struct UCI<T: Engine, W: Write> {
    /// The `Move Overhead` option, in milliseconds. It survives `ucinewgame`,
    /// since it describes the connection rather than the game.
    move_overhead: u64,

    /// Whether the last position sent was refused. A `go` is then answered
    /// with the null move rather than searched on the board left behind.
    position_refused: bool,

    /// The move number of the first position searched on a clock since
    /// `ucinewgame`, where the time horizon starts to fall.
    first_move_on_clock: Option<u64>,

    engine: T,
    out: SharedWriter<W>,
}

impl<T: Engine> UCI<T, Stdout> {
    pub fn new_with_engine(engine: T) -> Self {
        Self::with_output(engine, std::io::stdout())
    }

    /// Read stdin on a thread of its own and run the session on this one.
    pub fn read_loop(&mut self) {
        self.wire(|| std::io::stdin().lock().lines());
    }
}

impl<T: Engine, W: Write + Send + 'static> UCI<T, W> {
    /// Install the panic hook on this session's writer, so the reason the
    /// engine died goes out under the same lock as every other line.
    pub fn report_panics(&self) {
        report_panics_to(self.out.clone());
    }

    /// Run this session over the input given, dispatching on this thread.
    fn wire<I, F>(&mut self, input: F)
    where
        I: Iterator<Item = std::io::Result<String>>,
        F: FnOnce() -> I + Send + 'static,
    {
        let out = self.out.clone();
        session::wire(out, input, |line, control| self.dispatch(line, control));
    }
}

impl<T: Engine, W: Write> UCI<T, W> {
    /// Separate from new_with_engine so that what is said can be captured.
    fn with_output(engine: T, out: W) -> Self {
        Self::with_writer(engine, SharedWriter::new(out))
    }

    fn with_writer(engine: T, out: SharedWriter<W>) -> Self {
        Self {
            move_overhead: DEFAULT_MOVE_OVERHEAD_MS,
            position_refused: false,
            first_move_on_clock: None,
            engine,
            out,
        }
    }

    /// Handles one line, returning false on `quit`.
    fn dispatch(&mut self, line: &str, control: &SessionControl) -> bool {
        match first_word(line) {
            "quit" => return false,
            "go" => self.parse_go(line, control),
            // taken in silence, since the protocol allows a stop at any
            // moment. The reader has already raised the flag
            "stop" => control.stop_dispatched(),
            "isready" => self.say(format_args!("readyok")),
            // forgets the table and leaves the position to the `position`
            // that follows
            "ucinewgame" => {
                self.first_move_on_clock = None;
                self.engine.new_game();
            }
            "uci" => {
                self.say(format_args!(
                    "id name {} {}",
                    env!("CARGO_PKG_NAME"),
                    env!("CARGO_PKG_VERSION")
                ));
                self.say(format_args!("id author {}", env!("CARGO_PKG_AUTHORS")));
                for option in OPTIONS {
                    self.say(format_args!("{}", option.advert()));
                }
                self.say(format_args!("uciok"));
            }
            "setoption" => {
                let result = self.set_option(line);
                self.report(result);
            }
            "position" => {
                let result = self.parse_position(line);
                self.report(result);
            }
            "display" => {
                // as info strings, so an interface passes over the dump
                // rather than parsing it
                let board = self.engine.board_display();
                for row in board.lines().filter(|row| !row.is_empty()) {
                    self.say(format_args!("info string {}", row));
                }
            }
            "bench" => self.bench(line),
            "perft" => match perft_depth(&Params::of(line)) {
                Ok(depth) => {
                    let nodes = self.engine.perft(depth);
                    self.say(format_args!(
                        "info string perft depth {} nodes {}",
                        depth, nodes
                    ));
                }
                Err(what) => self.say(format_args!("info string unrecognised {}", what)),
            },
            _ => self.say(format_args!("info string unrecognised command: {}", line)),
        }
        true
    }

    /// Writes one line. A failed write means the interface has gone, so there
    /// is no one to tell.
    fn say(&mut self, line: std::fmt::Arguments) {
        let _ = writeln!(self.out, "{}", line);
    }

    /// Says what could not be acted on as an info string and carries on.
    fn report(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.say(format_args!("info string {}", error));
        }
    }

    /// One line through the real dispatcher, with no reader thread.
    #[cfg(test)]
    fn handle(&mut self, line: &str) -> bool {
        self.dispatch(line, &SessionControl::unattended())
    }

    /// The shipped session loop with the channel filled up front and no
    /// reader thread, so nothing can interrupt a search.
    #[cfg(test)]
    fn run<R: BufRead>(&mut self, input: R) {
        let (sender, lines) = std::sync::mpsc::channel();
        for (number, line) in (0..).zip(input.lines()) {
            sender
                .send((number, line.expect("a test script reads")))
                .expect("the lines are read after the channel is filled");
        }
        drop(sender);
        let out = self.out.clone();
        session::session_loop(
            lines,
            &out,
            &SessionControl::unattended(),
            |line, control| self.dispatch(line, control),
        );
    }

    /// The same bench as the command line argument.
    fn bench(&mut self, line: &str) {
        match bench_settings(&Params::of(line)) {
            Ok(settings) => match settings.run() {
                Some(report) => self.say(format_args!("{}", report)),
                None => self.say(format_args!("info string {}", NO_AUDIT_MEMORY)),
            },
            Err(what) => self.say(format_args!("info string unrecognised bench {}", what)),
        }
    }

    /// `setoption name <option> [value <value>]`. The name is every word
    /// between `name` and `value` (`Clear Hash` has two), matched ignoring
    /// case as the protocol asks. An unknown option is said back.
    fn set_option(&mut self, line: &str) -> Result<(), String> {
        let params = Params::of(line);
        let Some(name) = params.phrase("name", "value") else {
            return Err(format!("setoption without an option name: {}", line));
        };
        let Some(option) = OPTIONS
            .iter()
            .find(|option| option.name.eq_ignore_ascii_case(&name))
        else {
            return Err(format!("unrecognised option: {}", name));
        };
        match option.kind {
            // every button empties the table, since `Clear Hash` is the only
            // one; a second would want an enum beside `Setting`. The killers
            // and the history already start empty at every `go`
            OptionKind::Button => {
                self.engine.clear_table();
                Ok(())
            }
            // every text option is the log, since it is the only one
            OptionKind::Text => self.set_log(line),
            OptionKind::Spin {
                min, max, setting, ..
            } => self.set_spin(option.name, min..=max, setting, &params),
        }
    }

    /// Opens the debug log at the path given, or closes it for an empty one.
    /// The path is the rest of the line as sent, so it can hold spaces.
    fn set_log(&mut self, line: &str) -> Result<(), String> {
        let path = word_at(line, "value").map_or("", |(_, rest)| rest.trim());
        if path.is_empty() || path == EMPTY {
            self.out.close_log();
            return Ok(());
        }
        self.out
            .open_log(Path::new(path), line)
            .map_err(|error| format!("could not open the debug log {}: {}", path, error))
    }

    fn set_spin(
        &mut self,
        name: &str,
        range: RangeInclusive<u64>,
        setting: Setting,
        params: &Params,
    ) -> Result<(), String> {
        let Held { value, said } = read_spin(name, range, params)?;
        if let Some(said) = said {
            self.say(format_args!("{}", said));
        }
        match setting {
            // rebuilding the table empties it, which is what the protocol
            // expects of a size change
            Setting::Hash => {
                if !self.engine.set_table_bytes(value as usize * 1024 * 1024) {
                    return Err(format!(
                        "no memory for a {}MB table, keeping the one we have",
                        value
                    ));
                }
            }
            // held to one and said rather than refused: declining a match
            // configured for four threads is worse than playing it on one
            Setting::Threads => {}
            Setting::MoveOverhead => self.move_overhead = value,
        }
        Ok(())
    }

    /// A position that cannot be read keeps the one before it, and a move
    /// that cannot be played leaves the position at the last one that could
    /// be. The interface is expected to send the whole line again rather than
    /// carry on from a position we rejected, and a `go` is refused until it
    /// does.
    fn parse_position(&mut self, line: &str) -> Result<(), String> {
        // cleared only once the whole line has been set
        self.position_refused = true;
        // trimmed first, as the dispatcher reads the line
        let position_string = line
            .trim_start()
            .strip_prefix("position")
            .unwrap_or(line)
            .trim();
        // startposmoves is not startpos
        let (start, move_list) = match word_at(position_string, "moves") {
            Some((before, after)) => (before.trim(), Some(after)),
            None => (position_string, None),
        };
        // whole words: startposx is not startpos
        if start == "startpos" {
            self.engine.parse_fen(arche_core::STARTING_FEN)?;
        } else if let Some(fen) = start
            .strip_prefix("fen")
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            self.engine.parse_fen(fen.trim())?;
        } else {
            return Err(format!("unrecognised position: {}", start));
        }

        if let Some(moves) = move_list {
            for m in moves.split_whitespace() {
                if let Err(why) = self.engine.make_move_str(m.trim()) {
                    return Err(format!("could not play {}: {}", m, why));
                }
            }
        }
        self.position_refused = false;
        Ok(())
    }

    /// A `go`. The reader thread's stop flag rides into the search, and a go
    /// that holds its answer waits here for the stop.
    fn parse_go(&mut self, line: &str, control: &SessionControl) {
        // answered at once, held or not: there is no search to stop
        let go = match self.read_go(line) {
            Ok(go) => go,
            Err(why) => {
                control.answered();
                self.say(format_args!("info string {}", why));
                self.say(format_args!("bestmove 0000"));
                return;
            }
        };
        let sp = SearchParameters::stoppable(go.depth, go.limits(), control.handle());

        // the closure writes while the engine is borrowed for the search, so
        // it goes to the writer directly rather than through say
        let out = &mut self.out;
        let mut reported = Reported::default();
        let outcome = self
            .engine
            .iterative_deepening_search(sp, |depth, result, pv, bound| {
                let pv = pv.to_string();
                let line = format_info(depth, result, &pv, bound);
                if bound != ScoreBound::Upper {
                    reported.answer = Some(Answer {
                        depth,
                        selective_depth: result.selective_depth,
                        best_move: result.best_move,
                        score: result.score,
                        bound,
                        pv,
                    });
                }
                let _ = writeln!(out, "{}", line);
                reported.written = Some(line);
            });
        self.say_the_search_total(&outcome, &reported);
        // even a search that ran out of depths waits to be told
        if go.holds_its_answer() {
            control.wait_for_stop();
        }
        // before the bestmove, which an interface may follow at once with a
        // setoption and an isready the loop has to answer after it
        control.answered();
        match outcome {
            SearchOutcome::Complete(result, _) | SearchOutcome::Aborted(Some(result)) => {
                self.say(format_args!("bestmove {}", result.best_move));
            }
            SearchOutcome::GameOver => {
                self.say(format_args!("info string no legal moves identified"));
                // 0000, the protocol's null move
                self.say(format_args!("bestmove 0000"));
            }
            SearchOutcome::Aborted(None) => self.say(format_args!("bestmove 0000")),
        }
    }

    /// What a `go` asks for, or why it cannot be searched.
    fn read_go(&mut self, line: &str) -> Result<Go, String> {
        if self.position_refused {
            return Err("no position to search: the last one sent was refused".to_string());
        }
        let mut go = Go::of(
            &Params::of(line),
            self.engine.active_color(),
            self.move_overhead,
        )?;
        if go.time.time.is_some() {
            let now = self.engine.move_number();
            // an earlier move than the first is a new game that came without
            // a ucinewgame, or a takeback, and either starts the count again
            let first = self
                .first_move_on_clock
                .filter(|&first| first <= now)
                .unwrap_or(now);
            self.first_move_on_clock = Some(first);
            go.time.game = GameMoves { first, now };
        }
        Ok(go)
    }

    /// The last info line, said for the whole search rather than an iteration.
    ///
    /// Info lines come from finished iterations, and an interrupted one is
    /// reported only where the root swapped its move or the first depth was
    /// stopped. Without this line the count a match harness copies from the
    /// last line into the game record leaves out the deepest iteration.
    ///
    /// Only the nodes, the time and the table's fill come from the outcome.
    /// The other columns are the last answering report's, so they read as
    /// before. They can lag the answer by an iteration (an interrupted
    /// iteration that kept the move is not reported), and printing its score
    /// would need a depth, which a `SearchResult` does not carry.
    ///
    /// Nothing is said when the line would repeat the one just written.
    fn say_the_search_total(&mut self, outcome: &SearchOutcome, reported: &Reported) {
        let spent = match outcome {
            SearchOutcome::Complete(result, _) | SearchOutcome::Aborted(Some(result)) => result,
            // neither carries a result, and both answer 0000
            SearchOutcome::Aborted(None) | SearchOutcome::GameOver => return,
        };
        // even a first depth that was stopped reports the move it answers
        // with, so a real search always has a report here
        let Some(answer) = &reported.answer else {
            return;
        };
        // the line opens with the move the bestmove names, which is what
        // fastchess warns about when it does not
        debug_assert_eq!(
            answer.best_move, spent.best_move,
            "the last line said names a move the search did not answer with"
        );
        let line = format_info(
            answer.depth,
            &SearchResult {
                nodes: spent.nodes,
                elapsed: spent.elapsed,
                selective_depth: answer.selective_depth,
                best_move: answer.best_move,
                score: answer.score,
                hashfull: spent.hashfull,
            },
            &answer.pv,
            answer.bound,
        );
        if reported.written.as_deref() != Some(line.as_str()) {
            self.say(format_args!("{}", line));
        }
    }
}

/// What a `go` asked for, read once from the line.
struct Go {
    /// Held to `MAX_PLY` rather than refused, since a depth past it is a
    /// request to go deep. The rail also keeps the root's check extension
    /// inside a byte (`depth 255` in check used to overflow). Held to one
    /// from below as well: a depth of zero, which a negative count reads as,
    /// would run no iteration and answer with no move.
    ///
    /// `mate N` asks for a mate in N moves, which is 2N-1 plies deep, and is
    /// read as that depth. The search at that depth still prunes and reduces,
    /// so it can miss the mate, and it then answers with the move it likes
    /// best. Beside `depth`, the smaller of the two bounds the search.
    depth: Option<u8>,
    /// The node budget.
    nodes: Option<u64>,
    time: TimeControl,
    /// The session's `Move Overhead` when the `go` arrived.
    overhead: u64,
}

/// The words a `go` reads a number after. A line where one is followed by
/// something that is not a number, or by nothing, is refused. Read as
/// absent, a depth or a node budget leaves nothing to bound the search; a
/// clock read as spent answers in a millisecond where the interface meant
/// to give time.
const GO_COUNTS: [&str; 9] = [
    "depth",
    "mate",
    "nodes",
    "wtime",
    "btime",
    "winc",
    "binc",
    "movestogo",
    "movetime",
];

impl Go {
    /// What the line asks for, or why it cannot be read.
    fn of(params: &Params, color: Color, overhead: u64) -> Result<Self, String> {
        for keyword in GO_COUNTS {
            params
                .count(keyword)
                .or_refuse(keyword)
                .map_err(|why| format!("unrecognised go {why}"))?;
        }
        let depth = params.count("depth").read();
        // a mate in zero or below reads as no plies, which the floor lifts to
        // one as it does a depth of zero
        let mate = params
            .count("mate")
            .read()
            .map(|moves| moves.saturating_mul(2).saturating_sub(1));
        Ok(Go {
            depth: depth.into_iter().chain(mate).min().map(|plies| {
                plies
                    .try_into()
                    .unwrap_or(u8::MAX)
                    .clamp(1, arche_core::MAX_PLY)
            }),
            nodes: params.count("nodes").read(),
            time: TimeControl::of(params, color),
            overhead,
        })
    }

    /// The clock starts here, as the command arrives, and the search reports
    /// its elapsed time from the same start.
    fn limits(&self) -> Limits {
        Limits::starting_now(self.time.budget(self.overhead), self.nodes)
    }

    /// Whether this `go` sits on its answer until a `stop`: `go infinite`,
    /// and a `go` with nothing to bound it, which used to search to the depth
    /// cap on no clock.
    fn holds_its_answer(&self) -> bool {
        // a node count too large to hold reads as u64::MAX, which is also
        // what no budget is, so it bounds nothing either
        self.time.infinite
            || (self.depth.is_none()
                && self.nodes.unwrap_or(u64::MAX) == u64::MAX
                && self.time.budget(self.overhead).is_none())
    }
}

/// What a bench command or argument asked for, each setting the bench's own
/// when absent.
pub struct BenchSettings {
    pub depth: u8,
    pub table_bytes: usize,
    pub config: SearchConfig,
    /// Whether each table keeps the full key of every entry, so the report
    /// can say how often an entry's signature accepted another position's.
    pub audit: bool,
    /// Whether the games suite is searched, each position to
    /// `bench::GAMES_NODES`, in place of the bench's own suite to a depth.
    pub games: bool,
}

/// The bench's words, for the usage and for `claim`.
pub const BENCH: Command = Command {
    name: "bench",
    depth: true,
    keywords: &[
        Keyword {
            word: "hash",
            value: "<MB>",
        },
        Keyword {
            word: "taint",
            value: "refuse|trust|skip|rule50",
        },
    ],
    flags: &["audit", "games"],
    summary: &[
        "search a fixed suite and print what each search counted,",
        "with audit adding what the table's key signature cost and",
        "games searching positions drawn from whole games to a node budget",
    ],
};

/// The search configuration a `taint <word>` names, or the default when the
/// line names none. A word that is no policy is refused under the setting's
/// name, for the bench and the instruments alike.
pub(crate) fn taint(params: &Params) -> Result<SearchConfig, String> {
    match params.value("taint").or_refuse("taint")? {
        None => Ok(SearchConfig::default()),
        Some(word) => SearchConfig::with_taint(word).ok_or_else(|| format!("taint: {word}")),
    }
}

/// Reads the bench settings, or names the setting and what stood where its
/// value would. Running the default in its place would take seconds and
/// explain nothing.
pub fn bench_settings(params: &Params) -> Result<BenchSettings, String> {
    let depth = BENCH.depth(params, bench::DEPTH)?;
    let table_bytes = match params.parse::<u64>("hash").or_refuse("hash")? {
        None => bench::TABLE_BYTES,
        // the range the uci Hash option advertises
        Some(mb) if (HASH_MIN_MB..=HASH_MAX_MB).contains(&mb) => mb as usize * 1024 * 1024,
        Some(mb) => return Err(format!("hash: {mb}")),
    };
    let config = taint(params)?;
    let games = params.flag("games");
    // a depth beside the node budget would be ignored, so it is refused
    if let (true, Param::Read(depth)) = (games, params.parse::<u8>(BENCH.name)) {
        return Err(format!(
            "depth: {depth} with games, which searches to a node budget"
        ));
    }
    // last, so a word that was going to be read as the depth has already
    // been refused under the better name
    BENCH.claim(params)?;
    Ok(BenchSettings {
        depth,
        table_bytes,
        config,
        audit: params.flag("audit"),
        games,
    })
}

/// What is said when the audit's keys cannot be had, shared by the command
/// and the argument. Refused rather than run without: a report without the
/// figures reads like a run that found nothing.
pub const NO_AUDIT_MEMORY: &str = "no memory for the audit's keys, which are half the table again";

/// What to say when the host would not give the engine the table it asked
/// for, or None when it did. The interface is told because the `Hash` the
/// handshake advertises is then not the table in use.
///
/// Bytes rather than megabytes, since the size settled for need not be a
/// whole megabyte.
pub fn table_shortfall(asked: Option<usize>, got: usize) -> Option<String> {
    asked.map(|asked| {
        format!("info string no memory for a {asked} byte transposition table, using {got} bytes")
    })
}

impl BenchSettings {
    /// Runs the bench, or nothing when the audit's keys could not be
    /// allocated, which the caller reports with `NO_AUDIT_MEMORY`.
    pub fn run(&self) -> Option<bench::Report> {
        let (positions, reach) = if self.games {
            (bench::games(), bench::Reach::Nodes(bench::GAMES_NODES))
        } else {
            (bench::positions(), bench::Reach::Depth(self.depth))
        };
        if self.audit {
            bench::run_audited_suite(&positions, reach, self.table_bytes, self.config)
        } else {
            Some(match reach {
                bench::Reach::Depth(depth) => {
                    bench::run_suite(&positions, depth, self.table_bytes, self.config)
                }
                bench::Reach::Nodes(nodes) => {
                    bench::run_suite_to_nodes(&positions, nodes, self.table_bytes, self.config)
                }
            })
        }
    }
}

/// The text either side of the first `word` that stands as a word of its
/// own, with the word itself left out.
fn word_at<'a>(text: &'a str, word: &str) -> Option<(&'a str, &'a str)> {
    text.match_indices(word).find_map(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + word.len()..]);
        let alone = before.chars().next_back().is_none_or(char::is_whitespace)
            && after.chars().next().is_none_or(char::is_whitespace);
        alone.then_some((before, after))
    })
}

/// The depth asked of a perft command. A bare `perft` counts to depth one. A
/// depth too big for a byte is clamped rather than refused: perft is asked
/// for by hand, and the answer to too deep is to wait or interrupt. A word
/// that is no number is refused, as the other commands refuse one.
fn perft_depth(params: &Params) -> Result<u8, String> {
    match params.count("perft") {
        Param::Bare => Ok(1),
        asked => Ok(asked
            .or_refuse("perft")?
            .map_or(1, |depth| depth.try_into().unwrap_or(u8::MAX))),
    }
}

/// What the deepening has reported, for the line said after it.
#[derive(Default)]
struct Reported {
    /// The last report that was not a ceiling. The deepening never answers
    /// with a ceiling's move, so the move a search answers with is always
    /// this report's.
    answer: Option<Answer>,
    /// The last line written, whatever its bound.
    written: Option<String>,
}

/// A report the search could answer with, in the parts an info line prints.
struct Answer {
    depth: u8,
    selective_depth: u8,
    best_move: Play,
    score: Score,
    bound: ScoreBound,
    pv: String,
}

/// One report as a UCI info line. The rate divides the nodes by the result's
/// own elapsed time rather than a clock read here.
fn format_info(
    depth: u8,
    result: &SearchResult,
    pv: impl fmt::Display,
    bound: ScoreBound,
) -> String {
    let millis = result.elapsed.as_millis();
    // over microseconds, so a search under a millisecond (a time of zero)
    // still has its own rate
    let nps = (result.nodes as u128 * 1_000_000 / result.elapsed.as_micros().max(1)) as u64;
    let qualifier = match bound {
        ScoreBound::Exact => "",
        ScoreBound::Lower => " lowerbound",
        ScoreBound::Upper => " upperbound",
    };
    let score = match result.checkmate_in() {
        Some(mate_in) => format!("mate {}", mate_in),
        None => format!("cp {}", result.score),
    };
    format!(
        "info depth {} seldepth {} nodes {} time {} nps {} hashfull {} score {}{} pv {}",
        depth,
        result.selective_depth,
        result.nodes,
        millis,
        nps,
        result.hashfull,
        score,
        qualifier,
        pv
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::Scratch;
    use arche_core::{AlphaBeta, Board, Clock, PvLine, Unplayable};
    use proptest::prelude::*;
    use std::io::Cursor;
    use std::sync::mpsc::{Sender, channel};
    use std::thread;
    use std::time::{Duration, Instant};

    /// A table small enough to afford one per case.
    fn small_engine() -> AlphaBeta {
        AlphaBeta::with_table_bytes(Board::new(), 8 * 1024)
    }

    /// A small engine speaking into a buffer.
    fn uci() -> UCI<AlphaBeta, Vec<u8>> {
        UCI::with_output(small_engine(), Vec::new())
    }

    /// An engine that searches nothing and keeps what it was asked for, so a
    /// test reads what reached the engine rather than timing a search.
    struct Recorder {
        asked: Option<SearchParameters>,
        color: Color,
        move_number: u64,
        cleared: usize,
    }

    impl Recorder {
        fn to_move(color: Color) -> Self {
            Self {
                asked: None,
                color,
                move_number: 1,
                cleared: 0,
            }
        }
    }

    impl Engine for Recorder {
        fn iterative_deepening_search(
            &mut self,
            search_options: SearchParameters,
            _on_depth: impl FnMut(u8, &SearchResult, PvLine, ScoreBound),
        ) -> SearchOutcome {
            self.asked = Some(search_options);
            SearchOutcome::GameOver
        }

        fn active_color(&self) -> Color {
            self.color
        }

        fn move_number(&self) -> u64 {
            self.move_number
        }

        fn parse_fen(&mut self, _fen: &str) -> Result<(), String> {
            Ok(())
        }
        fn new_game(&mut self) {}
        fn make_move_str(&mut self, _play: &str) -> Result<(), Unplayable> {
            Ok(())
        }
        fn set_table_bytes(&mut self, _bytes: usize) -> bool {
            true
        }
        fn clear_table(&mut self) {
            self.cleared += 1;
        }
        fn board_display(&self) -> String {
            String::new()
        }
        fn perft(&mut self, _depth: u8) -> u64 {
            0
        }
    }

    /// A recorder with white to move, speaking into a buffer.
    fn recording() -> UCI<Recorder, Vec<u8>> {
        UCI::with_output(Recorder::to_move(Color::White), Vec::new())
    }

    /// What a `go` line asks of the engine behind it.
    fn asked_of_engine(line: &str) -> SearchParameters {
        asked_of_engine_as(line, Color::White)
    }

    fn asked_of_engine_as(line: &str, color: Color) -> SearchParameters {
        let mut uci = UCI::with_output(Recorder::to_move(color), Vec::new());
        uci.run(Cursor::new(format!("{}\n", line)));
        uci.engine
            .asked
            .expect("the go command never reached the engine")
    }

    fn said(uci: &UCI<AlphaBeta, Vec<u8>>) -> String {
        uci.out.read_back()
    }

    #[test]
    fn a_position_can_be_set_from_the_start_or_from_a_fen() {
        let mut uci = uci();
        assert_eq!(uci.parse_position("position startpos"), Ok(()));
        assert_eq!(uci.engine.active_color(), Color::White);

        let fen = "r1b2rk1/ppp1qppp/4pn2/6N1/Qn1P4/2NBP3/PP3PPP/R3K2R b KQ - 9 12";
        assert_eq!(uci.parse_position(&format!("position fen {}", fen)), Ok(()));
        assert_eq!(uci.engine.active_color(), Color::Black);
    }

    #[test]
    fn moves_after_a_position_are_played() {
        let mut uci = uci();
        assert_eq!(
            uci.parse_position("position startpos moves e2e4 e7e5 g1f3"),
            Ok(())
        );
        assert_eq!(uci.engine.active_color(), Color::Black);
    }

    #[test]
    fn malformed_positions_are_reported_rather_than_fatal() {
        // each of these used to panic, taking the engine down mid game
        for line in [
            "position",
            "position wibble",
            "position fen",
            "position fen not a fen at all",
            "position fen 8/8/8/8/8/8/8/8 w - - 0 1 moves e2e4",
            // both of these parsed, and then took the engine down on the search
            "position fen 8/8/8/8/8/8/8/8 w - - 0 1",
            "position fen 4k3/8/8/8/8/8/8/4R1K1 w - - 0 1",
            "position startpos moves e2e4 zzzz",
            "position startpos moves e2e4 e2e4",
        ] {
            let mut uci = uci();
            assert!(
                uci.parse_position(line).is_err(),
                "expected an error: {}",
                line
            );
        }
    }

    #[test]
    fn a_move_that_cannot_be_played_is_reported_with_the_reason() {
        for (line, expected) in [
            (
                "position startpos moves e2e5",
                "info string could not play e2e5: no such move here",
            ),
            // the pawn on c3 blocks the bishop's check and steps off its line
            (
                "position startpos moves e2e4 e7e5 d2d4 f8b4 c2c3 g8f6 c3c4",
                "info string could not play c3c4: leaves the king in check",
            ),
            // a move that ignores the check is a move here, and refused
            (
                "position startpos moves e2e4 e7e5 d2d4 f8b4 a2a3",
                "info string could not play a2a3: leaves the king in check",
            ),
        ] {
            let mut uci = uci();
            uci.handle(line);
            assert_eq!(said(&uci).trim_end(), expected, "{}", line);
        }
    }

    #[test]
    fn a_go_after_a_refused_position_answers_the_null_move_until_one_is_set() {
        const REFUSED: &str = "info string no position to search: the last one sent was refused";
        for refused in [
            "position fen not a fen at all",
            // the moves before the bad one are played, which is not the
            // position sent either
            "position startpos moves e2e4 zzzz",
        ] {
            let mut uci = uci();
            uci.run(Cursor::new(format!(
                "position startpos\n{}\ngo depth 1\ngo nodes 500\n\
                 position startpos moves e2e4\ngo depth 1\n",
                refused
            )));
            let spoken = said(&uci);
            let lines: Vec<&str> = spoken.lines().collect();
            // the first line says why the position was refused
            assert_eq!(
                lines[1..5],
                [REFUSED, "bestmove 0000", REFUSED, "bestmove 0000"],
                "{}: {}",
                refused,
                spoken
            );
            let last = lines.last().unwrap_or(&"");
            assert!(last.starts_with("bestmove "), "{}: {}", refused, spoken);
            assert_ne!(*last, "bestmove 0000", "{}: {}", refused, spoken);
        }
    }

    #[test]
    fn unrecognised_and_empty_commands_are_survivable() {
        let mut uci = uci();
        for line in ["", "   ", "wibble", "positional", "isready"] {
            assert!(uci.handle(line), "{} should not have quit", line);
        }
    }

    #[test]
    fn a_command_is_its_first_word_wherever_the_line_starts() {
        let mut uci = uci();
        uci.handle("  position startpos moves e2e4");
        assert_eq!(uci.engine.active_color(), Color::Black);
    }

    #[test]
    fn display_speaks_through_the_writer_as_info_strings() {
        let mut uci = uci();
        uci.handle("display");
        let spoken = said(&uci);
        assert!(
            spoken.contains("a b c d e f g h"),
            "not the board: {}",
            spoken
        );
        for line in spoken.lines() {
            assert!(
                line.starts_with("info string "),
                "a bare line an interface cannot read: {}",
                line
            );
        }
    }

    #[test]
    fn quit_stops_the_loop_and_leaves_the_rest_unread() {
        let mut uci = uci();
        uci.run(Cursor::new(
            "position startpos moves e2e4\nquit\nposition startpos\n",
        ));
        assert_eq!(uci.engine.active_color(), Color::Black);
    }

    #[test]
    fn the_loop_ends_when_the_input_does() {
        // reaching the end of this call is the assertion
        let mut uci = uci();
        uci.run(Cursor::new("uci\nisready\nposition startpos\ngo depth 1\n"));
    }

    #[test]
    fn the_handshake_identifies_the_engine_and_ends_with_uciok() {
        let mut uci = uci();
        uci.handle("uci");
        let said = said(&uci);
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines.len(), 8);
        assert!(lines[0].starts_with("id name arche "));
        assert!(lines[1].starts_with("id author "));
        assert_eq!(
            lines[2],
            "option name Hash type spin default 256 min 1 max 16384"
        );
        assert_eq!(lines[3], "option name Clear Hash type button");
        assert_eq!(
            lines[4],
            "option name Threads type spin default 1 min 1 max 1"
        );
        assert_eq!(
            lines[5],
            "option name Move Overhead type spin default 20 min 0 max 5000"
        );
        assert_eq!(
            lines[6],
            "option name Debug Log File type string default <empty>"
        );
        assert_eq!(lines[7], "uciok");
    }

    #[test]
    fn isready_is_answered_with_readyok_alone() {
        let mut uci = uci();
        uci.handle("isready");
        assert_eq!(said(&uci), "readyok\n");
    }

    #[test]
    fn a_search_reports_each_depth_and_then_its_move() {
        let mut uci = uci();
        uci.run(Cursor::new("position startpos\ngo depth 3\n"));
        let said = said(&uci);
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines.len(), 4, "a depth three search speaks four lines");
        for line in &lines[..3] {
            assert!(
                line.starts_with("info depth "),
                "not an info line: {}",
                line
            );
        }
        assert!(lines[3].starts_with("bestmove "));
    }

    #[test]
    fn a_search_reports_how_full_its_table_is() {
        // the table holds 512 entries, all of them in the sample, and a
        // search to depth four stores in some of them
        let mut uci = uci();
        uci.run(Cursor::new("position startpos\ngo depth 4\n"));
        let said = said(&uci);
        let info = said.lines().rfind(|line| line.starts_with("info depth "));
        let hashfull: u16 = info
            .and_then(|info| {
                info.split_whitespace()
                    .skip_while(|word| *word != "hashfull")
                    .nth(1)
            })
            .and_then(|permille| permille.parse().ok())
            .unwrap_or_else(|| panic!("no hashfull in {}", said));
        assert!((1..=1000).contains(&hashfull), "{}", said);
    }

    #[test]
    fn a_search_on_a_negative_clock_still_answers_with_a_move() {
        let mut uci = uci();
        uci.run(Cursor::new("position startpos\ngo wtime -5 btime -5\n"));
        let said = said(&uci);
        let last = said.lines().last().unwrap_or("");
        assert!(last.starts_with("bestmove "), "{}", said);
        assert_ne!(last, "bestmove 0000", "{}", said);
    }

    #[test]
    fn a_position_with_no_legal_moves_reports_the_null_move() {
        for fen in [
            "7k/6Q1/6K1/8/8/8/8/8 b - - 0 1", // checkmate
            "7k/5Q2/6K1/8/8/8/8/8 b - - 0 1", // stalemate
        ] {
            let mut uci = uci();
            uci.run(Cursor::new(format!("position fen {}\ngo depth 1\n", fen)));
            let said = said(&uci);
            assert!(
                said.contains("info string no legal moves identified"),
                "{}",
                fen
            );
            assert!(said.ends_with("bestmove 0000\n"), "{}: {}", fen, said);
        }
    }

    #[test]
    fn a_depth_of_zero_still_answers_with_a_move() {
        // it used to run no iteration and answer 0000 from the start position
        for line in ["go depth 0", "go depth -1"] {
            let mut uci = uci();
            uci.run(Cursor::new(format!("position startpos\n{}\n", line)));
            let said = said(&uci);
            let last = said.lines().last().unwrap_or("");
            assert!(last.starts_with("bestmove "), "{}: {}", line, said);
            assert_ne!(last, "bestmove 0000", "{}: {}", line, said);
        }
    }

    /// A claimable fifty move draw is not "no legal moves". The engine used
    /// to report game over from a root whose counter had reached a hundred,
    /// so this printed `bestmove 0000` at a position with thirty moves, which
    /// a GUI that asks rather than adjudicating scores as a forfeit.
    #[test]
    fn a_claimable_fifty_move_draw_is_answered_with_a_move() {
        const FEN: &str = "5k2/1p3p1p/p3pK1P/P1P1P3/4bP2/8/8/8 w - - 100 112";
        let mut uci = uci();
        uci.run(Cursor::new(format!("position fen {}\ngo depth 4\n", FEN)));
        let said = said(&uci);
        assert!(
            !said.contains("no legal moves identified"),
            "the position has legal moves: {}",
            said
        );
        assert!(!said.ends_with("bestmove 0000\n"), "{}", said);
        let last = said.lines().last().unwrap_or_default();
        assert!(last.starts_with("bestmove "), "{}", said);
    }

    #[test]
    fn what_could_not_be_acted_on_is_reported_as_an_info_string() {
        let mut uci = uci();
        uci.run(Cursor::new("position wibble\nwobble\n"));
        let said = said(&uci);
        assert!(said.contains("info string unrecognised position: wibble"));
        assert!(said.contains("info string unrecognised command: wobble"));
    }

    #[test]
    fn a_position_word_must_be_whole() {
        // startposx used to set the starting position, the x read as nothing
        for line in [
            "position startposx",
            "position startposition moves e2e4",
            "position startposmoves e2e4",
            "position fenx 8/8/8/8/8/8/8/8 w - - 0 1",
        ] {
            let mut uci = uci();
            let answer = uci.parse_position(line);
            assert!(answer.is_err(), "{} was accepted", line);
            assert!(
                answer.unwrap_err().starts_with("unrecognised position"),
                "{}",
                line
            );
        }
    }

    #[test]
    fn a_perft_command_reports_its_count() {
        let mut uci = uci();
        uci.run(Cursor::new("position startpos\nperft 2\n"));
        assert_eq!(said(&uci), "info string perft depth 2 nodes 400\n");
    }

    #[test]
    fn a_new_game_leaves_the_position_to_the_next_position_line() {
        // a go with no position since the new game searches the one there
        // was: the rook mates on a8, which is no move from the start
        let mut kept = uci();
        kept.run(Cursor::new(
            "position fen 6k1/5ppp/8/8/8/8/8/R5K1 w - - 0 1\nucinewgame\ngo depth 2\n",
        ));
        assert!(said(&kept).ends_with("bestmove a1a8\n"), "{}", said(&kept));

        // and a position after it is set as before
        let mut set = uci();
        set.run(Cursor::new("ucinewgame\nposition startpos moves e2e4\n"));
        assert_eq!(set.engine.active_color(), Color::Black);
        assert_eq!(said(&set), "");
    }

    /// The table a request for `megabytes` builds: the whole entries that fit,
    /// not the megabytes themselves.
    fn megabytes(megabytes: usize) -> usize {
        AlphaBeta::with_table_bytes(Board::new(), megabytes * 1024 * 1024).table_bytes()
    }

    #[test]
    fn a_table_smaller_than_the_session_asked_for_is_said_and_one_that_is_not_is_silent() {
        assert_eq!(table_shortfall(None, 256 * 1024 * 1024), None);
        assert_eq!(
            table_shortfall(Some(256 * 1024 * 1024), 64 * 1024 * 1024).as_deref(),
            Some(
                "info string no memory for a 268435456 byte transposition table, using 67108864 bytes"
            )
        );
    }

    #[test]
    fn a_hash_size_is_taken_as_sent_or_clamped_up_to_the_smallest_offered() {
        // no uci first: an option may be set before the handshake
        for (value, said_back) in [
            ("1", ""),
            ("0", "info string Hash 0 is outside 1 to 16384, using 1\n"),
        ] {
            let mut uci = uci();
            assert!(uci.handle(&format!("setoption name Hash value {}", value)));
            assert_eq!(uci.engine.table_bytes(), megabytes(1), "{}", value);
            assert_eq!(said(&uci), said_back, "{}", value);
        }
    }

    #[test]
    fn a_hash_value_that_cannot_be_read_leaves_the_table_alone() {
        for line in [
            "setoption name Hash value",
            "setoption name Hash value many",
            // refused, where a clock below zero is read as spent
            "setoption name Hash value -5",
        ] {
            let mut uci = uci();
            // resized first, so what is kept is the size in force
            uci.handle("setoption name Hash value 1");
            assert!(uci.handle(line));
            assert_eq!(uci.engine.table_bytes(), megabytes(1), "{}", line);
            assert!(
                said(&uci).starts_with("info string "),
                "{}: {}",
                line,
                said(&uci)
            );
        }
    }

    #[test]
    fn the_table_can_be_resized_between_two_searches_and_after_a_new_game() {
        let mut uci = uci();
        uci.run(Cursor::new(
            "position startpos
go depth 3
setoption name Hash value 1
             position startpos
go depth 3
ucinewgame
setoption name Hash value 2
             position startpos
go depth 3
",
        ));
        assert_eq!(uci.engine.table_bytes(), megabytes(2));
        let said = said(&uci);
        assert_eq!(
            said.lines()
                .filter(|line| line.starts_with("bestmove "))
                .count(),
            3,
            "{}",
            said
        );
    }

    #[test]
    fn the_threads_option_takes_one_in_silence() {
        let mut uci = uci();
        assert!(uci.handle("setoption name Threads value 1"));
        assert_eq!(said(&uci), "", "the one count we can honour is silent");
    }

    #[test]
    fn any_other_thread_count_is_said_back_and_then_played_on_anyway() {
        let mut uci = uci();
        uci.run(Cursor::new(
            "setoption name Threads value 4\nposition startpos\ngo depth 2\n",
        ));
        let said = said(&uci);
        assert!(
            said.contains("info string Threads 4 is outside 1 to 1, using 1"),
            "{}",
            said
        );
        assert!(
            said.lines().last().unwrap_or("").starts_with("bestmove "),
            "{}",
            said
        );
    }

    /// The share a `go wtime 60000` asks for at each move number in turn,
    /// with a `ucinewgame` where the list says `None`.
    fn shares_at_moves(moves: &[Option<u64>]) -> Vec<u64> {
        let mut uci = recording();
        let mut shares = Vec::new();
        for &number in moves {
            match number {
                None => {
                    uci.handle("ucinewgame");
                }
                Some(number) => {
                    uci.engine.move_number = number;
                    uci.handle("go wtime 60000");
                    let asked = uci.engine.asked.take().expect("no search");
                    shares.push(asked.limits.clock().unwrap().budget().as_millis() as u64);
                }
            }
        }
        shares
    }

    #[test]
    fn the_horizon_falls_from_the_first_move_searched_on_a_clock() {
        // 81% of a twentieth at move 9 and of a tenth from move 60, less the
        // overhead
        assert_eq!(shares_at_moves(&[Some(9), Some(60)]), [2_410, 4_840]);
        // a move time does not start the game's horizon
        let mut uci = recording();
        uci.engine.move_number = 50;
        uci.handle("go movetime 500");
        assert_eq!(uci.first_move_on_clock, None);
    }

    #[test]
    fn a_new_game_or_an_earlier_move_starts_the_horizon_again() {
        assert_eq!(
            shares_at_moves(&[Some(9), Some(60), None, Some(60)]),
            [2_410, 4_840, 2_410]
        );
        assert_eq!(
            shares_at_moves(&[Some(9), Some(5), Some(30)]),
            // from move 5, 25 of 55 moves on: 81% of 60000 * 55 / 850, less 20
            [2_410, 2_410, 3_124]
        );
    }

    #[test]
    fn the_move_overhead_the_option_sets_is_held_back_from_the_budget() {
        for (overhead, budget) in [(0, 500), (50, 450), (200, 300)] {
            let asked = asked_of_engine(&format!(
                "setoption name Move Overhead value {}\ngo movetime 500",
                overhead
            ));
            assert_eq!(
                asked.limits.clock(),
                Some(Clock::Fixed(Duration::from_millis(budget))),
                "overhead {}",
                overhead
            );
        }
    }

    #[test]
    fn a_move_overhead_inside_the_range_is_taken_in_silence() {
        let mut uci = uci();
        assert!(uci.handle("setoption name Move Overhead value 200"));
        assert_eq!(uci.move_overhead, 200);
        assert_eq!(said(&uci), "");
    }

    #[test]
    fn a_move_overhead_outside_the_range_offered_is_clamped_and_said_back() {
        let mut uci = uci();
        assert!(uci.handle("setoption name Move Overhead value 99999"));
        assert_eq!(
            said(&uci),
            "info string Move Overhead 99999 is outside 0 to 5000, using 5000\n"
        );
        assert_eq!(uci.move_overhead, 5000);
    }

    #[test]
    fn a_move_overhead_that_cannot_be_read_leaves_the_one_in_force() {
        for line in [
            "setoption name Move Overhead value",
            "setoption name Move Overhead value soon",
            // refused rather than taken as no overhead
            "setoption name Move Overhead value -100",
        ] {
            let mut uci = uci();
            // set first, so what is kept is the overhead in force
            uci.handle("setoption name Move Overhead value 200");
            assert!(uci.handle(line));
            assert_eq!(uci.move_overhead, 200, "{}", line);
            assert!(
                said(&uci).starts_with("info string "),
                "{}: {}",
                line,
                said(&uci)
            );
        }
    }

    #[test]
    fn an_option_we_do_not_have_is_reported_by_name() {
        let mut uci = uci();
        assert!(uci.handle("setoption name Nonsense value 1"));
        assert_eq!(said(&uci), "info string unrecognised option: Nonsense\n");
    }

    #[test]
    fn every_spin_row_is_read_and_held_to_its_own_range() {
        // asked of the reader, since a session would allocate the top of
        // the Hash range
        let spins = OPTIONS
            .iter()
            .filter(|option| matches!(option.kind, OptionKind::Spin { .. }))
            .count();
        let mut rows = 0;
        for option in OPTIONS {
            let OptionKind::Spin { min, max, .. } = option.kind else {
                continue;
            };
            rows += 1;
            let name = option.name;
            let read = |word: &str| {
                let line = format!("setoption name {} value {}", name, word);
                read_spin(name, min..=max, &Params::of(&line))
            };
            let held = |word: &str, end: u64| {
                Ok(Held {
                    value: end,
                    said: Some(format!(
                        "info string {} {} is outside {} to {}, using {}",
                        name, word, min, max, end
                    )),
                })
            };

            for end in [min, max] {
                assert_eq!(
                    read(&end.to_string()),
                    Ok(Held {
                        value: end,
                        said: None
                    }),
                    "{} {}",
                    name,
                    end
                );
            }

            // one past each end, where a u64 has one
            let mut past = Vec::new();
            if let Some(below) = min.checked_sub(1) {
                past.push((below.to_string(), min));
            }
            if let Some(above) = max.checked_add(1) {
                past.push((above.to_string(), max));
                // a leading zero holds the line to the word as sent
                past.push((format!("0{}", above), max));
                // the largest u64 is held, and one more is refused below
                past.push((u64::MAX.to_string(), max));
            }
            for (word, end) in past {
                assert_eq!(read(&word), held(&word, end), "{} {}", name, word);
            }

            // refused rather than held, unlike a count: a negative is outside
            // every advertised range
            for word in ["many", "-1", "18446744073709551616"] {
                assert_eq!(
                    read(word),
                    Err(format!("unrecognised {} value: {}", name, word)),
                    "{} {}",
                    name,
                    word
                );
            }
            assert_eq!(
                read_spin(name, min..=max, &Params::of("setoption name x value")),
                Err(format!("{} was sent without a value", name)),
                "{}",
                name
            );
        }
        // the loop skips a row it does not recognise, so count what it read
        assert_eq!(rows, spins, "a spin row went unread");
        assert!(rows > 0, "no spin row was read at all");
    }

    #[test]
    fn the_clear_hash_button_reaches_the_engine_in_silence() {
        // several interfaces send a value with a button, and are not
        // complained at
        for line in [
            "setoption name Clear Hash",
            "setoption name Clear Hash value",
        ] {
            let mut uci = recording();
            uci.run(Cursor::new(format!("{}\n", line)));
            assert_eq!(uci.engine.cleared, 1, "{}", line);
            assert_eq!(uci.out.read_back(), "", "{} was answered", line);
        }
    }

    #[test]
    fn an_option_name_is_matched_whatever_its_case() {
        let mut uci = uci();
        assert!(uci.handle("setoption name hash value 1"));
        assert_eq!(uci.engine.table_bytes(), megabytes(1));
        assert!(uci.handle("setoption name MOVE OVERHEAD value 200"));
        assert_eq!(uci.move_overhead, 200);
        // said back under the advertised name
        assert!(uci.handle("setoption name move overhead value 99999"));
        assert_eq!(
            said(&uci),
            "info string Move Overhead 99999 is outside 0 to 5000, using 5000\n"
        );

        let mut uci = recording();
        uci.run(Cursor::new("setoption name clear hash\n"));
        assert_eq!(uci.engine.cleared, 1);
    }

    #[test]
    fn an_option_named_with_two_words_is_read_as_both_of_them() {
        // the name used to be the word after `name`, which would have read
        // `Clear Hash` as `Clear`
        let mut uci = uci();
        assert!(uci.handle("setoption name Some Other value 1"));
        assert_eq!(said(&uci), "info string unrecognised option: Some Other\n");
    }

    #[test]
    fn a_setoption_without_a_name_is_reported_rather_than_fatal() {
        let mut uci = uci();
        assert!(uci.handle("setoption"));
        assert!(said(&uci).starts_with("info string setoption without an option name"));
    }

    #[test]
    fn the_debug_log_path_is_the_rest_of_the_line_and_empty_closes_it() {
        let log = Scratch::named("a path with spaces");
        let open = format!("setoption name Debug Log File value {}", log.0.display());
        let mut uci = uci();
        assert!(uci.handle(&open));
        uci.handle("isready");
        uci.handle("setoption name Debug Log File value <empty>");
        uci.handle("isready");
        assert_eq!(log.read(), format!(">> {}\n<< readyok\n", open));
        assert_eq!(said(&uci), "readyok\nreadyok\n");
    }

    /// Run on a thread, so the test fails rather than hangs if the open
    /// waits for a reader.
    #[cfg(unix)]
    #[test]
    fn a_debug_log_on_a_fifo_is_refused_rather_than_waited_on() {
        let fifo = Scratch::named("fifo");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo.0)
            .status()
            .expect("mkfifo runs");
        assert!(made.success());
        let path = fifo.0.clone();
        let (done, answered) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut uci = uci();
            uci.handle(&format!(
                "setoption name Debug Log File value {}",
                path.display()
            ));
            let _ = done.send(said(&uci));
        });
        let said = answered
            .recv_timeout(Duration::from_secs(10))
            .expect("the open waited on the fifo");
        assert!(
            said.starts_with("info string could not open the debug log "),
            "said: {}",
            said
        );
    }

    #[test]
    fn a_debug_log_that_cannot_be_opened_is_said_and_the_session_carries_on() {
        let nowhere = Scratch::named("no such directory").0.join("debug.log");
        let mut uci = uci();
        uci.handle(&format!(
            "setoption name Debug Log File value {}",
            nowhere.display()
        ));
        assert!(
            said(&uci).starts_with("info string could not open the debug log "),
            "said: {}",
            said(&uci)
        );
        assert!(uci.handle("isready"));
    }

    #[test]
    fn a_new_game_keeps_the_move_overhead_it_was_given() {
        let mut uci = uci();
        uci.handle("setoption name Move Overhead value 200");
        assert!(uci.handle("ucinewgame"));
        assert_eq!(uci.move_overhead, 200);
    }

    #[test]
    fn a_new_game_keeps_the_table_size_it_was_given() {
        let mut uci = uci();
        uci.handle("setoption name Hash value 1");
        assert!(uci.handle("ucinewgame"));
        assert_eq!(uci.engine.table_bytes(), megabytes(1));
    }

    /// A `TimeControl`'s fields as a tuple, so a case fits on one line.
    type Clocks = (Option<u64>, Option<u64>, Option<u64>, Option<u64>, bool);

    fn clock_words(line: &str, color: Color) -> Clocks {
        let control = TimeControl::of(&Params::of(line), color);
        (
            control.time,
            control.increment,
            control.moves_to_go,
            control.move_time,
            control.infinite,
        )
    }

    #[test]
    fn what_the_clock_words_on_a_go_line_are_read_as() {
        // every field, so what a line does not say is asserted too
        const BOTH: &str = "go wtime 111 btime 222 winc 333 binc 444 movestogo 5";
        const NOTHING: Clocks = (None, None, None, None, false);
        for (line, color, want) in [
            // each colour reads its own clock and increment; the count of
            // moves belongs to both
            (
                BOTH,
                Color::White,
                (Some(111), Some(333), Some(5), None, false),
            ),
            (
                BOTH,
                Color::Black,
                (Some(222), Some(444), Some(5), None, false),
            ),
            // and a clock missing for our colour is not taken from the other
            ("go btime 222 binc 444", Color::White, NOTHING),
            (
                "go movetime 500",
                Color::White,
                (None, None, None, Some(500), false),
            ),
            ("go infinite", Color::White, (None, None, None, None, true)),
            (
                "go wtime 1000",
                Color::White,
                (Some(1000), None, None, None, false),
            ),
            // a clock too large to hold must not turn into an unlimited search
            (
                "go wtime 99999999999999999999999",
                Color::White,
                (Some(u64::MAX), None, None, None, false),
            ),
            // cutechess and fastchess send a clock below zero once their time
            // margin has been eaten into. Not reading it would leave the
            // search unbounded at the moment there is least time to spare
            (
                "go wtime -5 btime -5",
                Color::White,
                (Some(0), None, None, None, false),
            ),
            (
                "go wtime -5 btime -5 winc -1 binc -1",
                Color::Black,
                (Some(0), Some(0), None, None, false),
            ),
            // the regexes this replaced had no word boundary
            ("go xwtime 300000", Color::White, NOTHING),
        ] {
            assert_eq!(clock_words(line, color), want, "{} as {:?}", line, color);
        }
    }

    #[test]
    fn a_depth_is_read_as_far_as_the_ply_rail_and_no_further() {
        for (line, depth) in [
            ("go depth 5", Some(5)),
            ("go depth 999", Some(arche_core::MAX_PLY)),
            // zero and below would run no iteration, so they read as one
            ("go depth 0", Some(1)),
            ("go depth -1", Some(1)),
            ("go infinite", None),
            // a mate in N moves is 2N-1 plies, read through the same rail
            ("go mate 1", Some(1)),
            ("go mate 3", Some(5)),
            ("go mate 0", Some(1)),
            ("go mate -1", Some(1)),
            ("go mate 999", Some(arche_core::MAX_PLY)),
            ("go mate 99999999999999999999999", Some(arche_core::MAX_PLY)),
            // beside a depth, the smaller of the two bounds the search
            ("go depth 3 mate 4", Some(3)),
            ("go depth 9 mate 2", Some(3)),
            ("go mate 2 depth 9", Some(3)),
        ] {
            assert_eq!(
                Go::of(&Params::of(line), Color::White, DEFAULT_MOVE_OVERHEAD_MS)
                    .map(|go| go.depth),
                Ok(depth),
                "{}",
                line
            );
        }
    }

    #[test]
    fn a_node_limit_is_honoured_end_to_end() {
        // exactly the budget: the search polls on the node it names, and the
        // last line is said for the whole search
        let mut uci = uci();
        uci.run(Cursor::new("position startpos\ngo nodes 5000\n"));
        let said = said(&uci);
        let lines: Vec<&str> = said.lines().collect();
        assert!(lines.last().unwrap().starts_with("bestmove "), "{}", said);
        let info = lines[lines.len() - 2];
        let nodes: u64 = info
            .split_whitespace()
            .skip_while(|word| *word != "nodes")
            .nth(1)
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no node count in {}", info));
        assert_eq!(nodes, 5000, "{}", said);
    }

    #[test]
    fn what_a_go_line_asks_of_the_search() {
        // a move time arrives fixed and less the overhead
        let fixed = |millis| Some(Clock::Fixed(Duration::from_millis(millis)));
        for (line, depth, clock, nodes) in [
            ("go movetime 500", None, fixed(480), u64::MAX),
            ("go infinite wtime 60000", None, None, u64::MAX),
            ("go nodes 5000", None, None, 5000),
            ("go depth 3", Some(3), None, u64::MAX),
            ("go", None, None, u64::MAX),
            ("go movetime 500 nodes 5000", None, fixed(480), 5000),
            // the root deepens by one more in check, so the largest depth a
            // byte holds used to overflow it; the rail leaves room
            ("go depth 255", Some(arche_core::MAX_PLY), None, u64::MAX),
            // a mate in two is three plies deep
            ("go mate 2", Some(3), None, u64::MAX),
        ] {
            let asked = asked_of_engine(line);
            assert_eq!(asked.depth, depth, "{}: depth", line);
            assert_eq!(asked.limits.clock(), clock, "{}: clock", line);
            assert_eq!(asked.limits.node_budget(), nodes, "{}: nodes", line);
        }
    }

    #[test]
    fn a_go_whose_numbers_cannot_be_read_is_refused_without_a_search() {
        for (line, why) in [
            ("go depth abc", "depth: abc"),
            ("go depth", "depth: no value"),
            ("go mate abc", "mate: abc"),
            ("go mate", "mate: no value"),
            ("go depth 4 mate abc", "mate: abc"),
            ("go nodes 3.5", "nodes: 3.5"),
            ("go wtime abc", "wtime: abc"),
            // the other side's clock too: the line is wrong whoever moves
            ("go btime abc", "btime: abc"),
            ("go wtime 1000 winc", "winc: no value"),
            ("go movestogo -", "movestogo: -"),
            ("go movetime x", "movetime: x"),
            ("go infinite depth abc", "depth: abc"),
        ] {
            let mut uci = recording();
            uci.run(Cursor::new(format!("{}\n", line)));
            assert!(uci.engine.asked.is_none(), "{} was searched", line);
            assert_eq!(
                uci.out.read_back(),
                format!("info string unrecognised go {}\nbestmove 0000\n", why),
                "{}",
                line
            );
        }
    }

    #[test]
    fn a_search_is_given_the_clock_of_the_side_to_move() {
        // far apart, so the wrong clock is twenty times the right one
        let line = "go wtime 60000 btime 4000";
        assert_eq!(
            asked_of_engine_as(line, Color::White).limits.clock(),
            Some(Clock::Share {
                share: Duration::from_millis(2410),
                limit: Duration::from_millis(7230),
            }),
            "white was not given its own clock"
        );
        assert_eq!(
            asked_of_engine_as(line, Color::Black).limits.clock(),
            Some(Clock::Share {
                share: Duration::from_millis(142),
                limit: Duration::from_millis(426),
            }),
            "black was not given its own clock"
        );
    }

    #[test]
    fn a_bench_command_ends_with_the_line_the_match_tools_read() {
        let mut uci = uci();
        uci.run(Cursor::new("bench 1\n"));
        let said = said(&uci);
        assert!(
            said.starts_with("bench depth 1 hash 16MB positions "),
            "{}",
            said
        );
        let last = said.lines().last().unwrap();
        let words: Vec<&str> = last.split(' ').collect();
        assert_eq!(words.len(), 4, "{}", last);
        assert_eq!((words[1], words[3]), ("nodes", "nps"), "{}", last);
        assert!(words[0].parse::<u64>().unwrap() > 0, "{}", last);
    }

    #[test]
    fn an_unreadable_bench_setting_is_reported_rather_than_searched() {
        let mut uci = uci();
        uci.run(Cursor::new(
            "bench abc\nbench 300\nbench 1 hash 0\nbench 1 hash 99999\n\
             bench 1 hash big\nbench 1 taint maybe\nbench 1 hash\nbench 1 taint\n\
             bench 1 hash 1 hash\n",
        ));
        assert_eq!(
            said(&uci),
            "info string unrecognised bench depth: abc\n\
             info string unrecognised bench depth: 300\n\
             info string unrecognised bench hash: 0\n\
             info string unrecognised bench hash: 99999\n\
             info string unrecognised bench hash: big\n\
             info string unrecognised bench taint: maybe\n\
             info string unrecognised bench hash: no value\n\
             info string unrecognised bench taint: no value\n\
             info string unrecognised bench hash: given twice\n"
        );
    }

    #[test]
    fn a_bench_command_takes_a_table_size_and_a_taint_policy() {
        // the words may come in either order. The left-out depth is checked
        // on the settings alone, since the bench's own depth takes seconds
        let mut uci = uci();
        uci.run(Cursor::new(
            "bench 1 hash 1 taint trust\nbench 1 taint refuse hash 2\n",
        ));
        let said = said(&uci);
        let headers: Vec<&str> = said
            .lines()
            .filter(|line| line.starts_with("bench depth"))
            .map(|line| {
                let (settings, rest) = line.split_once(" positions ").unwrap();
                let (_, policy) = rest.split_once(' ').unwrap();
                (settings, policy)
            })
            .flat_map(|(settings, policy)| [settings, policy])
            .collect();
        assert_eq!(
            headers,
            [
                "bench depth 1 hash 1MB",
                "taint trust",
                "bench depth 1 hash 2MB",
                "taint refuse",
            ],
            "{}",
            said
        );

        let left_out = bench_settings(&Params::of("bench hash 1 taint trust"))
            .expect("a left-out depth is the bench's own");
        assert_eq!(left_out.depth, bench::DEPTH);
        assert_eq!(left_out.table_bytes, 1024 * 1024);
        assert_eq!(left_out.config.taint_word(), "trust");

        // a setting left off the line takes its default
        let neither = bench_settings(&Params::of("bench 1")).expect("neither word");
        assert_eq!(neither.table_bytes, bench::TABLE_BYTES);
        assert_eq!(neither.config.taint_word(), "rule50");
    }

    #[test]
    fn a_bench_command_takes_the_signature_audit() {
        // a word, so it may stand where the depth would be
        let mut uci = uci();
        uci.run(Cursor::new("bench 1 hash 1 audit\nbench 1 hash 1\n"));
        let said = said(&uci);
        assert_eq!(
            said.matches("signature audit: probes ").count(),
            1,
            "{}",
            said
        );
        let audited = bench_settings(&Params::of("bench audit")).expect("audit is a word");
        assert_eq!(audited.depth, bench::DEPTH);
        assert!(audited.audit);
        let plain = bench_settings(&Params::of("bench 1")).expect("a depth");
        assert!(!plain.audit);
    }

    #[test]
    fn the_games_suite_takes_no_depth() {
        let games = bench_settings(&Params::of("bench games")).expect("games is a word");
        assert!(games.games);
        assert!(
            !bench_settings(&Params::of("bench 1"))
                .expect("a depth")
                .games
        );
        assert_eq!(
            bench_settings(&Params::of("bench 5 games")).err(),
            Some("depth: 5 with games, which searches to a node budget".to_string())
        );
    }

    #[test]
    fn a_perft_command_reads_its_depth() {
        assert_eq!(perft_depth(&Params::of("perft 3")), Ok(3));
        assert_eq!(
            perft_depth(&Params::of("perft")),
            Ok(1),
            "a bare perft counts to depth one"
        );
        assert_eq!(perft_depth(&Params::of("perft 999")), Ok(u8::MAX));
    }

    #[test]
    fn a_perft_depth_that_is_no_number_is_refused() {
        let mut uci = uci();
        uci.run(Cursor::new("position startpos\nperft abc\n"));
        assert_eq!(said(&uci), "info string unrecognised perft: abc\n");
    }

    #[test]
    fn a_perft_command_counts_without_disturbing_the_position() {
        let mut uci = uci();
        uci.parse_position("position startpos").unwrap();
        assert_eq!(uci.engine.perft(2), 400);
        assert_eq!(uci.engine.active_color(), Color::White);
    }

    use arche_core::Play;

    /// The move of this name in the starting position.
    fn play_named(name: &str) -> Play {
        *Board::new()
            .generate_moves()
            .iter()
            .find(|m| format!("{}", m) == name)
            .unwrap_or_else(|| panic!("{} is not a move here", name))
    }

    #[test]
    fn a_report_is_said_as_an_info_line() {
        // the best move is not part of the line
        let result = |nodes, millis, selective_depth, score| SearchResult {
            nodes,
            elapsed: Duration::from_millis(millis),
            selective_depth,
            best_move: play_named("e2e4"),
            score,
            hashfull: 12,
        };
        for (depth, result, line, bound, expected) in [
            (
                5,
                result(2000, 500, 7, 25),
                vec!["e2e4", "g1f3"],
                ScoreBound::Exact,
                "info depth 5 seldepth 7 nodes 2000 time 500 nps 4000 hashfull 12 score cp 25 pv e2e4 g1f3",
            ),
            // three plies from checkmate reads as mate in two moves
            (
                4,
                result(1500, 20, 4, 30_000 - 3),
                vec!["e2e4"],
                ScoreBound::Exact,
                "info depth 4 seldepth 4 nodes 1500 time 20 nps 75000 hashfull 12 score mate 2 pv e2e4",
            ),
            // under a millisecond: 673 nodes in 673 microseconds
            (
                1,
                SearchResult {
                    elapsed: Duration::from_micros(673),
                    ..result(673, 0, 1, 0)
                },
                vec![],
                ScoreBound::Exact,
                "info depth 1 seldepth 1 nodes 673 time 0 nps 1000000 hashfull 12 score cp 0 pv ",
            ),
            // the qualifier goes after the score, where the protocol has it
            (
                6,
                result(2000, 500, 7, 25),
                vec!["d2d4"],
                ScoreBound::Lower,
                "info depth 6 seldepth 7 nodes 2000 time 500 nps 4000 hashfull 12 score cp 25 lowerbound pv d2d4",
            ),
            (
                6,
                result(2000, 500, 7, 25),
                vec!["d2d4"],
                ScoreBound::Upper,
                "info depth 6 seldepth 7 nodes 2000 time 500 nps 4000 hashfull 12 score cp 25 upperbound pv d2d4",
            ),
        ] {
            let pv = PvLine::new(line.into_iter().map(play_named).collect());
            assert_eq!(
                format_info(depth, &result, &pv, bound),
                expected,
                "depth {}",
                depth
            );
        }
    }

    /// One report a scripted search makes, as `on_depth` takes it.
    struct Report {
        depth: u8,
        result: SearchResult,
        pv: &'static [&'static str],
        bound: ScoreBound,
    }

    /// An engine that makes the reports it is given and then answers. The
    /// three endings below would otherwise need a real search timed to the
    /// node.
    struct Scripted {
        reports: Vec<Report>,
        answer: SearchResult,
    }

    fn report(
        depth: u8,
        nodes: u64,
        millis: u64,
        score: arche_core::Score,
        pv: &'static [&'static str],
        bound: ScoreBound,
    ) -> Report {
        Report {
            depth,
            result: SearchResult {
                nodes,
                elapsed: Duration::from_millis(millis),
                selective_depth: depth + 1,
                best_move: play_named(pv[0]),
                score,
                // a tenth of the table a depth
                hashfull: u16::from(depth) * 100,
            },
            pv,
            bound,
        }
    }

    impl Engine for Scripted {
        fn iterative_deepening_search(
            &mut self,
            _search_options: SearchParameters,
            mut on_depth: impl FnMut(u8, &SearchResult, PvLine, ScoreBound),
        ) -> SearchOutcome {
            for report in &self.reports {
                on_depth(
                    report.depth,
                    &report.result,
                    PvLine::new(report.pv.iter().copied().map(play_named).collect()),
                    report.bound,
                );
            }
            SearchOutcome::Aborted(Some(SearchResult { ..self.answer }))
        }

        fn active_color(&self) -> Color {
            Color::White
        }
        fn move_number(&self) -> u64 {
            1
        }
        fn parse_fen(&mut self, _fen: &str) -> Result<(), String> {
            Ok(())
        }
        fn new_game(&mut self) {}
        fn make_move_str(&mut self, _play: &str) -> Result<(), Unplayable> {
            Ok(())
        }
        fn set_table_bytes(&mut self, _bytes: usize) -> bool {
            true
        }
        fn clear_table(&mut self) {}
        fn board_display(&self) -> String {
            String::new()
        }
        fn perft(&mut self, _depth: u8) -> u64 {
            0
        }
    }

    fn spoken_by(engine: Scripted) -> Vec<String> {
        let mut uci = UCI::with_output(engine, Vec::new());
        uci.run(Cursor::new("position startpos\ngo movetime 300\n"));
        uci.out.read_back().lines().map(str::to_string).collect()
    }

    #[test]
    fn the_move_a_swap_answers_with_opens_the_last_line_said() {
        // the aborted iteration's better move is swapped in and reported at
        // the count it was interrupted on. fastchess warns on a bestmove the
        // last pv does not open with
        let swapped = report(4, 2000, 150, 35, &["d2d4"], ScoreBound::Lower);
        let said = spoken_by(Scripted {
            answer: SearchResult { ..swapped.result },
            reports: vec![
                report(3, 1000, 100, 20, &["e2e4"], ScoreBound::Exact),
                swapped,
            ],
        });
        assert_eq!(
            said,
            [
                "info depth 3 seldepth 4 nodes 1000 time 100 nps 10000 hashfull 300 score cp 20 pv e2e4",
                "info depth 4 seldepth 5 nodes 2000 time 150 nps 13333 hashfull 400 score cp 35 lowerbound pv d2d4",
                "bestmove d2d4",
            ],
            "the swap's own report is the search's total, so nothing is added after it"
        );
    }

    #[test]
    fn an_iteration_that_reported_nothing_is_counted_in_the_last_line() {
        // the usual ending of a timed search: the aborted iteration kept the
        // move and reports nothing. Its score, 33, is what the engine
        // answers with, but the line keeps the last report's
        let said = spoken_by(Scripted {
            reports: vec![report(
                3,
                1000,
                100,
                20,
                &["e2e4", "g1f3"],
                ScoreBound::Exact,
            )],
            answer: SearchResult {
                nodes: 2500,
                elapsed: Duration::from_millis(250),
                selective_depth: 9,
                best_move: play_named("e2e4"),
                score: 33,
                hashfull: 450,
            },
        });
        assert_eq!(
            said,
            [
                "info depth 3 seldepth 4 nodes 1000 time 100 nps 10000 hashfull 300 score cp 20 pv e2e4 g1f3",
                "info depth 3 seldepth 4 nodes 2500 time 250 nps 10000 hashfull 450 score cp 20 pv e2e4 g1f3",
                "bestmove e2e4",
            ]
        );
    }

    #[test]
    fn a_ceiling_is_not_the_report_the_last_line_is_built_from() {
        // the line said for the search repeats the exact report, not the
        // ceiling after it
        let said = spoken_by(Scripted {
            reports: vec![
                report(3, 1000, 100, 20, &["e2e4", "g1f3"], ScoreBound::Exact),
                report(4, 1800, 140, -5, &["d2d4"], ScoreBound::Upper),
            ],
            answer: SearchResult {
                nodes: 2500,
                elapsed: Duration::from_millis(250),
                selective_depth: 9,
                best_move: play_named("e2e4"),
                score: 20,
                hashfull: 450,
            },
        });
        assert_eq!(
            said,
            [
                "info depth 3 seldepth 4 nodes 1000 time 100 nps 10000 hashfull 300 score cp 20 pv e2e4 g1f3",
                "info depth 4 seldepth 5 nodes 1800 time 140 nps 12857 hashfull 400 score cp -5 upperbound pv d2d4",
                "info depth 3 seldepth 4 nodes 2500 time 250 nps 10000 hashfull 450 score cp 20 pv e2e4 g1f3",
                "bestmove e2e4",
            ]
        );
    }

    // ---- generated sessions -------------------------------------------

    /// The words the protocol lets an engine open a line with.
    const SPOKEN: [&str; 6] = ["info", "bestmove", "id", "option", "uciok", "readyok"];

    /// The keywords a generated line opens with, near misses included.
    /// `bench` is absent: it runs a real bench whoever is behind the loop,
    /// and prints a table rather than protocol.
    const KEYWORDS: [&str; 15] = [
        "uci",
        "isready",
        "ucinewgame",
        "setoption",
        "position",
        "go",
        "perft",
        "display",
        "stop",
        "ponderhit",
        "debug",
        "goodbye",
        "positional",
        "",
        "  go",
    ];

    /// A word a command line might carry.
    fn word() -> impl Strategy<Value = String> {
        prop_oneof![
            prop::sample::select(vec![
                "name",
                "value",
                "Hash",
                // so a generated setoption can name an option
                "Clear",
                "Move",
                "Overhead",
                "Threads",
                "startpos",
                "fen",
                "moves",
                "wtime",
                "btime",
                "winc",
                "binc",
                "movestogo",
                "movetime",
                "infinite",
                "depth",
                "nodes",
                "mate",
                "hash",
                "taint",
            ])
            .prop_map(String::from),
            prop::sample::select(vec![
                "0",
                "1",
                "-1",
                "16",
                "300000",
                "99999999999999999999",
                "3.5",
            ])
            .prop_map(String::from),
            prop::sample::select(vec![
                "e2e4", "e7e8q", "0000", "e9e9", "a1", "-", "refuse", "trust",
            ])
            .prop_map(String::from),
            "[a-zA-Z0-9]{1,6}",
        ]
    }

    fn line() -> impl Strategy<Value = String> {
        (
            prop::sample::select(&KEYWORDS[..]),
            prop::collection::vec(word(), 0..7usize),
        )
            .prop_map(|(keyword, words)| {
                let mut line = keyword.to_string();
                for word in words {
                    line.push(' ');
                    line.push_str(&word);
                }
                line
            })
    }

    fn session() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(line(), 0..12usize)
    }

    /// How many of these lines the loop will dispatch as a `go`.
    fn gos(lines: &[String]) -> usize {
        lines.iter().filter(|line| first_word(line) == "go").count()
    }

    fn bestmoves(said: &str) -> usize {
        said.lines()
            .filter(|line| line.starts_with("bestmove"))
            .count()
    }

    fn run_session(lines: &[String]) -> String {
        let mut uci = recording();
        uci.run(Cursor::new(lines.join("\n") + "\n"));
        uci.out.read_back()
    }

    proptest! {
        /// Whatever arrives, the loop says only what the protocol defines.
        #[test]
        fn a_session_is_answered_in_the_protocol(lines in session()) {
            for line in run_session(&lines).lines() {
                prop_assert!(
                    SPOKEN.iter().any(|keyword| line.starts_with(keyword)),
                    "said something the protocol does not define: {}",
                    line
                );
            }
        }

        /// Exactly one bestmove for every go: none and the game hangs on our
        /// clock, two and the second is read as the answer to the next go, a
        /// move played in a position it was not chosen for.
        #[test]
        fn every_go_is_answered_exactly_once(lines in session()) {
            let said = run_session(&lines);
            prop_assert_eq!(gos(&lines), bestmoves(&said), "said: {}", said);
        }

        /// Nothing after a quit is read, whatever it is.
        #[test]
        fn a_quit_ends_the_session(before in session(), after in session()) {
            let mut lines = before.clone();
            lines.push("quit".to_string());
            lines.extend(after);
            let said = run_session(&lines);
            prop_assert_eq!(gos(&before), bestmoves(&said), "the lines after a quit were read");
        }
    }

    proptest! {
        // few cases, because every one of them searches
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn a_real_engine_keeps_the_same_promises(lines in prop::collection::vec(line(), 0..5usize)) {
            // a generated perft depth like 300000 would not finish, and a go
            // with no clock searches to the depth cap, so perft is dropped
            // and every go is given a move time. It goes first because the
            // first of a repeated word is read, and infinite would beat it
            let lines: Vec<String> = lines
                .into_iter()
                .filter(|line| first_word(line) != "perft")
                .map(|line| match first_word(&line) {
                    "go" => {
                        let rest = line.split_once("go").map_or("", |(_, rest)| rest);
                        format!("go movetime 5 {}", rest.replace("infinite", ""))
                    }
                    _ => line,
                })
                .collect();
            let mut uci = uci();
            uci.run(Cursor::new(lines.join("\n") + "\n"));
            let spoken = said(&uci);

            for line in spoken.lines() {
                prop_assert!(
                    SPOKEN.iter().any(|keyword| line.starts_with(keyword)),
                    "said something the protocol does not define: {}",
                    line
                );
            }
            prop_assert_eq!(gos(&lines), bestmoves(&spoken), "said: {}", spoken);
        }
    }

    // ---- the session loop ---------------------------------------------

    /// A session on the production wiring, with lines typed in and what was
    /// said read back while it runs.
    struct Driven {
        typed: Sender<String>,
        said: SharedWriter<Vec<u8>>,
        session: thread::JoinHandle<()>,
    }

    impl Driven {
        fn of<T: Engine + Send + 'static>(engine: T) -> Self {
            let (typed, script) = channel::<String>();
            let said = SharedWriter::new(Vec::new());
            let out = said.clone();
            let session = thread::spawn(move || {
                UCI::with_writer(engine, out).wire(move || script.into_iter().map(Ok));
            });
            Self {
                typed,
                said,
                session,
            }
        }

        fn searching() -> Self {
            Self::of(small_engine())
        }

        /// An engine that answers at once, so a held answer can be tested
        /// without waiting for a search to run out of depths.
        fn instant() -> Self {
            Self::of(Recorder::to_move(Color::White))
        }

        fn type_line(&self, line: &str) {
            let _ = self.typed.send(line.to_string());
        }

        fn said(&self) -> String {
            self.said.read_back()
        }

        /// Everything said once `what` has been, or a failure naming what
        /// was said instead. The deadline bounds a real search on any
        /// machine.
        fn wait_for(&self, what: &str) -> String {
            self.wait_for_times(what, 1)
        }

        /// Everything said once `what` has been said `times` over.
        fn wait_for_times(&self, what: &str, times: usize) -> String {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let said = self.said();
                let count = said.matches(what).count();
                if count >= times {
                    return said;
                }
                assert!(
                    Instant::now() < deadline,
                    "{:?} was said {} times, not {}, in thirty seconds: {}",
                    what,
                    count,
                    times,
                    said
                );
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// Nothing more is said for this long.
        fn stays_quiet_for(&self, span: Duration) -> String {
            let said = self.said();
            thread::sleep(span);
            assert_eq!(said, self.said(), "something was said in the meantime");
            said
        }

        /// Close the interface and wait for the session to end.
        fn finish(self) -> String {
            drop(self.typed);
            self.session.join().expect("the session panicked");
            self.said.read_back()
        }
    }

    #[test]
    fn a_panic_is_said_where_the_interface_can_read_it() {
        // the hook is process wide, so read back this test's own buffer
        let said = SharedWriter::new(Vec::new());
        report_panics_to(said.clone());
        let panicked = thread::spawn(|| panic!("the search fell over")).join();
        assert!(panicked.is_err());
        let line = said.read_back();
        assert!(
            line.starts_with("info string panicked at ") && line.contains("the search fell over"),
            "the panic was reported as: {}",
            line
        );
    }

    /// The last thing said, which is the bestmove in every session here.
    fn last_line(said: &str) -> &str {
        said.lines().last().unwrap_or("")
    }

    #[test]
    fn a_stop_mid_search_answers_with_a_real_move() {
        // twenty seconds of move time, stopped inside the first
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("go movetime 20000");
        driven.wait_for("info depth 1");
        let stopped = Instant::now();
        driven.type_line("stop");
        let said = driven.wait_for("bestmove");
        assert!(
            stopped.elapsed() < Duration::from_secs(10),
            "the stop was not acted on: {}",
            said
        );
        assert_ne!(
            last_line(&said),
            "bestmove 0000",
            "a stopped search answered with no move: {}",
            said
        );
        driven.finish();
    }

    /// A perft holds the loop while the reader takes the rest in, so the
    /// stops are read before the search they are meant for begins.
    #[test]
    fn a_stop_read_before_its_search_begins_still_stops_it() {
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("perft 4");
        driven.type_line("go movetime 20000");
        let typed = Instant::now();
        driven.type_line("stop");
        driven.wait_for("bestmove");
        assert!(
            typed.elapsed() < Duration::from_secs(10),
            "the stop was lost: {}",
            driven.said()
        );
        driven.finish();
    }

    /// Both stops are read while the perft holds the loop. The first stop's
    /// dispatch used to take the second's flag down with it, and the second
    /// search held its answer until the interface left.
    #[test]
    fn each_of_two_quick_searches_is_stopped_by_its_own_stop() {
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("perft 4");
        for line in ["go infinite", "stop", "go infinite", "stop"] {
            driven.type_line(line);
        }
        // both answer, or the second search was never stopped
        driven.wait_for_times("bestmove", 2);
        driven.finish();
    }

    /// A stop typed while nothing searches is counted as read like any
    /// other. The reader once counted a stop only during a search, and the
    /// stray one's dispatch then spent a later search's stop.
    #[test]
    fn a_stop_while_idle_leaves_the_next_searches_their_own_stops() {
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("perft 4");
        for line in ["stop", "go infinite", "stop", "go infinite", "stop"] {
            driven.type_line(line);
        }
        // both answer, or a search was never stopped
        driven.wait_for_times("bestmove", 2);
        driven.finish();
    }

    #[test]
    fn a_stop_while_nothing_is_searching_is_taken_in_silence() {
        // it used to come back as an unrecognised command
        let driven = Driven::instant();
        driven.type_line("stop");
        driven.type_line("isready");
        driven.wait_for("readyok");
        assert_eq!(driven.finish(), "readyok\n");
    }

    #[test]
    fn an_isready_is_answered_while_a_search_runs() {
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("go movetime 20000");
        driven.wait_for("info depth 1");
        driven.type_line("isready");
        let said = driven.wait_for("readyok");
        assert!(
            !said.contains("bestmove"),
            "the search had already answered: {}",
            said
        );
        driven.type_line("stop");
        driven.wait_for("bestmove");
        driven.finish();
    }

    /// The perft holds the loop, so the isready is read before the go it
    /// follows is dispatched. An interface waits for the readyok before it
    /// sends the stop, so an isready queued behind the go is never reached.
    #[test]
    fn an_isready_read_before_its_go_is_dispatched_is_answered() {
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("perft 4");
        driven.type_line("go infinite");
        driven.type_line("isready");
        let said = driven.wait_for("readyok");
        assert!(!said.contains("bestmove"), "{}", said);
        driven.type_line("stop");
        driven.wait_for("bestmove");
        driven.finish();
    }

    #[test]
    fn a_go_nothing_bounds_holds_its_move_until_a_stop_arrives() {
        // the engine answers at once, so the deepening is over long before
        // the stop; the bestmove still waits for it
        for line in ["go infinite", "go"] {
            let driven = Driven::instant();
            driven.type_line(line);
            assert_eq!(
                driven.stays_quiet_for(Duration::from_millis(50)),
                "",
                "{} answered without being stopped",
                line
            );
            driven.type_line("stop");
            driven.wait_for("bestmove");
            driven.finish();
        }
    }

    #[test]
    fn a_go_that_cannot_be_read_answers_without_waiting_for_a_stop() {
        // a depth or a clock that cannot be read used to leave the go with
        // nothing to bound it, holding its answer for a stop
        for line in ["go depth abc", "go btime abc", "go infinite nodes x"] {
            let driven = Driven::instant();
            driven.type_line(line);
            driven.wait_for("bestmove 0000");
            driven.finish();
        }
    }

    #[test]
    fn the_interface_leaving_ends_a_held_answer() {
        // a pipe that closes without a quit is an interface that has gone;
        // the hold used to park on a stop that could no longer come
        let driven = Driven::instant();
        driven.type_line("go infinite");
        let said = driven.finish();
        assert!(
            last_line(&said).starts_with("bestmove"),
            "the held answer was never said: {}",
            said
        );
    }

    #[test]
    fn a_bounded_go_answers_without_being_stopped() {
        let driven = Driven::instant();
        driven.type_line("go depth 3");
        driven.wait_for("bestmove");
        driven.finish();
    }

    #[test]
    fn a_position_sent_during_a_search_is_applied_after_it() {
        // the second go proves which position the engine ended up on: from
        // that one there is no move at all
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("go movetime 20000");
        driven.wait_for("info depth 1");
        driven.type_line("position fen 7k/6Q1/6K1/8/8/8/8/8 b - - 0 1");
        driven.type_line("go depth 1");
        driven.type_line("stop");
        driven.wait_for("bestmove 0000");
        let said = driven.finish();
        let bestmoves: Vec<&str> = said
            .lines()
            .filter(|line| line.starts_with("bestmove"))
            .collect();
        assert_eq!(bestmoves.len(), 2, "{}", said);
        assert_ne!(bestmoves[0], "bestmove 0000", "{}", said);
        assert_eq!(bestmoves[1], "bestmove 0000", "{}", said);
    }

    /// On the production wiring, since an answer held for a stop only shows
    /// with a reader attending.
    #[test]
    fn a_go_mate_answers_with_the_mate_and_without_a_stop() {
        let driven = Driven::searching();
        driven.type_line("position fen 6k1/5ppp/8/8/8/8/8/R5K1 w - - 0 1");
        driven.type_line("go mate 1");
        let said = driven.wait_for("bestmove");
        assert_eq!(last_line(&said), "bestmove a1a8", "{}", said);
        assert!(said.contains(" score mate 1 pv a1a8"), "{}", said);
        // one ply, so the second depth was never begun
        assert!(!said.contains("info depth 2 "), "{}", said);
        driven.finish();
    }

    #[test]
    fn a_quit_during_a_search_answers_before_it_exits() {
        // every go gets a bestmove, a quit included
        let driven = Driven::searching();
        driven.type_line("position startpos");
        driven.type_line("go movetime 20000");
        driven.wait_for("info depth 1");
        driven.type_line("quit");
        let said = driven.finish();
        assert!(last_line(&said).starts_with("bestmove"), "{}", said);
        assert_ne!(last_line(&said), "bestmove 0000", "{}", said);
    }

    #[test]
    fn what_holds_its_answer_is_what_nothing_bounds() {
        let holds = |line: &str| {
            Go::of(&Params::of(line), Color::White, DEFAULT_MOVE_OVERHEAD_MS)
                .expect(line)
                .holds_its_answer()
        };
        assert!(holds("go infinite"));
        assert!(holds("go"));
        // infinite outranks anything sent beside it, as the protocol says
        assert!(holds("go infinite depth 2"));
        assert!(!holds("go depth 2"));
        // a mate in N is a depth, so it bounds the search as one does
        assert!(!holds("go mate 2"));
        assert!(holds("go infinite mate 2"));
        assert!(!holds("go nodes 5000"));
        // too large to hold reads as no budget
        assert!(holds("go nodes 99999999999999999999999"));
        assert!(!holds("go movetime 500"));
        assert!(!holds("go wtime 1000"));
        // the overhead shrinks a budget and never takes one away
        let held_back = |line: &str| {
            Go::of(&Params::of(line), Color::White, OVERHEAD_MAX_MS)
                .expect(line)
                .holds_its_answer()
        };
        assert!(!held_back("go movetime 500"));
        assert!(!held_back("go wtime 1000"));
        assert!(held_back("go infinite"));
    }
}
