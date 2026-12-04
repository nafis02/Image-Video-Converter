//! Conversion engine. Runs the bundled ffmpeg.exe on files on disk, so even
//! large videos never have to be loaded into memory.
//! This module has no Tauri dependency, so it can be tested on its own.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// ---------- Types shared with the interface ----------

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub input: String,
    /// "image" or "video"
    pub kind: String,
    /// image: jpg, jpeg, png, webp, bmp, tiff, ico, avif, gif. video: mp4
    pub format: String,
    /// image quality 10-100 (jpg, webp, avif)
    #[serde(default = "default_quality")]
    pub quality: u32,
    pub max_w: Option<u32>,
    pub max_h: Option<u32>,
    /// video: "auto" or "encode"
    pub mode: Option<String>,
    /// video: max short-side resolution, 0 = keep
    pub res: Option<u32>,
    /// video: x264 CRF
    pub crf: Option<u32>,
    /// output folder; None = same folder as the input
    pub out_dir: Option<String>,
}
fn default_quality() -> u32 { 90 }

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Progress { pub percent: f64, pub stage: String }

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Done { pub output: String, pub size: u64, pub method: String }

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Caps {
    pub ok: bool,
    pub version: String,
    pub webp: bool,
    pub avif: bool,
    pub x264: bool,
}

#[derive(Serialize, Debug, Default, Clone)]
pub struct Info {
    pub video: Option<String>,
    pub audio: Option<String>,
    pub duration: f64,
}

/// Lets the interface stop the running conversion.
#[derive(Default, Clone)]
pub struct Control {
    pub child: Arc<Mutex<Option<Child>>>,
    pub cancelled: Arc<AtomicBool>,
}
impl Control {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.child.lock() {
            if let Some(c) = g.as_mut() { let _ = c.kill(); }
        }
    }
}

// ---------- ffmpeg location ----------

/// ffmpeg.exe sits next to the app's own .exe. Falls back to ffmpeg on PATH.
pub fn ffmpeg_path() -> PathBuf {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join(name);
            if p.exists() { return p; }
        }
    }
    PathBuf::from(name)
}

fn ffmpeg_cmd() -> Command {
    let mut c = Command::new(ffmpeg_path());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no black console flashing
    }
    c.stdin(Stdio::null());
    c
}

pub fn caps() -> Caps {
    static CAPS: OnceLock<Caps> = OnceLock::new();
    CAPS.get_or_init(|| {
        let ver = ffmpeg_cmd().arg("-version").stderr(Stdio::null()).output();
        let enc = ffmpeg_cmd().args(["-hide_banner", "-encoders"]).stderr(Stdio::null()).output();
        match (ver, enc) {
            (Ok(v), Ok(e)) if v.status.success() => {
                let e = String::from_utf8_lossy(&e.stdout).to_string();
                let has = |n: &str| e.lines().any(|l| l.split_whitespace().nth(1) == Some(n));
                Caps {
                    ok: true,
                    version: String::from_utf8_lossy(&v.stdout).lines().next().unwrap_or("").to_string(),
                    webp: has("libwebp"),
                    avif: has("libaom-av1") || has("libsvtav1"),
                    x264: has("libx264"),
                }
            }
            _ => Caps::default(),
        }
    }).clone()
}

// ---------- Probe ----------

/// Reads codec names and duration from `ffmpeg -i` output (no ffprobe needed).
pub fn probe(path: &str) -> Result<Info, String> {
    let out = ffmpeg_cmd()
        .args(["-hide_banner", "-i", path])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Could not start ffmpeg: {e}"))?;
    Ok(parse_probe(&String::from_utf8_lossy(&out.stderr)))
}

pub fn parse_probe(text: &str) -> Info {
    let mut info = Info::default();
    let codec_after = |line: &str, key: &str| -> Option<String> {
        let i = line.find(key)? + key.len();
        let c: String = line[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if c.is_empty() { None } else { Some(c) }
    };
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Duration: ") {
            let t = rest.split(',').next().unwrap_or("");
            let parts: Vec<f64> = t.split(':').filter_map(|p| p.trim().parse().ok()).collect();
            if parts.len() == 3 { info.duration = parts[0] * 3600.0 + parts[1] * 60.0 + parts[2]; }
        }
        if l.starts_with("Stream #") {
            if info.video.is_none() && l.contains("Video: ") && !l.contains("(attached pic)") {
                info.video = codec_after(l, "Video: ");
            }
            if info.audio.is_none() && l.contains("Audio: ") {
                info.audio = codec_after(l, "Audio: ");
            }
        }
    }
    info
}

// ---------- Helpers ----------

fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let mut p = dir.join(format!("{stem}.{ext}"));
    let mut n = 1;
    while p.exists() {
        p = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    p
}

