import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdk" / "python"))

from agent_sdk import AgentClient, AgentError  # noqa: E402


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


class Stack:
    def __init__(self):
        self.tmp = tempfile.mkdtemp(prefix="agent-py-test-")
        self.home = os.path.join(self.tmp, "home")
        self.workspace = os.path.join(self.tmp, "work")
        os.makedirs(self.home)
        os.makedirs(self.workspace)
        port_file = os.path.join(self.tmp, "mock.port")
        self.mock = subprocess.Popen(
            [sys.executable, str(ROOT / "test" / "e2e" / "mock_openai.py"), "--port-file", port_file],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        mock_port = wait_file(port_file)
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
        Path(self.home, "config.toml").write_text(config, encoding="utf-8")
        binary = ROOT / "target" / "debug" / ("hibo.exe" if os.name == "nt" else "hibo")
        self.host = subprocess.Popen(
            [str(binary), "--home", self.home, "--workspace", self.workspace],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        api = json.loads(wait_file(os.path.join(self.home, "run", "api.json")))
        self.client = AgentClient.connect(base_url=f"http://127.0.0.1:{api['port']}")

    def close(self):
        self.host.kill()
        self.mock.kill()
        self.host.wait(timeout=5)
        self.mock.wait(timeout=5)
        shutil.rmtree(self.tmp, ignore_errors=True)


class ClientTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.stack = Stack()
        cls.client = cls.stack.client

    @classmethod
    def tearDownClass(cls):
        cls.stack.close()

    def wait_turns(self, session, count, timeout=20):
        deadline = time.time() + timeout
        while time.time() < deadline:
            snapshot = session.snapshot()
            turns = snapshot["turns"]
            if len(turns) >= count and turns[-1]["status"] != "running":
                return snapshot
            time.sleep(0.1)
        raise RuntimeError(f"timeout waiting for {count} turns in {session.session_id}")

    def collect_until_ended(self, session, **options):
        events = []
        stream = session.events(**options)
        try:
            for event in stream:
                events.append(event)
                if event["type"] == "turn.ended":
                    break
        finally:
            stream.close()
        return events

    def test_ask_multi_turn_context(self):
        session = self.client.session("py-multi")
        first = session.ask("first")
        self.assertEqual(first["text"], "echo:first|users:1")
        self.assertTrue(first["turn_id"].startswith("t_"))
        self.assertEqual(first["usage"], {"input_tokens": 10, "output_tokens": 3})
        second = session.ask("second")
        self.assertEqual(second["text"], "echo:second|users:2")
        snapshot = session.snapshot()
        self.assertEqual(len(snapshot["turns"]), 2)
        self.assertEqual(snapshot["turns"][-1]["text"], "echo:second|users:2")
        self.assertIsNone(snapshot["blocked"])

    def test_send_idempotency_and_events(self):
        session = self.client.session("py-events")
        receipt = session.send("streamed", client_id="c-1")
        events = self.collect_until_ended(session)
        duplicate = session.send("streamed", client_id="c-1")
        self.assertEqual(duplicate["message_id"], receipt["message_id"])
        accepted = [event for event in events if event["type"] == "message.accepted"]
        self.assertEqual(len(accepted), 1)
        delta = next(event for event in events if event["type"] == "model.delta")
        self.assertIsNone(delta["seq"])
        ended = next(event for event in events if event["type"] == "turn.ended")
        self.assertEqual(ended["data"]["status"], "completed")
        self.assertEqual(ended["data"]["text"], "echo:streamed|users:1")
        self.assertEqual(ended["data"]["usage"], {"input_tokens": 10, "output_tokens": 3})
        by_turn = self.collect_until_ended(session, turn_id=ended["turn_id"])
        self.assertTrue(all(event["turn_id"] == ended["turn_id"] for event in by_turn))

    def test_steer_and_next_turn(self):
        session = self.client.session("py-steer")
        session.send("call sleep please")
        time.sleep(0.25)
        session.send("steer remember banana", delivery="steer")
        snapshot = self.wait_turns(session, 1)
        self.assertEqual(len(snapshot["turns"]), 1)
        self.assertEqual(snapshot["turns"][0]["text"], "steered: banana")
        events = self.collect_until_ended(session)
        self.assertTrue(
            any(e["type"] == "input.consumed" and e["data"]["kind"] == "steer" for e in events)
        )

        next_session = self.client.session("py-next")
        next_session.send("call sleep please")
        next_session.send("after waiting", delivery="next_turn")
        snapshot = self.wait_turns(next_session, 2)
        self.assertEqual(len(snapshot["turns"]), 2)
        self.assertEqual(snapshot["turns"][1]["text"], "echo:after waiting|users:2")

    def test_interrupt_cancels_and_starts_next(self):
        session = self.client.session("py-interrupt")
        session.send("long sleep please")
        time.sleep(0.25)
        session.send("say hello now", delivery="interrupt")
        snapshot = self.wait_turns(session, 2, timeout=25)
        self.assertEqual(len(snapshot["turns"]), 2)
        self.assertEqual(snapshot["turns"][0]["status"], "canceled")
        self.assertEqual(snapshot["turns"][1]["text"], "echo:say hello now|users:1")

    def test_complete(self):
        result = self.client.complete("title me", system="short titles", thinking="off")
        self.assertEqual(result["text"], "echo:title me|users:1")
        self.assertEqual(result["finish"], "normal")
        self.assertEqual(result["usage"], {"input_tokens": 10, "output_tokens": 3})
        with self.assertRaises(AgentError) as context:
            self.client.complete("   ")
        self.assertEqual(context.exception.code, "invalid_argument")

    def test_control_and_blank_client_id(self):
        session = self.client.session("py-control")
        session.send("long sleep please")
        time.sleep(0.25)
        cancelled = session.cancel()
        self.assertIn("status", cancelled)
        deadline = time.time() + 15
        while time.time() < deadline:
            snapshot = session.snapshot()
            if snapshot["turns"] and snapshot["turns"][-1]["status"] == "canceled":
                break
            time.sleep(0.1)
        else:
            self.fail("cancel timeout")
        self.assertEqual(session.snapshot()["turns"][-1]["status"], "canceled")
        self.assertEqual(session.resume(), {"accepted": True})
        session.delete()
        with self.assertRaises(AgentError) as context:
            self.client.session("py-blank").send("hi", client_id="  ")
        self.assertEqual(context.exception.code, "invalid_argument")

    def test_attachments(self):
        attachment = self.client.upload_attachment("notes.txt", "hello attachment", "text/plain")
        self.assertTrue(attachment["id"].startswith("att_"))
        session = self.client.session("py-attach")
        result = session.ask("with file", attachments=[attachment["id"]])
        self.assertEqual(result["text"], "echo:with file [File: notes.txt]\nhello attachment|users:1")
        events = self.collect_until_ended(session)
        accepted = next(e for e in events if e["type"] == "message.accepted")
        self.assertEqual(len(accepted["data"]["attachments"]), 1)


if __name__ == "__main__":
    unittest.main()
