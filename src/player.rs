//! Playback: the player API (streams.rs) or yt-dlp finds the streams, one
//! ffmpeg decodes audio (played with cpal), another decodes video frames.
//! The audio clock decides which frame is due, so picture and sound stay
//! together.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Stream {
    pub video: Option<String>,
    pub audio: String,
    pub width: u32,
    pub height: u32,
    /// yt-dlp's codec name of the picture, such as avc1.64001F or av01.0.17M.10.
    pub vcodec: String,
    pub fps: f64,
    /// Seconds; 0 when unknown (live).
    pub duration: f64,
    pub live: bool,
    pub user_agent: Option<String>,
    pub title: String,
    pub channel: String,
}

impl Stream {
    /// When the stream URLs stop working (YouTube's `expire=`, Unix seconds),
    /// the earliest of picture and sound; None when they do not say.
    pub fn expires(&self) -> Option<u64> {
        let of = |url: &str| {
            let at = url.find("expire=").or_else(|| url.find("/expire/"))?;
            let digits = url[at..].trim_start_matches("expire=").trim_start_matches("/expire/");
            let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
            digits[..end].parse::<u64>().ok()
        };
        let audio = of(&self.audio)?;
        match self.video.as_deref() {
            Some(v) => Some(audio.min(of(v)?)),
            None => Some(audio),
        }
    }
}

/// yt-dlp's format choice: H.264 first (cheapest to decode), no taller than
/// `quality`, with the best audio. Above 1080p YouTube has no H.264, so there
/// the tallest picture wins (VP9 or AV1, decoded on NVDEC when present).
fn format_for(quality: u32) -> String {
    let q = quality;
    if q > 1080 {
        return format!("bv*[height<={q}][height>1080]+ba[acodec=opus]/bv*[height<={q}][height>1080]+ba/{}", format_for(1080));
    }
    format!(
        "bv*[height<={q}][vcodec^=avc1]+ba[acodec=opus]/bv*[height<={q}][vcodec^=avc1]+ba/\
         bv*[height<={q}]+ba/b[height<={q}]/bv*+ba/b"
    )
}

/// Ask yt-dlp for the stream URLs. Without `js` it skips YouTube's JS
/// challenge (a deno run of ~0.6 s that fails here anyway): the clients it
/// asks give full-speed URLs without it, and resolving takes half the time.
pub fn resolve(id: &str, quality: u32, cookies: Option<&Path>, js: bool) -> Result<Stream, String> {
    let mut cmd = Command::new("yt-dlp");
    cmd.args(["-J", "--no-playlist", "--no-warnings", "-f", &format_for(quality)]);
    if !js {
        cmd.arg("--no-js-runtimes");
    }
    if let Some(c) = cookies {
        cmd.arg("--cookies").arg(c);
    }
    cmd.arg(format!("https://www.youtube.com/watch?v={id}"));
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "yt-dlp: not installed (needed when YouTube refuses yt's own request)".to_string(),
            _ => format!("yt-dlp: {e}"),
        })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let mut line = err
            .lines()
            .rev()
            .find(|l| l.starts_with("ERROR") || l.contains("error: "))
            .unwrap_or("yt-dlp failed")
            .trim_start_matches("ERROR: ")
            .to_string();
        // an old yt-dlp is the usual cause: YouTube changes faster
        if let Some((version, days)) = ytdlp_age()
            && days > OLD_YTDLP_DAYS
        {
            line.push_str(&format!(" (yt-dlp {version} is {days} days old: update it with `yt-dlp -U` or `pip install -U yt-dlp`)"));
        } else if (line.contains("Requested format is not available") || line.contains("Only images are available"))
            && !has_js_runtime()
        {
            // a current yt-dlp gets no video formats without one
            line.push_str(" (yt-dlp needs a JavaScript runtime for YouTube: install deno)");
        }
        return Err(line);
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|_| "yt-dlp sent bad JSON")?;
    parse_stream(&v)
}

/// Older than this, a failing yt-dlp is told to update.
const OLD_YTDLP_DAYS: i64 = 90;

/// Whether a JavaScript runtime yt-dlp can use (deno, node, bun, quickjs) is on PATH.
fn has_js_runtime() -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    std::env::split_paths(&path).any(|dir| ["deno", "node", "bun", "qjs"].iter().any(|n| dir.join(n).is_file()))
}

/// The installed yt-dlp's version (a date) and its age in days; asked once.
fn ytdlp_age() -> Option<(String, i64)> {
    static AGE: std::sync::OnceLock<Option<(String, i64)>> = std::sync::OnceLock::new();
    AGE.get_or_init(|| {
        let out = Command::new("yt-dlp").arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let released = days_from_version(&version)?;
        let today = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64 / 86_400;
        Some((version, today - released))
    })
    .clone()
}

/// "2025.04.30" (or "2025.04.30.123456") → days since 1970-01-01.
fn days_from_version(version: &str) -> Option<i64> {
    let mut parts = version.split('.');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if !(2000..3000).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // days from civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn parse_stream(v: &Value) -> Result<Stream, String> {
    let agent = |f: &Value| f["http_headers"]["User-Agent"].as_str().map(String::from);
    let num = |x: &Value| x.as_f64().unwrap_or(0.0);
    let mut stream = Stream {
        video: None,
        audio: String::new(),
        width: 0,
        height: 0,
        vcodec: String::new(),
        fps: 30.0,
        duration: num(&v["duration"]),
        live: v["is_live"].as_bool().unwrap_or(false),
        user_agent: agent(v),
        title: crate::yt::plain(v["title"].as_str().unwrap_or_default()),
        channel: crate::yt::plain(v["channel"].as_str().or(v["uploader"].as_str()).unwrap_or_default()),
    };
    let set_video = |s: &mut Stream, f: &Value, url: &str| {
        s.video = Some(url.to_string());
        s.width = num(&f["width"]) as u32;
        s.height = num(&f["height"]) as u32;
        s.vcodec = f["vcodec"].as_str().unwrap_or_default().to_string();
        let fps = num(&f["fps"]);
        if fps > 1.0 {
            s.fps = fps;
        }
    };
    if let Some(parts) = v["requested_formats"].as_array() {
        for f in parts {
            let Some(url) = f["url"].as_str() else { continue };
            if f["vcodec"].as_str().is_some_and(|c| c != "none") && stream.video.is_none() {
                set_video(&mut stream, f, url);
                stream.user_agent = agent(f).or(stream.user_agent.take());
            } else if stream.audio.is_empty() {
                stream.audio = url.to_string();
            }
        }
    } else if let Some(url) = v["url"].as_str() {
        stream.audio = url.to_string();
        if v["vcodec"].as_str().is_some_and(|c| c != "none") {
            set_video(&mut stream, v, url);
        }
    }
    if stream.audio.is_empty() {
        // video-only answer: let ffmpeg take the sound from the same URL
        stream.audio = stream.video.clone().ok_or("yt-dlp gave no stream")?;
    }
    if stream.video.is_some() && (stream.width < 2 || stream.height < 2) {
        stream.width = 1280;
        stream.height = 720;
    }
    stream.width &= !1;
    stream.height &= !1;
    Ok(stream)
}

/// Sound waiting this long for data while playing: its decoder starts again.
const STALL: Duration = Duration::from_secs(6);

/// Whether this ffmpeg's http reader knows `-request_size` (asked once).
fn ffmpeg_has_request_size() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-h", "protocol=http"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("-request_size "))
    })
}

