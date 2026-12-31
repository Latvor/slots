"""Run from the project root with python -m unittest tools.test_refresh_windows."""

import argparse
import base64
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import tools.refresh_windows as bridge


NOW = 10000


def window(source, end=NOW, count=0):
    return dict(protocol="native-source-window/v1", source=source, complete=True,
                since=end - bridge.HORIZONS[source], until=end, rows=count)


def record(key, version, value):
    return dict(key=base64.b64encode(key.encode()).decode(), meta=dict(version=version),
                value=base64.b64encode(json.dumps(value).encode()).decode())


def event(stamp, position=1, version=10):
    key = f"event/{int(stamp * 1000):016d}/{position:020}-" + "b" * 64
    return record(key, version, dict(at=stamp, event="rotation-request", profile="p"))


def page(*rows):
    return dict(records=list(rows), truncated=False, next_cursor=None)


class Refresh(unittest.TestCase):
    def setUp(self):
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.args = argparse.Namespace(home=Path(home.name), endpoint="127.0.0.1:12345",
                                       rotation_legacy_offset="-08:00", publish=False, check=False)
        self.progress = dict(phase="read", attempted=[])
        self.resident = {s: (1, window(s, NOW - 30)) for s in bridge.HORIZONS}
        self.events = {"quota": [event(NOW, 1), event(NOW, 2)], "rotation": []}
        self.calls = []
        self.config = None
        self.enterContext(patch.object(bridge.shutil, "which", return_value="slots-host"))
        self.enterContext(patch.object(bridge.time, "time", return_value=NOW))
        self.enterContext(patch.object(bridge, "invoke", side_effect=self.invoke))

    def invoke(self, command, request=None):
        if command[0] == "membus-cli":
            self.assertEqual(command[1:], ["--origin", "http://" + self.args.endpoint, "get-batch"])
            self.assertEqual(len(request), 2)
            return dict(ok=True, results=[self.read(i, q) for i, q in enumerate(request)])
        self.assertEqual(command[0], "slots-host")
        self.assertEqual(command[2], "publish-events")
        self.config = Path(command[1])
        config = json.loads(self.config.read_text(encoding="utf-8"))
        self.assertEqual(config["membus_v2_endpoint"], self.args.endpoint)
        stage = config["native_stage"]
        source = command[3]
        self.assertEqual(stage[source + "_namespace"], source)
        self.assertEqual(stage["event_sources"]["rotation_legacy_offset"], "-08:00")
        live = len(command) == 4
        if not live:
            self.assertEqual(command[4:], ["--dry-run"])
        self.calls.append((source, live))
        value = window(source, count=len(self.events[source]))
        if live:
            self.resident[source] = (10, value.copy())
        return dict(coverage=value, published=live, namespace=source)

    def read(self, index, query):
        kind, params = next(iter(query.items()))
        source = params["namespace"]
        reply = dict(position=index, kind=kind, ok=True)
        if kind == "point":
            if source not in self.resident:
                return dict(reply, miss=True, status=404)
            version, value = self.resident[source]
            reply["result"] = record(params["key"], version, value)
        else:
            self.assertEqual(query, bridge.event_range(source, NOW - bridge.HORIZONS[source], NOW))
            reply["result"] = dict(page(), records=self.events[source])
        return reply

    def refresh(self):
        return bridge.run(self.args, self.progress)

    def test_default_previews_both_without_writing_or_leaving_config(self):
        result = self.refresh()
        self.assertEqual(self.calls, [("quota", False), ("rotation", False)])
        self.assertFalse(self.config.exists())
        self.assertIsNone(result["quota"]["version"])
        self.assertEqual(result["rotation"]["rows"], 0)
        self.assertEqual(self.progress["attempted"], [])

    def test_two_fenced_windows_and_no_coalescing_equal_times(self):
        self.args.publish = True
        self.resident.pop("rotation")
        result = self.refresh()
        self.assertEqual(self.calls, [("quota", False), ("rotation", False),
                                      ("quota", True), ("rotation", True)])
        self.assertEqual(result["quota"]["rows"], 2)
        self.assertEqual(result["quota"]["version"], 10)
        self.assertIsNone(result["rotation"]["previous_version"])
        self.args.check = True
        self.args.publish = False
        self.assertEqual(self.refresh()["quota"]["rows"], 2)
        self.assertEqual(len(self.calls), 4)

    def test_missing_second_journal_prevents_both_writes(self):
        self.args.publish = True
        def missing(command, request=None):
            if command[2:4] == ["publish-events", "rotation"]:
                raise bridge.Refusal("missing source")
            return self.invoke(command, request)

        bridge.invoke.side_effect = missing
        with self.assertRaisesRegex(bridge.Refusal, "missing source"):
            self.refresh()
        self.assertEqual(self.progress["attempted"], [])
        self.assertFalse(self.config.exists())

    def test_lost_second_ack_never_replays(self):
        self.args.publish = True

        def lost(command, request=None):
            response = self.invoke(command, request)
            if command[-1] == "rotation":
                raise OSError()
            return response

        bridge.invoke.side_effect = lost
        with self.assertRaises(OSError):
            self.refresh()
        self.assertEqual(self.progress["attempted"], ["quota", "rotation"])
        self.assertEqual(len(self.calls), 4)

    def test_unchanged_version_or_changed_receipt_fails_confirmation(self):
        self.args.publish = True
        self.resident["quota"] = (10, window("quota", NOW - 30))
        with self.assertRaisesRegex(bridge.Refusal, "readback mismatch"):
            self.refresh()
        self.resident = {s: (1, window(s, NOW - 30)) for s in bridge.HORIZONS}

        def changed(command, request=None):
            response = self.invoke(command, request)
            if command[-1] == "rotation":
                self.resident["quota"][1]["rows"] = 1
            return response

        bridge.invoke.side_effect = changed
        with self.assertRaisesRegex(bridge.Refusal, "readback mismatch"):
            self.refresh()

    def test_readback_fences_both_ends_of_scan(self):
        current = {s: (10, window(s, count=len(self.events[s]))) for s in bridge.HORIZONS}
        self.resident = current.copy()
        self.resident["rotation"] = (11, window("rotation"))
        with self.assertRaisesRegex(bridge.Refusal, "moved"):
            bridge.verify(self.args.endpoint, current)

    def test_freshness_horizon_and_identity(self):
        bridge.validate("quota", window("quota"), NOW + 60)
        for now in (NOW + 60.01, NOW - 1):
            with self.assertRaises(bridge.Refusal):
                bridge.validate("quota", window("quota"), now)
        for delta in (dict(since=6401), dict(complete=False), dict(rows=True), dict(rows=4097),
                      dict(until=float("nan")), dict(source="rotation"), dict(protocol="v0")):
            with self.subTest(delta=delta), self.assertRaises(bridge.Refusal):
                bridge.validate("quota", dict(window("quota"), **delta), NOW)

    def test_contributors_must_be_inside_the_attested_end(self):
        end = NOW - 2
        head = (10, window("quota", end, 1))
        bridge.verify_rows("quota", head, page(event(end)), NOW)
        for data in (page(), page(event(end + 1)), page(event(NOW)), page(event(end, version=11)),
                     page(event(end), event(end)), dict(page(event(end)), truncated=True),
                     dict(page(event(end)), next_cursor="more"),
                     page(record("event/invalid", 10, dict(at=end)))):
            with self.subTest(data=data), self.assertRaises(bridge.Refusal):
                bridge.verify_rows("quota", head, data, NOW)
        bridge.verify_rows("quota", head, page(event(end), event(NOW + 0.0001)), NOW)

    def test_report_exposes_delayed_pass_gap_at_exact_cutoff(self):
        current = {"quota": (10, window("quota", NOW - 1))}
        for until, gap in ((6400, 0), (6399, 1)):
            previous = {"quota": (1, window("quota", until))}
            self.assertEqual(bridge.report(current, NOW, previous)["quota"]["gap_s"], gap)

    def test_no_remote_endpoint_or_bad_offset(self):
        self.args.endpoint = "192.0.2.1:12345"
        with self.assertRaises(bridge.Refusal):
            self.refresh()
        bridge.invoke.assert_not_called()
        with self.assertRaises(bridge.Refusal):
            bridge.configuration(self.args.home, "127.0.0.1:12345", "local")


if __name__ == "__main__":
    unittest.main()
