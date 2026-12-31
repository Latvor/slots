"""Portable controls and integration against the pinned Python providers.

Run the additional caller cases with
python -B -m tools.test_occupancy --legacy DIR --marked DIR
where each directory holds the corresponding unmodified caller files.
Add --timer DIR --fleet FILE to include the independent forwarder release.
"""

import argparse
import ast
from hashlib import sha256
import json
import os
from pathlib import Path
import re
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from tools import occupancy, prepare_callers
from tools.prepare_callers import prepare


class Live(dict):
    def __init__(self, *rows, basis="fleet"):
        super().__init__({"p": list(rows)} if rows else {})
        self.basis = basis


def retained(index):
    return dict(profile="p", session=str(index), permit_backend="claude",
                permit_seen_live=True, at=1)


class Accounting(unittest.TestCase):
    def test_history_and_observed_starts(self):
        rows = [retained(i) for i in range(34_687)]
        current = {("p", str(i)) for i in range(11)}
        old = [r for r in rows if not occupancy.absent_observation(r, current, set(), True)]
        self.assertEqual(len(old), 11)
        self.assertTrue(occupancy.started_or_finished(dict(permit_seen_live=True)))
        self.assertFalse(occupancy.started_or_finished(dict(launch_state="pending")))
        self.assertTrue(occupancy.started_or_finished(dict(launch_state="ended")))
        self.assertTrue(occupancy.started_or_finished(dict(permit_released=True)))

    def test_no_negative_inference_from_unknown_or_skipped_inventory(self):
        row = retained(4)
        self.assertFalse(occupancy.absent_observation(row, {}, set(), False))
        self.assertFalse(occupancy.absent_observation(row, {}, {"4"}, True))
        self.assertFalse(occupancy.absent_observation(dict(row, session=None), {}, set(), True))
        self.assertFalse(occupancy.absent_observation(dict(row, permit_seen_live=False), {}, set(), True))

    def test_sample_is_local_even_after_a_failed_preview(self):
        live = Live(dict(session="active"))
        with occupancy.capture_sample() as outer:
            with self.assertRaises(ValueError):
                with occupancy.capture_sample() as inner:
                    occupancy.record_sample(live, {}, {"p"}, 1)
                    raise ValueError()
            self.assertFalse(outer)
            self.assertEqual(inner["charged"], 1)
            occupancy.record_sample(live, {}, {"p"}, 2)
        occupancy.record_sample(live, {}, {"p"}, 3)
        self.assertEqual(outer["charged"], 2)

    def test_identity_not_equality(self):
        row = retained(3)
        peer = dict(row)
        ids = occupancy.retained_index([row])
        self.assertIn(id(row), ids)
        self.assertNotIn(id(peer), ids)

    def test_activity_requires_current_inventory(self):
        rows = [dict(session=str(i), status=s)
                for i, s in enumerate(("busy", "idle", "waiting", "shell", None))]
        self.assertEqual(occupancy.observed_counts(Live(*rows)), {"p": 2})
        duplicate = Live(rows[0], dict(rows[0], status="waiting"))
        self.assertEqual(occupancy.inventory(duplicate)["p", "0"]["status"], "busy")
        self.assertEqual(occupancy.observed_counts(Live(*rows, basis="cached")), {"p": 5})
        self.assertEqual(occupancy.observed_counts(Live(*rows, basis="codex-usage")), {"p": 5})
        self.assertEqual(occupancy.observed_counts(Live(rows[0], rows[0], {}, {})), {"p": 3})

    def test_stopped_owner_cannot_survive_static_shares(self):
        files = {"ended": {"runs": "former"}, Path("former/keepgoing.json"): {"state": "stopped"}}
        shares = {"inference": {"ended": 1}, "unseated": {"inference": {"ended": "old"}},
                  "order": {"inference": ["ended"]}}
        current = occupancy.current_shares(shares, files.get)
        self.assertEqual(current["inference"], {})
        self.assertEqual(current["unseated"]["inference"], {})
        self.assertEqual(shares["inference"], {"ended": 1})
        self.assertFalse(occupancy.stopped("missing", files.get))
        self.assertFalse(occupancy.stopped("invalid", lambda *_: {"runs": []}))

    def test_pass_retains_attribution_without_private_session_fields(self):
        row = dict(session="private-id", profile="private-account", kind="outside",
                   counts=1, weighted_tokens_last_hour=52, week_pct_per_hour=0.3,
                   of="private-directory")
        result = occupancy.pass_evidence([row], "fleet")
        self.assertNotIn("private", json.dumps(result))
        self.assertEqual(result["rows"][0]["weighted_tokens_last_hour"], 52)
        self.assertEqual(result["rows"][0]["owner"], "outside")
        self.assertEqual(result["rows"][0]["identity"],
                         occupancy.pass_evidence([row], "fleet")["rows"][0]["identity"])

    def test_timer_requires_a_verified_inventory_tool(self):
        with self.assertRaisesRegex(ValueError, "requires"):
            prepare("timer", Path("."))
        with self.assertRaisesRegex(ValueError, "only valid"):
            prepare("legacy", Path("."), fleet=Path("unused"))
        with patch.object(Path, "read_bytes", return_value=b"different"):
            with self.assertRaisesRegex(ValueError, "unexpected Fleet"):
                prepare("timer", Path("."), fleet=Path("unverified"))

    def test_pair_uses_a_single_apply_and_preserves_input_bytes(self):
        with TemporaryDirectory() as scratch:
            root = Path(scratch)
            original = b"a = 0\r\n"
            (root / "quota.py").write_bytes(original)
            (root / "slots.py").write_bytes(original)
            (root / "occupancy.py").write_bytes(b"")
            (root / "legacy_occupancy.patch").write_bytes(
                b"--- a/quota.py\n+++ b/quota.py\n@@ -1 +1 @@\n-a = 0\n+a = 1\n"
                b"--- a/slots.py\n+++ b/slots.py\n@@ -1 +1 @@\n-a = 0\n+a = 2\n")
            digest = sha256(original).hexdigest()
            pair = {"quota.py": digest, "slots.py": digest}
            with (patch.object(prepare_callers, "HERE", root),
                  patch.dict(prepare_callers.SOURCES, legacy=pair),
                  patch.object(prepare_callers.subprocess, "run",
                               wraps=prepare_callers.subprocess.run) as invoke):
                changed = prepare("legacy", root)
                invoke.assert_called_once()
                (root / "quota.py").write_bytes(b"drift")
                with self.assertRaises(ValueError):
                    prepare("legacy", root)
                invoke.assert_called_once()
            self.assertEqual((root / "slots.py").read_bytes(), original)
            self.assertEqual(changed["quota.py"], b"a = 1\r\n")
            self.assertEqual(changed["slots.py"], b"a = 2\r\n")

    def test_reject_drift_before_applying_any_hunk(self):
        with patch.object(Path, "read_bytes", return_value=b"another edition"):
            with self.assertRaisesRegex(ValueError, "unexpected"):
                prepare("legacy", Path("."))


