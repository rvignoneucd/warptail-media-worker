//! Share GPU worker: the part shared by the Warptail desktop app (the "Share this
//! computer's graphics card" switch) and `warptail-media worker` (the conversion
//! helpers in the Proxmox containers).
//!
//! The server never sends a command. It sends a job description for a fixed
//! template, and this file builds the ffmpeg arguments for it:
//!
//! - `warptail-hls-1`: live playback. Read Input from StartSeconds, scale, tone-map
//!   if asked, H.264 with a keyframe every SegmentSeconds, sound to AAC (or copy),
//!   MPEG-TS pieces numbered from StartSegment, each PUT to
//!   /Warptail/Workers/Jobs/{JobId}/{n}.ts as soon as it is made.
//! - `warptail-chunk-1`: one part of an offline download. Read Input from
//!   StartSeconds for Seconds, picture only (the server adds the sound once, for
//!   the whole film), H.264 into one MPEG-TS file PUT to
//!   /Warptail/Workers/Jobs/{JobId}/chunk.ts.
//!
//! Video.Codec "hevc" (server 0.4.2 on) asks for HEVC 8-bit Main instead of H.264; the
//! server only sends it to helpers whose heartbeat lists an HEVC encoder. Missing = H.264.
//!
//! Then POST /Warptail/Workers/Jobs/{JobId}/Done {Ok, Error}.
//!
//! Heartbeats carry "Metrics" (fps, speed, graphics and processor busy %) for the admin page.
//!
//! Only the graphics chip encodes. There is no processor fallback: a job this
//! computer's chip can't do is turned down, and the server gives it to someone else.
//!
//! This file uses only std and serde_json, so other programs (like the Warptail desktop app) can
//! use it through the `warptail-worker` crate, with their own `Net`.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How the worker talks to the server. The implementation adds its own sign-in
/// header (a profile's token in the app, the worker key in a container).
pub trait Net: Send + Sync {
    /// One request; `path` is relative to the server ("/Warptail/..."). Returns (status, body).
    fn call(&self, method: &str, path: &str, headers: &[(&str, String)], body: Option<(&str, &[u8])>, timeout: Duration) -> Result<(u16, Vec<u8>), String>;
    /// Where ffmpeg reads a job's input from: the server's base URL, no trailing slash.
    /// (The input link carries its own one-job ticket, so it needs no sign-in.)
    fn input_base(&self) -> String;
}

/// The graphics chip that converts.
#[derive(Clone, Debug, PartialEq)]
pub enum Family {
    /// NVIDIA: decode with CUDA, encode with NVENC.
    Nvenc,
    /// Intel Quick Sync (and AMD on Linux) through VAAPI, on this render device.
    Vaapi(String),
    /// A Mac: VideoToolbox.
    VideoToolbox,
    /// Tests only: the processor (libx264). Never offered by the app or the container worker.
    Software,
}

impl Family {
    /// What the heartbeat reports.
    pub fn encoders(&self) -> Vec<String> {
        vec![match self {
            Family::Nvenc => "h264_nvenc",
            Family::Vaapi(_) => "h264_vaapi",
            Family::VideoToolbox => "h264_videotoolbox",
            Family::Software => "libx264",
        }
        .to_string()]
    }

    /// The HEVC encoder on this chip.
    pub fn hevc_encoder(&self) -> Option<&'static str> {
        match self {
            Family::Nvenc => Some("hevc_nvenc"),
            Family::Vaapi(_) => Some("hevc_vaapi"),
            Family::VideoToolbox => Some("hevc_videotoolbox"),
            Family::Software => None,
        }
    }

    /// Source codecs this chip decodes itself. Anything else is turned down
    /// rather than decoded on the processor (Quick Sync on an i7-8700 has no AV1).
    fn decodes(&self, codec: &str) -> bool {
        let c = codec.to_ascii_lowercase();
        match self {
            Family::Vaapi(_) => matches!(c.as_str(), "h264" | "hevc" | "h265" | "mpeg2video" | "vc1" | "vp9" | "vp8"),
            // NVIDIA and Apple chips decode nearly everything; ffmpeg decodes the rare rest itself
            _ => true,
        }
    }
}

