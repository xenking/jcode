#!/usr/bin/env python3
"""Exercise the five-minute Code Mode handoff against a private MCP peer."""

import argparse
import pathlib
import re
import runpy
import tempfile


SCRIPTS = pathlib.Path(__file__).resolve().parent
SHARED = runpy.run_path(str(SCRIPTS / "accept-codemode-results.py"))
PEER = SCRIPTS / "fixtures" / "codemode_result_mcp.py"
CODE = 'const result = await tools.mcp__fixture__gitlab_api_get({path:"/user?delay=315"}); return result;'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=pathlib.Path)
    parser.add_argument("--baseline", action="store_true", help="expect the former foreground timeout error")
    args = parser.parse_args()

    def plan(outputs):
        if not outputs:
            return "codemode", {"code": CODE}
        if len(outputs) == 1 and (task := re.search(r"task_id: (\w+)", outputs[0])):
            return "bg", {"action": "wait", "task_id": task[1], "max_wait_seconds": 45,
                          "return_on_progress": False, "include_output_preview": True}
        return None

    with tempfile.TemporaryDirectory(prefix="cm-handoff-") as temp:
        peer = {"fixture": {"command": "python3", "args": ["-I", "-u", str(PEER)],
                            "shared": False, "timeout_secs": 360, "approval": "annotations"}}
        run_type = SHARED["Run"]
        run_type.__init__.__globals__["start_provider"] = SHARED["provider"]
        run = run_type(args.binary, pathlib.Path(temp), "handoff", peer, plan)
        try:
            result = run.cli("--socket", run.sock, "run", "prove handoff", timeout=400)
            assert result.returncode == 0, (result.stdout, result.stderr)
            outputs = run.handler.outputs
            if args.baseline:
                assert len(outputs) == 1 and "codemode timed out after 300s" in outputs[0], outputs
                print("Before: Code Mode returned the 300s timeout error without a bg handle.")
                return
            assert len(outputs) == 2, outputs
            assert "was moved to background automatically after 300 seconds" in outputs[0], outputs[0]
            assert '"username": "fixture"' in outputs[1] and "[1 tool call" in outputs[1], outputs[1]
            print("After: Code Mode moved to bg at 300s; bg wait returned the single, original script result.")
        finally:
            run.stop()


if __name__ == "__main__":
    main()
