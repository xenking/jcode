import csv
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import compare
from corpus import sha
import matrix


SCRIPT = Path(__file__).with_name("matrix.py")
EXPECTED_ARMS = """
A A0 B B-S C C-S C-L C-L-S C-Q C-Q-S C-H C-H-S
D D-K D-S D-S-K D-L D-L-K D-L-S D-L-S-K D-Q D-Q-K D-Q-S D-Q-S-K
D-H D-H-K D-H-S D-H-S-K
""".split()

PROBE = '''
import hashlib
import json
import os
from pathlib import Path
import sys
import tomllib

assert os.environ["JCODE_RUN_MCP"] == "0"
assert os.environ["NATIVE_CONTEXT_REPLAY_VERSION"] == "9"
assert os.environ["JCODE_CONTEXT_SCORER_TIMEOUT_MS"] == "60000"
assert os.environ["JCODE_CONTEXT_SELECTION_TRACE"] == "1"
assert os.environ["JCODE_CONTEXT_SCORER_DEVICE"] in ("cpu", "metal")
arm = os.environ["NATIVE_CONTEXT_VARIANT"]
home = Path(os.environ["JCODE_HOME"])
settings = tomllib.loads((home / "config.toml").read_text())["compaction"]
assert not any(k.startswith("native_") for k in settings["models"]["toy"])
mode = settings.get("native_context", "off")
prefix_file = Path(os.environ["NATIVE_CONTEXT_REPLAY_FINGERPRINTS"])
selections = Path(os.environ["NATIVE_CONTEXT_REPLAY_SELECTIONS"])
assert selections == prefix_file.with_name("selections.jsonl")
if (prefix_file.parent / "interrupt").exists():
    sys.exit(7)

rows = [json.loads(line) for line in sys.stdin]
with prefix_file.open("x") as prefixes, selections.open("x") as evidence:
    for sample in rows:
        assert Path(sample.pop("file")).is_file()
        row = dict(ZERO, **sample)
        indexed = int(sample["alias"][0], 16)
        selected_rank = settings.get("native_ranking", "off")
        ranked = indexed == 1 and selected_rank != "off"
        base = 100 + 10 * indexed
        size = base - 20 * ranked
        digest = lambda text: hashlib.sha256(str(text).encode()).hexdigest()
        row.update(schema=9, mode=mode, requests=1, active_messages=1,
                   read_excluded=int(ranked), rank_applied=int(ranked),
                   rank_eligible=int(ranked), rank_items=int(ranked),
                   history_bytes=size, history_tokens=size, runtime_provider="claude", route="plain_text",
                   fold_gate=("plaintext_probe" if indexed == 1 else "provider_native") if mode == "fold" else "off",
                   semantic_calls=int(indexed == 2 and mode == "fold" and settings.get("native_semantic_search", False)),
                   cold_calls=int(indexed == 1 and settings.get("native_cold_resume", False)), profile_reader=True,
                   profile_navigation=True, issues=[], input_sha256=digest("dispatch"),
                   dispatch_samples_ns=[], digest_samples_ns=[], partial=False, unconfirmed_tail=False,
                   cold_prefix_bytes=size, warm_delta_bytes=size, peak_tokens=size, peak_bytes=size,
                   peak_active_messages=1, elapsed_ns=20,
                   **{k: {} for k in COUNTERS})
        if ranked:
            row["rank_" + selected_rank] = 1
        print(json.dumps(row))
        print(json.dumps(dict(alias=sample["alias"], request=1, source_prefix_messages=1,
                              history_bytes=size, history_tokens=size, common_prefix_bytes=0,
                              history_uncertain=False, inferred_envelope=ranked, projected=False,
                              forced_calls=0, model_family="Claude", active_messages=1, tool_results=0,
                              tool_bytes=0, prepare_ns=0, sha256=digest(size),
                              intent_sha256=digest("wrong" if BAD_INTENT and arm == "A0" else "intent"))),
              file=prefixes)
        if ranked:
            print(json.dumps({"event": "fixture"}), file=evidence)
if arm == "D-H-S-K":
    (home / "context_selection_v1.jsonl").write_text('{"event":"fixture"}\\n')
'''


def private_json(path, obj):
    path.write_text(json.dumps(obj))
    path.chmod(0o600)


