# Instruments

These measurements ask what the engine gave up rather than how large a tree it
walked. `residuals`, `cutoffs`, `reductions`, `effort` and `forced` are
arguments of their own and measure the search, as does the bench's `audit`
word. `quiet` measures nothing: it says which positions the net can be trained
on.

[DEVELOPMENT.md](DEVELOPMENT.md) has the bench itself and everything else a
change needs before it is committed. Nothing in this file is needed for that.

`residuals` and `reductions` label what they sample by asking the reference,
`SearchConfig::reference()`, which is alpha-beta with every shortcut off, and
`quiet` uses the reference's quiescence. DEVELOPMENT.md says where the default
parts company with it.

Every setting below is optional and takes its default when the line leaves it
out. A setting named with nothing after it is refused by name, as `effort 4
cap` is refused with `cap: no value`, and so is one named twice: a run takes
minutes, and one started at a default nobody typed answers a question that was
not asked.

All of these print to standard output; redirect it to keep a run. The five
arguments and `quiet` print a row per sample, whitespace separated with the fen
last so a row parses left to right, under a header that states what the run
used, so it can be rerun from what it printed.

## What the shortcuts cost in accuracy

The bench says how much of the tree a shortcut removes. It cannot say how often
the shortcut was wrong to remove it, and that is what `arche residuals`
answers:

```
target/release/arche residuals [depth] [every <n>] [cap <n>] [epd <file>] [taint refuse|trust|skip|rule50]
```

It searches the bench's suite, or the one `epd` names, samples the nodes
reverse futility and the null move pass answered, and then asks the reference
what each of those positions is really worth. Those are the two shortcuts that
answer a whole node, which is what leaves the reference something to be asked.
The quiescence skips pass over a move rather than answering a node, and what
the late move reduction and pruning write off is the reduction ledger's
question further down.

The run is read for the crossing. A shortcut returns a lower bound and claims
it clears beta, so a claim well above what the position is worth is still a
sound fail high as long as the reference agrees the node fails high. What is
unsound is a reference answer below the beta that was cleared. The crossing is
`reference < beta`, strictly, since an answer equal to beta is a fail high the
shortcut was entitled to. The residual beside it, the reference's answer less
the claim, says how large the errors run.

The second label is the overstatement, `claimed > reference`, strictly: the
value handed up was more than the position is worth. A shortcut can clear beta
rightly and still overstate, and the cost then falls on the parent: the child's
claim never raises the parent's alpha, but it becomes the parent's fail-soft
best when no move does better, and the ceiling the parent stores is then too
low. The two labels are counted independently.

Each row is `kind depth window halfmove beta eval_beta claimed reference delta
crossed overstated fen`. The window is `zw` or `open`, read from alpha and beta
at the node (the pv, cut and all classification needs the node's outcome, which
a sample taken at a cutoff cannot know). Both shortcuts are refused at an open
window, so every row reads `zw`; the column stays so that a change to the
exemption shows in it. The halfmove column is the fifty move counter, pulled
out of the fen so rows filter on it without parsing one.

One kind is not a shortcut. A `shadow_futility` row is a reverse futility
candidate: a node where every gate but the margin test passed and the
evaluation stood at or above beta, recorded whether or not the test fired. The
fired rows alone cannot price a tighter margin, because every one of them stood
a whole margin above beta. A shadow row claims the same `eval - 100 * depth`
the live kind does, so on a candidate the margin declined the claim sits below
beta, and the crossing says whether a margin firing there would have been
wrong. A node answered from the table never reaches the margin test, so the
population is conditioned on a table miss, for the shadow as for the live kind.

The run ends with a line for each kind at each depth: the count, the crossings
and their rate, the overstatements, the mate references, then the minimum,
median, ninetieth, ninety-ninth and maximum of the deltas. It is not pooled
over depths, because the margin a shortcut risks grows with the depth left and
the depths are reached in wildly different numbers, so a pooled rate is the
shallowest depth's.