/// Whether this chip encodes HEVC: a short test encode with this ffmpeg (graphics chip only).
pub fn probe_hevc(ffmpeg: &Path, fam: &Family) -> bool {
    let Some(enc) = fam.hevc_encoder() else { return false };
    let mut c = Command::new(ffmpeg);
    c.args(["-hide_banner", "-loglevel", "error"]);
    match fam {
        Family::Vaapi(dev) => {
            c.args(["-init_hw_device", &format!("vaapi=va:{dev}"), "-filter_hw_device", "va", "-f", "lavfi", "-i", "testsrc2=s=640x360:d=0.2", "-vf", "format=nv12,hwupload"]);
        }
        _ => {
            c.args(["-f", "lavfi", "-i", "testsrc2=s=640x360:d=0.2", "-vf", "format=yuv420p"]);
        }
    }
    c.args(["-c:v", enc]);
    if *fam == Family::VideoToolbox {
        c.args(["-allow_sw", "0"]);
    }
    c.args(["-frames:v", "3", "-f", "null", "-"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c.status().map(|s| s.success()).unwrap_or(false)
}

/// Tone mapping on the processor at the small size (after the chip has shrunk the picture
/// where it can). Needs ffmpeg with zscale (the LGPL builds Warptail uses have it).
const TONEMAP: &str = "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,";

/// What ffmpeg leaves behind for a job.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Output {
    /// N.ts pieces from this number on
    Pieces(usize),
    /// one chunk.ts
    Chunk,
}

fn num(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(0)
}

/// The ffmpeg arguments for a job, one list per way of trying (tried in order while
/// nothing has been made yet). `input` is the full input URL (or a file path).
pub fn build(job: &Value, fam: &Family, input: &str, out: &Path) -> Result<(Vec<Vec<String>>, Output), String> {
    if job.get("Args").is_some() || job.get("Command").is_some() {
        return Err("the server sent a command; workers only take job descriptions".into());
    }
    let template = job["Template"].as_str().unwrap_or("");
    let chunk = match template {
        "warptail-hls-1" => false,
        "warptail-chunk-1" => true,
        t => return Err(format!("unknown job template {t:?}")),
    };
    let v = &job["Video"];
    let src = v["SourceCodec"].as_str().unwrap_or("");
    if !fam.decodes(src) {
        return Err(format!("this graphics chip can't decode {src}"));
    }
    let (w, h) = (num(&v["Width"]), num(&v["Height"]));
    if !(2..=8192).contains(&w) || !(2..=8192).contains(&h) {
        return Err("bad picture size".into());
    }
    let (b, maxrate, bufsize) = (num(&v["Bitrate"]), num(&v["Maxrate"]), num(&v["Bufsize"]));
    if !(100_000..=200_000_000).contains(&b) {
        return Err("bad bitrate".into());
    }
    let tonemap = v["ToneMap"].as_bool().unwrap_or(false);
    let hevc = match v["Codec"].as_str().unwrap_or("h264") {
        "h264" => false,
        "hevc" => true,
        c => return Err(format!("unknown codec {c:?}")),
    };
    if hevc && fam.hevc_encoder().is_none() {
        return Err("this computer doesn't make HEVC".into());
    }
    let start = job["StartSeconds"].as_f64().unwrap_or(0.0).max(0.0);
    let seg = job["SegmentSeconds"].as_f64().unwrap_or(6.0).clamp(1.0, 30.0);
    let secs = job["Seconds"].as_f64().unwrap_or(0.0);
    if chunk && !(1.0..=900.0).contains(&secs) {
        return Err("bad chunk length".into());
    }
    let start_segment = job["StartSegment"].as_u64().unwrap_or(0) as usize;
    let dir = out.to_string_lossy().to_string();

    // the ways to try, as (input options, video filter, encoder options)
    let tm = if tonemap { TONEMAP } else { "" };
    let mut ways: Vec<(Vec<String>, String, Vec<String>)> = vec![];
    let s = |x: &[&str]| x.iter().map(|y| y.to_string()).collect::<Vec<String>>();
    match fam {
        Family::Vaapi(dev) => {
            let pre = vec![
                "-init_hw_device".into(), format!("vaapi=va:{dev}"), "-filter_hw_device".into(), "va".into(),
                "-hwaccel".into(), "vaapi".into(), "-hwaccel_device".into(), "va".into(), "-hwaccel_output_format".into(), "vaapi".into(),
            ];
            let filter = if tonemap {
                format!("scale_vaapi=w={w}:h={h}:format=p010,hwdownload,format=p010le,{TONEMAP}format=nv12,hwupload")
            } else {
                format!("scale_vaapi=w={w}:h={h}:format=nv12")
            };
            let enc = if hevc { s(&["-c:v", "hevc_vaapi", "-rc_mode", "VBR", "-profile:v", "main"]) } else { s(&["-c:v", "h264_vaapi", "-rc_mode", "VBR"]) };
            ways.push((pre, filter, enc));
        }
        Family::Nvenc => {
            let enc = if hevc {
                s(&["-c:v", "hevc_nvenc", "-preset", "p4", "-rc", "vbr", "-profile:v", "main", "-forced-idr", "1"])
            } else {
                s(&["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr", "-profile:v", "high", "-forced-idr", "1"])
            };
            if !tonemap {
                // decode, shrink and encode all on the card
                ways.push((s(&["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]), format!("scale_cuda={w}:{h}:format=yuv420p"), enc.clone()));
            }
            // decode on the card, shrink (and tone-map) on the processor
            ways.push((s(&["-hwaccel", "cuda"]), format!("{tm}scale={w}:{h},format=yuv420p"), enc));
        }
        Family::VideoToolbox => {
            let mut enc = if hevc {
                s(&["-c:v", "hevc_videotoolbox", "-allow_sw", "0", "-profile:v", "main"])
            } else {
                s(&["-c:v", "h264_videotoolbox", "-allow_sw", "0", "-profile:v", "high"])
            };
            enc.extend(if chunk { s(&["-prio_speed", "1"]) } else { s(&["-realtime", "1"]) });
            ways.push((s(&["-hwaccel", "videotoolbox"]), format!("{tm}scale={w}:{h},format=yuv420p"), enc));
        }
        Family::Software => {
            ways.push((vec![], format!("{tm}scale={w}:{h},format=yuv420p"), s(&["-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high"])));
        }
    }

    let mut all = vec![];
    for (pre, filter, enc) in ways {
        let mut a: Vec<String> = s(&["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
        a.extend(pre);
        if start > 0.0 {
            a.extend(["-ss".into(), format!("{start:.3}")]);
        }
        a.extend(["-i".into(), input.to_string()]);
        if chunk {
            a.extend(["-t".into(), format!("{secs:.3}"), "-map".into(), "0:V:0".into(), "-an".into()]);
        } else {
            a.extend(s(&["-copyts", "-start_at_zero", "-avoid_negative_ts", "disabled", "-map", "0:V:0?"]));
            let au = &job["Audio"];
            if !au.is_null() {
                match au["Index"].as_i64() {
                    Some(i) => a.extend(["-map".into(), format!("0:{i}?")]),
                    None => a.extend(["-map".into(), "0:a:0?".into()]),
                }
            }
        }
        a.extend(s(&["-sn", "-dn", "-map_metadata", "-1", "-map_chapters", "-1"]));
        a.extend(["-vf".into(), filter]);
        a.extend(enc);
        a.extend(["-b:v".into(), b.to_string()]);
        if maxrate > 0 {
            a.extend(["-maxrate".into(), maxrate.to_string()]);
        }
        if bufsize > 0 {
            a.extend(["-bufsize".into(), bufsize.to_string()]);
        }
        if chunk {
            // a keyframe every 4 s for seeking in the finished file; the first frame is one too
            a.extend(s(&["-g", "240", "-force_key_frames:0", "expr:gte(t,n_forced*4)"]));
            a.extend(s(&["-muxdelay", "0", "-f", "mpegts"]));
            a.push(format!("{dir}/chunk.ts"));
        } else {
            a.extend(["-g".into(), "999".into(), "-force_key_frames:0".into(), format!("expr:gte(t,n_forced*{seg})")]);
            let au = &job["Audio"];
            if au.is_null() {
                a.push("-an".into());
            } else if au["Codec"].as_str() == Some("copy") {
                a.extend(s(&["-c:a", "copy"]));
            } else {
                let ab = num(&au["Bitrate"]).clamp(32_000, 640_000);
                let ch = num(&au["Channels"]).clamp(1, 8);
                a.extend(["-c:a".into(), "aac".into(), "-b:a".into(), ab.to_string(), "-ac".into(), ch.to_string(), "-ar".into(), "48000".into()]);
            }
            a.extend(s(&["-max_muxing_queue_size", "2048", "-f", "hls", "-hls_time"]));
            a.push(format!("{seg}"));
            a.extend(s(&["-hls_segment_type", "mpegts", "-hls_list_size", "0", "-hls_playlist_type", "vod", "-hls_flags", "temp_file", "-start_number"]));
            a.push(start_segment.to_string());
            a.extend(["-hls_segment_filename".into(), format!("{dir}/%d.ts"), format!("{dir}/job.m3u8")]);
        }
        all.push(a);
    }
    Ok((all, if chunk { Output::Chunk } else { Output::Pieces(start_segment) }))
}

// ---------------------------------------------------------------- the worker loop

/// What the worker is doing, for the app's switch and the container's log.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub worker_id: Option<String>,
    /// None until the server has answered once
    pub approved: Option<bool>,
    pub available: bool,
    /// the job being converted now
    pub job: Option<String>,
    pub jobs_done: u32,
    pub last_error: Option<String>,
    /// the server couldn't be reached at the last heartbeat
    pub offline: bool,
}

pub struct Config {
    /// shown in the server's list of helper computers
    pub name: String,
    pub family: Family,
    pub ffmpeg: PathBuf,
    /// "live" (playback) and/or "chunk" (offline downloads)
    pub kinds: Vec<String>,
    /// scratch space for pieces (emptied per job)
    pub work_dir: PathBuf,
    /// the id this worker had last time, if any
    pub worker_id: Option<String>,
    /// run ffmpeg at the lowest priority this system has (the container service is already Nice=19)
    pub low_priority: bool,
}

pub struct Shared {
    pub status: Mutex<Status>,
    cancel: Mutex<HashSet<String>>,
    /// busy now (from the heartbeat thread): the running ffmpeg stops at once
    busy: AtomicBool,
    /// this chip passed the HEVC test encode (told to the server in the heartbeat)
    hevc: AtomicBool,
    /// the ffmpeg converting now (0 = none) and its -progress file, for the heartbeat's metrics
    ffmpeg_pid: AtomicU32,
    progress_file: Mutex<Option<PathBuf>>,
}

// ---------------------------------------------------------------- metrics
//
// Each heartbeat (server 0.4.4 on) carries "Metrics": what this computer is doing right now,
// for the admin page. Every field is optional; older servers ignore it.
//   Fps, Speed (x real time), OutSeconds (how far into the part): from ffmpeg's -progress file
//   Gpu: % busy. NVIDIA: nvidia-smi (the whole card). Intel/AMD on Linux: the converting
//        ffmpeg's own engine time from /proc/<pid>/fdinfo (DRM fdinfo). Mac: not measured.
//   Cpu: % of the whole processor busy (Linux /proc/stat; not measured elsewhere)

/// The last values in an ffmpeg -progress file: (fps, speed, seconds written).
pub fn read_progress(p: &Path) -> Option<(f64, f64, f64)> {
    let t = std::fs::read_to_string(p).ok()?;
    let (mut fps, mut speed, mut out) = (None, None, None);
    for l in t.lines().rev() {
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim();
        match k {
            "fps" if fps.is_none() => fps = v.parse::<f64>().ok(),
            "speed" if speed.is_none() => speed = v.trim_end_matches('x').trim().parse::<f64>().ok(),
            "out_time_us" | "out_time_ms" if out.is_none() => out = v.parse::<f64>().ok().map(|u| u / 1e6),
            _ => {}
        }
        if fps.is_some() && speed.is_some() && out.is_some() {
            break;
        }
    }
    Some((fps.unwrap_or(0.0), speed.unwrap_or(0.0), out.unwrap_or(0.0).max(0.0)))
}

/// Graphics engine time from DRM fdinfo (Linux): for each process, the ns each engine has been
/// busy; the busiest engine's share of the wall time between two samples is "% busy".
#[derive(Default)]
pub struct DrmSampler {
    last: Option<(Instant, HashMap<String, u64>)>,
}

impl DrmSampler {
    /// Engine ns summed over these processes (each DRM client counted once).
    fn engines(pids: &[u32]) -> HashMap<String, u64> {
        let mut total: HashMap<String, u64> = HashMap::new();
        let mut seen = HashSet::new();
        for pid in pids {
            let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/fdinfo")) else { continue };
            for e in rd.flatten() {
                let Ok(t) = std::fs::read_to_string(e.path()) else { continue };
                if !t.contains("drm-engine-") {
                    continue;
                }
                let client = t.lines().find_map(|l| l.strip_prefix("drm-client-id:")).map(|x| format!("{pid}:{}", x.trim()));
                if let Some(c) = client {
                    if !seen.insert(c) {
                        continue;
                    }
                }
                for l in t.lines() {
                    let Some(rest) = l.strip_prefix("drm-engine-") else { continue };
                    if rest.starts_with("capacity") {
                        continue;
                    }
                    let Some((name, v)) = rest.split_once(':') else { continue };
                    let ns = v.trim().trim_end_matches("ns").trim().parse::<u64>().unwrap_or(0);
                    *total.entry(name.to_string()).or_default() += ns;
                }
            }
        }
        total
    }
    /// % busy of the busiest engine since the last sample; None on the first sample or off Linux.
    pub fn sample(&mut self, pids: &[u32]) -> Option<f64> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let now = Instant::now();
        let cur = Self::engines(pids);
        let out = self.last.as_ref().and_then(|(t, prev)| {
            let wall = now.duration_since(*t).as_nanos() as f64;
            if wall <= 0.0 {
                return None;
            }
            cur.iter().map(|(k, v)| v.saturating_sub(*prev.get(k).unwrap_or(v)) as f64 / wall * 100.0).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))))
        });
        self.last = Some((now, cur));
        out.map(|x| x.clamp(0.0, 100.0))
    }
}

/// Whole-processor busy % between samples (Linux /proc/stat).
#[derive(Default)]
pub struct CpuSampler {
    last: Option<(u64, u64)>,
}

impl CpuSampler {
    pub fn sample(&mut self) -> Option<f64> {
        let t = std::fs::read_to_string("/proc/stat").ok()?;
        let v: Vec<u64> = t.lines().next()?.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
        if v.len() < 4 {
            return None;
        }
        let idle = v[3] + v.get(4).copied().unwrap_or(0);
        let total: u64 = v.iter().take(8).sum();
        let out = self.last.and_then(|(pt, pi)| {
            let dt = total.saturating_sub(pt);
            (dt > 0).then(|| (1.0 - idle.saturating_sub(pi) as f64 / dt as f64) * 100.0)
        });
        self.last = Some((total, idle));
        out.map(|x| x.clamp(0.0, 100.0))
    }
}

/// NVIDIA card busy % from nvidia-smi (the first card), if it answers.
fn nvidia_busy() -> Option<f64> {
    let mut c = Command::new("nvidia-smi");
    c.args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"]).stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let o = c.output().ok()?;
    String::from_utf8_lossy(&o.stdout).lines().next()?.trim().parse::<f64>().ok()
}

struct Meter {
    drm: DrmSampler,
    cpu: CpuSampler,
}

fn metrics(cfg: &Config, shared: &Shared, m: &mut Meter) -> Value {
    let mut v = serde_json::Map::new();
    let pid = shared.ffmpeg_pid.load(Ordering::Relaxed);
    if let Some(c) = m.cpu.sample() {
        v.insert("Cpu".into(), json!((c * 10.0).round() / 10.0));
    }
    if pid != 0 {
        if let Some((fps, speed, out)) = shared.progress_file.lock().unwrap().as_deref().and_then(read_progress) {
            v.insert("Fps".into(), json!((fps * 10.0).round() / 10.0));
            v.insert("Speed".into(), json!((speed * 100.0).round() / 100.0));
            v.insert("OutSeconds".into(), json!(out.round()));
        }
        let gpu = match cfg.family {
            Family::Nvenc => nvidia_busy(),
            Family::Vaapi(_) => m.drm.sample(&[pid]),
            _ => None,
        };
        if let Some(g) = gpu {
            v.insert("Gpu".into(), json!(g.round()));
        }
    } else {
        // between jobs: start the next job's engine count afresh
        m.drm = DrmSampler::default();
    }
    Value::Object(v)
}

fn log(msg: &str) {
    eprintln!("share-gpu: {msg}");
}

/// Runs until `stop` is set: heartbeats every few seconds (at once when `available`
/// changes), takes jobs while available and approved, converts them on the chip.
/// `on_id` keeps the id the server gave this worker.
pub fn run(net: Arc<dyn Net>, cfg: Config, available: Arc<dyn Fn() -> bool + Send + Sync>, stop: Arc<AtomicBool>, on_id: Arc<dyn Fn(&str) + Send + Sync>) -> Arc<Shared> {
    let shared = Arc::new(Shared {
        status: Mutex::new(Status { worker_id: cfg.worker_id.clone(), ..Default::default() }),
        cancel: Mutex::new(HashSet::new()),
        busy: AtomicBool::new(false),
        hevc: AtomicBool::new(false),
        ffmpeg_pid: AtomicU32::new(0),
        progress_file: Mutex::new(None),
    });
    let cfg = Arc::new(cfg);
    // heartbeats
    {
        let (net, cfg, available, stop, shared, on_id) = (net.clone(), cfg.clone(), available.clone(), stop.clone(), shared.clone(), on_id.clone());
        std::thread::spawn(move || {
            // once, before the first heartbeat: can this chip make HEVC too?
            let hevc = probe_hevc(&cfg.ffmpeg, &cfg.family);
            shared.hevc.store(hevc, Ordering::Relaxed);
            log(&format!("HEVC on this graphics chip: {}", if hevc { "yes" } else { "no" }));
            let mut last_sent = Instant::now() - Duration::from_secs(60);
            let mut last_avail = None;
            let mut meter = Meter { drm: DrmSampler::default(), cpu: CpuSampler::default() };
            while !stop.load(Ordering::Relaxed) {
                let avail = available();
                shared.busy.store(!avail, Ordering::Relaxed);
                if last_avail != Some(avail) || last_sent.elapsed() >= Duration::from_secs(5) {
                    let m = metrics(&cfg, &shared, &mut meter);
                    heartbeat(&*net, &cfg, avail, &shared, &*on_id, m);
                    last_sent = Instant::now();
                    last_avail = Some(avail);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            // tell the server at once that this computer has stopped sharing
            heartbeat(&*net, &cfg, false, &shared, &*on_id, Value::Null);
        });
    }
    // jobs
    {
        let shared = shared.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let (id, approved) = {
                    let s = shared.status.lock().unwrap();
                    (s.worker_id.clone(), s.approved == Some(true))
                };
                let Some(id) = id.filter(|_| approved && !shared.busy.load(Ordering::Relaxed)) else {
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                };
                match net.call("GET", &format!("/Warptail/Workers/{id}/Next?wait=20"), &[], None, Duration::from_secs(35)) {
                    Ok((200, body)) => {
                        let Ok(job) = serde_json::from_slice::<Value>(&body) else { continue };
                        do_job(&*net, &cfg, &shared, &id, &job);
                    }
                    Ok((204, _)) => {}
                    Ok((404, _)) => {
                        // the server forgot this worker (a restart): the next heartbeat signs it up again
                        std::thread::sleep(Duration::from_secs(5));
                    }
                    Ok(_) | Err(_) => std::thread::sleep(Duration::from_secs(5)),
                }
            }
        });
    }
    shared
}

