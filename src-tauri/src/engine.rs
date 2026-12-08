//! Conversion engine. Runs the bundled ffmpeg.exe (and, for AI photo
//! enhancement, realesrgan-ncnn-vulkan.exe) on files on disk, so even large
//! videos never have to be loaded into memory.
//! This module has no Tauri dependency, so it can be tested on its own.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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
    /// image: AI upscale factor, 0 = off, 2 or 4
    #[serde(default)]
    pub ai_scale: u32,
    /// video: "auto" or "encode"
    pub mode: Option<String>,
    /// video: max short-side resolution, 0 = keep
    pub res: Option<u32>,
    /// video: x264 CRF (18 best ... 28 smallest)
    pub crf: Option<u32>,
    /// video: sharpen + denoise + upscale small videos
    #[serde(default)]
    pub enhance: bool,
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
    /// HDR -> normal color conversion available (zscale + tonemap filters)
    pub tonemap: bool,
    /// AI photo enhancement available (realesrgan bundled)
    pub ai: bool,
}

#[derive(Serialize, Debug, Default, Clone)]
pub struct Info {
    pub video: Option<String>,
    pub audio: Option<String>,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    /// HDR video (PQ or HLG), as recorded by newer iPhones
    pub hdr: bool,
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

// ---------- Tool locations ----------

fn app_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())).unwrap_or_default()
}

/// ffmpeg.exe sits next to the app's own .exe. Falls back to ffmpeg on PATH.
pub fn ffmpeg_path() -> PathBuf {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let p = app_dir().join(name);
    if p.exists() { p } else { PathBuf::from(name) }
}

/// realesrgan-ncnn-vulkan(.exe) and its models live in a "realesrgan" folder next to the app.
pub fn realesrgan_dir() -> PathBuf { app_dir().join("realesrgan") }
pub fn realesrgan_path() -> PathBuf {
    let name = if cfg!(windows) { "realesrgan-ncnn-vulkan.exe" } else { "realesrgan-ncnn-vulkan" };
    realesrgan_dir().join(name)
}

fn quiet(mut c: Command) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no black console flashing
    }
    c.stdin(Stdio::null());
    c
}
fn ffmpeg_cmd() -> Command { quiet(Command::new(ffmpeg_path())) }

pub fn caps() -> Caps {
    static CAPS: OnceLock<Caps> = OnceLock::new();
    CAPS.get_or_init(|| {
        let ver = ffmpeg_cmd().arg("-version").stderr(Stdio::null()).output();
        let enc = ffmpeg_cmd().args(["-hide_banner", "-encoders"]).stderr(Stdio::null()).output();
        let fil = ffmpeg_cmd().args(["-hide_banner", "-filters"]).stderr(Stdio::null()).output();
        let ai = realesrgan_path().exists();
        match (ver, enc) {
            (Ok(v), Ok(e)) if v.status.success() => {
                let e = String::from_utf8_lossy(&e.stdout).to_string();
                let f = fil.map(|f| String::from_utf8_lossy(&f.stdout).to_string()).unwrap_or_default();
                let has = |txt: &str, n: &str| txt.lines().any(|l| l.split_whitespace().nth(1) == Some(n));
                Caps {
                    ok: true,
                    version: String::from_utf8_lossy(&v.stdout).lines().next().unwrap_or("").to_string(),
                    webp: has(&e, "libwebp"),
                    avif: has(&e, "libaom-av1") || has(&e, "libsvtav1"),
                    x264: has(&e, "libx264"),
                    tonemap: has(&f, "zscale") && has(&f, "tonemap"),
                    ai,
                }
            }
            _ => Caps { ai, ..Caps::default() },
        }
    }).clone()
}

// ---------- Probe ----------

/// Reads codecs, size, HDR and duration from `ffmpeg -i` output (no ffprobe needed).
pub fn probe(path: &str) -> Result<Info, String> {
    let out = ffmpeg_cmd()
        .args(["-hide_banner", "-i", path])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Could not start ffmpeg: {e}"))?;
    Ok(parse_probe(&String::from_utf8_lossy(&out.stderr)))
}

/// Finds the first "WIDTHxHEIGHT" token, e.g. "1920x1080".
fn find_dims(line: &str) -> Option<(u32, u32)> {
    for part in line.split(|c: char| c == ',' || c == ' ') {
        let mut it = part.split('x');
        if let (Some(a), Some(b), None) = (it.next(), it.next(), it.next()) {
            if let (Ok(w), Ok(h)) = (a.parse::<u32>(), b.parse::<u32>()) {
                if w > 0 && h > 0 { return Some((w, h)); }
            }
        }
    }
    None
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
                if let Some((w, h)) = find_dims(l) { info.width = w; info.height = h; }
                info.hdr = l.contains("smpte2084") || l.contains("arib-std-b67");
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

fn temp_file(ext: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("media-converter-{}-{n}.{ext}", std::process::id()))
}

