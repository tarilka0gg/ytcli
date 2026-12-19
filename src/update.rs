//! `--update`: the newest release from GitHub in place of this program.
//!
//! Only an install from a release archive is replaced (the program with its
//! tools folder beside it); one built from source is told how to update.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The GitHub repository with the releases.
const REPO: &str = "tarilka0gg/ytcli";
/// The program's name: the archives are `NAME-VERSION-linux-x86_64.tar.xz`.
const NAME: &str = "yt";
/// The folder of bundled tools beside the program in a release install.
const TOOLS: &str = "yt-tools";
/// A bundled tool that updates itself, and how it is asked to.
const SELF_UPDATING: Option<(&str, &str)> = Some(("yt-dlp", "-U"));

pub fn run() -> Result<(), String> {
    let current = env!("CARGO_PKG_VERSION");
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .user_agent(format!("{NAME}/{current}"))
        .build()
        .new_agent();
    let tag = latest_tag(&agent)?;
    let latest = tag.trim_start_matches('v');
    let dir = install_dir();
    if numbers(latest) <= numbers(current) {
        println!("{NAME} {current} is the newest release");
        if let Some(dir) = &dir {
            update_tool(dir);
        }
        return Ok(());
    }
    println!("{NAME} {current} is installed, {latest} is out");
    let page = format!("https://github.com/{REPO}/releases/tag/{tag}");
    let Some(dir) = dir else {
        println!("this {NAME} was built from source: update it with git pull and cargo build --release,\nor install the release archive: {page}");
        return Ok(());
    };
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        println!("there is no release archive for this system: {page}");
        return Ok(());
    }
    let asset = format!("{NAME}-{latest}-linux-x86_64.tar.xz");
    let url = format!("https://github.com/{REPO}/releases/download/{tag}/{asset}");
    // beside the install, so the new files are moved in, not copied
    let tmp = dir.with_file_name(format!(".{NAME}-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let result = fetch_and_swap(&agent, &url, &asset, &tmp, &dir);
    let _ = fs::remove_dir_all(&tmp);
    result?;
    println!("{NAME} {latest} is installed in {}", dir.display());
    update_tool(&dir);
    Ok(())
}

/// The folder of a release install: this program's own, with its tools.
fn install_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let dir = exe.parent()?.to_path_buf();
    dir.join(TOOLS).is_dir().then_some(dir)
}

/// The tag of the newest release: where its page redirects to.
fn latest_tag(agent: &ureq::Agent) -> Result<String, String> {
    use ureq::ResponseExt;
    let response = agent
        .get(&format!("https://github.com/{REPO}/releases/latest"))
        .call()
        .map_err(|e| format!("cannot reach GitHub: {e}"))?;
    let uri = response.get_uri().to_string();
    match uri.rsplit_once("/tag/") {
        Some((_, tag)) if !tag.is_empty() && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') => Ok(tag.to_string()),
        _ => Err(format!("no release found at {uri}")),
    }
}

/// "1.2.3" as numbers, to compare versions.
fn numbers(version: &str) -> Vec<u32> {
    version.split(['.', '-']).map(|part| part.parse().unwrap_or(0)).collect()
}

fn fetch_and_swap(agent: &ureq::Agent, url: &str, asset: &str, tmp: &Path, dir: &Path) -> Result<(), String> {
    let archive = tmp.join(asset);
    download(agent, url, &archive)?;
    let sums = agent
        .get(&format!("{url}.sha256"))
        .call()
        .map_err(|e| format!("checksum: {e}"))?
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("checksum: {e}"))?;
    let want = sums.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    let have = sha256(&archive)?;
    if want.len() != 64 || want != have {
        return Err(format!("{asset}: the checksum does not match, nothing was changed"));
    }
    let unpacked = Command::new("tar").arg("-xf").arg(&archive).arg("-C").arg(tmp).status();
    if !unpacked.is_ok_and(|s| s.success()) {
        return Err("tar could not unpack the archive (it needs tar and xz)".into());
    }
    let new = tmp.join(asset.trim_end_matches(".tar.xz"));
    if !new.join(NAME).is_file() || !new.join(TOOLS).is_dir() {
        return Err(format!("{asset}: not what was expected inside, nothing was changed"));
    }
    swap_in(&new, dir)
}

