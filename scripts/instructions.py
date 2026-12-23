#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2022-2026 Andrew Wright

"""Count the instructions one engine's bench executes against another's,
and the branches a model of a predictor gets wrong.

The count is taken under cachegrind with its cache simulation off, so it is
the number of instructions the bench ran. It is the same on every run to
within a few hundred instructions (the clock reads differ), so one run a
side is a measurement, and a change far below what speed.py can see is
still a change here. What it cannot see is everything the hardware adds to
an instruction: cache misses, branch mispredictions and where the code
lands. Read it beside the speed, not in place of it.

The mispredicts are cachegrind's branch simulation, conditional and
indirect together. They are the one hardware cost the run can model, and
they move apart from the instructions: a profile guided build of 961aaf2
ran 5.0% fewer instructions and 22.6% more mispredicts on the games suite
and timed level with the plain build. The model is a small predictor of
cachegrind's own, cruder than a processor's, so the column says where
branches follow the data and not what a chip will miss. It repeats to
within a few mispredicts, but it reads branch addresses, so unlike the
instructions it moves with where the code lands (`LAYOUT` below). The
simulation makes a run about a fifth longer (112 s to 134 s on the bench
at 961aaf2).

    instructions.py <base binary> <candidate binary> [--depth D | --games]
                    [--base-ref SHA] [--valgrind PATH]

`--games` counts `bench games` in place of the bench, for a change's saving
in play rather than on the bench's openings and middlegames.
"""

import argparse
import re
import subprocess
import sys
from dataclasses import dataclass

# cachegrind's summary line, which it writes to stderr with the pid in front
REFS = re.compile(r"I\s+refs:\s+([\d,]+)")
# and the branch simulation's, the conditional and indirect misses added
MISPREDICTS = re.compile(r"Mispredicts:\s+([\d,]+)")


@dataclass
class Counted:
    instructions: int
    nodes: int
    # nothing where the run was not asked to simulate the branches
    mispredicts: int | None = None


def instructions_in(stderr: str) -> int | None:
    """The instruction count from cachegrind's summary, or nothing when it
    printed none."""
    found = REFS.findall(stderr)
    return int(found[-1].replace(",", "")) if found else None


def mispredicts_in(stderr: str) -> int | None:
    """The mispredicted branches from cachegrind's summary, or nothing when
    it simulated none."""
    found = MISPREDICTS.findall(stderr)
    return int(found[-1].replace(",", "")) if found else None


def nodes_in(stdout: str) -> int | None:
    """The node count from the bench's last line, `N nodes M nps`."""
    lines = stdout.strip().splitlines()
    words = lines[-1].split() if lines else []
    if len(words) != 4 or words[1] != "nodes" or words[3] != "nps":
        return None
    return int(words[0])


def count(
    valgrind: str,
    binary: str,
    depth: int | None,
    games: bool = False,
    branches: bool = False,
) -> Counted:
    """One side's counts. `branches` asks for the mispredicts as well, which
    instruction_history.py leaves off: it keeps no such column, and the
    simulation would lengthen every commit's run."""
    command = [
        valgrind,
        "--tool=cachegrind",
        "--cache-sim=no",
        f"--branch-sim={'yes' if branches else 'no'}",
        # the per line counts are for annotating by hand, not for this
        "--cachegrind-out-file=/dev/null",
        binary,
        "bench",
    ]
    if depth is not None:
        command.append(str(depth))
    if games:
        command.append("games")
    # stdin closed, so a binary from before the bench existed does not sit in
    # its uci loop waiting
    output = subprocess.run(
        command,
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        check=False,
    )
    if output.returncode != 0:
        # most often a build from before `bench games`, which refuses the word
        raise SystemExit(
            f"{binary}: `{' '.join(command[6:])}` exited {output.returncode}, "
            f"saying: {output.stderr.strip()[-300:]!r}"
        )
    instructions = instructions_in(output.stderr)
    nodes = nodes_in(output.stdout)
    if instructions is None or nodes is None:
        raise SystemExit(
            f"{binary}: no instruction count or no bench under {valgrind}, "
            f"whose output ended: {output.stderr[-300:]!r}"
        )
    mispredicts = mispredicts_in(output.stderr) if branches else None
    if branches and mispredicts is None:
        raise SystemExit(
            f"{binary}: no mispredict count under {valgrind}, "
            f"whose output ended: {output.stderr[-300:]!r}"
        )
    return Counted(instructions, nodes, mispredicts)


def change(base: float, candidate: float) -> str:
    return f"{100.0 * (candidate - base) / base:+.2f}%"


