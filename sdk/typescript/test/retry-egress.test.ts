import { test } from "node:test";
import assert from "node:assert/strict";
import { JcodeClient } from "../dist/index.js";
import { startMockHarness } from "./mock-harness.ts";

test("retry egress probes the attached session without sending another message", async (t) => {
  const requests: { req: string; session_id?: string }[] = [];
  const server = await startMockHarness({
    onRequest(request, send) {
      requests.push({ req: request.req, session_id: request.session_id });
      send({ v: 1, reply_to: request.id, ev: "ok" });
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  await client.retryEgress("s1");
  assert.deepEqual(requests, [{ req: "retry_egress", session_id: "s1" }]);
});
