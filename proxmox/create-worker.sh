#!/usr/bin/env bash
# Create a Warptail Media worker container on this Proxmox node.
# Usage: ./proxmox/create-worker.sh [--config path/to/config.env] [--dry-run] [--intel|--nvidia]
set -euo pipefail

CONFIG="$(dirname "$0")/../config.env"
DRY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --config) CONFIG="$2"; shift 2 ;;
    --dry-run) DRY=1; shift ;;
    --intel) GPU_ARG=intel; shift ;;
    --nvidia) GPU_ARG=nvidia; shift ;;
    -h|--help) sed -n '2,3p' "$0"; exit 0 ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

[ -f "$CONFIG" ] || { echo "No config at $CONFIG. Copy config.example.env to config.env and edit it." >&2; exit 1; }
# shellcheck disable=SC1090
. "$CONFIG"
command -v pct >/dev/null || { echo "Run this on a Proxmox node (pct not found)." >&2; exit 1; }
[ -n "${SERVER_URL:-}" ] || { echo "Set SERVER_URL in $CONFIG." >&2; exit 1; }
GPU=${GPU_ARG:-${GPU:-}}
if [ -z "$GPU" ]; then
  if command -v nvidia-smi >/dev/null && nvidia-smi -L >/dev/null 2>&1; then GPU=nvidia; else GPU=intel; fi
fi
case "$GPU" in
  intel)
    [ -e "${RENDER_DEVICE:=/dev/dri/renderD128}" ] || { echo "$RENDER_DEVICE not found on this node. Is the Intel graphics chip enabled?" >&2; exit 1; } ;;
  nvidia)
    command -v nvidia-smi >/dev/null && nvidia-smi -L >/dev/null 2>&1 \
      || { echo "No working NVIDIA driver on this node: install it first, until nvidia-smi lists the card." >&2; exit 1; }
    NV_VERSION=$(nvidia-smi --query-gpu=driver_version --format=csv,noheader | head -1 | tr -d ' ')
    echo "NVIDIA: $(nvidia-smi --query-gpu=name --format=csv,noheader | head -1), driver $NV_VERSION"
    # the unified-memory devices appear on first use; NVENC/CUDA in the container needs them
    [ -e /dev/nvidia-uvm ] || { command -v nvidia-modprobe >/dev/null && nvidia-modprobe -u -c=0; } || true
    for d in /dev/nvidia0 /dev/nvidiactl /dev/nvidia-uvm; do
      [ -e "$d" ] && continue
      echo "$d not found on this node (is the nvidia-uvm module loaded? try: modprobe nvidia-uvm)" >&2
      [ "$DRY" = 1 ] || exit 1
    done
    if [ -n "${NVIDIA_RUN:-}" ]; then
      [ -f "$NVIDIA_RUN" ] || { echo "NVIDIA_RUN=$NVIDIA_RUN not found." >&2; exit 1; }
      case "$NVIDIA_RUN" in *"$NV_VERSION"*) ;; *) echo "NVIDIA_RUN doesn't look like driver $NV_VERSION (the node's)." >&2; exit 1 ;; esac
    fi ;;
  *) echo "GPU must be intel or nvidia, not $GPU." >&2; exit 1 ;;
esac

NODE=$(hostname -s)
CTID=${CTID:-$(pvesh get /cluster/nextid)}
NAME=${WORKER_NAME:-wtm-worker-$NODE}
if pct status "$CTID" >/dev/null 2>&1; then
  echo "CT $CTID already exists; pick another CTID or leave it blank." >&2; exit 1
fi
NET="name=eth0,bridge=${BRIDGE:-vmbr0},ip=${IP:-dhcp}"
[ -n "${IP:-}" ] && [ -n "${GATEWAY:-}" ] && NET="$NET,gw=$GATEWAY"

run() { echo "+ $*"; [ "$DRY" = 1 ] || "$@"; }

echo "Creating worker '$NAME' as CT $CTID on $NODE with $GPU graphics (dry run: $DRY)"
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
  DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates curl'

if [ "$GPU" = intel ]; then
  run pct exec "$CTID" -- bash -c 'DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    intel-media-va-driver-non-free libva2 libva-drm2 vainfo'
  if [ "$DRY" = 1 ]; then RGID=RENDER_GID; else RGID=$(pct exec "$CTID" -- getent group render | cut -d: -f3); fi
  run pct stop "$CTID"
  run pct set "$CTID" -dev0 "$RENDER_DEVICE,gid=$RGID"
  run pct start "$CTID"
else
  # NVIDIA's user-side libraries (CUDA, video decode, NVENC), the node driver's exact version:
  # from the same .run installer without its kernel part, or Debian's packages of that version.
  if [ -n "${NVIDIA_RUN:-}" ]; then
    run pct push "$CTID" "$NVIDIA_RUN" /root/nvidia.run
    run pct exec "$CTID" -- bash -c 'DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends kmod xz-utils >/dev/null
      sh /root/nvidia.run --no-kernel-module --silent --no-questions --ui=none --no-x-check --no-nouveau-check --no-systemd --no-wine-files --install-libglvnd
      rm -f /root/nvidia.run'
  else
    run pct exec "$CTID" -- bash -c "
      v=\$(apt-cache madison libcuda1 | awk '{print \$3}' | grep -m1 '^$NV_VERSION-') || true
      [ -n \"\$v\" ] || { echo 'The container'\''s Debian has no NVIDIA libraries of version $NV_VERSION, the node driver'\''s: set NVIDIA_RUN to the .run installer it came from.' >&2; exit 1; }
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends libcuda1=\$v libnvcuvid1=\$v libnvidia-encode1=\$v nvidia-smi=\$v libnvidia-ml1=\$v"
  fi
  run pct stop "$CTID"
  run pct set "$CTID" -dev0 /dev/nvidia0,mode=0666 -dev1 /dev/nvidiactl,mode=0666 -dev2 /dev/nvidia-uvm,mode=0666
  [ -e /dev/nvidia-uvm-tools ] && run pct set "$CTID" -dev3 /dev/nvidia-uvm-tools,mode=0666
  run pct start "$CTID"
fi

# hand the settings to the worker install (step 2)
if [ "$DRY" = 0 ]; then
  sleep 5
  pct exec "$CTID" -- mkdir -p /etc/warptail-worker
  printf 'SERVER_URL=%s\nWORKER_NAME=%s\nBUSY_CPU=%s\n' "$SERVER_URL" "$NAME" "${BUSY_CPU:-40}" \
    | pct exec "$CTID" -- tee /etc/warptail-worker/worker.env >/dev/null
  echo "Graphics check:"
  if [ "$GPU" = intel ]; then
    pct exec "$CTID" -- vainfo --display drm --device /dev/dri/renderD128 2>&1 | grep -E "Driver version|H264|HEVC" | head -12 || true
  else
    pct exec "$CTID" -- nvidia-smi -L 2>&1 || echo "nvidia-smi didn't see the card in the container (the worker install checks it again)"
  fi
  echo "Done: CT $CTID ($NAME), IP: $(pct exec "$CTID" -- hostname -I)"
  echo "Next: pct push $CTID worker/install.sh /root/install.sh && pct exec $CTID -- env WORKER_NAME=$NAME bash /root/install.sh $SERVER_URL"
fi
