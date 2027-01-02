import { test } from "node:test";
import assert from "node:assert/strict";
import { JcodeClient } from "../dist/index.js";
import { startMockHarness } from "./mock-harness.ts";

test("bounded history reassembles UTF-8 fragments and lazily fetches images", async (t) => {
  const message = { role: "user", content: "λ image", tool: null };
  const image = { media_type: "image/png", data: "jcode-lazy:key", label: null, source: { kind: "user_input" }, anchor: { kind: "user_prompt", ordinal: 0 } };
  const row = JSON.stringify({ message, images: [image] });
  const boundary = row.indexOf("λ");
  const left = row.slice(0, boundary), right = row.slice(boundary);
  const start = Buffer.byteLength(left), total = Buffer.byteLength(row);
  let pages = 0, imageRequests = 0;
  const server = await startMockHarness({ onRequest(request, send) {
    if (request.req === "get_history_page") {
      pages++;
      const first = request.before === null;
      send({ v: 1, reply_to: request.id, ev: "history_page", session_id: "s1", fragments: [{ index: 0, start: first ? start : 0, total, text: first ? right : left }], before: first ? "cursor" : null });
    } else if (request.req === "get_history_image_chunk") {
      imageRequests++;
      const first = request.offset === 0;
      send({ v: 1, reply_to: request.id, ev: "history_image_chunk", session_id: "s1", key: "key", offset: request.offset, total: 3, data: first ? "λ" : "a" });
    }
  }});
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  const result = await client.getHistoryPage("s1");
  assert.equal(pages, 2);
  assert.equal(imageRequests, 0);
  assert.equal(result.messages[0].content, "λ image");
  assert.equal(result.images[0].data, "jcode-lazy:key");
  assert.equal(await client.getHistoryImage("s1", "key"), "λa");
  assert.equal(imageRequests, 2);
});

