import test, { before, after } from "node:test";
import assert from "node:assert/strict";
import { AgentClient, AgentError, newClientId } from "../src/index.mjs";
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

test("health and info and auth", async () => {
  const health = await client.health();
  assert.equal(health.status, "ok");
  const info = await client.info();
  assert.equal(info.protocol, 1);
  assert.deepEqual(info.capabilities.delivery, ["steer", "interrupt", "next_turn"]);
  const bad = new AgentClient({ baseUrl: client.baseUrl, token: "wrong" });
  await assert.rejects(() => bad.info(), (error) => error instanceof AgentError && error.code === "unauthorized");
});

test("multi-turn context is shared inside one session", async () => {
  const session = client.session("ts-multi");
  const first = await session.submitMessage({ clientId: newClientId(), text: "first" });
  assert.ok(first.message_id.startsWith("m_"));
  let snapshot = await session.waitForIdle();
  assert.equal(snapshot.turns.at(-1).final_text, "echo:first|users:1");
  await session.submitMessage({ clientId: newClientId(), text: "second" });
  snapshot = await session.waitForIdle();
  assert.equal(snapshot.turns.length, 2);
  assert.equal(snapshot.turns.at(-1).final_text, "echo:second|users:2");
});

test("idempotent submit and streamed deltas with cursor replay", async () => {
  const session = client.session("ts-events");
  const clientId = newClientId();
  const receipt = await session.submitMessage({ clientId, text: "streamed" });
  const events = [];
  const controller = new AbortController();
  for await (const event of session.events({ signal: controller.signal })) {
    events.push(event);
    if (event.type === "turn.ended") break;
  }
  controller.abort();
  const delta = events.find((event) => event.type === "model.delta");
  assert.ok(delta, "expected model.delta");
  assert.equal(delta.cursor, null);
  const ended = events.find((event) => event.type === "turn.ended");
  assert.equal(ended.data.end.status, "completed");
  const replay = await session.eventsJson({ after: 0 });
  assert.equal(replay.events.filter((event) => event.type === "message.accepted").length, 1);
  const duplicate = await session.submitMessage({ clientId, text: "streamed" });
  assert.equal(duplicate.message_id, receipt.message_id);
  const afterDuplicate = await session.eventsJson({ after: 0 });
  assert.equal(afterDuplicate.events.filter((event) => event.type === "message.accepted").length, 1);
  const tail = await session.eventsJson({ after: Number(ended.cursor) });
  assert.equal(tail.events.length, 0);
  const turnId = ended.turn_id;
  const byTurn = await session.turnEvents(turnId);
  assert.ok(byTurn.events.every((event) => event.turn_id === turnId));
});

test("steer is injected into the running turn", async () => {
  const session = client.session("ts-steer");
  await session.submitMessage({ clientId: newClientId(), text: "call sleep please" });
  await new Promise((resolve) => setTimeout(resolve, 250));
  await session.submitMessage({
    clientId: newClientId(),
    text: "steer remember banana",
    delivery: "steer",
  });
  const snapshot = await session.waitForIdle({ timeoutMs: 20000 });
  assert.equal(snapshot.turns.length, 1);
  assert.equal(snapshot.turns[0].final_text, "steered: banana");
  const events = await session.eventsJson();
  assert.ok(events.events.some((event) => event.type === "input.consumed" && event.data.kind === "steer"));
});

test("interrupt cancels the active turn and starts the next one", async () => {
  const session = client.session("ts-interrupt");
  await session.submitMessage({ clientId: newClientId(), text: "long sleep please" });
  await new Promise((resolve) => setTimeout(resolve, 250));
  await session.submitMessage({
    clientId: newClientId(),
    text: "say hello now",
    delivery: "interrupt",
  });
  const snapshot = await session.waitForIdle({ timeoutMs: 25000 });
  assert.equal(snapshot.turns.length, 2);
  assert.equal(snapshot.turns[0].status, "canceled");
  assert.equal(snapshot.turns[1].status, "completed");
  assert.equal(snapshot.turns[1].final_text, "echo:say hello now|users:1");
});

test("next_turn waits for the active turn", async () => {
  const session = client.session("ts-next");
  await session.submitMessage({ clientId: newClientId(), text: "call sleep please" });
  await session.submitMessage({
    clientId: newClientId(),
    text: "after waiting",
    delivery: "next_turn",
  });
  const snapshot = await session.waitForIdle({ timeoutMs: 20000 });
  assert.equal(snapshot.turns.length, 2);
  assert.equal(snapshot.turns[0].status, "completed");
  assert.equal(snapshot.turns[1].final_text, "echo:after waiting|users:2");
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

test("attachment upload and message reference", async () => {
  const session = client.session("ts-attach");
  const attachment = await client.uploadAttachment("notes.txt", "hello attachment", "text/plain");
  assert.ok(attachment.attachment_id.startsWith("att_"));
  await session.submitMessage({
    clientId: newClientId(),
    text: "with file",
    attachmentIds: [attachment.attachment_id],
  });
  const snapshot = await session.waitForIdle();
  assert.equal(snapshot.turns.at(-1).status, "completed");
  const events = await session.eventsJson();
  const accepted = events.events.find((event) => event.type === "message.accepted");
  assert.equal(accepted.data.attachments.length, 1);
});
