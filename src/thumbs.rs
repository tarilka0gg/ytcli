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
/// Memory budgets: a screen of the grid needs ~15 pictures, the rest is for
/// scrolling back. JPEGs reload from the disk cache, pictures redecode in a
/// millisecond, drawings redraw in a few.
const JPEG_BUDGET: usize = 6 << 20;
const DECODED_BUDGET: usize = 2 << 20;
/// At least this, and three screens of drawings (see [`Thumbs::render`]).
const RENDERED_BUDGET: usize = 6 << 20;

/// A cache that forgets its oldest entries past a byte budget.
struct Budget<K, V> {
    map: HashMap<K, (Arc<V>, usize)>,
    order: VecDeque<K>,
    bytes: usize,
    max: usize,
}

impl<K: Clone + Eq + std::hash::Hash, V> Budget<K, V> {
    fn new(max: usize) -> Budget<K, V> {
        Budget { map: HashMap::new(), order: VecDeque::new(), bytes: 0, max }
    }

    fn get(&self, k: &K) -> Option<Arc<V>> {
        self.map.get(k).map(|(v, _)| Arc::clone(v))
    }

    fn contains(&self, k: &K) -> bool {
        self.map.contains_key(k)
    }

    /// Insert; returns the keys forgotten to make room.
    fn insert(&mut self, k: K, v: Arc<V>, size: usize) -> Vec<K> {
        if let Some((_, old)) = self.map.insert(k.clone(), (v, size)) {
            self.bytes -= old;
        } else {
            self.order.push_back(k);
        }
        self.bytes += size;
        let mut gone = Vec::new();
        while self.bytes > self.max && self.order.len() > 1 {
            let Some(old) = self.order.pop_front() else { break };
            if let Some((_, n)) = self.map.remove(&old) {
                self.bytes -= n;
            }
            gone.push(old);
        }
        gone
    }
}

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
    jpeg: Budget<String, Vec<u8>>,
    failed: HashSet<String>,
    asked: HashSet<String>,
    queue: Queue,
    results: Receiver<(String, Option<Vec<u8>>)>,
    decoded: Budget<String, RgbaImage>,
    rendered: Budget<RenderKey, (Frame, bool)>,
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
        crate::termio::wake();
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
            jpeg: Budget::new(JPEG_BUDGET),
            failed: HashSet::new(),
            asked: HashSet::new(),
            queue,
            results,
            decoded: Budget::new(DECODED_BUDGET),
            rendered: Budget::new(RENDERED_BUDGET),
        }
    }

    /// Queue pictures; `now` puts them ahead of everything else (on screen).
    pub fn want<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>, now: bool) {
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = false;
        let mut urgent = Vec::new();
        for id in ids {
            if self.jpeg.contains(&id.to_string()) || self.failed.contains(id) || !valid_id(id) {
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
                    let n = b.len();
                    // forgotten ones can be asked for again (from the disk cache)
                    for old in self.jpeg.insert(id.clone(), Arc::new(b), n) {
                        self.asked.remove(&old);
                    }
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
        let key = id.to_string();
        if let Some(img) = self.decoded.get(&key) {
            return Some(img);
        }
        let bytes = self.jpeg.get(&key)?;
        let img = Arc::new(image::load_from_memory(&bytes).ok()?.to_rgba8());
        let n = img.as_raw().len();
        self.decoded.insert(key, Arc::clone(&img), n);
        Some(img)
    }

    /// The picture drawn with underlay for a `cols` x `rows` cell box (cached;
    /// `shown` pictures are on the screen).
    #[allow(clippy::too_many_arguments)]
    pub fn render(&mut self, shown: usize, id: &str, style: Style, cols: u16, rows: u16, cell: (u16, u16), scale: f32) -> Option<Arc<(Frame, bool)>> {
        let key = RenderKey {
            id: id.to_string(),
            cols,
            rows,
            style,
            scale: (scale * 100.0) as u32,
            cell,
        };
        if let Some(r) = self.rendered.get(&key) {
            return Some(r);
        }
        let img = self.image(id)?;
        let r = Arc::new(crate::art(&img, style, cols, rows, cell, scale));
        let layer = r.0.layer.as_ref().map_or(0, |l| l.as_raw().len());
        let n = layer + r.0.cells.len() * std::mem::size_of::<underlay::Cell>();
        self.rendered.max = self.rendered.max.max(3 * shown * n);
        self.rendered.insert(key, Arc::clone(&r), n);
        Some(r)
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn forgets_the_oldest_past_the_budget() {
        let mut b: Budget<u32, u8> = Budget::new(10);
        assert!(b.insert(1, Arc::new(0), 4).is_empty());
        assert!(b.insert(2, Arc::new(0), 4).is_empty());
        assert_eq!(b.insert(3, Arc::new(0), 4), vec![1]);
        assert!(!b.contains(&1) && b.contains(&2) && b.contains(&3));
        // replacing keeps one entry and counts the new size
        assert!(b.insert(3, Arc::new(0), 6).is_empty());
        assert_eq!(b.bytes, 10);
        // one entry bigger than the budget is still kept
        assert_eq!(b.insert(4, Arc::new(0), 50), vec![2, 3]);
        assert!(b.get(&4).is_some());
    }
}
