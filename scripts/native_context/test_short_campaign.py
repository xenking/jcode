from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import campaign
import live
import short_campaign
from cases import TYPES, materialize
from compare import live_report
from runner import safe_output
from trials import MODEL


def tiny_cases():
    return dict(schema=1, seed=12, tasks=[
        dict(kind=kind, tree=f"tree-{index}", tag=f"{index:010x}", target=60,
             boundary=31 + index, error="E0123", line=7, col=2)
        for index, kind in enumerate(TYPES, 1)
    ])


def finished_trial(case, *, route="https/sse", actual=MODEL, provider="openai"):
    expected = materialize(case)[-1]
    events = [
        dict(type="start", model=MODEL, provider="openai"),
        dict(type="connection_type", connection=route),
        dict(type="message_end", stop_reason="stop"),
        dict(type="done", model=MODEL, provider="openai", text=json.dumps(expected),
             run_usage=dict(input_tokens=4, cache_read_tokens=0, output_tokens=2)),
    ]
    if actual is not None:
        events.insert(2, dict(type="upstream_provider", provider=provider, model=actual))
    requested = case["kind"] == "requested_restore"
    if requested:
        events[2:2] = [dict(type="tool_start", name="read_result"),
                       dict(type="tool_done", name="read_result", output=expected["id"])]
    return live.grade(events, {}, expected, requested)


class ShortCampaignTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.out = Path(scratch.name)
        self.cases = self.out / "cases.json"
        self.cases.write_text(json.dumps(tiny_cases()))
        self.base, self.binary = self.out / "base", self.out / "candidate"
        self.base.write_bytes(b"fake base")
        self.binary.write_bytes(b"fake candidate")
        self.slots = short_campaign.inputs(self.cases, self.base, self.binary)
        self.run_id = short_campaign.prepare(self.out, self.slots).run_id

    def resume(self, count=1):
        with redirect_stdout(io.StringIO()):
            short_campaign.resume(self.out, self.run_id, self.slots, count)

    def test_prepare_pins_every_slot_and_never_reports_an_empty_pass(self):
        report = short_campaign.report(self.out, self.run_id, True)
        self.assertEqual(report["status"], "blocked")
        self.assertEqual(report["p1_status"], "unsupported")
        self.assertEqual(report["coverage"]["unstarted"], 30)
        self.assertEqual(report["coverage"]["planned_pairs"], 60)
        self.assertEqual({row["assignment"]["evidence_mode"] for row in report["assignments"].values()},
                         {"task_only"})
        self.binary.write_bytes(b"new candidate")
        changed = short_campaign.inputs(self.cases, self.base, self.binary)
        with self.assertRaises(ValueError):
            short_campaign.prepare(self.out, changed)
        self.assertNotEqual(short_campaign.prepare(self.out / "other", changed).run_id, self.run_id)

    def test_campaign_and_legacy_share_paid_attempts(self):
        command = ["live.py", "--base-binary", str(self.base), "--binary", str(self.binary),
                   "--cases", str(self.cases), "--out", str(self.out), "--subscription", "--pilot"]
        with patch("live.trial", side_effect=lambda _, case, *_args: finished_trial(case)) as invoke:
            with patch("sys.argv", command), redirect_stdout(io.StringIO()):
                live.main()
            self.assertEqual(invoke.call_count, 1)
            self.resume()
            self.assertEqual(invoke.call_count, 2)
            with patch("sys.argv", command), redirect_stdout(io.StringIO()):
                live.main()
            self.assertEqual(invoke.call_count, 2)
        report = short_campaign.report(self.out, self.run_id, False)
        self.assertEqual(report["coverage"]["accepted"], 2)
        self.assertEqual(report["coverage"]["paired"], 1)
        self.assertEqual(report["coverage"]["missing_usage"], 2)
        self.assertEqual(live_report(self.out / "live")["scope"], "short_diagnostics")

    def test_legacy_claim_is_exclusive_and_interrupted_slot_is_never_paid_twice(self):
        _, key, identity, *_ = self.slots[0]
        live_dir = safe_output(self.out / "live")
        with ThreadPoolExecutor(max_workers=8) as threads:
            claims = list(threads.map(lambda _: live.receipts(live_dir, key, identity)[1], range(8)))
        self.assertEqual(sum(claims), 1)
        with patch("live.trial", side_effect=lambda _, case, *_args: finished_trial(case)) as invoke:
            self.resume()
            self.assertEqual(invoke.call_count, 1)
        report = short_campaign.report(self.out, self.run_id, True)
        self.assertEqual(report["coverage"]["started"], 1)
        self.assertEqual(report["coverage"]["accepted"], 1)
        self.assertEqual(report["status"], "blocked")

    def test_model_and_route_mismatch_retain_task_outcomes(self):
        outcomes = iter([{}, {"actual": None}, {"actual": "gpt-6.1-terra"},
                         {"route": "websocket/persistent-fresh"}, {"provider": "openrouter"}])
        with patch("live.trial", side_effect=lambda _, case, *_args: finished_trial(case, **next(outcomes))):
            self.resume(5)
        report = short_campaign.report(self.out, self.run_id, True)
        rows = [row for row in report["assignments"].values() if row.get("task_accepted")]
        self.assertEqual([row["status"] for row in rows], ["accepted"] + ["invalid"] * 4)
        self.assertIsNone(rows[1]["observed"]["actual_model"])
        self.assertEqual(rows[2]["observed"]["actual_model"], "gpt-6.1-terra")
        self.assertEqual(rows[3]["observed"]["route"], "websocket/persistent-fresh")
        self.assertEqual(rows[4]["observed"]["provider"], "openrouter")
        self.assertEqual(report["coverage"]["task_accepted"], 5)
        self.assertEqual(report["coverage"]["paired"], 0)

    def test_complete_task_only_campaign_reports_honest_failure(self):
        def perform(_, case, arm, _subscribed):
            result = finished_trial(case)
            if arm == "A" and case["kind"] == "superseded":
                result["accepted"] = False
            return result

        with patch("live.trial", side_effect=perform):
            self.resume(30)
        report = short_campaign.report(self.out, self.run_id, True)
        self.assertEqual(report["status"], "pass")
        self.assertEqual(report["coverage"]["failed"], 2)
        self.assertEqual(report["coverage"]["accepted"], 28)
        self.assertEqual(report["coverage"]["paired"], 60)
        self.assertEqual(report["p1_status"], "unsupported")

    def test_corrupt_legacy_receipt_is_rejected(self):
        with patch("live.trial", side_effect=lambda _, case, *_args: finished_trial(case)):
            self.resume()
        _, key, identity, *_ = self.slots[0]
        live_dir = self.out / "live"
        path = live_dir / (key + ".json")
        record = json.loads(path.read_bytes())
        record["metrics"]["accepted"] = False
        path.chmod(0o600)
        path.write_text(json.dumps(record))
        with self.assertRaises(ValueError):
            live.receipts(live_dir, key, identity)

    def test_conflicting_response_identity_is_unobserved(self):
        events = [dict(type="upstream_provider", provider="openai", model=model)
                  for model in (MODEL, "gpt-6.1-terra")]
        events += [dict(type="connection_type", connection=route)
                   for route in ("https/sse", "websocket/persistent-reuse")]
        self.assertEqual(live.response_identity(events),
                         dict(actual_model=None, provider="openai", transport=None))

    def test_historical_receipt_without_stream_model_preserves_accepted_outcome(self):
        _, key, identity, _, task = self.slots[0]
        live_dir = safe_output(self.out / "live")
        legacy = finished_trial(task)
        del legacy["response_identity"]
        receipt, _, _ = live.receipts(live_dir, key, identity)
        campaign.publish(receipt, dict(identity=identity, metrics=legacy))
        with patch("live.trial", side_effect=lambda _, case, *_args: finished_trial(case)) as invoke:
            self.resume()
            self.assertEqual(invoke.call_count, 1)
        report = short_campaign.report(self.out, self.run_id, True)
        self.assertEqual(report["coverage"]["task_accepted"], 2)
        self.assertEqual(report["coverage"]["invalid"], 1)
        self.assertEqual(report["coverage"]["paired"], 0)


if __name__ == "__main__":
    unittest.main()
