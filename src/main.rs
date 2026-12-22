//! yt: a light terminal YouTube player.

mod config;
mod cookies;
mod player;
mod sponsor;
mod streams;
mod termio;
mod thumbs;
mod tiles;
mod update;
mod yt;

use config::{Config, QUALITIES};
use image::RgbaImage;
use player::{Playback, Stream};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};
use underlay::kitty::Kitty;
use underlay::term::{self, Key};
use underlay::{Options, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use yt::{Account, Channel, Client, Feed, Page, Video};

const TAB_NAMES: [&str; 5] = ["Home", "Subscriptions", "Search", "History", "Watch later"];
const VIDEO_ID: u32 = 1;
/// Video pictures that may be on their way to the terminal at once.
const UNANSWERED: u8 = 2;
/// How long to wait for the terminal's answer to a picture before sending more.
const ANSWER_WAIT: Duration = Duration::from_millis(500);
const THUMB_ID: u32 = 2;
/// Channels whose videos are fetched ahead, and how many at once.
const PREFETCH_CHANNELS: usize = 40;
const PREFETCH_AT_ONCE: usize = 3;
/// Pictures fetched ahead for a channel not shown: its first screen.
const PREFETCH_PICTURES: usize = 12;
/// How long the channel selection rests before its videos load.
const CHANNEL_REST: Duration = Duration::from_millis(300);

const DIM: &str = "\x1b[38;2;140;140;150m";
const ACCENT: &str = "\x1b[38;2;255;80;80m";
const SELECT_BG: &str = "\x1b[48;2;45;45;58m";

enum Msg {
    Page {
        tab: usize,
        feed: Feed,
        more: bool,
        page: Result<Page, String>,
    },
    Accounts(Result<Vec<Account>, String>),
    Channels(Result<Vec<Channel>, String>),
    Resolved {
        video: Video,
        at: f64,
        result: Result<Box<Stream>, String>,
    },
    /// SponsorBlock's segments of a video.
    Segments(String, Vec<sponsor::Segment>),
}

struct Tab {
    feed: Feed,
    videos: Vec<Video>,
    next: Option<String>,
    selected: usize,
    scroll: usize,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    /// The last further page added nothing: ask again only on a key.
    dry: bool,
}

impl Tab {
    fn new(feed: Feed) -> Tab {
        Tab {
            feed,
            videos: Vec::new(),
            next: None,
            selected: 0,
            scroll: 0,
            loading: false,
            loaded: false,
            error: None,
            dry: false,
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum View {
    List,
    Player,
}

#[derive(Clone, Copy, Default)]
struct Carry {
    paused: bool,
    listening: bool,
}

/// What a click on part of the screen means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Tab(usize),
    /// A video of the list shown, by index.
    Video(usize),
    /// A subscribed channel, by index.
    Channel(usize),
    /// A past search under the search line, by index.
    Search(usize),
    /// The picture of the playing video.
    Picture,
}

/// A clickable area: rows `r0..r1`, columns `c0..c1` (0-based cells).
type Area = (u16, u16, u16, u16, Hit);

/// The size the decoder is asked for, and how the GPU may draw it.
type WantedFrame = ((u32, u32), Option<Arc<player::Letters>>);

/// Picture size and place, style, and the grid (columns, rows, cell).
type LettersKey = ((u32, u32), (usize, usize), Style, (u16, u16, (u16, u16)));

struct App {
    config: Config,
    client: Client,
    tabs: Vec<Tab>,
    tab: usize,
    view: View,
    input: Option<String>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    playing: Option<(Video, Playback)>,
    resolving: Option<(String, String)>,
    /// How the video being fetched starts when `yt` went on by itself
    /// (next, repeat, new URLs): paused, and as sound under the list.
    carry: Carry,
    thumbs: thumbs::Thumbs,
    /// Where clicks land, as drawn last.
    hits: Vec<Area>,
    /// Subscribed channels (the Subscriptions tab by channel).
    channels: Vec<Channel>,
    channels_loading: bool,
    channels_loaded: bool,
    channels_error: Option<String>,
    chan_sel: usize,
    chan_scroll: usize,
    /// Keys move in the videos pane (else the channels pane).
    chan_videos: bool,
    /// Each channel's videos, as a tab after the five shown: its index.
    chan_tabs: HashMap<String, usize>,
    /// When the channel selection last moved: its videos load once it rests.
    chan_moved: Option<Instant>,
    /// The column where the videos pane starts.
    chan_split: u16,
    /// Channel tabs waiting to be fetched ahead.
    prefetch: std::collections::VecDeque<usize>,
    /// Past searches, newest first, and the one picked under the search line.
    searches: Vec<String>,
    search_pick: Option<usize>,
    /// The player bar's timeline: row, first column, width (0 when none).
    timeline: std::cell::Cell<(u16, u16, u16)>,
    /// The end mode before `l` turned looping on, to go back to.
    loop_from: Option<config::AtEnd>,
    /// Ids on screen now (a thumbnail arriving for one of them redraws).
    visible: HashSet<String>,
    transfer: Option<underlay::kitty::Transfer>,
    /// Grid pictures, each sent to the terminal once.
    tiles: Option<tiles::Tiles>,
    grid_cols: usize,
    /// Terminal rows, as of the last turn of the main loop.
    rows: u16,
    /// A list drawn does not fill its screen and has a further page.
    want_more: Option<usize>,
    /// Account picker: None closed, Some(empty) loading.
    accounts: Option<Vec<Account>>,
    account_sel: usize,
    /// Why the account list came back empty.
    accounts_error: Option<String>,
    /// Why there is no login.
    login_missing: String,
    /// Not `--no-login`.
    may_login: bool,
    account_name: Option<String>,
    status: Option<(String, Instant)>,
    cell: (u16, u16),
    video_kitty: Option<Kitty>,
    thumb_kitty: Option<Kitty>,
    thumb_shown: bool,
    video_shown: bool,
    /// Where videos stopped, to go on from there: ones that failed, and
    /// with `resume = on` every one left in the middle.
    stopped: config::Positions,
    /// Video pictures the terminal has not answered yet, and when the last
    /// one went out: a slow terminal gets fewer pictures instead of a queue
    /// of them (whose shared memory would be gone by the time it reads them).
    video_unanswered: u8,
    video_sent_at: Instant,
    /// A new frame waits for the terminal.
    picture_pending: bool,
    /// The terminal has answered a picture: worth waiting for answers.
    video_answers: bool,
    /// Off for a terminal that never answers.
    video_pacing: bool,
    /// Text (letters or "loading…") is on the video area.
    video_text: bool,
    /// The picture on screen (I420), kept for redraws.
    last_frame: Option<player::Frame>,
    /// Pictures drawn by the GPU that newer ones replaced: the terminal may
    /// still be reading them.
    replaced: std::collections::VecDeque<player::Frame>,
    /// The terminal takes them in memory the compositor can show itself.
    apart: bool,
    /// How the GPU draws the layout it was last asked for.
    letters: std::cell::RefCell<Option<(LettersKey, Option<Arc<player::Letters>>)>>,
    /// The player's bottom line as last written: written again only when it
    /// changes (each write makes the terminal redraw the row). None after
    /// the screen was cleared.
    bar_line: Option<String>,
    /// Video id and how often its URLs were fetched again after a refusal.
    refetched: (String, u32),
    /// The video whose picture alone already made yt fetch new URLs.
    blanked: String,
    /// Streams resolved lately (video id, quality, stream), newest last:
    /// playing one again needs no yt-dlp while its URLs are good.
    streams: Vec<(String, u32, player::Stream)>,
    /// SponsorBlock segments of the playing video (by id).
    segments: (String, Vec<sponsor::Segment>),
    /// Tab the playing video was started from, for "next" at its end.
    from_tab: Option<usize>,
    cookie_file: Option<PathBuf>,
    muted_from: Option<f32>,
    dirty: bool,
    quit: bool,
}

fn now_secs(d: f64) -> String {
    let s = d.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// `s` in pieces that are shown together, with the columns each takes: a
/// character with the marks on it. U+FE0F shows its one-column character as
/// a two-column emoji; counting it keeps a line from running past its end.
fn clusters(s: &str) -> impl Iterator<Item = (&str, usize)> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        let mut width = first.width().unwrap_or(0);
        let mut end = first.len_utf8();
        for (at, c) in chars {
            if c.width().unwrap_or(0) > 0 {
                break;
            }
            if c == '\u{fe0f}' && width == 1 {
                width = 2;
            }
            end = at + c.len_utf8();
        }
        let (head, tail) = rest.split_at(end);
        rest = tail;
        Some((head, width))
    })
}

fn columns(s: &str) -> usize {
    clusters(s).map(|c| c.1).sum()
}

/// The end of `s` that fits in `width` columns.
fn tail(s: &str, width: usize) -> &str {
    let mut over = columns(s).saturating_sub(width);
    let mut from = 0;
    for (piece, w) in clusters(s) {
        if over == 0 {
            break;
        }
        over = over.saturating_sub(w);
        from += piece.len();
    }
    &s[from..]
}

/// `s` cut or padded to exactly `width` columns.
fn fit(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    let total = columns(s);
    for (piece, w) in clusters(s) {
        if total > width && used + w + 1 > width {
            if used < width {
                out.push('…');
                used += 1;
            }
            break;
        }
        if used + w > width {
            break;
        }
        out.push_str(piece);
        used += w;
    }
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    out
}

/// Word-wrapped lines no wider than `width`. A word wider than a line (a
/// title in Japanese or Chinese has no spaces) is cut where the line ends.
fn wrap(s: &str, width: usize, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in s.split_whitespace() {
        if !line.is_empty() && columns(&line) + 1 + columns(word) > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        let mut used = columns(&line);
        for (piece, w) in clusters(word) {
            if used + w > width && used > 0 {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push_str(piece);
            used += w;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            last.push_str(" …");
        }
    }
    lines.into_iter().map(|l| fit(&l, width).trim_end().to_string()).collect()
}

impl App {
    fn say(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), Instant::now()));
        self.dirty = true;
    }

    fn load(&mut self, tab: usize, more: bool) {
        let t = &mut self.tabs[tab];
        if t.loading || (more && t.next.is_none()) {
            return;
        }
        if let Feed::Search(q) = &t.feed
            && q.is_empty()
        {
            return;
        }
        let needs_login = matches!(t.feed, Feed::Subscriptions | Feed::History | Feed::Later);
        // signed in since the start? read the browser's cookies again
        if needs_login && self.client.jar().is_none() && !(self.may_login && self.client.reread()) {
            t.error = Some(not_signed_in(&self.login_missing));
            t.loaded = true;
            self.dirty = true;
            return;
        }
        t.loading = true;
        let (client, tx, feed) = (self.client.clone(), self.tx.clone(), t.feed.clone());
        let next = if more { t.next.clone() } else { None };
        std::thread::spawn(move || {
            let page = client.page(&feed, next.as_deref());
            let _ = tx.send(Msg::Page { tab, feed, more, page });
            termio::wake();
        });
        self.dirty = true;
    }

    /// The Subscriptions tab shown as channels and their videos.
    fn channel_view(&self) -> bool {
        self.view == View::List && self.tab == 1 && self.config.by_channel
    }

    fn load_channels(&mut self) {
        if self.channels_loading || self.channels_loaded {
            return;
        }
        if self.client.jar().is_none() && !(self.may_login && self.client.reread()) {
            self.channels_error = Some(not_signed_in(&self.login_missing));
            self.channels_loaded = true;
            return;
        }
        self.channels_loading = true;
        let (client, tx) = (self.client.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Channels(client.channels()));
            termio::wake();
        });
        self.dirty = true;
    }

    /// The tab holding the selected channel's videos, made and loaded on
    /// first use.
    fn channel_tab(&mut self) -> Option<usize> {
        self.channel_tab_at(self.chan_sel, true)
    }

    /// The tab of channel `n`, made on first use; `load`: fetched now
    /// unless it is already (else it waits for [`App::pump_prefetch`]).
    fn channel_tab_at(&mut self, n: usize, load: bool) -> Option<usize> {
        let c = self.channels.get(n)?.clone();
        let i = match self.chan_tabs.get(&c.id) {
            Some(&i) => i,
            None => {
                let i = self.tabs.len();
                self.tabs.push(Tab::new(Feed::Channel(c.id.clone(), c.name)));
                self.chan_tabs.insert(c.id, i);
                i
            }
        };
        if load && !self.tabs[i].loaded && !self.tabs[i].loading {
            self.load(i, false);
        }
        Some(i)
    }

    /// Start the next channels fetched ahead, a few at once.
    fn pump_prefetch(&mut self) {
        let busy = self.chan_tabs.values().filter(|&&i| self.tabs[i].loading).count();
        for _ in busy..PREFETCH_AT_ONCE {
            let Some(i) = self.prefetch.pop_front() else { return };
            if !self.tabs[i].loaded && !self.tabs[i].loading {
                self.load(i, false);
            }
        }
    }

    /// The selected channel's tab when it exists already.
    fn shown_channel_tab(&self) -> Option<usize> {
        self.channels.get(self.chan_sel).and_then(|c| self.chan_tabs.get(&c.id).copied())
    }

    /// The list keys and clicks act on: the channel's videos in the videos
    /// pane, else the tab shown.
    fn active_tab(&self) -> usize {
        if self.channel_view() && self.chan_videos {
            self.shown_channel_tab().unwrap_or(self.tab)
        } else {
            self.tab
        }
    }

    fn move_channel(&mut self, to: usize) {
        let to = to.min(self.channels.len().saturating_sub(1));
        if to != self.chan_sel {
            self.chan_sel = to;
            self.chan_moved = Some(Instant::now());
            // the channels around it next (past the first ones fetched ahead)
            for n in (to.saturating_sub(3)..to + 6).rev() {
                if let Some(at) = self.channel_tab_at(n, false)
                    && !self.tabs[at].loaded
                    && !self.tabs[at].loading
                {
                    self.prefetch.retain(|&q| q != at);
                    self.prefetch.push_front(at);
                }
            }
        }
    }

    /// Searches under the search line: past ones holding what is typed.
    fn search_matches(&self) -> Vec<String> {
        let typed = self.input.as_deref().unwrap_or_default().trim().to_lowercase();
        self.searches.iter().filter(|q| q.to_lowercase().contains(&typed)).take(usize::from(self.rows.saturating_sub(3)).min(8)).cloned().collect()
    }

    fn search(&mut self, q: String) {
        self.input = None;
        self.search_pick = None;
        let q = q.trim().to_string();
        if q.is_empty() {
            return;
        }
        config::remember_search(&mut self.searches, &q);
        self.tab = 2;
        self.tabs[2] = Tab::new(Feed::Search(q));
        self.load(2, false);
    }

    fn play(&mut self, video: Video, mut at: f64) {
        // from where it was left, unless a place was asked for
        if at == 0.0
            && let Some(left) = self.stopped.get(&video.id)
        {
            at = left;
            self.say(format!("from {}, where it stopped", now_secs(left)));
        }
        self.play_with(video, at, false);
    }

    /// Keep (with `resume = on`) where the playing video is left.
    fn leave(&mut self) {
        let Some((video, p)) = &self.playing else { return };
        if !self.config.resume || p.stream.live {
            return;
        }
        self.stopped.leave(&video.id, p.clock(), p.stream.duration);
    }

    /// `full`: the whole yt-dlp, JS challenge included, and no stored stream
    /// or player API answer (after YouTube refused one).
    fn play_with(&mut self, video: Video, at: f64, full: bool) {
        self.carry = Carry::default();
        self.resolving = Some((video.id.clone(), video.title.clone()));
        let (tx, quality) = (self.tx.clone(), self.stream_quality());
        // resolved before and good for 10 more minutes at least: no yt-dlp
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.streams.retain(|(_, _, s)| s.expires().is_some_and(|e| e > now + 600));
        if let Some((_, _, s)) = self.streams.iter().find(|(id, q, _)| !full && *id == video.id && *q == quality) {
            let _ = tx.send(Msg::Resolved { video, at, result: Ok(Box::new(s.clone())) });
            termio::wake();
            self.dirty = true;
            return;
        }
        let jar = self.client.jar();
        // a file of its own: another fetch may still be reading its one
        static FETCHES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = FETCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cookie_file = self.cookie_file.as_ref().map(|f| f.with_extension(format!("{n}.cookies")));
        std::thread::spawn(move || {
            // YouTube's player API first (one request, no Python); yt-dlp
            // for what it refuses, and after a stream from it was refused
            // every step's reason is kept: the last one alone (yt-dlp signed
            // in) rarely says why the first ones failed
            let mut why: Vec<String> = Vec::new();
            let mut note = |step: &str, r: &Result<player::Stream, String>| {
                if let Err(e) = r {
                    let e = e.trim();
                    let e = e.strip_prefix("yt-dlp: ").unwrap_or(e);
                    if !e.is_empty() && !why.iter().any(|w| w.ends_with(e)) {
                        why.push(format!("{step}: {e}"));
                    }
                }
            };
            let mut result = if full { Err(String::new()) } else { streams::resolve(&video.id, quality) };
            note("YouTube", &result);
            if result.is_err() {
                result = player::resolve(&video.id, quality, None, full);
                note("yt-dlp", &result);
            }
            if result.is_err() && !full {
                result = player::resolve(&video.id, quality, None, true);
                note("yt-dlp", &result);
            }
            // age-restricted or members-only: try again signed in
            if result.is_err()
                && let (Some(jar), Some(path)) = (jar, cookie_file)
                && jar.write_netscape(&path).is_ok()
            {
                result = player::resolve(&video.id, quality, Some(&path), true);
                note("yt-dlp signed in", &result);
                // login cookies: no longer than yt-dlp needs them
                let _ = std::fs::remove_file(&path);
            }
            let result = result.map_err(|e| if why.is_empty() { e } else { why.join("  ·  ") });
            let _ = tx.send(Msg::Resolved { video, at, result: result.map(Box::new) });
            termio::wake();
        });
        self.dirty = true;
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Page { tab, feed, more, page } => {
                let t = &mut self.tabs[tab];
                if t.feed != feed {
                    return;
                }
                t.loading = false;
                t.loaded = true;
                match page {
                    Ok(p) => {
                        t.error = None;
                        let before = if more { t.videos.len() } else { 0 };
                        if more {
                            let have: std::collections::HashSet<String> =
                                t.videos.iter().map(|v| v.id.clone()).collect();
                            t.videos.extend(p.videos.into_iter().filter(|v| !have.contains(&v.id)));
                        } else {
                            t.videos = p.videos;
                            t.selected = 0;
                            t.scroll = 0;
                        }
                        t.next = p.next;
                        t.dry = t.videos.len() == before;
                        // a search answers the same signed in or not
                        let refused = !p.logged_in && !matches!(t.feed, Feed::Search(_)) && self.client.refused();
                        let source = self.client.jar().map(|j| j.source.clone());
                        if t.videos.is_empty() {
                            t.error = Some(match &source {
                                Some(source) if refused => yt::refused_text(source),
                                None if t.feed == Feed::Home => format!("Home needs a sign-in; / searches without one. {}", not_signed_in(&self.login_missing)),
                                _ => "Nothing here".into(),
                            });
                        } else if refused && let Some(source) = &source {
                            // some list anyway (not the account's): say so
                            self.say(yt::refused_text(source));
                        }
                    }
                    Err(e) => {
                        // a list on screen hides `error`: a further page that
                        // failed must be said, or it just ends there
                        t.dry = true;
                        let shown = !t.videos.is_empty();
                        t.error = Some(e.clone());
                        if more && shown {
                            self.say(format!("no more videos: {e} (move down to try again)"));
                        }
                    }
                }
                // a channel's list: its first screen of pictures ahead
                let ahead = if tab < TAB_NAMES.len() { usize::MAX } else { PREFETCH_PICTURES };
                let ids: Vec<String> = self.tabs[tab].videos.iter().take(ahead).map(|v| v.id.clone()).collect();
                self.thumbs.want(ids.iter().map(String::as_str), false);
            }
            Msg::Channels(result) => {
                self.channels_loading = false;
                self.channels_loaded = true;
                match result {
                    Ok(list) => {
                        self.channels_error = list.is_empty().then(|| "No subscriptions".to_string());
                        self.channels = list;
                        self.chan_sel = self.chan_sel.min(self.channels.len().saturating_sub(1));
                        // the chosen one now, the next ones in the background
                        self.channel_tab();
                        for i in 0..self.channels.len().min(PREFETCH_CHANNELS) {
                            let at = self.channel_tab_at(i, false);
                            self.prefetch.extend(at);
                        }
                    }
                    Err(e) => self.channels_error = Some(e),
                }
            }
            Msg::Accounts(result) => {
                let (list, error) = match result {
                    Ok(list) => (list, None),
                    Err(e) => (Vec::new(), Some(e)),
                };
                if let Some(a) = list.iter().find(|a| a.slot == self.client.account()) {
                    self.account_name = Some(a.name.clone());
                }
                if self.accounts.is_some() {
                    if list.is_empty() {
                        // keep the menu open and say why: closing at once
                        // looked like a flicker
                        let source = self.client.jar().map_or_else(String::new, |j| j.source.clone());
                        self.accounts_error = Some(error.unwrap_or_else(|| yt::refused_text(&source)));
                    } else {
                        self.account_sel = list.iter().position(|a| a.slot == self.client.account()).unwrap_or(0);
                        self.accounts = Some(list);
                    }
                }
            }
            Msg::Segments(id, list) => {
                if self.playing.as_ref().is_some_and(|(v, _)| v.id == id) || self.resolving.as_ref().is_some_and(|(r, _)| *r == id) {
                    self.segments = (id, list);
                }
            }
            Msg::Resolved { mut video, at, result } => {
                if self.resolving.as_ref().map(|(id, _)| id) != Some(&video.id) {
                    return;
                }
                self.resolving = None;
                match result {
                    Ok(stream) => {
                        // the video that plays already, fetched again (another
                        // quality): from where it is now, paused and shown or
                        // not as it is now
                        let old = self.playing.as_ref().filter(|(v, _)| v.id == video.id).map(|(_, p)| (p.clock(), p.paused(), p.stream.height));
                        let (at, carry) = match old {
                            Some((clock, paused, _)) => (clock, Carry { paused, listening: self.view == View::List }),
                            None => (at, self.carry),
                        };
                        if let Some((_, _, before)) = old {
                            let now = stream.height;
                            let same = if now == before { " (this video has no other here)" } else { "" };
                            self.say(format!("quality: {now}p{same}"));
                        }
                        if old.is_none() {
                            self.leave();
                        }
                        self.playing = None;
                        let quality = self.stream_quality();
                        if stream.expires().is_some() && !self.streams.iter().any(|(id, q, _)| *id == video.id && *q == quality) {
                            self.streams.push((video.id.clone(), quality, (*stream).clone()));
                            if self.streams.len() > 8 {
                                self.streams.remove(0);
                            }
                        }
                        if video.title.is_empty() || video.title == video.id {
                            video.title = stream.title.clone();
                            video.channel = stream.channel.clone();
                        }
                        if self.segments.0 != video.id {
                            self.fetch_segments(&video.id);
                        }
                        match Playback::start(*stream, at, self.config.volume, !carry.listening) {
                            Ok(mut p) => {
                                p.set_paused(carry.paused);
                                self.playing = Some((video, p));
                                self.last_frame = None;
                                if !carry.listening {
                                    self.view = View::Player;
                                }
                            }
                            Err(e) => self.say(e),
                        }
                    }
                    Err(e) => {
                        // a video that was under way: the next try goes on
                        if at > 0.0 {
                            self.stopped.put(&video.id, at);
                        }
                        // the whole reason, to read or send on after the
                        // status line has moved on
                        let logged = log_error(&video.id, &e);
                        self.say(if logged { format!("{e}  (all of it: ~/.cache/ytcli/errors.log)") } else { e });
                        // no picture to stay on
                        if self.playing.is_none() {
                            self.view = View::List;
                        }
                    }
                }
            }
        }
        self.dirty = true;
    }

    fn set_volume(&mut self, v: f32) {
        self.config.volume = v.clamp(0.0, 1.0);
        self.muted_from = None;
        if let Some((_, p)) = &self.playing {
            p.set_volume(self.config.volume);
        }
        self.say(format!("volume {:.0}%", self.config.volume * 100.0));
    }

    fn show_list(&mut self) {
        self.view = View::List;
        if let Some((_, p)) = &mut self.playing {
            p.set_video(false);
        }
        if let (Some((_, p)), Some(f)) = (self.playing.as_ref(), self.last_frame.take()) {
            p.recycle(f.data);
        }
        self.dirty = true;
    }

    fn show_player(&mut self) {
        if let Some((_, p)) = &mut self.playing {
            p.set_video(true);
            self.view = View::Player;
            self.dirty = true;
        }
    }

    fn event(&mut self, e: termio::Event) {
        match e {
            termio::Event::Key(k) => self.key(k),
            termio::Event::Mouse(m) => self.mouse(m),
            termio::Event::Reply(id) => {
                if id == VIDEO_ID {
                    self.video_unanswered = self.video_unanswered.saturating_sub(1);
                    self.video_answers = true;
                }
            }
        }
    }

    fn key(&mut self, key: Key) {
        if key == Key::CtrlC {
            self.quit = true;
            return;
        }
        if let Some(list) = &self.accounts {
            match key {
                Key::Down | Key::Char('j') => self.account_sel = (self.account_sel + 1).min(list.len().saturating_sub(1)),
                Key::Up | Key::Char('k') => self.account_sel = self.account_sel.saturating_sub(1),
                Key::Enter => {
                    if let Some(a) = list.get(self.account_sel).cloned() {
                        self.accounts = None;
                        self.switch_account(a);
                    }
                }
                Key::Esc | Key::Char('q' | 'a') => self.accounts = None,
                _ => {}
            }
            self.dirty = true;
            return;
        }
        if self.input.is_some() {
            let shown = self.search_matches().len();
            let input = self.input.as_mut().expect("checked above");
            match key {
                Key::Enter => {
                    let q = match self.search_pick {
                        Some(i) => self.search_matches().get(i).cloned().unwrap_or_default(),
                        None => input.clone(),
                    };
                    self.search(q);
                }
                Key::Esc => {
                    self.input = None;
                    self.search_pick = None;
                }
                // past searches: up goes into the list (it is drawn above the line)
                Key::Up if shown > 0 => self.search_pick = Some(self.search_pick.map_or(0, |i| (i + 1).min(shown - 1))),
                Key::Down => self.search_pick = self.search_pick.and_then(|i| i.checked_sub(1)),
                Key::Tab => {
                    if let Some(q) = self.search_pick.and_then(|i| self.search_matches().get(i).cloned()) {
                        *self.input.as_mut().expect("checked above") = q;
                        self.search_pick = None;
                    }
                }
                Key::Char('\u{7f}' | '\u{8}') => {
                    input.pop();
                    self.search_pick = None;
                }
                Key::Char('\u{15}') => {
                    input.clear();
                    self.search_pick = None;
                }
                Key::Char(c) if !c.is_control() => {
                    input.push(c);
                    self.search_pick = None;
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }
        match self.view {
            View::Player => self.player_key(key),
            View::List => self.list_key(key),
        }
        self.dirty = true;
    }

    fn player_key(&mut self, key: Key) {
        let Some((video, p)) = &mut self.playing else {
            self.view = View::List;
            return;
        };
        let clock = p.clock();
        match key {
            Key::Char(' ') => {
                let paused = !p.paused();
                p.set_paused(paused);
            }
            Key::Left | Key::Char('h') => p.seek(clock - 5.0),
            Key::Right => p.seek(clock + 5.0),
            Key::Char('l') => self.toggle_loop(),
            Key::Char('n') => self.step_video(true),
            Key::Char('p') => self.step_video(false),
            Key::Down | Key::Char('j') => p.seek(clock - 60.0),
            Key::Up | Key::Char('k') => p.seek(clock + 60.0),
            Key::Char('+' | '=' | '0') => self.set_volume(self.config.volume + 0.05),
            Key::Char('-' | '9') => self.set_volume(self.config.volume - 0.05),
            Key::Char('m') => match self.muted_from.take() {
                Some(v) => self.set_volume(v),
                None => {
                    let v = self.config.volume;
                    self.set_volume(0.0);
                    self.muted_from = Some(v);
                }
            },
            Key::Char('g') | Key::Tab => {
                self.config.style = config::step_style(self.config.style, true);
                self.say(format!("style: {}", self.config.style.name()));
            }
            Key::Char('G') | Key::BackTab => {
                self.config.style = config::step_style(self.config.style, false);
                self.say(format!("style: {}", self.config.style.name()));
            }
            Key::Char('r') => {
                // only the steps that change the picture: a stream taller
                // than the window can show is scaled down to the same one
                let (video, at) = (video.clone(), clock);
                let before = self.stream_quality();
                let top = self.shown_quality();
                let steps: Vec<u32> = QUALITIES.into_iter().filter(|q| *q <= top).collect();
                let i = steps.iter().position(|q| *q == before).map_or(0, |i| (i + 1) % steps.len().max(1));
                let next = steps.get(i).copied().unwrap_or(top);
                if next >= top {
                    // the top step is no ceiling: a larger window gets more
                    self.config.quality = QUALITIES[QUALITIES.len() - 1];
                    self.say(format!("quality: {top}p, all this window can show"));
                } else {
                    self.config.quality = next;
                    self.say(format!("quality: up to {next}p"));
                }
                if self.stream_quality() != before {
                    self.play(video, at);
                }
            }
            Key::Char('o') => open_in_browser(&video.url()),
            Key::Char('e') => self.cycle_at_end(),
            Key::Char('z') => self.next_scale(),
            Key::Char('s') => {
                self.config.sponsorblock = !self.config.sponsorblock;
                self.say(if self.config.sponsorblock { "SponsorBlock on: skips sponsor reads, self-promotion, subscribe reminders" } else { "SponsorBlock off" });
            }
            Key::Esc | Key::Char('b' | '\u{7f}') => self.show_list(),
            Key::Char('q' | 'x') => {
                self.leave();
                self.playing = None;
                self.last_frame = None;
                self.view = View::List;
            }
            _ => {}
        }
    }

    fn list_key(&mut self, key: Key) {
        if self.tab == 1 && key == Key::Char('c') {
            self.config.by_channel = !self.config.by_channel;
            self.chan_videos = false;
            if self.config.by_channel {
                self.load_channels();
                self.say("subscriptions by channel");
            } else {
                self.load(1, false);
                self.say("subscriptions: all videos");
            }
            return;
        }
        if self.channel_view() {
            if !self.chan_videos {
                let n = self.channels.len();
                match key {
                    Key::Down | Key::Char('j') => return self.move_channel(self.chan_sel + 1),
                    Key::Up | Key::Char('k') => return self.move_channel(self.chan_sel.saturating_sub(1)),
                    Key::Char('\u{4}') => return self.move_channel(self.chan_sel + 10),
                    Key::Char('\u{15}') => return self.move_channel(self.chan_sel.saturating_sub(10)),
                    Key::Char('g') => return self.move_channel(0),
                    Key::Char('G') => return self.move_channel(n.saturating_sub(1)),
                    Key::Right | Key::Char('l') | Key::Enter if n > 0 => {
                        self.chan_moved = None;
                        if self.channel_tab().is_some() {
                            self.chan_videos = true;
                        }
                        return;
                    }
                    Key::Char('r') => {
                        self.channels_loaded = false;
                        self.load_channels();
                        return;
                    }
                    Key::Char('o') => {
                        if let Some(c) = self.channels.get(self.chan_sel) {
                            open_in_browser(&format!("https://www.youtube.com/channel/{}", c.id));
                        }
                        return;
                    }
                    _ => {}
                }
            } else {
                let first_col = self.shown_channel_tab().is_none_or(|at| self.tabs[at].selected.is_multiple_of(self.grid_cols.max(1)));
                if key == Key::Esc || matches!(key, Key::Left | Key::Char('h')) && first_col {
                    self.chan_videos = false;
                    return;
                }
            }
        }
        let at = self.active_tab();
        let in_channel = at != self.tab;
        let (grid, step) = if self.config.grid || in_channel { (true, self.grid_cols.max(1)) } else { (false, 1) };
        let rows_per_page = if grid { step * 2 } else { 8 };
        if key == Key::Char('x') {
            self.leave();
            self.playing = None;
            return;
        }
        let t = &mut self.tabs[at];
        let len = t.videos.len();
        match key {
            Key::Char('q') => self.quit = true,
            Key::Char('a') => self.open_accounts(),
            Key::Char(c @ '1'..='5') => self.switch_tab(c as usize - '1' as usize),
            Key::Tab => self.switch_tab((self.tab + 1) % TAB_NAMES.len()),
            Key::BackTab => self.switch_tab((self.tab + TAB_NAMES.len() - 1) % TAB_NAMES.len()),
            Key::Down | Key::Char('j') => t.selected = (t.selected + step).min(len.saturating_sub(1)),
            Key::Up | Key::Char('k') => t.selected = t.selected.saturating_sub(step),
            Key::Right | Key::Char('l') if grid => t.selected = (t.selected + 1).min(len.saturating_sub(1)),
            Key::Left | Key::Char('h') if grid => t.selected = t.selected.saturating_sub(1),
            Key::Char('\u{4}') => t.selected = (t.selected + rows_per_page).min(len.saturating_sub(1)),
            Key::Char('\u{15}') => t.selected = t.selected.saturating_sub(rows_per_page),
            Key::Char('g') => t.selected = 0,
            Key::Char('G') => t.selected = len.saturating_sub(1),
            Key::Char('/' | 's') => {
                self.input = Some(String::new());
                self.search_pick = None;
            }
            Key::Char('r') => {
                self.tabs[at].loading = false;
                self.load(at, false);
            }
            Key::Enter | Key::Right | Key::Char('l') => {
                if let Some(v) = t.videos.get(t.selected).cloned() {
                    if self.playing.as_ref().is_some_and(|(p, _)| p.id == v.id) {
                        self.show_player();
                    } else {
                        self.from_tab = Some(at);
                        self.play(v, 0.0);
                    }
                }
            }
            Key::Char('v') => {
                self.config.grid = !self.config.grid;
                self.say(if self.config.grid { "grid view" } else { "list view" });
            }
            Key::Char('w') => self.show_player(),
            Key::Char('e') => self.cycle_at_end(),
            Key::Char('z') => self.next_scale(),
            Key::Char(' ') => {
                if let Some((_, p)) = &mut self.playing {
                    let paused = !p.paused();
                    p.set_paused(paused);
                }
            }
            Key::Char('+' | '=' | '0') => self.set_volume(self.config.volume + 0.05),
            Key::Char('-' | '9') => self.set_volume(self.config.volume - 0.05),
            Key::Char('o') => {
                if let Some(v) = t.videos.get(t.selected) {
                    open_in_browser(&v.url());
                }
            }
            _ => {}
        }
        let t = &self.tabs[at];
        if t.selected + 5.max(step * 3) >= t.videos.len() && t.next.is_some() {
            self.load(at, true);
        }
    }

    fn fetch_accounts(&self) {
        if self.client.jar().is_none() {
            return;
        }
        let (client, tx) = (self.client.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Accounts(client.accounts()));
            termio::wake();
        });
    }

    fn open_accounts(&mut self) {
        if self.client.jar().is_none() {
            self.say("not signed in: no browser login found");
            return;
        }
        self.accounts = Some(Vec::new());
        self.accounts_error = None;
        self.fetch_accounts();
    }

    fn switch_account(&mut self, a: Account) {
        self.client.set_account(a.slot);
        self.config.account = a.slot;
        self.account_name = Some(a.name.clone());
        self.tabs.truncate(TAB_NAMES.len());
        for t in self.tabs.iter_mut() {
            *t = Tab::new(t.feed.clone());
        }
        self.chan_tabs.clear();
        self.prefetch.clear();
        self.channels.clear();
        (self.channels_loaded, self.channels_loading, self.channels_error) = (false, false, None);
        (self.chan_sel, self.chan_scroll, self.chan_videos) = (0, 0, false);
        let tab = self.tab;
        self.switch_tab(tab);
        self.say(format!("account: {} {}", a.name, a.line));
    }

    fn next_scale(&mut self) {
        let i = config::SCALES.iter().position(|s| (*s - self.config.scale).abs() < 0.01).map_or(0, |i| (i + 1) % config::SCALES.len());
        self.config.scale = config::SCALES[i];
        self.say(format!("ASCII size: {}x finer", self.config.scale));
    }

    fn switch_tab(&mut self, tab: usize) {
        self.tab = tab;
        if tab == 2 && matches!(&self.tabs[2].feed, Feed::Search(q) if q.is_empty()) {
            self.input = Some(String::new());
            self.search_pick = None;
        } else if tab == 1 && self.config.by_channel {
            self.load_channels();
        } else if !self.tabs[tab].loaded {
            self.load(tab, false);
        }
    }

    // ------------------------------------------------------------ drawing

    fn cycle_at_end(&mut self) {
        self.config.at_end = self.config.at_end.cycle();
        self.say(match self.config.at_end {
            config::AtEnd::Next => "when finished: play the next video",
            config::AtEnd::Repeat => "when finished: play it again",
            config::AtEnd::Stop => "when finished: stop",
        });
    }

    /// `l`: play the video again and again, or back to what it was.
    /// Ask SponsorBlock for `id`'s segments; an answer comes as Msg::Segments.
    fn fetch_segments(&mut self, id: &str) {
        self.segments = (id.to_string(), Vec::new());
        let (tx, id) = (self.tx.clone(), id.to_string());
        std::thread::spawn(move || {
            // no answer (offline, server down) only means nothing is skipped
            if let Ok(list) = sponsor::fetch(&id)
                && !list.is_empty()
            {
                let _ = tx.send(Msg::Segments(id, list));
                termio::wake();
            }
        });
    }

    /// Jump over a SponsorBlock segment the clock is in.
    fn skip_segment(&mut self) {
        if !self.config.sponsorblock {
            return;
        }
        let Some((video, p)) = self.playing.as_mut() else { return };
        if self.segments.0 != video.id || p.paused() {
            return;
        }
        let clock = p.clock();
        let Some(seg) = sponsor::due(&mut self.segments.1, clock) else { return };
        seg.done = true;
        let (end, what) = (seg.end, format!("skipped {} ({:.0} s)", sponsor::label(&seg.category), seg.end - clock));
        p.seek(end);
        self.say(what);
    }

    fn toggle_loop(&mut self) {
        if self.config.at_end == config::AtEnd::Repeat {
            self.config.at_end = self.loop_from.take().unwrap_or(config::AtEnd::Next);
            self.say("loop off");
        } else {
            self.loop_from = Some(self.config.at_end);
            self.config.at_end = config::AtEnd::Repeat;
            self.say("loop on: plays this video again when it ends");
        }
    }

    /// The video after (or before) `id` in the tab it was started from.
    fn next_after(&mut self, id: &str) -> Option<Video> {
        self.neighbour(id, true)
    }

    fn neighbour(&mut self, id: &str, forward: bool) -> Option<Video> {
        let t = self.tabs.get_mut(self.from_tab?)?;
        let i = t.videos.iter().position(|v| v.id == id)?;
        let j = if forward { i + 1 } else { i.checked_sub(1)? };
        let video = t.videos.get(j)?.clone();
        t.selected = j;
        Some(video)
    }

    /// `n` / `p`: the next or previous video of the list it was played from.
    fn step_video(&mut self, forward: bool) {
        // pressed again while the last one is still loading: one further
        let loading = self.resolving.as_ref().map(|(id, _)| id.clone());
        let Some(id) = loading.or_else(|| self.playing.as_ref().map(|(v, _)| v.id.clone())) else { return };
        match self.neighbour(&id, forward) {
            Some(v) => {
                self.say(format!("{}: {}", if forward { "next" } else { "previous" }, v.title));
                self.last_frame = None;
                self.play(v, 0.0);
            }
            None => self.say(if forward { "no next video in the list" } else { "no previous video in the list" }),
        }
    }

    fn hit(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits.iter().find(|(r0, r1, c0, c1, _)| (*r0..*r1).contains(&y) && (*c0..*c1).contains(&x)).map(|a| a.4)
    }

    fn mouse(&mut self, m: termio::Mouse) {
        use termio::Mouse;
        self.dirty = true;
        if self.accounts.is_some() {
            return;
        }
        if self.input.is_some() {
            // only the past searches under the line take clicks
            if let Mouse::Left(x, y) = m
                && let Some(Hit::Search(i)) = self.hit(x, y)
                && let Some(q) = self.search_matches().get(i).cloned()
            {
                self.search(q);
            }
            return;
        }
        match (self.view, m) {
            (View::Player, Mouse::WheelUp(..)) => self.set_volume(self.config.volume + 0.05),
            (View::Player, Mouse::WheelDown(..)) => self.set_volume(self.config.volume - 0.05),
            (View::Player, Mouse::Right(..)) => self.show_list(),
            (View::Player, Mouse::Left(x, y)) => {
                let (row, from, width) = self.timeline.get();
                if width > 0 && y == row && (from..from + width).contains(&x) {
                    if let Some((_, p)) = &mut self.playing
                        && p.stream.duration > 0.0
                    {
                        // the cell's middle: a click at either end reaches 0 and the end
                        let at = (f64::from(x - from) + 0.5) / f64::from(width);
                        let at = if x == from { 0.0 } else { at };
                        p.seek(at * p.stream.duration);
                    }
                } else if self.hit(x, y) == Some(Hit::Picture)
                    && let Some((_, p)) = &mut self.playing
                {
                    let paused = !p.paused();
                    p.set_paused(paused);
                }
            }
            (View::List, Mouse::WheelUp(x, _) | Mouse::WheelDown(x, _)) => {
                if self.channel_view() {
                    // the pane under the pointer
                    self.chan_videos = x >= self.chan_split && self.shown_channel_tab().is_some();
                }
                self.list_key(if matches!(m, Mouse::WheelUp(..)) { Key::Up } else { Key::Down });
            }
            (View::List, Mouse::Right(..)) => self.show_player(),
            (View::List, Mouse::Left(x, y)) => match self.hit(x, y) {
                Some(Hit::Tab(i)) => self.switch_tab(i),
                Some(Hit::Channel(i)) => {
                    self.chan_videos = false;
                    self.move_channel(i);
                    // a click is a choice: no waiting for the selection to rest
                    self.chan_moved = None;
                    self.channel_tab();
                }
                Some(Hit::Video(i)) => {
                    if self.channel_view() {
                        self.chan_videos = true;
                    }
                    let at = self.active_tab();
                    let t = &mut self.tabs[at];
                    if t.selected == i {
                        self.list_key(Key::Enter);
                    } else if i < t.videos.len() {
                        t.selected = i;
                    }
                }
                Some(Hit::Search(i)) => {
                    if let Some(q) = self.search_matches().get(i).cloned() {
                        self.search(q);
                    }
                }
                _ => {}
            },
        }
    }

    fn finished(&mut self) {
        let Some((video, _)) = self.playing.take() else { return };
        self.last_frame = None;
        // watched to the end: nothing to go back to
        self.stopped.forget(&video.id);
        // another video was already asked for: that one comes, not the next
        if self.resolving.is_some() {
            return;
        }
        // somebody browsing while the sound plays stays in the list
        let carry = Carry { paused: false, listening: self.view == View::List };
        match self.config.at_end {
            config::AtEnd::Repeat => {
                self.play(video, 0.0);
                self.carry = carry;
            }
            config::AtEnd::Next => match self.next_after(&video.id) {
                Some(next) => {
                    self.say(format!("next: {}", next.title));
                    self.play(next, 0.0);
                    self.carry = carry;
                }
                None => {
                    self.view = View::List;
                    self.say("finished, end of the list");
                }
            },
            config::AtEnd::Stop => {
                self.view = View::List;
                self.say("finished");
            }
        }
    }

    fn status_line(&self, cols: usize) -> String {
        if let Some(input) = &self.input {
            // the end of what is typed, where the line is too narrow for all
            // of it: a wrapped line would scroll the screen
            let input = tail(input, cols.saturating_sub(10));
            return format!("\x1b[0m Search: {input}\x1b[7m \x1b[0m{}", " ".repeat(cols.saturating_sub(columns(input) + 10)));
        }
        let mut left = String::new();
        if let Some((_, title)) = &self.resolving {
            left = format!("loading {title}…");
        } else if let Some((text, at)) = &self.status
            && at.elapsed() < Duration::from_secs(4)
        {
            left = text.clone();
        } else if let Some((v, p)) = &self.playing {
            let icon = if p.paused() { "❚❚" } else { "▶" };
            let total = if p.stream.live { "live".into() } else { now_secs(p.stream.duration) };
            let then = match self.config.at_end {
                config::AtEnd::Next => "  [next]",
                config::AtEnd::Repeat => "  [repeat]",
                config::AtEnd::Stop => "",
            };
            left = format!("{icon} {}  {} / {}{then}", v.title, now_secs(p.clock()), total);
        }
        let hints = match self.view {
            View::List if self.channel_view() => "↑↓ move  ←→ channels/videos  enter play  c all videos  / search  1-5 tabs  w video  q quit",
            View::List if self.tab == 1 => "enter play  c by channel  v grid/list  / search  1-5 tabs  w video  space pause  q quit",
            View::List => "enter play  v grid/list  / search  1-5 tabs  a account  w video  space pause  e at end  q quit",
            View::Player => "space pause  ←→ 5s  ↑↓ 1m  p n prev next  l loop  +- vol  r quality  z size  g style  esc list",
        };
        let hints_w = hints.width();
        if left.is_empty() {
            return format!("{DIM}{}\x1b[0m", fit(&format!(" {hints}"), cols));
        }
        if cols > hints_w + 20 {
            let lw = cols - hints_w - 2;
            format!(" {}{DIM}{hints} \x1b[0m", fit(&left, lw))
        } else {
            format!(" {}", fit(&left, cols.saturating_sub(1)))
        }
    }

    fn draw_list(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, _rows) = (usize::from(size.cols), usize::from(size.rows));
        if let Some(k) = &self.video_kitty
            && self.video_shown
        {
            k.delete(out);
            self.video_shown = false;
        }
        // rows cleared one by one: `ESC[2J` would delete the grid pictures
        // kept in the terminal
        out.extend_from_slice(b"\x1b[0m");
        for row in 1..=size.rows {
            let _ = write!(out, "\x1b[{row};1H\x1b[2K");
        }
        out.extend_from_slice(b"\x1b[H");
        // tab bar
        self.hits.clear();
        let mut bar = String::from(" ");
        let mut at = 1u16;
        for (i, name) in TAB_NAMES.iter().enumerate() {
            let w = format!("{} {name}", i + 1).width() as u16;
            self.hits.push((0, 1, at, at + w, Hit::Tab(i)));
            at += w + 3;
            if i == self.tab {
                bar.push_str(&format!("\x1b[1m{ACCENT}{} {name}\x1b[0m   ", i + 1));
            } else {
                bar.push_str(&format!("{DIM}{} {name}\x1b[0m   ", i + 1));
            }
        }
        out.extend_from_slice(bar.as_bytes());
        let account = match self.client.jar() {
            Some(jar) => {
                let src = jar.source.to_lowercase();
                let from = ["zen", "librewolf", "floorp", "waterfox", "firefox"]
                    .into_iter()
                    .find(|b| src.contains(b))
                    .unwrap_or("cookies.txt");
                match &self.account_name {
                    _ if self.client.refused() => format!("○ login refused · {from}"),
                    Some(name) => format!("● {name} · {from}  (a: account)"),
                    None => format!("● signed in · {from}  (a: account)"),
                }
            }
            None => "○ not signed in".to_string(),
        };
        // the tabs come first where there is no room for both
        if cols + 2 >= usize::from(at) + account.width() {
            let _ = write!(out, "\x1b[1;{}H{DIM}{account}\x1b[0m", cols.saturating_sub(account.width()));
        }
        self.visible.clear();
        if self.tab == 1 && self.config.by_channel {
            if self.thumb_shown
                && let Some(k) = &self.thumb_kitty
            {
                k.delete(out);
                self.thumb_shown = false;
            }
            self.draw_channels(out, size);
        } else if self.config.grid {
            let (tab, cols) = (self.tab, usize::from(size.cols));
            self.draw_grid(out, size, tab, 0, cols, true);
        } else {
            self.clear_grid(out);
            self.draw_rows(out, size);
        }
        self.draw_overlays(out, size);
    }

    /// Subscriptions by channel: the channel names on the left (a quarter of
    /// the width at most), the chosen one's videos as tiles on the right.
    fn draw_channels(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, rows) = (usize::from(size.cols), usize::from(size.rows));
        let longest = self.channels.iter().map(|c| columns(&c.name)).max().unwrap_or(16);
        let left_w = (longest + 3).clamp(12, (cols / 4).max(12)).min(cols.saturating_sub(20));
        let right = left_w + 2;
        let right_w = cols.saturating_sub(right);
        self.chan_split = left_w as u16;
        let body = rows.saturating_sub(3);
        // channels: one name a line
        if self.chan_sel < self.chan_scroll {
            self.chan_scroll = self.chan_sel;
        }
        if self.chan_sel >= self.chan_scroll + body {
            self.chan_scroll = self.chan_sel + 1 - body;
        }
        let msg = if self.channels.is_empty() {
            if self.channels_loading || !self.channels_loaded { Some("loading channels…".to_string()) } else { self.channels_error.clone() }
        } else {
            None
        };
        if let Some(m) = msg {
            for (i, line) in wrap(&m, left_w.saturating_sub(4), 4).iter().enumerate() {
                let _ = write!(out, "\x1b[{};3H{DIM}{line}\x1b[0m", 3 + i);
            }
        }
        let focus_left = !self.chan_videos;
        for (i, c) in self.channels.iter().enumerate().skip(self.chan_scroll).take(body) {
            let row = 3 + i - self.chan_scroll;
            let selected = i == self.chan_sel;
            let bg = if selected { SELECT_BG } else { "" };
            let mark = if selected && focus_left { format!("{ACCENT}▌ ") } else if selected { format!("{DIM}▌ ") } else { "  ".into() };
            let name_style = if selected { format!("\x1b[1m{ACCENT}") } else { "\x1b[1m".to_string() };
            let _ = write!(out, "\x1b[{row};1H{bg}{mark}\x1b[0m{bg}{name_style}{}\x1b[0m", fit(&c.name, left_w.saturating_sub(3)));
            self.hits.push(((row - 1) as u16, row as u16, 0, left_w as u16, Hit::Channel(i)));
        }
        for row in 3..rows.saturating_sub(1) {
            let _ = write!(out, "\x1b[{row};{}H{DIM}│\x1b[0m", left_w + 1);
        }
        // the chosen channel's videos, with their pictures
        match self.shown_channel_tab() {
            Some(at) => {
                let focused = self.chan_videos;
                self.draw_grid(out, size, at, right, right_w, focused);
            }
            None => {
                self.clear_grid(out);
                if !self.channels.is_empty() {
                    let _ = write!(out, "\x1b[3;{}H{DIM}loading…\x1b[0m", right + 3);
                }
            }
        }
    }

    fn forget_tiles(&mut self, out: &mut Vec<u8>) {
        if let Some(t) = &mut self.tiles {
            t.forget(out);
        }
    }

    fn clear_grid(&mut self, out: &mut Vec<u8>) {
        if let Some(t) = &mut self.tiles {
            t.clear(out);
        }
    }

    /// The videos of tab `at` as tiles with pictures, in the columns
    /// `x0..x0 + width`; `focused`: its selection is shown.
    fn draw_grid(&mut self, out: &mut Vec<u8>, size: term::Size, at: usize, x0: usize, width: usize, focused: bool) {
        let (cols, rows) = (width, usize::from(size.rows));
        if self.thumb_shown
            && let Some(k) = &self.thumb_kitty
        {
            k.delete(out);
            self.thumb_shown = false;
        }
        let gap = 2;
        let ncols = ((cols + gap) / (28 + gap)).clamp(1, 6);
        let tile_w = (cols.saturating_sub(gap * (ncols - 1)) / ncols).max(8);
        let (cw, ch) = (f32::from(self.cell.0), f32::from(self.cell.1));
        let thumb_h = ((tile_w as f32 * cw * 9.0 / 16.0) / ch).round().max(2.0) as usize;
        let tile_h = thumb_h + 4;
        let vis_rows = (rows.saturating_sub(3) / tile_h).max(1);
        // the rows below the full ones: one more row of tiles, cut off
        // 0-based, exclusive: the status line and the hints stay free
        let bottom = rows.saturating_sub(2);
        let drawn_rows = if bottom.saturating_sub(2 + vis_rows * tile_h) >= 2 { vis_rows + 1 } else { vis_rows };
        self.grid_cols = ncols;
        let style = if self.transfer.is_some() { self.config.style } else { self.config.style.fallback() };
        let playing_id = self.playing.as_ref().map(|(v, _)| v.id.clone());
        let t = &mut self.tabs[at];
        let sel_row = t.selected / ncols;
        if sel_row < t.scroll {
            t.scroll = sel_row;
        }
        if sel_row >= t.scroll + vis_rows {
            t.scroll = sel_row + 1 - vis_rows;
        }
        if t.videos.is_empty() {
            let msg = if t.loading {
                "loading…".to_string()
            } else if let Some(e) = &t.error {
                e.clone()
            } else if matches!(&t.feed, Feed::Search(q) if q.is_empty()) {
                "Press / to search".into()
            } else {
                String::new()
            };
            for (i, line) in wrap(&msg, cols.saturating_sub(4), 4).iter().enumerate() {
                let _ = write!(out, "\x1b[{};{}H{DIM}{line}\x1b[0m", 3 + i, x0 + 3);
            }
        }
        let first = t.scroll * ncols;
        let shown: Vec<Video> = t.videos.iter().skip(first).take(ncols * drawn_rows).cloned().collect();
        // the next screen too, so scrolling finds them ready
        let ahead: Vec<String> = t.videos.iter().skip(first).take(ncols * (vis_rows + drawn_rows)).map(|v| v.id.clone()).collect();
        let (selected, loading_more) = (t.selected, t.loading && !t.videos.is_empty());
        if t.videos.len() < first + ncols * drawn_rows && !t.loading && !t.dry && t.next.is_some() {
            self.want_more = Some(at);
        }
        self.thumbs.want(ahead.iter().map(String::as_str), true);
        if let Some(t) = &mut self.tiles {
            t.begin();
        }
        for (i, v) in shown.iter().enumerate() {
            let (x, y) = (x0 + (i % ncols) * (tile_w + gap), 2 + (i / ncols) * tile_h);
            self.visible.insert(v.id.clone());
            self.hits.push((y as u16, (y + tile_h).min(bottom) as u16, x as u16, (x + tile_w) as u16, Hit::Video(first + i)));
            let cut = y + tile_h - 1 > bottom;
            match self.thumbs.render(self.visible.len(), &v.id, style, tile_w as u16, thumb_h as u16, self.cell, self.config.scale) {
                Some(r) => {
                    let (frame, fine) = (&r.0, r.1);
                    if let (Some(layer), Some(tiles)) = (&frame.layer, &mut self.tiles) {
                        let (lc, lr) = if fine { (tile_w as u16, thumb_h as u16) } else { (frame.cols, frame.layer_rows) };
                        // the same picture drawn the same way: one image in the terminal
                        let key = format!("{} {} {} {}x{} {lc}x{lr}", v.id, style.name(), self.config.scale, layer.width(), layer.height());
                        let room = bottom.saturating_sub(y).min(usize::from(u16::MAX)) as u16;
                        tiles.place(out, &key, layer, x as u16, y as u16, lc, lr, room);
                    }
                    if !fine && !cut {
                        frame.write_text(out, x as u16, y as u16);
                    }
                }
                None if y + thumb_h / 2 < bottom => {
                    let _ = write!(out, "\x1b[{};{}H{DIM}·\x1b[0m", y + thumb_h / 2 + 1, x + tile_w / 2 + 1);
                }
                None => {}
            }
            let is_sel = first + i == selected && focused;
            let bg = if is_sel { SELECT_BG } else { "" };
            let mark = if playing_id.as_deref() == Some(&v.id) {
                format!("{ACCENT}▶")
            } else if is_sel {
                format!("{ACCENT}▌")
            } else {
                " ".into()
            };
            let ty = y + thumb_h + 1;
            let title_style = if is_sel { format!("\x1b[1m{ACCENT}") } else { "\x1b[1m".to_string() };
            let mut lines = wrap(&v.title, tile_w.saturating_sub(2), 2);
            lines.resize(2, String::new());
            for (j, line) in lines.iter().enumerate() {
                if ty + j > bottom {
                    break;
                }
                let m = if j == 0 { mark.as_str() } else { " " };
                let _ = write!(out, "\x1b[{};{}H{bg}{m}\x1b[0m{bg}{title_style}{}\x1b[0m", ty + j, x + 1, fit(line, tile_w.saturating_sub(1)));
            }
            if ty + 2 > bottom {
                continue;
            }
            let sub = [v.channel.as_str(), v.duration.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · ");
            let _ = write!(out, "\x1b[{};{}H{bg} {DIM}{}\x1b[0m", ty + 2, x + 1, fit(&sub, tile_w.saturating_sub(1)));
        }
        if let Some(t) = &mut self.tiles {
            t.end(out);
        }
        if loading_more {
            let _ = write!(out, "\x1b[{};{}H{DIM}loading more…\x1b[0m", rows - 1, x0 + 3);
        }
    }

    fn draw_rows(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, rows) = (usize::from(size.cols), usize::from(size.rows));

        let preview = cols >= 90 && rows >= 14;
        let pane = if preview { (cols * 2 / 5).min(64) } else { 0 };
        let list_w = cols - pane - usize::from(preview);
        let body = rows.saturating_sub(3);
        let per_page = (body / 3).max(1);
        let t = &mut self.tabs[self.tab];
        if t.selected < t.scroll {
            t.scroll = t.selected;
        }
        if t.selected >= t.scroll + per_page {
            t.scroll = t.selected + 1 - per_page;
        }
        let playing_id = self.playing.as_ref().map(|(v, _)| v.id.clone());
        if t.videos.len() < t.scroll + per_page && !t.loading && !t.dry && t.next.is_some() {
            self.want_more = Some(self.tab);
        }
        if t.videos.is_empty() {
            let msg = if t.loading {
                "loading…".to_string()
            } else if let Some(e) = &t.error {
                e.clone()
            } else if matches!(&t.feed, Feed::Search(q) if q.is_empty()) {
                "Press / to search".into()
            } else {
                String::new()
            };
            for (i, line) in wrap(&msg, list_w.saturating_sub(4), 4).iter().enumerate() {
                let _ = write!(out, "\x1b[{};3H{DIM}{line}\x1b[0m", 3 + i);
            }
        }
        for (i, v) in t.videos.iter().enumerate().skip(t.scroll).take(per_page) {
            let row = 3 + (i - t.scroll) * 3;
            // the title and the line under it (rows are 1-based here)
            self.hits.push(((row - 1) as u16, (row + 1) as u16, 0, list_w as u16, Hit::Video(i)));
            let selected = i == t.selected;
            let bg = if selected { SELECT_BG } else { "" };
            let mark = if playing_id.as_deref() == Some(&v.id) {
                format!("{ACCENT}▶ ")
            } else if selected {
                format!("{ACCENT}▌ ")
            } else {
                "  ".into()
            };
            let dur = if v.duration.is_empty() { String::new() } else { format!(" {}", v.duration) };
            let tw = list_w.saturating_sub(3 + dur.width());
            let _ = write!(out, "\x1b[{row};1H{bg}{mark}\x1b[0m{bg}\x1b[1m{}\x1b[0m{bg}{DIM}{dur} \x1b[0m", fit(&v.title, tw));
            let sub = if v.info.is_empty() { v.channel.clone() } else { format!("{} · {}", v.channel, v.info) };
            let _ = write!(out, "\x1b[{};1H{bg}  {DIM}{}\x1b[0m", row + 1, fit(&sub, list_w.saturating_sub(2)));
        }
        if t.loading && !t.videos.is_empty() {
            let _ = write!(out, "\x1b[{};3H{DIM}loading more…\x1b[0m", rows - 1);
        }

        // preview pane
        let selected = t.videos.get(t.selected).cloned();
        if preview && selected.is_some() {
            self.hits.push((1, rows.saturating_sub(1) as u16, (list_w + 1) as u16, cols as u16, Hit::Video(t.selected)));
        }
        let mut placed = false;
        if preview && let Some(v) = selected {
            let col = list_w + 2;
            let w = pane.saturating_sub(2).max(10);
            let (cw, ch) = (f32::from(self.cell.0), f32::from(self.cell.1));
            let h = ((w as f32 * cw * 9.0 / 16.0) / ch).round().max(3.0) as usize;
            let h = h.min(rows.saturating_sub(12));
            self.visible.insert(v.id.clone());
            self.thumbs.want([v.id.as_str()], true);
            let style = if self.thumb_kitty.is_some() { self.config.style } else { self.config.style.fallback() };
            if let Some(r) = self.thumbs.render(self.visible.len(), &v.id, style, w as u16, h as u16, self.cell, self.config.scale) {
                let (frame, fine) = (&r.0, r.1);
                if let (Some(layer), Some(k)) = (&frame.layer, &mut self.thumb_kitty) {
                    let (lc, lr) = if fine { (w as u16, h as u16) } else { (frame.cols, frame.layer_rows) };
                    let _ = k.place(out, layer, col as u16 - 1, 2, lc, lr, true);
                    placed = true;
                }
                if !fine {
                    frame.write_text(out, col as u16 - 1, 2);
                }
            }
            let mut row = 3 + h + 1;
            for line in wrap(&v.title, w, 3) {
                let _ = write!(out, "\x1b[{row};{col}H\x1b[1m{line}\x1b[0m");
                row += 1;
            }
            row += 1;
            let _ = write!(out, "\x1b[{row};{col}H{ACCENT}{}\x1b[0m", fit(&v.channel, w).trim_end());
            row += 1;
            for line in wrap(&[v.duration.as_str(), v.info.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · "), w, 2) {
                let _ = write!(out, "\x1b[{row};{col}H{DIM}{line}\x1b[0m");
                row += 1;
            }
        }
        if !placed
            && self.thumb_shown
            && let Some(k) = &self.thumb_kitty
        {
            k.delete(out);
        }
        self.thumb_shown = placed;
        for v in self.tabs[self.tab].videos.iter().skip(self.tabs[self.tab].scroll).take(per_page) {
            self.visible.insert(v.id.clone());
        }
    }

    fn draw_overlays(&mut self, out: &mut Vec<u8>, size: term::Size) {
        let (cols, rows) = (usize::from(size.cols), usize::from(size.rows));
        let _ = write!(out, "\x1b[{rows};1H{}\x1b[0m\x1b[K", self.status_line(cols));
        if self.input.is_some() {
            // past searches above the search line, newest nearest to it
            let list = self.search_matches();
            let w = list.iter().map(|q| q.width()).max().unwrap_or(0).max(36).min(cols.saturating_sub(4)) + 4;
            if !list.is_empty() {
                let top = rows.saturating_sub(list.len() + 2);
                let _ = write!(out, "\x1b[{};1H\x1b[48;2;30;30;38m {DIM}{}\x1b[0m", top + 1, fit("recent searches  ↑↓ pick  tab edit", w - 1));
                for (i, q) in list.iter().enumerate() {
                    let row = rows - 1 - i;
                    let picked = self.search_pick == Some(i);
                    let bg = if picked { SELECT_BG } else { "\x1b[48;2;30;30;38m" };
                    let mark = if picked { format!("{ACCENT}▌") } else { " ".into() };
                    let _ = write!(out, "\x1b[{row};1H{bg}{mark}\x1b[0m{bg} {}\x1b[0m", fit(q, w - 2));
                    self.hits.push(((row - 1) as u16, row as u16, 0, w as u16, Hit::Search(i)));
                }
            }
        }
        if let Some(list) = &self.accounts {
            let w = 50.min(cols.saturating_sub(4));
            let refused = self.accounts_error.as_deref().filter(|_| list.is_empty());
            let why = wrap(refused.unwrap_or_default(), w.saturating_sub(4), 8);
            let h = if refused.is_some() { why.len() + 4 } else { list.len().max(1) + 4 };
            let (x, y) = ((cols - w) / 2 + 1, (rows.saturating_sub(h)) / 2 + 1);
            let line = |out: &mut Vec<u8>, r: usize, text: &str, style: &str| {
                let _ = write!(out, "\x1b[{};{x}H{SELECT_BG}{style}{}\x1b[0m", y + r, fit(text, w));
            };
            line(out, 0, "", "");
            line(out, 1, "  Google account (enter: use · esc: close)", "\x1b[1m");
            if refused.is_some() {
                for (i, text) in why.iter().enumerate() {
                    line(out, 2 + i, &format!("  {text}"), "");
                }
            } else if list.is_empty() {
                line(out, 2, "  loading…", DIM);
            }
            for (i, a) in list.iter().enumerate() {
                let mark = if i == self.account_sel { "▌ " } else { "  " };
                let current = if a.slot == self.client.account() { " ●" } else { "" };
                let text = format!("{mark}{}{current}   {}", a.name, a.line);
                let style = if i == self.account_sel { ACCENT } else { "" };
                line(out, 2 + i, &text, style);
            }
            line(out, h - 2, "", "");
            line(out, h - 1, "", "");
        }
    }

    /// Video frame (when given) and the status line.
    fn draw_player(&mut self, out: &mut Vec<u8>, size: term::Size, full: bool, picture: bool) {
        let (cols, rows) = (size.cols, size.rows);
        if self.thumb_shown
            && let Some(k) = &self.thumb_kitty
        {
            k.delete(out);
            self.thumb_shown = false;
        }
        if full {
            self.clear_grid(out);
        }
        let area_rows = rows.saturating_sub(1).max(1);
        let style = if self.video_kitty.is_some() { self.config.style } else { self.config.style.fallback() };
        if full {
            self.forget_tiles(out);
            out.extend_from_slice(b"\x1b[0m\x1b[2J");
            self.bar_line = None;
        }
        if !picture && !full {
        } else if let Some(img) = &self.last_frame {
            let (vw, vh) = self.playing.as_ref().map_or(img.size, |(_, p)| (p.stream.width, p.stream.height));
            let layout = video_layout((vw, vh), style, cols, area_rows, self.cell, self.config.scale);
            let fine = layout.fine;
            // 4x mini video: the layer straight from the frame, in one pass
            // (no samples, no text cells); the samples otherwise
            let one_pass = fine && layout.style == Style::Mini;
            // drawn by the GPU already; for another layout (the window was
            // resized just now) it is no use: the next one comes at once
            let ready = img.layer.as_ref();
            let samples = (!one_pass && ready.is_none()).then(|| video_samples(&img.data, img.size, &layout));
            // plain mini is all layer, at every size
            let texty = !fine && layout.style != Style::Mini;
            if !texty && self.video_text {
                // no text here: wipe "loading…" and old letters
                if let Some(t) = &mut self.tiles {
                    t.forget(out);
                }
                out.extend_from_slice(b"\x1b[0m\x1b[2J");
                self.bar_line = None;
            }
            self.video_text = texty;
            // premultiplied BGRA when the terminal takes it (st-fast)
            let opts = underlay::Options { premultiplied: self.video_kitty.as_ref().is_some_and(|k| k.premultiplied), ..layout.opts };
            let o = &opts;
            let (lc, lr) = if fine { (cols, area_rows) } else { (o.cols, o.layer_rows.unwrap_or(o.rows).min(o.rows)) };
            // the layer is drawn straight into the memory the terminal reads
            let mut text = None;
            let size = match &samples {
                Some(s) => underlay::layer_size(s, layout.style, o),
                None => underlay::layer_size_for(layout.style, o),
            };
            match (size, &mut self.video_kitty) {
                (Some(size), Some(k)) if ready.is_some() => {
                    let layer = ready.expect("asked above");
                    let r = &layer.letters().recipe;
                    if (r.width, r.height) == size && layer.letters().at == (layout.fit.0, layout.fit.1) && k.place_ready(out, size, 0, 0, lc, lr, true, layer.buffer()).is_ok() {
                        self.video_unanswered = self.video_unanswered.saturating_add(1);
                        self.video_sent_at = Instant::now();
                        self.video_shown = true;
                    }
                }
                (Some(size), Some(k)) => {
                    if k
                        // into one of a few buffers made once: it holds an old
                        // picture, which the drawing replaces whole
                        .place_over(out, size, 0, 0, lc, lr, true, |buf| match &samples {
                            Some(s) => text = Some(underlay::render_samples_over(s, layout.style, o, buf)),
                            None => {
                                let (ox, oy, _, _) = layout.fit;
                                underlay::render_yuv420_layer(&img.data, img.size, (ox, oy), layout.style, o, buf);
                            }
                        })
                        .is_ok()
                    {
                        self.video_unanswered = self.video_unanswered.saturating_add(1);
                        self.video_sent_at = Instant::now();
                    }
                    self.video_shown = true;
                }
                (None, Some(k)) if self.video_shown => {
                    k.delete(out);
                    self.video_shown = false;
                }
                _ => {}
            }
            // the text over a layer of the GPU's
            if let Some(planes) = ready.filter(|_| texty).and_then(|l| l.picture()) {
                underlay::render_text(&video_samples(&planes, img.size, &layout), layout.style).write_text(out, 0, 0);
            }
            if let Some(samples) = samples.as_ref().filter(|_| texty) {
                let frame = text.unwrap_or_else(|| underlay::render_samples(samples, layout.style, o));
                frame.write_text(out, 0, 0);
            }
        } else if full {
            let msg = match &self.playing {
                Some((_, p)) if !p.has_video() => "(no picture)",
                _ => "loading…",
            };
            self.video_text = true;
            let _ = write!(out, "\x1b[{};{}H{DIM}{msg}\x1b[0m", area_rows / 2 + 1, (cols as usize).saturating_sub(msg.len()) / 2 + 1);
        }
        let line = self.player_bar(usize::from(cols));
        if self.bar_line.as_deref() != Some(line.as_str()) {
            let _ = write!(out, "\x1b[{rows};1H\x1b[0m{line}\x1b[0m\x1b[K");
            self.bar_line = Some(line);
        }
        let (_, from, width) = self.timeline.get();
        self.timeline.set((rows.saturating_sub(1), from, width));
        self.hits.clear();
        self.hits.push((0, rows.saturating_sub(1), 0, cols, Hit::Picture));
    }

    /// The tallest stream worth fetching: the `quality` setting, or less when
    /// the picture drawn at this window size and scale has fewer pixels. A
    /// taller stream is scaled down to the same picture, so it only costs
    /// decoding (1080p60 is ~2 cores on a laptop CPU, 720p60 ~1). Never below
    /// 480p: low streams are compressed hard; and not below 720p while 60 fps
    /// would be shown (`player::lowest_height`).
    fn stream_quality(&self) -> u32 {
        self.shown_quality().min(self.config.quality)
    }

    /// The lowest stream that covers the picture as it is drawn now: nothing
    /// above it changes what is seen.
    fn shown_quality(&self) -> u32 {
        let ceiling = QUALITIES[QUALITIES.len() - 1];
        let Ok(size) = term::size() else { return ceiling };
        let style = if self.video_kitty.is_some() { self.config.style } else { self.config.style.fallback() };
        let rows = size.rows.saturating_sub(1).max(1);
        // a 16:9 picture: what most videos are
        let layout = video_layout((1920, 1080), style, size.cols, rows, self.cell, self.config.scale);
        let (_, _, w, h) = layout.fit;
        let need = (h as u32).max(w as u32 * 9 / 16);
        let lowest = player::lowest_height();
        QUALITIES.into_iter().filter(|q| *q >= lowest).find(|q| *q >= need).unwrap_or(ceiling)
    }

    /// What the decoder should output: the full picture for the image style,
    /// otherwise just underlay's sample grid (2x4 per cell), so nothing larger
    /// than needed is decoded, piped or resized.
    fn frame_size(&self, size: term::Size) -> Option<WantedFrame> {
        let (_, p) = self.playing.as_ref()?;
        let (vw, vh) = (p.stream.width as f32, p.stream.height as f32);
        if vw < 2.0 || vh < 2.0 {
            return None;
        }
        let style = if self.video_kitty.is_some() { self.config.style } else { self.config.style.fallback() };
        let rows = size.rows.saturating_sub(1).max(1);
        let layout = video_layout((p.stream.width, p.stream.height), style, size.cols, rows, self.cell, self.config.scale);
        let (x, y, w, h) = layout.fit;
        let frame = (w as u32, h as u32);
        // a terminal that takes the letters as the GPU draws them
        let takes = self.video_kitty.as_ref().is_some_and(|k| k.premultiplied && k.transfer == underlay::kitty::Transfer::Shared);
        let letters = takes.then(|| {
            // worked out once for a layout, not for every picture
            let key = (frame, (x, y), layout.style, (layout.opts.cols, layout.opts.rows, layout.opts.cell));
            let mut last = self.letters.borrow_mut();
            if last.as_ref().is_none_or(|(k, _)| *k != key) {
                let opts = underlay::Options { premultiplied: true, ..layout.opts };
                let made = underlay::yuv420_recipe(frame, (x, y), layout.style, &opts)
                    .map(|recipe| Arc::new(player::Letters { recipe, at: (x, y), samples: !layout.fine && layout.style != Style::Mini, apart: self.apart }));
                *last = Some((key, made));
            }
            last.as_ref().and_then(|(_, made)| made.clone())
        });
        let letters = letters.flatten();
        Some((frame, letters))
    }

    fn player_bar(&self, cols: usize) -> String {
        self.timeline.set((0, 0, 0));
        if self.input.is_some() || self.resolving.is_some() || self.status.as_ref().is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(3)) {
            return self.status_line(cols);
        }
        let Some((v, p)) = &self.playing else { return self.status_line(cols) };
        let clock = p.clock();
        let icon = if p.paused() {
            "❚❚"
        } else if p.buffering() {
            "…"
        } else {
            "▶"
        };
        let time = if p.stream.live {
            format!("{} live", now_secs(clock))
        } else {
            format!("{} / {}", now_secs(clock), now_secs(p.stream.duration))
        };
        let mode = match self.config.at_end {
            config::AtEnd::Repeat => "  ⟳ loop",
            config::AtEnd::Next => "",
            config::AtEnd::Stop => "  ■ stop at end",
        };
        let info = format!(" {time}  vol {:.0}%{mode}", self.config.volume * 100.0);
        // keys, most wanted first: as many as fit are shown
        let quality = format!("{}p", p.stream.height);
        let scale = format!("{}x", self.config.scale);
        let hints: [(&str, &str); 14] = [
            ("space", "pause"),
            ("←→", "5s"),
            ("↑↓", "1m"),
            ("p n", "prev next"),
            ("l", "loop"),
            ("+-", "vol"),
            ("m", "mute"),
            ("esc", "list"),
            ("r", &quality),
            ("z", &scale),
            ("g", self.config.style.name()),
            ("e", "at end"),
            ("s", if self.config.sponsorblock { "sponsorblock" } else { "sponsorblock off" }),
            ("q", "stop"),
        ];
        // one column spare: a character in the last cell can scroll the screen
        let fixed = 1 + icon.width() + 1 + 1 + info.width() + 1;
        let avail = cols.saturating_sub(fixed);
        // a short timeline: a sixth of the line, 10 to 40 cells
        let bar_w = (cols / 6).clamp(10, 40).min(avail);
        let after_bar = avail - bar_w;
        // the title keeps up to a third of the line before keys take the rest
        let want_title = columns(&v.title);
        let mut title_w = want_title.min((cols / 3).max(16)).min(after_bar);
        let mut keys = String::new();
        let mut keys_w = 0;
        for (k, what) in hints {
            let w = 2 + k.width() + 1 + what.width();
            if title_w + 1 + keys_w + w > after_bar {
                break;
            }
            keys.push_str(&format!("  {DIM}{k}\x1b[0m {what}"));
            keys_w += w;
        }
        // room left over: the rest of a long title
        title_w = want_title.min(after_bar.saturating_sub(keys_w + usize::from(keys_w > 0)));
        let progress = if p.stream.duration > 0.0 { (clock / p.stream.duration).clamp(0.0, 1.0) } else { 0.0 };
        let filled = (progress * bar_w as f64).round() as usize;
        let bar_from = 1 + icon.width() + 1 + title_w + 1;
        self.timeline.set((0, bar_from as u16, bar_w as u16));
        format!(
            " {ACCENT}{icon}\x1b[0m {} {ACCENT}{}{DIM}{}\x1b[0m{info}{keys}",
            fit(&v.title, title_w),
            "━".repeat(filled),
            "─".repeat(bar_w.saturating_sub(filled)),
        )
    }
}

