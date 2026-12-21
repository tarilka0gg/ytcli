//! Stream URLs straight from YouTube's player API, without yt-dlp: one HTTP
//! request (two for the first video of a run). It asks as the visionOS
//! client, whose URLs need no JS deciphering and play at full speed, the
//! client yt-dlp itself uses without a JS runtime. Live streams, sign-in
//! and anything else this client is refused fall back to yt-dlp.

use crate::player::Stream;
use serde_json::{Value, json};
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://www.youtube.com";
const CLIENT_NAME: &str = "VISIONOS";
const CLIENT_ID: &str = "101";
const CLIENT_VERSION: &str = "1.02";
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const MAX_BODY: u64 = 8 << 20;
/// How long one visitor id is used before asking for a new one.
const VISITOR_LIFE: Duration = Duration::from_secs(6 * 3600);

/// The visitor id of this run: YouTube answers the player API only with one.
static VISITOR: Mutex<Option<(String, Instant)>> = Mutex::new(None);

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(15)))
        .user_agent(USER_AGENT)
        .http_status_as_error(false)
        .build()
        .new_agent()
}

fn read(mut response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, String> {
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    response.body_mut().as_reader().take(MAX_BODY).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if !(200..300).contains(&status) {
        return Err(format!("YouTube answered HTTP {status}"));
    }
    Ok(bytes)
}

/// A fresh visitor id from the service worker data (a small file, much
/// lighter than a watch page).
fn fetch_visitor(agent: &ureq::Agent) -> Result<String, String> {
    let bytes = read(agent.get(&format!("{ORIGIN}/sw.js_data")).call().map_err(|e| e.to_string())?)?;
    // the JSON comes after a `)]}'` line
    let start = bytes.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
    let v: Value = serde_json::from_slice(&bytes[start..]).map_err(|_| "unreadable visitor data")?;
    v[0][2][0][0][13].as_str().filter(|s| !s.is_empty()).map(String::from).ok_or_else(|| "no visitor id".into())
}

/// Drop the visitor id: YouTube refused a stream it got URLs for.
pub fn forget_visitor() {
    *VISITOR.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn visitor(agent: &ureq::Agent, fresh: bool) -> Result<String, String> {
    let mut slot = VISITOR.lock().unwrap_or_else(|e| e.into_inner());
    if !fresh
        && let Some((id, at)) = slot.as_ref()
        && at.elapsed() < VISITOR_LIFE
    {
        return Ok(id.clone());
    }
    let id = fetch_visitor(agent)?;
    *slot = Some((id.clone(), Instant::now()));
    Ok(id)
}

fn player(agent: &ureq::Agent, id: &str, visitor: &str) -> Result<Value, String> {
    let body = json!({
        "context": { "client": {
            "clientName": CLIENT_NAME, "clientVersion": CLIENT_VERSION,
            "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
            "userAgent": USER_AGENT, "osName": "visionOS", "osVersion": "26.5.23O471",
            "hl": "en", "visitorData": visitor,
        }},
        "videoId": id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    });
    let response = agent
        .post(&format!("{ORIGIN}/youtubei/v1/player?prettyPrint=false"))
        .header("Content-Type", "application/json")
        .header("Origin", ORIGIN)
        .header("X-YouTube-Client-Name", CLIENT_ID)
        .header("X-YouTube-Client-Version", CLIENT_VERSION)
        .header("X-Goog-Visitor-Id", visitor)
        .send(body.to_string())
        .map_err(|_| "YouTube is unreachable".to_string())?;
    serde_json::from_slice(&read(response)?).map_err(|_| "YouTube sent something unreadable".into())
}

/// Stream URLs of video `id`, no taller than `quality`: what
/// [`crate::player::resolve`] picks, without yt-dlp.
pub fn resolve(id: &str, quality: u32) -> Result<Stream, String> {
    let agent = agent();
    for fresh in [false, true] {
        let v = player(&agent, id, &visitor(&agent, fresh)?)?;
        // an old or refused visitor id: once more with a new one
        if v["playabilityStatus"]["status"] == "LOGIN_REQUIRED" && !fresh {
            continue;
        }
        return parse(&v, quality);
    }
    Err("YouTube wants a sign-in".into())
}

/// One format of the answer, as far as choosing goes.
#[derive(Debug)]
struct Format<'a> {
    url: &'a str,
    codecs: &'a str,
    video: bool,
    height: u32,
    width: u32,
    fps: f64,
    bitrate: f64,
    opus: bool,
}

fn format(f: &Value) -> Option<Format<'_>> {
    // ciphered (needs the JS player) or volume-normalised (refused) copies
    let url = f["url"].as_str()?;
    if f["isDrc"].as_bool() == Some(true) || f["drmFamilies"].is_array() {
        return None;
    }
    // the dubbed tracks of a video: only its original sound
    if f["audioTrack"].is_object() && f["audioTrack"]["audioIsDefault"].as_bool() == Some(false) {
        return None;
    }
    let mime = f["mimeType"].as_str()?;
    let codecs = mime.split("codecs=\"").nth(1).and_then(|c| c.split('"').next()).unwrap_or_default();
    let num = |k: &str| f[k].as_f64().unwrap_or(0.0);
    Some(Format {
        url,
        codecs,
        video: mime.starts_with("video/"),
        height: num("height") as u32,
        width: num("width") as u32,
        fps: num("fps"),
        bitrate: num("bitrate"),
        opus: codecs.starts_with("opus"),
    })
}

