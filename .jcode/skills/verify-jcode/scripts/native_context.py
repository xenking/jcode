"""Native context journey through the verifier's private tmux, daemon, and provider."""

import base64
import hashlib
import json
import re
import shutil
import sqlite3
import time
from pathlib import Path
from types import SimpleNamespace

MODES = {"A0": "off", "B": "links", "C": "digest", "D": "fold"}
DIGEST_MODES = {"C", "D"}
ERROR = "error[E0001]: fixture failed to compile"
SPOT = "fixture_source_marker"
DIGEST = re.compile(r"^Context digest \((\d+) bytes\): (result:[0-9a-f]{64})\. Use read_result\.$")
HANDLE = re.compile(r"result:([0-9a-f]{64})")


def elapsed_ms(start):
    return round((time.monotonic() - start) * 1000, 3)


def build_log(role):
    units = "".join(f"   Compiling fixture_unit_{i:04} v0.1.0 (/tmp/fixture/{i:04})\n"
                    for i in range(180))
    return units + (f"{ERROR}\n  --> src/item_abcd.rs:50:23\n"
                    f"   = note: verification id build_abcdef_{role}\n"
                    "error: could not compile fixture due to 1 previous error\n")


def guard_log():
    rows = [f"Legacy result threshold fixture row {i:04}. This text must remain retrievable.\n"
            for i in range(280)]
    rows.insert(140, "legacy_guard_middle_marker\n")
    return "".join(rows)


def prepare(root, variant):
    workspace = root / "workspace"
    for role in ("root", "worker"):
        (workspace / f"native-{role}.log").write_text(build_log(role))
    (workspace / "native-off-guard.log").write_text(guard_log())
    for number in range(9):
        source = f"// {SPOT}_{number}\n" + "".join(
            f"pub fn fixture_{number}_unit_{i:03}() -> (usize, usize) {{ ({i}, {i * i}) }}\n"
            for i in range(102))
        (workspace / f"native-source-{number}.rs").write_text(source)
    config = ('[agents]\nswarm_model = "openai-compatible:fake-model"\n'
              '[compaction]\ncache_ttl_secs = 1\nidle_precompact = false\n')
    if variant in MODES:
        config += f'native_context = "{MODES[variant]}"\n'
    (root / "data/config.toml").write_text(config)


def wire_result(records, call_id):
    for record in records:
        for message in record["messages"]:
            if message.get("role") == "tool" and message.get("tool_call_id") == call_id:
                return re.sub(r"^\[tool timing: [^\n]*\][ \n]", "", message["content"])
    return None


def normalized_wire(records, manifest, proof):
    roles = {"session": "coordinator", "worker_session": "worker"}
    replacements = {manifest["runtime"]: "<runtime>"}
    for key, role in roles.items():
        session = proof[key]
        replacements[session] = f"<{role}>"
        # Exact synthetic short names are used in the swarm notices.
        short_name = session.split("_")[1]
        replacements[f"Agent {short_name} finished their work"] = f"Agent <{role}> finished their work"
        replacements[f"DM from {short_name}:"] = f"DM from <{role}>:"
        replacements[f"direct swarm message from {short_name}."] = f"direct swarm message from <{role}>."
    for pair in proof["restarts"]:
        replacements[pair["before"]] = "<daemon>"
        replacements[pair["after"]] = "<daemon>"

    def normalize(value):
        if isinstance(value, dict):
            result = {key: normalize(item) for key, item in value.items()}
            content = result.get("content")
            if (result.get("role") == "user" and isinstance(content, str)
                    and content.startswith("<system-reminder>\n# Session Context\n")):
                version = manifest["binary_version"].removeprefix("jcode ")
                result["content"] = content.replace(f"\nJcode version: {version}\n",
                                                     "\nJcode version: <verified build>\n", 1)
            return result
        if isinstance(value, list):
            return [normalize(item) for item in value]
        if isinstance(value, str):
            for old, new in replacements.items():
                value = value.replace(old, new)
            value = re.sub(r"(?m)^Time: \d{2}:\d{2}:\d{2}$", "Time: <clock>", value)
            value = re.sub(r"(?m)^\[\d{4}-\d{2}-\d{2}T[\d:.]+Z\]", "[<timestamp>]", value)
            value = re.sub(r"^\[tool timing: [^\n]*\]", "[tool timing]", value)
        return value

    return [normalize({key: value for key, value in record.items() if key not in {"time", "wire_bytes", "wire_sha256"}})
            for record in records]


