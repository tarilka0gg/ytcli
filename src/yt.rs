//! YouTube lists through InnerTube, the JSON API the website itself uses.

use crate::cookies::Jar;
use serde_json::{Value, json};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://www.youtube.com";
const CLIENT_VERSION: &str = "2.20251201.00.00";
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0";
const MAX_BODY: u64 = 16 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Feed {
    Home,
    Subscriptions,
    Search(String),
    History,
    Later,
    /// A channel's Videos tab: its id and name.
    Channel(String, String),
}

impl Feed {
    fn endpoint(&self) -> &'static str {
        match self {
            Feed::Search(_) => "search",
            _ => "browse",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel: String,
    /// "12:34", "LIVE" or empty.
    pub duration: String,
    /// Views, age and the like, as YouTube words them.
    pub info: String,
}

impl Video {
    pub fn url(&self) -> String {
        format!("https://www.youtube.com/watch?v={}", self.id)
    }
}

#[derive(Default, Debug)]
pub struct Page {
    pub videos: Vec<Video>,
    pub next: Option<String>,
    pub logged_in: bool,
}

/// Reads the login again, as at start.
type Reload = dyn Fn() -> Option<Jar> + Send + Sync;

#[derive(Clone)]
pub struct Client {
    agent: ureq::Agent,
    /// Shared by the clones: a login read again serves every thread.
    jar: Arc<Mutex<Login>>,
    reload: Arc<Reload>,
    /// The last list was answered as to somebody signed out.
    refused: Arc<AtomicBool>,
    origin: String,
    /// Which Google account of the browser login (X-Goog-AuthUser).
    account: u32,
}

#[derive(Default)]
struct Login {
    jar: Option<Arc<Jar>>,
    read_at: Option<Instant>,
}

/// The login is not read again more often than this.
const REREAD_AFTER: Duration = Duration::from_secs(10);

/// What to say when YouTube takes the login from `source` for nobody's, and
/// what helps.
pub fn refused_text(source: &str) -> String {
    if source.ends_with("cookies.txt") {
        format!("YouTube did not accept the login in {source} (exported cookies expire). Export it again, or delete the file to use the browser's login; then press r")
    } else {
        format!("YouTube did not accept the login from {source}. Sign in to youtube.com in that browser again, then press r")
    }
}

impl Client {
    pub fn new(jar: Option<Jar>, reload: impl Fn() -> Option<Jar> + Send + Sync + 'static) -> Client {
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(30)))
            .user_agent(USER_AGENT)
            .build()
            .new_agent();
        Client {
            agent,
            jar: Arc::new(Mutex::new(Login { jar: jar.map(Arc::new), read_at: None })),
            reload: Arc::new(reload),
            refused: Arc::default(),
            origin: ORIGIN.to_string(),
            account: 0,
        }
    }

    /// Whether the last list was answered as to somebody signed out.
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }

    fn login(&self) -> std::sync::MutexGuard<'_, Login> {
        self.jar.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Read the login again (a browser renews its cookies while we run, and
    /// somebody may have signed in meanwhile). True when it changed.
    pub fn reread(&self) -> bool {
        let mut login = self.login();
        if login.read_at.is_some_and(|t| t.elapsed() < REREAD_AFTER) {
            return false;
        }
        login.read_at = Some(Instant::now());
        let Some(new) = (self.reload)() else { return false };
        if login.jar.as_ref().is_some_and(|old| old.header() == new.header()) {
            return false;
        }
        login.jar = Some(Arc::new(new));
        true
    }

    pub fn set_account(&mut self, slot: u32) {
        self.account = slot;
    }

    pub fn account(&self) -> u32 {
        self.account
    }

    /// The Google accounts of the browser login: (slot, name, channel line).
    /// Slots that answer nothing are skipped.
    pub fn accounts(&self) -> Result<Vec<Account>, String> {
        let slots: Vec<_> = (0..6u32)
            .map(|slot| {
                let mut c = self.clone();
                c.account = slot;
                std::thread::spawn(move || {
                    let v = c.send("account/accounts_list", &json!({}))?.1?;
                    let mut found = None;
                    find_account(&v, &mut found);
                    Ok::<_, String>(found.map(|(name, line)| Account { slot, name, line }))
                })
            })
            .collect();
        let answers: Vec<_> = slots.into_iter().filter_map(|h| h.join().ok()).collect();
        let failed = answers.iter().find_map(|a| a.as_ref().err().cloned());
        let found: Vec<Account> = answers.into_iter().filter_map(|a| a.ok().flatten()).collect();
        // no answer at all is the network's doing, not the login's
        match failed {
            Some(e) if found.is_empty() => Err(e),
            _ => Ok(found),
        }
    }

    pub fn jar(&self) -> Option<Arc<Jar>> {
        self.login().jar.clone()
    }

    fn auth(&self) -> Option<(String, String)> {
        let jar = self.jar()?;
        let sapisid = jar.get("SAPISID").or(jar.get("__Secure-3PAPISID"))?;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let hash = sha1_smol::Sha1::from(format!("{ts} {sapisid} {ORIGIN}")).digest().to_string();
        Some((format!("SAPISIDHASH {ts}_{hash}"), jar.header()))
    }

    /// [`Client::send`] for a list: a signed-out answer to a login is asked
    /// once more with the login read again.
    fn post(&self, endpoint: &str, body: Value) -> Result<Value, String> {
        let signed = self.jar().is_some();
        let refused = |status: u16, v: &Result<Value, String>| {
            status == 401 || v.as_ref().is_ok_and(|v| logged_in_said(v) == Some(false))
        };
        let (mut status, mut value) = self.send(endpoint, &body)?;
        if signed && refused(status, &value) && self.reread() {
            (status, value) = self.send(endpoint, &body)?;
        }
        if signed {
            self.refused.store(refused(status, &value), Ordering::Relaxed);
            if status == 401 {
                return Err(refused_text(&self.jar().map_or_else(String::new, |j| j.source.clone())));
            }
        }
        value
    }

    /// The HTTP status and what came with it; Err when nothing came.
    fn send(&self, endpoint: &str, body: &Value) -> Result<(u16, Result<Value, String>), String> {
        let mut body = body.clone();
        body["context"] = json!({
            "client": { "clientName": "WEB", "clientVersion": CLIENT_VERSION, "hl": "en" }
        });
        let url = format!("{}/youtubei/v1/{endpoint}?prettyPrint=false", self.origin);
        let mut req = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Origin", ORIGIN)
            .header("X-Youtube-Client-Name", "1")
            .header("X-Youtube-Client-Version", CLIENT_VERSION);
        if let Some((auth, cookie)) = self.auth() {
            req = req
                .header("Authorization", &auth)
                .header("Cookie", &cookie)
                .header("X-Goog-AuthUser", &self.account.to_string());
        }
        let mut response = req
            .config()
            .http_status_as_error(false)
            .build()
            .send(body.to_string())
            .map_err(|_| "YouTube is unreachable. Check your internet".to_string())?;
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_BODY)
            .read_to_end(&mut bytes)
            .map_err(|_| "Could not read the YouTube response".to_string())?;
        if !(200..300).contains(&status) {
            return Ok((status, Err(format!("YouTube answered HTTP {status}"))));
        }
        Ok((status, serde_json::from_slice(&bytes).map_err(|_| "YouTube sent something unreadable".into())))
    }

    /// One page of `feed`; pass the previous page's `next` to continue.
    pub fn page(&self, feed: &Feed, next: Option<&str>) -> Result<Page, String> {
        let body = match (next, feed) {
            (Some(token), _) => json!({ "continuation": token }),
            (None, Feed::Search(q)) => json!({ "query": q }),
            (None, Feed::Home) => json!({ "browseId": "FEwhat_to_watch" }),
            (None, Feed::Subscriptions) => json!({ "browseId": "FEsubscriptions" }),
            (None, Feed::History) => json!({ "browseId": "FEhistory" }),
            (None, Feed::Later) => json!({ "browseId": "VLWL" }),
            (None, Feed::Channel(id, _)) => json!({ "browseId": id, "params": CHANNEL_VIDEOS }),
        };
        let value = self.post(feed.endpoint(), body)?;
        let mut page = parse_page(&value);
        if let Feed::Channel(_, name) = feed {
            for v in page.videos.iter_mut().filter(|v| v.channel.is_empty()) {
                v.channel = name.clone();
            }
        }
        Ok(page)
    }

    /// The channels the account subscribes to, as YouTube orders them.
    pub fn channels(&self) -> Result<Vec<Channel>, String> {
        let mut list = Vec::new();
        let mut body = json!({ "browseId": "FEchannels" });
        // a page holds a few dozen; a hundred pages is far past any account
        for _ in 0..100 {
            let value = self.post("browse", body)?;
            // signed out, this page is empty: not "no subscriptions"
            if self.refused() {
                return Err(refused_text(&self.jar().map_or_else(String::new, |j| j.source.clone())));
            }
            let mut next = None;
            collect_channels(&value, &mut list, &mut next);
            match next {
                Some(token) => body = json!({ "continuation": token }),
                None => break,
            }
        }
        let mut seen = std::collections::HashSet::new();
        list.retain(|c: &Channel| seen.insert(c.id.clone()));
        Ok(list)
    }

    /// Picture bytes (thumbnails).
    pub fn get_bytes(&self, url: &str) -> Result<Vec<u8>, String> {
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|e| format!("thumbnail: {e}"))?;
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(4 << 20)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("thumbnail: {e}"))?;
        Ok(bytes)
    }
}