/// Draw `img` over `cols` x `rows` cells. With `scale` above 1 the mini-ASCII
/// styles draw their layer alone on a finer grid (smaller characters); the
/// result's layer then covers `cols` x `rows` and its text is not used.
/// A still picture (thumbnails) in `style`; mini styles drawn `scale` times finer.
pub fn art(img: &RgbaImage, style: Style, cols: u16, rows: u16, cell: (u16, u16), scale: f32) -> (underlay::Frame, bool) {
    let mini = matches!(style, Style::OverMini | Style::EdgeMini | Style::Mini);
    if scale > 1.01 && mini {
        let (fine_cols, fine_rows, fine_cell) = fine_grid(cols, rows, cell, scale);
        let mut opts = Options::new(fine_cols, fine_rows, fine_cell);
        opts.max_layer_pixels = 4_000_000;
        return (underlay::render(img, Style::Mini, &opts), true);
    }
    let mut opts = Options::new(cols, rows, cell);
    opts.max_layer_pixels = 2_000_000;
    (underlay::render(img, style, &opts), false)
}

/// How the video maps onto underlay's sample grid (2x4 samples per cell).
struct Layout {
    style: Style,
    opts: Options,
    /// Drawn on a grid finer than the terminal's: a layer only, no text.
    fine: bool,
    /// The sample grid, across and down.
    grid: (usize, usize),
    /// Where the picture sits in it: left, top, width, height, in samples.
    fit: (usize, usize, usize, usize),
}

