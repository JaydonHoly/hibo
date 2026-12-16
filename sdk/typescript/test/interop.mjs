import { AgentClient, newClientId } from "../src/index.mjs";

const [baseUrl, token, sessionId, text, expected] = process.argv.slice(2);
if (!expected) {
  console.error("usage: node interop.mjs baseUrl token sessionId text expected");
  process.exit(2);
}
const client = await AgentClient.connect({ baseUrl, token });
const session = client.session(sessionId);
await session.submitMessage({ clientId: newClientId(), text });
const snapshot = await session.waitForIdle({ timeoutMs: 15000 });
const actual = snapshot.turns.at(-1)?.final_text;
if (actual !== expected) {
  console.error(`expected ${expected}, got ${actual}`);
  process.exit(1);
}
console.log(actual);
