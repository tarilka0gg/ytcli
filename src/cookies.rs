//! YouTube login cookies, read from a Firefox-family browser profile (Zen,
//! Firefox, LibreWolf, Floorp, Waterfox) every start, so no copy is kept.
//! Chromium browsers encrypt their cookies; for them export a Netscape
//! `cookies.txt` to `~/.config/ytcli/cookies.txt`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Cookie {
    pub host: String,
    pub name: String,
    pub value: String,
    pub path: String,
    pub secure: bool,
    /// Unix seconds; 0 for session cookies.
    pub expiry: u64,
}

#[derive(Clone)]
pub struct Jar {
    pub cookies: Vec<Cookie>,
    /// Where they came from.
    pub source: String,
}

impl Jar {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.cookies
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.value.as_str())
    }

    /// `name=value; ...` for a request to www.youtube.com.
    pub fn header(&self) -> String {
        let mut out = String::new();
        for c in &self.cookies {
            if !out.is_empty() {
                out.push_str("; ");
            }
            out.push_str(&c.name);
            out.push('=');
            out.push_str(&c.value);
        }
        out
    }

    pub fn logged_in(&self) -> bool {
        self.get("SAPISID").is_some() || self.get("__Secure-3PAPISID").is_some()
    }

    /// Write a Netscape cookie file (mode 0600) for yt-dlp.
    pub fn write_netscape(&self, path: &Path) -> std::io::Result<()> {
        let mut text = String::from("# Netscape HTTP Cookie File\n");
        for c in &self.cookies {
            let host = if c.host.starts_with('.') {
                c.host.clone()
            } else {
                format!(".{}", c.host)
            };
            text.push_str(&format!(
                "{host}\tTRUE\t{}\t{}\t{}\t{}\t{}\n",
                c.path,
                if c.secure { "TRUE" } else { "FALSE" },
                c.expiry,
                c.name,
                c.value
            ));
        }
        let mut file = open_private(path)?;
        file.write_all(text.as_bytes())
    }
}

fn open_private(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Profile folders (holding `cookies.sqlite`) of every Firefox-family browser.
pub fn profiles() -> Vec<PathBuf> {
    let home = home();
    let roots = [
        ".config/zen",
        ".zen",
        ".mozilla/firefox",
        ".config/mozilla/firefox",
        ".librewolf",
        ".config/librewolf/librewolf",
        ".floorp",
        ".waterfox",
    ];
    let mut out = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(home.join(root)) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if dir.join("cookies.sqlite").is_file() {
                out.push(dir);
            }
        }
    }
    out
}

