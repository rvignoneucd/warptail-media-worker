//! `warptail-media worker`: a conversion helper (for the Proxmox containers). It signs up
//! with the server once (an admin approves it in the dashboard or the Warptail app), then
//! converts parts of offline downloads on the Intel graphics chip (Quick Sync, through VAAPI)
//! while the machine it runs on is quiet. It never converts on the processor.
//!
//!   warptail-media-worker --server http://192.168.1.10:8097 [--name NAME] [--ffmpeg PATH]
//!       [--device /dev/dri/renderD128] [--state DIR] [--busy-cpu 40]
//!
//! It only calls out (no open ports), and keeps only its worker id and key, in --state.

use crate::worker_core::{self, Family, Net};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELP: &str = "warptail-media-worker --server URL [--name NAME] [--ffmpeg PATH] [--gpu auto|intel|nvidia] [--device /dev/dri/renderD128] [--state DIR] [--busy-cpu PERCENT]

A conversion helper for a Warptail Media server: converts parts of offline downloads on this
machine's graphics chip (Intel Quick Sync, or an NVIDIA card's NVENC) while the machine is
quiet. Never on the processor.
On first start it signs up and waits until an admin approves it (dashboard Home, or the
Warptail app's Media Server tab).

  --server     the server, http://host:port (home network or tailnet)
  --name       shown in the list of helpers (default: this machine's name)
  --ffmpeg     an LGPL ffmpeg build with VAAPI and NVENC (default: ffmpeg next to this program)
  --gpu        which chip: nvidia, intel, or auto (default: NVIDIA when /dev/nvidia0 is here)
  --device     Intel's render device (default /dev/dri/renderD128)
  --state      where the worker id and key are kept (default $STATE_DIRECTORY or /var/lib/warptail-worker)
  --busy-cpu   stop taking parts while the machine's CPU pressure is above this (default 40)";

/// Plain HTTP to the server (on the home network, so no TLS here).
struct Http {
    host: String,
    port: u16,
    base: String,
    auth: Mutex<Option<(String, String)>>,
}

impl Http {
    fn parse(url: &str) -> Result<Http, String> {
        let rest = url.strip_prefix("http://").ok_or("--server must be http://host:port (on the home network or tailnet)")?;
        let hostport = rest.split('/').next().unwrap_or("");
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| "bad port")?),
            None => (hostport.to_string(), 80),
        };
        if host.is_empty() {
            return Err("no host in --server".into());
        }
        Ok(Http { host, port, base: format!("http://{hostport}"), auth: Mutex::new(None) })
    }
}

impl Net for Http {
    fn call(&self, method: &str, path: &str, headers: &[(&str, String)], body: Option<(&str, &[u8])>, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
        let addr = (self.host.as_str(), self.port).to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or("can't find the server")?;
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(8)).map_err(|e| format!("can't reach the server: {e}"))?;
        s.set_read_timeout(Some(timeout)).ok();
        s.set_write_timeout(Some(timeout)).ok();
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nUser-Agent: warptail-media-worker\r\n", self.host, self.port);
        head.push_str("X-Emby-Authorization: MediaBrowser Client=\"Warptail Worker\", Device=\"helper\", DeviceId=\"\", Version=\"1\"\r\n");
        if let Some((id, key)) = self.auth.lock().unwrap().clone() {
            let _ = id;
            head.push_str(&format!("X-Warptail-Worker-Key: {key}\r\n"));
        }
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        let b = body.map(|b| b.1).unwrap_or(&[]);
        if let Some((ty, _)) = body {
            head.push_str(&format!("Content-Type: {ty}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n", b.len()));
        s.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
        s.write_all(b).map_err(|e| e.to_string())?;
        let mut all = Vec::new();
        s.read_to_end(&mut all).map_err(|e| e.to_string())?;
        let split = all.windows(4).position(|w| w == b"\r\n\r\n").ok_or("bad reply from the server")?;
        let head = String::from_utf8_lossy(&all[..split]).to_string();
        let code: u16 = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or("bad reply from the server")?;
        let mut body = all[split + 4..].to_vec();
        if head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked")) {
            body = unchunk(&body);
        }
        Ok((code, body))
    }
    fn input_base(&self) -> String {
        self.base.clone()
    }
}

fn unchunk(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let Some(eol) = b[i..].windows(2).position(|w| w == b"\r\n") else { break };
        let n = usize::from_str_radix(String::from_utf8_lossy(&b[i..i + eol]).split(';').next().unwrap_or("0").trim(), 16).unwrap_or(0);
        i += eol + 2;
        if n == 0 || i + n > b.len() {
            break;
        }
        out.extend_from_slice(&b[i..i + n]);
        i += n + 2;
    }
    out
}