/// yt-dlp's preference among pictures of one size: AV1, then VP9, then H.264.
fn codec_rank(codecs: &str) -> u8 {
    match codecs.get(..4) {
        Some("av01") => 3,
        Some("vp09") | Some("vp9") => 2,
        Some("avc1") => 1,
        _ => 0,
    }
}

fn best<'a, 'b>(formats: impl Iterator<Item = &'b Format<'a>>) -> Option<&'b Format<'a>>
where
    'a: 'b,
{
    formats.max_by(|a, b| {
        (a.height, a.fps, codec_rank(a.codecs), a.bitrate)
            .partial_cmp(&(b.height, b.fps, codec_rank(b.codecs), b.bitrate))
            .unwrap_or(std::cmp::Ordering::Equal)
    })
}

/// The picture [`crate::player::resolve`]'s format string picks: above 1080p
/// the tallest up to `quality`; else H.264 first (cheapest to decode), then
/// any codec, no taller than `quality`; then anything.
fn pick_video<'a, 'b>(videos: &'b [Format<'a>], quality: u32) -> Option<&'b Format<'a>> {
    let q = quality;
    if q > 1080
        && let Some(f) = best(videos.iter().filter(|f| f.height <= q && f.height > 1080))
    {
        return Some(f);
    }
    let q = q.min(1080);
    best(videos.iter().filter(|f| f.height <= q && f.codecs.starts_with("avc1")))
        .or_else(|| best(videos.iter().filter(|f| f.height <= q)))
        .or_else(|| best(videos.iter()))
}

