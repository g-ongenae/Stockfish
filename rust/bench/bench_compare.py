#!/usr/bin/env python3
"""Interleaved fixed-depth bench comparison of engines given as explicit
binaries (PLAN.md, M1a): the C++ reference, the Rust port and, optionally, a
candidate build of either. Only the Python standard library.

    bench_compare.py --ref EXE --port EXE [--candidate EXE]
                     [--rounds N] [--warmup N] [--depth D] [--hash MB]
                     [--expect-nodes N | --no-expect-nodes]

Every run is 'EXE bench HASH 1 DEPTH default depth': one thread, the bench
positions, the same hash, depth and limit for every engine. Depth 13 and
Hash 16 are the defaults of 'bench', whose signature 3464885 every engine
must give (--expect-nodes); at another depth the engines must only agree
with each other. Each engine first runs --warmup times (discarded), then
--rounds rounds run each engine once, the order rotating from round to
round. With three engines, reverse the rotation after three rounds so each
ordered pair occurs equally often within rounds over a six-round cycle.

For each engine the report gives, over the rounds, the median, min and max
of the nodes per second the engine prints (its own wall clock, search only),
of the nodes per second in CPU time of the process (user + system, startup
and the loading of the network included) and of the wall time of the
process; then the ratios of the medians: port / ref, candidate / ref and
candidate / port (above 1: faster than the second). --json FILE also writes
every run.

The Rust port looks for its network next to its binary or in the working
directory (README.md); the binaries run in the current directory. Run on a
quiet machine: nothing here can remove the noise of other processes.
"""

import argparse
import json
import os
import re
import resource
import statistics
import subprocess
import sys
import time

SIGNATURE = 3464885
DEFAULT_DEPTH = 13
DEFAULT_HASH = 16

FIELDS = {
    "nodes": re.compile(r"^Nodes searched\s*:\s*(\d+)\s*$", re.M),
    "nps": re.compile(r"^Nodes/second\s*:\s*(\d+)\s*$", re.M),
    "ms": re.compile(r"^Total time \(ms\)\s*:\s*(\d+)\s*$", re.M),
}


class BenchError(Exception):
    pass


def parse_bench(text):
    """The totals 'bench' prints at its end (on stderr), as integers."""
    out = {}
    for key, rx in FIELDS.items():
        found = rx.findall(text)
        if not found:
            raise BenchError(f"no '{rx.pattern}' line in the bench output")
        out[key] = int(found[-1])
    return out


def run_once(exe, args):
    """One bench run of exe: what it prints, its CPU and wall times."""
    cmd = [exe, "bench", str(args.hash), "1", str(args.depth), "default", "depth"]
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.perf_counter()
    p = subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=args.timeout)
    wall = time.perf_counter() - t0
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if p.returncode != 0:
        raise BenchError(f"{' '.join(cmd)} exited with {p.returncode}: {p.stderr.strip()[-500:]}")
    r = parse_bench(p.stderr + "\n" + p.stdout)
    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
    r["cpu_s"] = cpu
    r["wall_s"] = wall
    if cpu <= 0 or r["nps"] == 0 or r["nodes"] == 0:
        raise BenchError(f"{exe}: no measurable throughput")
    r["cpu_nps"] = r["nodes"] / cpu
    return r


def order(names, rnd):
    """The engines of round rnd: rotated by one each round."""
    cycle, k = divmod(rnd, len(names))
    if len(names) == 3 and cycle % 2:
        names = names[::-1]
    return names[k:] + names[:k]


def check_nodes(name, r, expect):
    if expect is not None and r["nodes"] != expect:
        raise BenchError(f"{name}: bench gives {r['nodes']} nodes, expected {expect}")


def stats(values):
    return {"median": statistics.median(values), "min": min(values), "max": max(values)}


def summarize(runs):
    return {key: stats([r[key] for r in runs]) for key in ("nps", "cpu_nps", "wall_s")}


def ratios(summary, names):
    """Ratios of the medians: (label, nps ratio, cpu_nps ratio, wall ratio).
    Above 1 the first engine is faster (wall: the second takes longer)."""
    pairs = [("port", "ref"), ("candidate", "ref"), ("candidate", "port")]
    out = []
    for a, b in pairs:
        if a in names and b in names:
            sa, sb = summary[a], summary[b]
            out.append((f"{a} / {b}",
                        sa["nps"]["median"] / sb["nps"]["median"],
                        sa["cpu_nps"]["median"] / sb["cpu_nps"]["median"],
                        sb["wall_s"]["median"] / sa["wall_s"]["median"]))
    return out


