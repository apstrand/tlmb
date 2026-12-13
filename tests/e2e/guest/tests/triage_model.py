"""What `w` and `d` should do to the list, as a model both drivers check against.

The `triage` scenario is twelve messages, "Triage 01" the newest, with 04 and
07 already read. The default listing is unread first, so on screen it starts

    01 02 03 05 06 08 09 10 11 12 04 07

The promise is stability: the rows on screen do not re-sort under someone
working down them. `w` marks the message read and the cursor steps to the next
row; the row it left stays where it was. `d` takes the row out and the cursor
stays on the same row, which now holds the message that was below. Neither
ever moves any *other* row.

A driver presses each key in `STEPS`, then compares what is on screen — the
order of the subjects and which row the cursor is on — with `Model`.
"""

from __future__ import annotations

INITIAL = ["01", "02", "03", "05", "06", "08", "09", "10", "11", "12", "04", "07"]

# Each step is the keys pressed before the screen is checked. Most are one key
# with a settle after it; the bursts are pressed as fast as the driver can, the
# way someone who knows the keys does, so a reply that lands late cannot hide.
STEPS: list[list[str]] = [
    ["w"],            # 01 read, cursor to 02 — 01 stays on row 0
    ["d"],            # 02 out, cursor on 03 in the same row
    ["w"],            # the bug: this listing used to re-sort 01 below 12
    ["w"],
    ["d"],
    ["d"],
    ["w"],
    ["d"],
    ["w", "d", "w", "d"],
    ["d", "d"],
    ["w"],
]


class Model:
    def __init__(self) -> None:
        self.rows = list(INITIAL)
        self.cursor = 0

    def press(self, key: str) -> None:
        if not self.rows:
            return
        if key == "w":
            self.cursor = min(self.cursor + 1, len(self.rows) - 1)
        elif key == "d":
            self.rows.pop(self.cursor)
            self.cursor = min(self.cursor, len(self.rows) - 1)

    @property
    def current(self) -> str | None:
        return self.rows[self.cursor] if self.rows else None


def compare(model: Model, rows: list[str], cursor: int | None) -> tuple[bool, str]:
    """Whether the screen matches the model, and a line that says how."""
    on = rows[cursor] if cursor is not None and 0 <= cursor < len(rows) else None
    ok = rows == model.rows and cursor == model.cursor
    detail = (f"cursor on {on} at row {cursor}, expected {model.current} at row "
              f"{model.cursor}; rows {' '.join(rows)}")
    if rows != model.rows:
        detail += f" (expected {' '.join(model.rows)})"
    return ok, detail
