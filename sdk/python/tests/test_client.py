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

from agent_sdk import AgentClient, AgentError, new_client_id  # noqa: E402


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
        self.client = AgentClient.connect(base_url=f"http://127.0.0.1:{api['port']}", token=api["token"])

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

    def test_health_info_and_auth(self):
        self.assertEqual(self.client.health()["status"], "ok")
        info = self.client.info()
        self.assertEqual(info["protocol"], 1)
        self.assertEqual(info["capabilities"]["delivery"], ["steer", "interrupt", "next_turn"])
        bad = AgentClient(self.client.base_url, "wrong")
        with self.assertRaises(AgentError) as context:
            bad.info()
        self.assertEqual(context.exception.code, "unauthorized")

    def test_multi_turn_context(self):
        session = self.client.session("py-multi")
        session.submit_message(new_client_id(), "first")
        snapshot = session.wait_for_idle()
        self.assertEqual(snapshot["turns"][-1]["final_text"], "echo:first|users:1")
        session.submit_message(new_client_id(), "second")
        snapshot = session.wait_for_idle()
        self.assertEqual(len(snapshot["turns"]), 2)
        self.assertEqual(snapshot["turns"][-1]["final_text"], "echo:second|users:2")

    def test_idempotency_and_events(self):
        session = self.client.session("py-events")
        client_id = new_client_id()
        receipt = session.submit_message(client_id, "streamed")
        events = []
        stream = session.events()
        try:
            for event in stream:
                events.append(event)
                if event["type"] == "turn.ended":
                    break
        finally:
            stream.close()
        delta = next(event for event in events if event["type"] == "model.delta")
        self.assertIsNone(delta["cursor"])
        ended = next(event for event in events if event["type"] == "turn.ended")
        self.assertEqual(ended["data"]["end"]["status"], "completed")
        duplicate = session.submit_message(client_id, "streamed")
        self.assertEqual(duplicate["message_id"], receipt["message_id"])
        replay = session.events_json()
        accepted = [event for event in replay["events"] if event["type"] == "message.accepted"]
        self.assertEqual(len(accepted), 1)
        tail = session.events_json(after=int(ended["cursor"]))
        self.assertEqual(tail["events"], [])
        turn_events = session.turn_events(ended["turn_id"])
        self.assertTrue(all(event["turn_id"] == ended["turn_id"] for event in turn_events["events"]))

    def test_steer_and_next_turn(self):
        session = self.client.session("py-steer")
        session.submit_message(new_client_id(), "call sleep please")
        time.sleep(0.25)
        session.submit_message(new_client_id(), "steer remember banana", delivery="steer")
        snapshot = session.wait_for_idle(timeout=20)
        self.assertEqual(len(snapshot["turns"]), 1)
        self.assertEqual(snapshot["turns"][0]["final_text"], "steered: banana")
        events = session.events_json()["events"]
        self.assertTrue(any(e["type"] == "input.consumed" and e["data"]["kind"] == "steer" for e in events))

    def test_interrupt_cancels_and_starts_next(self):
        session = self.client.session("py-interrupt")
        session.submit_message(new_client_id(), "long sleep please")
        time.sleep(0.25)
        session.submit_message(new_client_id(), "say hello now", delivery="interrupt")
        snapshot = session.wait_for_idle(timeout=25)
        self.assertEqual(len(snapshot["turns"]), 2)
        self.assertEqual(snapshot["turns"][0]["status"], "canceled")
        self.assertEqual(snapshot["turns"][1]["final_text"], "echo:say hello now|users:1")

    def test_complete(self):
        result = self.client.complete("title me", system="short titles", thinking="off")
        self.assertEqual(result["text"], "echo:title me|users:1")
        self.assertEqual(result["finish"], "normal")
        self.assertEqual(result["usage"], {"input_tokens": 10, "output_tokens": 3})
        with self.assertRaises(AgentError) as context:
            self.client.complete("   ")
        self.assertEqual(context.exception.code, "invalid_argument")

    def test_next_turn_and_attachments(self):
        session = self.client.session("py-next")
        session.submit_message(new_client_id(), "call sleep please")
        session.submit_message(new_client_id(), "after waiting", delivery="next_turn")
        snapshot = session.wait_for_idle(timeout=20)
        self.assertEqual(len(snapshot["turns"]), 2)
        self.assertEqual(snapshot["turns"][1]["final_text"], "echo:after waiting|users:2")

        attachment = self.client.upload_attachment("notes.txt", "hello attachment", "text/plain")
        self.assertTrue(attachment["attachment_id"].startswith("att_"))
        session2 = self.client.session("py-attach")
        session2.submit_message(
            new_client_id(), "with file", attachment_ids=[attachment["attachment_id"]]
        )
        snapshot = session2.wait_for_idle()
        self.assertEqual(snapshot["turns"][-1]["status"], "completed")
        events = session2.events_json()["events"]
        accepted = next(e for e in events if e["type"] == "message.accepted")
        self.assertEqual(len(accepted["data"]["attachments"]), 1)


if __name__ == "__main__":
    unittest.main()
