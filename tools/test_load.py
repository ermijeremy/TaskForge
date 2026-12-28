"""Portable checks for reconciliation and the arrival scheduler."""
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import load


class LoadTests(unittest.TestCase):
    def test_nearest_rank_and_missing_measurements(self):
        stats = load.distribution([10, 20, None, 0, 3])
        self.assertEqual((stats["n"], stats["p50"], stats["p99"]), (4, 3, 20))
        self.assertTrue(stats["exploratory_p99"])
        self.assertIsNone(load.distribution([])["p95"])

    def test_ambiguous_acknowledgements(self):
        for status, body in [(202, {}), (0, {}), (503, {"error":{"code":"unavailable"}})]:
            self.assertEqual(load.post_result(status, body), ("ambiguous", None))
        self.assertEqual(load.post_result(503, {"error":{"code":"capacity"}}), ("capacity", None))

    def test_throttled_requests_are_never_replayed(self):
        def slow(url, deadline, payload=None):
            if payload:
                time.sleep(.04)
            return 503, {"error":{"code":"capacity"}}

        cfg = dict(load.defaults(), mode="steady", concurrency=1, rate=100., duration=.2)
        with patch.object(load, "http", slow):
            data = load.measure(cfg)
        summary = data["summary"]
        self.assertGreater(summary["throttled"], 0)
        self.assertEqual(summary["sent"]+summary["throttled"]+summary["unsent"], 20)
        self.assertEqual(summary["polls"], 0)

    def test_drain_does_not_inflate_throughput(self):
        data = dict(config={"scheduled":3,"mode":"steady"}, window_s=2., polls=[],
                    posts=[dict(id=key, ms=5., end_s=.25, outcome="accepted")
                           for key in ("first","second","third")],
                    throttled=0, unsent=0, terminal={})
        for i,key in enumerate(["first","second"]):
            data["terminal"][key]=dict(state="completed",observed_s=2.+i,
                accepted_at="2026-01-01T00:00:00Z",first_started_at="2026-01-01T00:00:00.5Z",
                terminal_at="2026-01-01T00:00:01Z",result=dict(verdict="accepted",
                evaluation_wall_ms=400,test_cpu_ms=20,test_wall_ms=30))
        s = load.summarize(data)
        self.assertEqual((s["measured"],s["drained"],s["unfinished"]),(1,1,["third"]))
        self.assertEqual(s["terminal_rps"],.5)
        self.assertEqual(s["timings"]["queue_ms"]["p50"],500)
        data["posts"][1]["id"]="first"
        with self.assertRaises(ValueError):
            load.summarize(data)

    def test_artifact_is_exclusive(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp, "run.json.gz")
            load.write(path, {"first":1})
            with self.assertRaises(FileExistsError):
                load.write(path, {})
            self.assertEqual(load.read(path), {"first":1})


if __name__ == "__main__":
    unittest.main()
