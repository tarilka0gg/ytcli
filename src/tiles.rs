//! Grid pictures kept in the terminal: each thumbnail is sent once under an
//! image id of its own, and after that only placed. A grid redraw (every
//! step of scrolling or of the selection) then costs a few bytes a tile
//! instead of a picture the terminal decodes and uploads again.

use image::RgbaImage;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use underlay::kitty::{Kitty, Transfer};

/// Image ids from here up (below are the video, the preview and others).
const FIRST_ID: u32 = 1000;
/// Pictures kept in the terminal; the least recently shown go first.
const KEEP_IMAGES: usize = 300;
/// Uploads kept until the terminal has surely read them (shared memory
/// is unlinked when its sender is dropped).
const KEEP_UPLOADS: usize = 64;

pub struct Tiles {
    transfer: Transfer,
    /// Picture key (video, style, size) → image id, and back.
    ids: HashMap<String, u32>,
    keys: HashMap<u32, String>,
    /// Image ids, least recently placed first.
    lru: VecDeque<u32>,
    next: u32,
    uploads: VecDeque<Kitty>,
    /// Placed on screen now, and during the draw in progress.
    shown: HashSet<u32>,
    placing: HashSet<u32>,
}

impl Tiles {
    pub fn new(transfer: Transfer) -> Tiles {
        Tiles {
            transfer,
            ids: HashMap::new(),
            keys: HashMap::new(),
            lru: VecDeque::new(),
            next: FIRST_ID,
            uploads: VecDeque::new(),
            shown: HashSet::new(),
            placing: HashSet::new(),
        }
    }

    /// Start a grid draw.
    pub fn begin(&mut self) {
        self.placing.clear();
    }

    /// Show the picture `key` (`layer` when it is not in the terminal yet)
    /// over `cols` x `rows` cells at the 0-based cell (`col`, `row`), under
    /// the text; only its top `shown` rows (cut off by the screen's bottom).
    #[allow(clippy::too_many_arguments)]
    pub fn place(&mut self, out: &mut Vec<u8>, key: &str, layer: &RgbaImage, col: u16, row: u16, cols: u16, rows: u16, shown: u16) {
        let shown = shown.min(rows);
        let crop = if shown < rows { format!(",h={}", u32::from(shown) * layer.height() / u32::from(rows.max(1))) } else { String::new() };
        let placement = |out: &mut Vec<u8>, id: u32| {
            let _ = write!(out, "\x1b7\x1b[{};{}H\x1b_Ga=p,i={id},p={id},c={cols},r={shown}{crop},q=2,C=1,z=-1\x1b\\\x1b8", row + 1, col + 1);
        };
        let id = match self.ids.get(key) {
            Some(&id) => {
                // the terminal has it: a placement (it moves the old one)
                placement(out, id);
                id
            }
            None => {
                let id = self.next;
                self.next += 1;
                let mut k = Kitty::new(self.transfer, id);
                if k.place(out, layer, col, row, cols, rows, true).is_err() {
                    return;
                }
                if !crop.is_empty() {
                    placement(out, id);
                }
                self.uploads.push_back(k);
                while self.uploads.len() > KEEP_UPLOADS {
                    self.uploads.pop_front();
                }
                self.ids.insert(key.to_string(), id);
                self.keys.insert(id, key.to_string());
                id
            }
        };
        if let Some(i) = self.lru.iter().position(|&x| x == id) {
            self.lru.remove(i);
        }
        self.lru.push_back(id);
        self.placing.insert(id);
    }

    /// End a grid draw: take away what it did not place, and forget the
    /// oldest pictures past the limit.
    pub fn end(&mut self, out: &mut Vec<u8>) {
        for &id in self.shown.difference(&self.placing) {
            hide(out, id);
        }
        self.shown = std::mem::take(&mut self.placing);
        while self.ids.len() > KEEP_IMAGES {
            let Some(i) = self.lru.iter().position(|id| !self.shown.contains(id)) else { break };
            let id = self.lru.remove(i).expect("found above");
            let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
            if let Some(key) = self.keys.remove(&id) {
                self.ids.remove(&key);
            }
        }
    }

    /// Take every grid picture off the screen (they stay in the terminal).
    pub fn clear(&mut self, out: &mut Vec<u8>) {
        for &id in &self.shown {
            hide(out, id);
        }
        self.shown.clear();
    }
}

impl Tiles {
    /// Delete every grid picture from the terminal and forget them: before
    /// a screen clear (`ESC[2J` deletes images in some terminals), so
    /// they are sent again next time instead of placed as missing.
    pub fn forget(&mut self, out: &mut Vec<u8>) {
        for &id in self.keys.keys() {
            let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
        }
        self.ids.clear();
        self.keys.clear();
        self.lru.clear();
        self.shown.clear();
        self.placing.clear();
    }
}

/// Delete the placements of image `id`, keeping its data.
fn hide(out: &mut Vec<u8>, id: u32) {
    let _ = write!(out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(out: &[u8], what: &str) -> usize {
        String::from_utf8_lossy(out).matches(what).count()
    }

    #[test]
    fn a_picture_is_sent_once_then_only_placed() {
        let mut t = Tiles::new(Transfer::Direct);
        let img = RgbaImage::new(4, 2);
        let mut out = Vec::new();
        t.begin();
        t.place(&mut out, "a", &img, 0, 0, 2, 1, 1);
        t.place(&mut out, "b", &img, 3, 0, 2, 1, 1);
        t.end(&mut out);
        assert_eq!(count(&out, "a=T"), 2);
        out.clear();
        // scrolled: a moved, b gone, c new
        t.begin();
        t.place(&mut out, "a", &img, 0, 5, 2, 1, 1);
        t.place(&mut out, "c", &img, 3, 5, 2, 1, 1);
        t.end(&mut out);
        assert_eq!(count(&out, "a=T"), 1, "only c is sent");
        assert_eq!(count(&out, "a=p,i=1000"), 1, "a is placed again");
        assert_eq!(count(&out, "a=d,d=i,i=1001"), 1, "b is taken off the screen");
        out.clear();
        t.clear(&mut out);
        assert_eq!(count(&out, "a=d,d=i,"), 2);
        // after a screen clear everything is sent again
        out.clear();
        t.forget(&mut out);
        assert_eq!(count(&out, "a=d,d=I,"), 3);
        t.begin();
        t.place(&mut out, "a", &img, 0, 0, 2, 1, 1);
        t.end(&mut out);
        assert_eq!(count(&out, "a=T"), 1);
    }

    #[test]
    fn old_pictures_leave_the_terminal_past_the_limit() {
        let mut t = Tiles::new(Transfer::Direct);
        let img = RgbaImage::new(1, 1);
        let mut out = Vec::new();
        for n in 0..KEEP_IMAGES + 5 {
            t.begin();
            t.place(&mut out, &n.to_string(), &img, 0, 0, 1, 1, 1);
            t.end(&mut out);
        }
        assert_eq!(t.ids.len(), KEEP_IMAGES);
        assert_eq!(count(&out, "a=d,d=I,"), 5);
        assert!(!t.ids.contains_key("0") && t.ids.contains_key(&(KEEP_IMAGES + 4).to_string()));
    }
}