fn heartbeat(net: &dyn Net, cfg: &Config, avail: bool, shared: &Shared, on_id: &(dyn Fn(&str) + Send + Sync), metrics: Value) {
    let id = shared.status.lock().unwrap().worker_id.clone();
    let mut encoders = cfg.family.encoders();
    if shared.hevc.load(Ordering::Relaxed) {
        encoders.extend(cfg.family.hevc_encoder().map(String::from));
    }
    let body = json!({"WorkerId": id, "Name": cfg.name, "Encoders": encoders, "Available": avail, "Kinds": cfg.kinds, "Metrics": metrics});
    let b = body.to_string();
    let r = net.call("POST", "/Warptail/Workers/Heartbeat", &[], Some(("application/json", b.as_bytes())), Duration::from_secs(10));
    let mut s = shared.status.lock().unwrap();
    s.available = avail;
    match r {
        Ok((200, body)) => {
            s.offline = false;
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            if let Some(new_id) = v["WorkerId"].as_str() {
                if s.worker_id.as_deref() != Some(new_id) {
                    s.worker_id = Some(new_id.to_string());
                    on_id(new_id);
                }
            }
            let approved = v["Approved"].as_bool().unwrap_or(false);
            if s.approved != Some(approved) {
                log(if approved { "approved: taking jobs while free" } else { "waiting for the server's owner to approve this computer" });
            }
            s.approved = Some(approved);
            if let Some(c) = v["Cancel"].as_array() {
                shared.cancel.lock().unwrap().extend(c.iter().filter_map(|x| x.as_str().map(String::from)));
            }
        }
        Ok((code, body)) => {
            s.offline = false;
            s.last_error = Some(format!("the server said {code}: {}", String::from_utf8_lossy(&body).chars().take(200).collect::<String>()));
        }
        Err(e) => {
            s.offline = true;
            s.last_error = Some(e);
        }
    }
}