fn last_error(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let pick = lines.iter().rev()
        .find(|l| { let x = l.to_lowercase(); x.contains("error") || x.contains("invalid") || x.contains("not supported") || x.contains("unknown") || x.contains("no such") })
        .or(lines.last());
    match pick {
        Some(l) => format!("Conversion failed: {l}"),
        None => "Conversion failed".into(),
    }
}

/// Runs ffmpeg with the given arguments, reporting progress through `on_progress`.
fn run_ffmpeg(
    args: &[String],
    duration: f64,
    stage: &str,
    ctl: &Control,
    on_progress: &dyn Fn(Progress),
) -> Result<(), String> {
    let mut cmd = ffmpeg_cmd();
    cmd.args(["-hide_banner", "-nostats", "-progress", "pipe:1", "-y"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("Could not start ffmpeg: {e}"))?;
    let stdout = child.stdout.take().ok_or("no output pipe")?;
    let mut stderr = child.stderr.take().ok_or("no error pipe")?;
    let err_thread = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        String::from_utf8_lossy(&b).to_string()
    });
    *ctl.child.lock().map_err(|_| "lock")? = Some(child);
    if ctl.cancelled.load(Ordering::SeqCst) { ctl.cancel(); }

    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if let Some(v) = line.strip_prefix("out_time_us=") {
            if let Ok(us) = v.trim().parse::<f64>() {
                if duration > 0.0 && us >= 0.0 {
                    let pct = (us / 1e6 / duration * 100.0).clamp(0.0, 99.0);
                    on_progress(Progress { percent: pct, stage: stage.into() });
                }
            }
        }
    }
    let child = ctl.child.lock().map_err(|_| "lock")?.take();
    let status = child.map(|mut c| c.wait());
    let errtext = err_thread.join().unwrap_or_default();
    if ctl.cancelled.load(Ordering::SeqCst) { return Err("Stopped".into()); }
    match status {
        Some(Ok(s)) if s.success() => Ok(()),
        _ => Err(last_error(&errtext)),
    }
}

fn done(out: &Path, method: &str) -> Result<Done, String> {
    let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    if size == 0 { return Err("Conversion produced an empty file".into()); }
    Ok(Done { output: out.to_string_lossy().to_string(), size, method: method.into() })
}

// ---------- Main entry ----------

pub fn convert(job: &Job, ctl: &Control, on_progress: &dyn Fn(Progress)) -> Result<Done, String> {
    ctl.cancelled.store(false, Ordering::SeqCst);
    let input = PathBuf::from(&job.input);
    if !input.exists() { return Err("File not found".into()); }
    let dir = match &job.out_dir {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => input.parent().map(|p| p.to_path_buf()).unwrap_or_default(),
    };
    let stem = input.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "converted".into());
    let in_ext = input.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if job.kind == "video" {
        convert_video(job, &dir, &stem, &in_ext, ctl, on_progress)
    } else {
        convert_image(job, &dir, &stem, &in_ext, ctl, on_progress)
    }
}

fn convert_video(job: &Job, dir: &Path, stem: &str, in_ext: &str, ctl: &Control, on_progress: &dyn Fn(Progress)) -> Result<Done, String> {
    let info = probe(&job.input)?;
    if info.video.is_none() { return Err("No video track found in this file".into()); }
    let name = if in_ext == "mp4" { format!("{stem}-converted") } else { stem.to_string() };
    let out = unique_path(dir, &name, "mp4");
    let out_s = out.to_string_lossy().to_string();
    let inp = job.input.clone();

    let can_copy = job.mode.as_deref() != Some("encode") && info.video.as_deref() == Some("h264");
    let audio_ok = matches!(info.audio.as_deref(), None | Some("aac") | Some("mp3"));

    if can_copy {
        let mut a: Vec<String> = ["-i", &inp, "-map", "0:v:0", "-map", "0:a:0?", "-c:v", "copy"].map(String::from).to_vec();
        if audio_ok { a.extend(["-c:a", "copy"].map(String::from)); }
        else { a.extend(["-c:a", "aac", "-b:a", "128k", "-ac", "2"].map(String::from)); }
        a.extend(["-movflags", "+faststart", &out_s].map(String::from));
        match run_ffmpeg(&a, info.duration, "Copying", ctl, on_progress) {
            Ok(()) => return done(&out, "Fast copy"),
            Err(e) if e == "Stopped" => { let _ = std::fs::remove_file(&out); return Err(e); }
            Err(_) => { let _ = std::fs::remove_file(&out); } // fall back to re-encoding
        }
    }

    let res = job.res.unwrap_or(1080);
    let vf = if res > 0 {
        format!("scale='if(gt(iw,ih),-2,min(iw,{res}))':'if(gt(iw,ih),min(ih,{res}),-2)'")
    } else {
        "scale=trunc(iw/2)*2:trunc(ih/2)*2".into()
    };
    let crf = job.crf.unwrap_or(23).clamp(15, 35).to_string();
    let a: Vec<String> = [
        "-i", &inp, "-map", "0:v:0", "-map", "0:a:0?", "-vf", &vf,
        "-c:v", "libx264", "-preset", "veryfast", "-crf", &crf, "-pix_fmt", "yuv420p",
        "-c:a", "aac", "-b:a", "128k", "-ac", "2", "-movflags", "+faststart", &out_s,
    ].map(String::from).to_vec();
    match run_ffmpeg(&a, info.duration, "Converting", ctl, on_progress) {
        Ok(()) => done(&out, "Re-encoded"),
        Err(e) => { let _ = std::fs::remove_file(&out); Err(e) }
    }
}

