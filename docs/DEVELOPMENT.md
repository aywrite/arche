# Development

## Building

```
cargo build --release
```

The binary is written to `target/release/arche` (`arche.exe` on windows).
`arche --help` lists its arguments. `bench` is described below, and the
measurements of the search are in [INSTRUMENTS.md](INSTRUMENTS.md).

The release profile uses link time optimisation and a single codegen unit, so a
release build is slower to compile than a debug one and several times faster to
search. Always measure with a release build.

On x86-64 the build targets `x86-64-v2` (sse4.2 and popcnt), set in
`.cargo/config.toml`, whose comment has the measurement behind it and how a
personal cargo configuration combines with it. A machine without the level
builds the baseline, which is also how to reproduce a figure taken before the
default moved:

```
RUSTFLAGS= cargo build --release
set RUSTFLAGS=&& cargo build --release        rem cmd
$env:RUSTFLAGS=''; cargo build --release      # powershell
```

A `RUSTFLAGS` that is set at all, even empty, replaces the file's flags, which
is why the release workflow names a level for each variant it builds.

## Tests

```
cargo test --workspace --release
cargo test --workspace
```

The release run is the quicker and the usual choice while working. Run the
second before landing a change. It keeps the overflow checks and the board's
state-in-step assertions, which check everything the board derives from its
piece boards against a recompute on every move made and taken back. Release
compiles all of that out, so a green release run says nothing about them. The
second run is still compiled optimised (`opt-level = 2` on the test profile in
the root manifest), which leaves those checks on.
The perft suites are its longest tests.

CI also runs the release suite for the baseline target, which compiles the
quiet ordering's scalar forms in place of its SSE ones, so a change there is
tested on both:

```
RUSTFLAGS="-C target-cpu=x86-64" cargo test --workspace --release
```

and for x86-64-v3, the widest level a release ships, where the net's
accumulator update is compiled for the AVX2 registers:

```
RUSTFLAGS="-C target-cpu=x86-64-v3" cargo test --workspace --release
```

The net's leaf has a scalar form and an AVX2 one, and the processor picks as
the engine runs. Each has a test that calls it by name. On an x86-64 machine
without AVX2 the second fails rather than pass having run nothing, and
`-- --skip the_avx2_leaf` leaves it out.

The make is compiled twice in the same way, plainly and for AVX2, and one
test makes every move through both instances by name and holds the positions
equal. It fails on an x86-64 machine without AVX2 for the same reason, and
`-- --skip the_wide_one` leaves it out. On the x86-64-v3 build both instances
are compiled for AVX2 and differ only in how they copy a slot.

The Miri workflow runs the leaf's two under Miri once a week, which reports
undefined behaviour the processor lets pass, such as an aligned load of lanes
that are not aligned. It runs one test of the board beside them, a detached
board's make, which takes a slot of the position stack as a position and so
needs it written first; no other run can tell whether it was. Four more are
of a move read as its six bytes: the plain quiet's test, a quiet's code, and
two that key quiets four at a time, with killers that share their squares
and with squares past the board. It takes minutes, and locally it wants
nightly:

```
rustup toolchain install nightly --profile minimal --component miri,rust-src
RUSTFLAGS="-C target-cpu=x86-64-v3" MIRIFLAGS=-Zmiri-disable-isolation \
  PROPTEST_CASES=4 cargo +nightly miri test -p arche-core --lib -- leaf_forms \
  a_detached_board_leaves a_plain_quiet_is_told a_quiets_code_is \
  a_killer_that_shares a_square_past_the_board
```

The tactical and strategic suites are in none of these runs. They are marked ignored
and asked for by name, locally as in ci, since `--ignored` alone also runs
`regenerate_magics`, which prints replacement constants rather than checking
anything:

```
cargo test --workspace --release -- --ignored the_suite_finds_what_it_found_before
cargo test --workspace --release -- --ignored the_strategy_suite_scores_what_it_scored_before
```

The tactical suite counts how many of its three hundred positions the search
finds the move in, at a fixed depth with a fixed table, so the count is exact
and the same on any machine. `EXPECTED_PASSES` in `arche-core/src/tactics.rs`
pins it and the test fails on any other count, fewer or more. A change that
moves it updates the number in the same commit, and the count may never fall
under `FLOOR` in the same file. The bench says how much of the tree moved and
this says whether the answers got better.

The strategic suite is the Strategic Test Suite, fifteen themes of a hundred
quiet positions each, taken from the copy fsmosca/STS-Rating publishes under
the MIT licence, pinned at a commit and a checksum because that repository
revises positions on its default branch. Version five of the file is the one
taken: it scores ten moves a position where version three scores four, so the
engine's move is usually somewhere on the scale. The scores are out of a
hundred from a Stockfish 15 analysis of sixty seconds a position, so the suite
grades rather than passes or fails: a second best move earns most of the
points. `EXPECTED_POINTS` in `arche-core/src/strategy.rs` pins the total (out
of 149703) and the test fails on any other. A failure prints the fifteen
themes' points side by side, so it says which of them moved.

The tactical suite says whether the search still finds the move. The strategic
one says whether the evaluation still prefers the same kind of position, which
the tactical count can miss and the games only show after thousands of them.

The strategic total cannot say which way the evaluation moved, and its noise
is large. Changing one of a king shelter term's fourteen weights by one centipawn,
far too small to be a strength change, moved the total by +242 one way and
-170 the other. Over twenty eight such nudges it had a standard deviation of
447, and single themes moved by as much as 510. The shelter fit took +44 elo
and moved the total by -121. So a total read against zero, or a theme delta of
a few hundred, is not a finding. Against another vector of the same size the
suite discriminates well: the same fit scored about 2,300 points above a
permutation of its own fourteen numbers and about 3,500 above random vectors
of the same magnitude. So grade a term against permutations of its own weights
rather than against its absence. (Measured on the shelter fit; recorded in
acf076d, 12 September 2026. The net has since replaced that term.)

`arche-core/tactics.epd` is generated by `scripts/build_tactics.py` from a
published suite whose best moves are in san, which the engine does not read;
the script converts them once with python-chess so ci needs neither the network
nor a san parser. `arche-core/strategy.epd` is generated by
`scripts/build_strategy.py` from a source that also gives the moves in
coordinate notation, so it needs no san parser. `arche-core/games.epd` is
generated by `scripts/build_games.py`, which has the engine play itself from
the book. Adding a position to any of these files, or to `bench.epd`, changes
every number it has ever printed, so add to the end rather than edit.

