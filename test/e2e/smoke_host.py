#!/usr/bin/env python3
"""Manual smoke test for hibo using the mock model."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))


def wait_file(path, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(path):
            try:
                return json.load(open(path, encoding="utf-8"))
            except Exception:
                pass
        time.sleep(0.1)
    raise RuntimeError(f"timeout waiting for {path}")


def http(url, token=None, method="GET", body=None, headers=None, raw=None):
    data = raw
    hdrs = dict(headers or {})
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        hdrs.setdefault("Content-Type", "application/json")
    if token:
        hdrs["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=hdrs)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, resp.read().decode("utf-8")
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode("utf-8")


def main():
    tmp = tempfile.mkdtemp(prefix="hibo-smoke-")
    home = os.path.join(tmp, "home")
    workspace = os.path.join(tmp, "work")
    os.makedirs(home)
    os.makedirs(workspace)
    port_file = os.path.join(tmp, "mock.port")
    mock = subprocess.Popen(
        [sys.executable, os.path.join(ROOT, "test", "e2e", "mock_openai.py"), "--port-file", port_file],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    host = None
    try:
        mock_port = wait_file_text(port_file)
        config = f"""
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
        with open(os.path.join(home, "config.toml"), "w", encoding="utf-8") as handle:
            handle.write(config)
        binary = os.path.join(ROOT, "target", "debug", "hibo.exe")
        if not os.path.exists(binary):
            binary = os.path.join(ROOT, "target", "debug", "hibo")
        host = subprocess.Popen(
            [binary, "--home", home, "--workspace", workspace],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        info = wait_file(os.path.join(home, "run", "api.json"))
        base = f"http://127.0.0.1:{info['port']}"
        token = info["token"]
        print("health", http(base + "/health"))
        status, info_body = http(base + "/v1/info", token)
        print("info", status, info_body)
        assert status == 200 and json.loads(info_body)["capabilities"].get("complete") is True
        status, body = http(
            base + "/v1/complete",
            token,
            method="POST",
            body={"prompt": "title me", "system": "short titles", "thinking": "off"},
        )
        print("complete", status, body)
        assert status == 200, (status, body)
        completed = json.loads(body)
        assert completed["text"] == "echo:title me|users:1", completed
        assert completed["finish"] == "normal", completed
        assert completed["usage"] == {"input_tokens": 10, "output_tokens": 3}, completed
        status, body = http(base + "/v1/complete", token, method="POST", body={"prompt": "no usage"})
        print("complete no usage", status, body)
        assert status == 200, (status, body)
        completed = json.loads(body)
        assert completed["text"] == "echo:no usage|users:1", completed
        assert completed["usage"] is None, completed
        status, body = http(base + "/v1/complete", token, method="POST", body={"prompt": "   "})
        print("complete invalid", status, body)
        assert status == 400 and json.loads(body)["error"]["code"] == "invalid_argument", (status, body)
        status, body = http(
            base + "/v1/complete", token, method="POST", body={"prompt": "hi", "thinking": "   "}
        )
        print("complete blank thinking", status, body)
        assert status == 400 and json.loads(body)["error"]["code"] == "invalid_argument", (status, body)
        status, body = http(
            base + "/v1/complete", token, method="POST", body={"prompt": "mock auth failure"}
        )
        print("complete model error", status, body)
        assert status == 502, (status, body)
        error = json.loads(body)["error"]
        assert error["code"] == "auth" and error["retryable"] is False, error
        status, body = http(base + "/v1/complete", method="POST", body={"prompt": "no token"})
        assert status == 401, (status, body)
        turns_dir = os.path.join(home, "data", "turns")
        if os.path.isdir(turns_dir):
            assert not os.listdir(turns_dir), os.listdir(turns_dir)
        status, body = http(
            base + "/v1/sessions/s1/messages",
            token,
            method="POST",
            body={
                "client_id": "c1",
                "delivery": "steer",
                "input": {"text": "hello world"},
            },
        )
        print("submit", status, body)
        deadline = time.time() + 15
        while time.time() < deadline:
            status, snap = http(base + "/v1/sessions/s1", token)
            parsed = json.loads(snap)
            if parsed["active_turn"] is None and parsed["turns"]:
                print("snapshot", json.dumps(parsed, indent=2)[:2000])
                break
            time.sleep(0.2)
        status, events = http(base + "/v1/sessions/s1/events", token)
        print("events", status, events[:2000])
        # steer mid-tool test
        http(
            base + "/v1/sessions/s2/messages",
            token,
            method="POST",
            body={"client_id": "s2-1", "delivery": "steer", "input": {"text": "call sleep please"}},
        )
        time.sleep(0.3)
        status, body = http(
            base + "/v1/sessions/s2/messages",
            token,
            method="POST",
            body={"client_id": "s2-2", "delivery": "steer", "input": {"text": "steer remember banana"}},
        )
        print("steer submit", status, body)
        deadline = time.time() + 15
        while time.time() < deadline:
            _, snap = http(base + "/v1/sessions/s2", token)
            parsed = json.loads(snap)
            if parsed["active_turn"] is None and len(parsed["turns"]) >= 1 and parsed["turns"][-1]["status"] != "running":
                print("steer turns", parsed["turns"])
                text = parsed["turns"][-1]["final_text"]
                assert text == "steered: banana", text
                break
            time.sleep(0.2)
        else:
            raise RuntimeError("steer timeout")
        # interrupt test
        http(
            base + "/v1/sessions/s3/messages",
            token,
            method="POST",
            body={"client_id": "s3-1", "delivery": "steer", "input": {"text": "long sleep please"}},
        )
        time.sleep(0.3)
        status, body = http(
            base + "/v1/sessions/s3/messages",
            token,
            method="POST",
            body={"client_id": "s3-2", "delivery": "interrupt", "input": {"text": "say hello now"}},
        )
        print("interrupt submit", status, body)
        deadline = time.time() + 15
        while time.time() < deadline:
            _, snap = http(base + "/v1/sessions/s3", token)
            parsed = json.loads(snap)
            if len(parsed["turns"]) >= 2 and parsed["active_turn"] is None:
                print("interrupt turns", parsed["turns"])
                assert parsed["turns"][0]["status"] == "canceled", parsed["turns"]
                assert parsed["turns"][1]["final_text"] == "echo:say hello now|users:1", parsed["turns"]
                break
            time.sleep(0.2)
        else:
            raise RuntimeError("interrupt timeout")
        print("OK")
    finally:
        if host:
            host.kill()
        mock.kill()
        shutil.rmtree(tmp, ignore_errors=True)


def wait_file_text(path, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(path):
            text = open(path, encoding="utf-8").read().strip()
            if text:
                return int(text)
        time.sleep(0.05)
    raise RuntimeError("timeout waiting for port")


if __name__ == "__main__":
    main()
