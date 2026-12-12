# Plan: speed of the Rust port

Goal: make the Rust port (`rust/`) fast on low-capability devices while it
stays bit-identical to the C++ engine at `43e01e07` (bench 3464885). Today
the port runs `bench` at about 0.45 times the speed of the C++
`x86-64-sse41-popcnt` build on the development machine (`rust/README.md`,
"Speed"). Status is kept up to date here by hand.

| Milestone | What | Status |
| --- | --- | --- |
| M1a | Benchmark runner | implemented in [#23](https://github.com/g-ongenae/Stockfish/pull/23) |
| M1b | Fused NNUE accumulator update | complete, regression rejected |
| M1c | NNUE propagation | proposed in [#24](https://github.com/g-ongenae/Stockfish/pull/24) |
| M2 | Profiling, native builds, PGO | x86-64 baseline measured |
| M3 | SIMD | not started |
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

Remaining work

- Profile on an ARMv7 board and compare per-target builds.
- Profile-guided optimisation of the release build.
- Bounds checks on history and table indices in the hot paths.

## M3: SIMD

SSE2/SSSE3/SSE4.1 and NEON paths for the accumulator and the network layers,
with the scalar path kept and checked as the reference.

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
