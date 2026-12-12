#!/usr/bin/env python3
"""Tests of bench_compare.py against fake engines (no engine, no network):
the arguments each run gets, the interleaving and warm-ups, the node checks,
the medians and ratios. Run with: python3 bench/test_bench_compare.py"""

from collections import Counter
import io
import json
import os
import stat
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bench_compare as bc  # noqa: E402

FAKE = """#!{python}
import os, sys
with open({log!r}, "a") as f:
    f.write({name!r} + " " + " ".join(sys.argv[1:]) + "\\n")
nodes = {nodes}
if nodes < 0:
    sys.exit(3)
sys.stderr.write("===========================\\nTotal time (ms) : 1000\\n"
                 "Nodes searched  : %d\\nNodes/second    : {nps}\\n" % nodes)
"""


class BenchCompareTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.log = os.path.join(self.dir, "log")

    def tearDown(self):
        self.tmp.cleanup()

    def fake(self, name, nodes=bc.SIGNATURE, nps=1000):
        path = os.path.join(self.dir, name)
        with open(path, "w") as f:
            f.write(FAKE.format(python=sys.executable, log=self.log, name=name, nodes=nodes, nps=nps))
        os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)
        return path

    def calls(self):
        with open(self.log) as f:
            return [line.split() for line in f]

    def run_main(self, *argv):
        out = io.StringIO()
        code = bc.main(list(argv), out)
        return code, out.getvalue()

    def test_parse_bench(self):
        text = "info\nTotal time (ms) : 12\nNodes searched  : 345\nNodes/second    : 28750\n"
        self.assertEqual(bc.parse_bench(text), {"nodes": 345, "nps": 28750, "ms": 12})
        with self.assertRaises(bc.BenchError):
            bc.parse_bench("Nodes searched : 1\n")

    def test_order_rotates(self):
        names = ["ref", "port", "candidate"]
        orders = [bc.order(names, r) for r in range(6)]
        self.assertEqual(bc.order(names, 6), names)
        for column in zip(*orders):
            self.assertEqual(Counter(column), Counter(names * 2))
        pairs = Counter(pair for row in orders for pair in zip(row, row[1:]))
        self.assertEqual(pairs, Counter({(a, b): 2 for a in names for b in names if a != b}))
        self.assertEqual([bc.order(names[:2], r) for r in range(3)],
                         [names[:2], names[:2][::-1], names[:2]])

    def test_interleaved_same_settings(self):
        ref, port, cand = self.fake("ref", nps=400), self.fake("port", nps=200), self.fake("cand", nps=300)
        js = os.path.join(self.dir, "out.json")
        code, out = self.run_main("--ref", ref, "--port", port, "--candidate", cand,
                                  "--rounds", "3", "--warmup", "1", "--json", js)
        self.assertEqual(code, 0, out)
        calls = self.calls()
        # one warm-up per engine, then three rounds, rotating
        self.assertEqual([c[0] for c in calls],
                         ["ref", "port", "cand", "ref", "port", "cand", "port", "cand", "ref", "cand", "ref", "port"])
        # every run: bench, Hash 16, one thread, depth 13, default positions
        self.assertEqual({tuple(c[1:]) for c in calls}, {("bench", "16", "1", "13", "default", "depth")})
        self.assertIn("port / ref           nps 0.500", out)
        self.assertIn("candidate / ref      nps 0.750", out)
        self.assertIn("candidate / port     nps 1.500", out)
        with open(js) as f:
            data = json.load(f)
        self.assertEqual(data["settings"]["nodes"], bc.SIGNATURE)
        self.assertEqual(len(data["runs"]), 12)
        self.assertEqual(sum(r["warmup"] for r in data["runs"]), 3)
        self.assertEqual(data["summary"]["port"]["nps"]["median"], 200)

    def test_signature_checked(self):
        ref, port = self.fake("ref"), self.fake("port", nodes=bc.SIGNATURE + 1)
        code, _ = self.run_main("--ref", ref, "--port", port, "--rounds", "1", "--warmup", "0")
        self.assertEqual(code, 1)

    def test_other_depth_engines_must_agree(self):
        ref, port = self.fake("ref", nodes=1000), self.fake("port", nodes=1000)
        code, out = self.run_main("--ref", ref, "--port", port, "--depth", "4", "--rounds", "2", "--warmup", "0")
        self.assertEqual(code, 0, out)
        self.assertEqual({tuple(c[1:]) for c in self.calls()}, {("bench", "16", "1", "4", "default", "depth")})
        bad = self.fake("bad", nodes=999)
        code, _ = self.run_main("--ref", ref, "--port", bad, "--depth", "4", "--rounds", "1", "--warmup", "0")
        self.assertEqual(code, 1)

    def test_signature_required_at_default_settings_unless_disabled(self):
        ref, port = self.fake("ref", nodes=1000), self.fake("port", nodes=1000)
        code, _ = self.run_main("--ref", ref, "--port", port, "--rounds", "1", "--warmup", "0")
        self.assertEqual(code, 1)
        code, _ = self.run_main("--ref", ref, "--port", port, "--rounds", "1", "--warmup", "0", "--no-expect-nodes")
        self.assertEqual(code, 0)

    def test_failing_engine(self):
        ref, port = self.fake("ref"), self.fake("port", nodes=-1)
        code, _ = self.run_main("--ref", ref, "--port", port, "--rounds", "1", "--warmup", "0")
        self.assertEqual(code, 1)

    def test_local_binary(self):
        ref = self.fake("ref")
        port = self.fake("port")
        previous = os.getcwd()
        try:
            os.chdir(self.dir)
            args = bc.parse_args(["--ref", "ref", "--port", "port"])
            self.assertEqual((args.ref, args.port), (ref, port))
        finally:
            os.chdir(previous)

    def test_symlink_before_parent_directory(self):
        os.makedirs(os.path.join(self.dir, "build", "subdir"))
        os.symlink("build/subdir", os.path.join(self.dir, "link"))
        self.fake("build/ref")
        self.fake("ref", nodes=-1)
        path = os.path.join(self.dir, "link", "..", "ref")
        code, out = self.run_main("--ref", path, "--port", self.fake("port"),
                                  "--rounds", "1", "--warmup", "0")
        self.assertEqual(code, 0, out)

    def test_missing_binary(self):
        with self.assertRaises(SystemExit):
            bc.parse_args(["--ref", os.path.join(self.dir, "none"), "--port", self.fake("port")])


if __name__ == "__main__":
    unittest.main()
