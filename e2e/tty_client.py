#!/usr/bin/env python3
"""Drives `proxbox exec -it` and `proxbox shell` on a real terminal, as a person
at a keyboard would, for e2e runs.

Usage:
  tty_client.py PROXBOX_BINARY BOX

Prints one PASS or FAIL line per check and exits 1 if any failed.
"""

import fcntl
import os
import pty
import re
import select
import struct
import sys
import termios
import time

failures = 0


def check(name, ok, detail=""):
    global failures
    if ok:
        print(f"PASS {name}", flush=True)
    else:
        failures += 1
        print(f"FAIL {name} {detail!r}".rstrip(), flush=True)


class Session:
    """The CLI on a terminal of its own (it is the session leader's child, so
    the terminal is its controlling terminal and resizes reach it)."""

    def __init__(self, argv, rows=30, cols=100):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.environ["TERM"] = "xterm-256color"
            os.execv(argv[0], argv)
        self.resize(rows, cols)
        self.seen = b""

    def resize(self, rows, cols):
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

    def send(self, text):
        os.write(self.fd, text.encode())

    def expect(self, pattern, timeout=20):
        """Reads until `pattern` (a regex) shows up; returns the match or None."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            m = re.search(pattern, self.seen.decode(errors="replace"))
            if m:
                self.seen = self.seen[m.end():] if m.end() <= len(self.seen) else b""
                return m
            r, _, _ = select.select([self.fd], [], [], 0.2)
            if r:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:
                    break
                if not data:
                    break
                self.seen += data
        return None

    def wait(self, timeout=20):
        """The CLI's exit code, or None if it did not exit in time."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                os.read(self.fd, 65536)
            except OSError:
                pass
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                return os.waitstatus_to_exitcode(status)
            time.sleep(0.1)
        os.kill(self.pid, 9)
        return None


def main():
    cli, box = sys.argv[1], sys.argv[2]

    # Keys typed before the shell is ready must still reach it.
    s = Session([cli, "exec", "-it", box, "sh"])
    s.send('echo ear"ly"-input\n')
    m = s.expect(r"early-input\s")
    check("keys typed while the command starts reach it", m is not None, s.seen[-200:])
    s.send("exit\n")
    s.wait()

    s = Session([cli, "exec", "-it", box, "sh"])
    check("exec -it shows the shell's prompt", s.expect(r"[#$] ") is not None, s.seen[-200:])
    s.send('tty; stty size; echo "TE""RM=$TERM"\n')
    m = s.expect(r"(/dev/pts/\d+)")
    check("exec -it runs the command on a terminal", m is not None, s.seen[-200:])
    m = s.expect(r"(\d+) (\d+)\s")
    check("the terminal has this window's size (30 100)", m is not None and m.groups() == ("30", "100"),
          m.groups() if m else s.seen[-200:])
    m = s.expect(r"TERM=(\S+)")
    check("TERM comes from this terminal", m is not None and m.group(1) == "xterm-256color",
          m.group(1) if m else s.seen[-200:])
    s.resize(40, 120)
    time.sleep(1)
    s.send("stty size\n")
    m = s.expect(r"40 120")
    check("a window resize reaches the box", m is not None, s.seen[-200:])
    s.send("sleep 60\n")
    time.sleep(1)
    s.send("\x03")
    s.send('echo after"-"ctrl-c\n')
    m = s.expect(r"after-ctrl-c\s")
    check("Ctrl-C stops the command in the box, not the CLI", m is not None, s.seen[-200:])
    s.send("exit 3\n")
    code = s.wait()
    check("exec -it exits with the command's code (3)", code == 3, code)

    s = Session([cli, "shell", box])
    check("proxbox shell shows a prompt", s.expect(r"[#$] ") is not None, s.seen[-200:])
    s.send('echo SH"ELL0"=$0; id -un\n')
    m = s.expect(r"SHELL0=(\S+)")
    check("proxbox shell starts a login shell", m is not None and m.group(1) in ("-bash", "-sh", "bash", "sh"),
          m.group(1) if m else s.seen[-200:])
    m = s.expect(r"\broot\b")
    check("proxbox shell runs as root by default", m is not None, s.seen[-200:])
    s.send("exit\n")
    code = s.wait()
    check("proxbox shell exits 0 after exit", code == 0, code)

    s = Session([cli, "exec", "-it", "--timeout", "3", box, "sh", "-c", "sleep 300 & sleep 301"])
    code = s.wait(timeout=30)
    check("exec -it --timeout stops the command with 124", code == 124, code)

    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
