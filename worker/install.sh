#!/usr/bin/env bash
# Install (or update) the Warptail Media worker inside a container or Linux box. Run as root.
#
#   bash install.sh http://YOUR-SERVER:8097
#
# The worker program and its LGPL ffmpeg come from your own Warptail Media server (0.4.0 or
# newer), from the home network or your tailnet. Each file is checked against the SHA-256 the
# server lists before it's used. Nothing is downloaded from anywhere else.
set -euo pipefail
SERVER_URL="${1:-${SERVER_URL:-}}"
SERVER_URL="${SERVER_URL%/}"
WORKER_NAME="${WORKER_NAME:-$(hostname)}"
BUSY_CPU="${BUSY_CPU:-40}"
DIR=/opt/warptail-worker
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -n "$SERVER_URL" ] || { echo "usage: install.sh http://SERVER-IP:8097   (your Warptail Media server's address and port)" >&2; exit 1; }
case "$SERVER_URL" in *SERVER-IP*|*YOUR-SERVER*) echo "put your server's real address in place of SERVER-IP, like http://192.168.1.20:8097" >&2; exit 1 ;; http://*) ;; *) echo "the address starts with http:// (workers don't use https)" >&2; exit 1 ;; esac
case "$(uname -m)" in x86_64|amd64) PLAT=linux-x86_64 ;; aarch64|arm64) PLAT=linux-arm64 ;; *) echo "unsupported machine type $(uname -m)" >&2; exit 1 ;; esac
[ -e /dev/dri/renderD128 ] || [ -e /dev/nvidia0 ] || { echo "no /dev/dri/renderD128 or /dev/nvidia0: give this container the graphics chip first (create-worker.sh does)" >&2; exit 1; }
command -v curl >/dev/null || { apt-get update && apt-get install -y --no-install-recommends curl ca-certificates; }
command -v sha256sum >/dev/null || { echo "needs sha256sum (coreutils)" >&2; exit 1; }

echo "Reading the helper kit from $SERVER_URL"
kit=$(curl -fsS --max-time 20 "$SERVER_URL/Warptail/Workers/Kit") || { echo "can't read $SERVER_URL/Warptail/Workers/Kit (is the server 0.4.0 or newer, and reachable from here?)" >&2; exit 1; }
sha_of() { printf '%s' "$kit" | tr '{' '\n' | grep "\"Platform\":\"$PLAT\"" | grep "\"File\":\"$1\"" | sed -nE 's/.*"Sha256":"([0-9a-f]{64})".*/\1/p' | head -1; }

mkdir -p "$DIR"
for f in warptail-media ffmpeg; do
  want=$(sha_of "$f")
  [ -n "$want" ] || { echo "the server's kit has no $PLAT/$f (the server's own machine type must match this one's)" >&2; exit 1; }
  if [ -f "$DIR/$f" ] && [ "$(sha256sum "$DIR/$f" | cut -d' ' -f1)" = "$want" ]; then echo "  $f: up to date"; continue; fi
  curl -fsS --max-time 600 -o "$DIR/$f.new" "$SERVER_URL/Warptail/Workers/Kit/$PLAT/$f"
  got=$(sha256sum "$DIR/$f.new" | cut -d' ' -f1)
  [ "$got" = "$want" ] || { rm -f "$DIR/$f.new"; echo "$f didn't match the server's checksum; stopped" >&2; exit 1; }
  chmod 755 "$DIR/$f.new" && mv -f "$DIR/$f.new" "$DIR/$f"
  echo "  $f: installed"
done

mkdir -p /etc/warptail-worker
cat > /etc/warptail-worker/worker.env <<ENV
SERVER_URL=$SERVER_URL
WORKER_NAME=$WORKER_NAME
BUSY_CPU=$BUSY_CPU
ENV

cat > /etc/systemd/system/warptail-worker.service <<'UNIT'
[Unit]
Description=Warptail Media conversion worker
After=network-online.target
Wants=network-online.target

[Service]
EnvironmentFile=/etc/warptail-worker/worker.env
Environment=LIBVA_DRIVER_NAME=iHD
ExecStart=/opt/warptail-worker/warptail-media worker --server ${SERVER_URL} --name ${WORKER_NAME} --ffmpeg /opt/warptail-worker/ffmpeg --busy-cpu ${BUSY_CPU}
Nice=19
IOSchedulingClass=idle
CPUQuota=200%
MemoryMax=1800M
DynamicUser=yes
SupplementaryGroups=render
StateDirectory=warptail-worker
Restart=always
RestartSec=10

[Install]
WantedBy=multi-user.target
UNIT

systemctl daemon-reload
systemctl enable warptail-worker >/dev/null
systemctl restart warptail-worker
sleep 3
journalctl -u warptail-worker -n 5 --no-pager || true
echo
echo "Done. Approve \"$WORKER_NAME\" in your server's dashboard (/admin, Home > Helper computers)"
echo "or in Warptail > Settings > Media Server. Logs: journalctl -u warptail-worker -f"