fn parse(v: &Value, quality: u32) -> Result<Stream, String> {
    let status = &v["playabilityStatus"];
    if status["status"] != "OK" {
        return Err(status["reason"].as_str().unwrap_or("YouTube refused the video").to_string());
    }
    let details = &v["videoDetails"];
    if details["isLive"].as_bool() == Some(true) || details["isLiveContent"].as_bool() == Some(true) && details["lengthSeconds"] == "0" {
        return Err("live: left to yt-dlp".into());
    }
    let data = &v["streamingData"];
    let all: Vec<Format> = data["adaptiveFormats"].as_array().into_iter().flatten().filter_map(format).collect();
    let (videos, audios): (Vec<Format>, Vec<Format>) = all.into_iter().partition(|f| f.video);
    let audio = audios
        .iter()
        .filter(|f| f.opus)
        .max_by(|a, b| a.bitrate.total_cmp(&b.bitrate))
        .or_else(|| audios.iter().max_by(|a, b| a.bitrate.total_cmp(&b.bitrate)));
    let video = pick_video(&videos, quality);
    let mut stream = Stream {
        video: None,
        audio: String::new(),
        width: 0,
        height: 0,
        vcodec: String::new(),
        fps: 30.0,
        duration: details["lengthSeconds"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0),
        live: false,
        user_agent: Some(USER_AGENT.to_string()),
        title: crate::yt::plain(details["title"].as_str().unwrap_or_default()),
        channel: crate::yt::plain(details["author"].as_str().unwrap_or_default()),
    };
    if let Some(f) = video {
        stream.video = Some(f.url.to_string());
        (stream.width, stream.height) = (f.width, f.height);
        stream.vcodec = f.codecs.to_string();
        if f.fps > 1.0 {
            stream.fps = f.fps;
        }
    }
    match (audio, video) {
        (Some(a), _) => stream.audio = a.url.to_string(),
        // no separate sound: a muxed format, both from one URL
        (None, _) => {
            let muxed: Vec<Format> = data["formats"].as_array().into_iter().flatten().filter_map(format).collect();
            let f = best(muxed.iter()).ok_or("YouTube gave no stream")?;
            stream.audio = f.url.to_string();
            if video.is_none() {
                stream.video = Some(f.url.to_string());
                (stream.width, stream.height) = (f.width, f.height);
                stream.vcodec = f.codecs.split(',').next().unwrap_or_default().trim().to_string();
            }
        }
    }
    if stream.video.is_some() && (stream.width < 2 || stream.height < 2) {
        (stream.width, stream.height) = (1280, 720);
    }
    stream.width &= !1;
    stream.height &= !1;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer() -> Value {
        let f = |itag: u32, mime: &str, h: u32, fps: u32, br: u32| {
            json!({ "itag": itag, "url": format!("https://v/{itag}?expire=1"), "mimeType": mime,
                    "width": h * 16 / 9, "height": h, "fps": fps, "bitrate": br })
        };
        json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": { "title": "T", "author": "C", "lengthSeconds": "212", "isLiveContent": false },
            "streamingData": { "adaptiveFormats": [
                f(315, "video/webm; codecs=\"vp9\"", 2160, 60, 20_000_000),
                f(308, "video/webm; codecs=\"vp9\"", 1440, 60, 9_000_000),
                f(399, "video/mp4; codecs=\"av01.0.08M.08\"", 1080, 60, 3_000_000),
                f(299, "video/mp4; codecs=\"avc1.64002a\"", 1080, 60, 5_000_000),
                f(298, "video/mp4; codecs=\"avc1.4D4020\"", 720, 60, 3_000_000),
                f(302, "video/webm; codecs=\"vp9\"", 720, 60, 2_500_000),
                f(136, "video/mp4; codecs=\"avc1.4d401f\"", 720, 30, 1_500_000),
                { "itag": 140, "url": "https://v/140", "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "bitrate": 130_000 },
                { "itag": 251, "url": "https://v/251drc", "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 160_000, "isDrc": true },
                { "itag": 251, "url": "https://v/251?expire=2", "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 150_000 },
                { "itag": 250, "signatureCipher": "s=x", "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 70_000 },
            ]}
        })
    }

    #[test]
    fn picks_like_the_yt_dlp_format_string() {
        let s = parse(&answer(), 720).unwrap();
        assert_eq!(s.video.as_deref(), Some("https://v/298?expire=1"), "H.264, 60 fps first");
        assert_eq!(s.audio, "https://v/251?expire=2", "opus, not the volume-normalised copy");
        assert_eq!((s.width, s.height, s.fps), (1280, 720, 60.0));
        assert_eq!(s.vcodec, "avc1.4D4020");
        assert_eq!((s.title.as_str(), s.channel.as_str(), s.duration), ("T", "C", 212.0));
        assert_eq!(s.expires(), Some(1));
        assert_eq!(parse(&answer(), 1080).unwrap().video.as_deref(), Some("https://v/299?expire=1"));
        assert_eq!(parse(&answer(), 2160).unwrap().video.as_deref(), Some("https://v/315?expire=1"));
        assert_eq!(parse(&answer(), 1440).unwrap().video.as_deref(), Some("https://v/308?expire=1"));
        // nothing that small: the smallest rule falls to the best of all
        assert!(parse(&answer(), 144).unwrap().video.is_some());
    }

    #[test]
    fn refusals_and_live_go_to_yt_dlp() {
        let mut v = answer();
        v["playabilityStatus"] = json!({ "status": "LOGIN_REQUIRED", "reason": "Sign in" });
        assert_eq!(parse(&v, 720).unwrap_err(), "Sign in");
        let mut v = answer();
        v["videoDetails"]["isLive"] = json!(true);
        assert!(parse(&v, 720).is_err());
    }
}
