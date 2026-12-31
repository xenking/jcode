from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import tempfile
import unittest

from campaign import IDENTITY, issue, open_campaign
from test_p1_proof import FIXTURE, positive_proof


def assignment(arm, **updates):
    """Return a planned synthetic assignment for C or D."""
    mode = "p1_required" if arm == "D" else "task_only"
    value = dict(dataset_id="fixture-dataset", tree_alias="fixture-tree", case="fixture-case",
                 task_type="restore", checkpoint="before-solution", split="dev", role="main",
                 provider="fixture-provider", actual_model="observed-model", requested_model="model-alias",
                 effort="low", host_class="test", arm=arm, repetition=1, seed=42, budget={"calls": 10},
                 build=("1" if arm == "C" else "2") * 64, protocol_version=1, route="text-history",
                 lane="long", evidence_mode=mode)
    value.update(updates)
    if value["evidence_mode"] in ("p1_required", "p1_observe"):
        value["fixture"] = dict(FIXTURE)
    return value


def observed(row):
    return {key: row[key] for key in IDENTITY}


def finish(run, key, *, status="accepted", metrics=None, proof=None, changes=None):
    identity = observed(run.assignments[key])
    identity.update(changes or {})
    run.finish(key, status=status, observed=identity, metrics=metrics, proof=proof)


class CampaignTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name) / "campaign"

    def issue_pair(self):
        run = issue(self.root, [assignment("C"), assignment("D")])
        control, candidate = run.assignments
        return run, control, candidate

    def test_complete_reports_honest_failed_outcomes_and_unknown_usage(self):
        run, control, candidate = self.issue_pair()
        self.assertTrue(run.start(control))
        self.assertTrue(run.start(candidate))
        finish(run, control, status="timeout", metrics=dict(calls=3, usage=dict(output_tokens=10)))
        finish(run, candidate, proof=positive_proof(candidate), metrics=dict(calls=2, usage=dict(input_tokens=100)))
        report = run.report(final=True)
        self.assertEqual(report["status"], "pass")
        self.assertEqual(report["coverage"]["timeout"], 1)
        self.assertEqual(report["coverage"]["accepted"], 1)
        self.assertEqual(report["coverage"]["paired"], 1)
        self.assertEqual(report["coverage"]["missing_usage"], 2)
        self.assertEqual(report["p1"]["long/1"]["status"], "proven")
        pair, = report["pairs"]
        self.assertEqual((pair["arm"], pair["reference"]), ("D", "C"))
        self.assertEqual(pair["accepted_delta"], 1)
        self.assertEqual(pair["metric_deltas"]["calls"], -1)
        self.assertIsNone(pair["usage_deltas"]["input_tokens"])
        self.assertIsNone(pair["usage_deltas"]["output_tokens"])

    def test_crash_after_start_never_implicitly_retries(self):
        run, control, candidate = self.issue_pair()
        self.assertTrue(run.start(control))
        resumed = open_campaign(self.root, run.run_id)
        self.assertFalse(resumed.start(control))
        report = resumed.report()
        self.assertEqual(report["status"], "partial")
        self.assertEqual(report["assignments"][control]["status"], "started")
        self.assertEqual(report["assignments"][candidate]["status"], "unstarted")
        self.assertEqual(report["coverage"]["paired"], 0)
        self.assertEqual(report["exclusions"][control], ["started_without_terminal"])
        self.assertEqual(report["exclusions"][candidate], ["unstarted"])
        self.assertEqual(resumed.report(final=True)["status"], "blocked")
        finish(resumed, control, status="interrupted")
        self.assertEqual(resumed.report()["assignments"][control]["status"], "interrupted")

    def test_concurrent_starts_have_exactly_one_winner_and_retry_finish_is_idempotent(self):
        run, control, _ = self.issue_pair()
        with ThreadPoolExecutor(max_workers=8) as pool:
            claims = list(pool.map(run.start, [control] * 16))
        self.assertEqual(sum(claims), 1)
        finish(run, control, status="failed")
        finish(run, control, status="failed")
        with self.assertRaisesRegex(ValueError, "different outcome"):
            finish(run, control, status="timeout")
        self.assertEqual(run.report()["assignments"][control]["status"], "failed")

    def test_rejects_duplicate_plan_and_changes_to_build(self):
        row = assignment("C")
        with self.assertRaisesRegex(ValueError, "duplicate assignment"):
            issue(self.root, [row, dict(row, build="3" * 64)])
        run = issue(self.root, [row])
        self.assertEqual(issue(self.root, [row]).run_id, run.run_id)
        changed = issue(self.root.parent / "new", [dict(row, build="3" * 64)])
        self.assertNotEqual(changed.run_id, run.run_id)
        with self.assertRaisesRegex(ValueError, "run ID or plan checksum"):
            issue(self.root, [dict(row, build="3" * 64)])
        with self.assertRaisesRegex(ValueError, "terminal receipt requires a start"):
            finish(run, next(iter(run.assignments)))

    def test_wrong_model_build_and_route_cannot_contribute_to_final_pairs(self):
        run, control, candidate = self.issue_pair()
        run.start(control)
        run.start(candidate)
        finish(run, control, changes={"build": "e" * 64, "actual_model": None,
                                      "route": "provider-native"})
        finish(run, candidate, proof=positive_proof(candidate))
        report = run.report(final=True)
        self.assertEqual(report["status"], "blocked")
        self.assertEqual(report["coverage"]["terminal"], 2)
        self.assertEqual(report["coverage"]["paired"], 0)
        self.assertEqual(report["exclusions"][control], ["observed_build_mismatch",
                         "observed_actual_model_mismatch", "observed_route_mismatch"])

    def test_p1_proof_is_independent_of_accepted_task_grade(self):
        run, control, candidate = self.issue_pair()
        run.start(control)
        run.start(candidate)
        finish(run, control)
        finish(run, candidate)
        report = run.report(final=True)
        row = report["assignments"][candidate]
        self.assertEqual(row["outcome"], "accepted")
        self.assertTrue(row["p1"]["flags"]["task_accepted"])
        self.assertFalse(row["p1"]["flags"]["projection_sent"])
        self.assertEqual(report["status"], "blocked")
        self.assertEqual(report["exclusions"][candidate], ["unproved_p1_claim"])
        pair, = report["pairs"]
        self.assertTrue(pair["paired"])
        self.assertEqual(pair["accepted_delta"], 0)

    def test_autonomous_decline_and_planned_unsupported_are_counted(self):
        run = issue(self.root, [assignment("C"), assignment("D", evidence_mode="p1_observe"),
                               assignment("B", evidence_mode="unsupported")])
        control, candidate, unsupported = run.assignments
        for key in run.assignments:
            run.start(key)
        finish(run, control)
        finish(run, candidate)
        finish(run, unsupported, status="unsupported", changes={"actual_model": None})
        report = run.report(final=True)
        self.assertEqual(report["status"], "pass")
        self.assertEqual(report["p1"]["long/1"]["status"], "inconclusive")
        self.assertEqual(report["coverage"]["unsupported"], 1)
        self.assertEqual(report["coverage"]["paired"], 1)
        self.assertEqual(report["coverage"]["planned_pairs"], 3)
        self.assertEqual(report["exclusions"][unsupported], ["planned_unsupported"])

    def test_proof_from_another_attempt_cannot_be_reused(self):
        run, control, candidate = self.issue_pair()
        run.start(control)
        run.start(candidate)
        finish(run, control)
        finish(run, candidate, proof=positive_proof(control))
        report = run.report(final=True)
        self.assertEqual(report["status"], "blocked")
        self.assertEqual(report["terminal_outcomes"]["accepted"], 2)
        self.assertEqual(report["assignments"][candidate]["p1"]["reasons"], ["unlinked_attempt_or_session"])

    def test_modified_plan_cannot_resume_even_if_json_remains_well_formed(self):
        run, _, _ = self.issue_pair()
        plan = self.root / "plan.json"
        plan.chmod(0o600)
        plan.write_bytes(plan.read_bytes().replace(b"model-alias", b"wrong-alias"))
        with self.assertRaisesRegex(ValueError, "run ID or plan checksum"):
            open_campaign(self.root, run.run_id)

    def test_protocols_and_models_never_form_cross_protocol_pairs(self):
        run = issue(self.root, [assignment("C"), assignment("D", protocol_version=2),
                               assignment("D", actual_model="new-model", evidence_mode="task_only")])
        for key in run.assignments:
            run.start(key)
            finish(run, key, proof=positive_proof(key))
        report = run.report(final=True)
        self.assertEqual(report["status"], "pass")
        self.assertEqual(report["pairs"], [])

    def test_empty_terminal_and_off_plan_receipts_block_review_and_resume(self):
        run, control, candidate = self.issue_pair()
        run.start(control)
        terminal = self.root / "attempts" / f"{control}.terminal.json"
        terminal.touch(mode=0o600)
        report = open_campaign(self.root, run.run_id, verify_attempts=False).report(final=True)
        self.assertEqual(report["status"], "blocked")
        self.assertEqual(report["exclusions"][control], ["invalid_attempt_record"])
        with self.assertRaises(ValueError):
            open_campaign(self.root, run.run_id)
        terminal.unlink()
        extra = self.root / "attempts" / f"{candidate.swapcase()}.start.json"
        extra.touch(mode=0o600)
        self.assertEqual(run.report()["unexpected_attempt_records"], 1)
        with self.assertRaisesRegex(ValueError, "unexpected campaign attempt"):
            open_campaign(self.root, run.run_id)


if __name__ == "__main__":
    unittest.main()
