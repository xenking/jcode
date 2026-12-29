import { test } from "node:test";
import assert from "node:assert/strict";
import { JcodeClient, SESSION_FILE_REPLACE, SESSION_GIT_HEAD } from "../dist/index.js";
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