fn convert_image(job: &Job, dir: &Path, stem: &str, in_ext: &str, ctl: &Control, on_progress: &dyn Fn(Progress)) -> Result<Done, String> {
    let fmt = job.format.to_lowercase();
    let ext = match fmt.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tiff" | "tif" | "ico" | "avif" | "gif" => fmt.clone(),
        _ => return Err(format!("Unsupported output format: {fmt}")),
    };
    let name = if in_ext == ext { format!("{stem}-converted") } else { stem.to_string() };
    let out = unique_path(dir, &name, &ext);
    let out_s = out.to_string_lossy().to_string();
    let q = job.quality.clamp(10, 100);
    let caps = caps();

    let mut filters: Vec<String> = Vec::new();
    if job.max_w.is_some() || job.max_h.is_some() {
        let w = job.max_w.unwrap_or(100_000);
        let h = job.max_h.unwrap_or(100_000);
        filters.push(format!("scale=w='min(iw,{w})':h='min(ih,{h})':force_original_aspect_ratio=decrease"));
    }
    let mut enc: Vec<String> = Vec::new();
    match fmt.as_str() {
        "jpg" | "jpeg" => {
            // 100% -> qscale 2 (best), 10% -> 31 (worst)
            let qs = (2.0 + (100 - q) as f64 * 29.0 / 90.0).round() as u32;
            filters.push("format=yuvj444p".into());
            enc.extend(["-c:v".into(), "mjpeg".into(), "-q:v".into(), qs.to_string()]);
        }
        "png" => enc.extend(["-c:v", "png"].map(String::from)),
        "bmp" => { filters.push("format=bgr24".into()); enc.extend(["-c:v", "bmp"].map(String::from)); }
        "tiff" | "tif" => enc.extend(["-c:v", "tiff"].map(String::from)),
        "webp" => {
            if !caps.webp { return Err("WebP isn't available in this ffmpeg build".into()); }
            enc.extend(["-c:v".into(), "libwebp".into(), "-quality".into(), q.to_string()]);
        }
        "avif" => {
            if !caps.avif { return Err("AVIF isn't available in this ffmpeg build".into()); }
            let crf = (50.0 - (q - 10) as f64 * 35.0 / 90.0).round() as u32; // 10%->50, 100%->15
            enc.extend(["-c:v".into(), "libaom-av1".into(), "-still-picture".into(), "1".into(),
                        "-crf".into(), crf.to_string(), "-cpu-used".into(), "6".into(), "-pix_fmt".into(), "yuv420p".into()]);
        }
        "ico" => {
            filters.push("scale=256:256:force_original_aspect_ratio=decrease,format=rgba,pad=256:256:(ow-iw)/2:(oh-ih)/2:color=black@0".into());
            enc.extend(["-c:v", "png"].map(String::from)); // PNG inside the icon
        }
        "gif" => {
            filters.push("split[a][b];[a]palettegen[p];[b][p]paletteuse".into());
            enc.extend(["-c:v", "gif"].map(String::from));
        }
        _ => {}
    }
    let mut a: Vec<String> = vec!["-i".into(), job.input.clone()];
    if !filters.is_empty() { a.extend(["-vf".into(), filters.join(",")]); }
    a.extend(enc);
    a.extend(["-frames:v", "1", "-update", "1"].map(String::from));
    if fmt == "ico" { a.extend(["-f", "ico"].map(String::from)); }
    a.push(out_s);
    match run_ffmpeg(&a, 0.0, "Converting", ctl, on_progress) {
        Ok(()) => done(&out, "Converted"),
        Err(e) => {
            let _ = std::fs::remove_file(&out);
            if in_ext == "heic" || in_ext == "heif" {
                Err(format!("{e} (this HEIC photo could not be read)"))
            } else { Err(e) }
        }
    }
}
