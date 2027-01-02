import { test } from "node:test";
import assert from "node:assert/strict";
import {
  JcodeClient, PROJECT_MCP, SESSION_FILE_REPLACE, SESSION_GIT_HEAD, SESSION_GIT_VIEW, SESSION_GIT_INDEX,
  type SessionGitAction, type SessionGitResult,
} from "../dist/index.js";
import { startMockHarness } from "./mock-harness.ts";

test("workspace operations need explicit capabilities and a matching HEAD", async (t) => {
  for (const enabled of [false, true]) {
    const edits: (string | undefined)[] = [];
    let requests = 0;
    const server = await startMockHarness({
      capabilities: enabled ? [SESSION_GIT_HEAD, SESSION_FILE_REPLACE] : [],
      onRequest(request, send) {
        requests++;
        if (request.req === "replace_session_file") {
          assert.equal(request.path, "src/lib.rs");
          assert.equal(request.expected_sha256, "a".repeat(64));
          edits.push(request.content);
          send({ v: 1, reply_to: request.id, ev: "ok" });
        } else {
          send({ v: 1, reply_to: request.id, ev: "session_git_head", session_id: "s1",
            branch: "feature/demo", head: "a".repeat(40) });
        }
      },
    });
    t.after(() => server.close());
    const client = await JcodeClient.connect({ socketPath: server.socketPath });
    t.after(() => client.close());
    const probe = () => client.replaceSessionFile("s1", "src/lib.rs", "a".repeat(64));
    if (!enabled) {
      await assert.rejects(client.sessionGitHead("s1"), /unavailable/);
      await assert.rejects(probe(), /not enabled/);
      assert.equal(requests, 0);
      continue;
    }
    await assert.rejects(client.sessionGitHead("s2"), /Invalid/);
    assert.deepEqual(await client.sessionGitHead("s1"), { branch: "feature/demo", head: "a".repeat(40) });
    await probe();
    await client.replaceSessionFile("s1", "src/lib.rs", "a".repeat(64), "");
    assert.deepEqual(edits, [undefined, ""]);
  }
});

test("sessionGit checks both grants before sending a mutation", async (t) => {
  const head = "a".repeat(40);
  const stage: SessionGitAction = { kind: "stage", status: "??", path: "--new", expected_head: head };
  for (const capabilities of [[], [SESSION_GIT_INDEX], [SESSION_GIT_VIEW], [SESSION_GIT_VIEW, SESSION_GIT_INDEX]]) {
    const requests: SessionGitAction[] = [];
    const server = await startMockHarness({
      capabilities,
      onRequest(request, send) {
        assert.equal(request.req, "session_git");
        if (request.req !== "session_git") return;
        requests.push(request.action);
        send({ v: 1, reply_to: request.id, ev: "session_git", session_id: "s1",
          result: { kind: "status", branch: null, head, changes: [] } });
      },
    });
    t.after(() => server.close());
    const client = await JcodeClient.connect({ socketPath: server.socketPath });
    t.after(() => client.close());
    if (capabilities.length < 2) {
      await assert.rejects(client.sessionGit("s1", stage), /unavailable/);
      if (!capabilities.includes(SESSION_GIT_VIEW)) {
        await assert.rejects(client.sessionGit("s1", { kind: "status" }), /unavailable/);
      }
      assert.deepEqual(requests, []);
    } else {
      const unstage: SessionGitAction = { ...stage, kind: "unstage", status: "A " };
      await client.sessionGit("s1", stage);
      await client.sessionGit("s1", unstage);
      assert.deepEqual(requests, [stage, unstage]);
    }
  }
});

