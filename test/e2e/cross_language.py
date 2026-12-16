#!/usr/bin/env python3
"""Cross-language interop: the same session is driven by Python, Node and Java clients."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "sdk" / "python"))

from agent_sdk import AgentClient, new_client_id  # noqa: E402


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
    tmp = tempfile.mkdtemp(prefix="agent-interop-")
    home = os.path.join(tmp, "home")
    workspace = os.path.join(tmp, "work")
    os.makedirs(home)
    os.makedirs(workspace)
    port_file = os.path.join(tmp, "mock.port")
    mock = subprocess.Popen(
        [sys.executable, str(ROOT / "test/e2e/mock_openai.py"), "--port-file", port_file],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    host = None
    try:
        mock_port = wait_file(port_file)
        with open(os.path.join(home, "config.toml"), "w", encoding="utf-8") as handle:
            handle.write(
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
"""
            )
        binary = ROOT / "target" / "debug" / ("agent-host.exe" if os.name == "nt" else "agent-host")
        host = subprocess.Popen(
            [str(binary), "--home", home, "--workspace", workspace],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        info = json.loads(wait_file(os.path.join(home, "run", "api.json")))
        base = f"http://127.0.0.1:{info['port']}"
        token = info["token"]
        session_id = "cross-lang"

        client = AgentClient.connect(base_url=base, token=token)
        session = client.session(session_id)
        session.submit_message(new_client_id(), "python first")
        snapshot = session.wait_for_idle()
        assert snapshot["turns"][-1]["final_text"] == "echo:python first|users:1", snapshot

        expected_node = "echo:node second|users:2"
        subprocess.run(
            [
                "node",
                str(ROOT / "sdk/typescript/test/interop.mjs"),
                base,
                token,
                session_id,
                "node second",
                expected_node,
            ],
            check=True,
            stdout=subprocess.PIPE,
        )

        expected_java = "echo:java third|users:3"
        build = ROOT / "sdk/java/build"
        subprocess.run(
            [
                "java",
                "-cp",
                str(build),
                "com.hiagent.sdk.Interop",
                base,
                token,
                session_id,
                "java third",
                expected_java,
            ],
            check=True,
            stdout=subprocess.PIPE,
        )
        snapshot = session.snapshot()
        assert [turn["final_text"] for turn in snapshot["turns"]] == [
            "echo:python first|users:1",
            expected_node,
            expected_java,
        ], snapshot
        print("CROSS LANGUAGE INTEROP OK")
    finally:
        if host:
            host.kill()
        mock.kill()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