/// Deletes temporary files when it goes out of scope.
struct TempFiles(Vec<PathBuf>);
impl Drop for TempFiles {
    fn drop(&mut self) { for p in &self.0 { let _ = std::fs::remove_file(p); } }
}

fn last_error(stderr: &str, prefix: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.ends_with('%')).collect();
    let pick = lines.iter().rev()
        .find(|l| { let x = l.to_lowercase(); x.contains("error") || x.contains("invalid") || x.contains("not supported") || x.contains("unknown") || x.contains("no such") || x.contains("failed") })
        .or(lines.last());
    match pick {
        Some(l) => format!("{prefix}: {l}"),
        None => prefix.into(),
    }
}

/// Which output of a program carries its progress.
enum ProgressFrom {
    /// ffmpeg `-progress pipe:1` (stdout): out_time_us=...
    FfmpegStdout { duration: f64 },
    /// realesrgan prints lines like "37.50%" (stderr)
    PercentStderr,
}

/// Runs a program, reporting progress, and lets the Stop button kill it.
fn run_process(
    mut cmd: Command,
    progress: ProgressFrom,
    stage: &str,
    fail_prefix: &str,
    ctl: &Control,
    on_progress: &dyn Fn(Progress),
) -> Result<(), String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("Could not start {fail_prefix}: {e}"))?;
    let stdout = child.stdout.take().ok_or("no output pipe")?;
    let stderr = child.stderr.take().ok_or("no error pipe")?;
    *ctl.child.lock().map_err(|_| "lock")? = Some(child);
    if ctl.cancelled.load(Ordering::SeqCst) { ctl.cancel(); }

    let report = |pct: f64| on_progress(Progress { percent: pct.clamp(0.0, 99.0), stage: stage.into() });
    let errtext = match progress {
        ProgressFrom::FfmpegStdout { duration } => {
            let mut stderr = stderr;
            let t = std::thread::spawn(move || {
                let mut b = Vec::new();
                let _ = stderr.read_to_end(&mut b);
                String::from_utf8_lossy(&b).to_string()
            });
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(v) = line.strip_prefix("out_time_us=") {
                    if let Ok(us) = v.trim().parse::<f64>() {
                        if duration > 0.0 && us >= 0.0 { report(us / 1e6 / duration * 100.0); }
                    }
                }
            }
            t.join().unwrap_or_default()
        }
        ProgressFrom::PercentStderr => {
            let mut stdout = stdout;
            let t = std::thread::spawn(move || { let mut b = Vec::new(); let _ = stdout.read_to_end(&mut b); });
            let mut collected = String::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let l = line.trim();
                if let Some(v) = l.strip_suffix('%') {
                    if let Ok(p) = v.trim().replace(',', ".").parse::<f64>() { report(p); continue; }
                }
                collected.push_str(l);
                collected.push('\n');
            }
            let _ = t.join();
            collected
        }
    };
    let child = ctl.child.lock().map_err(|_| "lock")?.take();
    let status = child.map(|mut c| c.wait());
    if ctl.cancelled.load(Ordering::SeqCst) { return Err("Stopped".into()); }
    match status {
        Some(Ok(s)) if s.success() => Ok(()),
        _ => Err(last_error(&errtext, fail_prefix)),
    }
}

fn run_ffmpeg(args: &[String], duration: f64, stage: &str, ctl: &Control, on_progress: &dyn Fn(Progress)) -> Result<(), String> {
    let mut cmd = ffmpeg_cmd();
    cmd.args(["-hide_banner", "-nostats", "-progress", "pipe:1", "-y"]).args(args);
    run_process(cmd, ProgressFrom::FfmpegStdout { duration }, stage, "Conversion failed", ctl, on_progress)
}

fn done(out: &Path, method: &str) -> Result<Done, String> {
    let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    if size == 0 { return Err("Conversion produced an empty file".into()); }
    Ok(Done { output: out.to_string_lossy().to_string(), size, method: method.into() })
}

fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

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

// ---------- Video ----------

