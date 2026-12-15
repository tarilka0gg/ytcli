//! Thumbnails: fetched in parallel as soon as a page arrives, kept on disk
//! (`~/.cache/ytcli/thumbs`, two weeks), decoded and drawn only when shown.

use crate::yt::Client;
use image::RgbaImage;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};
use underlay::{Frame, Style};

const WORKERS: usize = 6;
const KEEP_ON_DISK: Duration = Duration::from_secs(14 * 24 * 3600);
const DECODED_MAX: usize = 96;
const RENDERED_MAX: usize = 160;

type Queue = Arc<(Mutex<VecDeque<String>>, Condvar)>;

#[derive(Clone, PartialEq, Eq, Hash)]
struct RenderKey {
    id: String,
    cols: u16,
    rows: u16,
    style: Style,
    scale: u32,
    cell: (u16, u16),
}

pub struct Thumbs {
    jpeg: HashMap<String, Arc<Vec<u8>>>,
    failed: HashSet<String>,
    asked: HashSet<String>,
    queue: Queue,
    results: Receiver<(String, Option<Vec<u8>>)>,
    decoded: HashMap<String, Arc<RgbaImage>>,
    rendered: HashMap<RenderKey, Arc<(Frame, bool)>>,
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("ytcli")
        .join("thumbs")
}

fn valid_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn worker(client: Client, queue: Queue, tx: Sender<(String, Option<Vec<u8>>)>) {
    let dir = cache_dir();
    loop {
        let id = {
            let (lock, cv) = &*queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(id) = q.pop_front() {
                    break id;
                }
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let path = dir.join(format!("{id}.jpg"));
        let bytes = std::fs::read(&path).ok().filter(|b| !b.is_empty()).or_else(|| {
            let url = format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg");
            let bytes = client.get_bytes(&url).ok()?;
            let _ = std::fs::write(&path, &bytes);
            Some(bytes)
        });
        if tx.send((id, bytes)).is_err() {
            return;
        }
    }
}

impl Thumbs {
    pub fn new(client: &Client) -> Thumbs {
        let dir = cache_dir();
        let _ = std::fs::create_dir_all(&dir);
        // forget old pictures
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let now = SystemTime::now();
            for e in entries.flatten() {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age > KEEP_ON_DISK);
                if old {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let queue: Queue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let (tx, results) = channel();
        for _ in 0..WORKERS {
            let (c, q, t) = (client.clone(), Arc::clone(&queue), tx.clone());
            std::thread::spawn(move || worker(c, q, t));
        }
        Thumbs {
            jpeg: HashMap::new(),
            failed: HashSet::new(),
            asked: HashSet::new(),
            queue,
            results,
            decoded: HashMap::new(),
            rendered: HashMap::new(),
        }
    }

    /// Queue pictures; `now` puts them ahead of everything else (on screen).
    pub fn want<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>, now: bool) {
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = false;
        let mut urgent = Vec::new();
        for id in ids {
            if self.jpeg.contains_key(id) || self.failed.contains(id) || !valid_id(id) {
                continue;
            }
            if now {
                urgent.push(id.to_string());
            } else if self.asked.insert(id.to_string()) {
                q.push_back(id.to_string());
                added = true;
            }
        }
        for id in urgent.into_iter().rev() {
            if let Some(i) = q.iter().position(|x| *x == id) {
                q.remove(i);
            } else if !self.asked.insert(id.clone()) {
                continue; // being fetched right now
            }
            q.push_front(id);
            added = true;
        }
        if added {
            cv.notify_all();
        }
    }

    /// Take finished downloads; returns the ids that arrived.
    pub fn poll(&mut self) -> Vec<String> {
        let mut arrived = Vec::new();
        while let Ok((id, bytes)) = self.results.try_recv() {
            match bytes {
                Some(b) => {
                    self.jpeg.insert(id.clone(), Arc::new(b));
                }
                None => {
                    self.failed.insert(id.clone());
                }
            }
            arrived.push(id);
        }
        arrived
    }

    pub fn image(&mut self, id: &str) -> Option<Arc<RgbaImage>> {
        if let Some(img) = self.decoded.get(id) {
            return Some(Arc::clone(img));
        }
        let bytes = self.jpeg.get(id)?;
        let img = Arc::new(image::load_from_memory(bytes).ok()?.to_rgba8());
        if self.decoded.len() >= DECODED_MAX {
            self.decoded.clear();
        }
        self.decoded.insert(id.to_string(), Arc::clone(&img));
        Some(img)
    }

    /// The picture drawn with underlay for a `cols` x `rows` cell box (cached).
    pub fn render(&mut self, id: &str, style: Style, cols: u16, rows: u16, cell: (u16, u16), scale: f32) -> Option<Arc<(Frame, bool)>> {
        let key = RenderKey {
            id: id.to_string(),
            cols,
            rows,
            style,
            scale: (scale * 100.0) as u32,
            cell,
        };
        if let Some(r) = self.rendered.get(&key) {
            return Some(Arc::clone(r));
        }
        let img = self.image(id)?;
        let r = Arc::new(crate::art(&img, style, cols, rows, cell, scale));
        if self.rendered.len() >= RENDERED_MAX {
            self.rendered.clear();
        }
        self.rendered.insert(key, Arc::clone(&r));
        Some(r)
    }
}
