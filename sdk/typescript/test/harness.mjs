import { spawn } from "node:child_process";
import { mkdtemp, mkdir, writeFile, readFile, rm, access } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
export const root = path.resolve(here, "..", "..", "..");

async function exists(file) {
  try {
    await access(file);
    return true;
  } catch {
    return false;
  }
}

async function waitFile(file, timeoutMs = 15000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await exists(file)) {
      try {
        const text = await readFile(file, "utf8");
        if (text.trim()) return text;
      } catch {
        // retry
      }
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`timeout waiting for ${file}`);
}

export async function startStack() {
  const tmp = await mkdtemp(path.join(os.tmpdir(), "agent-ts-test-"));
  const home = path.join(tmp, "home");
  const workspace = path.join(tmp, "work");
  await mkdir(home, { recursive: true });
  await mkdir(workspace, { recursive: true });
  const portFile = path.join(tmp, "mock.port");
  const mock = spawn(process.env.PYTHON || "python", [path.join(root, "test", "e2e", "mock_openai.py"), "--port-file", portFile], {
    stdio: "ignore",
  });
  try {
    const mockPort = Number((await waitFile(portFile)).trim());
    const config = `
version = 1
[agent]
model = "mock"
[model.mock]
provider = "openai-compatible"
base_url = "http://127.0.0.1:${mockPort}"
model = "mock-model"
api_key = "test"
timeout_s = 30
call_total_timeout_s = 60
max_request_body_bytes = 8388608
context_window = 128000
input = ["text"]
`;
    await writeFile(path.join(home, "config.toml"), config, "utf8");
    const binaryName = process.platform === "win32" ? "agent-host.exe" : "agent-host";
    const binary = path.join(root, "target", "debug", binaryName);
    const host = spawn(binary, ["--home", home, "--workspace", workspace], { stdio: "ignore" });
    const api = JSON.parse(await waitFile(path.join(home, "run", "api.json")));
    const stop = async () => {
      host.kill();
      mock.kill();
      await rm(tmp, { recursive: true, force: true });
    };
    return { tmp, home, workspace, api, stop };
  } catch (error) {
    mock.kill();
    await rm(tmp, { recursive: true, force: true });
    throw error;
  }
}