/// "Is this machine busy?" from the kernel's CPU pressure (the whole node, also inside a
/// container): busy above `limit` percent, quiet again once it stays under half that for a minute.
struct Busy {
    limit: f64,
    busy: bool,
    quiet_since: Option<Instant>,
    warned: bool,
}

impl Busy {
    fn now(&mut self) -> bool {
        let text = std::fs::read_to_string("/proc/pressure/cpu").unwrap_or_default();
        let avg10 = text
            .lines()
            .find(|l| l.starts_with("some"))
            .and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("avg10=")))
            .and_then(|v| v.parse::<f64>().ok());
        let Some(p) = avg10 else {
            if !self.warned {
                eprintln!("share-gpu: this machine doesn't report CPU pressure (/proc/pressure/cpu); not backing off for load");
                self.warned = true;
            }
            return false;
        };
        if p > self.limit {
            if !self.busy {
                eprintln!("share-gpu: machine busy (CPU pressure {p:.0}%); pausing");
            }
            self.busy = true;
            self.quiet_since = None;
        } else if self.busy {
            if p < self.limit / 2.0 {
                let since = *self.quiet_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(60) {
                    eprintln!("share-gpu: machine quiet again; taking parts");
                    self.busy = false;
                }
            } else {
                self.quiet_since = None;
            }
        }
        self.busy
    }
}

pub fn run(argv: Vec<String>) {
    let mut server = None;
    let mut name = std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "helper".into());
    let mut ffmpeg = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("ffmpeg"))).filter(|p| p.exists()).unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let mut device = "/dev/dri/renderD128".to_string();
    let mut state = std::env::var("STATE_DIRECTORY").ok().and_then(|s| s.split(':').next().map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("/var/lib/warptail-worker"));
    let mut busy_cpu = 40.0;
    let mut software = false;
    let mut gpu = "auto".to_string();
    let mut it = argv.into_iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| die(&format!("{a} needs a value")));
        match a.as_str() {
            "--server" => server = Some(val()),
            "--name" => name = val(),
            "--ffmpeg" => ffmpeg = PathBuf::from(val()),
            "--device" => device = val(),
            "--gpu" => gpu = val(),
            "--state" => state = PathBuf::from(val()),
            "--busy-cpu" => busy_cpu = val().parse().unwrap_or_else(|_| die("--busy-cpu takes a number")),
            // tests only: convert on the processor (never for real helpers)
            "--test-software" => software = true,
            "-h" | "--help" => {
                println!("{HELP}");
                return;
            }
            x => die(&format!("unknown option {x}\n\n{HELP}")),
        }
    }
    let server = server.unwrap_or_else(|| die(&format!("--server is needed\n\n{HELP}")));
    let http = Arc::new(Http::parse(&server).unwrap_or_else(|e| die(&e)));
    let nvidia = match gpu.as_str() {
        "nvidia" => true,
        "intel" => false,
        "auto" => std::path::Path::new("/dev/nvidia0").exists(),
        x => die(&format!("--gpu takes auto, intel or nvidia, not {x}")),
    };
    let family = if software {
        Family::Software
    } else if nvidia {
        Family::Nvenc
    } else {
        Family::Vaapi(device.clone())
    };
    if !software {
        if nvidia {
            if !std::path::Path::new("/dev/nvidia0").exists() {
                die("/dev/nvidia0 isn't here: give the container the NVIDIA card (create-worker.sh --nvidia does)");
            }
        } else if !std::path::Path::new(&device).exists() {
            die(&format!("{device} isn't here: give the container the render device (see the setup notes)"));
        }
        check_ffmpeg(&ffmpeg, &family);
    }
    let chip = match &family {
        Family::Nvenc => "NVENC on the NVIDIA card".to_string(),
        Family::Vaapi(d) => format!("Quick Sync on {d}"),
        _ => "the processor (test)".to_string(),
    };
    let _ = std::fs::create_dir_all(&state);
    let key_file = state.join("worker.json");
    let saved: Value = std::fs::read(&key_file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let (id, key) = match (saved["WorkerId"].as_str(), saved["Key"].as_str()) {
        (Some(i), Some(k)) => (i.to_string(), k.to_string()),
        _ => {
            let body = json!({"Name": name}).to_string();
            let (code, b) = loop {
                match http.call("POST", "/Warptail/Workers/Register", &[], Some(("application/json", body.as_bytes())), Duration::from_secs(15)) {
                    Ok(r) => break r,
                    Err(e) => {
                        eprintln!("share-gpu: can't sign up yet ({e}); trying again in 30 s");
                        std::thread::sleep(Duration::from_secs(30));
                    }
                }
            };
            if code != 200 {
                die(&format!("the server turned the sign-up down ({code}): {}", String::from_utf8_lossy(&b)));
            }
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            let (i, k) = (v["WorkerId"].as_str().unwrap_or("").to_string(), v["Key"].as_str().unwrap_or("").to_string());
            if i.is_empty() || k.is_empty() {
                die("the server's sign-up answer had no id or key (is it 0.4.0 or newer?)");
            }
            write_private(&key_file, json!({"WorkerId": i, "Key": k}).to_string().as_bytes());
            eprintln!("share-gpu: signed up as {name} ({i}). Approve it in the dashboard (Home > Helper computers) or Warptail > Settings > Media Server.");
            (i, k)
        }
    };
    *http.auth.lock().unwrap() = Some((id.clone(), key));
    let work_dir = std::env::temp_dir().join("warptail-worker");
    let _ = std::fs::remove_dir_all(&work_dir);
    let _ = std::fs::create_dir_all(&work_dir);
    let busy = Arc::new(Mutex::new(Busy { limit: busy_cpu, busy: false, quiet_since: None, warned: false }));
    let available: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || !busy.lock().unwrap().now());
    let cfg = worker_core::Config {
        name: name.clone(),
        family,
        ffmpeg,
        kinds: vec!["chunk".into()],
        work_dir,
        worker_id: Some(id.clone()),
        low_priority: true,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let key_file2 = key_file.clone();
    let on_id: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |new_id: &str| {
        // the server only hands out a new id if it forgot this one; the key goes with the old id
        eprintln!("share-gpu: the server gave a new id {new_id}; signing up again on the next start");
        let _ = std::fs::remove_file(&key_file2);
    });
    eprintln!("share-gpu: {name} helping {server} ({chip}; parts of offline downloads only)");
    let shared = worker_core::run(http, cfg, available, stop, on_id);
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let s = shared.status.lock().unwrap().clone();
        if s.offline {
            eprintln!("share-gpu: can't reach the server: {}", s.last_error.unwrap_or_default());
        }
        if s.worker_id.as_deref() != Some(id.as_str()) {
            // forgotten by the server (removed by an admin): stop; systemd restarts us, and we sign up again
            die("this helper was removed from the server; it signs up again when restarted");
        }
    }
}