fn spawn_ffmpeg(cfg: &Config, args: &[String], log_file: &Path) -> std::io::Result<Child> {
    let mut c = Command::new(&cfg.ffmpeg);
    c.args(args).stdin(Stdio::null()).stdout(Stdio::null());
    c.stderr(std::fs::File::create(log_file).map(Stdio::from).unwrap_or_else(|_| Stdio::null()));
    if cfg.low_priority {
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            unsafe extern "C" {
                fn setpriority(which: i32, who: u32, prio: i32) -> i32;
            }
            c.pre_exec(|| {
                setpriority(0, 0, 19);
                Ok(())
            });
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(IDLE_PRIORITY_CLASS | CREATE_NO_WINDOW);
        }
    }
    c.spawn()
}

fn last_line(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default().lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("conversion failed").chars().take(300).collect()
}

fn done(net: &dyn Net, wid: &str, job_id: &str, ok: bool, error: &str) {
    let b = json!({"Ok": ok, "Error": error}).to_string();
    let _ = net.call("POST", &format!("/Warptail/Workers/Jobs/{job_id}/Done"), &[("X-Warptail-Worker", wid.to_string())], Some(("application/json", b.as_bytes())), Duration::from_secs(15));
}

fn put(net: &dyn Net, wid: &str, job_id: &str, name: &str, data: &[u8]) -> Result<u16, String> {
    net.call("PUT", &format!("/Warptail/Workers/Jobs/{job_id}/{name}"), &[("X-Warptail-Worker", wid.to_string())], Some(("video/mp2t", data)), Duration::from_secs(180)).map(|r| r.0)
}