class MatrixCLI(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name).resolve()
        self.out = self.root / "runs"
        self.corpus = self.root / "corpus"
        sessions = self.corpus / "snapshot" / "sessions"
        sessions.mkdir(parents=True)
        self.manifest = self.corpus / "manifest.json"
        config = self.corpus / "compaction.json"
        private_json(config, dict(native_context="fold", native_semantic_search=True,
                                  native_cold_resume=True, native_ranking="hybrid",
                                  models={"toy": {"native_context": "off", "native_ranking": "hybrid",
                                                  "native_semantic_search": True, "native_cold_resume": True}}))
        rows = []
        for index in range(1, 3):
            sid, alias = f"session_{index}", str(index) * 20
            snapshot = sessions / (sid + ".json")
            private_json(snapshot, {})
            files = [dict(path=f"sessions/{sid}.json", mtime_ns=snapshot.stat().st_mtime_ns,
                          sha256=sha(snapshot))]
            rows.append(dict(alias=alias, tree=alias, split="dev" if index == 1 else "holdout",
                             role="main", profile="default", family="claude", id=sid, files=files,
                             requests_approx=index, compressed=False))
        private_json(self.manifest, dict(version=3, sessions=rows, extra={}, seed=31, compaction_sha256=sha(config)))
        self.base = self.root / "base-probe"
        self.candidate = self.root / "candidate-probe"
        self.write_probe(self.base, "base")
        self.write_probe(self.candidate, "candidate")

    def write_probe(self, path, source, bad_intent=False):
        zeros = dict.fromkeys((*compare.REQUIRED, *compare.OPTIONAL, *matrix.P2_FIELDS), 0)
        counters = ("outputs_by_name", "tool_eligible_by_name", "digests_by_name",
                    "eligible_raw_bytes", "eligible_projected_bytes", "inferred_by_name")
        path.write_text(f"#!{sys.executable}\n# {source}\nZERO = {zeros!r}\nCOUNTERS = {counters!r}\n"
                        f"BAD_INTENT = {bad_intent!r}\n" + PROBE)
        path.chmod(0o700)

    def cli(self, *args, ok=True):
        result = subprocess.run([sys.executable, "-B", SCRIPT, "--out", self.out, *args],
                                capture_output=True, text=True, timeout=60, env=dict(os.environ))
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
        return result

    def plan(self, *args):
        return self.cli("--plan", "--manifest", self.manifest, "--base-probe", self.base,
                        "--probe", self.candidate, *args)

    def test_plan_is_frozen_and_rotates_exact_names(self):
        first = self.plan()
        self.assertEqual(first.stdout, self.plan().stdout)
        self.assertEqual(json.loads(first.stdout)["planned"], 196)
        plan = json.loads((self.out / "plan.json").read_text())
        slots = plan["slots"]
        self.assertEqual([s["arm"] for s in slots[28:56]], EXPECTED_ARMS)
        self.assertEqual([s["arm"] for s in slots[:28]], EXPECTED_ARMS[1:] + ["A"])
        self.assertEqual([s["index"] for s in slots[28::28]], list(range(6)))
        (self.out / "plan.json").write_text("{}")
        self.assertIn("plan digest mismatch", self.cli("--run", ok=False).stderr)

    def test_new_runner_cannot_silently_resume_a_different_protocol(self):
        self.plan("--split", "dev")
        path = self.out / "plan.json"
        saved = json.loads(path.read_text())
        saved["implementation"]["runner.py"] = "0" * 64
        path.write_text(json.dumps(saved))
        (self.out / "plan.sha256").write_text(hashlib.sha256(path.read_bytes()).hexdigest() + "\n")
        self.assertIn("implementation changed", self.cli("--run", ok=False).stderr)

    def test_interrupted_run_retries_and_stale_evidence_is_rejected(self):
        self.plan("--split", "all")
        self.cli("--run", "--arms", "A", "D-H-S-K")
        run = self.out / "D-H-S-K-all-1"
        trace = run / "context_selection_v1.jsonl"
        self.assertTrue(trace.exists())
        self.assertEqual(trace.stat().st_mode & 0o777, 0o600)
        self.assertFalse((run / "replica").exists())
        summary = run / "summary.json"
        previous = summary.read_bytes()
        self.cli("--run", "--arms", "D-H-S-K")
        self.assertEqual(summary.read_bytes(), previous)

        incomplete = self.out / "A-all-1"
        (incomplete / "summary.json").unlink()
        (incomplete / "replica").mkdir(mode=0o700)
        self.cli("--run", "--arms", "A")
        self.assertTrue((incomplete / "summary.json").exists())
        self.assertEqual(len(list(self.out.glob("A-all-1.incomplete-*"))), 1)

        trace.write_text("changed\n")
        self.assertIn("modified context_selection_v1.jsonl",
                      self.cli("--run", "--arms", "D-H-S-K", ok=False).stderr)

    def test_original_work_and_intent_must_match_before_completion(self):
        self.write_probe(self.candidate, "candidate", bad_intent=True)
        self.plan("--split", "all")
        self.cli("--run", "--arms", "A")
        self.assertIn("inputs fingerprint mismatch", self.cli("--run", "--arms", "A0", ok=False).stderr)
        self.assertFalse((self.out / "A0-all-1" / "summary.json").exists())

    def csv_rows(self, name):
        with (self.out / name).open(newline="") as stream:
            return list(csv.DictReader(stream))

    def test_reports_partial_then_final_with_activated_tree_delta(self):
        self.plan("--split", "all")
        self.cli("--run", "--arms", "C", "C-L", "C-S")
        rejected = self.cli("--report", "--final", ok=False)
        self.assertIn("final report has incomplete coverage", rejected.stderr)
        result = json.loads((self.out / "matrix.json").read_text())
        self.assertEqual((result["status"], result["completed_slots"], result["next_slot"]), ("PARTIAL", 3, 1))
        self.assertEqual(result["comparisons"]["all"]["A0/A"]["status"], "missing")
        self.assertEqual(result["comparisons"]["all"]["C-S/C"]["activated_trees"], {"activated_S": 0})

        self.cli("--run")
        self.cli("--report", "--final")
        result = json.loads((self.out / "matrix.json").read_text())
        self.assertEqual(result["status"], "COMPLETE")
        self.assertEqual(result["comparisons"]["all"]["C-L/C"]["activated_trees"], {"activated_R": 1})
        self.assertEqual(result["bootstrap"], dict(unit="execution_tree", seed=30122026, resamples=2000))
        pair = {row["subset"]: row for row in self.csv_rows("paired_results.csv")
                if row["pair"] == "C-L/C" and row["cohort"] == "all" and row["metric"] == "history_tokens"}
        self.assertEqual(tuple(pair["assigned"][k] for k in ("trees", "observed", "reference", "delta")),
                         ("2", "210", "230", "-20"))
        self.assertEqual(tuple(pair["activated_R"][k] for k in ("trees", "observed", "reference", "delta")),
                         ("1", "90", "110", "-20"))
        self.assertEqual(pair["activated_R"]["delta_ci95_lo"], "-20")
        self.assertEqual(pair["compatible_no_inferred_envelope"]["trees"], "1")
        combo = result["comparisons"]["all"]["D-S-K/D"]
        self.assertEqual(combo["activated_trees"],
                         {"activated_S": 1, "activated_K": 1, "activated_any": 2, "activated_all": 0})
        self.assertEqual(combo["unsupported_cold_sessions"], 1)
        self.assertEqual(result["comparisons"]["all"]["interaction:D-S-K/D"]["status"], "paired")
        self.assertEqual(len(self.csv_rows("coverage.csv")), 28)
        self.assertTrue(any(row["reason"] == "no_activation" and row["item"] == "C-S/C"
                            for row in self.csv_rows("exclusions.csv")))
        self.assertTrue(any(row["pair"] == "C-L/C" and row["tree"] == "1" * 20 and row["delta"] == "-20"
                            for row in self.csv_rows("tree_results.csv")))

    def test_timing_uses_nearest_rank_and_excludes_warmup(self):
        self.plan("--split", "timing", "--warmup", "--repeat", "5")
        self.cli("--run", "--split", "timing", "--arms", "A", "A0")
        self.cli("--report")
        timing = json.loads((self.out / "matrix.json").read_text())["timing"]
        self.assertEqual(timing["warmup"], ["A", "A0"])
        self.assertEqual(timing["arms"]["A"]["cycles"], [1, 2, 3, 4, 5])
        elapsed = timing["arms"]["A"]["process"]["elapsed_ns"]
        self.assertEqual(len(elapsed["points"]), 5)
        self.assertEqual(elapsed["p95"], max(elapsed["points"]))
        self.assertEqual(timing["pairs"]["A0/A"]["metrics"]["elapsed_ns"]["delta"]["n"], 5)


    def test_replaced_binary_cannot_run_frozen_plan(self):
        self.plan("--split", "dev")
        self.write_probe(self.candidate, "replaced")
        self.assertIn("probe changed", self.cli("--run", "--arms", "A0", ok=False).stderr)
        self.assertFalse((self.out / "A0-dev-1").exists())


if __name__ == "__main__":
    unittest.main()
