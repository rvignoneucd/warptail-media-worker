#!/usr/bin/env bash
# Create a Warptail Media worker container on this Proxmox node.
# Usage: ./proxmox/create-worker.sh [--config path/to/config.env] [--dry-run]
set -euo pipefail

CONFIG="$(dirname "$0")/../config.env"
DRY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --config) CONFIG="$2"; shift 2 ;;
    --dry-run) DRY=1; shift ;;
    -h|--help) sed -n '2,3p' "$0"; exit 0 ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

[ -f "$CONFIG" ] || { echo "No config at $CONFIG. Copy config.example.env to config.env and edit it." >&2; exit 1; }
# shellcheck disable=SC1090
. "$CONFIG"
command -v pct >/dev/null || { echo "Run this on a Proxmox node (pct not found)." >&2; exit 1; }
[ -n "${SERVER_URL:-}" ] || { echo "Set SERVER_URL in $CONFIG." >&2; exit 1; }
[ -e "${RENDER_DEVICE:=/dev/dri/renderD128}" ] || { echo "$RENDER_DEVICE not found on this node. Is the Intel graphics chip enabled?" >&2; exit 1; }

NODE=$(hostname -s)
CTID=${CTID:-$(pvesh get /cluster/nextid)}
NAME=${WORKER_NAME:-wtm-worker-$NODE}
if pct status "$CTID" >/dev/null 2>&1; then
  echo "CT $CTID already exists; pick another CTID or leave it blank." >&2; exit 1
fi
NET="name=eth0,bridge=${BRIDGE:-vmbr0},ip=${IP:-dhcp}"
[ -n "${IP:-}" ] && [ -n "${GATEWAY:-}" ] && NET="$NET,gw=$GATEWAY"

run() { echo "+ $*"; [ "$DRY" = 1 ] || "$@"; }

echo "Creating worker '$NAME' as CT $CTID on $NODE (dry run: $DRY)"
if [ -z "${TEMPLATE:-}" ]; then
  run pveam update
  TEMPLATE=$(pveam available --section system | awk '/debian-13-standard/ {print $2}' | sort -V | tail -1)
  [ -n "$TEMPLATE" ] || { echo "No debian-13-standard template found; set TEMPLATE in the config." >&2; exit 1; }
fi
pveam list local | grep -q "$TEMPLATE" || run pveam download local "$TEMPLATE"

run pct create "$CTID" "local:vztmpl/$TEMPLATE" \
  --hostname "$NAME" --unprivileged 1 --features nesting=1 \
  --cores "${CORES:-2}" --cpulimit "${CPU_LIMIT:-2}" --cpuunits "${CPU_UNITS:-1}" \
  --memory "${MEMORY_MB:-2048}" --swap "${SWAP_MB:-512}" \
  --rootfs "${STORAGE:-local-lvm}:${DISK_GB:-8}" \
  --net0 "$NET" --onboot "${ONBOOT:-1}" --tags warptail-worker \
  --description "Warptail Media conversion worker. Made by warptail-media-worker; safe to stop any time."
run pct start "$CTID"
[ "$DRY" = 1 ] || sleep 5

run pct exec "$CTID" -- bash -c '
  sed -i "s/^Components: main.*/Components: main contrib non-free non-free-firmware/" /etc/apt/sources.list.d/debian.sources
  apt-get update
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    intel-media-va-driver-non-free libva2 libva-drm2 vainfo ca-certificates curl'

if [ "$DRY" = 1 ]; then RGID=RENDER_GID; else RGID=$(pct exec "$CTID" -- getent group render | cut -d: -f3); fi
run pct stop "$CTID"
run pct set "$CTID" -dev0 "$RENDER_DEVICE,gid=$RGID"
run pct start "$CTID"

# hand the settings to the worker install (step 2)
if [ "$DRY" = 0 ]; then
  sleep 5
  pct exec "$CTID" -- mkdir -p /etc/warptail-worker
  printf 'SERVER_URL=%s\nWORKER_NAME=%s\nBUSY_CPU=%s\n' "$SERVER_URL" "$NAME" "${BUSY_CPU:-40}" \
    | pct exec "$CTID" -- tee /etc/warptail-worker/worker.env >/dev/null
  echo "Graphics check:"
  pct exec "$CTID" -- vainfo --display drm --device /dev/dri/renderD128 2>&1 | grep -E "Driver version|H264|HEVC" | head -12 || true
  echo "Done: CT $CTID ($NAME), IP: $(pct exec "$CTID" -- hostname -I)"
  echo "Next: pct push $CTID worker/install.sh /root/install.sh && pct exec $CTID -- env WORKER_NAME=$NAME bash /root/install.sh $SERVER_URL"
fi