Coverage has a workflow of its own, run from the actions tab only, because
instrumented the suite took about eighteen minutes when last measured (in
6f11ca4, 26 August 2026, at the bench depth of seven; the bench now searches to
eleven), most of it the perft tests, and nothing gates on the number. Run it
when the question is what the tests have never reached. Locally it wants a
component that `rust-toolchain.toml` leaves out on purpose, so that cloning
does not install it:

```
rustup component add llvm-tools-preview
cargo llvm-cov --workspace
```

The helper scripts have tests of their own, gated in ci by the Scripts
workflow. They pin the output formats the scripts parse (a fastchess result,
the bench's last line, a pgn), so an upstream that changes shape fails a test
instead of publishing the wrong number:

```
python3 -m pip install -r scripts/requirements.txt
python3 -m pytest scripts/tests
```

The tests that run a shell script are skipped on windows, which cannot run one
through its shebang; run them under wsl from the same checkout, since the
scripts are checked out with unix line endings whatever `core.autocrlf` says.

## Lints

They are gated in ci, and a clean tree prints no warnings:

```
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

The `allow(long_running_const_eval)` beside `MAGIC` in `arche-core/src/magic.rs`
is needed: the lint is deny by default and the const evaluation that builds the
tables trips it. Past about twice that length rustc also prints a warning no
`allow` silences, so the loops that build the tables make no call they can do
without.

The pre-commit configuration runs the formatter and `cargo check`, and on the
commit message checks that it is a conventional commit with a known scope
(what the changelog is generated from) and that it carries the trailers its
kind requires:

```
pip install pre-commit
pre-commit install --install-hooks
```

## Commit messages

The changelog separates changes to the engine from changes to everything around
it, and works that out from the type and the scope:

```
perf(search): Index the hash table without dividing
perf(bench): Stop the search benchmark timing a 500MB memset
```

The first is the engine getting faster and belongs under **Performance**. The
second is a benchmark getting faster and belongs under **Development**. Only
the scope tells them apart, so the scope is required and has to be one of
these. The build ones put a commit under **Development** whatever its type:

| scope | covers |
| --- | --- |
| `bench` | the criterion benchmarks and the bench |
| `book` | the opening book generator |
| `ci` | github workflows and the pre-commit configuration |
| `deps`, `deps-dev` | dependency bumps, what dependabot uses |
| `docker` | the lichess-bot image |
| `docs` | the readme and the files in `docs/`, when the change spans more than one area |
| `lint` | fmt and clippy fallout |
| `release` | cargo-release, git-cliff and the release workflows |
| `tactics` | the tactical and strategic suites and the totals they gate on |
| `workspace` | the crate layout, the manifests and the licence notices |

The engine ones are grouped by type instead:

| scope | covers |
| --- | --- |
| `board` | the board representation and make/unmake |
| `eval` | evaluation and the piece square tables |
| `magic` | move generation, the magic bitboards and their tables |
| `search` | alpha beta, quiescence and the transposition table |
| `uci` | the protocol, time management and the research commands |
| `zobrist` | the hash keys |

`feat`, `fix`, `perf`, `refactor` and `docs` get a section each, and `build`,
`chore`, `ci`, `style` and `test` all go to **Development**.

The commit-msg hook rejects a scope that is not on the list, so a mistyped
`perf(benchmark)` is not published as if the engine had got faster. Adding a
scope means adding it to the hook arguments in `.pre-commit-config.yaml`, to
the table above, and to `cliff.toml` if it is a build one or to
`scripts/check_trailers.py` if it is an engine one that states a bench;
`scripts/tests/test_scopes.py` fails until the four agree. An engine scope
that states no bench, as `uci` is, goes in that test's `NEITHER` instead of
the trailer check. Merge commits are exempt.

`git-cliff --unreleased` prints what the next release would say, which is the
quickest way to check a scope landed where it should.

## Commit trailers

A commit that changes the engine carries the bench after it, so the history
says how much of the tree each change looks at, and a commit that claims speed
carries how much it measured. Both are trailers (the `Key: value` lines git
keeps at the end of a message), and the commit-msg hook checks them:

| trailer | required on | produced by |
| --- | --- | --- |
| `Bench: 1234567` | `feat`, `fix`, `perf`, `refactor` and `revert` to `board`, `eval`, `magic`, `search` or `zobrist` | `scripts/bench_trailer.sh` |
| `Speed: +3.1% (bench nps, 95% interval +2.4% to +3.9%, 15 interleaved rounds over shuffled layouts vs a1b2c3d)` | `perf` to one of those scopes | `scripts/speed.sh` |
| `Elo: +12 ±8 (sprt [0, 10] passed, 1240 games, 10+0.1, vs v0.3.10)` | nothing, checked when present | the Strength workflow's summary |

An engine commit is made as

```
git commit --trailer "$(scripts/bench_trailer.sh)"
```

and a perf commit adds `--trailer "$(scripts/speed.sh | tail -n 1)"`. Both
scripts build the tree as it stands rather than as it is staged, so stage
everything first. The interval in the `Speed:` trailer is what the change is
read against: a plus three whose interval reaches down to plus one is not a
claim. Trailers written before 9c0369c (26 September 2026) carry the range of
the rounds as a spread instead, and the hook refuses that shape, so a perf
commit measured before then is measured again.

A refactor that moves nothing still states the bench, since unchanged is a
claim worth making. The Bench workflow builds every commit that states one and
counts it, so a wrong number fails the pull request. A commit rebased before it
lands is not the commit that was built, so the same workflow also reads every
commit pushed to master against the counts its own tree pins.

The trailers are the final paragraph of the message and nothing else, which is
how git reads them. The bench has to be the last bench number anywhere in the
message, because that is the one openbench reads, so a sentence that names one
goes above the trailers.

The `Elo:` line is pasted from the Strength workflow's summary, and `Elo: not
measured` is the honest alternative on a change that was not played. What it
was measured against has to be a commit or a release tag: `vs master` names
whatever master is when the trailer is read, and the run's own artifacts are
gone after ninety days. The changelog prints all three trailers after the
entry.

An `Elo:` figure from an sprt is a stopped estimate and leans high, because
the test stops on the batch where the games ran ahead. One that passes [0, 10]
on its first batch of 500 reads about +45 whatever the true effect between 0
and 20. Where a fixed sample was also played, it is the figure to quote: the
singular extensions (b61acfa) passed at +44 ±22 at 10+0.1 and read +28 ±15
over a fixed 1,000 games at 30+0.3.

## The bench and speed

What holds search behaviour still is the bench:

```
target/release/arche bench
```

It searches the positions in `arche-core/bench.epd` to a fixed depth with a
fixed table and prints, for each, the move and score, the nodes, the
transposition table and draw taint counters, and the speed. The node count is
exact, so it says the same thing on any machine, and
`node_counts_have_not_moved` in `arche-core/src/bench.rs` pins it position by
position. A deliberate change to the search is expected to move it, and the
numbers are updated in the same commit so the diff shows how much of each tree
is being looked at. The last line, `<nodes> nodes <nps> nps`, is the one the
match tools and the trailer read.

`bench` is also a uci command. Both take a depth after the word, as in `arche
bench 3`, for trying the command cheaply; the number that means anything is the
one at the default. Both also take `hash <MB>` and `taint
refuse|trust|skip|rule50`, as in `arche bench 7 hash 256 taint trust`, for
measuring what the table and the draw taint policy do rather than for pinning
anything; the header states what a run used, so it can be rerun from it. A
fourth word, `audit`, adds what the table's key signature costs and is
described in [INSTRUMENTS.md](INSTRUMENTS.md).

The suite, depth and table are fixed because changing any of them changes every
number the bench has ever printed. The depth has been raised twice, each time
after the search learned to prune: seven to nine in 2d51671 (the last bench at
seven was 4,102,609 nodes and the first at nine 52,404,553), and nine to eleven
in f18492d, after mate distance pruning shrank the suite to a twentieth (the
last at nine was 2,153,533 and the first at eleven 6,900,228). A `Bench:`
trailer or a note states the depth current when it was written and is not
adjusted.

### The games suite

```
target/release/arche bench games
```

searches `arche-core/games.epd` in place of the bench's suite: 96 positions
drawn uniformly from the positions after the book in 300 games the engine played
against itself (`scripts/build_games.py`), each to 100,000 nodes with a fresh
table. The bench searches to a depth, so its opening and middlegame positions
hold most of its nodes, where a game spends a similar budget on every move and
most of its moves come after the captures have thinned out. A saving in code
that runs where captures are dense therefore reads larger on the bench than on
this suite. Under cachegrind at cc5508b, counting source lines wherever they
were inlined, the lines of the swap (`Position::see`) were 1.8% of the bench's
instructions and 1.1% of the games suite's, and those of `engine.rs` 15.4% and
17.1%.

It is read beside the bench, not in its place. The bench is what the `Bench:`
trailer states and what the tests pin, and nothing pins the games suite. Its
node total is the budget times the positions except where a search stops short
(two mates in one do), so it moves only there. `games` takes `hash`, `taint`
and `audit` as the bench does, and refuses a depth. The report has the bench's
shape and last line. `scripts/instructions.py --games` counts it, and
`scripts/speed.py` has no option to run it.

### Measuring speed

Speed is measured against another build, never on its own: a rate says nothing
across machines, and a single pair of runs says little on one.
`scripts/speed.sh [base]` builds the base commit (head by default) from an
export, so the working tree is left alone, and hands both sides to
`scripts/speed.py`, which runs the bench for each side in turn with the side
that goes first alternating. Each round's two runs give one ratio, which
cancels whatever the machine was doing during that round. The change is the
Hodges-Lehmann estimate over the ratios (the median of the averages of every
pair of them), with the 95% interval the signed rank test gives, and that is
the `Speed:` trailer. Fewer than six rounds have no such interval and are
refused. The interval narrows with the square root of the rounds.

A binary's rate also depends on where its code landed: a hot loop that
straddles a cache line or a branch that shares a predictor slot costs time,
and almost any edit moves the addresses that decide it. That offset belongs to
the build, so no number of rounds on one binary a side removes it, and the
next unrelated commit draws a new one. So each round runs on a layout of its
own. `scripts/layouts.sh` links a side's compiled code again into as many
layouts as there are rounds: layout i moves the start of `.text` by a multiple
of sixteen bytes and has lld order the input sections by seed i (lld is what
rustc links x86_64 linux with by default). Round i runs layout i on both
sides, so the draw each build would have carried is spread through the rounds
and the interval measures it. A systematic effect survives, such as a hot path
grown past the micro-op cache; the luck of one draw does not. A change in the
code the compiler emits is not covered.

`speed.py` also measures the two default links, the builds a release ships,
for a third of the rounds and at least six, and prints their change on a line
marked diagnostic that the verdict and the trailer do not read. Shuffling
undoes a change whose point is where its functions sit (a path marked cold,
functions ordered by hand). `LAYOUTS=pad` keeps the order and moves only where
the code starts, and works under a linker that is not lld. `LAYOUTS=off`
measures one binary a side.

`speed.sh` runs fifteen rounds, or `ROUNDS`, over shuffled layouts unless
`LAYOUTS` says `pad` or `off`. The other settings are `speed.py`'s own options,
so to change one call it directly with the two sides:

- `--threshold` is what the verdict holds the interval against. The change is
  called faster or slower only when the whole interval is past it, no change
  only when the whole interval is inside it, and not resolved otherwise. Over
  layouts it is 1%, the smallest change worth calling one. On one binary a side
  it is 2%, set above the offsets a build's layout alone gave.
- `--loaded` (3% by default) runs a round again at the end when its pair ran
  that far below the median pair, reading a pair by the geometric mean of its
  two rates. At most a fifth of the rounds are replaced, and the report lists
  them. `--loaded 0` keeps every round. It is for a machine whose load comes in
  bursts, and is off over layouts unless asked for, since a pair's rates then
  carry both sides' layout and the rule would rerun a round for the layout it
  drew.
- `--cpu 4`, `--cpu 4,5` or `--cpu 4-7` pins every bench to those cpus, the way
  taskset reads them.

The measurement behind each default is beside its constant or function in
`scripts/speed.py`. Before the first round each side runs the bench once and
the run is thrown away, since the first run of a job was measured running about
a percent slow. Measure with nothing else building, pinned or not.

The Bench workflow's speed job does the same on every pull request, over forty
rounds of shuffled layouts with `--loaded 0`, both sides built and run on one
runner. It posts the result as a comment (or to the job summary alone for a
pull request from a fork) with the runner's cpu and each side's compiler. It
reports and does not gate: the count is the claim, and the rate is the context
it is read in.

The report lists each round, then a row a side with a change row under it,
then the paired change and its interval, which is what the trailer and the
verdict read. The faster half column is the mean of each side's faster half of
its rounds: a diagnostic with no interval, which the verdict does not read.
When the two sides count the same nodes the change row leaves the nodes and
time cells empty, since the time is then the rate upside down. When they
differ both are filled:

```
           nodes    time  median nps  faster half
base       51236454  7.31 s     7012455      7051903
candidate  47598112  6.70 s     7101336      7149012
change        -7.1%   -8.3%       +1.3%        +1.4%
```

`nps` divides out the size of the tree: a search that visits a tenth fewer
nodes at the same cost each shows +0.0% while finishing a tenth sooner. The
time column is that missing number. When the counts differ read neither rate
as a claim, since a change that prunes can post a better rate because the
nodes it stopped visiting were the dear ones. The time says what the change is
worth at this depth, and whether the smaller tree is the right one is for games
to say. The `Speed:` trailer keeps its one meaning, the change in rate against
a named commit.

Below what the rate can resolve, count instructions instead:

```
python3 scripts/instructions.py <base binary> <candidate binary>
```

It runs each side's bench once under cachegrind with the cache simulation off
and prints the instructions, the nodes and the instructions a node, then the
mispredicted branches and the mispredicts a node. `--games`
counts the games suite instead, and both sides need a build that has it. The
count repeats to within a few hundred instructions (e9afc4d), so one run a side
is enough and a change far smaller than the rate can see is a real one. It
covers the whole process, startup included, so the per node column moves a
little even when only the tree changed. The speed job counts both sides after
timing them and adds the count to its comment.

Cache misses, mispredicted branches and code alignment cost time and no
instructions, so a change that trades an instruction for a miss reads as a win
here and a loss in the rate. Edits made for other reasons move the count too.
Over v0.4.6 to ffdb1f0, 30 of the 34 such steps that changed the binary moved
it by under 30,000 instructions and the other four by up to 0.63%, so the
script's verdict calls a change within ±0.7% one such an edit could have
made. Four of the 17 steps made for speed fell inside that band as well, so
inside it the count cannot tell, which is not the same as no change. Read the
two together: a change the count shows and the rate cannot resolve is one in
instructions only. How far apart they can be shows in the same range. Keying
the quiet moves with SSE (8f9dafe) cut the instructions by 4.3% and the time
by 0.3%, since each vector instruction does more, and generating captures
first (376a2c5) cut the instructions by 1.3% and the time by 5.4%.

The mispredicts are the one such cost the run can model. Cachegrind simulates
a branch predictor beside the count, and the two columns move apart: a profile
guided build of 961aaf2 ran 5.0% fewer instructions and 22.6% more mispredicts
on the games suite, and timed level with the plain build. The predictor is
cachegrind's own and cruder than a processor's, so the column says which way
a change moved the branches that follow the data, not what a chip will miss;
the bench at 961aaf2 reads 13.4 a node. The count repeats to within a few
mispredicts, but the model reads branch addresses, so it moves with where the
code lands, which the instructions do not. Twelve layouts of 961aaf2 spanned
2.05%, and the script's second verdict calls a change within ±2.0% one a
layout could have made. Table latency is in neither column: prefetching the
child's bucket (8b879a8) ran 2.5% more instructions and 4.4% more mispredicts
on the bench and measured 9.1% faster.

Each pull request's count is read against its own base, so changes too small
to notice one at a time can add up. The Instruction history workflow, run by
hand, builds every commit on master's first parent line in a range that
touched the engine, all with one compiler, and counts each. Its summary gives
each commit's step from the one before, and the product of the steps that left
the node count alone, which is the drift in what the code costs with the
search's changes left out. A new rustc can move the count as far as a commit
does, so counts made by different compilers are not a series, and a range is
counted again each time rather than kept. `scripts/instruction_history.py`
does the counting and the report. Run locally, it builds inside the checkout
unless `CARGO_TARGET_DIR` points outside it, and inside, the checkout's
`.cargo/config.toml` applies to every commit's build as well as the commit's
own.

There are criterion microbenchmarks too, of move generation, perft and the
search at a fixed depth, for profiling by hand:

```
cargo bench -p arche-core --bench benchmark
```

Criterion keeps its previous results under `target/criterion`, so benchmark
master, apply the change, and benchmark again, and treat anything under about
ten percent as noise. They do not run in ci, where their single digit changes
were noise.

### The reference search

The search runs under a `SearchConfig`, and two configurations are named. The
reference, `SearchConfig::reference()`, is alpha-beta with every shortcut off:
its table never introduces a pruning error, though a cutoff from a deeper entry
can return a different fail-soft value. The tests in
`arche-core/src/engine/tests.rs` that search a position warm and cold and
compare the answers build the reference. They are the soundness check: a
change that claims to be sound keeps them green whatever else it moves.

The default is what the engine plays with and what the bench prints. Every
field of `SearchConfig` except the taint policy is a switch the reference has
off and the default on; the field comments say what each does. The taint
policy is `rule50` in the default and `refuse` in the reference.
`reference_node_counts_have_not_moved` pins the reference's tree beside the
default's, so a commit's diff says which kind of change it carries: one that
moves both counts touched the search the two share (the table, say), and one
that moves the default's alone is a shortcut or an ordering the reference does
not use.

## The instruments

[INSTRUMENTS.md](INSTRUMENTS.md) has the measurements the engine makes of its
own search. None of them is needed to build, test or commit a change.

## Playing a match against a previous version

A change can search twice as fast and still lose games. To see whether it
plays better, play the two versions against each other with
[fastchess](https://github.com/Disservin/fastchess) and an opening book such as
[8moves_v3](https://github.com/official-stockfish/books).

```
scripts/build_at.sh v0.3.7 /tmp/old
cargo build --release && cp target/release/arche /tmp/new

fastchess \
  -engine name=new cmd=/tmp/new \
  -engine name=old cmd=/tmp/old \
  -each proto=uci tc=10+0.1 -startup-ms 20000 \
  -openings file=8moves_v3.pgn format=pgn order=random \
  -rounds 200 -repeat -concurrency 2 -recover
```

- `-startup-ms 20000` gives each engine time to allocate its 256MB
  transposition table before it answers `uci`, which four copies starting at
  once can take longer over than the ten second default allows. The allowance
  is generous.
- `-repeat` plays each opening twice with the colours reversed, which removes
  most of the advantage of drawing a good opening.
- `-recover` keeps the match going if an engine crashes. Watch for `disconnect`
  in the output: a crashed game scores zero and the result is no longer a fair
  estimate.

A match can be played by node count instead of by the clock, with `nodes=N` in
place of `tc=` in the `-each` arguments. The search is deterministic, so such a
game is reproducible move for move on any machine at the same table size. The
count does not see how long a node takes, so a change that makes nodes faster
or slower is invisible to it. Use nodes to compare what a search does and the
clock to compare what it costs.

Roughly `800 / sqrt(games)` elo is the smallest difference a match can tell
from none, assuming every game is decisive:

| games | smallest difference worth believing |
| --- | --- |
| 50 | ~110 elo |
| 500 | ~35 elo |
| 5000 | ~11 elo |

The **Strength** workflow does the same on a runner, from the actions tab, and
reports to the run summary. Both sides can be named as a branch, a tag, a
commit or a pull request number:

- `candidate` is what is being tested, and defaults to the ref the workflow was
  run against
- `baseline` is what it is measured against, and defaults to the last full
  release, ignoring release candidates
- `games` and `time_control` are the size and the speed of the match
- `candidate_time_control` gives the candidate a clock of its own, for a time
  odds match of one build against itself, and left empty both sides play
  `time_control`
- `shards` is how many jobs it is split across

So a change can be measured before it merges by setting `candidate` to its pull
request number and leaving the rest alone. Every arm runs with a 256MB table a
side unless `hash_mb` says otherwise. The size is part of a figure: the table
aging arm (`813803e`) passed sprt [0, 10] at 16MB and read +4 ±9 at 256MB.

A runner plays about three and a third games a minute at 10+0.1 and one and a
tenth at 30+0.3, and play is capped at 150 minutes, so a match worth reading is
split into `shards` jobs that play at once. Each plays its own slice of the
book, cut from the seed by `book-slice`, so no two shards play the same opening
and the manifests make a run replayable. `match-estimate` pools the estimate
over every shard and reads it off pairs. A game the clock left without a
partner is in the shard table's score and in nothing else. Every shard keeps
its games and a manifest as an artifact, and the summary counts how the games
ended, so a result that leant on forfeits or crashes says so; those games stay
in the estimate.

The summary also says how fast each side searched in those games.
`scripts/ingame_speed.py` reads what fastchess writes in every move's
comment, the nodes and nodes a second of the engine's last info line, and
each game gives one ratio, the candidate's nodes a second against the
baseline's. A move's rate is read over the span that last line covers and
not over the whole thinking time, since a search stopped partway through an
iteration searches nodes it never reports, and that share moves with how a
change spends its iterations. Both sides played the game under the same
load, so the ratio cancels it the way a bench round does, and the change is
the paired estimate `speed.py` uses, with its 95% interval. It reads the
batch's own games, so a test run in several batches prints one line each.

The bench does not always carry over. Twenty one pairs the strength runs had
played were measured again on the bench over layouts. The two pure speed
changes read +3.9% and +0.8% on the bench and +3.5% and +0.3% in their
games, and the pairs whose trees barely differed missed their games by half
a point at the median. Skipping the mobility term where the stand pat was
going to cut read +5.8% on the bench and +1.9% over 900 games. The games run
a larger table, two to a runner, deeper and from book openings. When the
search changed, the two sides count different nodes and the line says what a
reported node cost, not whether the change is faster; that is what the
games' result is for.

The tools a match is read with (`match-estimate`, `rating-estimate`,
`match-terminations` and `book-slice`) are the
[`mache`](https://github.com/aywrite/mache) package, which has a repository of
its own. Both match workflows get them from its composite action, which also
builds fastchess and fetches the books. What each tool computes, and why the
pooling cannot be left to fastchess, is written there.

The workflows pin mache's actions at a commit, and Dependabot moves the pins in
a weekly pull request of their own. Read mache's changelog for a breaking line
before merging one. A breaking release changes what a match plays or how it is
read, and the bump then has to name the old behaviour where the workflows
relied on it, as the `book_table` inputs did at v0.6.0.

The release workflow calls Strength with five hundred games at 30+0.3 across
five shards, about ninety minutes of wall clock, and that run is the only one
that appends its result to the release notes. The slower control is the point:
a release is a batch of changes screened at 10+0.1, and a change that prunes or
reduces can look better there than it is. Five hundred games at that control
settle about twenty five elo either side (narrower than the table above,
because the interval is measured from the games' real spread, which draws and
paired openings both narrow). That is enough to see a batch that has given back
most of what it claimed, and not enough to settle a difference of five.

### The triggers a match can run under

A match input can be a pull request number, so the job fetches
`refs/pull/<n>/head`, builds that commit and plays it: code somebody without
write access wrote, running on a runner.

`actions/resolve-ref` refuses unless the trigger is one where the ref was
chosen by somebody who can already push: `workflow_dispatch`, `push`,
`schedule` or `release`. Its readme says what that covers. What it cannot
check is this repository's to get right: both match workflows declare
`permissions: contents: read` and neither is given a secret, which is what
makes a pull request number safe to offer. A workflow that granted `contents:
write` or passed a secret would pass the refusal and be unsafe. A third match
workflow has to keep both.

### Which openings are played

Strength and Calibrate both take a `book` input naming one of the blocks in
`scripts/book.sh`: the file, the format fastchess reads it in, how many
openings it holds and the sha256 of the unzipped file. A name with no block
stops the run in the resolve job.

| book | openings | |
| --- | --- | --- |
| `8moves_v3` | 34,700 | eight moves of a real game apiece, balanced |
| `UHO_4060_v2` | 242,201 | one position a line, unbalanced on purpose |

The default is `8moves_v3` in both workflows and stays there, because every
recorded figure was played on it and a figure on the other book is not
comparable. The second book exists to tell an opening-set effect from a
strength effect: play the same match on both and the difference is the
openings. The rungs of the first calibration panel disagreed with the fit by
about ninety elo more than their game counts explained, which is the size an
offset of that kind can reach. Under `-repeat` both engines play both colours
of an unbalanced opening, so it does not bias who wins; it makes decisive games
more common.

Both books are fetched at a pinned commit of `official-stockfish/books` and
checked against the block's sha256, so a file that changed upstream fails the
run rather than being played. The fetching action keys its cache on
`scripts/book.sh pin`, so moving the pin cannot hand back the old file.

### Asking whether instead of how much

A fixed count answers "how big is the difference". The narrower question "is
there one" is what the `sprt` input asks. It runs a
[sequential probability ratio test](https://en.wikipedia.org/wiki/Sequential_probability_ratio_test):
the games are weighed as evidence between two hypotheses, and the test ends at
the first batch whose evidence accepts one of them, with five percent error
each way.

The unit of the test is a batch. The shards play their slices with nothing
watching, and the summary reads all of their games at once: `match-estimate`
adds their pairs to the pairs the earlier batches of the same test played and
works out the log likelihood ratio over all of them, under fastchess's logistic
model and bounds. mache's readme says why fastchess is not asked to run the
test in ci, and why looking only between batches keeps the error rates.

- `elo0` and `elo1` are the hypotheses. The defaults, `[0, 10]`, ask "is this
  worth ten elo, or nothing". Bounds closer together resolve smaller
  differences and cost more games.
- `games` is the size of one batch rather than a cap. The default, five hundred
  across five shards at 10+0.1, is about half an hour of wall clock.
- `batches` is how many batches one run may chain, one to four. Each is played
  only where the one before settled nothing, so a test that settles early costs
  one batch. It needs `sprt`, and a run without it is refused.
- `prior_pairs` is the pairs the earlier batches played, by what the candidate
  scored in them, and the opening to go on from, as the last summary printed
  them. Left empty the run opens the test.

A batch that settles the question says `passed` (stronger by about `elo1` or
more) or `failed` (not) beside its estimate. One that does not says
`inconclusive` and prints what the next batch takes as `prior_pairs`: five
counts and the opening after the last one played, as `4,18,72,38,18@20168`.
Each batch starts at that opening, so no two play the same one. Past four
batches, run the workflow again with the same `elo0`, `elo1`, candidate and
baseline, and `prior_pairs` set to all of that. The counts without the opening
are still taken, but the run then starts where its own seed says, which can be
among openings the test has already played.

A change well outside the bounds settles in a batch or two. One at either bound,
or between them, takes several thousand games.

The estimate a batch reports is its own, but the `Elo:` trailer it prints is
the whole test: its figure, interval and game count are read from the pairs the
verdict rests on. A test is carried forward as its pair counts and not as its
ratio, because the ratio is a generalized one fitted to the pairs it is read
against, so ratios added batch by batch are a different statistic; simulated
over `[0, 10]`, eight batches of five hundred reached a different verdict the
two ways in about one test in twenty.

The same test runs locally by adding `-sprt elo0=0 elo1=10 alpha=0.05
beta=0.05 model=logistic` to the fastchess command above, with `-rounds` raised
to serve as a cap. There fastchess sees every game in order and can stop itself.

## Placing the engine on the ccrl scale

A match against the previous version says which of the two is better, not
where either sits. For a number that means something next to other engines,
the opponents have to be engines that already have a rating.

The **Calibrate** workflow plays a gauntlet against engines ranked on the
[ccrl](https://computerchess.org.uk/) blitz or 40/15 list, holds each opponent
at its published rating and fits the one unknown number, ours:

```
pip install mache
rating-estimate gauntlet.pgn arche stash-v21.0:2713,zahak-6.2:2825
```

There each opponent is named as the pgn names it, `<engine>-<pin>`, with the
rating after a colon, which is not the `ladder` input's spelling (below).
Locally the gauntlet is the fastchess command above with more `-engine`
arguments and `-tournament gauntlet`.

On a runner each rung is a job, playing its own slice of the book at the same
time as the others. A rung keeps its games, its result block, the fastchess
config and a manifest as `calibrate-<run id>-<attempt>-<engine>-<pin>`, and a
final job fits the rating to all of them and counts how they ended. The games
are the expensive part and the fit is cheap, so a ladder corrected afterwards
can be refitted from the artifacts. The attempt is in the name because an
artifact cannot be uploaded twice under one name. Rerun all of the jobs rather
than the failed ones alone, since the fit reads only its own attempt's
artifacts.

### Choosing the opponents

A run is against one ccrl list, chosen by the `list` input. Each list has a
block in `scripts/ladders.sh` holding its ladder, time control, games a rung
and the wall clock cap on a rung. The `ladder`, `time_control` and `games`
inputs have no defaults, and one left empty takes the list's value, so a list
cannot be played with another list's ladder unless it is typed in.
`scripts/tests/test_ladders.py` fails if one of those inputs gains a default or
the release passes one itself.

A rung is an engine, a pin of it and the rating it holds on the chosen list:
`stash:v17.0:2297,goldfish:v2.1.1:2252`. The engine is a name from the table in
`scripts/opponent.sh`, which says where each is cloned from, how it is built
and what its binary is called. A rung naming an unknown engine, not of those
three fields, or with a pin holding anything but letters, digits, dots, dashes
and underscores, stops the run before a match is played. The pin is a tag or a
whole commit sha: forty hex digits are fetched as they are and anything else as
`refs/tags/<pin>`, so `bbc:master:2018` is refused by the fetch, since a branch
would move under a rating that belongs to a release. A tag can still be moved
by whoever owns the repository, and nothing here would see that.

Adding an opponent is adding a block to that table and naming it in a ladder
with its rating. The block is proved by building and playing it. The rating
cannot be: it has to be read off the ccrl list for the exact version the pin
names, since a rating paired with a later build is wrong in a way nothing
downstream catches.

The rungs worth playing are the ones close enough to trade games with: a
pairing that ends 25-0 puts no upper bound on the winner. A ladder lives in
`scripts/ladders.sh` so it can be moved up as the engine improves without
touching either workflow.

The blitz ladder has eight rungs of eight lineages, four below 3280 and four
above. It was moved up in December 2026, ahead of the release after v0.4.12.
The first build with a net (`fdb031a`, since replaced) placed at 3314 ±35 (95%)
over 400 games on the previous panel of 2825 to 3152 (run 51719940858), above
every rung, scoring 97% to 64%.
The rungs disagreed by more than chance allows, implying anything from 3240 to
3536, so the ladder is centred a little under the figure. Zahak 6.2, Weiss 1.0,
Stash 25.0, Inanis 1.5.0 and 1.6.0 and Topple 0.8.1 came off, and Black Marlin
4.0, Combusken 2.0.0, Weiss 2.0, Xiphos 0.6, Ethereal 12.00 and akimbo 0.7.0
went on. At 3280 the expected score runs from about 69% against the bottom
rung to about 25% against the top.

| rung | ccrl blitz | |
| --- | --- | --- |
| texel:1.08 | 3140 ±16 | Texel 1.08 64-bit |
| stash:v30.0 | 3153 ±16 | Stash 30.0 64-bit |
| blackmarlin:4.0 | 3198 ±17 | Black Marlin 4.0 64-bit |
| combusken:v2.0.0 | 3272 ±8 | Combusken 2.0.0 64-bit |
| weiss:v2.0 | 3319 ±7 | Weiss 2.0 64-bit |
| xiphos:v0.6 | 3355 ±7 | Xiphos 0.6 64-bit |
| ethereal:V12.00 | 3391 ±16 | Ethereal 12.00 64-bit |
| akimbo:v0.7.0 | 3471 ±13 | akimbo 0.7.0 64-bit |

The ladder started as Stash alone, and a ladder of one lineage measures partly
how this engine does against that lineage: a shared blind spot, or an opening a
family handles the same way, moves the number without the strength having
changed. The rungs of that first panel disagreed by about ninety elo more than
their game counts explained, and the scatter did not shrink as games were
added, so it is an offset per opponent rather than noise. More lineages dilute
it.

The figures are from the complete ccrl blitz list of 22 December 2026 (Bayeselo
over 2,253,297 games at a control equivalent to 2'+1"). The name beside each is
the version the list rates, which is what its pin points at; the engines do not
all spell their tags the way the list names their releases, so both are given.
The list rates some versions again on 4 or 8 cpus. Those entries are higher and
carry the count in the name, and a rung takes the one without it, since it
plays on one thread. A list is recomputed as games arrive, so a figure here can
drift from the published one, and the date says how old these are.

Every rung was cloned at its pin, built and played against this engine before
it was named. Blunder 8.5.5, Inanis 1.1.0, Zahak 6.2 and Weiss 0.10 were proved
by Calibrate run 35347904642 on 18 September 2026 (twenty games each at 20+0.2
against `b0c353d`), and Weiss 1.0 and Stash 25.0 by run 36119521634 on 25
September 2026 (twenty games each against the v0.4.6 tag, 2816 ±94 over the
forty, all ending normally). Inanis 1.4.0 and Stash 27.0 were proved by runs
36241955584 and 36242568862 on 26 September 2026 (twenty games each against the
v0.4.6 tag: 27.5% and 12.5%, implying 2788 ±128 and 2710 ±187, all ending
normally). Inanis 1.5.0 and 1.6.0, Topple 0.8.1, Texel 1.08 and Stash 30.0 were
proved by run 38030053955 on 10 October 2026 (twenty games each at 20+0.2
against the v0.4.9 tag: 22.5%, 50%, 37.5%, 40% and 25%, implying 2779 to 3070,
2972 ±62 over the hundred). Black Marlin 4.0, Weiss 2.0, Ethereal 12.00 and
akimbo 0.7.0 were proved by run 51775931671 on 25 December 2026, with Texel
1.08 and Stash 30.0 beside them (twenty games each at 20+0.2 against `3e0159f`,
3211 ±48 over the 120), and Combusken 2.0.0 and Xiphos 0.6 by run 51776988410
the same day (50% and 30%, implying 3272 and 3208), all ending normally. The
benches of Ethereal and akimbo count the nodes that the commits at their tags
give. Inanis, Tantabus and Black Marlin print principal variations that run
past a threefold repetition, so their logs fill with fastchess warnings about
moves nobody played. Black Marlin also writes castling there as the king taking
its rook, which fastchess calls illegal, though the move it plays is written
the usual way. Every rung takes the 256MB both sides are asked for. fastchess
will not send a size an engine declares it cannot take, and such an engine
plays on its own default instead; BBC, which still has a block, declares a
maximum of 128MB. The refusal is in the rung's result block, which is why the
manifest calls the figure `hash_mb_asked`.

Rungs were dropped as the engine passed them, because more games against a
rung far below it narrow nothing (BadChessEngine 0.4.4 at 1926 took 11.7% of
sixty games), and each move of the ladder keeps it centred on where the next
release is expected. The blocks of every dropped rung stay in
`scripts/opponent.sh`, so a ladder can name them again: BadChessEngine 0.4.4,
Stash 13, 15.3, 17.0, 19.0, 20.0.1, 21.0, 21.2, 25.0 and 27.0, BBC 1.1, Zagreus
5.0, Goldfish 2.1.1, SoFCheck 0.9 beta, Tantabus 2.0.0, Weiss 0.9, 0.10 and
1.0, Blunder 8.5.5, Inanis 1.1.0, 1.4.0, 1.5.0 and 1.6.0, Zahak 6.2 and Topple
0.8.1. Cinnamon 2.4 (2326) and FoxSEE 8.2 (2471) have blocks,
were built at their pins and played twenty games, and are on no ladder; Cinnamon prints an illegal move at the end of a principal
variation. Halogen 8 does not compile under a current g++ and Zahak 5.0 crashes
in its hash under a current Go, so neither has a block. Zahak 7.1 (2972) builds
from the Zahak block but is an NNUE engine whose network the block does not
fetch, and it stops at startup on an empty one, so it is on no ladder.
Stash 31.0 (3207) builds, but the source at its tag still calls itself v30.15,
so the pin may not be the build the list rates. Stash 32.0 (3239) does not
build under a current gcc, which turns a warning the link time optimiser
raises into an error. Texel 1.07 (3129) has no build files at its tag, and
1.08 is the first release with a cmake file.

The Stash releases a ladder can pick from, with whether ccrl ranked the version
itself or the figure is a community estimate from the games around it. From
v13 up they were read off the 5 September list, which does not have v22 to v24:

| tag | ccrl blitz | |
| --- | --- | --- |
| v9 | 1275 | ranked |
| v10 | 1620 | estimated |
| v11 | 1690 | ranked |
| v12 | 1881 | ranked |
| v13 | 1966 | ranked |
| v14 | 2057 | ranked |
| v15.3 | 2173 | ranked |
| v17.0 | 2297 | ranked |
| v19.0 | 2473 | ranked |
| v20.0.1 | 2511 | ranked |
| v21.0 | 2713 | ranked |
| v25.0 | 2932 | ranked |
| v27.0 | 3048 | ranked |
| v28.0 | 3082 | ranked |
| v29.0 | 3127 | ranked |
| v30.0 | 3152 | ranked |

### Reading the result

The margin printed with the figure is a 95% interval on how much a score of
that size wobbles, and it describes the games and nothing else. It is the same
interval the match estimate prints under the same symbol. Every margin printed
before 12 September 2026 was one standard error instead, about half as wide:
that covers the by-hand 2332 the first panel was built around and the release
notes up to 0.4.2, which are left as published.

Whether one rating describes the results at all is asked separately. Each
pairing's score is compared with the one the fit expects of it, and when they
disagree by more than chance allows the run says so and the margin should be
read as an understatement. It is a test rather than a second margin, because
reporting the larger of the two inflated the margin by about a fifth and cried
wolf on around two runs in five of ordinary data.

Neither covers the larger error. The opponents earned their ratings at 2m+1s on
other hardware, and this plays at twenty seconds on a shared runner, so the
placement carries a systematic error worth something like a hundred points,
which more games do not shrink. The ladder's ratings are also taken as exact:
a rung whose rating is a community estimate (v10 above) hands its error
straight to the answer. Every rung in `scripts/ladders.sh` is ranked, so that is
a risk only a ladder typed in by hand takes.

The time control is a compromise. Ten seconds leaves so little headroom that a
runner hiccup becomes a loss on time, and one forfeit in fifty games is worth
about fifteen elo of noise. Two minutes would match the list and takes most of
a day. At 20+0.2 a runner plays about one and seven tenths games a minute, so
fifty games take about half an hour a rung, four hours of runner over the eight
and about half an hour of wall clock since the rungs play at once. Games run a
little under two hundred plies, so most of a game's clock is increment, and
raising the base alone buys less thinking than it looks; both are doubled
together.

### The 40/15 gauntlet

A release plays the gauntlet a second time against the ccrl 40/15 list (forty
moves in fifteen minutes). It is the same workflow called with `list: 40/15`
and nothing else of the match, so everything it plays comes from that list's
block in `scripts/ladders.sh`. The block also names the artifact prefix
`calibrate-ccrl-40-15`, which keeps the two gauntlets of one release run from
reading each other's games. The workflow passes the list to mache as the scale,
so the line says "on the ccrl 40/15 scale".

It plays at 40/150, one sixth of 40/15 (as 20+0.2 is roughly a sixth of 2+1).
The clock allows about twelve minutes a game, so sixteen games a rung two at a
time take at most about an hour and a half, an estimate rather than a
measurement; a rung is capped at four hours. Ninety-six games over six rungs
settle about sixty elo either side, a rough second placement at a slower
control, with the same hundred points of systematic error.

The ladder brackets 3250, from 3129 to 3387, three rungs either side, read
off the complete 40/15 list of 24 December 2026 (Bayeselo over 2,521,369
games). It moved up with the blitz panel: Weiss 1.0, Inanis 1.4.0 and 1.5.0,
Topple 0.8.1 and Texel 1.08 came off, and Black Marlin 4.0, Combusken 2.0.0,
Xiphos 0.6, Ethereal 12.00 and akimbo 0.7.0 went on. It sits a little under the
blitz one because this list rates the same versions lower. At 3250 the expected
score runs from about 67% against the bottom rung to about 31% against the top.
The five new rungs played two games each at a repeating 40/15 seconds, locally
against v0.4.12, and none lost on time.

| rung | ccrl 40/15 | ccrl blitz | |
| --- | --- | --- | --- |
| stash:v30.0 | 3129 ±19 | 3153 | Stash 30.0 64-bit |
| blackmarlin:4.0 | 3172 ±16 | 3198 | Black Marlin 4.0 64-bit |
| combusken:v2.0.0 | 3248 ±10 | 3272 | Combusken 2.0.0 64-bit |
| xiphos:v0.6 | 3301 ±6 | 3355 | Xiphos 0.6 64-bit |
| ethereal:V12.00 | 3317 ±12 | 3391 | Ethereal 12.00 64-bit |
| akimbo:v0.7.0 | 3387 ±14 | 3471 | akimbo 0.7.0 64-bit |

All six are on the blitz panel. The 40/15 list rates the lower three about
twenty five points under their blitz figures and the upper three fifty to
eighty five under. The other two blitz rungs are on this list as well, Texel
1.08 at 3114 and Weiss 2.0 at 3262, and are left off because Stash 30.0 and
Combusken 2.0.0 already stand within fifteen points of them.

Other rungs the 40/15 list rates and a block here can build: Weiss 1.0 at 2846,
Inanis 1.4.0 at 2920, Inanis 1.5.0 at 2993, Stash 27.0 at 3021, Topple 0.8.1 at
3031, Inanis 1.6.0 at 3047 and Stash 29.0 at 3101. Tantabus 2.0.0, Weiss 0.9,
Stash 18.0, SoFCheck 0.9 beta and FoxSEE 8.2 sat below 2700 on the list of 23
September.

## Cutting a release

Releases are driven by [cargo-release](https://github.com/crate-ci/cargo-release)
with the changelog generated by [git-cliff](https://github.com/orhun/git-cliff)
from the conventional commit messages. The workspace shares one version,
declared in `[workspace.package]` in the root `Cargo.toml`.

### From the actions tab

Run the **Prepare release** workflow from `master` and pick how much to bump the
version by. It runs the tests, bumps the version, writes the changelog and opens
a pull request with the result. `rc` gives a release candidate: `0.3.7` becomes
`0.3.8-rc.1`.

Merging that pull request tags the release and starts the build. Closing it
without merging calls the release off; nothing is tagged or published until it
lands. GitHub requires a maintainer to approve the first workflow run on a pull
request opened by a workflow, so its checks may need the **Approve and run**
button.

A candidate gets a changelog section like any other release, because the github
release is created from the section matching the tag. The section is a preview:
it covers everything since the last full release, so the next one written
replaces it, and a release at the end of a run of candidates ends up with the
changelog it would have had without them.

Two constraints shape this. `master` only takes changes through a pull request,
so the release commit goes through one. And a tag pushed by a workflow does not
set off another workflow (`workflow_dispatch` is the documented exception), so
the tag workflow starts the release workflow explicitly. **Tag release**
decides whether to tag by comparing the version in `Cargo.toml` with the
existing tags rather than by reading the commit message, which depends on how
the pull request was merged.

The release workflow can also be run from the actions tab against an existing
tag, if a release needs redoing.

### By hand

The same thing locally, if something has gone wrong or a release needs to be
inspected before it goes anywhere:

```
cargo install cargo-release git-cliff
```

From an up to date `master`:

```
cargo release patch        # or minor / major, prints what it would do
cargo release patch --execute
```

The first is a dry run, but it still runs the pre release hook, so it leaves a
new section prepended to `CHANGELOG.md` to revert if the release is not going
ahead. `release.toml` sets `push = false`, so nothing leaves the machine until:

```
git push
git push origin vX.Y.Z
```

Pushing the tag triggers the release workflow, which runs the tests, creates
the github release from the changelog, and builds and uploads binaries for
linux, macos and windows, the x86-64 ones at three cpu levels. It then calls
the workflows that add to the release: **Docker** publishes the lichess-bot
image and quotes it in the notes with its digest, **Strength** plays the match,
and **Calibrate** plays the gauntlet against the blitz list and then the 40/15
list. They edit the notes by reading and writing them back, so they share a
concurrency group and take turns.

The archives and the image are attested as well as checksummed: the workflows
ask github to sign a statement that these bytes came out of that run at that
tag. `gh attestation verify <file> --repo aywrite/arche` checks one; the readme
has it for a binary and [LICHESS.md](LICHESS.md) for the image.