A mate reference is counted in the `mates` column and left out of the
percentiles: its delta is not a number of pawns, and the replay counts mate
distance from its own root. The labels still hold, since a mate score is above
or below every eval, which is all comparing it with beta or the claim asks.

The rate is a hash and not a counter. A node is sampled when
`position_key ^ salt(kind) ^ depth * odd` falls in the first `1/n` of the
range, so `every 200` takes about one node in two hundred, and takes the same
nodes whatever order the search reached them in. A counter would pick nodes by
when they were visited, and a change to the tree would then move the
membership in ways that read as a shift in the distribution. Two runs of the
same command print the same rows. Rows from before hash sampling landed sample
different nodes and are not a baseline for rows from after it.

The header states `events`, every node the shortcuts answered, beside
`records`, the ones kept. A crossing rate cannot be read without that
denominator: a zero over four hundred records is not a zero over four hundred
thousand events. Raise the rate, or say from the events how small a rate the
run could have seen.

The buffer holds ten thousand samples unless `cap <n>` asks for another, and
the header says when it had to drop some. Past the cap it keeps the smallest
keys rather than the first arrivals, which is a uniform draw from the whole run
and the same draw in any order. That holds for the set of keys and not for
what sits behind a repeated one: a deepening search revisits a position at a
depth, so keys tie, and which member of a tied group survives the cap depends
on the order. The kinds share the buffer, so past the cap each keeps a share in
proportion to its volume, and the shadow kind's is the largest; a run that
wants the live kinds whole raises the cap. The events count counts offers, so a
fired reverse futility node counts twice, once live and once shadow.

`epd <file>` searches a suite of its own instead of the bench's, in the format
`bench.epd` is written in, and the header names it. That is what lets a
threshold be chosen on one set of positions and read back on another: a margin
fitted on the bench's eighteen and reported as an improvement to the bench is
circular. `arche-core/tactics.epd` and `arche-core/strategy.epd` are positions
the bench does not hold. A file that will not open, holds no position, or holds
one the board will not take is refused. The reduction ledger, `effort` and
`quiet` take the same word on the same terms.

The replay waits until the suite is finished and runs on an engine and a table
of its own, cleared before every sample, because a reference search inside the
measured one would store entries in the table the measured search reads.

The fen carries the fifty move counter and not the path, so the replay cannot
see a repetition that needs moves made before the node: the reference value is
the answer to the position as a diagram, and a residual from deep in a shuffle
is read with care. The taint policy differs between the phases too: the
recording runs whatever it was given, `rule50` by default, while the reference
refuses every tainted cutoff, so a crossing on a row with a high halfmove count
can be the two policies disagreeing about a draw.

The command is an argument and not a uci command: nothing about a live session
wants it, and it takes minutes at the depths worth running it at.

## Which move cuts a node off

The bench says how much of the tree the move ordering saves. It cannot say
which moves are doing the saving, and that is what `arche cutoffs` records:

```
target/release/arche cutoffs [depth] [every <n>] [cap <n>]
```

It searches the bench's suite under the default configuration and samples the
full width nodes as they answer: one event per node, at the cutoff or at the
loop running out. Both outcomes are recorded at the same rate on purpose. A
cutoff censors every move ordered after it, which is what biases a raw history
count, and a stream of cut nodes alone would reproduce that censoring.
Quiescence and the root are out of scope: quiescence cuts on capture order, and
the root searches every move.

Each row is `depth window check outcome generated searched index class history
history_max scored tt eval_beta cost reduced fen`. A `cut` row names the cutting
move's place among the searched moves (`index`, 0 for a table move searched
first), its `class` (`table`, `capture`, `promotion`, `killer` or `quiet`,
material first, so a capture that is also a killer is a capture), the butterfly
history's score for it (`history`, quiet moves only and signed, since a move
tried more often than it cuts sits under zero; the continuation entry the
order adds is not in it), and whether its answer came through the reduced
scout (`reduced`). A `held` row prints `-` in those four columns.