/// Video filter chain: HDR color fix, resize/upscale, clean-up and sharpening.
pub fn video_filters(info: &Info, job: &Job, tonemap_ok: bool) -> String {
    let mut f: Vec<String> = Vec::new();
    // 1. Newer iPhones record HDR. Without this, the MP4 looks grey and washed out.
    if info.hdr && tonemap_ok {
        f.push("zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv".into());
    }
    // 2. Size. The short side is the same whether the video is portrait or landscape.
    let short = info.width.min(info.height);
    let max = job.res.unwrap_or(1080);
    let mut target = if short > 0 { short } else { 0 };
    if job.enhance && short > 0 && short < 720 {
        target = 720; // upscale small (e.g. 3GP) videos
    }
    if max > 0 && target > max { target = max; }
    if target > 0 && target != short {
        f.push(format!("scale='if(gt(iw,ih),-2,{target})':'if(gt(iw,ih),{target},-2)':flags=lanczos"));
    } else if target == 0 && max > 0 {
        f.push(format!("scale='if(gt(iw,ih),-2,min(iw,{max}))':'if(gt(iw,ih),min(ih,{max}),-2)':flags=lanczos"));
    } else {
        f.push("scale=trunc(iw/2)*2:trunc(ih/2)*2".into());
    }
    // 3. Enhance: remove grain/noise, then sharpen.
    if job.enhance {
        f.push("hqdn3d=2:1.5:4:3".into());
        f.push("unsharp=5:5:0.9:3:3:0.0".into());
    }
    f.push("format=yuv420p".into());
    f.join(",")
}

fn convert_video(job: &Job, dir: &Path, stem: &str, in_ext: &str, ctl: &Control, on_progress: &dyn Fn(Progress)) -> Result<Done, String> {
    let info = probe(&job.input)?;
    if info.video.is_none() { return Err("No video track found in this file".into()); }
    let name = if in_ext == "mp4" { format!("{stem}-converted") } else { stem.to_string() };
    let out = unique_path(dir, &name, "mp4");
    let out_s = out.to_string_lossy().to_string();
    let inp = job.input.clone();

    // Fast copy only when nothing about the picture needs to change
    let can_copy = job.mode.as_deref() != Some("encode") && !job.enhance && !info.hdr
        && info.video.as_deref() == Some("h264");
    let audio_ok = matches!(info.audio.as_deref(), None | Some("aac") | Some("mp3"));

    if can_copy {
        let mut a = s(&["-i", &inp, "-map", "0:v:0", "-map", "0:a:0?", "-c:v", "copy"]);
        if audio_ok { a.extend(s(&["-c:a", "copy"])); } else { a.extend(s(&["-c:a", "aac", "-b:a", "192k", "-ac", "2"])); }
        a.extend(s(&["-movflags", "+faststart", &out_s]));
        match run_ffmpeg(&a, info.duration, "Copying", ctl, on_progress) {
            Ok(()) => return done(&out, "Fast copy (no quality loss)"),
            Err(e) if e == "Stopped" => { let _ = std::fs::remove_file(&out); return Err(e); }
            Err(_) => { let _ = std::fs::remove_file(&out); } // fall back to re-encoding
        }
    }

    let crf = job.crf.unwrap_or(23).clamp(15, 35);
    // Slower presets squeeze out more quality per MB
    let preset = if crf <= 18 { "slow" } else if crf <= 20 { "medium" } else { "veryfast" };
    let vf = video_filters(&info, job, caps().tonemap);
    let crf_s = crf.to_string();
    let a = s(&[
        "-i", &inp, "-map", "0:v:0", "-map", "0:a:0?", "-vf", &vf,
        "-c:v", "libx264", "-preset", preset, "-crf", &crf_s,
        "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709",
        "-c:a", "aac", "-b:a", "192k", "-ac", "2", "-movflags", "+faststart", &out_s,
    ]);
    let stage = if job.enhance { "Enhancing" } else { "Converting" };
    match run_ffmpeg(&a, info.duration, stage, ctl, on_progress) {
        Ok(()) => {
            let mut m = String::from("Re-encoded");
            if job.enhance { m.push_str(" + enhanced"); }
            if info.hdr && caps().tonemap { m.push_str(" + HDR colors fixed"); }
            done(&out, &m)
        }
        Err(e) => { let _ = std::fs::remove_file(&out); Err(e) }
    }
}

// ---------- Images ----------

/// Encoder arguments and extra filters for each image format.
fn image_encoder(fmt: &str, q: u32, caps: &Caps) -> Result<(Vec<String>, Vec<String>), String> {
    let mut filters = Vec::new();
    let enc = match fmt {
        "jpg" | "jpeg" => {
            // 100% -> qscale 2 (best), 10% -> 31 (worst)
            let qs = (2.0 + (100 - q) as f64 * 29.0 / 90.0).round() as u32;
            filters.push("format=yuvj444p".to_string());
            s(&["-c:v", "mjpeg", "-q:v", &qs.to_string()])
        }
        "png" => s(&["-c:v", "png"]),
        "bmp" => { filters.push("format=bgr24".into()); s(&["-c:v", "bmp"]) }
        "tiff" | "tif" => s(&["-c:v", "tiff"]),
        "webp" => {
            if !caps.webp { return Err("WebP isn't available in this ffmpeg build".into()); }
            s(&["-c:v", "libwebp", "-quality", &q.to_string()])
        }
        "avif" => {
            if !caps.avif { return Err("AVIF isn't available in this ffmpeg build".into()); }
            let crf = (50.0 - (q - 10) as f64 * 35.0 / 90.0).round() as u32; // 10%->50, 100%->15
            s(&["-c:v", "libaom-av1", "-still-picture", "1", "-crf", &crf.to_string(), "-cpu-used", "6", "-pix_fmt", "yuv420p"])
        }
        "ico" => {
            filters.push("scale=256:256:force_original_aspect_ratio=decrease,format=rgba,pad=256:256:(ow-iw)/2:(oh-ih)/2:color=black@0".into());
            s(&["-c:v", "png"]) // PNG inside the icon
        }
        "gif" => {
            filters.push("split[a][b];[a]palettegen[p];[b][p]paletteuse".into());
            s(&["-c:v", "gif"])
        }
        _ => return Err(format!("Unsupported output format: {fmt}")),
    };
    Ok((enc, filters))
}