test("sessionGit validates literal paths and rejects stale or unrelated replies", async (t) => {
  const head = "a".repeat(40);
  const changes = ["D ", "??"].map(status => ({ path: "private file", status }));
  const status: SessionGitResult = { kind: "status", head, branch: "feat/b", changes };
  const diff: SessionGitAction = { kind: "diff", staged: false, expected_head: head, path: "" };
  let result: SessionGitResult = status;
  let requests = 0;
  const server = await startMockHarness({
    capabilities: [SESSION_GIT_VIEW, SESSION_GIT_INDEX],
    onRequest(request, send) {
      requests++;
      send({ v: 1, reply_to: request.id, ev: "session_git", session_id: "s1", result });
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  const inspect = () => client.sessionGit("s1", { kind: "status" });
  await assert.rejects(client.sessionGit("../s1", diff), /Invalid/);
  await assert.rejects(client.sessionGit("s1", { ...diff, expected_head: "0".repeat(40) }), /Invalid/);
  await assert.rejects(client.sessionGit("s1", { kind: "status", path: "" } as SessionGitAction), /Invalid/);
  for (const path of ["/x", "C:/foo", ".git/HEAD", "x/.GiT/y", "x\\y", "x/../y", "a//b", "x\n", "é".repeat(128)]) {
    await assert.rejects(client.sessionGit("s1", { ...diff, path }), /Invalid/);
  }
  for (const xy of ["M", "   ", "!!", "DD", "AA", "UU", "  ", "Z "]) {
    await assert.rejects(client.sessionGit("s1", { kind: "stage", path: "a", status: xy, expected_head: head }), /Invalid/);
  }
  assert.equal(requests, 0);
  assert.deepEqual(await inspect(), status);
  result = { ...status, omitted: 2 };
  assert.deepEqual(await inspect(), result);
  await assert.rejects(client.sessionGit("foreign", { kind: "status" }), /Invalid/);
  await assert.rejects(client.sessionGit("s1", diff), /Invalid/);
  result = { kind: "diff", head, patch: "private patch" };
  assert.deepEqual(await client.sessionGit("s1", diff), result);
  await assert.rejects(inspect(), /^HarnessError: unexpected_reply: Invalid session Git reply$/);
  await assert.rejects(client.sessionGit("s1", { ...diff, expected_head: "b".repeat(40) }), /Invalid/);
  result = { ...result, patch: "x".repeat(1024 * 1024 + 1) };
  await assert.rejects(client.sessionGit("s1", diff), /Invalid/);
  for (const replacement of [
    { omitted: 4095 }, { omitted: -1 }, { omitted: 1.5 },
    { head: "0".repeat(40) }, { branch: "../s" }, { changes: [{ path: "../x", status: "??" }] },
    { changes: [{ path: "src", status: "UU" }] }, { changes: Array(4097).fill(changes[0]) },
  ]) {
    result = { ...status, ...replacement };
    await assert.rejects(inspect(), /Invalid/);
  }
});

test("an expired file save cannot end a streaming chat turn", async (t) => {
  let expired: number | undefined;
  const server = await startMockHarness({
    capabilities: [SESSION_FILE_REPLACE],
    onRequest(request, send) {
      if (request.req === "replace_session_file") {
        expired = request.id;
      } else if (request.req === "send_message") {
        assert.ok(expired);
        send({ v: 1, reply_to: request.id, ev: "ok" });
        send({ v: 1, ev: "message_accepted", session_id: "s1" });
        send({ v: 1, ev: "text_delta", session_id: "s1", text: "before " });
        send({ v: 1, ev: "error", reply_to: expired, code: "invalid_request", message: "late save error" });
        send({ v: 1, ev: "text_delta", session_id: "s1", text: "after" });
        send({ v: 1, ev: "turn_done", session_id: "s1" });
      }
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath, requestTimeoutMs: 200 });
  t.after(() => client.close());
  await assert.rejects(client.replaceSessionFile("s1", "report.md", "a".repeat(64), "updated"), { code: "timeout" });
  assert.equal((await client.run("s1", "continue")).text, "before after");
});

test("project catalogs stay bound to the active session", async (t) => {
  for (const enabled of [false, true]) {
    let requests = 0;
    const server = await startMockHarness({
      capabilities: enabled ? [PROJECT_MCP] : [],
      onRequest(request, send) {
        requests++;
        assert.equal(request.req, "project_mcp");
        assert.deepEqual(request.action, { op: "list" });
        assert.equal("working_dir" in request, false);
        send({ v: 1, ev: "project_mcp", session_id: "first", reply_to: request.id,
          catalog: { servers: [], notice: "Ready", preview: null } });
      },
    });
    t.after(() => server.close());
    const client = await JcodeClient.connect({ socketPath: server.socketPath });
    t.after(() => client.close());
    await assert.rejects(client.projectMcp("second", { op: "list" }), enabled ? /Invalid/ : /unavailable/);
    if (enabled) assert.equal((await client.projectMcp("first", { op: "list" })).notice, "Ready");
    assert.equal(requests, enabled ? 2 : 0);
  }
});

test("late and unsolicited Git and MCP replies never enter SDK event listeners", async (t) => {
  const head = "d".repeat(40);
  const server = await startMockHarness({
    onRequest(request, send) {
      if (request.req === "project_mcp" || request.req === "session_git_head" || request.req === "session_git") {
        send({ v: 1, ev: "error", reply_to: request.id, code: "invalid_request", message: "late Git error" });
        return;
      }
      for (const event of [
        { ev: "project_mcp", catalog: { servers: [], notice: "private", preview: null } },
        { ev: "session_git_head", branch: "feature/private", head },
        { ev: "session_git", result: { kind: "diff", head, patch: "private patch" } },
      ]) {
        send({ v: 1, session_id: "private", ...event });
        send({ v: 1, reply_to: request.id + 100, session_id: "private", ...event });
      }
      send({ v: 1, ev: "peer_user_message", session_id: "other", content: "barrier" });
      send({ v: 1, ev: "pong", reply_to: request.id });
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  const seen: string[] = [];
  client.on("event", frame => seen.push(frame.ev));
  for (const name of ["project_mcp", "session_git_head", "session_git"]) client.on(name, () => seen.push(name));
  // As after a timeout, there is no longer a pending waiter for these replies.
  client.notify({ req: "project_mcp", session_id: "private", action: { op: "list" } });
  client.notify({ req: "session_git_head", session_id: "private" });
  client.notify({ req: "session_git", session_id: "private", action: { kind: "status" } });
  await client.ping();
  assert.deepEqual(seen, ["peer_user_message"]);
});