/// The ffmpeg must have the chip's H.264 encoder, and the chip must answer.
fn check_ffmpeg(ffmpeg: &PathBuf, family: &Family) {
    let enc = family.encoders()[0].clone();
    let out = std::process::Command::new(ffmpeg).args(["-hide_banner", "-encoders"]).output();
    match out {
        Ok(o) if String::from_utf8_lossy(&o.stdout).contains(&enc) => {}
        Ok(_) => die(&format!("{} has no {enc} encoder: use the LGPL Linux build from the setup notes", ffmpeg.display())),
        Err(e) => die(&format!("can't run {}: {e}", ffmpeg.display())),
    }
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error"].iter().map(|s| s.to_string()).collect();
    match family {
        Family::Vaapi(device) => args.extend(["-init_hw_device", &format!("vaapi=va:{device}"), "-f", "lavfi", "-i", "testsrc2=s=320x240:d=0.2", "-vf", "format=nv12,hwupload", "-filter_hw_device", "va"].iter().map(|s| s.to_string())),
        _ => args.extend(["-f", "lavfi", "-i", "testsrc2=s=320x240:d=0.2", "-vf", "format=yuv420p"].iter().map(|s| s.to_string())),
    }
    args.extend(["-c:v", &enc, "-f", "null", "-"].iter().map(|s| s.to_string()));
    let test = std::process::Command::new(ffmpeg).args(&args).output();
    match test {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let why = String::from_utf8_lossy(&o.stderr).lines().last().unwrap_or("").to_string();
            let hint = if *family == Family::Nvenc { " (are NVIDIA's libcuda and libnvidia-encode in this container, the same version as the node's driver?)" } else { "" };
            die(&format!("the graphics chip didn't convert a test picture: {why}{hint}"))
        }
        Err(e) => die(&format!("can't run ffmpeg: {e}")),
    }
}

fn write_private(p: &PathBuf, b: &[u8]) {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p);
    match f {
        Ok(mut f) => {
            let _ = f.write_all(b);
        }
        Err(e) => die(&format!("can't keep the worker key in {}: {e}", p.display())),
    }
}

fn die(msg: &str) -> ! {
    eprintln!("warptail-media worker: {msg}");
    std::process::exit(1)
}