`generated` and `searched` are what the list held and what the loop made; the
censored count is the reader's subtraction, and a node its table move cut
before anything was generated says `generated 0`. A node searched without one
of its moves (the singular test's search) takes that move out of its list
first, so `generated` counts one fewer there and `history_max` is over the
moves that are left. `history_max` is the largest
butterfly score among the generated quiets, clamped at zero, which is what
`history` is read against; it is 0 when every one of them is marked down.
`scored` says whether the staged ordering ever scored the quiet band at this
node. `tt` is what the probe gave: `miss`, `move`, or `score_only` for a hit
whose move was not playable here. `eval_beta` is the static evaluation less
beta, computed at record time for kept events alone, so the measured search
never evaluates a node it would not have. `cost` is the nodes spent under the
node.

The sampling is the residuals mechanism with a salt of its own, and the header
states `events` beside `records` for the same reason. Every full width node the
move loop answers is an event, so the stream is far denser than the shortcut
sampler's and the deepest nodes are the rarest in it; a run that wants them
lowers `every` or raises `cap`.

The run ends with a line per depth: the records, the cut rate, the share of
cuts at index 0, at 1 to 3 and past 3, the mean moves searched at cut and at
held nodes, the class shares, and the share of cut nodes whose quiet band was
never scored. The rows are the product; the summary is a sanity read.

Recording changes nothing: an armed engine's node counts equal a disarmed one's
position by position, which `recording_leaves_the_measured_search_where_it_was`
in `arche-core/src/census.rs` asserts. The residuals, reductions and effort
recorders carry a test of the same name.

## What trusting a reduced scout costs

The census says which moves cut. It cannot say what the late move reduction
buried, and that is what `arche reductions` measures:

```
target/release/arche reductions [depth] [every <n>] [cap <n>] [epd <file>]
```

It searches the suite under the default configuration and samples the reduced
scouts as they answer. A scout that fails low is trusted, and its move is never
searched at the node's depth. A scout that fails high has earned the full
depth, so its cost is the wasted scout rather than a wrong answer, and it is
never replayed; the fail highs stay in the stream at the same rate because they
are the denominator a reduction policy is read against.

A fail low is labelled by a replay under the reference, on the residuals
replay's terms. The fen on a row is the position the reduced move left, so its
side to move is the side the move was played against. The replay searches it to
the node's depth less one (the depth the move was denied) over the full window,
and negates the answer to the reducing node's side. Strictly above the alpha
the scout was read against is `harmful`: the full search would have raised
alpha on a move the scout wrote off. Anything else is `harmless`.

Each row is `depth window index searched generated history history_max killer
tt eval_beta alpha_gap alpha scout cost reference label reduction fen`. `depth`
is the reducing node's, its check extension and its internal iterative
reduction included. `index`, `searched`,
`generated`, `history`, `history_max` and `tt` are the census's columns, read
at the decision; `history_max` is read once, at the first move of the node the
ledger records, and held. `killer` says whether the move stood in a
killer slot. `eval_beta` and `alpha_gap` are the node's static evaluation
against its two bounds, computed at record time for kept events alone. `alpha`
is the bound the scout was asked about, `scout` is `low`, `high` or `skipped`,
and `cost` is the nodes the scout spent. A fail high prints `-` in the
`reference` and `label` columns.

`skipped` is the pruning rules'. A move at depth four and up whose node's
evaluation stands the skip's margin under beta (outside a window on a mate
score), and a quiet at depth one to three that either shallow rule drops, are
not scouted unless every move the node has searched is answered by a mate, so a
sampled skip is recorded where the loop passes it over, with a cost and a
reduction of zero, and replayed as a fail low would be. Its `searched` count
stands one past the index, as a scouted row's does, because that was the
attention model's feature when the skip read one (ledgers printed before 25
September 2026 have the index there instead). The recorder makes and unmakes the
skipped move around the record, and a move that turns out illegal is not
recorded, because the skip denied it nothing.

A skipped row at depth one to three is a shallow rule's and one at four or more
is the margin's, since the margin decides from four and both shallow rules stop
at three. The ledger does not say which shallow rule took a row, and the two
overlap on the same moves, so an ablation (`effort`) is what separates them.