def report(engines, summary, args, nodes, out=sys.stdout):
    p = lambda s="": print(s, file=out, flush=True)
    p(f"bench {args.hash} 1 {args.depth} default depth: {nodes} nodes, "
      f"{args.rounds} rounds, {args.warmup} warm-up runs per engine")
    for name, exe in engines:
        s = summary[name]
        p(f"{name:9} {exe}")
        p(f"          nps (engine)  median {s['nps']['median']:>11,.0f}  min {s['nps']['min']:>11,.0f}"
          f"  max {s['nps']['max']:>11,.0f}")
        p(f"          nps (CPU)     median {s['cpu_nps']['median']:>11,.0f}  min {s['cpu_nps']['min']:>11,.0f}"
          f"  max {s['cpu_nps']['max']:>11,.0f}")
        p(f"          wall s        median {s['wall_s']['median']:>11.3f}  min {s['wall_s']['min']:>11.3f}"
          f"  max {s['wall_s']['max']:>11.3f}")
    for label, nps, cpu, wall in ratios(summary, [n for n, _ in engines]):
        p(f"{label:20} nps {nps:.3f}  CPU nps {cpu:.3f}  wall {wall:.3f}")


def executable_path(path):
    # Keep symlink/.. components for the OS to resolve, and avoid PATH lookup.
    return os.path.join(os.getcwd(), path)


def parse_args(argv):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0],
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--ref", type=executable_path, required=True, help="the C++ reference binary")
    ap.add_argument("--port", type=executable_path, required=True, help="the Rust port binary")
    ap.add_argument("--candidate", type=executable_path, help="a third binary, compared with both")
    ap.add_argument("--rounds", type=int, default=6)
    ap.add_argument("--warmup", type=int, default=1, help="discarded runs per engine before the rounds")
    ap.add_argument("--depth", type=int, default=DEFAULT_DEPTH)
    ap.add_argument("--hash", type=int, default=DEFAULT_HASH)
    signature = ap.add_mutually_exclusive_group()
    signature.add_argument("--expect-nodes", type=int,
                    help=f"nodes every engine must give (default {SIGNATURE} at depth "
                         f"{DEFAULT_DEPTH} and Hash {DEFAULT_HASH}, else none)")
    signature.add_argument("--no-expect-nodes", action="store_true",
                    help="do not check the node count against a value, only that the engines agree")
    ap.add_argument("--timeout", type=float, default=3600, help="seconds per run")
    ap.add_argument("--json", help="write every run and the summary to this file")
    args = ap.parse_args(argv)
    if args.rounds < 1 or args.warmup < 0 or args.depth < 1 or args.hash < 1:
        ap.error("--rounds, --depth and --hash must be positive, --warmup not negative")
    if args.no_expect_nodes:
        args.expect_nodes = None
    elif args.expect_nodes is None and args.depth == DEFAULT_DEPTH and args.hash == DEFAULT_HASH:
        args.expect_nodes = SIGNATURE
    for exe in (args.ref, args.port, args.candidate):
        if exe is not None and not (os.path.isfile(exe) and os.access(exe, os.X_OK)):
            ap.error(f"not an executable file: {exe}")
    return args


def main(argv=None, out=sys.stdout):
    args = parse_args(argv)
    engines = [("ref", args.ref), ("port", args.port)]
    if args.candidate:
        engines.append(("candidate", args.candidate))
    exe_of = dict(engines)
    names = [n for n, _ in engines]
    runs = {n: [] for n in names}
    nodes = None

    def one(name, rnd, warm):
        nonlocal nodes
        r = run_once(exe_of[name], args)
        check_nodes(name, r, args.expect_nodes)
        if nodes is None:
            nodes = r["nodes"]
        elif r["nodes"] != nodes:
            raise BenchError(f"{name}: bench gives {r['nodes']} nodes, the other engines {nodes}")
        r.update(engine=name, round=rnd, warmup=warm)
        return r

    try:
        warm_runs = [one(n, w, True) for w in range(args.warmup) for n in order(names, w)]
        for rnd in range(args.rounds):
            for name in order(names, rnd):
                runs[name].append(one(name, rnd, False))
    except (BenchError, subprocess.TimeoutExpired, OSError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 1

    summary = {n: summarize(runs[n]) for n in names}
    report(engines, summary, args, nodes, out)
    if args.json:
        with open(args.json, "w") as f:
            json.dump({"settings": {"hash": args.hash, "threads": 1, "depth": args.depth,
                                    "rounds": args.rounds, "warmup": args.warmup, "nodes": nodes},
                       "engines": exe_of, "summary": summary,
                       "ratios": [{"pair": l, "nps": a, "cpu_nps": b, "wall": c}
                                  for l, a, b, c in ratios(summary, names)],
                       "runs": warm_runs + [r for n in names for r in runs[n]]}, f, indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main())
