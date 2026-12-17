//! `~/.config/ytcli/config`: plain `key = value` lines.

use std::path::PathBuf;
use underlay::Style;

pub const QUALITIES: [u32; 7] = [360, 480, 720, 1080, 1440, 2160, 4320];

/// The art styles yt offers: the mini family. Others saved earlier load as
/// the first.
pub const STYLES: [Style; 3] = [Style::OverMini, Style::EdgeMini, Style::Mini];

/// What happens when a video finishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtEnd {
    /// The next video of the list it was started from.
    Next,
    Repeat,
    Stop,
}

impl AtEnd {
    pub fn name(self) -> &'static str {
        match self {
            AtEnd::Next => "next",
            AtEnd::Repeat => "repeat",
            AtEnd::Stop => "stop",
        }
    }

    pub fn from_name(s: &str) -> Option<AtEnd> {
        [AtEnd::Next, AtEnd::Repeat, AtEnd::Stop].into_iter().find(|a| a.name() == s)
    }

    pub fn cycle(self) -> AtEnd {
        match self {
            AtEnd::Next => AtEnd::Repeat,
            AtEnd::Repeat => AtEnd::Stop,
            AtEnd::Stop => AtEnd::Next,
        }
    }
}
/// How much finer than the terminal grid the mini ASCII is drawn.
pub const SCALES: [f32; 5] = [1.0, 2.0, 3.0, 4.0, 5.0];

#[derive(Clone, Debug)]
pub struct Config {
    pub volume: f32,
    pub style: Style,
    pub at_end: AtEnd,
    /// Tallest video yt-dlp may pick.
    pub quality: u32,
    pub scale: f32,
    /// Google account slot of the browser login.
    pub account: u32,
    /// Home and the other tabs as a grid of tiles (else a list).
    pub grid: bool,
    /// Browser profile folder or cookies.txt to sign in with (default: found automatically).
    pub cookies: Option<PathBuf>,
    /// Subscriptions as channels (left) and the chosen one's videos (right),
    /// else all their videos in one feed.
    pub by_channel: bool,
    /// Skip SponsorBlock segments (sponsor reads, self-promotion, subscribe reminders).
    pub sponsorblock: bool,
    /// Frames per second drawn at most while on battery (0: no limit).
    pub battery_fps: u32,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            volume: 0.8,
            style: Style::OverMini,
            at_end: AtEnd::Next,
            quality: 720,
            scale: 2.0,
            account: 0,
            grid: true,
            cookies: None,
            by_channel: true,
            sponsorblock: true,
            battery_fps: 30,
        }
    }
}

pub fn dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ytcli")
}

/// The next of [`STYLES`].
pub fn step_style(style: Style, forward: bool) -> Style {
    let n = STYLES.len();
    let i = STYLES.iter().position(|s| *s == style).unwrap_or(0);
    STYLES[if forward { (i + 1) % n } else { (i + n - 1) % n }]
}

impl Config {
    pub fn load() -> Config {
        let mut c = Config::default();
        let Ok(text) = std::fs::read_to_string(dir().join("config")) else {
            return c;
        };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "volume" => c.volume = v.parse::<f32>().map_or(c.volume, |x| x.clamp(0.0, 1.0)),
                "style" => c.style = Style::from_name(v).filter(|s| STYLES.contains(s)).unwrap_or(c.style),
                "at_end" => c.at_end = AtEnd::from_name(v).unwrap_or(c.at_end),
                "quality" => c.quality = v.parse().unwrap_or(c.quality),
                "view" => c.grid = v != "list",
                "account" => c.account = v.parse().unwrap_or(0),
                // a step that is gone (1.5x) becomes the nearest one
                "scale" => c.scale = v.parse::<f32>().map_or(c.scale, |x| SCALES.into_iter().min_by(|a, b| (a - x).abs().total_cmp(&(b - x).abs())).unwrap_or(2.0)),
                "cookies" if !v.is_empty() => c.cookies = Some(PathBuf::from(v)),
                "subscriptions" => c.by_channel = v != "feed",
                "sponsorblock" => c.sponsorblock = v != "off",
                "battery_fps" => c.battery_fps = v.parse().unwrap_or(c.battery_fps),
                _ => {}
            }
        }
        c
    }

    pub fn save(&self) {
        let dir = dir();
        let _ = std::fs::create_dir_all(&dir);
        let text = format!(
            "# ytcli settings\nvolume = {:.2}\nstyle = {}\n# when a video finishes: next, repeat or stop\nat_end = {}\nquality = {}\n# mini ASCII this many times finer than the terminal grid\nscale = {}\n# Google account of the browser login (a in the list picks one)\naccount = {}\n# grid or list\nview = {}\n# browser profile folder or cookies.txt (empty: found automatically)\ncookies = {}\n# subscriptions tab: channels or feed (c switches)\nsubscriptions = {}\n# skip sponsor reads, self-promotion and subscribe reminders: on or off (s switches)\nsponsorblock = {}\n# on battery draw at most this many frames a second (0: no limit); 60 fps video costs about 3x the power\nbattery_fps = {}\n",
            self.volume,
            self.style.name(),
            self.at_end.name(),
            self.quality,
            self.scale,
            self.account,
            if self.grid { "grid" } else { "list" },
            self.cookies.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            if self.by_channel { "channels" } else { "feed" },
            if self.sponsorblock { "on" } else { "off" },
            self.battery_fps,
        );
        let _ = std::fs::write(dir.join("config"), text);
    }
}

/// Searches kept, newest first.
const SEARCHES_KEPT: usize = 100;

/// Past searches, newest first (`~/.config/ytcli/searches`, one a line).
pub fn searches() -> Vec<String> {
    std::fs::read_to_string(dir().join("searches"))
        .map(|t| t.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// `query` as the newest search of `list`, saved.
pub fn remember_search(list: &mut Vec<String>, query: &str) {
    let query = query.trim().replace('\n', " ");
    if query.is_empty() {
        return;
    }
    list.retain(|q| *q != query);
    list.insert(0, query);
    list.truncate(SEARCHES_KEPT);
    let dir = dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join("searches"), list.join("\n") + "\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_cycle_within_the_mini_family() {
        let mut s = Style::OverMini;
        for _ in 0..STYLES.len() {
            s = step_style(s, true);
            assert!(STYLES.contains(&s));
        }
        assert_eq!(s, Style::OverMini);
        assert_eq!(step_style(Style::OverMini, false), Style::Mini);
        // a removed style saved earlier steps into the family
        assert!(STYLES.contains(&step_style(Style::Braille, true)));
    }

    #[test]
    fn at_end_names_round_trip_and_cycle() {
        for a in [AtEnd::Next, AtEnd::Repeat, AtEnd::Stop] {
            assert_eq!(AtEnd::from_name(a.name()), Some(a));
        }
        assert_eq!(AtEnd::Next.cycle().cycle().cycle(), AtEnd::Next);
    }
}