A depth one row is labelled against a deeper search than the skip denied.
`Event::replay_depth` in `arche-core/src/reduction.rs` floors `depth - 1` at
one, because `residual::reference_answer` has no depth zero form, so quiescence
is not an answer it can give. Rows at depths two and three are labelled against
the search actually denied. So read the three shallow rates one at a time and
do not pool them. Which way the extra ply biases the depth one rate has not
been measured.

The sampling is the census's. Only a late quiet at a node deep enough to reduce
offers a scout (a reduced losing capture is not recorded, and neither is a scout
in a window on a mate score, which the replay could not label since it counts
mate distance from its own root), so the stream is sparser than the census's,
and every fail low kept costs a reference search in the replay. A threshold
chosen off these rows wants reading back on rows it was not chosen on, from
other games.

The run ends with a line per depth: the scouts (skipped rows are counted apart,
so the fail low share keeps its denominator), the skipped count, the fail low
share, the replayed count, the harmful count and rate, and the harmful rate
split by index band (4 to 7, 8 to 15, 16 and past) and by history fraction
(zero, under a tenth, under half, half and up, then a fifth cell for a move the
table has marked down, printed last so older lines read the same in their first
four). A cell under thirty replayed rows prints its counts instead of a rate,
and the line's own rate prints `-`: a percentage over a handful of rows reads
as a finding and is noise.

## What a rule frees, and where the freed effort goes

The three above each describe one tree. A saving is a difference between two,
so none of their rows can carry one, and that is what `arche effort` does:

```
target/release/arche effort [depth] [every <n>] [cap <n>] [epd <file>] [off <switch>[,<switch>]] [budget <n>]
```

It searches the suite twice, once under `SearchConfig::default()` (the
candidate, `on`) and once with the switches `off` names turned off (the
baseline), and joins the two runs by the node. The join works because the
sampling key is a function of the node and nothing about the run: both sides
record under one lane, so a key one side holds and the other does not is a
fact about the trees rather than the buffers.

`off` names a switch from `SearchConfig::SWITCHES` in `engine.rs`, and a run
naming anything else is refused and told what a switch may be. The table and
the fields are written from one list, so a new switch is in it already.
`taint` is not among them: it is a policy with four values, and `residuals` takes it.

`off` may name two switches joined by a comma, `off
late_move_count,quiet_futility`, and the baseline then has both off. Read
against the two singles and the null, a pair says whether two rules' savings
multiply, as rules on unrelated parts of the tree would, or whether the pair
frees more or less than that. A keyword given twice is refused, so a pair is
one word; the same switch twice and a third switch are refused too. Where one
switch of a pair is only ever asked under the other (`adaptive_null_move` under
`null_move`; `queen_delta_margin` under `delta_margin`; `deep_reductions`,
`late_move_pruning`, `losing_capture_reductions`, `improving_reductions`,
`mate_window_reductions` and `reduction_table` under `late_move_reductions`),
the pair searches as many nodes as the outer single, position by position,
which a test holds.

**`off` absent means both sides are the default**, which the header says as
`off none`. That run is the null, and it is the one to take first (see the end
of this section).

Each joined key is one of three outcomes. `both` is a node in both trees, so
the difference in what sat under it is effort the rule moved. `only_off` is a
node only the baseline reached, so what sat under it is effort the rule removed
outright. `only_on` is a node only the candidate reached, so what sits under it
is effort the rule created, which is the population nothing else here reads.

Each row is `depth outcome visits_on visits_off cuts_on cuts_off cost_on
cost_off delta fen`. `visits` is how many times that side's move loop answered
this position at this depth over the whole deepening; a rule that changes how
often a node is re-reached changes it, and that change is itself reallocation.
`cuts` is how many of those visits ended in a cutoff. `cost` is the nodes spent
under the node over that side's visits, quiescence included. `delta` is
`cost_on - cost_off`. No column prints `-`: the absent side of an `only_` row
spent nothing, and a 0 lets the column be summed. The fen is the candidate's
where it has one, and the key covers neither the fifty move counter nor the move
number, so the two sides at one key can carry different ones. The events are
offered where the census offers them, so quiescence and the root are out of
scope here too.

