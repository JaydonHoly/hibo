"""Thin Python client for the local Agent Host HTTP/SSE protocol."""

from __future__ import annotations

import http.client
import json
import os
import subprocess
import time
import uuid
from pathlib import Path
from urllib.parse import quote, urlparse

_DEFAULT_TIMEOUT = object()


class AgentError(Exception):
    def __init__(self, code="internal", message="agent host error", retryable=False, status=0, request_id=""):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message
        self.retryable = retryable
        self.status = status
        self.request_id = request_id


def new_client_id() -> str:
    return str(uuid.uuid4())


def _parse_error(status, body):
    try:
        parsed = json.loads(body.decode("utf-8")) if body else {}
    except Exception:
        parsed = {}
    error = parsed.get("error", {}) if isinstance(parsed, dict) else {}
    return AgentError(
        code=error.get("code", "http_error"),
        message=error.get("message", f"HTTP {status}"),
        retryable=bool(error.get("retryable", False)),
        status=status,
        request_id=error.get("request_id", ""),
    )


def _wait_discovery(home, timeout):
    file = Path(home) / "run" / "api.json"
    deadline = time.time() + timeout
    last_error = None
    while time.time() < deadline:
        try:
            text = file.read_text(encoding="utf-8")
            if text.strip():
                return json.loads(text)
        except Exception as error:
            last_error = error
        time.sleep(0.05)
    raise AgentError("host_unavailable", f"hibo discovery file not ready at {home}: {last_error}", True)


