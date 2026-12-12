# Plan: speed of the Rust port

Goal: make the Rust port (`rust/`) fast on low-capability devices while it
stays bit-identical to the C++ engine at `43e01e07` (bench 3464885). Today
the port runs `bench` at about 0.45 times the speed of the C++
`x86-64-sse41-popcnt` build on the development machine (`rust/README.md`,
"Speed"). Status is kept up to date here by hand.

| Milestone | What | Status |
| --- | --- | --- |
| M1a | Benchmark runner | in review |
| M1b | Fused NNUE accumulator update | experiment, separate thread |
| M2 | Profiling, native builds, PGO | not started |
| M3 | SIMD | not started |
| M4 | Search work | not started |
| Gates | Bit parity on every change | standing rule |
| Stretch | 2x the optimized C++ | not started |

## M1a: benchmark runner

`rust/bench/bench_compare.py` (usage in its header) runs a fixed-depth
`bench` on explicit binaries, the C++ reference, the port and an optional
candidate, interleaved and rotated from round to round, after warm-up runs,
with one thread and the same hash, depth and positions for all. It checks
3464885 nodes at the default settings (or that the engines agree at another
depth), and reports medians, min and max of nodes per second (engine wall
clock and process CPU time) and the ratios of the medians. Unit tests:
`rust/bench/test_bench_compare.py` (fake engines, in CI).

Full timings are run by hand on a quiet machine, for example:

    S=${STOCKFISH_SHARED:-$HOME/.local/share/stockfish-fork}
    cd rust && python3 bench/bench_compare.py --ref $S/oracle/stockfish \
        --port target/release/stockfish --rounds 7 --warmup 1 --json bench.json

## M1b: fused NNUE accumulator update

Fuse the two perspectives in one pass over the rows, as C++ does
(`update_accumulator_incremental_both`), and keep tiles in registers; scalar
first, so every target gains. Measured with M1a against the port of master.

## M2: profiling, native builds, PGO

- Profile `bench` on the target class (x86-64 without AVX2, an ARMv7 board):
  the split between accumulator updates, network layers, move generation and
  the move picker.
- `target-cpu=native` and per-target builds, against the portable build.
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