The depth in the key is the one the node was searched to. A node internal
iterative reduction took a ply off on one side alone is therefore two rows,
an `only_off` at one depth and an `only_on` a ply lower, and no effort need
have moved between them. With `off internal_iterative_reductions` that is most
of the `only_` rows from depth four up, so read that run by its position lines
and totals. Any other switch can show a few, since which nodes are reduced
depends on what each side's table holds.

The run ends with a line per depth and a line per position. **The depth line's
`nodes on` and `nodes off` are exact and not sampled**: every offered event is
counted on each side, so they read the same at any `every`, and the sampled rows
are for attribution. The cost columns on that line do not add down the depths,
because a depth three node's cost holds its depth one descendants'; the node
columns do. The position line is exact too, and its node counts are each side's
whole search, quiescence included, so at the bench's depth and configuration
the candidate's equals the bench position by position; that line is where a
switch's whole tree delta is read. The per depth tallies count full width nodes
alone, about a fifth of the whole at the bench's depth, so they are checked
against each other and never against the bench.

`budget <n>` holds both sides to a node count as well as to the depth, and
they stop at whichever comes first. A side the budget binds spends exactly it
(except that depth one gets twenty thousand nodes whatever the budget), so the
speed channel is held out and the position line reports the depth each
side finished (`reached`) and the move each chose (`best`). An iteration the
budget cut short still answers with a move that beat its alpha, so `best` is
what that side would play while its score is a floor rather than a value. That
is an offline reading of what a node budget buys, at the cost of two searches
rather than a match. A depth one the budget stops inside its first move answers
with that move and its static evaluation, and `reached` is then zero.

Two guards sit on the join. **The trim**: a reservoir keeps the smallest keys
it is offered, so if one side overflows and the other does not, a key kept on
one and dropped on the other would read as `only_on` or `only_off` and the
buffer would manufacture the finding. After both runs the smaller of the two
sides' retained bounds is taken and every row at or above it is dropped from
both, which the header states as `bound` and `trimmed`; a run where neither side
overflowed says `trimmed 0`. **The collision guard**: two positions can agree on
a 64 bit key, and a key whose visits disagree about the node is counted as
`collisions` and dropped.

What it cannot see: a change that moves no node reads as `both` with a zero
delta everywhere, and is priced by instructions and the clock instead. A rule
with no switch has to be given one first. A rule that moves effort inside
quiescence moves the cost columns without rows of its own. And a node count is
not a time: the quiet futility margin was 0.50% of the bench by count at
`b9325ae` and less than that by work.

**Take the null run first.** `effort 9` with no `off` searches the same
configuration twice, so every row must read `both` with a `delta` of 0, and the
two sides' node counts must be equal at every depth. Anything else is the
instrument and not the tree, and no reading is worth quoting until that run is
clean.

`effort.rs` holds its recording to the census's test, and
`recording_changes_nothing_under_the_baseline_configuration_either` asks the
same of a side with switches off, since this is the one instrument that
searches under a configuration its caller chose. There is no pinned count for
a configuration with a switch off, and there should not be one, since it would
need rewriting whenever the search gained a rule.

## What one decision cost the root

The ledger and the residuals label a decision at its own node. Whether being
wrong there cost the root anything is another question, and most such errors
cost nothing: a re-search recovers them, or the root's move survives them.
`arche forced` asks it:

```
target/release/arche forced [depth] [every <n>] [cap <n>] [epd <file>] [kinds <kind>[,<kind>]] [from <depth>]
```

It searches each root of the suite under the default, sampling the shortcut
decisions taken, and then searches the root again once for each sampled
decision with that one decision inverted. Four kinds can be inverted:

