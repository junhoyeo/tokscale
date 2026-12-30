"""Exercise TUI double-click timing in a real PTY, including stalled output."""

from __future__ import annotations

import argparse
import errno
import fcntl
import json
import os
import pty
import re
import select
import signal
import struct
import subprocess
import tempfile
import termios
import time
from pathlib import Path

DEADLINE_SECONDS = 5
CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
OSC = re.compile(rb"\x1b\].*?(?:\x07|\x1b\\)", re.DOTALL)
CASES = ("normal-double-click", "stalled-slow-clicks")
FIRST_MODEL_ROW = 6  # 1-based terminal row: header(3) + border(1) + table header(1) + row 0
MODEL_CLICK_COL = 10


def child_tty_setup() -> None:
    """Make the slave the child's controlling terminal before exec."""
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def sgr_mouse(button: int, col1: int, row1: int, release: bool = False) -> bytes:
    suffix = "m" if release else "M"
    return f"\x1b[<{button};{col1};{row1}{suffix}".encode()


class Probe:
    def __init__(self, binary: Path, case: str, root: Path) -> None:
        self.case = case
        self.output = bytearray()
        config = root / ".config" / "tokscale"
        cache = config / "cache"
        cache.mkdir(parents=True)
        (config / "settings.json").write_text(
            json.dumps({"autoRefreshEnabled": False, "tuiLanguage": "en"})
        )
        now = int(time.time())
        empty = {"timestamp": now, "data": {}}
        for name in (
            "pricing-litellm.json",
            "pricing-openrouter.json",
            "pricing-models-dev.json",
        ):
            (cache / name).write_text(json.dumps(empty))

        project = root / ".claude" / "projects" / "demo"
        project.mkdir(parents=True)
        lines = [
            json.dumps(
                {
                    "type": "assistant",
                    "timestamp": f"2026-01-02T12:00:{i:02d}Z",
                    "sessionId": f"sess-{i}",
                    "requestId": f"req-{i}",
                    "message": {
                        "id": f"msg-{i}",
                        "model": f"claude-test-model-{i:02d}",
                        "usage": {"input_tokens": 1000 + i * 100, "output_tokens": 500},
                    },
                }
            )
            for i in range(10)
        ]
        (project / "chat.jsonl").write_text("\n".join(lines) + "\n")

        env = {
            key: value
            for key, value in os.environ.items()
            if key.startswith(("DYLD_", "LD_LIBRARY_PATH"))
        }
        env.update(
            {
                "HOME": str(root),
                "TOKSCALE_CONFIG_DIR": str(config),
                "TMPDIR": str(root),
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "TERM": "xterm-256color",
                "LANG": "C",
            }
        )

        master, slave = pty.openpty()
        self.master = master
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        args = [str(binary), "--no-spinner", "--offline", "tui"]
        try:
            self.process = subprocess.Popen(
                args,
                stdin=slave,
                stdout=slave,
                stderr=slave,
                env=env,
                cwd=root,
                preexec_fn=child_tty_setup,  # noqa: PLW1509
            )
        except BaseException:
            os.close(master)
            raise
        finally:
            os.close(slave)
        os.set_blocking(master, False)

    @property
    def text(self) -> str:
        return CSI.sub(b"", OSC.sub(b"", bytes(self.output))).decode(errors="replace")

    def drain(self, quiet_seconds: float = 0.25, max_seconds: float = 2.0) -> None:
        deadline = time.monotonic() + max_seconds
        last_data = time.monotonic()
        while time.monotonic() < deadline:
            ready, _, _ = select.select([self.master], [], [], 0.05)
            if ready:
                try:
                    chunk = os.read(self.master, 65536)
                except BlockingIOError:
                    continue
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                self.output.extend(chunk)
                last_data = time.monotonic()
            elif time.monotonic() - last_data >= quiet_seconds:
                break

    def read_until(self, predicate, description: str) -> None:
        end = time.monotonic() + DEADLINE_SECONDS
        while not predicate():
            if time.monotonic() >= end:
                raise AssertionError(
                    f"{description} timed out; output={self.text[-4000:]!r}"
                )
            ready, _, _ = select.select([self.master], [], [], 0.05)
            if ready:
                try:
                    chunk = os.read(self.master, 65536)
                except BlockingIOError:
                    continue
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    chunk = b""
                if chunk:
                    self.output.extend(chunk)
            if self.process.poll() is not None and not predicate():
                raise AssertionError(f"TUI exited before {description}; output={self.text!r}")

    def click_row(self, offset: int = 0) -> None:
        row = FIRST_MODEL_ROW + offset
        os.write(self.master, sgr_mouse(0, MODEL_CLICK_COL, row, False))
        os.write(self.master, sgr_mouse(0, MODEL_CLICK_COL, row, True))

    def run(self) -> None:
        self.read_until(
            lambda: "overview" in self.text.lower() and "models" in self.text.lower(),
            "visible first frame",
        )
        # Overview -> Usage -> Models
        os.write(self.master, b"\t\t")
        self.read_until(
            lambda: "claude-test-model-00" in self.text,
            "Models tab rows",
        )
        self.drain(quiet_seconds=0.2, max_seconds=1.0)
        self.output.clear()

        if self.case == "normal-double-click":
            self.click_row(0)
            time.sleep(0.05)
            self.click_row(0)
            self.read_until(
                lambda: "Daily Trend:" in self.text,
                "normal double-click opens model trend",
            )
        elif self.case == "stalled-slow-clicks":
            # Stop reading from master and force full redraws via FocusGained
            # so the PTY output buffer fills and terminal.draw() blocks.
            for _ in range(30):
                os.write(self.master, b"\x1b[I")
            time.sleep(0.2)

            # Fill the 32-event input channel so the reader blocks on send.
            for _ in range(40):
                os.write(
                    self.master,
                    sgr_mouse(64, MODEL_CLICK_COL, FIRST_MODEL_ROW, False),
                )
            time.sleep(0.15)

            # Send two clicks on row 2 (claude-test-model-02) more than 400 ms
            # apart while terminal output is still blocked.
            self.click_row(2)
            time.sleep(0.55)
            self.click_row(2)

            # Resume output and drain the full backlog.
            self.drain(quiet_seconds=0.4, max_seconds=3.0)
            assert "Daily Trend:" not in self.text, (
                "two clicks >400ms apart during stalled output opened model trend"
            )

            # Verify the clicks were not lost: row 2 is now selected, so Enter
            # opens claude-test-model-02 rather than row 0 (claude-test-model-00).
            self.output.clear()
            os.write(self.master, b"\r")
            self.read_until(
                lambda: "Daily Trend: claude-test-model-02" in self.text,
                "stalled clicks still selected row 2",
            )
            os.write(self.master, b"\x1b")
            self.drain(quiet_seconds=0.2, max_seconds=1.0)

            # After the backlog drains, real double-clicks must work again.
            self.output.clear()
            self.click_row(0)
            time.sleep(0.05)
            self.click_row(0)
            self.read_until(
                lambda: "Daily Trend: claude-test-model-00" in self.text,
                "post-stall real double-click opens model trend",
            )

        os.write(self.master, b"q")
        self.read_until(lambda: self.process.poll() is not None, "q exits TUI")
        status = self.process.wait(timeout=DEADLINE_SECONDS)
        assert status == 0, f"TUI exited with status {status}: {self.text[-2000:]!r}"

    def close(self) -> None:
        try:
            os.killpg(self.process.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        except PermissionError:
            if self.process.poll() is None:
                self.process.terminate()
        try:
            self.process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            os.killpg(self.process.pid, signal.SIGKILL)
            self.process.wait(timeout=2)
        finally:
            os.close(self.master)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--case", choices=CASES, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="tokscale-tui-double-click-") as directory:
        probe = Probe(args.binary.resolve(strict=True), args.case, Path(directory))
        try:
            probe.run()
        finally:
            probe.close()


if __name__ == "__main__":
    main()
