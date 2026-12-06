#!/usr/bin/env python3
"""Exercise a guarded bash call through the private daemon's local Desktop socket."""
import argparse
import importlib.util
import json
import pathlib
import subprocess
import tempfile
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=pathlib.Path)
    parser.add_argument("hook", type=pathlib.Path)
    parser.add_argument("--evidence", type=pathlib.Path, required=True)
    args = parser.parse_args()
    fixture_path = pathlib.Path(__file__).with_name("accept-mcp-typed.py")
    spec = importlib.util.spec_from_file_location("typed_fixture", fixture_path)
    fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixture)

    script = '''
const reason = "Remove only the named synthetic branch in this acceptance test.";
const results = [];
for (const [branch, justification] of [["allow-me", null], ["allow-me", reason], ["deny-me", reason]]) {
  const input = {command: "git branch -D " + branch, intent: "Exercise guarded git branch deletion"};
  if (justification) input.justification = justification;
  try { results.push(await tools.bash(input)); }
  catch (error) { results.push(String(error.message)); }
}
return results;
'''
    args.evidence.mkdir(parents=True)
    # Short private path to fit macOS' Unix socket path limit.
    with tempfile.TemporaryDirectory(prefix="guard-accept-", dir="/tmp") as directory:
        run = fixture.Run(args.binary, pathlib.Path(directory), "e2e", {}, script)
        work = run.root / "work"
        client = None
        try:
            def git(*command):
                return subprocess.run(["git", *command], cwd=work, env=run.env,
                                      check=True, text=True, capture_output=True).stdout

            git("init", "-q", "-b", "main")
            git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "--allow-empty", "-qm", "initial")
            for branch in ("allow-me", "deny-me"):
                git("branch", branch)
            (run.root / "jcode" / "config.toml").write_text(
                f"[hooks]\npre_tool = [{json.dumps(str(args.hook.resolve()))}]\n"
            )
            run.spawn("serve", "--socket", run.sock)
            fixture.wait_for(lambda: pathlib.Path(run.sock).is_socket(), "private daemon socket")
            client = fixture.Client(run.sock)
            client.send(type="subscribe", id=1, working_dir=str(work), client_name="jcode-desktop-panel/test")
            client.until(lambda e: e.get("type") == "done" and e.get("id") == 1, "subscribe")
            client.send(type="message", id=2, content="Use the fixture to run the guarded branch deletion.")
            for index, (branch, choice) in enumerate((("allow-me", "Allow once"), ("deny-me", "Deny"))):
                card = client.until(lambda e: e.get("type") == "ask_user_request", f"approval {branch}")
                assert card["kind"] == "hook_approval", card
                assert len(card["questions"]) == 1, card
                approval = card["questions"][0]["approval"]
                shown = approval["arguments"]
                assert approval["choices"] == ["deny", "allow_once"], approval
                assert shown["command"] == f"git branch -D {branch}", shown
                assert "git-guardrails" in shown["hook reason"], shown
                assert "synthetic branch" in shown["agent justification"], shown
                branches = git("branch", "--format=%(refname:short)").splitlines()
                assert branch in branches, branches
                assert ("allow-me" in branches) == (index == 0), branches
                client.send(type="ask_user_response", id=10 + index, request_id=card["request_id"],
                            response={"answers": [{"selected": [choice]}]})
            done = client.until(lambda e: e.get("type") == "tool_done" and e.get("name") == "codemode",
                                "tool results")
            assert "Re-issue this call" in done["output"], done
            assert "not approved and did not run" in done["output"], done
            assert len([e for e in client.seen if e.get("type") == "ask_user_request"]) == 2
            branches = git("branch", "--format=%(refname:short)").splitlines()
            assert sorted(branches) == ["deny-me", "main"], branches
            print("PASS: no card on default refusal, exact card per explicit request, allow deleted, deny retained")
        finally:
            if client is not None:
                (args.evidence / "socket-events.json").write_text(json.dumps(client.seen, indent=2))
                client.close()
            run.stop()
            daemon_log = run.root / "daemon.log"
            if daemon_log.exists():
                (args.evidence / "daemon.log").write_bytes(daemon_log.read_bytes())


if __name__ == "__main__":
    main()
