import { test } from "node:test";
import assert from "node:assert/strict";
import { HISTORY_ROW_IDS_CAPABILITY, JcodeClient } from "../dist/index.js";
import { startMockHarness } from "./mock-harness.ts";

test("history replies and history pages expose stable row ids", async (t) => {
  const record = JSON.stringify({
    message: { id: "session_1:message_2:0", role: "assistant", content: "answer" },
    images: [],
  });
  const server = await startMockHarness({
    capabilities: [HISTORY_ROW_IDS_CAPABILITY],
    onRequest(request, send) {
      if (request.req === "get_history") {
        send({
          v: 1,
          reply_to: request.id,
          ev: "history",
          session_id: request.session_id,
          messages: [
            { id: "session_1:message_1:0", role: "user", content: "question" },
            { role: "system", content: "display notice" },
          ],
        });
      } else if (request.req === "get_history_page") {
        send({
          v: 1,
          reply_to: request.id,
          ev: "history_page",
          session_id: request.session_id,
          fragments: [
            {
              index: 0,
              start: 0,
              total: Buffer.byteLength(record, "utf8"),
              text: record,
            },
          ],
          before: null,
        });
      }
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  assert.equal(client.supports(HISTORY_ROW_IDS_CAPABILITY), true);
  const messages = await client.getHistory("session_1");
  assert.equal(messages[0].id, "session_1:message_1:0");
  assert.equal(messages[1].id, undefined);
  const page = await client.getHistoryPage("session_1");
  assert.equal(page.messages[0].id, "session_1:message_2:0");
});
