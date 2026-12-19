#!/usr/bin/env python3
"""Deterministic OpenAI-compatible streaming mock model for protocol tests."""

import argparse
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

if os.name == "nt":
    SLEEP_COMMAND = "ping -n 2 127.0.0.1 >nul"
    LONG_SLEEP_COMMAND = "ping -n 6 127.0.0.1 >nul"
else:
    SLEEP_COMMAND = "sleep 1"
    LONG_SLEEP_COMMAND = "sleep 5"


def last_user(messages):
    for message in reversed(messages):
        if message.get("role") == "user":
            content = message.get("content", "")
            if isinstance(content, list):
                return " ".join(
                    part.get("text", "")
                    for part in content
                    if isinstance(part, dict) and part.get("type") == "text"
                )
            return content or ""
    return ""


def has_tool_result_after_last_user(messages):
    seen_user = False
    for message in reversed(messages):
        if message.get("role") == "user":
            seen_user = True
            break
        if message.get("role") == "tool":
            return True
    return False


def decide(messages):
    text = last_user(messages)
    lower = text.lower()
    if "steer" in lower and "remember banana" in lower:
        return {"content": "steered: banana"}
    if has_tool_result_after_last_user(messages):
        return {"content": f"tool done for: {text}"}
    if "long sleep" in lower:
        return {
            "tool_call": {
                "id": "call_long",
                "name": "shell",
                "arguments": json.dumps({"command": LONG_SLEEP_COMMAND}),
            }
        }
    if "call sleep" in lower:
        return {
            "tool_call": {
                "id": "call_sleep",
                "name": "shell",
                "arguments": json.dumps({"command": SLEEP_COMMAND}),
            }
        }
    users = sum(1 for message in messages if message.get("role") == "user")
    return {"content": f"echo:{text}|users:{users}"}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        body = self.rfile.read(length)
        try:
            request = json.loads(body.decode("utf-8"))
        except Exception:
            self.send_error(400)
            return
        messages = request.get("messages", [])
        if "mock auth failure" in last_user(messages).lower():
            payload = json.dumps({"error": {"message": "mock auth rejected"}}).encode("utf-8")
            self.send_response(401)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
            return
        if "mock rate limit" in last_user(messages).lower():
            payload = json.dumps({"error": {"message": "mock rate limited"}}).encode("utf-8")
            self.send_response(429)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
            return
        decision = decide(messages)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def send(data):
            payload = data.encode("utf-8")
            self.wfile.write(f"{len(payload):x}\r\n".encode())
            self.wfile.write(payload)
            self.wfile.write(b"\r\n")
            self.wfile.flush()

        if "tool_call" in decision:
            call = decision["tool_call"]
            first = {
                "choices": [
                    {
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": call["id"],
                                    "type": "function",
                                    "function": {
                                        "name": call["name"],
                                        "arguments": call["arguments"],
                                    },
                                }
                            ]
                        }
                    }
                ]
            }
            send(f"data: {json.dumps(first)}\n\n")
            send(
                'data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}\n\n'
            )
            send("data: [DONE]\n\n")
        else:
            text = decision["content"]
            midpoint = max(1, len(text) // 2)
            chunks = [text[:midpoint], text[midpoint:]]
            for chunk in chunks:
                if not chunk:
                    continue
                event = {
                    "choices": [{"delta": {"content": chunk}}],
                }
                send(f"data: {json.dumps(event)}\n\n")
                time.sleep(0.02)
            final = {"choices": [{"delta": {}, "finish_reason": "stop"}]}
            if "no usage" not in text.lower():
                final["usage"] = {"prompt_tokens": 10, "completion_tokens": 3}
            send(f"data: {json.dumps(final)}\n\n")
            send("data: [DONE]\n\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--port-file")
    args = parser.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    port = server.server_address[1]
    if args.port_file:
        with open(args.port_file, "w", encoding="utf-8") as handle:
            handle.write(str(port))
    print(port, flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
