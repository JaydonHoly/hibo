#!/usr/bin/env python3
"""Install the packed hibo npm packages into a temp project and launch a turn."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def wait_file(path, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(path):
            try:
                with open(path, encoding="utf-8") as handle:
                    text = handle.read().strip()
                if text:
                    return text
            except Exception:
                pass
        time.sleep(0.05)
    raise RuntimeError(f"timeout waiting for {path}")


def main():
    platform = "hibo-win32-x64" if os.name == "nt" else "hibo-linux-x64"
    tgz_platform = ROOT / "sdk" / "npm" / platform / f"{platform}-0.2.0.tgz"
    tgz_main = ROOT / "sdk" / "typescript" / "hibo-0.2.0.tgz"
    if not tgz_platform.exists() or not tgz_main.exists():
        print("tarballs missing; run npm pack first", file=sys.stderr)
        return 2
    tmp = Path(tempfile.mkdtemp(prefix="hibo-npm-e2e-"))
    mock = None
    try:
        (tmp / "package.json").write_text('{"name":"e2e-consumer","version":"1.0.0","private":true}', encoding="utf-8")
        npm = "npm.cmd" if os.name == "nt" else "npm"
        subprocess.run(
            [npm, "install", "--no-audit", "--no-fund", "--ignore-scripts", str(tgz_platform), str(tgz_main)],
            cwd=tmp,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        port_file = tmp / "mock.port"
        mock = subprocess.Popen(
            [sys.executable, str(ROOT / "test" / "e2e" / "mock_openai.py"), "--port-file", str(port_file)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        mock_port = wait_file(port_file)
        home = tmp / "home"
        work = tmp / "work"
        home.mkdir()
        work.mkdir()
        (home / "config.toml").write_text(
            f"""
version = 1
[agent]
model = "mock"
[model.mock]
provider = "openai-compatible"
base_url = "http://127.0.0.1:{mock_port}"
model = "mock-model"
api_key = "test"
timeout_s = 30
call_total_timeout_s = 60
max_request_body_bytes = 8388608
context_window = 128000
input = ["text"]
""",
            encoding="utf-8",
        )
        script = tmp / "run.mjs"
        script.write_text(
            """
import { AgentClient, newClientId, resolveHostBinary } from "hibo";
const [home, workspace] = process.argv.slice(2);
const client = await AgentClient.connect({ home, launch: true, workspace });
try {
  const session = client.session("npm-e2e");
  await session.submitMessage({ clientId: newClientId(), text: "hello from npm" });
  const snapshot = await session.waitForIdle({ timeoutMs: 20000 });
  const text = snapshot.turns.at(-1)?.final_text;
  if (text !== "echo:hello from npm|users:1") {
    console.error("unexpected answer", text);
    process.exit(1);
  }
  const completion = await client.complete({ prompt: "hello from npm", system: "release check", thinking: "off" });
  if (completion.text !== "echo:hello from npm|users:1") {
    console.error("unexpected completion", completion);
    process.exit(1);
  }
  console.log("binary=" + resolveHostBinary());
  console.log("answer=" + text);
  console.log("completion=" + completion.text);
} finally {
  client.stopHost();
}
""",
            encoding="utf-8",
        )
        result = subprocess.run(
            ["node", str(script), str(home), str(work)],
            cwd=tmp,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=60,
        )
        print(result.stdout.decode("utf-8", errors="replace"))
        print("NPM INSTALL E2E OK")
        return 0
    finally:
        if mock is not None:
            mock.kill()
            mock.wait(timeout=5)
        time.sleep(0.2)
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
