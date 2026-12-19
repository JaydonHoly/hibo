import { AgentClient } from "../src/index.mjs";

const [baseUrl, sessionId, text, expected] = process.argv.slice(2);
if (!expected) {
  console.error("usage: node interop.mjs baseUrl sessionId text expected");
  process.exit(2);
}
const client = await AgentClient.connect({ baseUrl });
const session = client.session(sessionId);
const result = await session.ask(text);
if (result.text !== expected) {
  console.error(`expected ${expected}, got ${result.text}`);
  process.exit(1);
}
console.log(result.text);
