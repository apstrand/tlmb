#!/bin/bash
# Triage in the terminal interface: `w` and `d` down an unread-first list,
# checking after each that the rows stay put and the cursor is where the key
# says — the next row for `w`, the same row for `d`.
#
#   tui-triage.sh [scenario]    # scenario is ignored; it always seeds triage
#
# Runnable on its own in the guest, or through `run.sh` / `mailbox-e2e run`.
set -euo pipefail
source "$(cd -- "$(dirname -- "$(readlink -f "$0")")/.." && pwd)/lib.sh"

"$HERE/seed.sh" triage
need tmux
python3 "$E2E_TESTS/tui_triage.py"
