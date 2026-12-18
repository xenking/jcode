import { test } from "node:test";
import assert from "node:assert/strict";
import { JcodeClient } from "../dist/index.js";
import { startMockHarness } from "./mock-harness.ts";

test("closeSession sends the session and returns the dropped prompt count", async (t) => {
  const requests: any[] = [];
  const server = await startMockHarness({
    capabilities: ["session_close"],
    onRequest(request, send) {
      requests.push(request);
      send({
        v: 1,
        reply_to: request.id,
        ev: "session_closed",
        session_id: request.session_id,
        dropped_queued_prompts: 2,
      });
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  assert.deepEqual(await client.closeSession("s1"), {
    session_id: "s1",
    dropped_queued_prompts: 2,
  });
  assert.deepEqual(requests.map(({ v, id, ...request }) => request), [
    { req: "close_session", session_id: "s1" },
  ]);
});

test("closeSession refuses a runtime without the session_close capability", async (t) => {
  const requests: any[] = [];
  const server = await startMockHarness({
    capabilities: [],
    onRequest(request) {
      requests.push(request);
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  await assert.rejects(client.closeSession("s1"), { code: "unsupported" });
  assert.deepEqual(requests, []);
});
