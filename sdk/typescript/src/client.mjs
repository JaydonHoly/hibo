import { randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

function moduleFilename() {
  if (typeof __filename !== "undefined") return __filename;
  try {
    return fileURLToPath(import.meta.url);
  } catch {
    return path.join(process.cwd(), "index.js");
  }
}

export function resolveHostBinary(explicit) {
  if (explicit) return explicit;
  if (process.env.HIBO_BINARY) return process.env.HIBO_BINARY;
  const exeName = process.platform === "win32" ? "hibo.exe" : "hibo";
  const packageName = `hibo-${process.platform}-${process.arch}`;
  try {
    const requireFromHere = createRequire(moduleFilename());
    const packageJson = requireFromHere.resolve(`${packageName}/package.json`);
    const candidate = path.join(path.dirname(packageJson), "bin", exeName);
    if (existsSync(candidate)) return candidate;
  } catch {
    // Fall back to a PATH lookup when the optional platform package is absent.
  }
  return exeName;
}

export class AgentError extends Error {
  constructor({ code = "internal", message = "agent host error", retryable = false, status = 0, requestId = "" }) {
    super(message);
    this.name = "AgentError";
    this.code = code;
    this.retryable = retryable;
    this.status = status;
    this.requestId = requestId;
  }
}

export function newClientId() {
  return randomUUID();
}

async function readDiscovery(home) {
  const file = path.join(home, "run", "api.json");
  const text = await readFile(file, "utf8");
  const info = JSON.parse(text);
  return {
    baseUrl: `http://127.0.0.1:${info.port}`,
    token: info.token,
    info,
  };
}

async function waitForDiscovery(home, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  let lastError;
  while (Date.now() < deadline) {
    try {
      return await readDiscovery(home);
    } catch (error) {
      lastError = error;
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }
  throw new AgentError({
    code: "host_unavailable",
    message: `hibo discovery file not ready at ${home}: ${lastError}`,
    retryable: true,
  });
}

export class AgentClient {
  constructor({ baseUrl, token, fetchImpl = globalThis.fetch, spawnedProcess = null }) {
    if (!baseUrl) throw new Error("baseUrl is required");
    if (!token) throw new Error("token is required");
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.token = token;
    this.fetchImpl = fetchImpl;
    this.spawnedProcess = spawnedProcess;
  }

  static async connect({ home, baseUrl, token, launch = false, binary, workspace, timeoutMs = 15000 } = {}) {
    if (baseUrl && token) {
      return new AgentClient({ baseUrl, token });
    }
    if (!home) {
      throw new AgentError({ code: "invalid_argument", message: "home or baseUrl/token is required" });
    }
    const apiFile = path.join(home, "run", "api.json");
    let spawnedProcess = null;
    if (!existsSync(apiFile)) {
      if (!launch) {
        throw new AgentError({
          code: "host_unavailable",
          message: `hibo is not running for ${home} (pass launch: true to start it)`,
          retryable: true,
        });
      }
      const executable = resolveHostBinary(binary);
      spawnedProcess = spawn(
        executable,
        ["--home", home, "--workspace", workspace || process.cwd()],
        { stdio: "ignore" },
      );
      spawnedProcess.on("error", () => {});
    } else if (launch) {
      // Existing host can be shared; still keep launch idempotent.
    }
    const discovery = await waitForDiscovery(home, timeoutMs);
    return new AgentClient({
      baseUrl: discovery.baseUrl,
      token: discovery.token,
      spawnedProcess,
    });
  }

  stopHost() {
    if (this.spawnedProcess && !this.spawnedProcess.killed) {
      this.spawnedProcess.kill();
    }
  }

  async request(method, route, { body, headers = {}, rawBody = null } = {}) {
    const requestHeaders = {
      Authorization: `Bearer ${this.token}`,
      ...headers,
    };
    let payload = rawBody;
    if (body !== undefined) {
      requestHeaders["Content-Type"] = requestHeaders["Content-Type"] || "application/json";
      payload = JSON.stringify(body);
    }
    const response = await this.fetchImpl(`${this.baseUrl}${route}`, {
      method,
      headers: requestHeaders,
      body: payload,
    });
    if (response.status === 204) return null;
    const text = await response.text();
    let parsed = null;
    if (text) {
      try {
        parsed = JSON.parse(text);
      } catch {
        parsed = null;
      }
    }
    if (!response.ok) {
      const error = parsed?.error || {};
      throw new AgentError({
        code: error.code || "http_error",
        message: error.message || `HTTP ${response.status}`,
        retryable: Boolean(error.retryable),
        status: response.status,
        requestId: error.request_id || "",
      });
    }
    return parsed;
  }

  async info() {
    return this.request("GET", "/v1/info");
  }

  async health() {
    const response = await this.fetchImpl(`${this.baseUrl}/health`);
    if (!response.ok) throw new AgentError({ code: "http_error", message: `HTTP ${response.status}`, status: response.status });
    return response.json();
  }

  async uploadAttachment(name, bytes, mediaType = "application/octet-stream") {
    const payload = typeof bytes === "string" ? Buffer.from(bytes) : bytes;
    return this.request("POST", "/v1/attachments", {
      rawBody: payload,
      headers: {
        "Content-Type": mediaType,
        "X-File-Name": name.replace(/[^\x20-\x7e]/g, "_"),
      },
    });
  }

  async complete({ prompt, system, thinking } = {}) {
    const body = { prompt };
    if (system !== undefined && system !== null) body.system = system;
    if (thinking !== undefined && thinking !== null) body.thinking = thinking;
    return this.request("POST", "/v1/complete", { body });
  }

  session(sessionId) {
    return new Session(this, sessionId);
  }
}

class Session {
  constructor(client, sessionId) {
    this.client = client;
    this.sessionId = sessionId;
  }

  path(suffix = "") {
    return `/v1/sessions/${encodeURIComponent(this.sessionId)}${suffix}`;
  }

  async submitMessage({ clientId, text = "", attachmentIds = [], delivery = "steer" }) {
    if (!clientId) throw new Error("clientId is required");
    return this.client.request("POST", this.path("/messages"), {
      body: {
        client_id: clientId,
        delivery,
        input: { text, attachment_ids: attachmentIds },
      },
    });
  }

  async cancel() {
    return this.client.request("POST", this.path("/cancel"));
  }

  async resume() {
    return this.client.request("POST", this.path("/resume"));
  }

  async snapshot() {
    return this.client.request("GET", this.path());
  }

  async eventsJson({ after = 0 } = {}) {
    return this.client.request("GET", this.path(`/events?after=${after}`));
  }

  async turn(turnId) {
    return this.client.request("GET", `/v1/turns/${encodeURIComponent(turnId)}`);
  }

  async turnEvents(turnId, { after = 0 } = {}) {
    return this.client.request("GET", `/v1/turns/${encodeURIComponent(turnId)}/events?after=${after}`);
  }

  async deleteData() {
    return this.client.request("DELETE", this.path("/data"));
  }

  async waitForIdle({ timeoutMs = 15000, pollMs = 100 } = {}) {
    const deadline = Date.now() + timeoutMs;
    let snapshot;
    while (Date.now() < deadline) {
      snapshot = await this.snapshot();
      if (
        !snapshot.active_turn &&
        snapshot.pending_inputs.length === 0 &&
        (!snapshot.turns || snapshot.turns.length === 0 || snapshot.turns[snapshot.turns.length - 1].status !== "running")
      ) {
        return snapshot;
      }
      await new Promise((resolve) => setTimeout(resolve, pollMs));
    }
    throw new AgentError({
      code: "timeout",
      message: `session ${this.sessionId} did not become idle`,
      retryable: true,
    });
  }

  async *events({ after = 0, turnId = null, signal = undefined, reconnect = true } = {}) {
    let cursor = after;
    const route = turnId
      ? `/v1/turns/${encodeURIComponent(turnId)}/events`
      : this.path("/events");
    while (true) {
      const controller = new AbortController();
      const onAbort = () => controller.abort();
      if (signal) {
        if (signal.aborted) controller.abort();
        else signal.addEventListener("abort", onAbort, { once: true });
      }
      try {
        const response = await this.client.fetchImpl(
          `${this.client.baseUrl}${route}?after=${cursor}`,
          {
            method: "GET",
            headers: {
              Authorization: `Bearer ${this.client.token}`,
              Accept: "text/event-stream",
            },
            signal: controller.signal,
          },
        );
        if (!response.ok) {
          const text = await response.text();
          throw new AgentError({
            code: "http_error",
            message: `SSE HTTP ${response.status}: ${text}`,
            status: response.status,
          });
        }
        const reader = response.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        try {
          while (true) {
            const { value, done } = await reader.read();
            if (done) break;
            buffer += decoder.decode(value, { stream: true });
            let index;
            while ((index = buffer.indexOf("\n\n")) >= 0) {
              const frame = buffer.slice(0, index);
              buffer = buffer.slice(index + 2);
              const event = parseSseFrame(frame);
              if (!event) continue;
              if (event.cursor !== null && event.cursor !== undefined) {
                const next = Number.parseInt(event.cursor, 10);
                if (!Number.isNaN(next)) cursor = Math.max(cursor, next);
              }
              yield event;
            }
          }
        } finally {
          try {
            reader.cancel();
          } catch {
            // ignore
          }
        }
        if (signal?.aborted) return;
        if (!reconnect) return;
      } catch (error) {
        if (signal?.aborted) return;
        if (!reconnect) throw error;
      } finally {
        if (signal) signal.removeEventListener("abort", onAbort);
      }
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
}

function parseSseFrame(frame) {
  let eventName = "";
  let id = null;
  const dataLines = [];
  for (const rawLine of frame.split("\n")) {
    const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
    if (!line || line.startsWith(":")) continue;
    const colon = line.indexOf(":");
    const field = colon >= 0 ? line.slice(0, colon) : line;
    const value = colon >= 0 ? line.slice(colon + 1).replace(/^ /, "") : "";
    if (field === "event") eventName = value;
    else if (field === "id") id = value;
    else if (field === "data") dataLines.push(value);
  }
  if (dataLines.length === 0) return null;
  try {
    const payload = JSON.parse(dataLines.join("\n"));
    if (!payload.type && eventName) payload.type = eventName;
    if (payload.cursor === undefined) payload.cursor = id;
    return payload;
  } catch {
    return null;
  }
}
