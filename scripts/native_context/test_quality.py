import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

import matrix
import test_matrix


def digest(raw):
    return hashlib.sha256(raw if isinstance(raw, bytes) else raw.encode()).hexdigest()


def put(path, value):
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    path.write_bytes(value if isinstance(value, bytes) else json.dumps(value).encode())
    path.chmod(0o600)


def call(key, name, **args):
    return dict(id="call-" + key, role="assistant",
                content=[dict(type="tool_use", id=key, name=name, input=args)])


def result(key, value):
    return dict(id="result-" + key, role="user",
                content=[dict(type="tool_result", tool_use_id=key, content=value)])


class DisplayTests(unittest.TestCase):
    def test_patch_references_require_the_right_file_and_respect_hunks(self):
        import quality
        patch = "--- a/b.rs\n+++ b/b.rs\n@@ -1,2 +1,2 @@\n--- old\n+++ new\n fn setup() {}"
        call = quality.Call(1, "apply_patch", {"patch_text": patch})
        self.assertEqual(quality.values(call), [
            ("apply_patch", "b.rs", None, None, ("-- old", "++ new", "fn setup() {}"))])
        rows = [quality.Line("fn setup() {}", name, 2) for name in ("a.rs", "b.rs")]
        relevant, counts = quality.references(rows, [call], [], [], "", quality.Call(0, "read", {}))
        self.assertEqual(relevant, {2})
        self.assertEqual(counts["edit_references"], 1)
        call = quality.Call(2, "apply_patch", {"patch_text": "--- a/b.rs\n+++ b/b.rs\n@@ -1 +1 @@\n-foo\fbar\n+ok"})
        self.assertEqual(quality.values(call)[0][-1], ("foo\fbar", "ok"))

    def test_patch_evidence_is_scoped_to_each_file(self):
        import quality
        def entries(patch):
            call = quality.Call(1, "apply_patch", {"patch_text": patch})
            return {path: strings for _, path, _, _, strings in quality.values(call)}
        self.assertEqual(entries("*** Begin Patch\n*** Update File: x.rs\n*** Move to: y.rs\n"
                                 "@@\n-old\n+new\n*** Add File: z.rs\n+other\n*** End Patch"),
                         {"x.rs": ("old", "new"), "y.rs": ("old", "new"), "z.rs": ("other",)})
        self.assertEqual(entries("--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n"
                                 "--- /dev/null\n+++ b/y.rs\n@@ -0,0 +1 @@\n+c"),
                         {"x.rs": ("a", "b"), "y.rs": ("c",)})

    def test_ansi_correspondence_preserves_original_identity(self):
        import quality
        plain = "src/lib.rs:42:fn lost_lease() {}"
        for prefix in ["\x1b[31m", "\x1b]0;window\x07", "\x9b31m", "\x1bPtext\x1b\\"]:
            raw = prefix + plain + "\x1b[0m\r\n"
            record = dict(line_hashes=[digest(plain)], digest=True, shown_sha256=digest(plain),
                          shown_bytes=len(plain))
            seen = quality.view(record, raw, digest(raw), len(raw.encode()))
            self.assertEqual(seen.positions, {1: 2})
            self.assertNotEqual(digest(raw), digest(plain))


class QualityTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.snapshot = self.root / "snapshot"
        self.matrix = self.root / "matrix"
        self.snapshot.mkdir(mode=0o700)
        self.matrix.mkdir(mode=0o700)
        self.manifest = self.root / "manifest.json"
        self.out = self.root / "report"
        self.sid = "session_private_synthetic"
        self.alias = "1" * 20
        self.raw = (
            "query: synthetic private query\nmatches: 3 in 2 files\nsrc/first.rs\n"
            "      - @ 10 fn private_symbol() {}\n      - @ 20 repeated\n"
            "src/second.rs\n      - @ 20 repeated\n"
        )
        self.files = []

    def source(self, rel, raw):
        put(self.snapshot / rel, raw)
        self.files.append(dict(path=rel, sha256=digest(raw), size=len(raw),
                               mtime_ns=(self.snapshot / rel).stat().st_mtime_ns))

    def freeze(self, events, partial=(), tail=()):
        self.source(f"sessions/{self.sid}.json", json.dumps({"messages": events}).encode())
        if tail:
            self.source(f"sessions/{self.sid}.journal.jsonl",
                        (json.dumps({"append_messages": tail}) + "\n").encode())
        put(self.manifest, dict(version=3, extra={}, seed=1, sessions=[
            dict(alias=self.alias, tree=self.alias, id=self.sid, files=self.files, partial=partial,
                 split="dev", role="main", profile="default", family="claude",
                 requests_approx=1, compressed=False)
        ]))
        put(self.root / "compaction.json", {"models": {"toy": {"native_ranking": "hybrid"}}})
        self.base = self.root / "base-probe"
        self.candidate = self.root / "candidate-probe"
        for probe, source in ((self.base, "base"), (self.candidate, "candidate")):
            test_matrix.write_probe(probe, source)
        self.plan = matrix.make_plan(self.manifest, self.base, self.candidate,
                                     ["all", "dev", "timing"], 1, False, None, "cpu")
        matrix.freeze_plan(self.matrix, self.plan)
        self.slots = self.plan["slots"]
        for split in ("all", "dev"):
            run = subprocess.run(
                [sys.executable, "-B", str(Path(__file__).with_name("matrix.py")),
                 "--out", str(self.matrix), "--run", "--split", split],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(run.returncode, 0, run.stderr)
        for arm in matrix.ARMS:
            self.complete(arm, [])

    def evidence(self, key, shown, *, tool="agentgrep", raw=None, spans=None, **overrides):
        raw = self.raw if raw is None else raw
        is_digest = isinstance(shown, list)
        shown_text = "receipt\n" + "\n".join(shown) if is_digest else shown
        measurement = None if spans is None else {"decision": {
            "schema": "context_selection_v1", "ranges": spans}}
        return dict(alias=self.alias, call_sha256=digest(key), tool=tool, original_sha256=digest(raw),
                    original_bytes=len(raw.encode()), shown_sha256=digest(shown_text),
                    shown_bytes=len(shown_text.encode()), digest=is_digest,
                    line_hashes=[digest(line) for line in shown] if is_digest else [],
                    measurement=measurement) | overrides

    def complete(self, arm, rows):
        slot = next(slot for slot in self.slots if slot["arm"] == arm and slot["split"] == "all")
        run = self.matrix / f"{arm}-all-{slot['index']}"
        raw = "".join(json.dumps(row) + "\n" for row in rows).encode()
        put(run / "selections.jsonl", raw)
        summary = json.loads((run / "summary.json").read_text())
        summary["hashes"]["selections.jsonl"] = digest(raw)
        put(run / "summary.json", summary)
        return run

    def run_cli(self):
        return subprocess.run(
            [sys.executable, "-B", str(Path(__file__).with_name("quality.py")),
             "--manifest", str(self.manifest), "--matrix", str(self.matrix), "--out", str(self.out)],
            capture_output=True, text=True, check=False,
        )

    def report(self):
        run = self.run_cli()
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout, "")
        path = self.out / "quality.json"
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        raw = path.read_text()
        for secret in (self.sid, "private_symbol", "src/first.rs", "second.rs", "private query"):
            self.assertNotIn(secret, raw)
        return json.loads(raw)

    def test_digest_ranks_and_headers_against_verified_inline_and_staged_originals(self):
        first = call("search", "agentgrep")
        artifact = f"session-tool-results/{self.sid}/{digest(self.raw)}"
        self.source(artifact, self.raw.encode())
        receipt = f"Result stored ({len(self.raw)} bytes): result:{digest(self.raw)}. Use read_result."
        span = dict(original_lines=[4, 4], shown_lines=[3, 3], file_line=10, rank=1)
        self.freeze([first, result("search", receipt)], tail=[
            first,
            call("read", "read", file_path="src/first.rs", start_line=10, end_line=20),
            call("edit", "edit", file_path="src/first.rs", old_string="fn private_symbol() {}"),
            call("later", "read", file_path="src/first.rs", offset=9, limit=1),
            call("recover", "read_result", handle="result:" + digest(self.raw)),
        ])
        shown = self.raw.splitlines()
        self.complete("C", [self.evidence("search", [shown[2], shown[3], shown[4]])])
        self.complete("C-L", [self.evidence("search", [shown[2], shown[3], shown[4]], spans=[span])])
        self.complete("A", [self.evidence("search", self.raw)])
        report = self.report()
        slots = {slot["arm"]: slot for slot in report["slots"]}
        stock = slots["C"]["groups"]["overall"]
        ranked = slots["C-L"]["groups"]["overall"]
        baseline = slots["A"]["groups"]["overall"]
        self.assertEqual(stock["next12.weak_lines"], 3)
        self.assertEqual(stock["next12.ambiguous_weak_lines"], 1)
        self.assertEqual(stock["next12.covered_pct"], 200 / 3)
        self.assertEqual(stock["next12.recall_at_3_pct_lower"], 200 / 3)
        self.assertEqual(stock["next12.headers_correct"], 1)
        self.assertEqual(stock["next12.read_result_same_original"], 1)
        self.assertEqual(stock["next12.before_after_edit_overlapping_read"], 1)
        self.assertEqual(ranked["next12.candidate_mrr_observed"], 1)
        self.assertEqual(ranked["next12.file_line_metadata_correct"], 1)
        self.assertEqual(baseline["next12.covered_pct"], 100)
        self.assertEqual(baseline["next12.display_mrr_lower"], 0.3333333333333333)
        self.assertEqual(slots["A"]["groups"]["changed_in_any_slot"]["verified_originals"], 1)

    def test_tail_distinct_calls_and_no_matches_from_keys_or_tool_results(self):
        raw = "error[E0001]: private problem\nfn private_symbol() {}\nfn another_symbol() {}"
        events = [call("build", "bash", command="make"), result("build", raw)]
        for i in range(12):
            events.append(call(str(i), "bash", command="make" if i == 11 else "different",
                               private_symbol="another_symbol"))
            events.append(result(str(i), "error[E0001]: private problem"))
        events += [call("later", "agentgrep", query="private_symbol")]
        self.freeze(events)
        self.complete("C", [self.evidence("build", raw, tool="bash", raw=raw)])
        counts = self.report()["groups"]["digest/overall"]
        self.assertEqual(counts["next12.weak_lines"], 0)
        self.assertEqual(counts["next12.distinct_future_calls"], 12)
        self.assertEqual(counts["next12.repeated_exact_command"], 1)
        self.assertEqual(counts["tail.weak_lines"], 1)
        self.assertEqual(counts["tail.distinct_future_calls"], 13)

    def test_bad_join_unstaged_artifact_and_partial_archive(self):
        bad_sha = "f" * 64
        events = [
            call("dup", "agentgrep"), result("dup", self.raw), result("dup", self.raw) | {"id": "second-result"},
            call("missing", "agentgrep"),
            result("missing", f"[elided tool_result x; use read_result result:{bad_sha}]"),
            call("valid", "agentgrep"), result("valid", self.raw),
            call("badsha", "agentgrep"), result("badsha", self.raw),
            call("duplicate-selection", "agentgrep"), result("duplicate-selection", self.raw),
        ]
        self.freeze(events, partial=("unfinished",))
        self.complete("C", [self.evidence(key, self.raw) for key in
                            ("dup", "missing", "valid", "duplicate-selection", "duplicate-selection")] +
                      [self.evidence("badsha", self.raw, original_sha256=bad_sha)])
        report = self.report()
        self.assertEqual(report["exclusions"]["duplicate_call_or_result_id"], 1)
        self.assertEqual(report["exclusions"]["unstaged_artifact"], 1)
        self.assertEqual(report["exclusions"]["duplicate_selection_join_key"], 2)
        self.assertEqual(report["exclusions"]["original_sha_or_length_mismatch"], 1)
        self.assertEqual(report["groups"]["digest/overall"]["tail.incomplete_window"], 1)
        self.assertIsNone(report["groups"]["digest/overall"]["tail.covered_pct"])

    def test_tampered_selection_refuses_to_publish(self):
        self.freeze([call("search", "agentgrep"), result("search", self.raw)])
        run = self.complete("D", [self.evidence("search", self.raw)])
        put(run / "selections.jsonl", b"")
        self.assert_rejected()

    def assert_rejected(self):
        run = self.run_cli()
        self.assertEqual(run.returncode, 2, run.stderr)
        self.assertFalse((self.out / "quality.json").exists())

    def test_missing_primary_subset_refuses_to_publish(self):
        self.freeze([])
        (self.matrix / "D-dev-1" / "summary.json").unlink()
        self.assert_rejected()

    def test_changed_frozen_build_refuses_to_publish(self):
        self.freeze([])
        with self.candidate.open("a") as stream:
            stream.write("\n# changed build\n")
        self.assert_rejected()

    def test_changed_frozen_settings_refuses_to_publish(self):
        self.freeze([])
        put(self.root / "compaction.json", {"native_context": "off"})
        self.assert_rejected()

    def test_changed_source_refuses_to_publish(self):
        self.freeze([])
        put(self.snapshot / "sessions" / (self.sid + ".json"), {"messages": [call("extra", "bash")]})
        self.assert_rejected()

    def test_report_records_sealed_provenance_while_timing_is_pending(self):
        self.freeze([])
        report = self.report()
        inputs = report["inputs"]
        self.assertEqual(inputs["manifest_sha256"], digest(self.manifest.read_bytes()))
        self.assertEqual(inputs["plan_sha256"], digest((self.matrix / "plan.json").read_bytes()))
        self.assertEqual(inputs["builds"], {"base": digest(self.base.read_bytes()),
                                            "candidate": digest(self.candidate.read_bytes())})
        self.assertEqual(inputs["analysis"]["quality.py"], digest(Path(__file__).with_name("quality.py").read_bytes()))
        self.assertEqual(len(report["slots"]), len(matrix.ARMS))
        self.assertFalse((self.matrix / "A-timing-1").exists())

    def test_missing_header_opaque_view_and_tail_prose(self):
        events = [call("search", "agentgrep"), result("search", self.raw)]
        events.extend(call(str(i), "read_result", handle="result:" + "f" * 64) for i in range(12))
        events.append(dict(id="final", role="assistant",
                           content=[dict(type="text", text="The definition of private_symbol is relevant.")]))
        self.freeze(events)
        match = self.raw.splitlines()[3]
        self.complete("C", [self.evidence("search", [match])])
        self.complete("B", [self.evidence("search", "opaque changed preview")])
        report = self.report()
        stock = report["groups"]["digest/overall"]
        opaque = report["groups"]["links/overall"]
        self.assertEqual(stock["next12.weak_lines"], 0)
        self.assertEqual(stock["tail.headers_missing"], 1)
        self.assertEqual(stock["tail.display_mrr_lower"], 0.5)
        self.assertEqual(opaque["opaque_changed_view"], 1)
        self.assertEqual(opaque["tail.display_mrr_lower"], 0)
        self.assertEqual(opaque["tail.display_mrr_upper"], 1)
        self.assertEqual(opaque["tail.calls_with_unknown_display_rank"], 1)

    def test_pair_keeps_common_denominator_and_reports_first_stage_loss(self):
        keys = ("common", "fallback", "absent", "wrong")
        events = [event for key in keys for event in (call(key, "agentgrep"), result(key, self.raw))]
        events.append(call("read", "read", file_path="src/first.rs", start_line=10, end_line=10))
        self.freeze(events)
        self.complete("C", [self.evidence(key, self.raw) for key in keys])
        ranked = self.evidence("common", [self.raw.splitlines()[3]], spans=[])
        ranked["measurement"]["decision"]["effective"] = "lexical"
        self.complete("C-L", [ranked, self.evidence("fallback", self.raw),
                              self.evidence("wrong", self.raw, original_bytes=0)])
        pairs = {(pair["left"], pair["right"]): pair["groups"] for pair in self.report()["pairs"]}
        group = pairs["C", "C-L"]["overall"]
        self.assertEqual(group["assignments"]["observed_union_calls"], 4)
        self.assertEqual(group["assignments"]["valid_intersection_calls"], 2)
        self.assertEqual(group["missing"]["right"],
                         {"no_selection_record": 1, "original_sha_or_length_mismatch": 1})
        self.assertEqual(group["full"]["left"]["next12.weak_lines"], 4)
        self.assertEqual(group["full"]["right"]["next12.weak_lines"], 4)
        self.assertEqual(group["assignments"]["paired_activated_calls"], 1)
        self.assertEqual(group["assignments"]["right_activation_unconfirmed"], 1)
        self.assertEqual(group["paired_activated"]["right"]["next12.weak_lines"], 2)
        self.assertEqual(group["assignments"]["paired_changed_calls"], 1)
        self.assertEqual(pairs["C", "C-L"][f"tree:{self.alias}"], group)
        missing = pairs["C-L", "C-Q"]["overall"]
        self.assertEqual(missing["missing"]["right"]["no_selection_record"], 3)
        self.assertEqual(missing["full"]["left"], {})

    def test_nonprivate_output_rejected(self):
        self.freeze([call("search", "agentgrep"), result("search", self.raw)])
        self.out.mkdir()
        self.out.chmod(0o755)
        run = self.run_cli()
        self.assertEqual(run.returncode, 2)
        self.assertEqual(os.listdir(self.out), [])


if __name__ == "__main__":
    unittest.main()
