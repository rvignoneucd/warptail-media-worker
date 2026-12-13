#!/usr/bin/env bash
# Remove a worker container made by create-worker.sh. Refuses anything not tagged warptail-worker.
# Usage: ./proxmox/remove-worker.sh <CTID>
set -euo pipefail
CTID=${1:?Usage: remove-worker.sh <CTID>}
pct config "$CTID" | grep -q '^tags:.*warptail-worker' || { echo "CT $CTID wasn't made by this tool; not touching it." >&2; exit 1; }
read -r -p "Remove CT $CTID ($(pct config "$CTID" | awk '/^hostname:/ {print $2}'))? [y/N] " a
[ "$a" = y ] || [ "$a" = Y ] || exit 0
pct stop "$CTID" 2>/dev/null || true
pct destroy "$CTID"
echo "Removed CT $CTID."