/// Mini styles with `scale` > 1 are drawn as plain mini on a grid `scale` times
/// finer. The decoder is asked for exactly `fit`'s size, so a frame goes into
/// the samples as it is: no resizing per frame. Samples are not square, so the
/// fit uses the real cell size to keep the picture's shape.
/// The grid of small cells for `scale` times finer letters over `cols` x
/// `rows` cells of `cell` pixels. A small cell is a whole number of pixels,
/// at least 2 x 4, so it is seldom exactly the cell divided by the scale;
/// `scale` times the cells would then make a layer larger or smaller than
/// its place in the window, and the terminal would resample every frame
/// (slow, and it blurs the letters' pixel rows into bands). The grid is as
/// many small cells as fit that place: the layer is shown pixel for pixel.
fn fine_grid(cols: u16, rows: u16, cell: (u16, u16), scale: f32) -> (u16, u16, (u16, u16)) {
    let fine_cell = (
        ((f32::from(cell.0) / scale).round() as u16).max(2),
        ((f32::from(cell.1) / scale).round() as u16).max(4),
    );
    let fit = |n: u16, cell: u16, fine: u16| {
        let room = (u32::from(n) * u32::from(cell.max(1)) + u32::from(fine) / 2) / u32::from(fine);
        room.clamp(1, u32::from(u16::MAX)) as u16
    };
    (fit(cols, cell.0, fine_cell.0), fit(rows, cell.1, fine_cell.1), fine_cell)
}