test("attachment reads require an exact session, row and selector", async (t) => {
  const server = await startMockHarness({
    capabilities: ["history_attachments_v1"],
    onRequest(request, send) {
      if (request.req !== "get_history_image_chunk") return;
      const [session, row, source] = JSON.parse(request.key.slice("attachment:v1:".length));
      assert.equal(session, "s1");
      assert.equal(row, "stable-row");
      const owner = source.file === 2 ? "s2" : "s1";
      const data = source.file === 3 ? "BAD!" : "YWJj";
      send({ v: 1, reply_to: request.id, ev: "history_image_chunk", session_id: owner, key: request.key, offset: 0, total: 4, data });
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  assert.deepEqual(await client.getHistoryAttachment("s1", "stable-row", { file: 1 }), Buffer.from("abc"));
  await assert.rejects(client.getHistoryAttachment("s1", "stable-row", { file: 2 }), /Invalid attachment chunk/);
  await assert.rejects(client.getHistoryAttachment("s1", "stable-row", { file: 3 }), /Invalid history attachment/);
});

test("compact history requests its own presentation", async (t) => {
  const requests: boolean[][] = [];
  const server = await startMockHarness({ onRequest(request, send) {
    if (request.req === "get_history_page") {
      requests.push([request.compact_error_runs === true, request.clean_chat === true]);
      send({ v: 1, reply_to: request.id, ev: "history_page", session_id: "s1", fragments: [], before: null });
    }
  }});
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  await client.getHistoryPage("s1");
  await client.getHistoryPageCompactErrors("s1");
  await client.getCleanHistoryPage("s1");
  assert.deepEqual(requests, [[false, false], [true, false], [false, true]]);
});

test("history trace retains raw row order, validates session, capability and version", async (t) => {
  for (const advertised of [true, false]) {
    const server = await startMockHarness({
      capabilities: advertised ? ["bounded_history_v1", "history_row_ids", "history_trace_v1"] : [],
      onRequest(request, send) {
        assert.equal(request.req, "get_history_page");
        const fragments = [1, 99, 99, 99].map((version, index) => {
          const text = JSON.stringify({
            message: { role: "assistant", id: "row-" + index, content: "public text",
              response_stats: { input_tokens: 248, output_tokens: 32, prompt_tokens: 124,
                ...[
                  { turn_prompt_tokens: 248, metered_cost_nanos: 3000000 },
                  { metered_cost_nanos: Number.MAX_SAFE_INTEGER + 1 },
                  {},
                  { prompt_scope: "turn" },
                ][index] } },
            images: [],
            trace: {
              version, turn_row_id: "human", turn_ordinal: 2,
              attempts: [{ round: 1, attempt: 1, started_at_ms: 1000, duration_ms: 500, unexpected: "dropped",
                usage: { model: "example", provider: "test", prompt_tokens: 25, cache_read_tokens: 8,
                  metered_cost_nanos: "9007199254740993", extra: "dropped" } }]
            }
          });
          return { index, start: 0, total: Buffer.byteLength(text), text };
        }).reverse();
        send({ v: 1, reply_to: request.id, ev: "history_page", session_id: "s", fragments, before: null });
      }
    });
    t.after(() => server.close());
    const client = await JcodeClient.connect({ socketPath: server.socketPath });
    t.after(() => client.close());
    const loaded = await client.getHistoryPageWithTrace("s");
    assert.equal(loaded.page.messages.length, 4);
    assert.equal(loaded.traces.length, 4);
    assert.equal(loaded.page.messages[2].response_stats?.prompt_tokens, undefined);
    assert.equal(loaded.page.messages[3].response_stats?.prompt_tokens, 124);
    assert.ok(!("prompt_scope" in loaded.page.messages[3].response_stats!));
    assert.equal(loaded.page.messages[0].response_stats?.prompt_tokens, 248);
    assert.equal(loaded.page.messages[0].response_stats?.metered_cost_nanos, "3000000");
    assert.equal(loaded.page.messages[1].response_stats?.metered_cost_nanos, undefined);
    assert.equal(loaded.page.messages[1].response_stats?.prompt_tokens, undefined);
    assert.equal(loaded.traces[1], null);
    if (advertised) {
      assert.equal(loaded.traces[0]?.attempts?.[0].duration_ms, 500);
      assert.equal(loaded.traces[0]?.attempts?.[0].usage?.metered_cost_nanos, "9007199254740993");
      assert.equal(loaded.traces[0]?.attempts?.[0].usage?.cache_read_tokens, 8);
      assert.ok(!JSON.stringify(loaded.traces).includes("dropped"));
    } else assert.equal(loaded.traces[0], null);
    await assert.rejects(client.getHistoryPageWithTrace("other"), /another session/);
  }
});

test("subscription estimates stay precise, attributed and separate from metered costs", async (t) => {
  const estimate = { request_id: "r", model: "sub", provider: "test", prompt_tokens: 25,
    output_tokens: 0, api_equivalent_nanos: "9007199254740993" };
  const variants = [{}, { metered_cost_nanos: "0" }, { request_id: undefined }, { output_tokens: undefined },
    { api_equivalent_nanos: 42 }, { api_equivalent_nanos: "18446744073709551616" }, { api_equivalent_nanos: "-1" }];
  const server = await startMockHarness({
    capabilities: ["bounded_history_v1", "history_row_ids", "history_trace_v1"],
    onRequest(request, send) {
      const fragments = variants.map((extra, index) => {
        const text = JSON.stringify({
          message: { role: "assistant", id: "row-" + index, content: "ok" }, images: [],
          trace: { version: 1, turn_row_id: "human", turn_ordinal: 1, attempts: [
            { round: 1, attempt: 1, started_at_ms: 100, duration_ms: 50, usage: { ...estimate, ...extra } }
          ] }
        });
        return { index, start: 0, total: Buffer.byteLength(text), text };
      }).reverse();
      send({ v: 1, reply_to: request.id, ev: "history_page", session_id: "s", fragments, before: null });
    }
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  const { page, traces } = await client.getHistoryPageWithTrace("s");
  assert.equal(page.messages.length, variants.length);
  assert.deepEqual(traces[0]?.attempts?.[0].usage, estimate);
  assert.deepEqual(traces.slice(1), variants.slice(1).map(() => null));
});

test("raw history only carries measured tool starts on matching tool rows", async (t) => {
  const server = await startMockHarness({
    capabilities: ["bounded_history_v1", "history_row_ids", "history_trace_v1"],
    onRequest(request, send) {
      const fragments = [
        ["tool", 1020, 0], ["tool", undefined, 35], ["tool", 800, 185],
        ["assistant", 810, 50], ["tool", 1200, undefined], ["tool", Number.MAX_SAFE_INTEGER, 1],
      ].map(([role, start, duration], index) => {
        const text = JSON.stringify({
          message: { role, id: "row-" + index, content: "done", timestamp_ms: 5000,
            tool: { id: "call-" + index, name: "read", duration_ms: duration } },
          images: [], trace: { version: 1, turn_row_id: "human", turn_ordinal: 2, tool_started_at_ms: start },
        });
        return { index, start: 0, total: Buffer.byteLength(text), text };
      }).reverse();
      send({ v: 1, reply_to: request.id, ev: "history_page", session_id: "s", fragments, before: null });
    }
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  const rows = await client.getHistoryPageWithTrace("s");
  assert.equal(rows.page.messages.length, 6);
  assert.equal(rows.traces[0]?.tool_started_at_ms, 1020);
  assert.ok(rows.traces[1] && rows.traces[1].tool_started_at_ms === undefined);
  assert.equal(rows.traces[2]?.tool_started_at_ms, 800);
  assert.deepEqual(rows.traces.slice(3), [null, null, null]);
});
