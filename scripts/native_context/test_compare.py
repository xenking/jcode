import csv
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from campaign import issue
from live import order
from test_campaign import assignment, finish
from test_p1_proof import positive_proof

CLI = Path(__file__).with_name("compare.py")
ARMS = ("A", "A0", "B", "C", "D")
ROOTS = ("aabbccddeeff00112233", "00001111222233334444")
WORKER = "11112222333344445555"
PRIVATE_TEXT = "private fixture text /home/example/snapshot/session_secret"
METRICS = """
requests source_messages source_tool_results history_tokens history_bytes tool_results tool_bytes
common_prefix_bytes warm_delta_bytes cold_prefix_bytes peak_bytes peak_tokens active_messages
peak_active_messages errors load_ns replay_ns prepare_ns measure_ns original_read_ns
elapsed_ns verified_originals missing_originals unknown_originals inherited_responses
omitted_responses uncertain_history_requests
""".split()


def digest(payload):
    return hashlib.sha256(payload).hexdigest()


def save_json(path, value):
    path.write_text(json.dumps(value), encoding="utf8")


def save_lines(path, values):
    path.write_text("".join(json.dumps(row) + "\n" for row in values), encoding="utf8")
    return digest(path.read_bytes())


def write_run(directory, arm, split="all", repeat=1, *, change_hash=False, drop_worker=False,
              change_input=False, uncertainty=1):
    root = directory / f"{arm}-{split}-{repeat}"
    root.mkdir(parents=True, exist_ok=True)
    mapping = [(ROOTS[0], ROOTS[0], "main", "dev", 2), (WORKER, ROOTS[0], "worker", "dev", 3),
               (ROOTS[1], ROOTS[1], "main", "holdout", 30)]
    if drop_worker:
        mapping.pop(1)
    sizes = {"A": (12, 12, 8), "A0": (12, 12, 8), "B": (6, 6, 9),
             "C": (8, 6, 6), "D": (2, 2, 4)}
    rows, prefixes = [], []
    for index, (alias, tree, role, cohort, requests) in enumerate(mapping):
        size = sizes[arm][index]
        row = dict.fromkeys(METRICS, 0)
        row.update(alias=alias, tree=tree, role=role, split=cohort, profile="default", family="openai",
                   schema=8, input_sha256="0" * 64 if change_input else "1" * 64,
                   runtime_provider="openai", route="openai_responses", profile_reader=True, profile_navigation=True,
                   fold_gate="provider_native" if arm == "D" else "off",
                   outputs_by_name={}, tool_eligible_by_name={}, digests_by_name={}, inferred_by_name={},
                   eligible_raw_bytes={}, eligible_projected_bytes={}, dispatch_samples_ns=[0] * requests,
                   digest_samples_ns=[], tool_offers=requests, write_ns=0, digest_write_ns=0, digests=0,
                   tool_raw_bytes=requests * 12, tool_eligible=0, metadata_unavailable=0,
                   partial=False, requests=requests, source_messages=requests + 1,
                   history_bytes=size * requests, history_tokens=requests * 2,
                   cold_prefix_bytes=size, warm_delta_bytes=size,
                   common_prefix_bytes=size * (requests - 1),
                   peak_bytes=size, peak_tokens=2, active_messages=requests, peak_active_messages=1,
                   uncertain_history_requests=uncertainty, ignored=PRIVATE_TEXT)
        if arm in {"C", "D"}:
            row["digests"] = requests
            row["digest_samples_ns"] = [0] * requests
        rows.append(row)
        for req in range(1, requests + 1):
            prefix_hash = digest(f"{size}".encode())
            if change_hash and req == 1:
                prefix_hash = "f" * 64
            prefixes.append(dict(alias=alias, request=req, source_prefix_messages=req,
                                 sha256=prefix_hash, history_uncertain=req <= uncertainty,
                                 inferred_envelope=req > 2,
                                 history_bytes=size, history_tokens=2, active_messages=1,
                                 tool_results=0, tool_bytes=0, prepare_ns=0,
                                 common_prefix_bytes=size if req > 1 else 0))
    hashes = {"rows.jsonl": save_lines(root / "rows.jsonl", rows),
              "prefix.jsonl": save_lines(root / "prefix.jsonl", prefixes)}
    identity = dict(method=8, manifest="0" * 64, build=("1" if arm == "A" else "2") * 64,
                    arm=arm, split=split, repeat=repeat, seed=23,
                    settings={"A": "a", "A0": "a", "B": "b", "C": "c", "D": "d"}[arm] * 64,
                    selection=digest(json.dumps([r["alias"] for r in rows]).encode()))
    totals = {k: sum(row[k] for row in rows) for k in METRICS}
    save_json(root / "intent.json", identity)
    save_json(root / "summary.json", dict(identity=identity, sessions=len(rows), trees=2, hashes=hashes,
                                          totals=totals, peak_tokens=2, cpu_sec=1.2, rss_bytes=4,
                                          elapsed_ns=repeat * ARMS.index(arm) + 100))


class CompareTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.runs = self.root / "runs"
        self.out = self.root / "out"
        for arm in ARMS:
            write_run(self.runs, arm)

    def compare(self, *extra):
        return subprocess.run([sys.executable, str(CLI), "--runs", str(self.runs),
                               "--out", str(self.out), *map(str, extra)], check=False,
                              capture_output=True, text=True)

    def test_replay_compares_tree_sums_and_redacts_session_data(self):
        result = self.compare()
        self.assertEqual(result.returncode, 0, result.stderr)
        report = (self.out / "comparison.json").read_text()
        paired = (self.out / "paired_results.csv").read_text()
        self.assertNotIn(PRIVATE_TEXT, report + paired)
        self.assertNotIn(WORKER, report + paired)
        self.assertFalse(any(root in report for root in ROOTS))
        cohorts = json.loads(report)["replay"]["cohorts"]
        all_trees = cohorts["all"]
        self.assertEqual(len(all_trees["pairs"]), 6)
        byte_pair = all_trees["pairs"]["B/A"]["history_bytes"]
        self.assertEqual(byte_pair["trees"], 2)
        self.assertEqual(byte_pair["observed"], 300)
        self.assertEqual(byte_pair["reference"], 300)
        self.assertEqual(byte_pair["delta"], 0)
        self.assertEqual(byte_pair["percent"], 0)
        self.assertEqual(byte_pair["delta_ci95"], [-60, 60])
        self.assertEqual(byte_pair["percent_ci95"], [-50, 12.5])
        self.assertEqual(cohorts["length/short"]["pairs"]["B/A"]["history_bytes"]["delta"], -30)
        self.assertEqual(cohorts["length/long"]["pairs"]["B/A"]["history_bytes"]["delta"], 30)
        self.assertEqual(cohorts["history_uncertain"]["pairs"]["B/A"]["history_bytes"]["delta"], -11)
        self.assertEqual(cohorts["role/worker"]["pairs"]["B/A"]["history_bytes"]["delta"], -18)
        self.assertEqual(all_trees["pairs"]["C/A"]["digests"]["delta"], 35)
        self.assertEqual(all_trees["pairs"]["D/C"]["digests"]["delta"], 0)
        rows = list(csv.DictReader(paired.splitlines()))
        row, = [r for r in rows if (r["comparison"], r["metric"], r["tree_alias"]) ==
                ("B/A", "history_bytes", ROOTS[1])]
        self.assertEqual((row["delta"], row["adverse_rank"]), ("30", "1"))

    def test_refuses_modified_prefix_checksum(self):
        prefix = self.runs / "D-all-1" / "prefix.jsonl"
        prefix.write_bytes(prefix.read_bytes().replace(b"true", b" true", 1))
        result = self.compare()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum mismatch", result.stderr)
        self.assertFalse(list(self.out.iterdir()))

    def test_refuses_changed_dispatch_input_even_with_equal_counts(self):
        write_run(self.runs, "C", change_input=True)
        result = self.compare()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ordered tool input mismatch for C", result.stderr)

    def test_masks_candidate_only_uncertainty_on_both_sides(self):
        write_run(self.runs, "D", uncertainty=2)
        result = self.compare()
        self.assertEqual(result.returncode, 0, result.stderr)
        groups = json.loads((self.out / "comparison.json").read_text())["replay"]["cohorts"]
        for arm in ARMS:
            def count(name):
                return groups[name]["arms"][arm]["metrics"]["requests"]["observed"]
            self.assertEqual(count("history_uncertain"), 6)
            self.assertEqual(count("history_compatible"), count("all") - 6)
            self.assertEqual(groups["compatible_no_inferred_envelope"]["arms"][arm]["trees"], 0)

    def test_refuses_a0_prefix_mismatch_after_checksum_reconciliation(self):
        write_run(self.runs, "A0", change_hash=True)
        result = self.compare()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("A/A0 prefix fingerprints differ", result.stderr)

    def test_refuses_missing_session_even_if_run_is_self_consistent(self):
        write_run(self.runs, "C", drop_worker=True)
        result = self.compare()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("parity failed", result.stderr)

    def test_refuses_missing_arm(self):
        (self.runs / "D-all-1").rename(self.runs / "unpaired")
        self.assertNotEqual(self.compare().returncode, 0)

    def test_timing_and_live_include_pairs_and_assigned_failures(self):
        timing = self.root / "timing"
        live = self.root / "live"
        live.mkdir()
        for arm in ARMS:
            for repeat in range(1, 6):
                write_run(timing, arm, "timing", repeat)
        cases = [{"kind": kind} for kind in ("identify", "superseded", "requested_restore")]
        for index, (key, task, arm) in enumerate(order(cases)):
            if not key.startswith("1-") or arm not in ("A", "B"):
                continue
            identity = dict(protocol=2, index=index, cases="f" * 64, build=("1" if arm == "A" else "2") * 64,
                            arm=arm, task=task["kind"], effort="low", model="test", limit=3, subscription=True)
            if key == "1-2-B":
                save_json(live / f"{key}.started", identity)
            else:
                accepted = key != "1-2-A"
                usage = dict(prompt_tokens=10, input_tokens=10, cache_read_tokens=3,
                             cache_read_input_tokens=3, output_tokens=1)
                save_json(live / f"{key}.json", dict(identity=identity,
                                                     metrics=dict(accepted=accepted, calls=2, usage=usage)))
        result = self.compare("--timing", timing, "--live", live)
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads((self.out / "comparison.json").read_bytes())
        timing_pair = report["timing"]["pairs"]["B/A"]["elapsed_ns"]["delta"]
        self.assertEqual(timing_pair, dict(min=2, max=10, p50=6, p95=9.6))
        self.assertEqual(report["live"]["scope"], "short_diagnostics")
        self.assertEqual(report["live"]["p1"], "not_measured")
        self.assertEqual(report["live"]["arms"]["A"]["observed_model_calls_per_accepted"], 4)
        self.assertEqual(report["live"]["arms"]["A"]["usage"]["cache_read_input_tokens"],
                         dict(observed=6, attempts_observed=2))
        self.assertEqual(report["live"]["arms"]["B"]["interrupted"], 1)
        self.assertEqual(report["live"]["arms"]["B"]["unstarted"], 4)
        self.assertEqual(report["live"]["pairs"]["B/A"]["accepted"]["trees"], 1)
        self.assertEqual(report["live"]["pairs"]["B/A"]["accepted"]["delta"], 0)
        self.assertNotIn("calls", report["live"]["pairs"]["B/A"])


class CampaignCompareTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.run = issue(self.root / "campaign", [assignment("C"), assignment("D")])
        self.control, self.candidate = self.run.assignments

    def compare(self, *extra):
        out = Path(tempfile.mkdtemp(dir=self.root))
        result = subprocess.run([sys.executable, str(CLI), "--campaign", str(self.run.root),
                                 "--run-id", self.run.run_id, "--out", str(out), *extra],
                                check=False, capture_output=True, text=True)
        report = json.loads((out / "comparison.json").read_bytes())
        return result, report

    def test_partial_report_is_usable_and_same_input_cannot_pass_final(self):
        self.run.start(self.control)
        finish(self.run, self.control)
        result, report = self.compare()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(report["campaign"]["status"], "partial")
        result, report = self.compare("--final")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(report["campaign"]["status"], "blocked")
        self.assertEqual(report["campaign"]["exclusions"][self.candidate], ["unstarted"])
        pair, = report["campaign"]["paired_cohorts"]
        self.assertEqual((pair["planned"], pair["paired"]), (1, 0))
        self.assertIsNone(pair["metrics"]["accepted"])

    def test_complete_final_reports_paired_outcomes_and_uncertainty(self):
        self.run.start(self.control)
        self.run.start(self.candidate)
        finish(self.run, self.control, status="failed", metrics=dict(calls=3, usage={"input_tokens": 4}))
        finish(self.run, self.candidate, proof=positive_proof(self.candidate), metrics=dict(calls=2))
        result, report = self.compare("--final")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(report["campaign"]["status"], "pass")
        pair, = report["campaign"]["paired_cohorts"]
        self.assertEqual((pair["planned"], pair["paired"]), (1, 1))
        self.assertEqual(pair["metrics"]["accepted"]["delta_ci95"], [1, 1])
        self.assertEqual(pair["metrics"]["calls"]["delta_ci95"], [-1, -1])
        self.assertIsNone(pair["metrics"]["usage.input_tokens"])


if __name__ == "__main__":
    unittest.main()