fn video_layout(video: (u32, u32), style: Style, cols: u16, rows: u16, cell: (u16, u16), scale: f32) -> Layout {
    let mini = matches!(style, Style::OverMini | Style::EdgeMini | Style::Mini);
    let (style, gcols, grows, gcell, fine) = if scale > 1.01 && mini {
        let (fine_cols, fine_rows, fine_cell) = fine_grid(cols, rows, cell, scale);
        (Style::Mini, fine_cols, fine_rows, fine_cell, true)
    } else {
        (style, cols, rows, cell, false)
    };
    let mut opts = Options::new(gcols, grows, gcell);
    // letters as large as a 2560 x 1440 window: a smaller layer is enlarged by
    // the terminal, which costs far more than drawing all of it (1x there: a
    // whole core)
    opts.max_layer_pixels = if mini { 4_000_000 } else { 2_000_000 };
    let (sw, sh) = (usize::from(gcols) * 2, usize::from(grows) * 4);
    let area = (f32::from(cols) * f32::from(cell.0.max(1)), f32::from(rows) * f32::from(cell.1.max(1)));
    let (vw, vh) = (video.0.max(1) as f32, video.1.max(1) as f32);
    let k = (area.0 / vw).min(area.1 / vh);
    let fw = ((vw * k * sw as f32 / area.0).round() as usize).clamp(1, sw);
    let fh = ((vh * k * sh as f32 / area.1).round() as usize).clamp(1, sh);
    // an even height on an even row: underlay's one-pass video path needs a
    // letter's two samples to be one chroma row, and the other path costs
    // many times more (0.7 of a core against 0.04 for a 752 x 423 picture)
    let fh = if fh > 2 { fh & !1 } else { fh };
    Layout { style, opts, fine, grid: (sw, sh), fit: ((sw - fw) / 2, ((sh - fh) / 2) & !1, fw, fh) }
}

