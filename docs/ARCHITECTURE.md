# Architecture

An overview of how the code is organized and how the main parts work. See
[DEVELOPMENT.md](DEVELOPMENT.md) for how to build, test and measure a change,
[INSTRUMENTS.md](INSTRUMENTS.md) for what the search measures about itself, and
[ROADMAP.md](ROADMAP.md) for what is not implemented yet.

## Overview

The workspace has two crates:

- **arche-core/**: The engine itself. Board, move generation, search,
  evaluation and the transposition table.
- **src/**: The `arche` binary. Wraps the engine in the UCI protocol (the
  text protocol chess GUIs and match runners speak).

The split means the engine can be tested without spawning a process and the
protocol can be tested without running a search.

The board is represented using bitboards: one 64 bit integer per piece type
and one per colour, with one bit per square. The search is alpha beta with
iterative deepening, quiescence search and a transposition table. Evaluation
is material plus piece square tables, tapered between middlegame and endgame,
plus the answer of a small neural net.

## Code map: arche-core

- **board.rs**: The position and the rules. Holds the piece bitboards plus some
  state that could be recomputed from them but would be too slow to: an array
  of what stands on each square, the zobrist key, the evaluation's running
  totals (material, the piece square score and the net's hidden layer), the
  pieces giving check and each side's king square. That is the position, 704
  bytes, and the board is a stack of 256 of them by ply with a ring of the keys
  before each (read by the repetition rule). A make copies the current position
  into the next slot and plays the move there, placing every piece through one
  function that keeps the derived state in sync; the unmake steps the ply back.
  The copy leaves out the net's hidden layer, which is 512 of the 704 bytes:
  the make writes the child's from the parent's and the pieces of the move. The
  make is compiled twice, once for AVX2, and asks the processor which to run.
  Debug builds recompute the derived state from scratch after every make and
  unmake and assert it matches, so a bug in an incremental update fails tests
  instead of misevaluating quietly. It holds no weight: the evaluation keeps
  those and reads the board through `pub(crate)` accessors. Move generation
  also lives here, each list with its captures first so the ordering keys only
  those. It is pseudo-legal: moves are generated without checking whether they
  leave the king in check, and `make_move` rejects the ones that do. When
  already in check the list is first filtered down to moves that could address
  the check, which saves sorting and playing moves that would only be rejected.
  Two questions the search asks about a move before making it are answered here
  as well: what a swap on its square is worth, and whether it gives check.
- **swap_table.rs**: What a swap wins when no slider can join it from
  behind, by capturer and each side's attackers counted by value. Built at
  compile time; `see` reads it and walks the swap only when it cannot.
- **magic.rs**: Attack lookups for the sliding pieces (bishop, rook,
  queen), using magic bitboards: a table computed at compile time that maps
  "rook on this square, these pieces in the way" directly to the attacked
  squares. The "magic" is the multiplication trick used for the index.
- **bitboard.rs**: Bit level helpers for the boards.
- **misc.rs**: The piece, colour and coordinate types.
- **play.rs**: A single move. Six bytes, and the size is load bearing:
  move lists live on the stack at every level of the search, so a bigger
  move means a slower search. ROADMAP.md records the failed attempts to
  enlarge it.
- **engine.rs**: The search. Alpha beta (skip any line already proven
  worse than one we can force), deepening one ply at a time with each pass
  seeding the next through the transposition table and opening at an
  aspiration window around the last pass's score, widened on the side a
  pass falls outside it. At the horizon,
  quiescence search keeps following captures until the position goes
  quiet, since evaluating in the middle of an exchange scores a hanging
  queen as material. Also here: principal variation search (ask a move
  after the first whether it beats the best so far before searching it
  properly), reverse futility pruning (answer a node from its evaluation
  when that is already far above what the opponent can accept), null move
  pruning (answer it from a reduced search of the position left by passing
  the move), internal iterative reduction (search a node the table has no
  move for a ply shallower), the check extension and the singular extension
  (search a deep node's table move a ply deeper when a half depth search
  with that move excluded shows nothing else comes close).
- **late_move.rs**: What a node does with a quiet move its ordering put late.
  The late move reduction scouts such a move shallower, by plies read off a
  table by the node's depth and the move's index, and trusts the answer when it
  comes back low. A capture the swap prices as losing is scouted the same way,
  by the table's amount. The reduction applies in a window on a mate score too,
  where the rules below that drop a move stand down. The scout of a quiet runs
  a ply shallower still once the move's index passes a floor that rises with
  the node's depth. From depth five every scout at a node runs a ply shallower
  again when the node is not improving, that is when its static evaluation is
  no higher than at the same side's last turn. From depth four a move is not
  searched at all when the static evaluation stands a margin under beta that
  grows with depth. At depths one to three, below that floor, two rules drop a
  quiet move after the node's first: quiet futility, where the static
  evaluation plus a pawn a ply cannot reach alpha, and a count, once the node
  has searched four moves a ply. None of the three drops a move while every
  move searched is answered by a mate.
- **ordering.rs**: The order moves are tried in. The transposition table's
  move first, then the captures the swap prices as winning or even, by
  what each wins with most valuable victim / least valuable attacker
  breaking the ties, then the quiet moves by two memories the search fills
  as it goes: the killers, which are the quiet moves that cut off at this
  distance from the root, and a history of how often each quiet move has
  cut off against how often it was tried and did not. The history is two
  tables summed: one keyed by the move's squares, and from two plies of
  depth a continuation table keyed by the move's piece and to square under
  the move that reached the node. A move
  the table has marked down sorts behind the quiet moves nothing is known
  about. The losing captures close the list. The quiet moves are put in
  order only as far as the move loop reads them. Alpha beta prunes more the
  sooner a good move is found, so ordering has an outsized effect on tree
  size.
- **limits.rs**: When to stop searching. A clock, a node budget, a soft
  line past which no new depth begins, set from how much of the last
  depth's nodes went to the chosen move and how many depths have kept
  that move, and a stop flag shared with the interface thread. On a game
  clock the soft line is a part of the move's share, and a depth already
  begun may run on past the share to a harder limit. The flag is read in
  the same place as the clock, roughly every three thousand nodes. In the
  first depth neither is read for twenty thousand nodes, so an ordinary
  first depth always finishes.
- **value.rs**: A score plus a taint bit recording whether it depended on
  a repetition or fifty move draw somewhere down its line. Such a score is
  only true of the path that produced it, which the table needs to know.
  The mate arithmetic lives here too: what scores count as a forced mate,
  how one is read back as moves to mate, and the window mate distance
  pruning leaves a node.
- **transposition.rs**: The transposition table: a cache of positions
  searched before, keyed by zobrist hash, holding the score and best move
  found last time and the position's static evaluation. Entries are 16
  bytes, four to a cache line, replaced by age and depth; the four keys'
  slices sit side by side at the head of the line, so one compare reads
  them all. A hit can answer a node outright or just say which move to try
  first. Before the search makes a move it asks the cache for the child's
  bucket, under the board's guess at the child's key, so the line arrives
  while the move is made. Tainted scores are by default trusted anyway,
  except close to the fifty move horizon where every cutoff is refused;
  ROADMAP.md has the match that chose that, and the reference search keeps
  the refusal. Outside its signature audit the table counts nothing;
  ghi.rs does.
- **ghi.rs**: What the search counts of its use of the table, draw taint
  included. The searcher owns the counts, so they survive a new table. The
  bench prints them.
- **eval/**: What a position scores.
  - **mod.rs**: The material values, the phase weights the taper is read at,
    the accumulator, and the sum the search asks for. The board's make tells
    the accumulator about every piece placed, removed and moved and writes
    the net's hidden layer beside it (counting a side again from every piece
    when its king crosses the middle), and its unmake steps back to the
    parent's copy, so all the leaf has left to do is the taper and the net's
    output. Material that cannot mate is answered with
    a hard zero. `ROWS` gathers what a make reads for one piece on one square,
    but for the net's weights, into one row.
  - **net.rs**: A small neural net over a piece of one colour on one square,
    added to material and the tables. A side whose king is on files e to h
    sees the board mirrored left to right. The position keeps the one hidden
    layer for each side of the board, and the leaf clips, squares and weighs
    it. The weights are `net.bin`, trained outside the repository on the
    engine's own games, and `net_answers.txt` is what the trainer's own
    arithmetic answers on the suites, which a test holds the engine to.
  - **bishop_knight.rs**: Which corners to drive a bare king to when mating
    with a bishop and a knight, and how near the mating king stands. Read in
    that ending alone, in place of the net.
- **psqt.rs**: The piece square tables. Every piece has a second table
  for the endgame; both phases are packed into one integer so the taper
  costs one multiply.
- **zobrist.rs**: The position hash, updated incrementally as pieces move.
- **bench.rs**: A fixed suite of positions searched to a fixed depth,
  printing exact node counts. This is what a commit's `Bench:` trailer
  states and what CI verifies. Beside it, the games suite: positions drawn
  from whole games and searched to a node budget, which weights the phases
  of a game the way play does, for measuring speed.
- **recorder.rs**: What the five recorders below share: the reservoir that
  hangs off an engine and keeps one node in every n, the loop that searches
  a suite with one armed, and the lanes that keep their samples apart. An
  engine with nothing armed searches the tree it would without them.
- **residual.rs**: What the shortcuts cost in accuracy. It samples the
  nodes reverse futility and the null move pass answered, and the nodes
  reverse futility could have answered and did not, then replays each one
  under the reference search to see whether the cutoff was one the
  position allowed. Driven by the `residuals` argument.
- **census.rs**: Which move cuts a node off, and what it cut ahead of. One
  row per sampled full width node, whether it cut or ran out of moves, so
  the two can be read against each other. Driven by the `cutoffs`
  argument.
- **reduction.rs**: What trusting a reduced scout decided. One row per
  sampled scout, and a fail low is replayed at the depth its move was
  denied to say whether the reduction threw a move away. Driven by the
  `reductions` argument.
- **effort.rs**: What a rule frees, and where the freed effort goes. The
  one instrument that describes two trees: it searches the suite twice,
  once with a named switch off, and joins the two runs by the node, so a
  row says whether each side reached it and what each spent under it.
  Driven by the `effort` argument.
- **forced.rs**: What one shortcut decision cost the root. It samples the
  decisions a default search takes, then searches each root again with one
  of them inverted wherever the search meets it, and reports what the root
  answered both times. Driven by the `forced` argument.
- **quiet.rs**: Which positions of a suite are quiet, that is have nothing to
  win by a capture for either side, with the static evaluation of each. The
  program that trains the net asks it. Driven by the `quiet` argument.
- **tactics.rs**: 300 tactical positions with a pinned pass count, gated
  in CI.
- **strategy.rs**: 1500 quiet positions, each move graded out of a
  hundred, with a pinned point total, gated in CI beside the pass count.

## Code map: src

- **main.rs**: Argument handling. `bench` and the research commands run
  and exit; no argument starts the UCI loop.
- **uci.rs**: The protocol: what each command means, the options the
  handshake advertises, and what a `go` may spend. Every line reaches it
  through the session loop, on the thread the engine was built on.
- **instruments.rs**: What the research commands take and run. They are
  not the protocol (an interface cannot ask for any of them), which is why
  they are here rather than in uci.rs. `INSTRUMENTS` pairs every argument
  that takes words, `bench` included, with a reader that returns its run or
  refuses the line, and main.rs dispatches and spells the usage from it.
- **session.rs**: The threads a session runs on. A reader owns stdin and
  acts on the commands that cannot wait for a search to end (`stop`,
  `quit`, `isready`); everything else is queued for the session loop,
  which hands each line back to the protocol in order. A search is
  interrupted by setting the stop flag. A pipe closing counts as a quit,
  so a dead GUI cannot leave a search running.
- **params.rs**: Reads the word/value pairs UCI commands are made of, and
  the phrases where a name runs to more than one word, as `Clear Hash` does.
- **command.rs**: What a command line argument is called and what words it
  takes, declared once, so `--help` cannot describe a line the parser does
  not take.
- **time_control.rs**: Reads the time part of a `go` line, and turns a clock
  into a time budget for one move.

## Code map: scripts

Most of `scripts/` is measurement plumbing, described in DEVELOPMENT.md
where each measurement is, or in the script's own header where it is not.
