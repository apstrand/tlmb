"""Drive the web interface down the `triage` scenario with `w` and `d`.

After every step, the subjects down the list and the row the cursor is on are
compared with triage_model.Model: no row moves but the one acted on, `w` lands
on the next row and `d` on the same one.

Usage: web_triage.py <url> <evidence-dir> <token>  (web-triage.sh runs it)
"""

import json
import sys
import time

import cdp
from triage_model import STEPS, Model, compare

URL, EVIDENCE, TOKEN = sys.argv[1], sys.argv[2], sys.argv[3]

LISTING = """
(() => {
    const rows = [...document.querySelectorAll("#list li.message")];
    const subjects = rows.map((row) =>
        (row.querySelector(".subject")?.textContent ?? "").replace(/^Triage /, ""));
    const at = rows.findIndex((row) => row.getAttribute("aria-selected") === "true");
    return { rows: subjects, cursor: at < 0 ? null : at,
             busy: Boolean(document.querySelector("#spinner:not([hidden])")) };
})()
"""

transcript = []
failures = []


def check(label, ok, detail=""):
    transcript.append({"check": label, "ok": bool(ok), "detail": detail})
    print(f"{'ok  ' if ok else 'FAIL'} {label}{(' — ' + detail) if detail else ''}",
          flush=True)
    if not ok:
        failures.append(label)


def settle(page, quiet=1.0, timeout=10):
    """The listing once it has stopped changing for `quiet` seconds."""
    last, since = None, time.time()
    deadline = time.time() + timeout
    while time.time() < deadline:
        now = page.json(LISTING)
        if now != last:
            last, since = now, time.time()
        elif time.time() - since >= quiet and not now["busy"]:
            return now
        time.sleep(0.1)
    return last


def main():
    with cdp.Browser.attach() as page:
        page.viewport(1280, 720)
        page.goto(URL)
        page.wait_for("document.querySelectorAll('#list li.message').length > 0",
                      what="the message list")
        # The page syncs as it opens; let that pass land before counting rows.
        time.sleep(3)
        model = Model()
        now = settle(page)
        page.shot(f"{EVIDENCE}/web-triage-0-start.png")
        check("starts unread first, cursor on top",
              *compare(model, now["rows"], now["cursor"]))

        for n, step in enumerate(STEPS, 1):
            for key in step:
                page.key(key, settle=0.05)
                model.press(key)
            now = settle(page)
            label = "".join(step)
            page.shot(f"{EVIDENCE}/web-triage-{n}-{label}.png")
            check(f"step {n} {' '.join(step)}", *compare(model, now["rows"], now["cursor"]))

        # A sync is what a real mailbox does every few minutes behind the
        # reader's back; the rows must not re-sort for it either.
        page.key("@", code="Digit2", modifiers=8, settle=0.1)
        time.sleep(1)
        now = settle(page, quiet=1.5)
        page.shot(f"{EVIDENCE}/web-triage-sync.png")
        check("a sync leaves the rows where they are",
              *compare(model, now["rows"], now["cursor"]))

    with open(f"{EVIDENCE}/web-triage-checks.json", "w") as handle:
        json.dump(transcript, handle, indent=2)
    if failures:
        print(f"\n{len(failures)} check(s) failed: {', '.join(failures)}", file=sys.stderr)
        return 1
    print(f"\nweb-triage: {len(transcript)} checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