/// One video frame as samples of the layout's grid. The decoder delivers the
/// fit's size; a frame of the old size while it restarts after a resize is
/// placed as it is for that moment.
fn video_samples(planes: &[u8], size: (u32, u32), l: &Layout) -> underlay::Samples {
    let (sw, sh) = l.grid;
    let (ox, oy, _, _) = l.fit;
    underlay::Samples::from_yuv420(planes, size.0, size.1, sw / 2, sh / 4, ox, oy)
}

fn open_in_browser(url: &str) {
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

const HELP: &str = "yt — a light terminal YouTube player

usage: yt [options] [search words | video link]

options:
  --cookies PATH   browser profile folder or cookies.txt to sign in with
                   (default: the Firefox/Zen/LibreWolf profile signed in to YouTube)
  --no-login       browse without your account
  --update         install the newest release in place of this one
  -h, --help       this text

a link with a time (?t=90, &t=1m30s) starts there.

needs yt-dlp and ffmpeg. Settings: ~/.config/ytcli/config
(resume = on: a video left in the middle goes on from there next time)";

/// Set by SIGHUP (the terminal closed) or SIGTERM: leave the main loop so the
/// normal clean-up runs (decoders stopped, shared memory pictures unlinked).
static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_stop_signal(_: libc::c_int) {
    STOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Append a failure to `~/.cache/ytcli/errors.log` (cut back to its last
/// half once past 64 KiB).
fn log_error(id: &str, why: &str) -> bool {
    use std::io::Write as _;
    let dir = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
        .map(|d| d.join("ytcli"));
    let Some(dir) = dir else { return false };
    let path = dir.join("errors.log");
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    if let Ok(old) = std::fs::read(&path)
        && old.len() > 64 << 10
    {
        let _ = std::fs::write(&path, &old[old.len() / 2..]);
    }
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let line = format!("{when} {id} yt {}: {}\n", env!("CARGO_PKG_VERSION"), why.replace('\n', " "));
    std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| f.write_all(line.as_bytes())).is_ok()
}

/// A release archive carries ffmpeg, yt-dlp and deno in `yt-tools` beside
/// the program: put that folder first on PATH, so they are the ones used
/// (yt-dlp finds deno there too) whatever the system has or lacks. The
/// program's own path is the real file's, so a link to `yt` elsewhere works.
fn use_bundled_tools() {
    let Some(tools) = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("yt-tools"))) else { return };
    if !tools.is_dir() {
        return;
    }
    let mut paths = vec![tools];
    paths.extend(std::env::var_os("PATH").iter().flat_map(std::env::split_paths));
    if let Ok(joined) = std::env::join_paths(paths) {
        // SAFETY: the first thing main does; no other thread exists yet.
        unsafe { std::env::set_var("PATH", joined) };
    }
}

