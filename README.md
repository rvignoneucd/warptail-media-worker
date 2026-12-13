# Warptail Media worker

Spare computers can help a [Warptail Media](https://warptail.app) server convert videos, for
example when someone downloads 40 episodes to an iPad at once. Each worker takes conversion
jobs from your server, does them on its Intel graphics chip (Quick Sync), and sends the result
back. Your server splits big jobs across all workers, so more workers means faster downloads.

This repo holds the setup scripts. The worker program itself ships as a prebuilt release.

> **Status:** the container setup works today. The worker program isn't released yet;
> `worker/install.sh` will install it once the first release is out.

## What a worker needs

- Linux with an Intel graphics chip that has Quick Sync (most Intel desktop and laptop chips
  from 2017 on, for example UHD 630). `/dev/dri/renderD128` must exist.
- A network path to your Warptail Media server. Workers only make outgoing connections:
  no open ports, no file shares, no passwords stored on the worker.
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

3. Install the worker inside the container (once released):

   ```bash
   pct exec <CTID> -- bash -c "curl -fsSL https://raw.githubusercontent.com/rvignoneucd/warptail-media-worker/main/worker/install.sh | bash"
   ```

   Then open your server's dashboard (`/admin`) and approve the new worker.

To remove a worker container: `./proxmox/remove-worker.sh <CTID>` (it only removes containers
this tool made).

## Other Linux machines

`docker/compose.yaml` runs the same worker on any Linux box with an Intel graphics chip
(available with the first release).

## Settings

All settings are in `config.example.env` with comments: server address, container ID, storage,
network, CPU and memory limits, CPU priority, schedule (`any` or hours like `22-07`) and how busy
the machine may be before the worker pauses. Your `config.env` stays local (it's in
`.gitignore`).

## Licenses

The scripts in this repo are MIT licensed (see `LICENSE`). The worker program is free for
non-commercial use under the Warptail terms (https://warptail.app/terms.html). Workers include
an FFmpeg build licensed under the LGPL; see `NOTICE`.