/// Scratch folder only this user can read.
pub fn private_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// YouTube cookies of the default container in one profile. The database is
/// copied first (with its WAL) because the browser keeps it locked.
fn read_profile(profile: &Path) -> Option<Vec<Cookie>> {
    static READS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = private_dir().join(format!("ytcli-cookies-{}-{n}", std::process::id()));
    {
        use std::os::unix::fs::DirBuilderExt;
        // the fallback folder is /tmp: nobody else may look in
        let _ = fs::DirBuilder::new().mode(0o700).create(&tmp);
    }
    let result = (|| {
        let db = tmp.join("cookies.sqlite");
        fs::copy(profile.join("cookies.sqlite"), &db).ok()?;
        let _ = fs::copy(profile.join("cookies.sqlite-wal"), tmp.join("cookies.sqlite-wal"));
        let conn = rusqlite::Connection::open(&db).ok()?;
        let mut stmt = conn
            .prepare(
                "SELECT host, name, value, path, isSecure, expiry FROM moz_cookies \
                 WHERE (host = '.youtube.com' OR host = 'youtube.com' OR host = 'www.youtube.com') \
                 AND originAttributes = ''",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |r| {
                let expiry: i64 = r.get(5)?;
                Ok(Cookie {
                    host: r.get(0)?,
                    name: r.get(1)?,
                    value: r.get(2)?,
                    path: r.get(3)?,
                    secure: r.get::<_, i64>(4)? != 0,
                    // newer Firefox stores milliseconds
                    expiry: if expiry > 100_000_000_000 {
                        (expiry / 1000) as u64
                    } else {
                        expiry.max(0) as u64
                    },
                })
            })
            .ok()?;
        Some(rows.flatten().collect::<Vec<_>>())
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

/// Netscape `cookies.txt`: host, subdomains, path, secure, expiry, name, value.
fn read_netscape(path: &Path) -> Option<Vec<Cookie>> {
    let text = fs::read_to_string(path).ok()?;
    let cookies: Vec<Cookie> = text
        .lines()
        .map(|l| l.strip_prefix("#HttpOnly_").unwrap_or(l))
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 7 || !f[0].trim_start_matches('.').ends_with("youtube.com") {
                return None;
            }
            Some(Cookie {
                host: f[0].to_string(),
                path: f[2].to_string(),
                secure: f[3].eq_ignore_ascii_case("TRUE"),
                expiry: f[4].parse().unwrap_or(0),
                name: f[5].to_string(),
                value: f[6].trim_end().to_string(),
            })
        })
        .collect();
    (!cookies.is_empty()).then_some(cookies)
}

/// The signed-in jar: an explicit profile or cookie file, else
/// `~/.config/ytcli/cookies.txt`, else the most recently used browser profile
/// that is signed in to YouTube. Without one, the reason.
pub fn load(explicit: Option<&Path>, config_dir: &Path) -> Result<Jar, String> {
    if let Some(path) = explicit {
        let cookies = if path.is_dir() {
            read_profile(path)
        } else {
            read_netscape(path)
        };
        let cookies = cookies
            .filter(|c| !c.is_empty())
            .ok_or_else(|| format!("no YouTube cookies could be read from {}", path.display()))?;
        return Ok(Jar {
            cookies,
            source: path.display().to_string(),
        });
    }
    let txt = config_dir.join("cookies.txt");
    if let Some(cookies) = read_netscape(&txt) {
        return Ok(Jar {
            cookies,
            source: txt.display().to_string(),
        });
    }
    let mut best: Option<(std::time::SystemTime, Jar)> = None;
    let found = profiles();
    let mut unreadable = Vec::new();
    for profile in &found {
        let Some(cookies) = read_profile(profile) else {
            unreadable.push(profile.display().to_string());
            continue;
        };
        let jar = Jar {
            cookies,
            source: profile.display().to_string(),
        };
        if !jar.logged_in() {
            continue;
        }
        let used = fs::metadata(profile.join("cookies.sqlite"))
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| used > *t) {
            best = Some((used, jar));
        }
    }
    best.map(|(_, jar)| jar).ok_or_else(|| {
        if found.is_empty() {
            "no Firefox, Zen, LibreWolf, Floorp or Waterfox profile found".into()
        } else if unreadable.is_empty() {
            "no browser profile is signed in to YouTube".into()
        } else {
            format!("the cookies of {} cannot be read", unreadable.join(", "))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netscape_round_trip_keeps_youtube_only() {
        let dir = std::env::temp_dir().join(format!("ytcli-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let jar = Jar {
            cookies: vec![Cookie {
                host: ".youtube.com".into(),
                name: "SAPISID".into(),
                value: "abc/def".into(),
                path: "/".into(),
                secure: true,
                expiry: 1_900_000_000,
            }],
            source: String::new(),
        };
        let file = dir.join("c.txt");
        jar.write_netscape(&file).unwrap();
        let mut text = fs::read_to_string(&file).unwrap();
        text.push_str(".google.com\tTRUE\t/\tTRUE\t0\tSID\tx\n");
        fs::write(&file, text).unwrap();
        let back = read_netscape(&file).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].value, "abc/def");
        assert!(back[0].secure);
        let _ = fs::remove_dir_all(&dir);
    }
}