fn ffmpeg_input(cmd: &mut Command, url: &str, at: f64, live: bool, agent: Option<&str>) {
    cmd.args(["-nostdin", "-v", "error"]);
    if url.starts_with("http") {
        // a connection that stops sending fails after 10 s instead of
        // waiting for ever (the reconnect options then take over)
        cmd.args(["-rw_timeout", "10000000"]);
    }
    if url.starts_with("http") && !live {
        cmd.args(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "4"]);
        // YouTube throttles open-ended ranges (`bytes=N-`) to ~250 KB/s after a
        // short burst; bounded ranges come at full speed. Measured on a 720p
        // stream: video start 0.75 -> 0.11 s, seek 3.7 -> 0.2 s.
        // (the option came in FFmpeg 8.0; older ones stop on it as unknown)
        if ffmpeg_has_request_size() {
            cmd.args(["-request_size", "10000000"]);
        }
    }
    if let Some(a) = agent {
        cmd.args(["-user_agent", a]);
    }
    if at > 0.05 && !live {
        cmd.args(["-ss", &format!("{at:.3}")]);
    }
    cmd.args(["-i", url]);
}

// ---------------------------------------------------------------- audio

struct Record {
    /// Frames taken from the ring before the last callback's buffer.
    before: u64,
    /// Real (non-silent) frames in that buffer.
    real: u64,
    /// When its first frame reaches the speaker, ns after `epoch`.
    play_at: u64,
}

struct Shared {
    epoch: Instant,
    rate: u32,
    /// Bumped by every seek; the callback empties the ring when it sees a new one.
    generation: AtomicU64,
    seen: AtomicU64,
    /// Position (f64 bits) where this generation starts.
    base: AtomicU64,
    paused: AtomicBool,
    /// Clock (f64 bits) at the moment of pausing.
    frozen: AtomicU64,
    volume: AtomicU32,
    /// The decoder of this generation reached the end.
    ended: AtomicBool,
    /// Decoder runs in a row that ended without a single sample: the
    /// server refuses the URL (403 when it expired or was never valid).
    silent_ends: AtomicU32,
    /// Any sound at all from this stream yet.
    heard_any: AtomicBool,
    /// The sound decoder's last error line (e.g. an HTTP 403), for the log.
    last_error: Mutex<String>,
    starved: AtomicBool,
    record: Mutex<Record>,
}

fn f64_load(a: &AtomicU64) -> f64 {
    f64::from_bits(a.load(Ordering::Acquire))
}

fn f64_store(a: &AtomicU64, v: f64) {
    a.store(v.to_bits(), Ordering::Release);
}

impl Shared {
    fn clock(&self) -> f64 {
        if self.paused.load(Ordering::Acquire) {
            return f64_load(&self.frozen);
        }
        let base = f64_load(&self.base);
        if self.seen.load(Ordering::Acquire) != self.generation.load(Ordering::Acquire) {
            return base;
        }
        let r = self.record.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.epoch.elapsed().as_nanos() as u64;
        let rate = f64::from(self.rate);
        let since = now.saturating_sub(r.play_at) as f64 / 1e9;
        base + r.before as f64 / rate + since.min(r.real as f64 / rate)
    }
}

/// Frames per device period on Linux: the ALSA default through PipeWire keeps
/// ~20 ms queued, which goes silent under large power-saving quanta (same as mcli).
fn buffer_size(supported: &cpal::SupportedBufferSize) -> cpal::BufferSize {
    let wanted = std::env::var("YT_AUDIO_PERIOD")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(4096);
    if wanted == 0 {
        return cpal::BufferSize::Default;
    }
    match supported {
        cpal::SupportedBufferSize::Range { min, max } => {
            cpal::BufferSize::Fixed(wanted.clamp(*min, *max))
        }
        cpal::SupportedBufferSize::Unknown => cpal::BufferSize::Fixed(wanted),
    }
}

struct Callback {
    cons: HeapCons<f32>,
    shared: Arc<Shared>,
    channels: usize,
    taken: u64,
}

impl Callback {
    fn fill<T: Copy>(&mut self, data: &mut [T], info: &cpal::OutputCallbackInfo, conv: fn(f32) -> T) {
        let sh = &*self.shared;
        let generation = sh.generation.load(Ordering::Acquire);
        if generation != sh.seen.load(Ordering::Relaxed) {
            self.cons.clear();
            self.taken = 0;
            if let Ok(mut r) = sh.record.lock() {
                *r = Record { before: 0, real: 0, play_at: u64::MAX };
            }
            sh.seen.store(generation, Ordering::Release);
        }
        let silence = conv(0.0);
        if sh.paused.load(Ordering::Acquire) {
            data.fill(silence);
            return;
        }
        let ts = info.timestamp();
        let delay = ts.playback.duration_since(ts.callback);
        let v = f32::from_bits(sh.volume.load(Ordering::Relaxed));
        let gain = v * v;
        let mut real = 0u64;
        let mut lr = [0f32; 2];
        for frame in data.chunks_mut(self.channels) {
            if self.cons.occupied_len() >= 2 {
                self.cons.pop_slice(&mut lr);
                real += 1;
            } else {
                lr = [0.0, 0.0];
            }
            frame[0] = conv(lr[0] * gain);
            if frame.len() > 1 {
                frame[1] = conv(lr[1] * gain);
                frame[2..].fill(silence);
            }
        }
        sh.starved.store(real == 0, Ordering::Relaxed);
        if let Ok(mut r) = sh.record.try_lock() {
            *r = Record {
                before: self.taken,
                real,
                play_at: (sh.epoch.elapsed() + delay).as_nanos() as u64,
            };
        }
        self.taken += real;
    }
}

fn open_output(cons: HeapCons<f32>, shared: Arc<Shared>, device: cpal::Device, config: StreamConfig, format: SampleFormat) -> Result<cpal::Stream, String> {
    let mut cb = Callback { cons, shared, channels: usize::from(config.channels.max(1)), taken: 0 };
    let err = |_e: cpal::Error| {};
    let stream = match format {
        SampleFormat::F32 => device.build_output_stream(config, move |d: &mut [f32], i| cb.fill(d, i, |s| s), err, None),
        SampleFormat::I16 => device.build_output_stream(config, move |d: &mut [i16], i| cb.fill(d, i, |s| (s.clamp(-1.0, 1.0) * 32767.0) as i16), err, None),
        SampleFormat::I32 => device.build_output_stream(config, move |d: &mut [i32], i| cb.fill(d, i, |s| (f64::from(s.clamp(-1.0, 1.0)) * 2147483647.0) as i32), err, None),
        SampleFormat::U16 => device.build_output_stream(config, move |d: &mut [u16], i| cb.fill(d, i, |s| ((s.clamp(-1.0, 1.0) + 1.0) * 32767.5) as u16), err, None),
        other => return Err(format!("unsupported audio format {other:?}")),
    }
    .map_err(|e| format!("audio: {e}"))?;
    stream.play().map_err(|e| format!("audio: {e}"))?;
    Ok(stream)
}