/// The Videos tab of a channel page (browse `params`).
const CHANNEL_VIDEOS: &str = "EgZ2aWRlb3PyBgQKAjoA";

/// A subscribed channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    pub id: String,
    pub name: String,
    /// "@handle · 1.2M subscribers", as far as YouTube says.
    pub info: String,
}

/// The channelRenderer items of a channels page, and its continuation.
fn collect_channels(v: &Value, out: &mut Vec<Channel>, next: &mut Option<String>) {
    match v {
        Value::Object(map) => {
            if let Some(r) = map.get("channelRenderer") {
                if let Some(id) = r["channelId"].as_str() {
                    let info = [text(&r["subscriberCountText"]), text(&r["videoCountText"])]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    out.push(Channel { id: id.to_string(), name: text(&r["title"]), info });
                }
                return;
            }
            if let Some(c) = map.get("continuationItemRenderer") {
                if let Some(t) = c["continuationEndpoint"]["continuationCommand"]["token"].as_str() {
                    *next = Some(t.to_string());
                }
                return;
            }
            map.values().for_each(|c| collect_channels(c, out, next));
        }
        Value::Array(items) => items.iter().for_each(|c| collect_channels(c, out, next)),
        _ => {}
    }
}

#[derive(Clone, Debug)]
pub struct Account {
    pub slot: u32,
    pub name: String,
    /// Handle and subscribers, or "No channel".
    pub line: String,
}

