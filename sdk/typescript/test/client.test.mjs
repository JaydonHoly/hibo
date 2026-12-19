import test, { before, after } from "node:test";
import assert from "node:assert/strict";
import { AgentClient, AgentError } from "../src/index.mjs";
import { startStack } from "./harness.mjs";

let stack;
let client;

before(async () => {
  stack = await startStack();
  client = await AgentClient.connect({ home: stack.home });
});

after(async () => {
  if (stack) await stack.stop();
});

async function waitTurns(session, count, timeoutMs = 20000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const snapshot = await session.snapshot();
    if (snapshot.turns.length >= count && snapshot.turns.at(-1).status !== "running") {
      return snapshot;
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`timeout waiting for ${count} turns in ${session.sessionId}`);
}

async function collectUntilEnded(session, options = {}) {
  const events = [];
  for await (const event of session.events({ ...options, reconnect: false })) {
    events.push(event);
    if (event.type === "turn.ended") break;
  }
  return events;
}

test("ask keeps multi-turn context", async () => {
  const session = client.session("ts-multi");
  const first = await session.ask("first");
  assert.equal(first.text, "echo:first|users:1");
  assert.ok(first.turn_id.startsWith("t_"));
  assert.deepEqual(first.usage, { input_tokens: 10, output_tokens: 3 });

  const second = await session.ask("second");
  assert.equal(second.text, "echo:second|users:2");

  const snapshot = await session.snapshot();
  assert.equal(snapshot.turns.length, 2);
  assert.equal(snapshot.turns.at(-1).text, "echo:second|users:2");
  assert.equal(snapshot.blocked, null);
});

test("send is idempotent with clientId and events replay by seq", async () => {
  const session = client.session("ts-events");
  const receipt = await session.send("streamed", { clientId: "c-1" });
  const events = await collectUntilEnded(session);
  const duplicate = await session.send("streamed", { clientId: "c-1" });
  assert.equal(duplicate.message_id, receipt.message_id);

  const accepted = events.filter((event) => event.type === "message.accepted");
  assert.equal(accepted.length, 1);
  const delta = events.find((event) => event.type === "model.delta");
  assert.ok(delta, "expected model.delta");
  assert.equal(delta.seq, null);

  const ended = events.find((event) => event.type === "turn.ended");
  assert.ok(ended);
  assert.equal(typeof ended.seq, "number");
  assert.equal(ended.data.status, "completed");
  assert.equal(ended.data.text, "echo:streamed|users:1");
  assert.deepEqual(ended.data.usage, { input_tokens: 10, output_tokens: 3 });

  const turnEvents = await collectUntilEnded(session, { turnId: ended.turn_id });
  assert.ok(turnEvents.length > 0);
  assert.ok(turnEvents.every((event) => event.turn_id === ended.turn_id));
});

test("steer is injected into the running turn", async () => {
  const session = client.session("ts-steer");
  await session.send("call sleep please");
  await new Promise((resolve) => setTimeout(resolve, 250));
  await session.send("steer remember banana", { delivery: "steer" });
  const snapshot = await waitTurns(session, 1);
  assert.equal(snapshot.turns.length, 1);
  assert.equal(snapshot.turns[0].text, "steered: banana");
  const events = await collectUntilEnded(session);
  assert.ok(events.some((event) => event.type === "input.consumed" && event.data.kind === "steer"));
});

test("interrupt cancels the active turn and starts the next one", async () => {
  const session = client.session("ts-interrupt");
  await session.send("long sleep please");
  await new Promise((resolve) => setTimeout(resolve, 250));
  await session.send("say hello now", { delivery: "interrupt" });
  const snapshot = await waitTurns(session, 2, 30000);
  assert.equal(snapshot.turns.length, 2);
  assert.equal(snapshot.turns[0].status, "canceled");
  assert.equal(snapshot.turns[1].status, "completed");
  assert.equal(snapshot.turns[1].text, "echo:say hello now|users:1");
});

test("next_turn waits for the active turn", async () => {
  const session = client.session("ts-next");
  await session.send("call sleep please");
  await session.send("after waiting", { delivery: "next_turn" });
  const snapshot = await waitTurns(session, 2);
  assert.equal(snapshot.turns.length, 2);
  assert.equal(snapshot.turns[0].status, "completed");
  assert.equal(snapshot.turns[1].text, "echo:after waiting|users:2");
});

test("complete calls the model without a session", async () => {
  const result = await client.complete({ prompt: "title me", system: "short titles", thinking: "off" });
  assert.equal(result.text, "echo:title me|users:1");
  assert.equal(result.finish, "normal");
  assert.deepEqual(result.usage, { input_tokens: 10, output_tokens: 3 });
  await assert.rejects(
    () => client.complete({ prompt: "   " }),
    (error) => error instanceof AgentError && error.code === "invalid_argument",
  );
});

test("cancel, resume, delete and blank clientId", async () => {
  const session = client.session("ts-control");
  await session.send("long sleep please");
  await new Promise((resolve) => setTimeout(resolve, 250));
  const cancelled = await session.cancel();
  assert.equal(typeof cancelled.status, "string");
  const deadline = Date.now() + 15000;
  while (Date.now() < deadline) {
    const snapshot = await session.snapshot();
    if (snapshot.turns.length && snapshot.turns.at(-1).status === "canceled") break;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  const snapshot = await session.snapshot();
  assert.equal(snapshot.turns.at(-1).status, "canceled");
  const resumed = await session.resume();
  assert.equal(resumed.accepted, true);
  await session.delete();
  await assert.rejects(
    () => client.session("ts-blank").send("hi", { clientId: "  " }),
    (error) => error instanceof AgentError && error.code === "invalid_argument",
  );
});

test("ask surfaces an earlier blocked turn", async () => {
  const session = client.session("ts-blocked");
  await session.send("mock rate limit");
  await assert.rejects(
    () => session.ask("queued behind blocked"),
    (error) => error instanceof AgentError && error.code === "rate_limited" && error.retryable === true,
  );
  await session.delete();
});

test("attachment upload and message reference", async () => {
  const session = client.session("ts-attach");
  const attachment = await client.uploadAttachment("notes.txt", "hello attachment", "text/plain");
  assert.ok(attachment.id.startsWith("att_"));
  const result = await session.ask("with file", { attachments: [attachment.id] });
  assert.equal(result.text, "echo:with file [File: notes.txt]\nhello attachment|users:1");
  const events = await collectUntilEnded(session);
  const accepted = events.find((event) => event.type === "message.accepted");
  assert.equal(accepted.data.attachments.length, 1);
});