/// An ffmpeg error line without its `[tcp @ 0x…]` tag and without URLs
/// (stream URLs are long and carry the IP address).
fn error_text(line: &str) -> String {
    let mut line = line.trim();
    if line.starts_with('[')
        && let Some(end) = line.find("] ")
    {
        line = &line[end + 2..];
    }
    line.split_whitespace()
        .map(|w| if w.contains("://") { "<url>" } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How much an ffmpeg line says about why a stream failed: the server's
/// answer, then the network, then anything else.
fn error_rank(line: &str) -> u8 {
    let l = line.to_ascii_lowercase();
    if l.contains("http error") || l.contains("server returned") {
        4
    } else if ["resolve hostname", "connection", "timed out", "tls", "certificate", "network is unreachable", "protocol not found"]
        .iter()
        .any(|k| l.contains(k))
    {
        3
    } else if l.contains("error") || l.contains("failed") || l.contains("invalid") {
        2
    } else {
        1
    }
}

/// Whether ffmpeg's reason is the server saying no (and not the network).
pub fn server_refused(why: &str) -> bool {
    let l = why.to_ascii_lowercase();
    l.contains("http error") || l.contains("server returned")
}

/// ffmpeg → f32 stereo → ring, for one generation.
fn audio_decoder(stream: &Stream, at: f64, shared: Arc<Shared>, prod: Arc<Mutex<HeapProd<f32>>>, generation: u64) -> Option<Child> {
    let mut cmd = Command::new("ffmpeg");
    ffmpeg_input(&mut cmd, &stream.audio, at, stream.live, stream.user_agent.as_deref());
    cmd.args(["-vn", "-sn", "-threads", "1", "-ac", "2", "-ar", &shared.rate.to_string(), "-f", "f32le", "-"]);
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    if let Some(err) = child.stderr.take() {
        let shared = shared.clone();
        std::thread::spawn(move || {
            use std::io::BufRead as _;
            // ffmpeg's last line ("Input/output error") says the same for a
            // 403, a failed DNS lookup and a dropped connection: keep the
            // line that names the cause
            let mut best = 0;
            for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                let line = error_text(&line);
                let rank = error_rank(&line);
                if !line.is_empty() && rank >= best {
                    best = rank;
                    *shared.last_error.lock().unwrap_or_else(|e| e.into_inner()) = line.chars().take(300).collect();
                }
            }
        });
    }
    std::thread::spawn(move || {
        let current = |sh: &Shared| sh.generation.load(Ordering::Acquire) == generation;
        // the callback must empty the old ring first, or it drops our start
        while shared.seen.load(Ordering::Acquire) != generation {
            if !current(&shared) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut bytes = vec![0u8; 32 * 1024];
        let mut samples: Vec<f32> = Vec::with_capacity(8 * 1024);
        let mut carry = 0usize;
        let mut heard = false;
        loop {
            let n = match out.read(&mut bytes[carry..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => n + carry,
            };
            if !heard {
                heard = true;
                shared.silent_ends.store(0, Ordering::Relaxed);
                shared.heard_any.store(true, Ordering::Relaxed);
            }
            let whole = n / 4 * 4;
            samples.clear();
            samples.extend(bytes[..whole].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
            bytes.copy_within(whole..n, 0);
            carry = n - whole;
            let mut rest = &samples[..];
            while !rest.is_empty() {
                {
                    let mut p = prod.lock().unwrap_or_else(|e| e.into_inner());
                    if !current(&shared) {
                        return;
                    }
                    let pushed = p.push_slice(rest);
                    rest = &rest[pushed..];
                }
                if !rest.is_empty() {
                    // the ring holds 2 s; refill in large steps
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        if current(&shared) {
            if !heard {
                shared.silent_ends.fetch_add(1, Ordering::Relaxed);
            }
            shared.ended.store(true, Ordering::Release);
        }
    });
    Some(child)
}

// ---------------------------------------------------------------- video

/// One decoded picture: planar YUV 4:2:0 (I420), BT.709 TV range.
pub struct Frame {
    pub pts: f64,
    pub data: Vec<u8>,
    pub size: (u32, u32),
    /// The letters of this picture, drawn by the GPU (then `data` is empty).
    pub layer: Option<Layer>,
}

/// How the GPU is to draw the picture: underlay's recipe, and where the
/// picture sits in the grid of samples.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Letters {
    pub recipe: underlay::Recipe,
    pub at: (usize, usize),
    /// The picture itself is wanted too, for the text over it.
    pub samples: bool,
    /// The terminal takes [`underlay::kitty::Buffer::create_apart`].
    pub apart: bool,
}

/// Buffers `yt-gpu` draws into: three waiting for their time, one shown, two
/// the terminal may still read, one being drawn.
const LAYERS: usize = 7;

struct Layers {
    buffers: Vec<underlay::kitty::Buffer>,
    letters: Arc<Letters>,
    /// The picture's size.
    size: (u32, u32),
    /// Where `yt-gpu` hears which buffer is free again.
    free: Mutex<std::process::ChildStdin>,
}

/// One drawn picture. Its buffer is drawn again once this is dropped.
pub struct Layer {
    all: Arc<Layers>,
    which: usize,
}

impl Layer {
    pub fn buffer(&self) -> &underlay::kitty::Buffer {
        &self.all.buffers[self.which]
    }

    pub fn letters(&self) -> &Letters {
        &self.all.letters
    }

    /// The picture as I420, where [`Letters::samples`] asked for it.
    pub fn picture(&self) -> Option<Vec<u8>> {
        let (w, h) = (self.all.size.0 as usize, self.all.size.1 as usize);
        let words = self.buffer().more().get(..w * h * 4).filter(|_| self.letters().samples)?;
        let mut out = Vec::with_capacity(i420_len(w as u32, h as u32));
        out.extend(words.chunks_exact(4).map(|p| p[0]));
        for k in [1, 2] {
            for row in words.chunks_exact(w * 4).step_by(2) {
                out.extend(row.chunks(8).map(|p| p[k]));
            }
        }
        Some(out)
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        // (it may have ended: nothing to tell then)
        let _ = self.all.free.lock().unwrap_or_else(|e| e.into_inner()).write_all(&[self.which as u8]);
    }
}

/// Bytes of one I420 picture.
fn i420_len(w: u32, h: u32) -> usize {
    let (w, h) = (w as usize, h as usize);
    w * h + 2 * w.div_ceil(2) * h.div_ceil(2)
}

struct VideoFeed {
    child: Child,
    frames: Receiver<Frame>,
    pool: Sender<Vec<u8>>,
    pending: VecDeque<Frame>,
    done: Arc<AtomicBool>,
    /// A picture has arrived.
    got: Arc<AtomicBool>,
    /// Pictures delivered so far.
    count: Arc<AtomicU64>,
    /// Start of the current rate check: when and at which count.
    window: Option<(Instant, u64)>,
    /// Decoding on a GPU.
    hw: Option<Hw>,
    /// Drawing there too (`yt-gpu`).
    letters: bool,
    started: Instant,
    /// Frames per second this decoder was asked for.
    fps: f64,
}

/// What [`Playback::tick`] found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tick {
    Playing,
    Ended,
    /// The server refuses the stream URLs: resolve the video again.
    Refused,
    /// The sound plays but the picture's decoder ends without a picture,
    /// again and again.
    NoPicture,
}

/// Frames per second drawn at most on battery, from the `battery_fps`
/// setting (0: no limit). At 4x full screen on a ThinkPad T480, 60 fps video
/// took 6.2-7 W of CPU package and 30 fps 1.9-2.1 W.
pub static BATTERY_FPS: AtomicU32 = AtomicU32::new(30);

/// Running on battery: a mains supply exists and is unplugged.
fn on_battery() -> bool {
    let Ok(dir) = std::fs::read_dir("/sys/class/power_supply") else { return false };
    let mut mains = false;
    for entry in dir.flatten() {
        let p = entry.path();
        if std::fs::read_to_string(p.join("type")).is_ok_and(|t| t.trim() == "Mains") {
            mains = true;
            if std::fs::read_to_string(p.join("online")).is_ok_and(|o| o.trim() == "1") {
                return false;
            }
        }
    }
    mains
}

/// The lowest stream height worth asking for. YouTube has 50 and 60 fps
/// only from 720p up: a small window that 480p would fill still gets 720p,
/// or a 60 fps video plays at 30. Not when the battery limit would throw
/// those frames away anyway.
pub fn lowest_height() -> u32 {
    let cap = BATTERY_FPS.load(Ordering::Relaxed);
    if cap > 0 && cap < 50 && on_battery() { 480 } else { 720 }
}

/// Frames per second asked of the decoder: the stream's, or the battery
/// limit when unplugged.
fn out_fps(stream: &Stream) -> f64 {
    let cap = BATTERY_FPS.load(Ordering::Relaxed);
    if cap > 0 && f64::from(cap) < stream.fps - 0.5 && on_battery() { f64::from(cap) } else { stream.fps }
}

/// Set once a hardware decoder failed to give a picture: skipped from then on.
static VAAPI_BROKEN: AtomicBool = AtomicBool::new(false);
/// The driver would not show its picture's own memory: ffmpeg copies it out.
static VAAPI_NO_MAP: AtomicBool = AtomicBool::new(false);
/// The VA-API scaler would not give I420: NV12 is downloaded and split on the CPU.
static VAAPI_NO_I420: AtomicBool = AtomicBool::new(false);
static NVDEC_BROKEN: AtomicBool = AtomicBool::new(false);
/// Source height a hardware decoder could not keep the frame rate at (the
/// iGPU scaling 8K, say): skipped from that height up.
static VAAPI_SLOW_AT: AtomicU32 = AtomicU32::new(u32::MAX);
static NVDEC_SLOW_AT: AtomicU32 = AtomicU32::new(u32::MAX);

/// YT_HWDEC names one decoder: keep it even when it is slow.
fn hw_forced() -> bool {
    matches!(std::env::var("YT_HWDEC").as_deref(), Ok("vaapi" | "nvdec"))
}

/// Where pictures are decoded.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hw {
    /// VA-API on the integrated GPU (render node), scaled there too: only the
    /// small frame crosses to the CPU, and the discrete GPU stays asleep.
    Vaapi(&'static str),
    /// NVIDIA's decoder (`*_cuvid`).
    Nvdec(&'static str),
}

/// The integrated GPU's render node: the one an Intel or AMD driver serves.
fn igpu_node() -> Option<&'static str> {
    static NODE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NODE.get_or_init(|| {
        (128..136).map(|n| format!("/dev/dri/renderD{n}")).find(|dev| {
            let name = dev.trim_start_matches("/dev/dri/");
            std::fs::read_link(format!("/sys/class/drm/{name}/device/driver"))
                .ok()
                .and_then(|d| d.file_name().map(|f| f.to_string_lossy().into_owned()))
                .is_some_and(|d| matches!(d.as_str(), "xe" | "i915" | "amdgpu"))
        })
    })
    .as_deref()
}

/// The hardware decoder for this stream, if any. The iGPU (VA-API) from
/// 720p: decoding and shrinking there cost a ThinkPad T480 5.7 W where
/// software took 8.3 W (1080p60, same 43 fps), and at 720p60 on a Raptor
/// Lake laptop 7 % of a core where software took 18 %, for the same or a
/// little less power. A discrete GPU (NVDEC) only
/// above 1080p, where software cannot keep 60 fps: waking it costs more than
/// it saves below that. YT_HWDEC: 0 off, 1 at every size, vaapi or nvdec to
/// use only that one (at every size).
fn hw_decoder(stream: &Stream) -> Option<Hw> {
    let force = std::env::var("YT_HWDEC").ok();
    let force = force.as_deref();
    if force == Some("0") || force.is_none() && stream.height < 720 {
        return None;
    }
    // from 720p to 1080p only the iGPU is worth it
    let igpu_only = force.is_none() && stream.height <= 1088;
    let c = stream.vcodec.as_str();
    let codec = match () {
        _ if c.starts_with("av01") => "av1",
        _ if c.starts_with("vp09") || c.starts_with("vp9") => "vp9",
        _ if c.starts_with("avc1") || c.starts_with("h264") => "h264",
        _ if c.starts_with("hev1") || c.starts_with("hvc1") => "hevc",
        _ => return None,
    };
    let fast_enough = |slow_at: &AtomicU32| hw_forced() || stream.height < slow_at.load(Ordering::Relaxed);
    if force != Some("nvdec") && !VAAPI_BROKEN.load(Ordering::Relaxed) && fast_enough(&VAAPI_SLOW_AT)
        && let Some(node) = igpu_node()
    {
        return Some(Hw::Vaapi(node));
    }
    if force != Some("vaapi") && !igpu_only && !NVDEC_BROKEN.load(Ordering::Relaxed) && fast_enough(&NVDEC_SLOW_AT)
        && Path::new("/dev/nvidia0").exists()
    {
        return Some(Hw::Nvdec(match codec {
            "av1" => "av1_cuvid",
            "vp9" => "vp9_cuvid",
            "h264" => "h264_cuvid",
            _ => "hevc_cuvid",
        }));
    }
    None
}

/// `yt-gpu` failed: not tried again.
static LETTERS_BROKEN: AtomicBool = AtomicBool::new(false);
/// Its exit status when the stream, not the GPU, was the trouble.
const NO_STREAM: i32 = 4;

/// The program that decodes and draws on the integrated GPU (gpu/ in the
/// source), beside `yt` where it is installed. YT_GPU: 0 off, or its path.
fn letters_program() -> Option<&'static Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let path = match std::env::var_os("YT_GPU") {
            Some(v) if v == "0" => return None,
            Some(v) if !v.is_empty() => v.into(),
            _ => std::env::current_exe().ok()?.parent()?.join("yt-gpu"),
        };
        path.is_file().then_some(path)
    })
    .as_deref()
}

/// The picture decoded, scaled and drawn as letters by `yt-gpu`: 3 % of a
/// core where [`video_decoder`] and drawing here take 24 % (1840x1040, 60
/// fps), for the same picture. None when that is not to be had.
fn letters_decoder(stream: &Stream, at: f64, size: (u32, u32), letters: &Arc<Letters>) -> Option<VideoFeed> {
    if LETTERS_BROKEN.load(Ordering::Relaxed) || !size.1.is_multiple_of(2) || size.0 < 2 || size.1 < 2 {
        return None;
    }
    let url = stream.video.as_deref()?;
    let program = letters_program()?;
    let Some(Hw::Vaapi(node)) = hw_decoder(stream) else { return None };
    let r = &letters.recipe;
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let ink = hex(&r.ink);
    // as long as one argument may be (128 KiB): cells of some 4000 pixels
    if ink.len() > 130_000 {
        return None;
    }
    let more = if letters.samples { size.0 as usize * size.1 as usize } else { 0 };
    let new_buffer = if letters.apart { underlay::kitty::Buffer::create_apart } else { underlay::kitty::Buffer::create };
    let buffers = (0..LAYERS).map(|_| new_buffer(r.width, r.height, more)).collect::<std::io::Result<Vec<_>>>().ok()?;
    let rate = out_fps(stream);
    let start = if stream.live { 0.0 } else { at };
    let mut cmd = Command::new(program);
    cmd.arg(node).arg(url).arg(format!("{start:.3}")).arg(format!("{rate:.3}"));
    for n in [size.0, size.1, letters.at.0 as u32, letters.at.1 as u32, r.width, r.bands, r.cell.0, r.cell.1, letters.samples.into()] {
        cmd.arg(n.to_string());
    }
    // (all of one kind and size)
    for n in [buffers[0].stride(), buffers[0].origin(), buffers[0].area()] {
        cmd.arg(n.to_string());
    }
    cmd.arg(hex(&r.tone))
        .arg(ink)
        .arg(if stream.live { "1" } else { "0" })
        .arg(if ffmpeg_has_request_size() { "1" } else { "0" })
        .arg(stream.user_agent.as_deref().unwrap_or(""))
        .args(buffers.iter().map(|b| b.path()))
        // only the integrated GPU's driver: loading NVIDIA's wakes that card
        .env("VK_LOADER_DRIVERS_SELECT", "*intel*,*radeon*");
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let (mut out, free) = (child.stdout.take()?, child.stdin.take()?);
    let all = Arc::new(Layers { buffers, letters: Arc::clone(letters), size, free: Mutex::new(free) });
    let (tx, frames): (SyncSender<Frame>, _) = sync_channel(2);
    // (no picture bytes come from here: nothing to give back)
    let (pool, _) = channel::<Vec<u8>>();
    let (done, got, count) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
    let (done_writer, got_writer, count_writer) = (Arc::clone(&done), Arc::clone(&got), Arc::clone(&count));
    std::thread::spawn(move || {
        let mut msg = [0u8; 12];
        while out.read_exact(&mut msg).is_ok() {
            let which = u32::from_le_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
            let pts = f64::from_le_bytes([msg[4], msg[5], msg[6], msg[7], msg[8], msg[9], msg[10], msg[11]]);
            if which >= LAYERS {
                break;
            }
            got_writer.store(true, Ordering::Release);
            // as if every picture lasted one step: a video that holds some
            // longer is not a decoder that is too slow
            count_writer.fetch_max((((pts - start) * rate).round() as u64).saturating_add(1), Ordering::Relaxed);
            let layer = Some(Layer { all: Arc::clone(&all), which });
            if tx.send(Frame { pts, data: Vec::new(), size, layer }).is_err() {
                return;
            }
        }
        done_writer.store(true, Ordering::Release);
    });
    let hw = Some(Hw::Vaapi(node));
    Some(VideoFeed { child, frames, pool, pending: VecDeque::new(), done, got, count, window: None, hw, letters: true, started: Instant::now(), fps: rate })
}

fn video_decoder(stream: &Stream, at: f64, size: (u32, u32), letters: Option<&Arc<Letters>>) -> Option<VideoFeed> {
    if let Some(feed) = letters.and_then(|l| letters_decoder(stream, at, size, l)) {
        return Some(feed);
    }
    let url = stream.video.as_deref()?;
    let (w, h) = size;
    let big = u64::from(stream.width) * u64::from(stream.height) > 1920 * 1088;
    let hw = hw_decoder(stream);
    let mut cmd = Command::new("ffmpeg");
    match hw {
        Some(Hw::Vaapi(node)) => cmd.args(["-hwaccel", "vaapi", "-hwaccel_device", node, "-hwaccel_output_format", "vaapi"]),
        Some(Hw::Nvdec(decoder)) => cmd.args(["-c:v", decoder]),
        // each decoder thread keeps frames (~5 MB at 720p); one decodes 720p60
        // many times over, two 1080p60
        None => cmd.args(["-threads", if big { "0" } else if stream.height > 720 { "2" } else { "1" }]),
    };
    ffmpeg_input(&mut cmd, url, at, stream.live, stream.user_agent.as_deref());
    let rate = out_fps(stream);
    let fps = format!("{rate:.3}");
    // Scaling 4K/8K down is the slow step once decoding is fast: give it threads.
    // Output-side threads otherwise: without `-threads 1` ffmpeg starts ~30
    // threads and keeps 200 MB.
    // I420 out of a ≤1080p source is a cheap scale: one thread
    let scalers = if big && !matches!(hw, Some(Hw::Vaapi(_))) { "8" } else { "1" };
    // fewer frames first: on the GPU this drops them before they are copied back
    let limit = if rate < stream.fps { format!("fps={fps},") } else { String::new() };
    // Enlarging on the CPU: ffmpeg sends the video's own size and the reader
    // enlarges it (underlay::resize_yuv420): cheaper than ffmpeg's scaler,
    // and a quarter of the bytes through the pipe. YT_NATIVE=0: ffmpeg scales.
    let (sw, sh) = (stream.width, stream.height);
    let native = hw.is_none() && sw >= 2 && sh >= 2 && sw <= w && sh <= h && (sw, sh) != (w, h)
        && std::env::var("YT_NATIVE").as_deref() != Ok("0");
    let filter = limit + &match hw {
        // even sizes on the GPU: scale there to the even size above, download,
        // cut the odd column/row off on the CPU. I420 straight from the GPU's
        // scaler: NV12 needed a pass on the CPU to split its colour plane
        // (ffmpeg 17.7 -> 10.9 Mcycles a 1838x1036 frame; the same picture,
        // chroma within 3 levels); NV12 where the driver refuses I420.
        Some(Hw::Vaapi(_)) => {
            let f = if VAAPI_NO_I420.load(Ordering::Relaxed) { "nv12" } else { "yuv420p" };
            // read in place where the driver lets us: hwdownload copies every
            // picture twice first (ffmpeg took 30 % more, the same bytes)
            let get = if VAAPI_NO_MAP.load(Ordering::Relaxed) { "hwdownload" } else { "hwmap=mode=read+direct" };
            format!("scale_vaapi=w={}:h={}:format={f},{get},format={f},crop={w}:{h}:0:0:exact=1", w + w % 2, h + h % 2)
        }
        // YouTube tags its video BT.709: taking that as the input's matrix
        // leaves the decoder's bytes as they are (no colour conversion). The
        // size is still given, so frames are that size whatever the stream is.
        _ if native => format!("scale={sw}:{sh}:in_color_matrix=bt709:out_color_matrix=bt709:out_range=tv"),
        _ => format!("scale={w}:{h}:out_color_matrix=bt709:out_range=tv"),
    };
    cmd.args(["-an", "-sn", "-threads", "1", "-filter_threads", scalers, "-r", &fps, "-fps_mode", "cfr", "-vf", &filter, "-pix_fmt", "yuv420p", "-avioflags", "direct", "-f", "rawvideo", "-"]);
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    // a 64 KiB pipe means ~60 reads (and wakeups) per frame; 1 MiB is the
    // usual max (a whole 480p frame at the video's own size)
    let _ = rustix::pipe::fcntl_setpipe_size(&out, 1 << 20);
    let (tx, frames): (SyncSender<Frame>, _) = sync_channel(2);
    let (pool, pool_rx) = channel::<Vec<u8>>();
    let done = Arc::new(AtomicBool::new(false));
    let done_writer = Arc::clone(&done);
    let got = Arc::new(AtomicBool::new(false));
    let got_writer = Arc::clone(&got);
    let count = Arc::new(AtomicU64::new(0));
    let count_writer = Arc::clone(&count);
    let start = if stream.live { 0.0 } else { at };
    let step = 1.0 / rate;
    std::thread::spawn(move || {
        let size = i420_len(w, h);
        // the video's own size when enlarging here
        let mut small = if native { vec![0u8; i420_len(sw, sh)] } else { Vec::new() };
        for n in 0u64.. {
            let mut data = pool_rx.try_recv().unwrap_or_else(|_| vec![0u8; size]);
            // buffers from before a size change
            data.resize(size, 0);
            if native {
                if out.read_exact(&mut small).is_err() {
                    break;
                }
                underlay::resize_yuv420(&small, (sw, sh), (w, h), &mut data);
            } else if out.read_exact(&mut data).is_err() {
                break;
            }
            got_writer.store(true, Ordering::Release);
            count_writer.fetch_add(1, Ordering::Relaxed);
            if tx.send(Frame { pts: start + n as f64 * step, data, size: (w, h), layer: None }).is_err() {
                return;
            }
        }
        done_writer.store(true, Ordering::Release);
    });
    Some(VideoFeed { child, frames, pool, pending: VecDeque::new(), done, got, count, window: None, hw, letters: false, started: Instant::now(), fps: rate })
}

impl Drop for VideoFeed {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- playback

pub struct Playback {
    pub stream: Stream,
    shared: Arc<Shared>,
    prod: Arc<Mutex<HeapProd<f32>>>,
    _output: cpal::Stream,
    audio: Option<Child>,
    video: Option<VideoFeed>,
    want_video: bool,
    /// Size the decoder scales frames to.
    size: (u32, u32),
    /// How the GPU may draw them, where the terminal takes such pictures.
    letters: Option<Arc<Letters>>,
    last_restart: Instant,
    /// Since when the sound has had no data while playing, and how many
    /// restarts in a row that did not bring it back.
    starved_since: Option<Instant>,
    stalls: u32,
    /// Picture decoders in a row that ended without a picture.
    blank: u32,
    /// The pictures' clock: wall time steered toward the audio clock, which
    /// moves in steps of a whole audio period (85 ms).
    smooth: Option<(f64, Instant)>,
}

impl Playback {
    pub fn start(stream: Stream, at: f64, volume: f32, with_video: bool) -> Result<Playback, String> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or("no audio output device")?;
        let default = device.default_output_config().map_err(|e| format!("audio: {e}"))?;
        let format = default.sample_format();
        let buffer = buffer_size(default.buffer_size());
        let mut config: StreamConfig = default.into();
        config.buffer_size = buffer;
        let rate = config.sample_rate;
        let open = |config: StreamConfig| {
            let (prod, cons) = HeapRb::<f32>::new(rate as usize * 2 * 2).split();
            let shared = Arc::new(Shared {
                epoch: Instant::now(),
                rate,
                generation: AtomicU64::new(1),
                seen: AtomicU64::new(0),
                base: AtomicU64::new(at.to_bits()),
                paused: AtomicBool::new(false),
                frozen: AtomicU64::new(at.to_bits()),
                volume: AtomicU32::new(volume.to_bits()),
                ended: AtomicBool::new(false),
                silent_ends: AtomicU32::new(0),
                heard_any: AtomicBool::new(false),
                last_error: Mutex::new(String::new()),
                starved: AtomicBool::new(true),
                record: Mutex::new(Record { before: 0, real: 0, play_at: u64::MAX }),
            });
            open_output(cons, Arc::clone(&shared), device.clone(), config, format).map(|output| (output, prod, shared))
        };
        // some ALSA setups report one range and refuse a period outside
        // another: then the device's own period rather than no playback
        let (output, prod, shared) = match open(config) {
            Err(_) if config.buffer_size != cpal::BufferSize::Default => {
                config.buffer_size = cpal::BufferSize::Default;
                open(config)?
            }
            opened => opened?,
        };
        let prod = Arc::new(Mutex::new(prod));
        let audio = audio_decoder(&stream, at, Arc::clone(&shared), Arc::clone(&prod), 1);
        if audio.is_none() {
            return Err("could not start ffmpeg (is it installed?)".into());
        }
        let size = (stream.width, stream.height);
        let video = if with_video { video_decoder(&stream, at, size, None) } else { None };
        Ok(Playback {
            stream,
            shared,
            prod,
            _output: output,
            audio,
            video,
            want_video: with_video,
            size,
            letters: None,
            last_restart: Instant::now(),
            starved_since: None,
            stalls: 0,
            blank: 0,
            smooth: None,
        })
    }

    pub fn clock(&self) -> f64 {
        self.shared.clock()
    }

    /// Sound has come from this stream: its URLs work.
    /// What the sound decoder said last, if anything.
    pub fn last_error(&self) -> String {
        self.shared.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn heard(&self) -> bool {
        self.shared.heard_any.load(Ordering::Relaxed)
    }

    /// Sound has come, and a picture too where one is being decoded.
    pub fn healthy(&self) -> bool {
        self.heard() && self.video.as_ref().is_none_or(|v| v.got.load(Ordering::Acquire))
    }

    pub fn paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused() {
            return;
        }
        if paused {
            f64_store(&self.shared.frozen, self.clock());
            self.shared.paused.store(true, Ordering::Release);
        } else {
            self.shared.paused.store(false, Ordering::Release);
        }
    }

    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.to_bits(), Ordering::Relaxed);
    }

    /// Start both decoders over at `to` seconds.
    pub fn seek(&mut self, to: f64) {
        if self.stream.live {
            return;
        }
        let end = if self.stream.duration > 0.0 { (self.stream.duration - 1.0).max(0.0) } else { f64::MAX };
        let to = to.clamp(0.0, end);
        let generation = {
            let _guard = self.prod.lock().unwrap_or_else(|e| e.into_inner());
            f64_store(&self.shared.base, to);
            f64_store(&self.shared.frozen, to);
            self.shared.ended.store(false, Ordering::Release);
            self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1
        };
        if let Some(mut old) = self.audio.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        self.audio = audio_decoder(&self.stream, to, Arc::clone(&self.shared), Arc::clone(&self.prod), generation);
        self.video = None;
        if self.want_video {
            self.video = video_decoder(&self.stream, to, self.size, self.letters.as_ref());
        }
    }

    /// Decode pictures or not (off while the list is shown: sound only).
    pub fn set_video(&mut self, on: bool) {
        self.want_video = on;
        if !on {
            self.video = None;
        } else if self.video.is_none() {
            self.video = video_decoder(&self.stream, self.clock(), self.size, self.letters.as_ref());
        }
    }

    /// Decode at another size (restarts the picture decoder where the clock is).
    pub fn set_frame_size(&mut self, size: (u32, u32), letters: Option<Arc<Letters>>) {
        // exact, odd or not: the frame goes into underlay's samples as it is
        let size = (size.0.max(2), size.1.max(2));
        // where the letters go matters only to one that draws them
        let drawing = self.video.as_ref().is_some_and(|v| v.letters);
        let moved = letters != self.letters && (drawing || letters_program().is_some() && !LETTERS_BROKEN.load(Ordering::Relaxed));
        self.letters = letters;
        if size == self.size && !moved || self.stream.video.is_none() {
            return;
        }
        self.size = size;
        if self.video.is_some() {
            self.video = video_decoder(&self.stream, self.clock(), size, self.letters.as_ref());
        }
    }

    pub fn has_video(&self) -> bool {
        self.stream.video.is_some()
    }

    /// The newest frame that is due, and when the next one is.
    /// The clock to show pictures by: smooth, a frame never early or late
    /// because an audio period just ended. Follows the audio clock with a
    /// half-second time constant and jumps to it after seeks or stalls.
    pub fn video_clock(&mut self) -> f64 {
        let audio = self.clock();
        let now = Instant::now();
        let v = match self.smooth {
            Some((v, at)) if !self.paused() && !self.buffering() => {
                let dt = now.duration_since(at).as_secs_f64();
                let v = v + dt;
                let err = audio - v;
                if err.abs() > 0.15 { audio } else { v + err * (dt / 0.5).min(1.0) }
            }
            _ => audio,
        };
        self.smooth = Some((v, now));
        v
    }

    pub fn due_frame(&mut self) -> (Option<Frame>, Option<f64>) {
        let clock = self.video_clock();
        let Some(feed) = self.video.as_mut() else { return (None, None) };
        // every frame that is due, however many are waiting: when drawing
        // falls behind (a stall, 60 fps on a slow machine), looking at only
        // the first three let late frames queue up behind them, and the
        // picture stayed behind the sound
        let mut due: Option<Frame> = None;
        for _ in 0..240 {
            if feed.pending.is_empty() {
                match feed.frames.try_recv() {
                    Ok(f) => feed.pending.push_back(f),
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }
            if !feed.pending.front().is_some_and(|f| f.pts <= clock + 0.004) {
                break;
            }
            if let Some(old) = due.replace(feed.pending.pop_front().expect("front")) {
                let _ = feed.pool.send(old.data);
            }
        }
        while feed.pending.len() < 3 {
            match feed.frames.try_recv() {
                Ok(f) => feed.pending.push_back(f),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        (due, feed.pending.front().map(|f| f.pts))
    }

    /// When the next decoded frame is due, if one is waiting.
    pub fn next_frame_at(&mut self) -> Option<f64> {
        let feed = self.video.as_mut()?;
        if feed.pending.is_empty()
            && let Ok(f) = feed.frames.try_recv()
        {
            feed.pending.push_back(f);
        }
        feed.pending.front().map(|f| f.pts)
    }

    pub fn recycle(&self, data: Vec<u8>) {
        if let Some(feed) = &self.video {
            let _ = feed.pool.send(data);
        }
    }

    pub fn buffering(&self) -> bool {
        !self.paused() && self.shared.starved.load(Ordering::Relaxed) && !self.shared.ended.load(Ordering::Acquire)
    }

    /// Restart decoders that died early (dropped connections). True once the end is reached.
    pub fn tick(&mut self) -> Tick {
        let clock = self.clock();
        let near_end = self.stream.duration > 0.0 && clock > self.stream.duration - 2.0;
        let audio_done = self.shared.ended.load(Ordering::Acquire) && self.shared.starved.load(Ordering::Relaxed);
        if audio_done {
            // refused at the very start (YouTube answers a URL with 403 now
            // and then): new URLs at once; later, after two silent tries
            let never = !self.shared.heard_any.load(Ordering::Relaxed) && !self.stream.live;
            if self.shared.silent_ends.load(Ordering::Relaxed) >= 2 || never && self.shared.silent_ends.load(Ordering::Relaxed) >= 1 {
                return Tick::Refused;
            }
            if near_end || self.stream.live || self.stream.duration <= 0.0 {
                return Tick::Ended;
            }
            if self.last_restart.elapsed() > Duration::from_secs(3) {
                self.last_restart = Instant::now();
                self.seek(clock);
            }
            return Tick::Playing;
        }
        // a connection that stalls without failing leaves the sound waiting
        // ("…") for good: start it again at the same spot, and after two
        // restarts that bring nothing, ask for new URLs
        if self.buffering() {
            let since = *self.starved_since.get_or_insert_with(Instant::now);
            if since.elapsed() > STALL && self.last_restart.elapsed() > STALL {
                self.stalls += 1;
                self.starved_since = None;
                if self.stalls > 2 {
                    return Tick::Refused;
                }
                self.last_restart = Instant::now();
                self.seek(clock);
                return Tick::Playing;
            }
        } else if !self.shared.starved.load(Ordering::Relaxed) {
            self.starved_since = None;
            self.stalls = 0;
        }
        // a GPU decoder refused this stream (unsupported, no memory left, no
        // driver): the next one, or software
        if let Some(v) = &mut self.video
            && let Some(hw) = v.hw
            && !v.got.load(Ordering::Acquire)
            && (v.done.load(Ordering::Acquire) || v.started.elapsed() > Duration::from_secs(6))
            && !(v.letters && v.child.try_wait().is_ok_and(|s| s.and_then(|s| s.code()) == Some(NO_STREAM)))
        {
            match hw {
                _ if v.letters => LETTERS_BROKEN.store(true, Ordering::Relaxed),
                // read in place first; then copied; then as NV12; then no VA-API
                Hw::Vaapi(_) if !VAAPI_NO_MAP.swap(true, Ordering::Relaxed) => {}
                Hw::Vaapi(_) if !VAAPI_NO_I420.swap(true, Ordering::Relaxed) => {}
                Hw::Vaapi(_) => VAAPI_BROKEN.store(true, Ordering::Relaxed),
                Hw::Nvdec(_) => NVDEC_BROKEN.store(true, Ordering::Relaxed),
            }
            self.video = video_decoder(&self.stream, clock, self.size, self.letters.as_ref());
            return Tick::Playing;
        }
        // a GPU decoder that cannot keep the frame rate (pictures are taken
        // as they come, so a fast one delivers at the stream's rate): the
        // next one, or software, from this source height up
        let paused = self.paused();
        if let Some(v) = &mut self.video
            && let Some(hw) = v.hw
            && !hw_forced()
        {
            let n = v.count.load(Ordering::Relaxed);
            match v.window {
                _ if paused || n == 0 => v.window = None,
                None => v.window = Some((Instant::now(), n)),
                Some((t0, n0)) if t0.elapsed() >= Duration::from_secs(3) => {
                    let rate = (n - n0) as f64 / t0.elapsed().as_secs_f64();
                    v.window = Some((Instant::now(), n));
                    if rate < v.fps * 0.85 && v.letters {
                        LETTERS_BROKEN.store(true, Ordering::Relaxed);
                        self.video = video_decoder(&self.stream, clock, self.size, None);
                        return Tick::Playing;
                    }
                    if rate < v.fps * 0.85 {
                        let slow_at = match hw {
                            Hw::Vaapi(_) => &VAAPI_SLOW_AT,
                            Hw::Nvdec(_) => &NVDEC_SLOW_AT,
                        };
                        slow_at.fetch_min(self.stream.height, Ordering::Relaxed);
                        self.video = video_decoder(&self.stream, clock, self.size, self.letters.as_ref());
                        return Tick::Playing;
                    }
                }
                Some(_) => {}
            }
        }
        let video_dead = self
            .video
            .as_ref()
            .is_some_and(|v| v.done.load(Ordering::Acquire) && v.pending.is_empty());
        if video_dead && !near_end && !self.stream.live && self.last_restart.elapsed() > Duration::from_secs(3) {
            // its URL may be refused while the sound's still works: after
            // two that brought nothing, say so instead of trying for ever
            let got = self.video.as_ref().is_some_and(|v| v.got.load(Ordering::Acquire));
            self.blank = if got { 0 } else { self.blank + 1 };
            self.last_restart = Instant::now();
            if self.blank >= 2 {
                self.blank = 0;
                return Tick::NoPicture;
            }
            self.video = video_decoder(&self.stream, clock, self.size, self.letters.as_ref());
        }
        Tick::Playing
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // stop the reader of this generation
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(mut a) = self.audio.take() {
            let _ = a.kill();
            let _ = a.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line kept for each ffmpeg failure, fed in ffmpeg's order.
    fn kept(lines: &[&str]) -> String {
        let mut best = (0, String::new());
        for l in lines {
            let t = error_text(l);
            if !t.is_empty() && error_rank(&t) >= best.0 {
                best = (error_rank(&t), t);
            }
        }
        best.1
    }

    #[test]
    fn ffmpeg_reason_names_the_cause() {
        let tail = ["[in#0 @ 0x5] Error opening input: Input/output error", "Error opening input file https://rr1.googlevideo.com/videoplayback?ip=1.2.3.4.", "Error opening input files: Input/output error"];
        let with = |first: &str| kept(&[&[first][..], &tail[..]].concat());
        assert_eq!(with("[https @ 0x55d] HTTP error 403 Forbidden"), "HTTP error 403 Forbidden");
        assert!(server_refused(&with("[https @ 0x55d] HTTP error 403 Forbidden")));
        let dns = with("[tcp @ 0x56] Failed to resolve hostname rr1.googlevideo.com: Name or service not known");
        assert_eq!(dns, "Failed to resolve hostname rr1.googlevideo.com: Name or service not known");
        assert!(!server_refused(&dns));
        assert_eq!(with("[tls @ 0x55] An unexpected TLS packet was received."), "An unexpected TLS packet was received.");
        assert_eq!(kept(&["Error opening input files: Connection refused"]), "Error opening input files: Connection refused");
        // URLs never reach the log
        assert_eq!(kept(&tail[1..2]), "Error opening input file <url>");
    }

    /// Needs ffmpeg and an audio output; passes over a machine without one.
    #[test]
    fn a_picture_that_never_comes_is_reported() {
        let sound = std::env::temp_dir().join(format!("ytcli-test-{}.wav", std::process::id()));
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo", "-t", "60"])
            .arg(&sound)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            return;
        }
        let stream = Stream {
            video: Some("/nonexistent/picture".into()),
            audio: sound.display().to_string(),
            width: 64,
            height: 36,
            vcodec: String::new(),
            fps: 30.0,
            duration: 60.0,
            live: false,
            user_agent: None,
            title: String::new(),
            channel: String::new(),
        };
        let Ok(mut p) = Playback::start(stream, 0.0, 0.0, true) else {
            let _ = std::fs::remove_file(&sound);
            return;
        };
        let start = Instant::now();
        let mut said = Tick::Playing;
        while said == Tick::Playing && start.elapsed() < Duration::from_secs(12) {
            std::thread::sleep(Duration::from_millis(100));
            p.due_frame();
            said = p.tick();
        }
        let _ = std::fs::remove_file(&sound);
        assert_eq!(said, Tick::NoPicture);
        assert!(!p.healthy());
    }

    #[test]
    fn yt_dlp_versions_are_dates() {
        assert_eq!(days_from_version("2000.03.01"), Some(11_017));
        assert_eq!(days_from_version("2025.04.30"), Some(20_208));
        assert_eq!(days_from_version("2026.10.26.233547"), Some(20_752));
        assert_eq!(days_from_version("nightly"), None);
    }

    #[test]
    fn picks_separate_video_and_audio() {
        let v = serde_json::json!({
            "duration": 3948.0, "is_live": false,
            "requested_formats": [
                {"url": "https://v", "vcodec": "avc1.64001F", "acodec": "none", "width": 1281, "height": 720, "fps": 24, "http_headers": {"User-Agent": "UA"}},
                {"url": "https://a", "vcodec": "none", "acodec": "opus"}
            ]
        });
        let s = parse_stream(&v).unwrap();
        assert_eq!(s.video.as_deref(), Some("https://v"));
        assert_eq!(s.audio, "https://a");
        assert_eq!((s.width, s.height), (1280, 720));
        assert_eq!(s.fps, 24.0);
        assert_eq!(s.user_agent.as_deref(), Some("UA"));
        let combined = serde_json::json!({"url": "https://b", "vcodec": "avc1", "width": 640, "height": 360, "is_live": true});
        let s = parse_stream(&combined).unwrap();
        assert_eq!(s.audio, "https://b");
        assert_eq!(s.video.as_deref(), Some("https://b"));
        assert!(s.live);
    }

    #[test]
    fn clock_follows_played_frames_and_pauses() {
        let sh = Shared {
            epoch: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
            rate: 48_000,
            generation: AtomicU64::new(1),
            seen: AtomicU64::new(1),
            base: AtomicU64::new(10.0f64.to_bits()),
            paused: AtomicBool::new(false),
            frozen: AtomicU64::new(0),
            volume: AtomicU32::new(1.0f32.to_bits()),
            ended: AtomicBool::new(false),
            silent_ends: AtomicU32::new(0),
            heard_any: AtomicBool::new(false),
            last_error: Mutex::new(String::new()),
            starved: AtomicBool::new(false),
            record: Mutex::new(Record { before: 48_000, real: 4096, play_at: u64::MAX }),
        };
        // buffer not reached the speaker yet: 10 s base + 1 s played
        assert!((sh.clock() - 11.0).abs() < 1e-9);
        *sh.record.lock().unwrap() = Record { before: 48_000, real: 4800, play_at: 0 };
        // long past play_at: capped at the buffer's real frames (0.1 s)
        assert!((sh.clock() - 11.1).abs() < 1e-9);
        f64_store(&sh.frozen, 3.0);
        sh.paused.store(true, Ordering::Release);
        assert_eq!(sh.clock(), 3.0);
    }

    #[test]
    fn stream_expiry_is_the_earliest_url_expiry() {
        let mut s = Stream {
            video: None,
            audio: String::new(),
            width: 0,
            height: 0,
            vcodec: String::new(),
            fps: 30.0,
            duration: 0.0,
            live: false,
            user_agent: None,
            title: String::new(),
            channel: String::new(),
        };
        s.audio = "https://r1.googlevideo.com/videoplayback?expire=1800000000&ei=x".into();
        s.video = Some("https://r1.googlevideo.com/videoplayback?ei=y&expire=1700000000".into());
        assert_eq!(s.expires(), Some(1_700_000_000));
        s.video = Some("https://manifest.googlevideo.com/api/manifest/hls/expire/1750000000/ei/z".into());
        assert_eq!(s.expires(), Some(1_750_000_000));
        s.video = Some("https://example.com/no-expiry".into());
        assert_eq!(s.expires(), None);
    }

    /// What `yt-gpu` draws is what underlay draws from the same pictures.
    /// Needs an integrated GPU, ffmpeg and YT_GPU=<the built yt-gpu>:
    /// `YT_GPU=$PWD/gpu/yt-gpu cargo test --release -- --ignored letters`
    #[test]
    #[ignore = "needs an integrated GPU and yt-gpu"]
    fn letters_of_the_gpu_are_underlays() {
        let node = igpu_node().expect("an integrated GPU");
        let clip = std::env::temp_dir().join(format!("ytcli-letters-{}.mp4", std::process::id()));
        let ff = |args: &[&str]| Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).stderr(Stdio::inherit()).output().expect("ffmpeg");
        ff(&["-f", "lavfi", "-i", "testsrc2=s=1280x720:r=30:d=2,noise=alls=40:allf=t", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-g", "20", clip.to_str().unwrap()]);
        let stream = Stream {
            video: Some(clip.display().to_string()),
            audio: String::new(),
            width: 1280,
            height: 720,
            vcodec: "avc1".into(),
            fps: 30.0,
            duration: 2.0,
            live: false,
            user_agent: None,
            title: String::new(),
            channel: String::new(),
        };
        use underlay::Style::{EdgeMini, Mini, OverMini};
        // (style, cols, rows, cell, picture, at, start): every scale of a
        // 12 x 27 cell, and odd cells
        for (style, cols, rows, cell, size, at, start) in [
            (Mini, 920, 260, (2, 4), (1838, 1036), (1, 2), 0.0),
            (Mini, 400, 90, (2, 5), (639, 360), (80, 0), 0.0),
            (Mini, 400, 101, (2, 6), (797, 398), (1, 2), 1.0),
            (Mini, 613, 148, (3, 7), (1226, 592), (0, 0), 0.0),
            (Mini, 460, 115, (4, 9), (919, 458), (0, 2), 0.0),
            (Mini, 306, 74, (6, 14), (611, 290), (1, 4), 0.5),
            (Mini, 100, 40, (5, 4), (199, 158), (0, 0), 0.0),
            (Mini, 153, 38, (12, 27), (305, 150), (1, 2), 0.0),
            (OverMini, 153, 38, (12, 27), (305, 150), (0, 0), 0.0),
            (EdgeMini, 80, 24, (13, 29), (160, 90), (0, 2), 0.0),
        ] {
            let mut o = underlay::Options::new(cols, rows, cell);
            o.premultiplied = true;
            o.max_layer_pixels = 4_000_000;
            let recipe = underlay::yuv420_recipe(size, at, style, &o).expect("a recipe");
            let r = recipe.clone();
            // both kinds of memory
            let letters = Arc::new(Letters { recipe, at, samples: style != Mini, apart: cols % 4 != 0 || style != Mini });
            let mut feed = letters_decoder(&stream, start, size, &letters).expect("yt-gpu starts");
            let (w, h) = (size.0 + size.0 % 2, size.1);
            let vf = format!("scale_vaapi=w={w}:h={h}:format=nv12,hwdownload,format=nv12,format=yuv420p,crop={}:{h}:0:0:exact=1", size.0);
            let raw = ff(&["-hwaccel", "vaapi", "-hwaccel_device", node, "-hwaccel_output_format", "vaapi", "-ss", &start.to_string(), "-i", clip.to_str().unwrap(), "-vf", &vf, "-f", "rawvideo", "-"]).stdout;
            let len = i420_len(size.0, size.1);
            let mut n = 0;
            while let Ok(f) = feed.frames.recv_timeout(Duration::from_secs(5)) {
                assert!((f.pts - start - f64::from(n) / 30.0).abs() < 0.002, "picture {n} at {}", f.pts);
                let mut want = vec![0u8; (r.width * r.height * 4) as usize];
                let planes = &raw[n as usize * len..][..len];
                let layer = f.layer.as_ref().unwrap();
                if style == Mini {
                    assert!(underlay::render_yuv420_layer(planes, size, at, style, &o, &mut want));
                } else {
                    assert!(layer.picture().as_deref() == Some(planes), "the picture itself, {n} of {size:?}");
                    let samples = underlay::Samples::from_yuv420(planes, size.0, size.1, cols.into(), rows.into(), at.0, at.1);
                    let whole = underlay::render_samples_over(&samples, style, &o, &mut want);
                    let (mut a, mut b) = (Vec::new(), Vec::new());
                    whole.write_text(&mut a, 0, 0);
                    underlay::render_text(&samples, style).write_text(&mut b, 0, 0);
                    assert!(a == b);
                }
                assert!(layer.buffer().rows().eq(want.chunks(r.width as usize * 4)), "picture {n} of {size:?} in cells of {cell:?} differs");
                n += 1;
            }
            assert_eq!(n as usize, raw.len() / len, "{size:?}");
            assert!(n >= 30);
            let _ = feed.child.wait();
        }
        let _ = std::fs::remove_file(&clip);
    }
}