def functions(source, names, **scope):
    """Exercise caller definitions without importing launchers, meters or state writers."""
    module = ast.parse(source)
    nodes = [n for n in module.body
             if isinstance(n, ast.FunctionDef) and n.name in names]
    namespace = dict(scope, occupancy_model=occupancy, os=os, re=re)
    if "pending" in names:
        minutes, = [n.value for n in module.body if isinstance(n, ast.Assign)
                    and any(getattr(t, "id", None) == "KIND_MINUTES" for t in n.targets)]
        namespace["KIND_MINUTES"] = ast.literal_eval(minutes)
    exec(compile(ast.Module(nodes, type_ignores=[]), "<caller>", "exec"), namespace)
    return SimpleNamespace(**namespace)


def caller_suite(legacy, marked, *, timer=None, fleet=None):
    pair = prepare("legacy", legacy)
    providers = [pair, prepare("marked", marked)]
    if timer is not None:
        prepared = prepare("timer", timer, fleet=fleet)
        if prepared["slots.py"] != pair["slots.py"] or prepared["fleet.exe"] != fleet.read_bytes():
            raise AssertionError("inconsistent timer dependencies")
        providers.append(prepared)
    quotas = [
        functions(files["quota.py"],
                  {"admission_charge", "is_codex", "pending", "occupancy",
                   "_legacy_issuance_marked", "_permit_backend", "_codex_run_ended"},
                  PENDING_S=600,
                  process_presence=lambda _: None, claim_codex=lambda *_: None)
        for files in providers
    ]

    class Callers(unittest.TestCase):
        @patch.dict(os.environ, QUOTA_SKIP_SESSIONS="")
        def test_charge_and_occupancy_on_full_retained_history(self):
            for q in quotas:
                live = Live(*(dict(session=str(i), status="busy") for i in range(11)))
                seen = dict(profile="p", session="0", at=10)
                state = {"assignments": [seen], "permit_live": [retained(i) for i in range(34_687)]}
                self.assertEqual(q.admission_charge(state, "claude", live, 20), 11)
                self.assertEqual(len(state["permit_live"]), 11)
                self.assertEqual(q.occupancy(state, 20, live), {"p": 11})
                self.assertEqual(q.pending(seen, 21, set()), 0)
                self.assertEqual(q.pending(dict(profile="p", session="new", at=10), 21, set()), 1)
                self.assertEqual(q.pending(dict(profile="p", at=10, kind="judge", minutes=2),
                                           21, set()), 2 / 30)
                self.assertEqual(q.admission_charge(state, "claude", live, 22), 11)

        @patch.dict(os.environ, QUOTA_SKIP_SESSIONS="skipped")
        def test_hold_on_partial_coverage_and_keep_unrelated_backend(self):
            for q in quotas:
                other = dict(retained(1), permit_backend="codex", profile="codex1")
                state = {"permit_live": [retained(2), retained("skipped"), other]}
                for basis in ("cached", "unknown"):
                    self.assertEqual(q.admission_charge(state, "claude", Live(basis=basis), 90000), 2)
                self.assertEqual(q.admission_charge(state, "claude", Live(), 90001), 1)
                self.assertEqual(state["permit_live"], [retained("skipped"), other])

        @patch.dict(os.environ, QUOTA_SKIP_SESSIONS="")
        def test_equal_assignment_needs_its_own_release_and_activity_can_resume(self):
            for q in quotas:
                row = retained(0)
                choice = dict(row)
                state = {"assignments": [choice], "permit_live": [row]}
                self.assertEqual(q.admission_charge(state, "claude", Live(), 90), 1)
                self.assertEqual(state["permit_live"], [])
                self.assertFalse(choice.get("permit_released"))
                choice["launch_state"] = "ended"
                for status, expected in [("busy", 1), ("waiting", 0), ("busy", 1)]:
                    live = Live(dict(session="0", status=status))
                    self.assertEqual(q.admission_charge(state, "claude", live, 100), expected)
                    self.assertEqual(q.occupancy(state, 100, live)["p"], expected)

        def test_pass_uses_chooser_sample_for_burn_and_active_count(self):
            quota = quotas[0]
            quota.meter_view = lambda *_: {"week_pct_per_hour_60m": 0.2}
            owner = lambda _: {"loop": None, "kind": "outside"}
            s = functions(pair["slots.py"], {"session_reading", "_reconcile_session_turns"},
                          iso=str, quota=quota, CURRENT="current", load=lambda *_: {},
                          session_ownership=lambda *_: ({}, {}, {}, owner),
                          responder_home=lambda: None, METER_BEHIND_S=900)
            row = dict(id="turn", session="1", profile="p", start=80, end=90, weighted=12)
            meter = SimpleNamespace(open_turns=lambda **_: [],
                                    records_overlapping=lambda *a, **k: [row], last_pass=lambda: 95)
            live = Live(dict(session="1", status="busy"), dict(session="2", status="idle"))
            sample = dict(profiles={"p"}, live=live, state={}, charged=1)
            with patch.dict("sys.modules", turnmeter=meter):
                result = s.session_reading(100, sample=sample)
                self.assertEqual(len(result["rows"]), 1)
                self.assertEqual(result["rows"][0]["weighted_tokens_last_hour"], 12)
                self.assertEqual(result["rows"][0]["week_pct_per_hour"], 0.2)
                del meter.records_overlapping
                unavailable = s.session_reading(100, sample=sample)
                self.assertIsNone(unavailable["rows"][0]["weighted_tokens_last_hour"])
                self.assertEqual(unavailable["rows"][0]["counts"], 1)

        def test_stopped_even_when_ledger_omits_pause(self):
            files = {"weights": {"inference": {"ended": 30, "other": 1, "paused": 1}},
                     "ended": {"runs": "retired"}, Path("retired/keepgoing.json"): {"state": "stopped"},
                     "child": {"parent_instance": "ended"}}
            # Bind the pinned host's public operations by their input contracts.
            def operation(*params):
                name, = [node.name for node in ast.parse(pair["slots.py"]).body
                         if isinstance(node, ast.FunctionDef)
                         and tuple(a.arg for a in node.args.args) == params]
                return name

            preview = operation("inst", "target", "res")
            holders = operation("insts", "listed")
            rounding = operation("parts", "pass_index", "mins", "order")

            def minimums(weights, t, res=None):
                return {"ended": 374} if res else {"inference": {"ended": 374}}

            s = functions(pair["slots.py"],
                          {"rule_table", preview, holders, "order_with",
                           "allot", rounding, "mins_with", "turns_now"},
                          load=files.get, save=files.__setitem__, iso=str, now=lambda: 0,
                          live_mins=minimums, read_demand=lambda _: {}, WEIGHTS="weights",
                          STATE="state", SHARES="shares", CONTROLS="controls")
            controls = SimpleNamespace(allocated=lambda name, cache: name != "paused")
            with patch.dict("sys.modules", loopstate=controls):
                table = s.rule_table(0)
                self.assertEqual(table["inference"], {"other": 1.0})
                for value in table.values():
                    if isinstance(value, dict) and isinstance(value.get("inference"), dict):
                        self.assertNotIn("ended", value["inference"])
                self.assertEqual(getattr(s, preview)("ended", 374), 0)
                self.assertEqual(getattr(s, preview)("other", 374), 374)
                self.assertEqual(getattr(s, holders)(["child"], {"ended": 1}), {})
                del files["weights"]["inference"]["other"]
                self.assertEqual(s.rule_table(1)["inference"], {})

    return unittest.defaultTestLoader.loadTestsFromTestCase(Callers)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--legacy", type=Path, required=True)
    parser.add_argument("--marked", type=Path, required=True)
    parser.add_argument("--timer", type=Path)
    parser.add_argument("--fleet", type=Path)
    args = parser.parse_args()
    if bool(args.timer) != bool(args.fleet):
        parser.error("--timer and --fleet must be provided together")
    suite = caller_suite(args.legacy, args.marked, timer=args.timer, fleet=args.fleet)
    results = unittest.TextTestRunner(verbosity=2).run(suite)
    raise SystemExit(not results.wasSuccessful())
