#!/usr/bin/env python3
"""Check the macOS missing-tmux flow without installing real packages."""
import errno
import os
from pathlib import Path
import pty
import select
import subprocess
import sys
import tempfile
import time


def run(binary, directory, *args, answer=None):
    master, slave = pty.openpty()
    with subprocess.Popen(
        [binary, *args], env={**os.environ, "PATH": str(directory), "QIN_API_KEY": "test-secret"},
        stdin=slave, stdout=slave, stderr=slave,
    ) as process:
        os.close(slave)
        transcript = bytearray()
        deadline = time.monotonic() + 10
        try:
            while time.monotonic() < deadline:
                if not select.select([master], [], [], 0.1)[0]:
                    continue
                try:
                    chunk = os.read(master, 4096)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    chunk = b""
                if not chunk:
                    return process.wait(timeout=2), bytes(transcript)
                transcript.extend(chunk)
                if answer is not None and b"[y/N]" in transcript:
                    assert not (directory / "brew-ran").exists()
                    os.write(master, answer)
                    answer = None
            raise AssertionError(f"Timed out waiting for TUI startup: {transcript!r}")
        finally:
            os.close(master)
            if process.poll() is None:
                process.kill()


def main():
    assert sys.platform == "darwin", "This smoke test uses a stub Homebrew executable"
    binary = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="qin-tui-install-") as temp:
        directory = Path(temp)
        brew = directory / "brew"
        brew.write_text("""#!/bin/sh
set -eu
test "$1" = install && test "$2" = tmux
test -z "${QIN_API_KEY:-}"
bin=${0%/*}
printf 'installed' > "$bin/brew-ran"
/bin/mv "$bin/tmux-stub" "$bin/tmux"
""")
        brew.chmod(0o755)
        tmux = directory / "tmux-stub"
        tmux.write_text("""#!/bin/sh
test "$1" = -u
printf 'QIN_TMUX_LAUNCHED\\n'
""")
        tmux.chmod(0o755)

        code, output = run(binary, directory, "--yes", "tui", answer=b"n\n")
        assert code != 0 and b"installation declined" in output, output
        assert not (directory / "brew-ran").exists()
        code, output = run(binary, directory, "--dry-run", "tui")
        assert code != 0 and b"prevents installation" in output and b"[y/N]" not in output, output
        assert not (directory / "brew-ran").exists()
        code, output = run(binary, directory, "tui", answer=b"y\n")
        assert code == 0 and b"QIN_TMUX_LAUNCHED" in output, output
        assert (directory / "brew-ran").read_text() == "installed"
        print("TUI installer smoke passed: explicit approval, denial and dry-run, automatic launch")


if __name__ == "__main__":
    main()
