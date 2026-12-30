import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import cycles
from corpus import dump, sha


def record(call, payload, schemas, *, others=(), count=10):
    row = dict(role="tool", tool_call_id=call, content=f"[tool timing: test duration=5ms]\n{payload}")
    return dict(agent=True, messages=[row, *others], tools=schemas,
                wire_bytes=count, wire_sha256="a" * 64)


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
            proof["fold"] = dict(wire_bytes_before=10, wire_bytes_after=5)
            seeds = [dict(role="tool", tool_call_id=f"native_seed_{i}", content="seed") for i in range(9)]
            records.extend([record("native_fold", "deferred", schemas, others=seeds, count=100),
                            record("native_fold", "applied", schemas, count=50)])
            records.extend(record(key, "restored", schemas)
                           for key in ("native_restore", "native_restore_2", "native_worker_restore"))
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
        self.assertEqual(report["paired_deltas"]["A->D"]["all_measured_bytes"]["median"], 190)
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