/// The selected account item of an accounts_list answer.
fn find_account(v: &Value, out: &mut Option<(String, String)>) {
    if out.is_some() {
        return;
    }
    match v {
        Value::Object(map) => {
            if let Some(a) = map.get("accountItem")
                && a["isSelected"].as_bool() == Some(true)
            {
                let name = text(&a["accountName"]);
                let line = [text(&a["channelHandle"]), text(&a["accountByline"])]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                *out = Some((name, line));
                return;
            }
            map.values().for_each(|c| find_account(c, out));
        }
        Value::Array(items) => items.iter().for_each(|c| find_account(c, out)),
        _ => {}
    }
}

pub fn parse_page(value: &Value) -> Page {
    let mut page = Page {
        logged_in: logged_in(value),
        ..Page::default()
    };
    collect(value, &mut page);
    let mut seen = std::collections::HashSet::new();
    page.videos.retain(|v| seen.insert(v.id.clone()));
    page
}

fn logged_in(value: &Value) -> bool {
    logged_in_said(value) == Some(true)
}

/// What the answer says about being signed in, when it says anything.
fn logged_in_said(value: &Value) -> Option<bool> {
    value["responseContext"]["serviceTrackingParams"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["params"].as_array().into_iter().flatten())
        .find(|p| p["key"] == "logged_in")
        .map(|p| p["value"] == "1")
}