fn main() {
    use_bundled_tools();
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        let handler = on_stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGHUP, handler);
        libc::signal(libc::SIGTERM, handler);
    }
    // pictures of earlier runs that were killed would stay in RAM until reboot
    underlay::kitty::remove_stale();
    // Every frame allocates ~20 MB of samples and a 12 MB layer and frees them.
    // glibc would keep that memory in per-thread arenas and a heap whose mmap
    // threshold grows with each big free (~20 MB more resident): one arena,
    // and big blocks always mapped, so they go back to the system at once.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only changes malloc parameters; called before any thread starts.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
    }
    let mut config = Config::load();
    player::BATTERY_FPS.store(config.battery_fps, std::sync::atomic::Ordering::Relaxed);
    let mut words = Vec::new();
    let mut no_login = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return;
            }
            "--cookies" => config.cookies = args.next().map(PathBuf::from),
            "--no-login" => no_login = true,
            "--update" => {
                if let Err(e) = update::run() {
                    eprintln!("yt: {e}");
                    std::process::exit(1);
                }
                return;
            }
            _ => words.push(a),
        }
    }
    if !rustix::termios::isatty(io::stdin()) || !rustix::termios::isatty(io::stdout()) {
        eprintln!("yt: needs a terminal");
        std::process::exit(2);
    }
    if let Err(e) = run(config, !no_login, words.join(" ")) {
        eprintln!("yt: {e}");
        std::process::exit(1);
    }
}