fn download(agent: &ureq::Agent, url: &str, to: &Path) -> Result<(), String> {
    let response = agent.get(url).call().map_err(|e| format!("download: {e}"))?;
    let (parts, body) = response.into_parts();
    let total = parts.headers.get("content-length").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let mut reader = body.into_reader();
    let mut file = fs::File::create(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let (mut buf, mut done, mut shown) = (vec![0u8; 1 << 16], 0u64, u64::MAX);
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("download: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", to.display()))?;
        done += n as u64;
        let mb = done >> 20;
        if mb != shown {
            shown = mb;
            match total {
                Some(t) if t > 0 => eprint!("\rdownloading: {mb} of {} MB", t >> 20),
                _ => eprint!("\rdownloading: {mb} MB"),
            }
        }
    }
    eprintln!();
    match total {
        Some(t) if t != done => Err(format!("download: got {done} of {t} bytes")),
        _ => Ok(()),
    }
}

fn sha256(file: &Path) -> Result<String, String> {
    let out = Command::new("sha256sum").arg(file).output().map_err(|e| format!("sha256sum: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.split_whitespace().next() {
        Some(sum) if out.status.success() => Ok(sum.to_ascii_lowercase()),
        _ => Err("sha256sum could not read the archive".into()),
    }
}

/// Everything in `new` takes the place of what has its name in `dir`; other
/// files there stay. The running program is replaced by renaming, so this
/// run goes on with the old one.
fn swap_in(new: &Path, dir: &Path) -> Result<(), String> {
    let entries = fs::read_dir(new).map_err(|e| format!("{}: {e}", new.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let (target, old) = (dir.join(&name), dir.join(format!(".{}.old-{}", name.to_string_lossy(), std::process::id())));
        let had = target.symlink_metadata().is_ok();
        if had {
            fs::rename(&target, &old).map_err(|e| format!("{}: {e}", target.display()))?;
        }
        if let Err(e) = fs::rename(entry.path(), &target) {
            if had {
                let _ = fs::rename(&old, &target);
            }
            return Err(format!("{}: {e}", target.display()));
        }
        if had {
            let _ = if old.is_dir() && !old.is_symlink() { fs::remove_dir_all(&old) } else { fs::remove_file(&old) };
        }
    }
    Ok(())
}

/// A bundled tool that keeps itself current is asked to.
fn update_tool(dir: &Path) {
    let Some((tool, flag)) = SELF_UPDATING else { return };
    let path = dir.join(TOOLS).join(tool);
    if path.is_file() {
        println!("{tool}:");
        let _ = Command::new(path).arg(flag).status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(numbers("1.0.10") > numbers("1.0.9"));
        assert!(numbers("1.1.0") > numbers("1.0.99"));
        assert!(numbers("1.0.0") <= numbers("1.0.0"));
        assert!(numbers("2.0") > numbers("1.9.9"));
    }

    #[test]
    fn new_files_take_the_place_of_old_ones_and_others_stay() {
        let base = std::env::temp_dir().join(format!("{NAME}-update-test-{}", std::process::id()));
        let (new, dir) = (base.join("new"), base.join("dir"));
        fs::create_dir_all(new.join(TOOLS)).unwrap();
        fs::create_dir_all(dir.join(TOOLS)).unwrap();
        fs::write(new.join(NAME), "new").unwrap();
        fs::write(new.join(TOOLS).join("tool"), "new tool").unwrap();
        fs::write(dir.join(NAME), "old").unwrap();
        fs::write(dir.join(TOOLS).join("gone"), "old tool").unwrap();
        fs::write(dir.join("mine"), "kept").unwrap();
        swap_in(&new, &dir).unwrap();
        assert_eq!(fs::read_to_string(dir.join(NAME)).unwrap(), "new");
        assert_eq!(fs::read_to_string(dir.join(TOOLS).join("tool")).unwrap(), "new tool");
        assert!(!dir.join(TOOLS).join("gone").exists());
        assert_eq!(fs::read_to_string(dir.join("mine")).unwrap(), "kept");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        fs::remove_dir_all(&base).unwrap();
    }
}