/// Text from `{simpleText}`, `{runs: [{text}]}` or `{content}`.
fn text(v: &Value) -> String {
    if let Some(s) = v["simpleText"].as_str().or(v["content"].as_str()) {
        return plain(s);
    }
    v["runs"]
        .as_array()
        .map(|runs| plain(&runs.iter().filter_map(|r| r["text"].as_str()).collect::<String>()))
        .unwrap_or_default()
}

/// Text from YouTube as it may go to the terminal: no control characters
/// (an escape would be obeyed, a newline or a tab would break the layout).
pub fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn collect(v: &Value, page: &mut Page) {
    match v {
        Value::Object(map) => {
            if let Some(l) = map.get("lockupViewModel") {
                page.videos.extend(lockup(l));
                return;
            }
            if let Some(r) = map.get("videoRenderer") {
                page.videos.extend(video_renderer(r));
                return;
            }
            if let Some(r) = map.get("playlistVideoRenderer") {
                page.videos.extend(video_renderer(r));
                return;
            }
            if let Some(c) = map.get("continuationItemRenderer") {
                let token = c["continuationEndpoint"]["continuationCommand"]["token"]
                    .as_str()
                    .or(c["button"]["buttonRenderer"]["command"]["continuationCommand"]["token"]
                        .as_str());
                if let Some(t) = token {
                    page.next = Some(t.to_string());
                }
                return;
            }
            // the newer form (playlists such as Watch later): without it the
            // list ends after its first 100 videos. The first one is the
            // list's own; a later one brings further sections
            if let Some(c) = map.get("continuationItemViewModel") {
                if page.next.is_none() {
                    page.next = c["continuationCommand"]["innertubeCommand"]["continuationCommand"]["token"].as_str().map(String::from);
                }
                return;
            }
            for (key, child) in map {
                // shorts are vertical clips; side panels repeat items
                if key == "shortsLockupViewModel" || key == "reelShelfRenderer" {
                    continue;
                }
                collect(child, page);
            }
        }
        Value::Array(items) => items.iter().for_each(|c| collect(c, page)),
        _ => {}
    }
}

