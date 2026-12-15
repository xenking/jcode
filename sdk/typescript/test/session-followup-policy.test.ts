import { test } from "node:test";
import assert from "node:assert/strict";
import { JcodeClient } from "../dist/index.js";
import { startMockHarness } from "./mock-harness.ts";

const policy = { todo_reminders: false, auto_poke: true, todo_gate_digest: false };

for (const supported of [false, true]) {
  test(`createSession follow-up policy with supported=${supported}`, async (t) => {
    const requests: unknown[] = [];
    const server = await startMockHarness({
      capabilities: supported ? ["session_followup_policy"] : [],
      onRequest(req, send) {
        requests.push({ req: req.req, followup_policy: req.followup_policy });
        send({ v: 1, reply_to: req.id, ev: "attached", session: { session_id: "created" } });
      },
    });
    t.after(() => server.close());
    const client = await JcodeClient.connect({ socketPath: server.socketPath });
    t.after(() => client.close());
    if (!supported) {
      await assert.rejects(client.createSession({ followupPolicy: policy }), { code: "unsupported" });
      assert.deepEqual(requests, []);
      return;
    }
    assert.equal((await client.createSession({ followupPolicy: policy })).session_id, "created");
    assert.deepEqual(requests, [{ req: "create_session", followup_policy: policy }]);
  });
}