fn do_job(net: &dyn Net, cfg: &Config, shared: &Shared, wid: &str, job: &Value) {
    let job_id = job["JobId"].as_str().unwrap_or("").to_string();
    let input = job["Input"].as_str().unwrap_or("");
    if job_id.is_empty() || job_id.contains(['/', '\\', '.']) || !input.starts_with("/Warptail/Workers/Jobs/") {
        log("ignored a job that didn't look right");
        return;
    }
    let url = format!("{}{input}", net.input_base());
    let out = cfg.work_dir.join(&job_id);
    let _ = std::fs::remove_dir_all(&out);
    if let Err(e) = std::fs::create_dir_all(&out) {
        done(net, wid, &job_id, false, &format!("no scratch space: {e}"));
        return;
    }
    let (ways, output) = match build(job, &cfg.family, &url, &out) {
        Ok(x) => x,
        Err(e) => {
            log(&format!("turned down job {job_id}: {e}"));
            done(net, wid, &job_id, false, &e);
            let _ = std::fs::remove_dir_all(&out);
            return;
        }
    };
    log(&format!("job {job_id} ({})", job["Template"].as_str().unwrap_or("")));
    shared.status.lock().unwrap().job = Some(job_id.clone());
    let result = convert(net, cfg, shared, wid, &job_id, &ways, output, &out);
    {
        let mut s = shared.status.lock().unwrap();
        s.job = None;
        match &result {
            Ok(true) => s.jobs_done += 1,
            Ok(false) => {}
            Err(e) => s.last_error = Some(e.clone()),
        }
    }
    match result {
        Ok(true) => done(net, wid, &job_id, true, ""),
        Ok(false) => log(&format!("job {job_id} stopped (taken back by the server, or this computer got busy)")),
        Err(e) => {
            log(&format!("job {job_id} failed: {e}"));
            done(net, wid, &job_id, false, &e);
        }
    }
    let _ = std::fs::remove_dir_all(&out);
    shared.cancel.lock().unwrap().remove(&job_id);
}