fn lockup(l: &Value) -> Option<Video> {
    if l["contentType"].as_str() != Some("LOCKUP_CONTENT_TYPE_VIDEO") {
        return None;
    }
    let id = l["contentId"].as_str()?.to_string();
    let meta = &l["metadata"]["lockupMetadataViewModel"];
    let title = text(&meta["title"]);
    let rows = meta["metadata"]["contentMetadataViewModel"]["metadataRows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let parts = |row: &Value| -> Vec<String> {
        row["metadataParts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| text(&p["text"]))
            .filter(|s| !s.is_empty())
            .collect()
    };
    // one row (views, age) on a channel's own page; else the channel first
    let named = rows.len() > 1;
    let channel = if named { rows.first().and_then(|r| parts(r).into_iter().next()).unwrap_or_default() } else { String::new() };
    let info = rows
        .iter()
        .skip(usize::from(named))
        .flat_map(parts)
        .collect::<Vec<_>>()
        .join(" · ");
    let mut duration = String::new();
    find_badge(&l["contentImage"], &mut duration);
    Some(Video {
        id,
        title,
        channel,
        duration,
        info,
    })
}

fn find_badge(v: &Value, out: &mut String) {
    if !out.is_empty() {
        return;
    }
    match v {
        Value::Object(map) => {
            if let Some(b) = map.get("thumbnailBadgeViewModel")
                && let Some(t) = b["text"].as_str()
            {
                *out = t.to_string();
                return;
            }
            map.values().for_each(|c| find_badge(c, out));
        }
        Value::Array(items) => items.iter().for_each(|c| find_badge(c, out)),
        _ => {}
    }
}

fn video_renderer(r: &Value) -> Option<Video> {
    let id = r["videoId"].as_str()?.to_string();
    let channel = [&r["ownerText"], &r["longBylineText"], &r["shortBylineText"]]
        .into_iter()
        .map(text)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let mut duration = text(&r["lengthText"]);
    if duration.is_empty() {
        find_badge(&r["thumbnailOverlays"], &mut duration);
        if duration.is_empty()
            && r["badges"].to_string().contains("LIVE")
        {
            duration = "LIVE".into();
        }
    }
    let info = [
        text(&r["shortViewCountText"]),
        text(&r["publishedTimeText"]),
        text(&r["videoInfo"]),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    Some(Video {
        id,
        title: text(&r["title"]),
        channel,
        duration,
        info,
    })
}

/// The video id in a YouTube link (or a bare id).
pub fn video_id(arg: &str) -> Option<String> {
    let ok = |s: &str| s.len() == 11 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok(arg) {
        return Some(arg.to_string());
    }
    let rest = arg
        .split_once("v=")
        .map(|(_, r)| r)
        .or_else(|| arg.split_once("youtu.be/").map(|(_, r)| r))
        .or_else(|| arg.split_once("/shorts/").map(|(_, r)| r))
        .or_else(|| arg.split_once("/live/").map(|(_, r)| r))?;
    let id: String = rest.chars().take(11).collect();
    ok(&id).then_some(id)
}

/// Where a link says to start, in seconds (`t=90`, `t=1m30s`, `start=90`);
/// 0 when it does not.
pub fn start_time(link: &str) -> f64 {
    let Some((_, query)) = link.split_once(['?', '#']) else { return 0.0 };
    let Some(value) = query.split(['&', '#', '?']).find_map(|kv| kv.strip_prefix("t=").or_else(|| kv.strip_prefix("start="))) else { return 0.0 };
    let (mut total, mut number) = (0.0, None::<f64>);
    for c in value.chars() {
        if let Some(d) = c.to_digit(10) {
            number = Some(number.unwrap_or(0.0) * 10.0 + f64::from(d));
            continue;
        }
        let unit = match c {
            'h' => 3600.0,
            'm' => 60.0,
            's' => 1.0,
            _ => return 0.0,
        };
        let Some(n) = number.take() else { return 0.0 };
        total += n * unit;
    }
    total + number.unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lockups_renderers_and_continuation() {
        let v = json!({
            "responseContext": {"serviceTrackingParams": [{"service": "GFEEDBACK", "params": [{"key": "logged_in", "value": "1"}]}]},
            "contents": [
                {"richItemRenderer": {"content": {"lockupViewModel": {
                    "contentId": "w_CN3A8yJNE", "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                    "contentImage": {"thumbnailViewModel": {"overlays": [{"thumbnailBottomOverlayViewModel": {"badges": [{"thumbnailBadgeViewModel": {"text": "30:45"}}]}}]}},
                    "metadata": {"lockupMetadataViewModel": {"title": {"content": "A title"},
                        "metadata": {"contentMetadataViewModel": {"metadataRows": [
                            {"metadataParts": [{"text": {"content": "Channel"}}]},
                            {"metadataParts": [{"text": {"content": "951K views"}}, {"text": {"content": "15 hours ago"}}]}]}}}}}}}},
                {"lockupViewModel": {"contentId": "PLx", "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST"}},
                {"videoRenderer": {"videoId": "inmtIsvuLQ0", "title": {"runs": [{"text": "lofi"}]},
                    "ownerText": {"runs": [{"text": "Lofi Girl"}]}, "lengthText": {"simpleText": "1:05:48"},
                    "viewCountText": {"simpleText": "104,302 views"}, "shortViewCountText": {"simpleText": "104K views"},
                    "publishedTimeText": {"simpleText": "16 hours ago"}}},
                {"shortsLockupViewModel": {"videoRenderer": {"videoId": "shortshort1"}}},
                {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "TOKEN"}}}}
            ]
        });
        let page = parse_page(&v);
        assert!(page.logged_in);
        assert_eq!(page.next.as_deref(), Some("TOKEN"));
        assert_eq!(page.videos.len(), 2);
        assert_eq!(page.videos[0].title, "A title");
        assert_eq!(page.videos[0].channel, "Channel");
        assert_eq!(page.videos[0].duration, "30:45");
        assert_eq!(page.videos[0].info, "951K views · 15 hours ago");
        assert_eq!(page.videos[1].channel, "Lofi Girl");
        assert_eq!(page.videos[1].duration, "1:05:48");
        assert_eq!(page.videos[1].info, "104K views · 16 hours ago");
    }

    #[test]
    fn view_model_continuation_takes_the_lists_own() {
        let more = |t: &str| json!({"continuationItemViewModel": {"continuationCommand": {"innertubeCommand": {"continuationCommand": {"token": t}}}}});
        let v = json!({"contents": [
            {"itemSectionRenderer": {"contents": [
                {"lockupViewModel": {"contentId": "w_CN3A8yJNE", "contentType": "LOCKUP_CONTENT_TYPE_VIDEO"}},
                more("ITEMS")
            ]}},
            more("SECTIONS")
        ]});
        assert_eq!(parse_page(&v).next.as_deref(), Some("ITEMS"));
    }

    fn jar(sapisid: &str) -> Jar {
        Jar {
            cookies: vec![crate::cookies::Cookie {
                host: ".youtube.com".into(),
                name: "SAPISID".into(),
                value: sapisid.into(),
                path: "/".into(),
                secure: true,
                expiry: 0,
            }],
            source: "/home/x/profile".into(),
        }
    }

    /// A stand-in YouTube: signed in only for requests carrying `good`.
    fn server(good: &'static str) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut ok, mut len) = (false, 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    ok |= line.starts_with("cookie:") && line.contains(good);
                    if let Some(v) = line.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                std::io::Read::read_exact(&mut reader, &mut body).unwrap();
                let v = json!({"responseContext": {"serviceTrackingParams": [{"params": [{"key": "logged_in", "value": if ok { "1" } else { "0" }}]}]}}).to_string();
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{v}", v.len());
            }
        });
        origin
    }

    #[test]
    fn a_renewed_login_is_read_again() {
        let mut c = Client::new(Some(jar("old")), || Some(jar("new")));
        c.origin = server("sapisid=new");
        assert!(c.page(&Feed::Home, None).unwrap().logged_in);
        assert!(!c.refused());
        assert_eq!(c.jar().unwrap().get("SAPISID"), Some("new"));
    }

    #[test]
    fn a_refused_login_is_named_and_is_not_an_empty_subscription_list() {
        let mut c = Client::new(Some(jar("old")), || Some(jar("old")));
        c.origin = server("sapisid=other");
        assert!(!c.page(&Feed::History, None).unwrap().logged_in);
        assert!(c.refused());
        let why = c.channels().unwrap_err();
        assert!(why.contains("did not accept") && why.contains("/home/x/profile"), "{why}");
    }

    #[test]
    fn no_network_is_not_a_refused_login() {
        let mut c = Client::new(Some(jar("a")), || None);
        // nothing listens on port 1
        c.origin = "http://127.0.0.1:1".into();
        assert!(c.accounts().unwrap_err().contains("unreachable"));
    }

    #[test]
    fn titles_cannot_command_the_terminal() {
        assert_eq!(text(&json!({"simpleText": "a\u{1b}[2Jb\nc\td"})), "a [2Jb c d");
        assert_eq!(text(&json!({"runs": [{"text": "x\u{9b}"}, {"text": "y"}]})), "x y");
    }

    #[test]
    fn video_ids_from_links() {
        assert_eq!(video_id("https://www.youtube.com/watch?v=inmtIsvuLQ0&t=3").as_deref(), Some("inmtIsvuLQ0"));
        assert_eq!(video_id("https://youtu.be/inmtIsvuLQ0").as_deref(), Some("inmtIsvuLQ0"));
        assert_eq!(video_id("inmtIsvuLQ0").as_deref(), Some("inmtIsvuLQ0"));
        assert_eq!(video_id("lofi beats"), None);
        assert_eq!(start_time("https://youtu.be/inmtIsvuLQ0?t=90"), 90.0);
        assert_eq!(start_time("https://www.youtube.com/watch?v=inmtIsvuLQ0&t=1h2m3s"), 3723.0);
        assert_eq!(start_time("https://www.youtube.com/watch?v=inmtIsvuLQ0&start=7&list=x"), 7.0);
        assert_eq!(start_time("https://youtu.be/inmtIsvuLQ0?si=abc"), 0.0);
        assert_eq!(start_time("https://youtu.be/inmtIsvuLQ0?t=soon"), 0.0);
        assert_eq!(start_time("inmtIsvuLQ0"), 0.0);
    }
}