def stored_results(session, call_id):
    return [block for message in session["messages"] for block in message.get("content", [])
            if isinstance(block, dict) and block.get("tool_use_id") == call_id]


class Journey:
    def __init__(self, h, variant, helper):
        self.h = h
        self.variant = variant
        self.api = helper
        self.require = helper["require"]
        self.wait = helper["wait_for"]
        self.dump = helper["dump"]
        self.sid = h.observe("state")["remote_session_id"]
        self.worker = None
        self.proof = {"session": self.sid, "variant": variant, "stages": {}, "restarts": []}
        self.start = len(h.records())

    def stage(self, action, argument=None):
        marker = f"[e2e:native-context:{action}{':' + str(argument) if argument is not None else ''}]"
        start = len(self.h.records())
        self.h.send(marker)
        saved = self.h.persisted(self.sid, marker)
        self.h.idle()
        prefix = f"native-context-{action}" + (f"-{argument}" if argument is not None else "")
        self.dump(self.h.evidence / f"{prefix}-session.json", saved)
        records = [record for record in self.h.records()[start:] if record["agent"] and any(
            message.get("role") == "user" and marker in json.dumps(message.get("content"))
            for message in record["messages"])]
        self.require(records, f"{action} did not reach provider")
        self.proof["stages"][prefix] = len(records)
        return saved, records

    def workers(self):
        return {m["session_id"]: m for m in self.h.debug("swarm:members") if m["is_headless"]}

    def worker_stage(self, action, start):
        marker = f"[e2e:native-context:worker-{action}]"
        saved = self.h.persisted(self.worker, marker)
        self.wait(lambda: self.workers()[self.worker]["status"] == "ready", "native context worker ready")
        records = [record for record in self.h.records()[start:] if record["agent"] and any(
            message.get("role") == "user" and marker in json.dumps(message.get("content"))
            and f"[e2e:native-context:dm-{action}:" not in json.dumps(message.get("content"))
            for message in record["messages"])]
        self.require(records, f"worker {action} did not reach provider")
        self.dump(self.h.evidence / f"native-context-worker-{action}-session.json", saved)
        return saved, records

    def output(self, role, saved, records):
        call_id = f"native_{role}-build"
        projection = wire_result(records, call_id)
        original = (build_log(role) + "\n\nExit code: 101").encode()
        self.require(projection is not None, f"{role}: no Bash result reached provider")
        stored = stored_results(saved, call_id)
        self.require(len(stored) == 1, f"{role}: expected one persisted result for {call_id}")
        self.require(stored[0].get("is_error", False) is False,
                     f"{role}: command exit changed tool execution error flag")
        self.require(stored[0]["content"] == projection,
                     f"{role}: saved Bash result differs from the provider receipt")
        paired = [m for r in records for m in r["messages"]
                  if any(tool.get("id") == call_id and tool["function"]["name"] == "bash"
                         for tool in m.get("tool_calls", []))]
        timed = any(m.get("tool_call_id") == call_id and m.get("content", "").startswith("[tool timing: ")
                    for r in records for m in r["messages"])
        self.require(paired and timed, f"{role}: provider tool pairing or timing changed")
        if self.variant in DIGEST_MODES:
            match = HANDLE.search(projection)
            self.require(match and len(projection.encode()) < len(original), f"{role}: missing or oversized projection")
            sha = hashlib.sha256(original).hexdigest()
            self.require(match[1] == sha, f"{role}: handle differs from SHA-256 of full original")
            artifact = self.h.root / "data/session-tool-results" / saved["id"] / sha
            self.require(artifact.read_bytes() == original, f"{role}: independently read artifact changed")
            proof_file = self.h.evidence / f"native-context-{role}-original.bin"
            if not proof_file.exists():
                proof_file.write_bytes(artifact.read_bytes())
            self.proof[f"{role}_original_sha256"] = sha
            headline = DIGEST.fullmatch(projection.splitlines()[0])
            self.require(headline and int(headline[1]) == len(original),
                         f"{role}: invalid digest header")
            for detail in (ERROR, "src/item_abcd.rs:50:23", "could not compile", "exit code: 101"):
                self.require(detail.lower() in projection.lower(), f"{role}: digest lost {detail}")
        else:
            self.require(projection.encode() == original,
                         f"{role}: {self.variant} changed the normal inline Bash payload")
        return original

    def restored(self, role, step, records, original):
        if self.variant not in DIGEST_MODES:
            return
        data = bytearray()
        for offset in range(0, len(original), 4096):
            response = self.json_result(records, f"native_{role}-{step}_{offset}")
            self.require(response["offset"] == offset and response["encoding"] == "base64",
                         f"{role} {step}: invalid artifact page")
            page = base64.b64decode(response["data"], validate=True)
            self.require(len(page) == response["bytes"], f"{role} {step}: incorrect page size")
            data.extend(page)
            expected_next = offset + len(page)
            self.require(response["next_offset"] == (expected_next if expected_next < len(original) else None),
                         f"{role} {step}: incorrect pagination")
        self.require(data == original, f"{role} {step}: restored bytes differ from original")

    def json_result(self, records, call):
        result = wire_result(records, call)
        self.require(result is not None, f"No tool response reached provider for {call}")
        return json.loads(result)

    def restart(self):
        old = self.h.stop_daemon()
        self.h.tmux("kill-session", "-t", "verify")
        self.wait(lambda: not self.api["alive"](self.h.state["processes"]["tmux"]["pid"]),
                  "old terminal closed", 10)
        started = time.monotonic()
        replacement = self.h.start_replacement(old)
        replacement_ms = elapsed_ms(started)
        members = self.workers()
        self.require(set(members) == {self.worker} and members[self.worker]["status"] == "ready",
                     "Same headless worker must restore ready on the replacement daemon")
        resumed = time.monotonic()
        self.h.start_tui(resume=self.sid)
        resume_ms = elapsed_ms(resumed)
        self.h.doctor()
        current = self.h.observe("state")["remote_session_id"]
        self.require(current == self.sid, "TUI resumed a different session")
        self.proof["restarts"].append({"before": old, "after": replacement,
                                       "daemon_spawn_to_debug_ready_ms": replacement_ms,
                                       "tmux_resume_to_ready_ms": resume_ms})

    def budget(self):
        dbpath = self.h.root / "data/worker-budgets.sqlite3"
        self.require(dbpath.is_file(), "Worker budget ledger missing")
        with sqlite3.connect(f"file:{dbpath}?mode=ro", uri=True) as db:
            row = db.execute("SELECT state FROM worker_budgets WHERE session = ?", (self.worker,)).fetchone()
        self.require(row, "Worker budget row missing")
        return json.loads(row[0])

    def card(self, label, original):
        self.h.frame(label)
        history = self.h.observe("history")
        self.dump(self.h.evidence / f"{label}-history.json", history)
        self.require(any(original.decode() in row.get("content", "") for row in history),
                     "TUI tool card lost part of the original Bash result")

    def compare_off(self, baseline):
        wire = normalized_wire(self.h.records(), self.h.state, self.proof)
        self.dump(self.h.evidence / "native-context-normalized-wire.json", wire)
        files = [path.relative_to(self.h.root / "data").parts
                 for path in (self.h.root / "data").rglob("*") if path.is_file()]
        self.require(not any("native-context" in part or "native_context" in part
                             for parts in files for part in parts),
                     "Native context created a persistent index with the feature off")
        self.dump(self.h.evidence / "native-context-data-inventory.json", sorted(files))
        if self.variant == "A":
            return
        baseline = Path(baseline).resolve(strict=True)
        expected = json.loads((baseline / "native-context-normalized-wire.json").read_text())
        old = json.loads((baseline / "native-context.json").read_text())
        cleaned = json.loads((baseline / "cleanup.json").read_text())
        manifest = json.loads((baseline / "run.json").read_text())
        self.require(old["variant"] == "A" and old["status"] == "passed" and cleaned["runtime_removed"],
                     "A0 comparison requires completed and cleaned variant A evidence")
        self.require(len(wire) == len(expected),
                     f"A0 request count changed ({len(wire)} vs A {len(expected)})")
        for index, (actual, original) in enumerate(zip(wire, expected)):
            self.require(actual == original, f"A0 normalized wire differs from A at request {index}")
        self.proof["a0_wire_equal"] = len(wire)
        self.check_old_session(baseline, old, manifest)

    def check_old_session(self, baseline, old, manifest):
        sid = old["session"]
        self.require(re.fullmatch(r"session_[a-z0-9_]+", sid), "Invalid baseline session ID")
        old_root = Path(manifest["runtime"])
        self.require(old_root.parent in {Path("/tmp"), Path("/private/tmp")}
                     and old_root.name.startswith("jv-") and not old_root.exists(),
                     "Baseline runtime was not an isolated removed verifier directory")
        path = baseline / "sessions" / f"{sid}.json"
        saved = self.api["load_persisted"](path)
        workdir = Path(saved["working_dir"])
        self.require(workdir.resolve() == (old_root / "workspace").resolve(),
                     "Baseline session did not originate in the isolated workspace")
        self.require(saved["id"] == sid and stored_results(saved, "native_root-build"),
                     "Baseline session lacks the original tool result")
        old_ids = [message["id"] for message in saved["messages"]]
        self.h.tmux("kill-session", "-t", "verify")
        self.wait(lambda: not self.api["alive"](self.h.state["processes"]["tmux"]["pid"]),
                  "fresh A0 terminal closed", 10)
        for source in (path, path.with_suffix(".journal.jsonl")):
            if source.is_file():
                shutil.copyfile(source, self.h.root / "data/sessions" / source.name)
        started = time.monotonic()
        self.h.start_tui(resume=sid)
        self.proof["a0_legacy_tmux_resume_to_ready_ms"] = elapsed_ms(started)
        self.h.doctor()
        self.sid = sid
        resumed, records = self.stage("old-off-guard")
        self.require([m["id"] for m in resumed["messages"][:len(old_ids)]] == old_ids,
                     "Restoring A in A0 changed existing message IDs")
        self.require(wire_result(records, "native_root-build") == build_log("root") + "\n\nExit code: 101",
                     "Restoring A in A0 changed original history on the provider wire")
        self.require(not any(tool.get("function", {}).get("name") == "context"
                             for record in records for tool in record["tools"]),
                     "A0 old session exposed the experimental tool")
        self.proof["a0_old_session"] = sid

    def check_fold_projection(self, records, hidden):
        for record in records:
            flat = json.dumps(record["messages"])
            for number, original in self.seeds.items():
                call = f"native_seed_{number}"
                result = wire_result([record], call)
                expected = None if number in hidden else original
                self.require(result == expected, f"Fold projection changed source {number}")
                copies = flat.count(f"fixture_{number}_unit_101()")
                self.require(copies == int(expected is not None),
                             f"Fold projection leaked or duplicated full source {number}")

    def fold(self):
        self.seeds = {}
        self.folds = []
        for number in range(9):
            _, records = self.stage("seed", number)
            original = wire_result(records, f"native_seed_{number}")
            self.require(original and f"{SPOT}_{number}" in original and 5000 < len(original) < 16384,
                         f"Completed read group {number} lacks the full source fixture")
            self.seeds[number] = original
        self.require(any("Earlier completed tool groups may be folded." in str(m.get("content", ""))
                         for r in records for m in r["messages"]),
                     "No stage invitation reached the coordinator before manual status")
        _, status_wire = self.stage("status")
        self.require(self.json_result(status_wire, "native_status_status").get("candidates"),
                     "Context status did not show eligible completed groups")

        first = self.apply_fold("", "Reviewed the isolated Rust fixture sources.")
        self.proof["fold"] = first
        self.check_fold_restore(first)
        _, overlap = self.stage("fold-overlap")
        rejection = wire_result(overlap, "native_fold-overlap")
        self.require(rejection and ("fold range already acknowledged" in rejection
                                    or "unknown or stale fold candidate" in rejection),
                     f"Already-applied candidate did not receive a safe refusal: {rejection}")
        self.check_fold_projection(overlap, self.folds)
        second = self.apply_fold("-second", "Reviewed the second isolated Rust source.")
        self.proof["folds"] = [first, second]
        self.proof["fold_overlap_rejected"] = True
        self.check_fold_restore(second)

    def apply_fold(self, suffix, summary):
        _, fold_wire = self.stage(f"fold{suffix}")
        receipt = wire_result(fold_wire, f"native_fold{suffix}")
        match = re.fullmatch(r"Context fold (\S+) deferred\. Estimated tokens before (\d+) after (\d+)\."
                             r" Applies at a safe rebuild after this tool group closes\.", receipt or "")
        self.require(match and int(match[3]) < int(match[2]), f"Fold did not return a useful deferred receipt: {receipt}")
        block_id = match[1]
        self.check_fold_projection(fold_wire, self.folds)
        # Start the next user turn after the configured one-second cache TTL.
        time.sleep(1.25)
        action = f"applied{suffix}"
        applied_saved, applied_wire = self.stage(action)
        after = self.json_result(applied_wire, f"native_{action}_status")
        applied = [block for block in after["blocks"] if block.get("applied") is True]
        self.require(len(applied) == len(after["blocks"]) == len(self.folds) + 1
                     and any(block["id"] == block_id for block in applied),
                     "Context status did not report exactly the expected applied blocks")
        compressed = applied_wire[0]
        missing = [n for n in self.seeds if n not in self.folds
                   and wire_result([compressed], f"native_seed_{n}") is None]
        self.require(len(missing) == 1 and missing[0] < 7,
                     "Fold must hide one independent group and keep the two protected tail groups")
        self.folds.append(missing[0])
        self.check_fold_projection(applied_wire, self.folds)
        uncompressed = fold_wire[-1]
        before_size = len(json.dumps(uncompressed["messages"]).encode())
        after_size = len(json.dumps(compressed["messages"]).encode())
        self.require(after_size < before_size and compressed["wire_bytes"] < uncompressed["wire_bytes"],
                     "Applied fold did not shorten logical messages and serialized request")
        flat = json.dumps(compressed["messages"])
        self.require(summary in flat and block_id in flat, "Applied summary and block ID did not reach provider")
        number = missing[0]
        original = self.seeds[number]
        call = f"native_seed_{number}"
        blocks = stored_results(applied_saved, call)
        self.require(len(blocks) == 1 and blocks[0]["content"] == original,
                     "Fold changed the canonical source in snapshot and journal")
        _, search = self.stage(f"search{suffix}", number)
        hits = self.json_result(search, f"native_search{suffix}")["matches"]
        self.require(len(hits) == 1 and f"{SPOT}_{number}" in hits[0]["excerpt"]
                     and isinstance(hits[0]["offset"], int),
                     "Search did not identify the original source after fold")
        return {"block": block_id, "source": hits[0]["source"].removesuffix("#0"), "seed": number, "suffix": suffix,
                "summary": summary, "wire_bytes_before": before_size, "wire_bytes_after": after_size}

    def check_fold_restore(self, fold, step=None):
        action = f"restore{'-' + step if step else ''}{fold['suffix']}"
        saved, records = self.stage(action, fold["block"])
        page = self.json_result(records, f"native_{action}")
        original = self.seeds[fold["seed"]]
        self.require(page["source"] == fold["source"] and page["sources"] == [fold["source"]]
                     and page["offset"] == 0 and page["next"] == 4096
                     and page["bytes"] == len(original.encode()) and page["text"] == original[:4096],
                     "Selected block did not return the authorized source and exact original excerpt")
        self.check_fold_projection(records, self.folds)
        blocks = stored_results(saved, f"native_seed_{fold['seed']}")
        self.require(len(blocks) == 1 and blocks[0]["content"] == original,
                     "Canonical source changed after restoring an excerpt")

    def worker_lookup(self, original):
        start = len(self.h.records())
        self.stage("dm-lookup", self.worker)
        _, records = self.worker_stage("lookup", start)
        self.require(len(records) == 4, "Expected one worker search, restore and isolation check")
        own = self.json_result(records, "native_worker_search")
        self.require(len(own["matches"]) == 1, "Worker lost its diagnostic or indexed a retrieved copy")
        hit = own["matches"][0]
        self.require("verification id build_abcdef_worker" in hit["excerpt"], "Wrong worker excerpt")
        page = self.json_result(records, "native_worker_restore")
        self.require(page["source"] == hit["source"] and page["offset"] == hit["offset"]
                     and page["text"].encode() == original[hit["offset"]:] and page["next"] is None,
                     "Worker could not restore exact diagnostic bytes at the search offset")
        parent = self.json_result(records, "native_worker_parent")
        self.require(parent["matches"] == [] and not parent.get("next"),
                     "Worker search crossed the parent session boundary")
        self.proof["worker_lookup"] = {"own": 1, "parent": 0, "restored_bytes": len(page["text"].encode())}
        if self.variant == "D":
            _, foreign_wire = self.stage("foreign-source", hit["source"])
            refusal = wire_result(foreign_wire, "native_foreign-source")
            self.require(refusal and "stale or inaccessible source" in refusal,
                         "Foreign worker source was accessible to the coordinator")
            self.check_fold_projection(foreign_wire, self.folds)
            self.proof["foreign_source_rejected"] = True

    def run(self):
        self.h.frame("native-context-before")
        root_saved, root_wire = self.stage("root-build")
        root_original = self.output("root", root_saved, root_wire)
        self.restored("root", "original", root_wire, root_original)
        self.card("native-context-root-card", root_original)
        worker_start = len(self.h.records())
        self.stage("spawn")
        self.worker = self.wait(lambda: next(iter(self.workers()), None), "native context worker spawned")
        worker_saved, worker_wire = self.worker_stage("build", worker_start)
        self.require(worker_saved.get("agent_profile") == "task" and worker_saved.get("parent_id") == self.sid,
                     "The daemon-owned worker did not use its assigned task profile")
        worker_original = self.output("worker", worker_saved, worker_wire)
        self.restored("worker", "original", worker_wire, worker_original)
        self.proof["worker_session"] = self.worker
        budget_before = self.budget()
        self.dump(self.h.evidence / "native-context-worker-budget-before.json", budget_before)
        calls_per_read = 3 if self.variant in DIGEST_MODES else 0
        self.require(budget_before["usage"]["tool_calls"] == 1 + calls_per_read,
                     "Worker budget did not account for Bash and the retrieval pages")
        self.require(len(worker_wire) == 2 + calls_per_read,
                     "Unexpected extra worker provider request in the original turn")

        if self.variant == "D":
            self.fold()
        elif self.variant in {"A", "A0", "B"}:
            _, records = self.stage("off-guard")
            receipt = wire_result(records, "native_off_guard")
            match = HANDLE.search(receipt or "")
            self.require(match and receipt.startswith("Result stored"),
                         "Existing large-result guard did not return its original handle")
            sha = match[1]
            artifact = (self.h.root / "data/session-tool-results" / self.sid / sha).read_bytes()
            self.require(artifact.startswith(guard_log().encode()) and hashlib.sha256(artifact).hexdigest() == sha,
                         "Legacy guard artifact differs from the original result")
            result = self.json_result(records, "native_off_guard_read")
            self.require(any("legacy_guard_middle_marker" in str(item) for item in result["items"]),
                         "Production read_result could not reopen the legacy guard artifact")
            self.proof["legacy_guard_sha256"] = sha
        for step in ("again", "last"):
            self.restart()
            root_saved, root_wire = self.stage(f"root-{step}")
            self.output("root", root_saved, root_wire)
            self.restored("root", step, root_wire, root_original)
            worker_start = len(self.h.records())
            wake_started = time.monotonic()
            self.stage(f"dm-{step}", self.worker)
            worker_saved, worker_wire = self.worker_stage(step, worker_start)
            self.proof["restarts"][-1]["worker_dm_to_ready_ms"] = elapsed_ms(wake_started)
            self.output("worker", worker_saved, worker_wire)
            self.restored("worker", step, worker_wire, worker_original)
            self.require(len(worker_wire) == 1 + calls_per_read,
                         "Unexpected extra worker inference during artifact recovery")
            if self.variant == "D":
                for fold in self.proof["folds"]:
                    self.check_fold_restore(fold, step)
        navigation = self.variant in {"B", "C", "D"}
        if navigation:
            self.worker_lookup(worker_original)
        budget_after = self.budget()
        self.dump(self.h.evidence / "native-context-worker-budget-after.json", budget_after)
        self.require(budget_after["usage"]["tool_calls"] == 1 + 3 * calls_per_read + 3 * int(navigation),
                     "Worker budget changed unexpectedly across restart and artifact reads")
        self.require(budget_after["limits"] == budget_before["limits"], "Worker budget limits changed on restart")
        self.card("native-context-root-card-resumed", root_original)
        def check_schema(records, expected):
            schemas = [schema["function"] for record in records for schema in record["tools"]
                       if schema.get("function", {}).get("name") == "context"]
            self.require(bool(schemas) == bool(expected), "Context tool exposure differs from the selected mode")
            for schema in schemas:
                actions = schema["parameters"]["properties"]["action"]["enum"]
                self.require(set(actions) == expected, f"Unexpected context actions advertised: {actions}")

        lookup = {"status", "search", "restore"} if self.variant in MODES and self.variant != "A0" else set()
        check_schema(root_wire, lookup | ({"fold"} if self.variant == "D" else set()))
        check_schema(worker_wire, lookup)
        def hint_count(saved):
            return sum("Earlier completed tool groups may be folded." in block.get("text", "")
                       for row in saved["messages"] for block in row["content"] if block.get("type") == "text")
        root_hints, worker_hints = hint_count(root_saved), hint_count(worker_saved)
        self.require(root_hints == int(self.variant == "D") and not worker_hints,
                     f"Unexpected stage invitations (root {root_hints}, worker {worker_hints})")
        self.proof["hints"] = {"root": root_hints, "worker": worker_hints}

        for role in ("root", "worker"):
            marker = self.h.root / "workspace" / f"native-{role}.count"
            self.require(marker.read_text() == "executed\n", f"{role}: action reran during recovery")
            (self.h.evidence / marker.name).write_bytes(marker.read_bytes())
        self.h.frame("native-context-after")
        return self.proof


def run(args, api):
    evidence = Path(args.evidence).resolve()
    h = None
    journey = None
    result = {"variant": args.variant, "status": "failed"}
    api["require"](args.variant != "A0" or args.baseline_evidence,
                   "A0 requires --baseline-evidence from an A journey")
    api["require"](not evidence.exists(), "Native context requires a new evidence directory")
    try:
        started = time.monotonic()
        api["launch"](SimpleNamespace(binary=args.binary, evidence=evidence, cols=160, rows=48,
                                     loopback_exec_worker=False),
                      prepare_workspace=lambda root: prepare(root, args.variant))
        result["fixture_launch_to_ready_ms"] = elapsed_ms(started)
        h = api["Harness"](evidence)
        journey = Journey(h, args.variant, api)
        result.update(journey.run())
        if args.variant in {"A", "A0"}:
            journey.compare_off(args.baseline_evidence)
            result.update(journey.proof)
        result["status"] = "passed"
        return result
    except BaseException as error:
        result["error"] = str(error)
        if journey:
            result.update(journey.proof)
        raise
    finally:
        if h:
            try:
                h.cleanup()
            except BaseException as error:
                result.update(status="failed", cleanup_error=str(error))
                raise
            finally:
                api["dump"](evidence / "native-context.json", result)
