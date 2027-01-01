import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import cycles
from wire import fold_summary
from corpus import dump, sha


def record(call, payload, schemas, *, others=(), count=10):
    row = dict(role="tool", tool_call_id=call, content=f"[tool timing: test duration=5ms]\n{payload}")
    return dict(agent=True, messages=[row, *others], tools=schemas,
                wire_bytes=count, wire_sha256="a" * 64)


def fold_fixture(schemas):
    folds = [dict(block=f"fold:{suffix or 'first'}", source=f"event:{i}", seed=i,
                  suffix=suffix, summary=f"fold summary {i}")
             for i, suffix in enumerate(("", "-second"))]
    seeds = [f"{str(i) * 5000} fixture_{i}_unit_101()" for i in range(9)]
    history = [dict(role="tool", tool_call_id=f"native_seed_{i}", content=text)
               for i, text in enumerate(seeds)]

    def exchange(call, args, response):
        tool = dict(id=call, function=dict(name="context", arguments=json.dumps(args)))
        return [dict(role="assistant", tool_calls=[tool]), record(call, response, schemas)["messages"][0]]

    def fold_args(fold):
        return dict(action="fold", candidate=f"range:{fold['seed']}", evidence=[fold["source"]],
                    summary=fold["summary"])

    def restore_rows(fold, phase=""):
        text = seeds[fold["seed"]]
        source = fold["source"]
        return exchange(f"native_restore{phase}{fold['suffix']}", dict(action="restore", source=fold["block"]),
                        json.dumps(dict(source=source, sources=[source], offset=0, next=4096,
                                        bytes=len(text), text=text[:4096])))

    def wire_row(rows, count):
        return dict(agent=True, messages=rows.copy(), tools=schemas, wire_bytes=count, wire_sha256="a" * 64)

    records = []
    blocks = []
    for fold in folds:
        suffix, source = fold["suffix"], fold["source"]
        offer = dict(candidate=f"range:{fold['seed']}", sources=[source])
        history += exchange(f"native_fold{suffix}_status", dict(action="status"), json.dumps(dict(candidates=[offer])))
        history += exchange(f"native_fold{suffix}", fold_args(fold), f"Context fold {fold['block']} deferred.")
        records.append(wire_row(history, 100))
        history = [row for row in history if row.get("tool_call_id") != f"native_seed_{fold['seed']}"]
        history.append(dict(role="user", content=f"[e2e:native-context:applied{suffix}]"))
        records.append(wire_row(history, 50))
        blocks.append(dict(id=fold["block"], applied=True))
        history += exchange(f"native_applied{suffix}_status", dict(action="status"), json.dumps(dict(blocks=blocks)))
        records.append(wire_row(history, 50))
        history += restore_rows(fold)
        records.append(wire_row(history, 50))
        if not suffix:
            history += exchange("native_fold-overlap", fold_args(fold), "fold range already acknowledged")
            records.append(wire_row(history, 50))
    for phase in ("-again", "-last"):
        for fold in folds:
            history += restore_rows(fold, phase)
            records.append(wire_row(history, 50))
    records.append(wire_row(exchange("native_worker_restore", dict(action="restore", source="event:worker"),
                                     json.dumps(dict(source="event:worker"))), 10))
    history += exchange("native_foreign-source", dict(action="restore", source="event:worker"),
                        "stale or inaccessible source")
    records.append(wire_row(history, 50))
    return folds, records


class FoldWireTest(unittest.TestCase):
    def test_requires_independent_blocks_and_observed_restore_results(self):
        for defect in ("one block", "foreign source accepted", "wrong restore bytes", "duplicated source"):
            with self.subTest(defect=defect):
                folds, records = fold_fixture([])
                self.assertEqual(fold_summary(records, {"folds": folds})["groups_removed"], 2)
                if defect == "one block":
                    folds.pop()
                elif defect == "foreign source accepted":
                    records[-1]["messages"][-1]["content"] = "source text"
                elif defect == "wrong restore bytes":
                    for row in records[-1]["messages"]:
                        if row.get("tool_call_id") == "native_restore-last-second":
                            row["content"] = row["content"].replace('"text": "1', '"text": "2')
                else:
                    records[-1]["messages"].append(dict(role="user", content="fixture_0_unit_101()"))
                with self.assertRaises(ValueError):
                    fold_summary(records, {"folds": folds})


class CyclesTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.base = self.root / "base"
        self.base.write_bytes(b"base")
        self.binary = self.root / "candidate"
        self.binary.write_bytes(b"candidate")
        self.launches = []
        self.failed = None

    def verifier(self, command, _log, _stop, _lock):
        arg = lambda flag: command[command.index(flag) + 1]
        evidence = arg("--evidence")
        arm = arg("--variant")
        baseline = arg("--baseline-evidence") if "--baseline-evidence" in command else None
        self.launches.append((evidence.parent.name, arm, baseline))
        if (evidence.parent.name, arm) == self.failed:
            return 1

        evidence.mkdir()
        runtime = evidence / "removed-runtime"
        dump(evidence / "run.json", dict(binary_sha256=sha(arg("--binary")),
                                        provider_sha256=sha(cycles.PROVIDER),
                                        evidence=str(evidence), runtime=str(runtime)))
        dump(evidence / "cleanup.json", dict(status="cleaned", runtime_removed=True,
                                            evidence=str(evidence)))
        proof = dict(status="passed", variant=arm, session=f"{evidence.parent.name}-session",
                     fixture_launch_to_ready_ms=3, restarts=[
                         {key: value for key in cycles.RESTART_METRICS} for value in (2, 8)])
        source = sha(self.base)
        schemas = [] if arm in ("A", "A0") else [{"function": {"name": "context"}}]
        digest = arm in ("C", "D")
        payload = f"Context digest (4 bytes): {source}" if digest else "base"
        proof.update(root_original_sha256=source, worker_original_sha256=source)
        records = [record(f"native_{role}-build", payload, schemas) for role in ("root", "worker")]
        if arm in ("A", "A0"):
            dump(evidence / cycles.OFF_WIRE, ["normalized"])
        if arm == "A0":
            proof.update(a0_wire_equal=2, a0_old_session=cycles.read(baseline / "native-context.json")["session"])
        if arm in ("B", "C", "D"):
            proof["worker_lookup"] = dict(own=1, parent=0, restored_bytes=4)
            records.append(record("native_search", "found", schemas))
        if arm == "D":
            folds, fold_records = fold_fixture(schemas)
            proof["folds"] = folds
            records.extend(fold_records)
        dump(evidence / "native-context.json", proof)
        (evidence / "provider.jsonl").write_text("".join(json.dumps(row) + "\n" for row in records))
        return 0

    def run_cycles(self, interrupted=None):
        with patch.object(cycles, "execute", self.verifier):
            return cycles.run(self.root, self.base, self.binary, interrupted or [])

    def test_rotations_and_paired_statistics(self):
        self.assertEqual(self.run_cycles(), 0)
        self.assertEqual([" ".join(arm for name, arm, _ in self.launches if name == group)
                          for group in ("warmup", *(f"cycle-{i}" for i in range(1, 6)))], [
                              "A A0 B C D", "A0 B C D A", "B C D A A0",
                              "C D A A0 B", "D A A0 B C", "A A0 B C D"])
        self.assertEqual(self.launches[5][2], self.root / "warmup/A")
        self.assertEqual(cycles.read(self.root / "cycle-2/A0.intent.json")["baseline"],
                         str(self.root / "cycle-2/A"))
        report = cycles.read(self.root / "summary.json")
        self.assertTrue(report["complete"])
        self.assertEqual(report["distributions"]["B"]["worker_dm_to_ready_ms"],
                         dict(n=5, minimum=5, maximum=5, p95=5, median=5))
        self.assertEqual(report["paired_deltas"]["B->C"]["search_ms"]["n"], 5)
        self.assertNotIn("search_ms", report["paired_deltas"]["A->B"])
        self.assertEqual(report["paired_deltas"]["A->D"]["all_measured_bytes"]["median"],
                         10 + sum(record["wire_bytes"] for record in fold_fixture([])[1]))
        self.assertEqual(self.run_cycles(), 0)
        self.assertEqual(len(self.launches), 30)

    def test_failure_keeps_attempt_and_is_not_retried(self):
        self.failed = ("cycle-2", "A")
        self.assertEqual(self.run_cycles(), 1)
        self.assertEqual(len(self.launches), 30)
        self.assertEqual(cycles.read(self.root / "cycle-2/A.result.json")["exit_code"], 1)
        self.assertEqual(cycles.read(self.root / "cycle-2/A0.intent.json")["baseline"],
                         str(self.root / "cycle-1/A"))
        report, = self.root.glob("summary-*.json")
        self.assertEqual(cycles.read(report)["distributions"]["D"]["fixture_launch_ms"]["n"], 4)
        self.assertEqual(self.run_cycles(), 1)
        self.assertEqual(len(self.launches), 30)
        self.binary.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "inputs changed"):
            self.run_cycles()

    def test_resume_after_interruption(self):
        stop = []

        def interrupt(command, log, signal_state, lock):
            result = self.verifier(command, log, signal_state, lock)
            signal_state.append(cycles.signal.SIGTERM)
            return result

        with patch.object(cycles, "execute", interrupt):
            self.assertEqual(cycles.run(self.root, self.base, self.binary, stop), 143)
        self.assertEqual(len(self.launches), 1)
        self.assertEqual(cycles.read(self.root / "warmup/A.result.json")["status"], "interrupted")
        self.assertEqual(self.run_cycles(), 1)
        self.assertEqual(len(self.launches), 28)
        self.assertEqual(cycles.read(self.root / "warmup/A0.result.json")["status"], "failed")

    def test_resumed_evidence_must_match_receipt(self):
        self.assertEqual(self.run_cycles(), 0)
        proof = self.root / "cycle-5/B/native-context.json"
        altered = cycles.read(proof)
        altered["fixture_launch_to_ready_ms"] = 10
        proof.write_text(json.dumps(altered))
        with self.assertRaisesRegex(ValueError, "Evidence changed"):
            self.run_cycles()
        self.assertEqual(len(self.launches), 30)

    def test_execute_forwards_termination_to_child(self):
        class WaitForChild(subprocess.Popen):
            def wait(self, timeout=None):
                if not stop and timeout == 0.25:
                    stop.append(cycles.signal.SIGTERM)
                    raise subprocess.TimeoutExpired(self.args, timeout)
                return super().wait(timeout)

        stop = []
        with (self.root / "fake-lock").open("ab") as lock:
            with patch.object(cycles.subprocess, "Popen", WaitForChild):
                code = cycles.execute([sys.executable, "-c", "import time; time.sleep(30)"],
                                      self.root / "child.log", stop, lock.fileno())
        self.assertEqual(code, -cycles.signal.SIGTERM)


if __name__ == "__main__":
    unittest.main()