class AgentClient:
    def __init__(self, base_url, token, timeout=120, process=None):
        self.base_url = base_url.rstrip("/")
        parsed = urlparse(self.base_url)
        self.host = parsed.hostname or "127.0.0.1"
        self.port = parsed.port or 80
        self.token = token
        self.timeout = timeout
        self._process = process

    @classmethod
    def connect(
        cls,
        home=None,
        base_url=None,
        token=None,
        launch=False,
        binary=None,
        workspace=None,
        timeout=15,
        request_timeout=120,
    ):
        if base_url and token:
            return cls(base_url, token, timeout=request_timeout)
        if not home:
            raise AgentError("invalid_argument", "home or base_url/token is required")
        api_file = Path(home) / "run" / "api.json"
        process = None
        if not api_file.exists():
            if not launch:
                raise AgentError(
                    "host_unavailable",
                    f"hibo is not running for {home} (pass launch=True to start it)",
                    True,
                )
            executable = binary or os.environ.get("HIBO_BINARY", "hibo")
            process = subprocess.Popen(
                [executable, "--home", str(home), "--workspace", str(workspace or os.getcwd())],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        info = _wait_discovery(home, timeout)
        return cls(f"http://127.0.0.1:{info['port']}", info["token"], timeout=request_timeout, process=process)

    def stop_host(self):
        if self._process is not None and self._process.poll() is None:
            self._process.kill()

    def _request(self, method, route, body=None, headers=None, raw=None, timeout=_DEFAULT_TIMEOUT):
        if timeout is _DEFAULT_TIMEOUT:
            timeout = self.timeout
        connection = http.client.HTTPConnection(self.host, self.port, timeout=timeout)
        request_headers = {"Authorization": f"Bearer {self.token}"}
        if headers:
            request_headers.update(headers)
        payload = raw
        if body is not None:
            payload = json.dumps(body).encode("utf-8")
            request_headers.setdefault("Content-Type", "application/json")
        try:
            connection.request(method, route, body=payload, headers=request_headers)
            response = connection.getresponse()
            data = response.read()
            status = response.status
        finally:
            connection.close()
        if status == 204:
            return None
        parsed = None
        if data:
            try:
                parsed = json.loads(data.decode("utf-8"))
            except Exception:
                parsed = None
        if status < 200 or status >= 300:
            raise _parse_error(status, data)
        return parsed

    def health(self):
        connection = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        try:
            connection.request("GET", "/health")
            response = connection.getresponse()
            data = response.read()
            if response.status != 200:
                raise _parse_error(response.status, data)
            return json.loads(data.decode("utf-8"))
        finally:
            connection.close()

    def info(self):
        return self._request("GET", "/v1/info")

    def upload_attachment(self, name, data, media_type="application/octet-stream"):
        if isinstance(data, str):
            data = data.encode("utf-8")
        safe_name = "".join(ch if 32 <= ord(ch) <= 126 else "_" for ch in name)
        return self._request(
            "POST",
            "/v1/attachments",
            raw=data,
            headers={"Content-Type": media_type, "X-File-Name": safe_name},
        )

    def complete(self, prompt, system=None, thinking=None, timeout=None):
        body = {"prompt": prompt}
        if system is not None:
            body["system"] = system
        if thinking is not None:
            body["thinking"] = thinking
        return self._request("POST", "/v1/complete", body=body, timeout=timeout)

    def session(self, session_id):
        return Session(self, session_id)


class Session:
    def __init__(self, client, session_id):
        self.client = client
        self.session_id = session_id

    def _path(self, suffix=""):
        return f"/v1/sessions/{quote(self.session_id, safe='')}{suffix}"

    def submit_message(self, client_id, text="", delivery="steer", attachment_ids=None):
        if not client_id:
            raise ValueError("client_id is required")
        return self.client._request(
            "POST",
            self._path("/messages"),
            body={
                "client_id": client_id,
                "delivery": delivery,
                "input": {"text": text, "attachment_ids": list(attachment_ids or [])},
            },
        )

    def cancel(self):
        return self.client._request("POST", self._path("/cancel"))

    def resume(self):
        return self.client._request("POST", self._path("/resume"))

    def snapshot(self):
        return self.client._request("GET", self._path())

    def events_json(self, after=0):
        return self.client._request("GET", self._path(f"/events?after={after}"))

    def turn(self, turn_id):
        return self.client._request("GET", f"/v1/turns/{quote(turn_id, safe='')}")

    def turn_events(self, turn_id, after=0):
        return self.client._request("GET", f"/v1/turns/{quote(turn_id, safe='')}/events?after={after}")

    def delete_data(self):
        return self.client._request("DELETE", self._path("/data"))

    def wait_for_idle(self, timeout=15, poll=0.1):
        deadline = time.time() + timeout
        while time.time() < deadline:
            snapshot = self.snapshot()
            turns = snapshot.get("turns") or []
            if (
                snapshot.get("active_turn") is None
                and not snapshot.get("pending_inputs")
                and (not turns or turns[-1].get("status") != "running")
            ):
                return snapshot
            time.sleep(poll)
        raise AgentError("timeout", f"session {self.session_id} did not become idle", True)

    def events(self, after=0, turn_id=None, reconnect=True):
        return EventStream(self, after=after, turn_id=turn_id, reconnect=reconnect)


class EventStream:
    def __init__(self, session, after=0, turn_id=None, reconnect=True):
        self.session = session
        self.client = session.client
        self.cursor = after
        self.turn_id = turn_id
        self.reconnect = reconnect
        self._closed = False
        self._connection = None
        self._response = None

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()
        return False

    def close(self):
        self._closed = True
        self._close_connection()

    def _close_connection(self):
        if self._connection is not None:
            try:
                self._connection.close()
            except Exception:
                pass
        self._connection = None
        self._response = None

    def _connect(self):
        self._close_connection()
        route = (
            f"/v1/turns/{quote(self.turn_id, safe='')}/events"
            if self.turn_id
            else self.session._path("/events")
        )
        connection = http.client.HTTPConnection(self.client.host, self.client.port, timeout=None)
        connection.request(
            "GET",
            f"{route}?after={self.cursor}",
            headers={
                "Authorization": f"Bearer {self.client.token}",
                "Accept": "text/event-stream",
            },
        )
        response = connection.getresponse()
        if response.status != 200:
            data = response.read()
            connection.close()
            raise _parse_error(response.status, data)
        self._connection = connection
        self._response = response

    def __iter__(self):
        return self

    def __next__(self):
        while not self._closed:
            try:
                if self._response is None:
                    self._connect()
                frame = []
                while True:
                    line = self._response.readline()
                    if not line:
                        raise ConnectionError("SSE connection closed")
                    text = line.decode("utf-8", errors="replace").rstrip("\r\n")
                    if text == "":
                        if frame:
                            break
                        continue
                    frame.append(text)
                event = _parse_sse_frame(frame)
                if event is None:
                    continue
                cursor = event.get("cursor")
                if cursor is not None:
                    try:
                        self.cursor = max(self.cursor, int(cursor))
                    except Exception:
                        pass
                return event
            except GeneratorExit:
                self.close()
                raise
            except Exception:
                self._close_connection()
                if self._closed:
                    raise StopIteration
                if not self.reconnect:
                    raise
                time.sleep(0.1)
        raise StopIteration


def _parse_sse_frame(lines):
    event_name = None
    event_id = None
    data_lines = []
    for line in lines:
        if not line or line.startswith(":"):
            continue
        if ":" in line:
            field, value = line.split(":", 1)
            if value.startswith(" "):
                value = value[1:]
        else:
            field, value = line, ""
        if field == "event":
            event_name = value
        elif field == "id":
            event_id = value
        elif field == "data":
            data_lines.append(value)
    if not data_lines:
        return None
    try:
        payload = json.loads("\n".join(data_lines))
    except Exception:
        return None
    if not payload.get("type") and event_name:
        payload["type"] = event_name
    if "cursor" not in payload:
        payload["cursor"] = event_id
    return payload