| kind | taken | inverted |
| --- | --- | --- |
| `reverse_futility` | the margin answered the node | the node does not answer from the margin, and the null move then gets its turn |
| `null_move` | the pass cleared beta | the node goes on to its moves |
| `skip` | a late quiet was passed over, by the margin at depth four and up or by a shallow rule below | the move is searched unreduced |
| `trusted_scout` | a reduced scout of a late quiet came back at or below alpha (a losing capture's scout is not offered) | the move goes on to the probe and the proof, as if the scout had failed high |

`kinds` narrows the sampling to the kinds named, and `from` to decisions at
that depth and deeper. Shallow decisions are most of them, so a run after
the margin's decisions asks for `from 4`.

A decision is addressed by its kind, a position key and the deciding node's
depth. A node decision is keyed by the node's position; a move decision by
the position the move leaves, as the ledger keys its rows. Two parents that
reach one child at one depth therefore share an address, and a forced run
inverts both. The inversion applies wherever the search meets the address:
every visit, in every iteration of the deepening and every aspiration
re-search, so a row is that decision forced wherever it comes up and not one
occurrence of it. Each root starts from a fresh engine and table with no
clock, so the two searches agree until the first such visit. What it prices
is a cold search to a fixed depth from the root on the bench's 16MB table,
which no game reaches, so its figures are a property of the bench's search
and not of a game's. The sampler
keeps revisits of an address as separate records, and the row keeps the
first visit's.

An inverted skip is searched unreduced, where with the rule off it would
usually have been scouted first. That is the depth the ledger's replay asks
about, but the two still differ: the replay is the reference on a cold table
over the full window, and a forced row is the default in the node's own
window. The moves after an inverted skip read a searched count one higher.
An inverted pass leaves its taint in the node, as a pass that fails does, and
an inverted scout passes its taint on, as a scout that fails high does.

While the instrument is armed the move loop asks the shallow rules move by
move, as it does under the ledger, since a run that drops a whole run of
quiets at once never meets the skips in it. The tests hold an armed search's
move, score and node count to an unarmed one's.

Each row is `kind depth index searched generated history history_max killer
tt eval_beta alpha_gap gap answered visits root best_on best_forced
score_on score_forced nodes_on nodes_forced fen`. The move columns are the
ledger's, read at the first visit, and print `-` on a node decision. `gap`
is how far the decision's own bound cleared its window, zero at the bound:
for a trusted scout the alpha less its fail soft score, for the null move
the pass's score less beta, and for reverse futility the margin's floor
less beta. A skip searched nothing and prints `-`. Every skip at
depth four and up has an `eval_beta` at or under minus the skip's margin by
construction. `answered` is, for a node decision, what answered the node once it
was inverted. `visits` is how often the forced search met the address, and a
row that reads zero is the instrument failing, not a finding. `root` is the
root's place in the suite, and the fen is the deciding node's.

The run ends, under `summary`, with a line per kind (rows forced, rows never
met, rows whose root move changed) and a line per root with what the default
answered there and the root's id last.

Every kept decision costs a search of its root, so the default rate is one
decision in 100,000. On the bench that is too few to read a rate from. A reading
at depth nine asks for something nearer `every 300`. What a changed move cost is
not here: a row whose root move did not change lost nothing to the decision, and
one whose move did change needs its two moves valued by a deeper search,
offline.

## Which positions are quiet

The net is trained outside this repository, on positions whose score does not
turn on a capture. Only the engine can say which those are, so it is asked:

```
target/release/arche quiet [epd <file>]
```

It searches nothing to a depth, so it takes no depth. It reads the bench's
suite, or the one named, and prints a row for each position that is quiet:
`id eval fen`, where `eval` is the static evaluation from the side to move. An
id is whatever the epd put in the quotes and can hold spaces, so a row is read
from the right: the fen is the last six fields and the evaluation the one before
them.

A position is quiet when three things hold. The side to move is not in check. A
capture search comes back at the static evaluation, so the side to move has
nothing to win by capturing. And the same holds after a pass, so the opponent
has nothing to win either. A one sided test would keep a position where the side
to move is about to lose a hanging queen, and label an evaluation that misses it
with the result of a game that did not. The capture search is the reference's,
because the default's quiescence skips captures it prices as hopeless, and a
corpus whose quietness was decided by a guess would carry the guess into every
weight fitted on it.

The header states what the run turned away beside what it kept:

```
quiet positions 18 in_check 1 unsettled 8 drawn 0 adjusted 0 kept 9
```

`unsettled` counts the positions a capture search moved, stalemates of a side
with only pawns and a king among them. `drawn` counts the positions whose
material cannot mate, which the evaluation answers with a hard zero, and
`adjusted` the bishop and knight mates, which a term of their own scores in place
of the net. The net does not decide those, so there is nothing for it to learn
from them.

## What the table's key signature costs

An entry keeps thirty two bits of the position key rather than all sixty four,
so two positions can agree on the bits the table compares and the search reads
one as the other. The entry's comment puts that at about one probe in a
thousand million. `audit` counts it:

```
target/release/arche bench hash 1 audit
```

It keeps the full key of every entry beside the entries and prints two lines of
whole-suite totals after the table. At e67d711, at the bench's depth on a one
megabyte table:

```
signature audit: probes 4446265, hits 921512, comparisons 11416161, false accepts 0 (0.003 expected), false accept cutoffs 0, aliased evictions 0
narrow signature: 16 bit accepts 162 (174.194 expected), 24 bit accepts 3 (0.678 expected), 28 bit accepts 0 (0.040 expected)
```

The counts move with any change to the tree or to what the table keeps, so read
the shape and not the digits.

The word turns the shadow keys on for the tables the bench builds and nothing
else, so a session that plays games never allocates them. A false accept hands
back what it would have handed back unaudited. An audited table starts empty,
because an entry stored before the audit has no key beside it.

Probes, hits, comparisons and false accepts count keyed lookups; aliased
evictions count stores. A comparison is one live entry a probe really compared
its signature against whose full key belonged to another position, so each is
one chance in two to the signature's width, and every expectation is drawn from
that total. An aliased eviction is a store that landed in a slot the signature
said was its own and replaced another position's entry. A store the
replacement contest turned away after comparing itself with a foreign entry
is a related cost but evicted nothing, so it is not counted.

The thirty two bit count cannot say anything on its own: a run of this size
expects a few thousandths of a false accept, so a zero is what a working
instrument and a dead one both print. The narrow line is the check. It counts
the comparisons a narrower signature would have accepted and this one refused,
at sixteen, twenty four and twenty eight bits. Sixteen is the same rate scaled
by sixty five thousand, so a count near its expectation says the rate really
does scale by two to the minus the width on this workload, and the thirty two
bit expectation can then be believed where its observation cannot.

Twenty four and twenty eight are the widths left if four or eight bits went to
other metadata, which is what they answer. Neither is measurable at the sizes
the command runs at: their expectations are under one accept, so a zero or a
three is the run being too short to have an opinion, and what the reader takes
from them is the expectation. The widths are cumulative (an entry agreeing on
twenty four bits agrees on sixteen and counts under both), so each count is read
against its own expectation and the three are never added.
`the_counts_fall_as_the_width_rises` in `arche-core/src/transposition.rs` checks
the counts fall as the width rises. The narrow figures are counted and never
acted on: a search running one of these widths would have stopped its scan at
the first entry it accepted, which is a different tree.

Read the narrow line off a small table. An entry is sixteen bytes, so a megabyte
holds sixty five thousand, and the bench's default sixteen megabytes a million.
The larger positions store more entries than a one megabyte table has slots, so
it fills and its comparisons run into the millions. The default table fills on no
position. At 6d6cae4 the largest store was perft 4's 839,627, and the audited
default bench read 44 sixteen bit accepts against 62.249 expected. The command
does not sweep sizes itself.

The audit costs eight bytes an entry, half the table's own size again, and
refuses to run rather than run unaudited if the memory is not there. An audited
run and a plain one search the same tree, which the node counts show.