fn not_signed_in(why: &str) -> String {
    if why == "--no-login" {
        return "Not signed in (started with --no-login)".into();
    }
    format!("Not signed in: {why}. Sign in to YouTube in Firefox or Zen (or put a cookies.txt in ~/.config/ytcli/), then press r")
}

fn run(config: Config, may_login: bool, start: String) -> io::Result<()> {
    let explicit = config.cookies.clone();
    let reload = move || if may_login { cookies::load(explicit.as_deref(), &config::dir()).ok() } else { None };
    let (jar, login_missing) = match cookies::load(config.cookies.as_deref(), &config::dir()) {
        _ if !may_login => (None, "--no-login".to_string()),
        Ok(jar) => (Some(jar), String::new()),
        Err(why) => (None, why),
    };
    let saved = term::saved_mode()?;
    std::panic::set_hook(Box::new(move |info| {
        let _ = io::stdout().write_all(termio::MOUSE_OFF);
        let _ = io::stdout().flush();
        term::restore(&saved);
        eprintln!("{info}");
    }));
    let screen = term::Screen::enter()?;
    {
        let mut o = io::stdout();
        o.write_all(termio::MOUSE_ON)?;
        o.flush()?;
    }
    let caps = termio::probe();
    let stopped = config::Positions::load(config.resume);
    let mut input = termio::Input::default();
    // YT_GRAPHICS=none|direct|zlib|shm overrides what the terminal reported
    let transfer = match std::env::var("YT_GRAPHICS").ok().as_deref() {
        Some("none") => None,
        Some("direct") => Some(underlay::kitty::Transfer::Direct),
        Some("zlib") => Some(underlay::kitty::Transfer::Zlib),
        Some("shm") => Some(underlay::kitty::Transfer::Shared),
        _ => caps.transfer,
    };
    let (tx, rx) = channel();
    let cookie_file = Some(cookies::private_dir().join(format!("ytcli-{}.cookies", std::process::id())));
    let size = term::size()?;
    let mut client = Client::new(jar, reload);
    client.set_account(config.account);
    let thumb_cache = thumbs::Thumbs::new(&client);
    let mut app = App {
        config,
        client,
        tabs: vec![
            Tab::new(Feed::Home),
            Tab::new(Feed::Subscriptions),
            Tab::new(Feed::Search(String::new())),
            Tab::new(Feed::History),
            Tab::new(Feed::Later),
        ],
        tab: 0,
        view: View::List,
        input: None,
        tx,
        rx,
        playing: None,
        resolving: None,
        carry: Carry::default(),
        thumbs: thumb_cache,
        visible: HashSet::new(),
        hits: Vec::new(),
        channels: Vec::new(),
        channels_loading: false,
        channels_loaded: false,
        channels_error: None,
        chan_sel: 0,
        chan_scroll: 0,
        chan_videos: false,
        chan_tabs: HashMap::new(),
        chan_moved: None,
        chan_split: 0,
        prefetch: std::collections::VecDeque::new(),
        searches: config::searches(),
        search_pick: None,
        timeline: std::cell::Cell::new((0, 0, 0)),
        loop_from: None,
        transfer,
        tiles: transfer.map(tiles::Tiles::new),
        grid_cols: 1,
        rows: size.rows,
        want_more: None,
        accounts: None,
        account_sel: 0,
        accounts_error: None,
        login_missing,
        may_login,
        account_name: None,
        status: None,
        cell: std::env::var("YT_CELL").ok().and_then(|v| { let (a, b) = v.split_once('x')?; Some((a.parse().ok()?, b.parse().ok()?)) }).or(caps.cell).or(size.cell).unwrap_or((8, 16)),
        video_kitty: transfer.map(|t| {
            let mut k = Kitty::new(t, VIDEO_ID);
            k.ask_replies(true);
            // YT_PREMULTIPLIED=0 sends RGBA even to a terminal that takes more
            k.premultiplied = caps.premultiplied && t == underlay::kitty::Transfer::Shared && std::env::var("YT_PREMULTIPLIED").as_deref() != Ok("0");
            k
        }),
        thumb_kitty: transfer.map(|t| Kitty::new(t, THUMB_ID)),
        thumb_shown: false,
        video_shown: false,
        video_unanswered: 0,
        video_sent_at: Instant::now(),
        picture_pending: false,
        video_answers: false,
        video_pacing: true,
        video_text: false,
        last_frame: None,
        replaced: Default::default(),
        apart: caps.apart,
        letters: Default::default(),
        bar_line: None,
        refetched: (String::new(), 0),
        blanked: String::new(),
        stopped,
        streams: Vec::new(),
        segments: (String::new(), Vec::new()),
        from_tab: None,
        cookie_file,
        muted_from: None,
        dirty: true,
        quit: false,
    };
    if let Some(id) = yt::video_id(&start) {
        let v = Video { id: id.clone(), title: id, ..Video::default() };
        app.play(v, yt::start_time(&start));
        app.load(0, false);
    } else if !start.trim().is_empty() {
        app.tab = 2;
        app.tabs[2] = Tab::new(Feed::Search(start.trim().to_string()));
        app.load(2, false);
    } else {
        app.load(0, false);
    }
    // History in the background too: its list, then its pictures (queued
    // behind what is on screen), are there before the tab is opened
    if app.client.jar().is_some() {
        app.load(3, false);
    }
    app.fetch_accounts();
    if app.client.jar().is_none() && !app.tabs.is_empty() {
        app.say(not_signed_in(&app.login_missing.clone()));
    }

    let mut stdout = io::stdout().lock();
    let mut last_size = size;
    let mut last_second = u64::MAX;
    let mut last_view = app.view;
    while !app.quit && !STOP.load(std::sync::atomic::Ordering::Relaxed) {
        // a terminal that is gone (closed, hung up) ends the loop like `q`:
        // the settings are still saved and the login file removed
        let Ok(size) = term::size() else { break };
        if size != last_size {
            last_size = size;
            // a font made larger or smaller changes the cells, not only
            // how many there are: the size asked for at the start (caps)
            // no longer holds, the window's own figures do
            if let Some(c) = size.cell
                && std::env::var_os("YT_CELL").is_none()
            {
                app.cell = c;
            }
            app.dirty = true;
        }
        while let Ok(msg) = app.rx.try_recv() {
            app.handle(msg);
        }
        app.pump_prefetch();
        // the channel selection rested: its videos
        if app.chan_moved.is_some_and(|t| t.elapsed() >= CHANNEL_REST) && app.channel_view() {
            app.chan_moved = None;
            app.channel_tab();
            app.dirty = true;
        }
        app.rows = size.rows;
        app.skip_segment();
        let tick = app.playing.as_mut().map_or(player::Tick::Playing, |(_, p)| p.tick());
        // refusals count only in a row: sound from the new URLs clears them
        if app.refetched.1 > 0
            && let Some((v, p)) = &app.playing
            && v.id == app.refetched.0
            && p.healthy()
        {
            app.refetched.1 = 0;
        }
        if tick == player::Tick::Refused
            && let Some((video, p)) = app.playing.take()
        {
            // URLs expire (hours of pause) or come back 403 now and then:
            // fresh ones at the same spot, four times in a row at most; the
            // player API twice (each with a new visitor id), then the whole
            // yt-dlp
            let tries = if app.refetched.0 == video.id { app.refetched.1 + 1 } else { 1 };
            app.streams.retain(|(id, _, _)| *id != video.id);
            app.refetched = (video.id.clone(), tries);
            streams::forget_visitor();
            app.last_frame = None;
            let why = p.last_error();
            if tries <= 4 {
                let at = p.clock();
                let carry = Carry { paused: p.paused(), listening: app.view == View::List };
                drop(p);
                app.say(format!("YouTube refused the stream, getting a new one ({tries}/4)…"));
                app.play_with(video, at, tries >= 3);
                app.carry = carry;
            } else {
                app.view = View::List;
                app.stopped.put(&video.id, p.clock());
                // only an HTTP answer is YouTube refusing; a lookup, TLS or
                // connection failure is the network between here and it
                let head = if why.is_empty() || player::server_refused(&why) {
                    "YouTube refused this stream 4 times in a row"
                } else {
                    "Could not download this stream 4 times in a row"
                };
                let what = format!("{head}{}", if why.is_empty() { String::new() } else { format!(" (ffmpeg: {why})") });
                let logged = log_error(&video.id, &what);
                app.say(if logged { format!("{what}  (all of it: ~/.cache/ytcli/errors.log)") } else { what });
            }
        }
        // the picture alone fails: new URLs once, then the sound goes on
        if tick == player::Tick::NoPicture
            && let Some((video, p)) = &mut app.playing
        {
            if app.blanked == video.id {
                p.set_video(false);
                app.say("no picture for this video (refused or not decodable); the sound goes on");
            } else {
                app.blanked = video.id.clone();
                let (video, at, carry) = (video.clone(), p.clock(), Carry { paused: p.paused(), listening: app.view == View::List });
                app.streams.retain(|(id, _, _)| *id != video.id);
                streams::forget_visitor();
                app.playing = None;
                app.last_frame = None;
                app.say("no picture from the stream, getting a new one…");
                app.play_with(video, at, true);
                app.carry = carry;
            }
        }
        if tick == player::Tick::Ended {
            app.finished();
        }
        if app.view != last_view {
            last_view = app.view;
            app.dirty = true;
        }
        if size.cols < 20 || size.rows < 5 {
            for e in input.events(Duration::from_millis(250)) {
                app.event(e);
            }
            continue;
        }
        let mut out = Vec::with_capacity(64 * 1024);
        let arrived = app.thumbs.poll();
        if app.view == View::List && arrived.iter().any(|id| app.visible.contains(id)) {
            app.dirty = true;
        }
        let mut wait = Duration::from_millis(if app.resolving.is_some() { 60 } else { 250 });
        match app.view {
            View::List => {
                app.replaced.clear();
                let second = app.playing.as_ref().map_or(0, |(_, p)| p.clock() as u64);
                if second != last_second {
                    last_second = second;
                    if !app.dirty {
                        let cols = usize::from(size.cols);
                        let _ = write!(out, "\x1b[{};1H\x1b[0m{}", size.rows, app.status_line(cols));
                    }
                }
                if app.status.as_ref().is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4) && at.elapsed() < Duration::from_secs(5)) {
                    app.dirty = true;
                }
                if app.dirty {
                    app.dirty = false;
                    out.extend_from_slice(b"\x1b[?2026h");
                    app.draw_list(&mut out, size);
                    out.extend_from_slice(b"\x1b[?2026l");
                    if let Some(tab) = app.want_more.take() {
                        app.load(tab, true);
                    }
                }
            }
            View::Player => {
                let mut new_frame = false;
                let mut bar = false;
                let wanted = app.frame_size(size);
                if let Some((_, p)) = &mut app.playing {
                    if let Some((w, letters)) = wanted {
                        p.set_frame_size(w, letters);
                    }
                    let (due, _) = p.due_frame();
                    if let Some(f) = due {
                        // the same picture as the one shown (a still scene, a
                        // slide): nothing to draw or send. Compared as bytes,
                        // which stops at the first difference in moving video.
                        let same = app.last_frame.as_ref().is_some_and(|l| {
                            l.size == f.size
                                && match (&l.layer, &f.layer) {
                                    (None, None) => l.data == f.data,
                                    (Some(a), Some(b)) => a.letters() == b.letters() && a.buffer().rows().eq(b.buffer().rows()),
                                    _ => false,
                                }
                        });
                        if same {
                            p.recycle(f.data);
                        } else {
                            match app.last_frame.take() {
                                Some(old) if old.layer.is_some() => app.replaced.push_back(old),
                                Some(old) => p.recycle(old.data),
                                None => {}
                            }
                            // (one by one once they are drawn here again)
                            if app.replaced.len() > 2 || f.layer.is_none() {
                                app.replaced.pop_front();
                            }
                            app.last_frame = Some(f);
                            new_frame = true;
                        }
                    }
                    let second = p.clock() as u64;
                    if second != last_second {
                        last_second = second;
                        bar = true;
                    }
                }
                // a message gives way to the video's line after 3 s, paused
                // or not (when paused nothing else redraws it)
                if app.status.as_ref().is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(3)) {
                    app.status = None;
                    bar = true;
                }
                // at most UNANSWERED pictures on their way; a terminal that
                // never answers is trusted again after ANSWER_WAIT
                let waiting = app.video_pacing && app.video_unanswered >= UNANSWERED;
                let busy = waiting && app.video_sent_at.elapsed() < ANSWER_WAIT;
                if waiting && !busy {
                    app.video_unanswered = 0;
                    app.video_pacing = app.video_answers;
                }
                let want = new_frame || app.picture_pending;
                app.picture_pending = want && busy;
                let picture = want && !busy;
                if picture || app.dirty || bar {
                    let full = app.dirty;
                    app.dirty = false;
                    out.extend_from_slice(b"\x1b[?2026h");
                    app.draw_player(&mut out, size, full, picture);
                    out.extend_from_slice(b"\x1b[?2026l");
                }
                // asked after drawing: a frame takes milliseconds to draw
                if let Some((_, p)) = &mut app.playing {
                    wait = match p.next_frame_at() {
                        // the answer wakes the loop; this is only the fallback
                        _ if app.picture_pending => ANSWER_WAIT.saturating_sub(app.video_sent_at.elapsed()),
                        _ if p.paused() => Duration::from_millis(250),
                        Some(pts) => Duration::from_secs_f64((pts - p.video_clock()).clamp(0.001, 0.05)),
                        None => Duration::from_millis(10),
                    };
                }
            }
        }
        if !out.is_empty() && stdout.write_all(&out).and_then(|()| stdout.flush()).is_err() {
            break;
        }
        for e in input.events(wait) {
            app.event(e);
        }
    }
    let mut out = termio::MOUSE_OFF.to_vec();
    underlay::kitty::delete_all(&mut out);
    let _ = stdout.write_all(&out).and_then(|()| stdout.flush());
    drop(stdout);
    app.leave();
    app.playing = None;
    app.config.volume = app.muted_from.unwrap_or(app.config.volume);
    app.config.save();
    // login files of fetches still under way
    if let Ok(files) = std::fs::read_dir(cookies::private_dir()) {
        let ours = format!("ytcli-{}.", std::process::id());
        for f in files.flatten().filter(|f| f.file_name().to_string_lossy().starts_with(&ours)) {
            let _ = std::fs::remove_file(f.path());
        }
    }
    drop(screen);
    Ok(())
}

