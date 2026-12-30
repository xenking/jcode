"""Synthetic controls for the private measurement boundary."""

import json
import os
from pathlib import Path
import sqlite3
import tempfile
import time
import tomllib
import unittest

from cases import materialize
from corpus import dump, identity, sha, stable_copy
from history import audit
from live import grade, order
from runner import MODES, controls, read_manifest, settings, stage


class Controls(unittest.TestCase):
    def test_nested_model_and_provider_overrides_roundtrip(self):
        config = dict(providers={"openai": dict(reactive_threshold=0.8)},
                      models={"x.*": dict(max_context_tokens=21000)})
        for mode in MODES.values():
            value = tomllib.loads(settings(config, mode))["compaction"]
            self.assertEqual(value.pop("native_context", "off"), mode)
            self.assertEqual(config, value)
        self.assertNotIn("native_context", settings(dict(native_context="fold"), "off"))

    def test_negative_controls(self):
        self.assertCountEqual(controls()["rejected"], ["missing_fact", "wrong_action_sequence", "changed_prefix"])

    def test_no_private_case_material_passes_into_trial(self):
        case = dict(kind="superseded", tag="0123456789", error="E0001", line=1, col=2, target=8192,
                    command="no-copy", freeform="no-copy", tree="no-copy")
        _, _, _, expected = materialize(case)
        self.assertNotIn("no-copy", json.dumps(materialize(case)))
        self.assertEqual("defer", expected["decision"])
        self.assertNotEqual(expected["current"], expected["original"].split(":")[0])
        with self.assertRaises(ValueError):
            materialize(dict(case, tag="0123456789/no-copy"))

    def test_trial_order_and_strict_grading(self):
        plan = list(order([1, 2, 3]))
        self.assertEqual(len({k for k, _, _ in plan}), 30)
        self.assertEqual(plan[0][-1], "A")
        self.assertNotEqual(plan[0][-1], plan[15][-1])
        correct = dict(id="build_0", decision="defer", current="b", original="a:1:2", error="E0001")
        answer = dict(type="done", text=json.dumps(correct))
        self.assertTrue(grade([answer], {}, correct, False)["accepted"])
        self.assertFalse(grade([answer], {}, correct, True)["accepted"])
        self.assertFalse(grade([answer], {"stop": "timeout"}, correct, False)["accepted"])
        self.assertFalse(grade([dict(answer, text=json.dumps(dict(correct, decision="keep")))],
                               {}, correct, False)["accepted"])
        pair = [dict(type="tool_start", name="read_result"),
                dict(type="tool_done", name="read_result", output="build_0")]
        self.assertTrue(grade(pair + [answer], {}, correct, True)["accepted"])
        self.assertFalse(grade(pair + [dict(type="tool_start", name="bash"), answer], {}, correct, True)["accepted"])

    def test_ledger_does_not_add_cache_write_twice(self):
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.executescript("""
          CREATE TABLE requests(request_id,session_id,model,cached_input,uncached_input,output);
          CREATE TABLE request_stats(request_id,cache_write,cost_micros,estimated_cost);
          CREATE TABLE unknown_attempts(session_id,model);
          INSERT INTO requests VALUES (1,1,'secret-route',8,7,4);
          INSERT INTO requests VALUES (2,1,'secret-route',1,1,1);
          INSERT INTO request_stats VALUES (1,5,3,1);
          INSERT INTO unknown_attempts VALUES (1,'secret-route');
        """)
        result = audit(db, [dict(id=1, role="main")])
        self.assertNotIn("secret-route", json.dumps(result))
        t = result["totals"]
        self.assertEqual((t["attempts"], t["input"], t["cache_write"], t["unpriced_attempts"]), (3, 17, 5, 2))
        self.assertEqual(t["api_equivalent_micros"], 3)
        self.assertEqual(t["metered_micros"], 0)

    def test_reject_duplicated_ledger_stats(self):
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.executescript("""
          CREATE TABLE requests(request_id,session_id,model,cached_input,uncached_input,output);
          CREATE TABLE request_stats(request_id,cache_write,cost_micros,estimated_cost);
          INSERT INTO requests VALUES (1,1,'fixture',1,1,1);
          INSERT INTO request_stats VALUES (1,5,3,1);
          INSERT INTO request_stats VALUES (1,5,3,1);
        """)
        with self.assertRaises(ValueError):
            audit(db, [dict(id=1, role="main")])


class Snapshot(unittest.TestCase):
    def setUp(self):
        base = tempfile.TemporaryDirectory()
        self.addCleanup(base.cleanup)
        self.dir = Path(base.name).resolve()
        self.source = self.dir / "test-home"
        self.corpus = self.dir / "snapshot"
        self.corpus.mkdir()
        self.sid = "session_fixture"
        self.snapshot = self.source / "sessions/session_fixture.json"
        self.snapshot.parent.mkdir(parents=True)
        self.snapshot.write_text("{}")
        self.journal = self.source / "sessions/session_fixture.journal.jsonl"
        self.journal.write_text("{}\n{")

    def test_metadata_and_source_races(self):
        version = identity(self.snapshot), identity(self.journal)
        self.snapshot.write_text('{"changed":true}')
        with self.assertRaisesRegex(ValueError, "metadata_changed"):
            stable_copy(self.source, self.corpus, self.sid, time.time()+60, version)
        with self.assertRaisesRegex(ValueError, "changed_after_cutoff"):
            stable_copy(self.source, self.corpus, self.sid, time.time()-60)

    def test_symlink_cannot_escape(self):
        self.snapshot.unlink()
        self.snapshot.symlink_to(self.journal)
        with self.assertRaisesRegex(ValueError, "non_regular_file"):
            stable_copy(self.source, self.corpus, self.sid, time.time()+60)

    def test_journal_tail_and_copy_integrity(self):
        info, _, _ = stable_copy(self.source, self.corpus, self.sid, time.time()+60)
        self.assertEqual(info[1]["records"], 1)
        self.assertEqual(info[1]["complete_end"], 3)
        self.assertEqual(info[1]["sha256"], sha(self.journal))
        sample = dict(id=self.sid, alias="0"*20, tree="0"*20, role="main", profile="default",
                      family="unknown", split="dev", files=info)
        path = self.dir / "manifest.json"
        dump(path, dict(version=3, extra={}, sessions=[sample]))
        path.chmod(0o600)
        read_manifest(path)
        dest = Path(stage(sample, self.dir / "copy", self.corpus)["file"])
        dest.write_text("mutated")
        read_manifest(path)
        self.assertEqual(self.snapshot.read_text(), "{}")
        (self.corpus / info[1]["path"]).write_text("bad")
        with self.assertRaises(ValueError):
            read_manifest(path)

    def test_frozen_settings_are_checked_before_replay(self):
        file = self.dir / "compaction.json"
        file.write_text("{}")
        path = self.dir / "manifest.json"
        sample = dict(id=self.sid, alias="0"*20, tree="0"*20, split="dev", files=[])
        dump(path, dict(version=3, extra={}, sessions=[sample], compaction_sha256=sha(file)))
        path.chmod(0o600)
        read_manifest(path)
        file.write_text('{"cache_ttl_secs": 1}')
        with self.assertRaisesRegex(ValueError, "changed compaction settings"):
            read_manifest(path)


if __name__ == "__main__":
    unittest.main()
