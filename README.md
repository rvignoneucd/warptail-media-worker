# Warptail Media worker

Spare computers can help a [Warptail Media](https://warptail.app) server convert videos, for
example when someone downloads 40 episodes to an iPad at once. Each worker takes conversion
jobs from your server, does them on its graphics chip (Intel Quick Sync or NVIDIA NVENC), and sends the result
back. Your server splits big jobs across all workers, so more workers means faster downloads.

This repo holds the worker program's source (`src/`, MIT licensed, also usable as a Rust
library) and the setup scripts. The server lives at
[warptail-media](https://github.com/rvignoneucd/warptail-media).

## Hook it up to your server

A worker needs one thing: your server's plain `http://` address and port on your home network,
like `http://192.168.1.20:8097` (below it's written `http://SERVER-IP:8097`: put yours in). Workers talk to the server without TLS, so use the home
network address, not the server's `https://` tailnet name.

1. Install it with that address: [Docker](#docker), [Proxmox](#proxmox-three-steps), or on a
   plain Linux machine (Debian, Ubuntu and the like, x86_64 or arm64, with systemd):

   ```bash
   git clone https://github.com/rvignoneucd/warptail-media-worker
   sudo bash warptail-media-worker/worker/install.sh http://SERVER-IP:8097
   ```

   The installer gets the worker program and its LGPL ffmpeg from your own Warptail Media
   server (0.4.0 or newer), checks each file's SHA-256 against the server's list, and runs it
   as a systemd service.
2. The worker signs up with the server and waits. Approve it in the server's dashboard
   (`/admin`, Home > Helper computers) or in Warptail's Media Server tab.
3. That's it. The server sends it parts of conversions whenever the machine is quiet. Run the
   installer again after a server update to update the worker.

Workers only make outgoing connections to the server: no open ports, no shares, no passwords.

## Build the worker yourself

```bash
cargo build --release
./target/release/warptail-media-worker --server http://SERVER-IP:8097 --ffmpeg /path/to/ffmpeg
```

Use an LGPL ffmpeg build with VAAPI and NVENC (for example BtbN's `linux64-lgpl` build).
`--help` lists the other options. Other programs can embed a worker with the `warptail-worker`
crate (`warptail_worker::worker_core`), giving it their own network layer.

## What a worker needs

- Linux with either
  - an Intel graphics chip that has Quick Sync (most Intel desktop and laptop chips from 2017
    on, for example UHD 630; `/dev/dri/renderD128` must exist), or
  - an NVIDIA card with NVENC and a current driver on the node (`nvidia-smi` lists it). GTX
    10xx / Quadro P-series and newer also make HEVC; Quadro K-series from 2012–13 are too old.
- A network path to your Warptail Media server. Workers only make outgoing connections:
  no open ports, no file shares, no passwords stored on the worker.
- A server with a graphics chip of its own (Intel/AMD through `/dev/dri`, see the server's
  README). The server converts parts too and joins them, so on a server without one, offline
  downloads are converted in one piece on its processor and workers aren't used.
- Very little CPU: the graphics chip does the work. Workers never fall back to converting on
  the processor, and they skip new jobs while the machine is busy.

## Proxmox: three steps

1. On the Proxmox node, get this repo and make your config:

   ```bash
   git clone https://github.com/rvignoneucd/warptail-media-worker
   cd warptail-media-worker
   cp config.example.env config.env
   nano config.env        # set SERVER_URL; the rest has safe defaults
   ```

2. See what it will do, then create the container:

   ```bash
   ./proxmox/create-worker.sh --dry-run
   ./proxmox/create-worker.sh
   ```

   It makes an unprivileged Debian container (2 cores, 2 GB, lowest CPU priority by default),
   passes in the graphics chip, installs the Intel driver and checks it. It never touches other
   containers. Repeat on each node you want to use.

   With an NVIDIA card, install the NVIDIA driver on the node first (until `nvidia-smi` lists
   the card); the script then picks NVIDIA by itself (or say `--nvidia`), passes the card in and
   puts NVIDIA's libraries of the node driver's version in the container: Debian's packages, or
   the same `.run` installer when you set `NVIDIA_RUN` in `config.env`.

3. Install the worker inside the container (it gets the program from your server):

   ```bash
   pct push <CTID> worker/install.sh /root/install.sh
   pct exec <CTID> -- bash /root/install.sh http://SERVER-IP:8097
   ```

   Then open your server's dashboard (`/admin`, Home > Helper computers) and approve the new
   worker. Run the same two lines again to update it after a server update.

To remove a worker container: `./proxmox/remove-worker.sh <CTID>` (it only removes containers
this tool made).

## Docker

Any Linux machine with Docker and an Intel graphics chip (`/dev/dri/renderD128`) or an NVIDIA
card can be a worker. It uses the Warptail Media server image, which carries the worker program
and an LGPL ffmpeg, so nothing else is installed on the machine.

```bash
git clone https://github.com/rvignoneucd/warptail-media-worker
cd warptail-media-worker/docker
cp ../config.example.env .env
nano .env                 # set SERVER_URL (and WORKER_NAME)
docker compose up -d
docker compose logs -f    # "waiting for approval": approve it in the dashboard
```

With an NVIDIA card (driver and the NVIDIA Container Toolkit on the machine):
`docker compose -f compose.yaml -f compose.nvidia.yaml up -d`.

The worker's id and key are kept in `docker/state`, so it stays approved after
`docker compose pull && docker compose up -d`.

## Windows and Mac

A Windows PC or a Mac with Apple silicon helps through the Warptail desktop app instead (signed in to
your server on its Media page): Settings >
Media Server > Share GPU. Approve it in the dashboard like any other worker.

## Approving and pausing workers

New workers show up in the server's dashboard (`/admin`, Home > Helper computers) as waiting.
Approve the ones you know; a worker you don't recognize can be removed there. Each one can be
paused, and the list shows what it is doing and how fast it converts.

## Settings

All settings are in `config.example.env` with comments (Docker uses `SERVER_URL`,
`WORKER_NAME` and `BUSY_CPU` from it): server address, container ID, storage,
network, CPU and memory limits, CPU priority, and how busy the machine may be before the worker
pauses (`BUSY_CPU`, the node's CPU pressure in percent). Your `config.env` stays local (it's in
`.gitignore`).

## Licenses

Everything in this repo, the worker program and the scripts, is MIT licensed (see `LICENSE`).
Third-party Rust crates are listed in `THIRD_PARTY_LICENSES.md`. Workers run an FFmpeg build
licensed under the LGPL as a separate program; see `NOTICE`.