#[cfg(test)]
mod text_tests {
    use super::{fit, tail, wrap};
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn emoji_shown_as_pictures_take_two_columns() {
        // a heart and U+FE0F: one column by itself, two as an emoji
        let s = "\u{2764}\u{fe0f}\u{2764}\u{fe0f}\u{2764}\u{fe0f}";
        for width in 1..9 {
            assert!(fit(s, width).width() == width, "{width}: {:?}", fit(s, width));
        }
    }

    #[test]
    fn a_long_search_shows_its_end() {
        assert_eq!(tail("abcdef", 4), "cdef");
        assert_eq!(tail("abc", 4), "abc");
        assert_eq!(tail("日本語", 3), "語");
        assert_eq!(tail("abc", 0), "");
    }

    #[test]
    fn a_title_without_spaces_goes_on_the_next_line() {
        let lines = wrap("日本語のとても長いタイトルです", 10, 3);
        assert_eq!(lines, ["日本語のと", "ても長いタ", "イトルです"]);
        assert_eq!(wrap("a bb ccc", 4, 3), ["a bb", "ccc"]);
        assert_eq!(wrap("ab cdefghij", 4, 3), ["ab", "cdef", "ghij"]);
    }
}

#[cfg(test)]
mod fine_grid_tests {
    use super::fine_grid;

    #[test]
    fn large_cells_keep_the_grid_asked_for() {
        // 20 x 40 cells, 5x finer: 4 x 8 small cells tile each cell exactly
        assert_eq!(fine_grid(100, 30, (20, 40), 5.0), (500, 150, (4, 8)));
        assert_eq!(fine_grid(100, 30, (10, 20), 2.0), (200, 60, (5, 10)));
    }

    #[test]
    fn small_cells_get_a_grid_that_fits_the_window() {
        // 8 x 17 cells cannot be 5x finer than 2 x 4: 91 x 24 cells are
        // 728 x 408 pixels, so 364 x 102 small cells
        assert_eq!(fine_grid(91, 24, (8, 17), 5.0), (364, 102, (2, 4)));
        // 7 x 16: 102 x 26 cells are 714 x 416 pixels
        assert_eq!(fine_grid(102, 26, (7, 16), 5.0), (357, 104, (2, 4)));
        // a small cell rounded up or down misses as well: 10 cells of 8 x 16
        // pixels hold 27 x 32 small cells of 3 x 5
        assert_eq!(fine_grid(10, 10, (8, 16), 3.0), (27, 32, (3, 5)));
        // 10 x 22 cells: 72 x 20 of them are 720 x 440 pixels
        assert_eq!(fine_grid(72, 20, (10, 22), 5.0), (360, 110, (2, 4)));
    }
}
