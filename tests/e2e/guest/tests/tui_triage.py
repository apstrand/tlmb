#!/usr/bin/env python3
"""Drives `mailbox tui` in tmux down the `triage` scenario with `w` and `d`,
and checks after every step that no row moved but the one acted on.

See triage_model.py for the promise. Checks land in tui-triage-checks.json
beside the pane captures."""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from triage_model import STEPS, Model, compare  # noqa: E402

EVIDENCE = Path(os.environ.get("EVIDENCE", Path.home() / "mailbox-e2e-out"))
PANE = "mailbox-tui"
ROWS, COLS = 40, 120
CONTENT = ROWS - 3

SGR = re.compile(r"\x1b\[([0-9;:]*)m")
SUBJECT = re.compile(r"Triage (\d{2})")
CHECKS: list[dict] = []


def tmux(*args: str) -> str:
    return subprocess.run(
        ["tmux", *args], check=True, capture_output=True, text=True
    ).stdout


def screen() -> list[str]:
    return tmux("capture-pane", "-t", PANE, "-pe").split("\n")[:ROWS]


def settle() -> list[str]:
    last = screen()
    for _ in range(40):
        time.sleep(0.15)
        now = screen()
        if now == last:
            return now
        last = now
    return last


def reversed_on(line: str) -> bool:
    for m in SGR.finditer(line):
        params = [p for p in re.split("[;:]", m.group(1)) if p != ""]
        i = 0
        while i < len(params):
            p = params[i]
            if p in ("38", "48", "58") and i + 1 < len(params):
                i += 3 if params[i + 1] == "5" else 5
                continue
            if p == "7":
                return True
            i += 1
    return False


def listing(lines: list[str]) -> tuple[list[str], int | None]:
    """The subjects down the list, and the row the cursor is on.

    The first "Triage NN" on a line is the list's: a preview beside it can
    name a message too, but it is to the right."""
    rows: list[str] = []
    cursor = None
    for line in lines[1 : 1 + CONTENT]:
        m = SUBJECT.search(SGR.sub("", line))
        if not m:
            continue
        if cursor is None and reversed_on(line.split("Triage")[0] + "Triage"):
            cursor = len(rows)
        rows.append(m.group(1))
    return rows, cursor


def save(name: str, lines: list[str]) -> None:
    (EVIDENCE / f"tui-triage-{name}.txt").write_text("\n".join(lines))


def check(name: str, ok: bool, detail: str) -> None:
    CHECKS.append({"check": name, "ok": ok, "detail": detail})
    print(f"  {'PASS' if ok else 'FAIL'}  {name}: {detail}", flush=True)


def start() -> None:
    subprocess.run(["tmux", "kill-session", "-t", PANE], capture_output=True)
    tmux("new-session", "-d", "-s", PANE, "-x", str(COLS), "-y", str(ROWS))
    env = " ".join(
        f"{k}={os.environ[k]}"
        for k in ("MAILBOX_CONFIG", "MAILBOX_STATE_DIR", "MAILBOX_CLOCK")
        if k in os.environ
    )
    tmux("send-keys", "-t", PANE,
         f"export {env} MAILBOX_PASSWORD_E2E=testpass MAILBOX_NOTIFIER=none",
         "Enter")
    tmux("send-keys", "-t", PANE, "mailbox tui", "Enter")
    for _ in range(75):
        if listing(screen())[1] is not None:
            # The sync on open lands a moment later and redraws.
            time.sleep(2)
            return
        time.sleep(0.2)
    save("start-timeout", screen())
    sys.exit("the list never showed a selected 'Triage' row")


def main() -> int:
    EVIDENCE.mkdir(parents=True, exist_ok=True)
    model = Model()
    try:
        start()
        lines = settle()
        save("0-start", lines)
        ok, detail = compare(model, *listing(lines))
        check("starts unread first, cursor on top", ok, detail)
        for n, step in enumerate(STEPS, 1):
            for key in step:
                tmux("send-keys", "-t", PANE, key)
                model.press(key)
            lines = settle()
            label = "".join(step)
            save(f"{n}-{label}", lines)
            ok, detail = compare(model, *listing(lines))
            check(f"step {n} {' '.join(step)}", ok, detail)
        # A sync is what a real mailbox does every few minutes behind the
        # reader's back; the rows must not re-sort for it either.
        tmux("send-keys", "-t", PANE, "@")
        time.sleep(1.5)
        lines = settle()
        save("sync", lines)
        ok, detail = compare(model, *listing(lines))
        check("a sync leaves the rows where they are", ok, detail)
        tmux("send-keys", "-t", PANE, "q")
        time.sleep(0.3)
    finally:
        subprocess.run(["tmux", "kill-session", "-t", PANE], capture_output=True)

    (EVIDENCE / "tui-triage-checks.json").write_text(json.dumps(CHECKS, indent=2))
    failed = [c for c in CHECKS if not c["ok"]]
    print(f"tui-triage: {len(CHECKS) - len(failed)}/{len(CHECKS)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