/// Clears the metrics' ffmpeg when a conversion ends, however it ends.
struct Running<'a>(&'a Shared);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.ffmpeg_pid.store(0, Ordering::Relaxed);
        *self.0.progress_file.lock().unwrap() = None;
    }
}

/// Ok(true): finished and sent. Ok(false): stopped on purpose. Err: failed.
fn convert(net: &dyn Net, cfg: &Config, shared: &Shared, wid: &str, job_id: &str, ways: &[Vec<String>], output: Output, out: &Path) -> Result<bool, String> {
    let log_file = out.join("ffmpeg.log");
    let mut error = String::from("no way to convert");
    let progress = out.join("progress.txt");
    let _running = Running(shared);
    'ways: for args in ways {
        // -progress: fps and speed for the heartbeat's metrics
        let mut args = args.clone();
        args.splice(0..0, ["-progress".to_string(), progress.to_string_lossy().to_string(), "-nostats".to_string()]);
        let _ = std::fs::remove_file(&progress);
        let mut child = spawn_ffmpeg(cfg, &args, &log_file).map_err(|e| format!("couldn't start ffmpeg: {e}"))?;
        shared.ffmpeg_pid.store(child.id(), Ordering::Relaxed);
        *shared.progress_file.lock().unwrap() = Some(progress.clone());
        let mut next = match output {
            Output::Pieces(n) => n,
            Output::Chunk => 0,
        };
        let started = Instant::now();
        loop {
            let stopped = shared.busy.load(Ordering::Relaxed) || shared.cancel.lock().unwrap().contains(job_id);
            if stopped {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(false);
            }
            if let Output::Pieces(first) = output {
                let f = out.join(format!("{next}.ts"));
                if f.exists() {
                    let data = std::fs::read(&f).map_err(|e| e.to_string())?;
                    match put(net, wid, job_id, &format!("{next}.ts"), &data) {
                        Ok(204) | Ok(200) => {}
                        Ok(410) | Ok(404) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Ok(false);
                        }
                        Ok(code) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(format!("the server turned a piece down ({code})"));
                        }
                        Err(e) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(format!("couldn't send a piece: {e}"));
                        }
                    }
                    let _ = std::fs::remove_file(&f);
                    next += 1;
                    continue;
                }
                let _ = first;
            }
            match child.try_wait() {
                Ok(Some(st)) => {
                    let made_any = match output {
                        Output::Pieces(first) => next > first || out.join(format!("{next}.ts")).exists(),
                        Output::Chunk => st.success() && out.join("chunk.ts").exists(),
                    };
                    if !st.success() && !made_any {
                        error = last_line(&log_file);
                        log(&format!("ffmpeg stopped ({error}) after {:.1} s; trying the next way", started.elapsed().as_secs_f32()));
                        continue 'ways;
                    }
                    if !st.success() {
                        return Err(last_line(&log_file));
                    }
                    match output {
                        Output::Pieces(_) => {
                            // send what's left
                            while out.join(format!("{next}.ts")).exists() {
                                let data = std::fs::read(out.join(format!("{next}.ts"))).map_err(|e| e.to_string())?;
                                match put(net, wid, job_id, &format!("{next}.ts"), &data) {
                                    Ok(204) | Ok(200) => next += 1,
                                    Ok(410) | Ok(404) => return Ok(false),
                                    Ok(code) => return Err(format!("the server turned a piece down ({code})")),
                                    Err(e) => return Err(format!("couldn't send a piece: {e}")),
                                }
                            }
                            return Ok(true);
                        }
                        Output::Chunk => {
                            let data = std::fs::read(out.join("chunk.ts")).map_err(|e| e.to_string())?;
                            return match put(net, wid, job_id, "chunk.ts", &data) {
                                Ok(204) | Ok(200) => Ok(true),
                                Ok(410) | Ok(404) => Ok(false),
                                Ok(code) => Err(format!("the server turned the part down ({code})")),
                                Err(e) => Err(format!("couldn't send the part: {e}")),
                            };
                        }
                    }
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(150)),
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk_job() -> Value {
        json!({"Template": "warptail-chunk-1", "JobId": "abc-c3", "Input": "/Warptail/Workers/Jobs/abc-c3/input?ticket=t",
               "StartSeconds": 360.0, "Seconds": 120.0,
               "Video": {"SourceCodec": "hevc", "Range": "SDR", "Width": 1920, "Height": 1080, "ToneMap": false, "Bitrate": 8000000, "Maxrate": 12000000, "Bufsize": 16000000}})
    }

    #[test]
    fn chunk_args() {
        let (ways, out) = build(&chunk_job(), &Family::Vaapi("/dev/dri/renderD128".into()), "http://nas/x", Path::new("/tmp/j")).unwrap();
        assert_eq!(out, Output::Chunk);
        let a = ways[0].join(" ");
        assert!(a.contains("-ss 360.000 -i http://nas/x -t 120.000"));
        assert!(a.contains("h264_vaapi") && a.contains("scale_vaapi=w=1920:h=1080:format=nv12") && a.ends_with("/tmp/j/chunk.ts"));
        assert!(!a.contains("libx264") && !a.contains("libopenh264"));
    }

    #[test]
    fn hevc_on_each_chip() {
        let mut j = chunk_job();
        j["Video"]["Codec"] = json!("hevc");
        for (fam, enc) in [
            (Family::Vaapi("/dev/dri/renderD128".into()), "-c:v hevc_vaapi -rc_mode VBR -profile:v main"),
            (Family::Nvenc, "-c:v hevc_nvenc -preset p4 -rc vbr -profile:v main -forced-idr 1"),
            (Family::VideoToolbox, "-c:v hevc_videotoolbox -allow_sw 0 -profile:v main"),
        ] {
            let (ways, _) = build(&j, &fam, "x", Path::new("/tmp/j")).unwrap();
            assert!(ways.iter().all(|w| w.join(" ").contains(enc)), "{fam:?}");
            assert!(ways.iter().all(|w| !w.join(" ").contains("h264")), "{fam:?}");
        }
        // the processor never makes HEVC, and an unknown codec is turned down
        assert!(build(&j, &Family::Software, "x", Path::new("/tmp")).is_err());
        j["Video"]["Codec"] = json!("av1");
        assert!(build(&j, &Family::Nvenc, "x", Path::new("/tmp")).is_err());
        // no Codec (a 0.4.1 server) stays H.264
        let (ways, _) = build(&chunk_job(), &Family::VideoToolbox, "x", Path::new("/tmp/j")).unwrap();
        assert!(ways[0].join(" ").contains("h264_videotoolbox"));
    }

    #[test]
    fn turns_down() {
        let mut j = chunk_job();
        j["Video"]["SourceCodec"] = json!("av1");
        assert!(build(&j, &Family::Vaapi("/dev/dri/renderD128".into()), "x", Path::new("/tmp")).is_err());
        assert!(build(&j, &Family::Nvenc, "x", Path::new("/tmp")).is_ok());
        let mut j = chunk_job();
        j["Args"] = json!(["-i", "/etc/passwd"]);
        assert!(build(&j, &Family::Nvenc, "x", Path::new("/tmp")).is_err());
        let mut j = chunk_job();
        j["Template"] = json!("raw");
        assert!(build(&j, &Family::Nvenc, "x", Path::new("/tmp")).is_err());
    }

    #[test]
    fn hls_args() {
        let j = json!({"Template": "warptail-hls-1", "JobId": "j", "Input": "/Warptail/Workers/Jobs/j/input?ticket=t", "StartSegment": 10, "StartSeconds": 60.0, "SegmentSeconds": 6,
            "Video": {"SourceCodec": "hevc", "Range": "HDR10", "Width": 1280, "Height": 720, "ToneMap": true, "Bitrate": 4000000, "Maxrate": 6000000, "Bufsize": 8000000},
            "Audio": {"Index": 1, "Codec": "aac", "Bitrate": 192000, "Channels": 2}});
        let (ways, out) = build(&j, &Family::Nvenc, "http://nas/x", Path::new("/tmp/j")).unwrap();
        assert_eq!(out, Output::Pieces(10));
        assert_eq!(ways.len(), 1, "tone mapping skips the all-on-card way");
        let a = ways[0].join(" ");
        assert!(a.contains("tonemap=hable") && a.contains("h264_nvenc") && a.contains("-start_number 10") && a.contains("-map 0:1?"));
    }

    #[test]
    fn progress_file() {
        let d = std::env::temp_dir().join(format!("wt-progress-{}", std::process::id()));
        std::fs::write(&d, "frame=10\nfps=50.0\nout_time_us=1000000\nspeed=2.0x\nprogress=continue\nframe=900\nfps=312.5\nout_time_us=37500000\nspeed=13.1x\nprogress=continue\n").unwrap();
        assert_eq!(read_progress(&d), Some((312.5, 13.1, 37.5)));
        std::fs::write(&d, "speed=N/A\n").unwrap();
        assert_eq!(read_progress(&d), Some((0.0, 0.0, 0.0)));
        let _ = std::fs::remove_file(&d);
        assert!(CpuSampler::default().sample().is_none());
    }
}
