# Plan: speed of the Rust port

The Rust port targets low-capability devices and must stay bit-identical
to the C++ engine at `43e01e07` (bench 3464885). At `c5491364`, portable
Rust reached about 52% of the optimized
C++ oracle's throughput on the Pentium G3450 (194,526 versus 376,864
nodes/s in the M2a comparison).

| Milestone | What | Status |
| --- | --- | --- |
| M1a | Benchmark runner | merged in [#23](https://github.com/g-ongenae/Stockfish/pull/23) |
| M1b | Fused NNUE accumulator update | complete, regression rejected |
| M1c | NNUE propagation | merged in [#24](https://github.com/g-ongenae/Stockfish/pull/24) |
| M2 | Profiling, native builds, PGO | x86-64 baseline measured |
| M2a | PGO of the release build | measured, regression rejected |
| M2b | Move scoring and history | no clear gain |
| M3a | Word-level NNUE input detection | merged in [#26](https://github.com/g-ongenae/Stockfish/pull/26) |
| M3 | Target-specific SIMD | [SSE CI in #27](https://github.com/g-ongenae/Stockfish/pull/27), kernel experiments in progress |
| M4 | Search work | not started |
| Gates | Bit parity on every change | standing rule |
| Stretch | 2x the optimized C++ | not started |

## M1a: benchmark runner

`rust/bench/bench_compare.py` (usage in its header) runs a fixed-depth
`bench` on explicit binaries, the C++ reference, the port and an optional
candidate, interleaved and rotated from round to round after warm-up runs,
with one thread and the same hash, depth and positions for all. It checks
3464885 nodes at the default settings (or that the engines agree at another
depth), and reports medians, min and max of nodes per second (engine wall
clock and process CPU time) and the ratios of the medians. Unit tests:
`rust/bench/test_bench_compare.py` (fake engines, in CI).

Full timings are run by hand on a quiet machine, for example:

    S=${STOCKFISH_SHARED:-$HOME/.local/share/stockfish-fork}
    cd rust && python3 bench/bench_compare.py --ref $S/oracle/stockfish \
        --port target/release/stockfish --rounds 6 --warmup 1 --json bench.json

## M1b: fused NNUE accumulator update

Five interleaved rounds of portable release `bench` on the Pentium G3450
showed that fusing the two perspectives increased mean user CPU time from
19.88 to 21.53 seconds (+8%). Direct row indexing took 20.06 seconds,
within the noise of concurrent jobs. Both kept the 3,464,885 node signature.
A 64-lane tile introduced register spills in the inner loop and was dropped
before timing. Keep the existing accumulator on this evidence.

## M1c: NNUE propagation

Collect nonzero input indices before accumulating their weight columns.
On the Pentium G3450 this improved mean engine-reported throughput from
173,191 to 195,341 nodes/s (+12.8%) across four interleaved pairs of
portable release `bench` runs against `5cd6f72f`. The candidate won all
four pairs and every run searched 3,464,885 nodes. The full position and
line comparisons passed. Measure on low-power targets before generalizing
this result. A separate experiment skipping groups of four inputs regressed.

## M2: profiling, native builds, PGO

On the Pentium G3450, a GNU gprofng clock profile of portable release
`bench` attributed 42% of exclusive samples to
`NetworkArchitecture::propagate` and 29% to `apply_rows`. This is a
single profile and includes inlined code.

Three interleaved rounds of default `bench` on the same machine gave
median nodes per process CPU second of 166,601 for portable Rust,
176,647 for `RUSTFLAGS="-C target-cpu=native"` (+6%) and 359,988 for
the shared optimized C++ oracle. All nine runs searched 3,464,885 nodes.
These exploratory runs used the engine sources of fork master `5cd6f72f`,
rustc 1.85.1, no warm-up and included startup. Other builds were active,
so repeat on an idle machine before drawing conclusions about small gains.

At fork master `c5491364` (after M1c), a gprofng profile of portable
release `bench` attributed 35.5% of exclusive samples to propagation and
32.8% to `apply_rows`.

Remaining work

- Profile on an ARMv7 board and compare per-target builds.
- Revisit history indexing if profiling shows a larger cost on another target.

## M2a: profile-guided optimisation

Profile-guided optimisation made the portable release build slower, so the
build remains unchanged. The experiment used rustc 1.85.1 (LLVM 19.1.7) and
`llvm-profdata-19`, with the sources of `c5491364`. All three builds used
`cargo build --release --target x86_64-unknown-linux-gnu`, which keeps
`RUSTFLAGS` away from the build script. The instrumented
build used `-Cprofile-generate`, the control used no extra flags and
the PGO build used `-Cprofile-use`.

The instrumented build was trained on 200 Lichess positions to depth 12
(2,926,967 nodes). These were every 20th FEN of
`tests/differential/sample/standard.fen.gz`, without any position of
`bench` (including those reached after its `moves`).

On the standard `bench` with `bench_compare.py`, using the C++ oracle as
reference, we ran one warm-up and four interleaved rounds on the Pentium G3450.

| Build | nps (engine) | nps (CPU) | wall s |
| --- | --- | --- | --- |
| control | 194,526 | 196,697 | 17.911 |
| PGO | 184,651 | 186,709 | 18.868 |

Both median throughput measures fell to 94.9% of the control and median
wall time rose by 5.3%. Every measured PGO run was slower than every
control run. All runs searched 3,464,885 nodes.

Training on `bench` itself also produced a slowdown (94.3% of the control's
engine-reported throughput in three noisy rounds with concurrent jobs). This diagnostic
does not establish why PGO regressed.

Revisit with a newer rustc or LLVM, on another target such as ARMv7, or
after M3 changes the hot loops. Always measure against a control build
with identical flags.

## M2b: history access in move scoring

Moving the pawn-history lookup outside the quiet-move loop and sizing
the threat table for every piece-type index removed checks. Across four
interleaved pairs, median process CPU time was 17.59 seconds for master
and 17.61 seconds for the candidate. Also fixing the size of the boxed
continuation-history array gave 18.19 versus 18.18 seconds in a separate
four-pair run. Both differences were within run-to-run variation, and
some pairs overlapped other jobs. Keep the existing code.

## M3a: word-level NNUE input detection

[PR #26](https://github.com/g-ongenae/Stockfish/pull/26) tests eight inputs
at a time and uses a 2 KiB lookup table to list nonzero indices. It keeps
the same dot products and handles any trailing bytes individually.

On the Pentium G3450, one warm-up and three interleaved rounds of
`bench_compare.py` gave median engine throughput of 183,852 nodes/s on
`c5491364` and 194,198 on `3b2c2e6e` (+5.6%). Throughput per process CPU
second rose 4.3%. The C++ oracle reached 352,588 nodes/s. All runs searched
3,464,885 nodes. The benchmark ran on CPU 0 while a search-trace check ran
on CPU 1. Measure on 32-bit hardware before assuming the same benefit there.

## M3b and M3c: SSE4.1 experiments

The accumulator already uses vector instructions in the linked release
binary. Combining adjacent weights in 16-bit lanes reduced engine throughput
by 2.1%. Restricting that change to updates with at least 16 rows gave no
measurable gain over four interleaved rounds. Keep the existing accumulator.

[PR #28](https://github.com/g-ongenae/Stockfish/pull/28) adds an x86-64
SSE4.1 path for the 32-output sparse layer. It widens signed weights and
processes two nonzero columns per multiply-add. The default build keeps
the portable implementation.

On a Pentium G3450 with rustc 1.85.1, both Rust builds used
`RUSTFLAGS='-C target-feature=+ssse3,+sse4.1,+popcnt'`. With one warm-up
and four interleaved rounds pinned to CPU 0, median engine throughput
rose from 236,028 nodes/s on `a14129c1` to 253,532 on `8157eaca` (+7.4%).
Throughput per CPU second rose 6.2%. The C++ oracle reached 376,288 nodes/s.
All runs searched 3,464,885 nodes. Other architectures remain unmeasured.

## M3: SIMD

SSE2/SSSE3/SSE4.1 and NEON paths for the accumulator and the network layers,
with the scalar path kept and checked as the reference.

The `sse41` job in [#27](https://github.com/g-ongenae/Stockfish/pull/27)
checks the compiler features, release tests, differential sample and
bench signature. The lint job also checks this configuration with Clippy.
Portable builds keep their original settings.

On an x86-64 CPU with SSSE3, SSE4.1 and POPCNT, reproduce this build
from `rust/` using the shared network. The flags require these features
on the machine that runs the binary.

    S=${STOCKFISH_SHARED:-$HOME/.local/share/stockfish-fork}
    RUSTFLAGS='-C target-feature=+ssse3,+sse4.1,+popcnt' \
        cargo build --release --locked --target-dir target/sse41
    ln -s "$S/oracle/nn-18cd32e11a9c.nnue" target/sse41/release/
    ./search_check.sh bench target/sse41/release/stockfish

Two exploratory rounds of `bench_compare.py` on the Pentium G3450 at
`a14129c1` gave median engine throughput of 204,877 nodes/s for portable
Rust, 235,337 for the same source with these flags, and 370,997 for the
C++ oracle. These runs used CPU 0 without warm-ups. The SSE build was 14.9%
faster in this short comparison. Repeat with warm-ups and more rounds
before estimating the benefit on another machine.

Compare changes to accumulator updates and sparse propagation against
the same Rust build with identical CPU flags. Check their answers against
the portable path and the shared golden files.

## NNUE row buffers for incremental updates

[PR #30](https://github.com/g-ongenae/Stockfish/pull/30) limits each
row list in `apply_combined` to 32 entries when both lists fit. If
either side needs more, both lists retain their full 288 entries.
The boundary test compares the result with applying rows one at a time,
including 256 threats and two piece-square rows on either side.

On the Pentium G3450, four alternating pairs of default `bench` runs
on CPU 0 gave median engine throughput of 227,698 nodes/s on `0a55bfdb`
and 236,806 with the smaller buffers (+4.0%). Median process CPU time
fell from 14.37 to 13.62 seconds. Both builds used rustc 1.85.1 and the
M3 SSE4.1 flags. All eight runs searched 3,464,885 nodes. A trace check
ran on CPU 1. Repeat on portable builds before generalizing the result.

Run each binary from its release directory with the shared network
linked beside it. Alternate the order of the two binaries each pair,
starting with the control. The timing harness read the engine's NPS
and measured user plus system CPU time via Python's
`resource.getrusage(resource.RUSAGE_CHILDREN)` around each invocation.

    taskset -c 0 ./stockfish bench

SHA-256 of the measured SSE4.1 binaries, recorded before the test
extension. The candidate was built before the Clippy parentheses fix.

    a0ff7f00362251c95da3677684b4f88dc055668e45f34f878a57344337260c6e  control
    d022d91ce3ae804406b21e8a9f22a16bfed25391b8167f84aee9ef3ce552ec58  candidate

A separate run of `bench_compare.py` combined #29 at `13d3a026` with
#30 at `2b6627c7` on CPU 0. With one warm-up and four interleaved rounds,
median engine throughput rose from 249,983 nodes/s on `0a55bfdb` to
271,194 (+8.5%). The optimized C++ oracle reached 375,354 nodes/s.
This comparison measures both changes together.

## M4: search work

Only what changes no output: allocation, copies, layout and inlining in the
search, the move picker and move generation.

## Bit parity gates

Every change keeps the port bit-identical: bench 3464885, then the gates of
`AGENTS.md` and `rust/README.md` (`verify.sh full`, `lines-full`,
`trace-full`, `trace-uci-full` with `EXE` set to the port, and the CI). A
speed-up that changes any output is not merged.

## Stretch goal: 2x the optimized C++

Twice the `bench` speed of the C++ engine built for the same target
(`x86-64-sse41-popcnt` on the development machine), same output, measured
with M1a.