def report(base: Counted, candidate: Counted) -> list[str]:
    """One row a side and the change under it. The per node column is there
    for when the counts differ: the total then moves with the size of the
    tree, and the cost of a node is what the rest of the change is. The
    mispredicts and their own per node column follow where both sides
    counted them."""
    sides = (("base", base), ("candidate", candidate))
    rows = [
        ["", "instructions", "nodes", "per node"],
        *(
            [
                name,
                f"{side.instructions:,}",
                str(side.nodes),
                f"{side.instructions / side.nodes:.1f}",
            ]
            for name, side in sides
        ),
        [
            "change",
            change(base.instructions, candidate.instructions),
            change(base.nodes, candidate.nodes)
            if base.nodes != candidate.nodes
            else "",
            change(
                base.instructions / base.nodes,
                candidate.instructions / candidate.nodes,
            ),
        ],
    ]
    if base.mispredicts is not None and candidate.mispredicts is not None:
        rows[0] += ["mispredicts", "a node"]
        for row, (_, side) in zip(rows[1:], sides):
            row += [f"{side.mispredicts:,}", f"{side.mispredicts / side.nodes:.2f}"]
        rows[3] += [
            change(base.mispredicts, candidate.mispredicts),
            change(
                base.mispredicts / base.nodes,
                candidate.mispredicts / candidate.nodes,
            ),
        ]
    widths = [max(len(row[i]) for row in rows) for i in range(len(rows[0]))]
    return [
        (
            f"{row[0]:<{widths[0]}}  "
            + "  ".join(f"{cell:>{width}}" for cell, width in zip(row[1:], widths[1:]))
        ).rstrip()
        for row in rows
    ]


# How far an edit not made for speed has moved the count. Over v0.4.6 to
# ffdb1f0 (the Instruction history workflow), 34 such steps changed the
# binary and left the node count alone. 30 moved the count by under 30,000
# instructions, and four by 0.02%, 0.05%, 0.23% and 0.63%; whether those
# four are the compiler placing code and registers differently or work
# gained or lost by the way is not known. 0.7% sits just above the largest,
# on few cases. Of the 17 steps made for speed, 13 moved the count by more
# and four by 0.13% to 0.61%, so a change inside the band can still be a
# real one; the band says only that the count cannot tell.
INCIDENTAL = 0.7


def verdict(base: Counted, candidate: Counted) -> str:
    """What the count says, held against what an incidental edit moves it
    by. It is about instructions only, and says nothing of the time."""
    if base.nodes != candidate.nodes:
        return (
            "the trees differ, so the count moved with the search as well as "
            "the code; the per node column is the nearer reading"
        )
    moved = 100.0 * (candidate.instructions - base.instructions) / base.instructions
    if abs(moved) <= INCIDENTAL:
        return (
            f"within ±{INCIDENTAL}%, as far as edits not made for speed have "
            "moved the count"
        )
    direction = "fewer" if moved < 0 else "more"
    return (
        f"{direction} instructions, beyond the ±{INCIDENTAL}% that edits not "
        "made for speed have moved the count"
    )


# How far where the code lands moves the mispredicts. The bench of 961aaf2
# was counted on its default link and on the first eleven layouts
# scripts/layouts.sh shuffles, twelve binaries running the same
# 12,989,441,6xx instructions. Their mispredicts ran from 123,937,917 to
# 126,483,938, which is 2.05% of the lower, with the default link at
# 125,253,268. Two sides each draw a layout, so the whole range is the band
# and not half of it. A change inside it can still be a real one; the band
# says only that one link a side cannot tell. Counting several layouts a
# side would narrow it, at a run each.
LAYOUT = 2.0


def mispredict_verdict(base: Counted, candidate: Counted) -> str | None:
    """What the mispredicts say, held against what a layout moves them by,
    or nothing where the trees differ (the instructions' verdict has said
    to read the per node columns) or the branches were not simulated."""
    if (
        base.nodes != candidate.nodes
        or base.mispredicts is None
        or candidate.mispredicts is None
    ):
        return None
    moved = 100.0 * (candidate.mispredicts - base.mispredicts) / base.mispredicts
    if abs(moved) <= LAYOUT:
        return (
            f"mispredicts within ±{LAYOUT}%, as far as where the code lands "
            "has moved them"
        )
    direction = "fewer" if moved < 0 else "more"
    return (
        f"{direction} mispredicts, beyond the ±{LAYOUT}% that where the code "
        "lands has moved them"
    )


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("base")
    parser.add_argument("candidate")
    suite = parser.add_mutually_exclusive_group()
    suite.add_argument("--depth", type=int, default=None)
    suite.add_argument("--games", action="store_true")
    parser.add_argument("--base-ref", default="base")
    parser.add_argument("--valgrind", default="valgrind")
    args = parser.parse_args(argv)

    base = count(args.valgrind, args.base, args.depth, args.games, branches=True)
    candidate = count(
        args.valgrind, args.candidate, args.depth, args.games, branches=True
    )
    suite = "bench games" if args.games else "bench"
    print(f"instructions against {args.base_ref}, one cachegrind run a side, {suite}")
    print()
    for line in report(base, candidate):
        print(line)
    print()
    print(verdict(base, candidate))
    if (said := mispredict_verdict(base, candidate)) is not None:
        print(said)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
