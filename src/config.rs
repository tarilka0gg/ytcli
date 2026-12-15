//! `~/.config/ytcli/config`: plain `key = value` lines.

use std::path::PathBuf;
use underlay::Style;

pub const QUALITIES: [u32; 4] = [360, 480, 720, 1080];
/// How much finer than the terminal grid the mini ASCII is drawn.
pub const SCALES: [f32; 4] = [1.0, 1.5, 2.0, 3.0];

#[derive(Clone, Debug)]
pub struct Config {
    pub volume: f32,
    pub style: Style,
    /// Tallest video yt-dlp may pick.
    pub quality: u32,
    pub scale: f32,
    /// Google account slot of the browser login.
    pub account: u32,
    /// Home and the other tabs as a grid of tiles (else a list).
    pub grid: bool,
    /// Glow of the video's colours in the bars around it.
    pub ambient: bool,
    /// Browser profile folder or cookies.txt to sign in with (default: found automatically).
    pub cookies: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            volume: 0.8,
            style: Style::OverMini,
            quality: 720,
            scale: 2.0,
            account: 0,
            grid: true,
            ambient: true,
            cookies: None,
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

/// The next underlay style, skipping the plain picture: video is always drawn as art.
pub fn step_style(style: Style, forward: bool) -> Style {
    let mut s = style;
    loop {
        s = if forward { s.next() } else { s.previous() };
        if s != Style::Image {
            return s;
        }
    }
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
                "style" => c.style = Style::from_name(v).filter(|s| *s != Style::Image).unwrap_or(c.style),
                "quality" => c.quality = v.parse().unwrap_or(c.quality),
                "view" => c.grid = v != "list",
                "ambient" => c.ambient = !matches!(v, "off" | "false" | "0"),
                "account" => c.account = v.parse().unwrap_or(0),
                "scale" => c.scale = v.parse::<f32>().map_or(c.scale, |x| x.clamp(1.0, 4.0)),
                "cookies" if !v.is_empty() => c.cookies = Some(PathBuf::from(v)),
                _ => {}
            }
        }
        c
    }

    pub fn save(&self) {
        let dir = dir();
        let _ = std::fs::create_dir_all(&dir);
        let text = format!(
            "# ytcli settings\nvolume = {:.2}\nstyle = {}\nquality = {}\n# mini ASCII this many times finer than the terminal grid\nscale = {}\n# Google account of the browser login (a in the list picks one)\naccount = {}\n# grid or list\nview = {}\nambient = {}\n# browser profile folder or cookies.txt (empty: found automatically)\ncookies = {}\n",
            self.volume,
            self.style.name(),
            self.quality,
            self.scale,
            self.account,
            if self.grid { "grid" } else { "list" },
            if self.ambient { "on" } else { "off" },
            self.cookies.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
        );
        let _ = std::fs::write(dir.join("config"), text);
    }
}