fn convert_image(job: &Job, dir: &Path, stem: &str, in_ext: &str, ctl: &Control, on_progress: &dyn Fn(Progress)) -> Result<Done, String> {
    let fmt = job.format.to_lowercase();
    let caps = caps();
    let q = job.quality.clamp(10, 100);
    let (enc, fmt_filters) = image_encoder(&fmt, q, &caps)?;
    let ai = job.ai_scale == 2 || job.ai_scale == 4;
    let suffix = if ai { "-enhanced" } else if in_ext == fmt { "-converted" } else { "" };
    let out = unique_path(dir, &format!("{stem}{suffix}"), &fmt);
    let out_s = out.to_string_lossy().to_string();
    let heic = in_ext == "heic" || in_ext == "heif";
    let mut temps = TempFiles(Vec::new());

    let mut source = job.input.clone();
    let mut filters: Vec<String> = Vec::new();

    if ai {
        if !caps.ai { return Err("AI enhance isn't installed (the realesrgan folder is missing next to the app)".into()); }
        // 1) Any input (HEIC, WebP, ...) -> temporary PNG the AI can read
        let tmp_in = temp_file("png");
        let tmp_ai = temp_file("png");
        temps.0.push(tmp_in.clone());
        temps.0.push(tmp_ai.clone());
        let a = s(&["-i", &job.input, "-frames:v", "1", "-update", "1", "-pix_fmt", "rgb24", &tmp_in.to_string_lossy()]);
        on_progress(Progress { percent: 0.0, stage: "Preparing".into() });
        run_ffmpeg(&a, 0.0, "Preparing", ctl, on_progress).map_err(|e| heic_hint(e, heic))?;
        // 2) AI upscale 4x on the graphics chip (Vulkan)
        let mut cmd = quiet(Command::new(realesrgan_path()));
        cmd.current_dir(realesrgan_dir())
            .arg("-i").arg(&tmp_in)
            .arg("-o").arg(&tmp_ai)
            .args(["-n", "realesrgan-x4plus", "-s", "4", "-f", "png"])
            .arg("-m").arg(realesrgan_dir().join("models"));
        run_process(cmd, ProgressFrom::PercentStderr, "AI enhancing", "AI enhance failed", ctl, on_progress)
            .map_err(|e| if e == "Stopped" { e } else { format!("{e}. AI enhance needs an up-to-date graphics driver.") })?;
        source = tmp_ai.to_string_lossy().to_string();
        // 3) The AI always makes 4x; shrink to 2x if that was chosen
        if job.ai_scale == 2 { filters.push("scale=iw/2:ih/2:flags=lanczos".into()); }
    }

    if job.max_w.is_some() || job.max_h.is_some() {
        let w = job.max_w.unwrap_or(100_000);
        let h = job.max_h.unwrap_or(100_000);
        filters.push(format!("scale=w='min(iw,{w})':h='min(ih,{h})':force_original_aspect_ratio=decrease:flags=lanczos"));
    }
    filters.extend(fmt_filters);

    let mut a: Vec<String> = vec!["-i".into(), source];
    if !filters.is_empty() { a.extend(["-vf".into(), filters.join(",")]); }
    a.extend(enc);
    a.extend(s(&["-frames:v", "1", "-update", "1"]));
    if fmt == "ico" { a.extend(s(&["-f", "ico"])); }
    a.push(out_s);
    match run_ffmpeg(&a, 0.0, "Saving", ctl, on_progress) {
        Ok(()) => done(&out, if ai { "AI enhanced" } else { "Converted" }),
        Err(e) => { let _ = std::fs::remove_file(&out); Err(heic_hint(e, heic && !ai)) }
    }
}

fn heic_hint(e: String, heic: bool) -> String {
    if heic && e != "Stopped" { format!("{e} (this HEIC photo could not be read)") } else { e }
}
