#!/usr/bin/env python3
"""Exercise TUI terminal ownership, approval cancellation, and reconnection.

Usage: python3 scripts/tui-smoke.py [path/to/qin] [--reconnect]
Uses a local model stub. The reconnect check requires tmux.
"""
import errno
import fcntl
import hashlib
import http.server
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time


def call(identifier, command, **kwargs):
    return {"id": identifier, "type": "function", "function": {
        "name": "shell", "arguments": json.dumps({"command": command, **kwargs})}}


def patch(identifier, path, old_text, new_text):
    return {"id": identifier, "type": "function", "function": {
        "name": "apply_patch", "arguments": json.dumps({
            "path": path, "old_text": old_text, "new_text": new_text})}}


class Model(http.server.BaseHTTPRequestHandler):
    requests = []

    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.requests.append(request)
        messages = request["messages"]
        turn = sum(message["role"] == "user" for message in messages)
        last_user = max(index for index, message in enumerate(messages) if message["role"] == "user")
        current_turn_has_tool = any(message["role"] == "tool" for message in messages[last_user + 1:])
        if "<user_request>\nreconnect smoke\n</user_request>" in messages[last_user]["content"]:
            if current_turn_has_tool:
                message = {"role": "assistant", "content": "QIN_RECONNECTED"}
            else:
                message = {"role": "assistant", "content": None, "tool_calls": [
                    call("offline-output", "printf 'QIN_BEFORE_DISCONNECT\\n'; while [ ! -f reconnect-continue ]; do sleep 0.1; done; printf 'QIN_OFFLINE\\n'"),
                    call("offline-approval", "rm protected-file"),
                    call("offline-input", "printf 'QIN_WAITING_FOR_INPUT\\n'; read answer; test \"$answer\" = resumed-answer && test -f protected-file", interactive=True),
                ]}
        elif turn == 1 and not current_turn_has_tool:
            message = {"role": "assistant", "content": None, "tool_calls": [
                call("captured", "test ! -t 0 && printf 'QIN_CAPTURED\\n'"),
                call("terminal", "printf 'QIN_PROMPT\\n'; read answer; test \"$answer\" = terminal-answer && test -t 0 && test -t 1 && test -t 2 && printf '\\033[32mQIN_DIRECT\\033[0m\\n'", interactive=True),
            ]}
        elif turn == 1:
            message = {"role": "assistant", "content": "QIN_FINISHED"}
        elif turn == 4 and not current_turn_has_tool:
            message = {"role": "assistant", "content": None, "tool_calls": [
                patch("live-yolo-patch", "patch-file", "keep\nold\nlegacy\n", "keep\nnew\n"),
            ]}
        elif turn == 4:
            message = {"role": "assistant", "content": "QIN_PATCH_FINISHED"}
        else:
            message = {"role": "assistant", "content": None, "tool_calls": [
                call(f"approval-{turn}", "rm protected-file"),
                call(f"later-{turn}", "printf unexpected > must-not-exist"),
            ]}
        body = json.dumps({"choices": [{"message": message, "finish_reason":
                                      "tool_calls" if message.get("tool_calls") else "stop"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def main():
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/release/qin").resolve()
    if not binary.is_file():
        raise SystemExit(f"Build qin first: binary missing at {binary}")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    pid = None
    descriptor = None
    try:
        with tempfile.TemporaryDirectory(prefix="qin-tui-smoke-") as temporary:
            directory = Path(temporary)
            config = directory / "config with spaces.toml;"
            config.write_text(f'''version = 1
default_model = "primary"
[models.primary]
base_url = "http://127.0.0.1:{server.server_port}/v1"
model = "smoke-model"
api_key = "local-test-only"
stream = false
[storage]
enabled = false
data_dir = "{directory}"
[agent]
wall_time_seconds = {20 if "--reconnect" in sys.argv else 5}
''')
            config.chmod(0o600)
            (directory / "protected-file").write_text("keep")
            (directory / "patch-file").write_text("keep\nold\nlegacy\n")
            reconnect = "--reconnect" in sys.argv
            observed = bytearray()
            answered_queries = 0

            def attach(cwd=directory):
                nonlocal pid, descriptor, answered_queries
                observed.clear()
                answered_queries = 0
                pid, descriptor = pty.fork()
                if pid == 0:
                    os.chdir(cwd)
                    os.environ["TERM"] = "xterm-256color"
                    args = [str(binary), "--config", str(config), "--yes", "tui"]
                    os.execv(str(binary), args if reconnect else [*args, "--local", "--quiet"])
                fcntl.ioctl(descriptor, termios.TIOCSWINSZ, struct.pack("HHHH", 35, 120, 0, 0))

            def until(*markers, timeout=10):
                nonlocal answered_queries
                deadline = time.monotonic() + timeout
                start = len(observed)
                while time.monotonic() < deadline:
                    plain = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", observed[start:])
                    compact = plain.replace(b" ", b"")
                    if all(marker.replace(b" ", b"") in compact for marker in markers):
                        return
                    ready, _, _ = select.select([descriptor], [], [], 0.1)
                    if ready:
                        try:
                            chunk = os.read(descriptor, 65536)
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            chunk = b""
                        if not chunk:
                            raise AssertionError(f"TUI exited before {markers!r}; tail={observed[-4000:]!r}")
                        observed.extend(chunk)
                        # A real terminal answers DSR cursor-position requests.
                        queries = observed.count(b"\x1b[6n")
                        for _ in range(queries - answered_queries):
                            os.write(descriptor, b"\x1b[1;1R")
                        answered_queries = queries
                raise AssertionError(f"Timed out waiting for {markers!r}; tail={observed[-1000:]!r}")

            attach()
            thread.start()
            until(b"Interactive agent")
            if reconnect:
                socket = "qin-" + hashlib.sha256(b"explicit\0" + os.fsencode(config)).hexdigest()[:32]
                tmux = ["tmux", "-L", socket]
                tmux_env = {**os.environ, "TMUX_TMPDIR": "/tmp"}

                def wait_for_client():
                    nonlocal pid
                    deadline = time.monotonic() + 5
                    while time.monotonic() < deadline:
                        ended, status = os.waitpid(pid, os.WNOHANG)
                        if ended:
                            pid = None
                            return os.waitstatus_to_exitcode(status)
                        time.sleep(0.05)
                    raise AssertionError("TUI client did not exit")

                def disconnect():
                    nonlocal descriptor
                    os.close(descriptor)
                    descriptor = None
                    wait_for_client()

                try:
                    other_dir = directory / "other"
                    other_dir.mkdir()
                    os.write(descriptor, b"reconnect smoke\r")
                    until(b"QIN_BEFORE_DISCONNECT")
                    disconnect()
                    (directory / "reconnect-continue").touch()

                    # Wait for the approval while the PTY client is gone.
                    deadline = time.monotonic() + 8
                    while time.monotonic() < deadline:
                        screen = subprocess.check_output([*tmux, "capture-pane", "-p"], env=tmux_env)
                        if (any(line.startswith(b"    QIN_OFFLINE") for line in screen.splitlines())
                                and b"Allow once" in screen and b"rm protected-file" in screen):
                            break
                        time.sleep(0.05)
                    else:
                        raise AssertionError(f"Detached turn did not reach approval: {screen!r}")

                    attach(other_dir)
                    until(b"QIN_OFFLINE", b"Allow once")
                    os.write(descriptor, b"n")
                    until(b"QIN_WAITING_FOR_INPUT")
                    # Explicit detach works while a command owns the terminal.
                    os.write(descriptor, b"\x02d")
                    assert wait_for_client() == 0
                    os.close(descriptor)
                    descriptor = None

                    attach(other_dir)
                    until(b"QIN_WAITING_FOR_INPUT")
                    os.write(descriptor, b"resumed-answer\n")
                    until(b"QIN_RECONNECTED", b"Ready")
                    requests = Model.requests
                    assert len(requests) == 2, "Reattach repeated the turn"
                    results = {m["tool_call_id"]: m["content"]
                               for m in requests[-1]["messages"] if m["role"] == "tool"}
                    assert "stdout: QIN_BEFORE_DISCONNECT\nQIN_OFFLINE" in results["offline-output"]
                    assert results["offline-input"].startswith("exit_code=0\n")
                    assert (directory / "protected-file").read_text() == "keep"
                    os.write(descriptor, b"/exit\r")
                    assert wait_for_client() == 0
                    check = subprocess.run([*tmux, "has-session", "-t", "qin"], env=tmux_env,
                                           capture_output=True, check=False)
                    assert check.returncode != 0, "Exiting left the hosted TUI running"
                    print("TUI reconnect smoke passed: offline output, pending approval, interactive input, clean exit")
                finally:
                    subprocess.run([*tmux, "kill-server"], env=tmux_env, capture_output=True, check=False)
                return

            # Complete /status locally, then edit "terminal smoke" with both arrows.
            os.write(descriptor, b"/st\t\r")
            until(b"Session  ")
            os.write(descriptor, b"terminal soe\x1b[D\x1b[Dm\x1b[Ck\r")
            until(b"QIN_PROMPT")
            os.write(descriptor, b"terminal-answer\n")
            until(b"QIN_FINISHED")
            time.sleep(0.2)
            assert b"\x1b[32mQIN_DIRECT\x1b[0m" in observed, "Interactive stdout lost TTY/control sequences"
            assert b"QIN_CAPTURED" in observed, "Ordinary output missing from TUI"
            messages = Model.requests[-1]["messages"]
            assert any(m["role"] == "user" and "<user_request>\nterminal smoke\n</user_request>" in m["content"]
                       for m in messages), messages
            results = {message["tool_call_id"]: message["content"] for message in messages if message["role"] == "tool"}
            assert results["captured"].startswith("exit_code=0\nstdout: QIN_CAPTURED")
            assert results["terminal"].startswith("exit_code=0\n[Interactive command output")

            os.write(descriptor, b"cancel approval\r")
            until(b"Allow once")
            os.write(descriptor, b"\x03")
            until(b"Turn cancelled by the user")
            os.write(descriptor, b"expire approval\r")
            until(b"Allow once")
            until(b"Turn ended with an error")

            # Start in auto, switch to always, then approve a live patch by
            # cycling through on-risk/auto to YOLO instead of pressing y.
            os.write(descriptor, b"\x1b[Z")
            os.write(descriptor, b"\x1b[Z")
            until(b"always")
            os.write(descriptor, b"live yolo patch\r")
            until(b"Allow once")
            os.write(descriptor, b"\x1b[Z")
            os.write(descriptor, b"\x1b[Z")
            os.write(descriptor, b"\x1b[Z")
            until(b"QIN_PATCH_FINISHED")
            time.sleep(0.2)
            assert (directory / "patch-file").read_text() == "keep\nnew\n"
            os.write(descriptor, b"/exit\r")
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                ended, status = os.waitpid(pid, os.WNOHANG)
                if ended:
                    pid = None
                    assert os.waitstatus_to_exitcode(status) == 0, status
                    break
                ready, _, _ = select.select([descriptor], [], [], 0.05)
                if ready:
                    try:
                        os.read(descriptor, 65536)
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
            assert pid is None, "TUI did not shut down"
            assert (directory / "protected-file").read_text() == "keep"
            assert not (directory / "must-not-exist").exists()
            state = json.loads((directory / "qin-session.json").read_text())
            messages = [entry["message"] for entry in state["session"]["messages"]]
            tool_results = {message["tool_call_id"]: message for message in messages if message["role"] == "tool"}
            assert set(tool_results) == {"captured", "terminal", "approval-2", "later-2", "approval-3", "later-3", "live-yolo-patch"}
            print("TUI smoke passed: captured output, terminal stdio/ANSI, live YOLO patch, cancel, approval deadline, paired results, shutdown")
    finally:
        if pid is not None:
            os.kill(pid, signal.SIGKILL)
        if descriptor is not None:
            os.close(descriptor)
        if pid is not None:
            os.waitpid(pid, 0)
        if thread.is_alive():
            server.shutdown()
            thread.join()
        server.server_close()


if __name__ == "__main__":
    main()
