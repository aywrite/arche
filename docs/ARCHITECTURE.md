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
plus six terms counted at the leaf (piece mobility, king safety, pawn
structure, the squares in front of a passed pawn, the king attack zone and
the tempo), plus an untapered factorization machine term over every pair of
pieces, plus the correction of a small neural net.

## Code map: arche-core

- **board.rs**: The position and the rules. Holds the piece bitboards plus
  some state that could be recomputed from them but would be too slow to: an
  array of what stands on each square, the zobrist key, a second key over the
  pawns alone, the evaluation's running totals (material, the piece square
  score, the pair term's sums and the net's hidden layer), the pieces giving
  check and each side's king square. That is the position, 512 bytes, and the
  board is a stack of 256 of them by ply with a ring of the keys before each
  (read by the repetition rule). A make copies the current position into the next slot
  and plays the move there, placing every piece through one function that
  keeps the derived state in sync; the unmake steps the ply back. Debug
  builds recompute the derived state from scratch after every make and unmake
  and assert it matches, so a bug in an incremental update fails tests instead
  of misevaluating quietly. It names no evaluation term: each one reads the
  boards it needs through `pub(crate)` accessors and keeps its own counts and
  masks beside its weights. Move generation also lives here, each list with
  its captures first so the ordering keys only those. It is pseudo-legal:
  moves are generated without checking whether they leave the king in check,
  and `make_move` rejects the ones that do. When already in check the list is
  first filtered down to moves that could address the check, which saves
  sorting and playing moves that would only be rejected. Two questions the
  search asks about a move before making it are answered here as well: what a
  swap on its square is worth, and whether it gives check.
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
  table by the node's depth and the move's index, and trusts the answer when
  it comes back low. A capture the swap prices as losing is scouted the same
  way, by the table's amount. The scout of a quiet runs a ply shallower
  still once the move's index passes a floor that rises with the node's depth.
  From depth five every scout at a node runs a ply shallower again when the
  node is not improving, that is when its static evaluation is no higher than
  at the same side's last turn. From depth four a move is not searched at all
  when the static evaluation stands a margin under beta that grows with depth.
  At depths one to three, below that floor, two rules drop a quiet move after
  the node's first: quiet futility, where the static evaluation plus a pawn a
  ply cannot reach alpha, and a count, once the node has searched four moves a
  ply.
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
- **eval/**: What a position scores: a file per leaf term, the pair term and
  its table, the net and its weights, and two files for what they share.
  - **mod.rs**: The material values, the phase weights the taper is read at,
    the accumulator, and the sum the search asks for. The board's make tells
    the accumulator about every piece placed, removed and moved, and its
    unmake steps back to the parent's copy, so material and the piece square
    score are carried rather than counted; the leaf terms are computed at the
    leaf. Material that cannot mate is answered with a hard zero, which with
    the pair term and the net below is where the score is not a sum over the
    weights.
    `ROWS` gathers what a make reads for one piece on one square into one
    row. `TERMS`, a descriptor per leaf term, is what the tuner lays its slot
    vector out from. One walk over each side's pieces probes each attack set
    once for both mobility and the king attack zone.
  - **factors.rs**: The pair term, a factorization machine over the piece
    square features: a weight for every pair of pieces, as the inner product
    of two rows of sixteen factors. The accumulator keeps the sum and the
    difference of the two perspectives' sums of the rows, so the leaf reads
    one dot product of the two rather than two sums of squares. The table
    is `factors16.rs`, generated by a fitting program outside the
    repository; the `machine-test` feature swaps in a seeded rank 8 table so
    the tests check the term on a table no fit chose.
  - **net.rs**: A small neural net over the same features, added to the rest
    of the evaluation as a correction. The accumulator keeps its one hidden
    layer for each side of the board, and the leaf clips, squares and weighs
    it. The weights are `net.bin`, trained outside the repository on the
    engine's own games, and `net_answers.txt` is what the trainer's own
    arithmetic answers on the suites, which a test holds the engine to.
  - **cache.rs**: The direct mapped cache the remembered terms are kept in,
    holding a value under the whole of its key. The searcher has three: one
    under the shelter's key holding the shelter and the pawn structure
    added, and two under the pawn key, holding the pawn structure alone and
    the set of passed pawns.
  - **mobility.rs**: How many squares each side's pieces cover. Read at every
    leaf and not remembered, since a piece that moves changes what every
    slider looking through its square sees.
  - **shelter.rs**: What stands between each king and the board, its own
    pawns and the enemy pawns coming for it. Computed at the leaf and then
    remembered, with the pawn structure added, under the pawns and the two
    king squares it is a function of, in a small table the searcher owns,
    because a king move rewrites a whole side's reading and there is nothing
    there to keep in step.
  - **pawn_structure.rs**: Each side's passed pawns by rank, its isolated
    pawns and its doubled ones. Remembered in the shelter's entry, and in a
    table of its own under the pawn key alone, which is asked only when the
    shelter's entry misses: it reads neither king, so a king move that
    misses the shelter's entry still finds it there.
  - **passer_squares.rs**: What stands around a passed pawn from the fourth
    rank on: how far each king is from its stop and queening squares, and
    whether the way is taken, attacked or clear. It reads the pieces, so it
    is scored at every leaf. Which pawns are passed is remembered.
  - **king_attack.rs**: How many squares of the enemy king's ring each side's
    knights, bishops, rooks and queens attack, off the same attack sets
    mobility walks but with nothing taken out of them. Read at every leaf and
    not remembered, for mobility's reason.
  - **tempo.rs**: A weight for the side to move, tapered like the rest, so
    the same position scores differently by whose turn it is.
  - **bishop_knight.rs**: Which corners to drive a bare king to when mating
    with a bishop and a knight, and how near the mating king stands. Read in
    that ending alone, and outside the terms the tuner fits.
- **psqt.rs**: The piece square tables. Every piece has a second table
  for the endgame; both phases are packed into one integer so the taper
  costs one multiply.
- **zobrist.rs**: The position hash, updated incrementally as pieces move.
- **bench.rs**: A fixed suite of positions searched to a fixed depth,
  printing exact node counts. This is what a commit's `Bench:` trailer
  states and what CI verifies. Beside it, the games suite: positions drawn
  from whole games and searched to a node budget, which weights the phases
  of a game the way play does, for measuring speed.
- **recorder.rs**: What the four recorders below share: the reservoir that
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
- **tune.rs**: What a position's evaluation is made of. The evaluation is
  linear in its weights except where material cannot mate, for the pair term,
  which a row carries as a number of its own, and for the net, which is left
  out. This writes down the position's side of the dot product, one coefficient per weight it touches.
  `reconstruct` folds a row back against the live tables and has to give the
  evaluation without the net exactly. Driven by the `terms` argument, and read by
  `scripts/tune.py`.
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
The four below are the offline half of the evaluation tuner, described in
[INSTRUMENTS.md](INSTRUMENTS.md), and each carries its reasoning in its
docstring:

- **groups.py**: Which of the three groups (train, selection, sealed) a pair
  of games falls in. Both scripts below import it, so a corpus cannot be built
  to one split and fitted against another.
- **harvest_games.py**: Downloads the strength runs' game artifacts into an
  archive before they expire, then rebuilds the corpus from the whole of it.
- **build_corpus.py**: Archived strength-run pgns in, an epd of unique
  post-book positions out, each labelled from its own group's games.
- **tune.py**: The loss harness and the fit. Reads an `arche terms` run and
  the corpus, rebuilds every row against the weights the run printed, and
  scores, cross validates or fits weight vectors.
