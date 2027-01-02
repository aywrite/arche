# Arche
Andrew's Rust Chess Engine

[![Rust](https://github.com/aywrite/arche/actions/workflows/rust.yml/badge.svg?branch=master)](https://github.com/aywrite/arche/actions/workflows/rust.yml)
[![Release](https://img.shields.io/github/v/release/aywrite/arche)](https://github.com/aywrite/arche/releases/latest)
[![License](https://img.shields.io/github/license/aywrite/arche)](LICENSE)

## About

Arche is a UCI chess engine in Rust with a small NNUE (about 200 KB) trained on its own games.
v0.5.0 is estimated at 3341 ±25 on the CCRL blitz scale (see [Strength](#strength)). Most of the
effort goes into being able to tell whether a change to it helped: every change states in its
commit message how much of the tree the search looks at afterwards, one that changes how the
engine plays is measured in games before it merges, and one that claims to be faster states how
much faster it measured.

The board is bitboards, with magic bitboards for move generation of sliding pieces and a square
array beside them so that asking what stands on a square is a load rather than a walk down the
boards. The search is alpha beta with a transposition table, iterative deepening, quiescence
search, principal variation search, aspiration windows at the root, reverse futility pruning, a
null move pass, late move reductions and pruning off a margin under beta, quiet futility pruning
and a late move count at the shallowest three depths, internal iterative reduction, and the check
and singular extensions. Captures are ordered by what a static exchange evaluation says the swap
wins, with MVV-LVA breaking the ties between the ones it prices alike, and the quiet moves by the
ones that have cut off before. Evaluation is material and piece square tables, tapered
between a middlegame and an endgame score, plus the answer of a small neural net. The tables and
the net were fitted to the engine's own games; the material values and a bishop and knight mate term
are hand set.

### Background

Since 2026 most of the changes in this repo are written by AI. I had abandoned this project
for want of time, but AI has changed that. AI allows me to explore new ideas, be they my own,
AI generated or borrowed from other engines. I still decide on the roadmap, but I can no longer
call the engine all my own work. It remains first and foremost a fun project that helps me
learn about how chess engines work and performance tuning in Rust.

The engine is something to experiment on rather than an example to copy.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how the code is organized and how the main
  parts work
- [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md): building, the tests, the benchmarks and the
  bench, playing a match against a previous version, placing the engine on the ccrl scale, and
  cutting a release
- [docs/INSTRUMENTS.md](docs/INSTRUMENTS.md): the measurements the engine makes of its own
  search, and how to read what they print
- [docs/ROADMAP.md](docs/ROADMAP.md): what is not implemented yet, and the limitations of what is
- [docs/LICHESS.md](docs/LICHESS.md): running the engine as a bot account on lichess
- [CHANGELOG.md](CHANGELOG.md): what changed in each release

## Usage

The engine does not ship with any GUI. It currently implements a subset of the UCI protocol,
so an open source GUI such as [Arena](http://www.playwitharena.de/) can drive it.

The program starts in UCI mode immediately. `arche --help` lists the arguments that do
anything else. `bench` searches a fixed set of positions and prints what each search counted,
for measuring a change to the search or the speed of a machine, and is a UCI command as well;
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) describes it. `residuals`, `cutoffs`, `reductions`,
`effort` and `forced` measure the search, `quiet` picks positions to train the net on, and
[docs/INSTRUMENTS.md](docs/INSTRUMENTS.md) describes them.

Binaries for linux, macos and windows are attached to each
[release](https://github.com/aywrite/arche/releases), each with a sha256 checksum and a build
provenance attestation. The x86-64 archives come in three builds, fastest first: `-v3` wants
avx2, the plain one wants sse4.2 and popcnt, and `-baseline` asks for nothing later than 2003.
Take the first your cpu supports. Most machines run `-v3`, which has been standard since about
2013. The plain build's floor arrived with Intel's Nehalem in 2008 and AMD's Bulldozer in 2011,
so a chip older than those, or a Core 2 or early Atom sold alongside them, wants `-baseline`.
All three search the same tree and reach the same answer, the newer ones faster. The checksum
says a download arrived intact, and the attestation, which github answers for, says where it
came from:

```
gh attestation verify arche-v<version>-<target>.tar.gz --repo aywrite/arche
```

To build from source:

```
cargo build --release
```

The binary is written to `target/release/arche`. The engine asks for a 256MB transposition
table on startup, halving the ask until the host will give it and saying on an `info string`
what it settled for; `setoption name Hash value <megabytes>` gives it one of another size, between
1 and 16384MB, and `setoption name Clear Hash` empties the one it has without resizing it. It
searches on one thread and says so, so a `Threads` of anything but one is reported and then
ignored. `setoption name Move Overhead value <milliseconds>` says how much of each budget to
hold back for the wait between the search answering and the interface having the move. It
takes 0 to 5000 and starts at 20, which suits an interface on this machine rather than one
across a network. `setoption name Debug Log File value <path>` appends every line the engine
reads and says to that file, marked `>>` and `<<`, and an empty value or `<empty>` closes it.

## Strength

Each release plays a match against its predecessor, a gauntlet against engines of several
lineages ranked on the [ccrl](https://computerchess.org.uk/) blitz list, and a smaller gauntlet
at a slower control against the ccrl 40/15 list. The release notes carry each result with its
error bar.

The engine has not been entered into any rating list itself, and the gauntlets are played faster
and on different hardware than the lists they borrow their opponents from, so read the figure
as a placement to within about a hundred points rather than a rating.
[docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) has the method, and what a match of a given size can
and cannot settle.

## Lichess

`docker/Dockerfile` builds an image containing
[lichess-bot](https://github.com/lichess-bot-devs/lichess-bot), the engine and an opening book,
which is enough to run the engine as a bot account on [lichess.org](https://lichess.org).
Images are published to `ghcr.io/aywrite/arche-lichess-bot`.

```
docker run -e LICHESS_BOT_TOKEN=<token> ghcr.io/aywrite/arche-lichess-bot:latest
```

See [docs/LICHESS.md](docs/LICHESS.md) for the tags, the token the container needs, how the
book is built, and how to build and check an image locally.

## Acknowledgements

- https://stackoverflow.com/questions/30680559/how-to-find-magic-bitboards
- https://stackoverflow.com/questions/16925204/sliding-move-generation-using-magic-bitboard
- https://www.youtube.com/playlist?list=PLZ1QII7yudbc-Ky058TEaOstZHVbT-2hg
- https://github.com/bluefeversoft/vice (MIT)

## License

Arche is free software: you can redistribute it and/or modify it under the terms of the GNU
General Public License as published by the Free Software Foundation, either version 3 of the
License, or (at your option) any later version. It is distributed in the hope that it will be
useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
FITNESS FOR A PARTICULAR PURPOSE. See [LICENSE](LICENSE) for the full text.

Copyright (C) 2022-2026 Andrew Wright

The source corresponding to a release binary is the tag it was built from, which GitHub attaches
to the same release page as the binary itself.

The lichess-bot image is an aggregate rather than a combined work. It bundles
[lichess-bot](https://github.com/lichess-bot-devs/lichess-bot), which is AGPL-3.0 and which runs
the engine as a separate process over UCI, and a book built from
[lichess-org/chess-openings](https://github.com/lichess-org/chess-openings), which is CC0. Each
keeps its own terms; only the engine is covered by the license here.
