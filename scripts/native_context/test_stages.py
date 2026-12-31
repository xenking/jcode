"""The live-series join must be stricter than recognizing the answer in the transcript."""

import json
from pathlib import Path
import unittest
import uuid

import campaign
import p1_proof
import stage_grade
from stage_fixture import GROUPS, MODEL, artifacts, digest, prompts
from stages import plan


def fixture():
    originals, markers = artifacts(500)
    key = uuid.UUID(int=20)
    block, source = "fold:" + "a"*32, "event:3:seed"
    offer = dict(candidate=digest("range:early"), sources=[
        dict(digest=digest(originals[0]), source=digest(source))])
    offers = [dict(turn=n, session=digest("test"), groups=GROUPS, cold=bool(n),
                   projected=bool(n), candidates=[] if n else [offer]) for n in (0, 1)]
    tool = dict(action="fold", candidate="range:early", evidence=[source], summary="old")
    receipt = f"Context fold {block} deferred. Estimated tokens before 500 after 50. "
    receipt += "Applies at a safe rebuild after this tool group closes."
    original = json.dumps(dict(text=originals[0], source=source, redacted=False, offset=0, next=None))
    def identity(tool):
        return uuid.uuid5(key, "t"+tool).hex
    def rows(call, args, text):
        return [dict(type="tool_start", name="context", id=call),
                dict(type="tool_input", delta=json.dumps(args)),
                dict(type="tool_done", name="context", id=call, error=False, output=text)]
    def capture(n):
        after = n > 1
        visible = n > 3
        counts = [int(not after or visible)] + [1]*(GROUPS-1) + [int(not after or visible)]
        result = dict(kind="result", id=identity("restore"), counts=counts)
        seen = dict(block_id=block, tool_id=identity("fold"), summary_bytes=3, summary_counts=[0])
        message = dict(counts=counts, normalized_hash=digest("prefix"), signature=False,
                       tools=[result] if visible else [])
        attempt = f"probe-{n}"
        return [dict(event="request", attempt=attempt, fold_allowed=True, context_tool=True,
                     wire_counts=counts, logical_counts=counts[:], control_wire_counts=[1]*(GROUPS+1),
                     control_logical_counts=[1]*(GROUPS+1), messages=[message], folds=[seen] if n else [],
                     logical_bytes=7600, wire_bytes=8000, control_logical_bytes=8600,
                     control_wire_bytes=9000),
                dict(event="message_start", attempt=attempt, served_model=MODEL),
                dict(event="message_stop", attempt=attempt)]
    def turn(rows, wire):
        return dict(rows=rows, wire=wire, health={"resumed":True})
    turns = [turn(rows("fold", tool, receipt), capture(0) + capture(1)),
             turn([], capture(2)),
             turn(rows("restore", dict(action="restore", source=source), original), capture(3) + capture(4)),
             turn([], capture(5))]
    return dict(attempt="check", session="test", turns=turns, offers=offers, key=str(key),
                originals=originals, markers=markers, source_unchanged=True)


def grade(data):
    proof = stage_grade.join(**data)
    expect = dict(source_sha256=digest(data["originals"][0]), fact_sha256=digest(data["markers"][-1]))
    return p1_proof.validate(proof, expect, True, expected_attempt_id="check")["flags"]


class StagesTest(unittest.TestCase):
    def test_malformed_tool_stream_is_not_empty_success(self):
        delta = dict(type="tool_input", delta="invalid")
        self.assertIsNone(stage_grade.parsed_actions([delta]))
        self.assertIsNone(stage_grade.parsed_actions([
            dict(type="tool_start", id=1, name="read"), delta,
            dict(type="tool_done", id=1, name="read")]))
        self.assertEqual(stage_grade.parsed_actions([]), [])

    def test_overlap_preserves_errors_and_fails_closed(self):
        rows = [dict(type=event, id=i, name="read", error=event == "tool_done")
                for event in ("tool_start", "tool_done") for i in (1, 2)]
        result = stage_grade.summarize([dict(rows=rows, wire=[], health=dict(elapsed_ns=1))],
                                       dict(tag="ok", decision="yes", path="x"))
        self.assertEqual((result["tool_calls"], result["tool_errors"]), (2, 2))
        self.assertTrue(result["ambiguous_tools"])

    def test_paired_plans_and_no_hint_in_autonomous_prompt(self):
        rows = list(plan(Path(__file__), MODEL, False))
        self.assertEqual(len(rows), 4)
        campaign.validate_plan(dict(schema=campaign.PLAN_SCHEMA_VERSION, assignments=rows))
        self.assertEqual(len({campaign.pair_key(r) for r in rows}), 2)
        self.assertNotRegex(" ".join(prompts("autonomous")).lower(), "fold|restore|context|status")
        for row in rows:
            _, markers = artifacts(row["seed"])
            self.assertNotIn(markers[-1], " ".join(prompts(row["case"])))

    def test_additional_prose_around_the_answer_is_still_a_failure(self):
        expected = dict(tag="public-label", decision="defer", path="src/new.rs")
        for prefix, valid in (("", True), ("Example: ", False)):
            turns = [dict(rows=[dict(type="done", text=prefix + json.dumps(expected))],
                          health=dict(elapsed_ns=1), wire=[]) for _ in range(4)]
            result = stage_grade.summarize(turns, expected)
            self.assertEqual(result["answer_exact"], valid)
            self.assertEqual(result["embedded_match_count"], 1)
        self.assertEqual(sum(sum(r["budget"]["calls"]) for r in plan(Path(__file__), MODEL, False)), 40)

    def test_join_requires_live_result_not_just_a_correct_answer(self):
        self.assertTrue(all(grade(fixture()).values()))
        for defect in ("late_offer", "warm", "hypothetical", "visible", "foreign", "duplicate",
                       "warm_edit", "unpaired", "restore_only", "wrong_source", "lost_ending", "partial"):
            with self.subTest(defect=defect):
                data = fixture()
                first, cold, restore, final = data["turns"]
                if defect == "late_offer":
                    data["offers"][0]["turn"] = 1
                if defect == "warm":
                    data["offers"][1]["cold"] = False
                if defect == "hypothetical":
                    cold["wire"][0]["control_logical_counts"] = None
                if defect == "visible":
                    cold["wire"][0]["wire_counts"][-1] = 1
                if defect == "foreign":
                    data["offers"][0]["session"] = digest("other")
                if defect == "duplicate":
                    first["wire"] += first["wire"][:3]
                if defect == "warm_edit":
                    first["wire"][3]["messages"][0]["normalized_hash"] = digest("other")
                if defect == "unpaired":
                    cold["wire"][0]["folds"][0]["tool_id"] = "other"
                if defect == "restore_only":
                    restore["wire"][3]["messages"][0]["tools"] = []
                if defect == "wrong_source":
                    restore["rows"][1]["delta"] = '{"action":"restore","source":"other"}'
                if defect == "lost_ending":
                    final["wire"].pop()
                if defect == "partial":
                    data["source_unchanged"] = False
                flags = grade(data)
                self.assertTrue(flags["task_accepted"])
                self.assertFalse(flags["p1_proven"])
