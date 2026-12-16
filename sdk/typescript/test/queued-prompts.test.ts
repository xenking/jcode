import { test } from "node:test";
import assert from "node:assert/strict";
import { JcodeClient, HarnessError, isKnownEvent } from "../dist/index.js";
import { startMockHarness } from "./mock-harness.ts";

test("queue methods retain modes, images, reminder and correlated replies", async (t) => {
  const requests: any[] = [];
  const prompt = { client_id: "q1", content: "look", author: { kind: "automation" as const, source: "review-hub" }, images: [["image/png", "YWJj"]] as [string, string][], mode: "after_yield" as const, active_skill: "verification" };
  const server = await startMockHarness({
    capabilities: ["sessions", "streaming", "queued_prompt_active_skill", "queued_prompt_author_v1", "queued_skill_invocation_v1"],
    onRequest(request, send) {
      requests.push(request);
      if (request.req === "get_queued_prompts") {
        send({ v: 1, reply_to: request.id, ev: "queued_prompts", session_id: "s1", prompts: [prompt] });
      } else if (request.req === "remove_queued_prompt") {
        send({ v: 1, reply_to: request.id, ev: "queued_prompt_removed", session_id: "s1", prompt_id: request.prompt_id, outcome: "in_flight" });
      } else if (request.req === "queue_prompt" && request.active_skill === "missing") {
        send({ v: 1, reply_to: request.id, ev: "error", code: "unknown_skill", message: "missing skill" });
      } else if (request.req === "interrupt_queued_prompt") {
        send({ v: 1, reply_to: request.id, ev: "error", code: "not_found", message: "missing" });
      } else {
        send({ v: 1, reply_to: request.id, ev: "ok" });
      }
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  await client.queuePromptWithReminder("s1", prompt, "hidden");
  await client.queueSkillInvocation("s1", prompt, "invoked", "hidden");
  await client.queuePrompt("s1", { client_id: "q2", content: "next", mode: "steer", images: [] });
  await client.setQueuedPromptMode("s1", "q1", "steer");
  assert.deepEqual(await client.getQueuedPrompts("s1"), [prompt]);
  assert.equal(await client.removeQueuedPrompt("s1", "panel", "q1"), "in_flight");
  await client.reorderQueuedPrompts("s1", "panel", ["q2", "q1"]);
  await client.interruptQueuedPrompts("s1", ["q2", "q1"]);
  await assert.rejects(() => client.interruptQueuedPrompt("s1", "missing"), (error: unknown) => error instanceof HarnessError && error.code === "not_found");
  await assert.rejects(() => client.queuePrompt("s1", { client_id: "q3", content: "test", mode: "steer", active_skill: "missing" }), (error: unknown) => error instanceof HarnessError && error.code === "unknown_skill");
  const wire = requests.map(({ v, id, ...request }) => request);
  assert.deepEqual(wire, [
    { req: "queue_prompt", session_id: "s1", ...prompt, system_reminder: "hidden" },
    { req: "queue_prompt", session_id: "s1", client_id: "q1", content: "look", images: prompt.images, mode: "after_yield", run_skill: "invoked", system_reminder: "hidden" },
    { req: "queue_prompt", session_id: "s1", client_id: "q2", content: "next", mode: "steer" },
    { req: "set_queued_prompt_mode", session_id: "s1", client_id: "q1", mode: "steer" },
    { req: "get_queued_prompts", session_id: "s1" },
    { req: "remove_queued_prompt", session_id: "s1", client_id: "panel", prompt_id: "q1" },
    { req: "reorder_queued_prompts", session_id: "s1", client_id: "panel", order: ["q2", "q1"] },
    { req: "interrupt_queued_prompts", session_id: "s1", ids: ["q2", "q1"] },
    { req: "interrupt_queued_prompt", session_id: "s1", client_id: "missing" },
    { req: "queue_prompt", session_id: "s1", client_id: "q3", content: "test", mode: "steer", active_skill: "missing" },
  ]);
  assert.ok(isKnownEvent({ ev: "queued_prompts", session_id: "s1", prompts: [prompt] }));
});

test("queued skills are never sent without the capability", async (t) => {
  const requests: any[] = [];
  const server = await startMockHarness({
    onRequest(request, send) {
      requests.push(request);
      send({ v: 1, reply_to: request.id, ev: "ok" });
    },
  });
  t.after(() => server.close());
  const client = await JcodeClient.connect({ socketPath: server.socketPath });
  t.after(() => client.close());
  const prompt = { client_id: "q", content: "hello", mode: "steer" as const, active_skill: "verification" };
  await assert.rejects(() => client.queuePrompt("s", prompt), (error: unknown) => error instanceof HarnessError && error.code === "unsupported");
  await assert.rejects(() => client.request({ req: "queue_prompt", session_id: "s", ...prompt }), (error: unknown) => error instanceof HarnessError && error.code === "unsupported");
  await assert.rejects(() => client.queueSkillInvocation("s", prompt, "verification"), (error: unknown) => error instanceof HarnessError && error.code === "unsupported");
  await assert.rejects(() => client.request({ req: "queue_prompt", session_id: "s", ...prompt, active_skill: undefined, run_skill: "verification" }), (error: unknown) => error instanceof HarnessError && error.code === "unsupported");
  await assert.rejects(() => client.queuePrompt("s", { client_id: "auto", content: "status", mode: "steer", author: { kind: "automation", source: "review-hub" } }), (error: unknown) => error instanceof HarnessError && error.code === "unsupported");
  await client.queuePromptWithSkill("s", prompt);
  assert.equal(requests.length, 1);
  assert.equal(requests[0].active_skill, undefined);
});
