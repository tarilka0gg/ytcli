//! Terminal graphics detection and key input.
//!
//! Ghostty can answer the graphics query well after the device-attributes
//! reply, so detection waits for the graphics answers themselves, and the key
//! reader drops any terminal reply that still arrives later instead of
//! reading `…i=31;OK…` as key presses.

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::io::{self, Write};
use std::time::{Duration, Instant};
use underlay::kitty::Transfer;
use underlay::term::Key;

/// Turn on mouse reports (button presses and the wheel, SGR coordinates).
pub const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1006h";
/// And off again, before the terminal is handed back.
pub const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1000l";

/// What the mouse did, at a 0-based cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mouse {
    Left(u16, u16),
    Right(u16, u16),
    WheelUp(u16, u16),
    WheelDown(u16, u16),
}

/// A key or a mouse event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Key(Key),
    Mouse(Mouse),
    /// The terminal's answer (OK or an error) to a picture with this id.
    Reply(u32),
}

/// The image id of a kitty graphics reply body (`Gi=7;OK`).
fn reply_id(body: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(body.strip_prefix(b"G")?).ok()?;
    let keys = text.split(';').next()?;
    keys.split(',').find_map(|kv| kv.strip_prefix("i=")?.parse().ok())
}

/// An SGR mouse report's body (`b;x;y` and the final `M`/`m`) as an event:
/// presses and wheel turns, not releases or motion.
fn mouse(params: &[u8], fin: u8) -> Option<Mouse> {
    let text = std::str::from_utf8(params).ok()?;
    let mut it = text.split(';').map(|n| n.parse::<u16>().ok());
    let (b, x, y) = (it.next()??, it.next()??, it.next()??);
    if fin != b'M' || b & 32 != 0 {
        return None;
    }
    let (x, y) = (x.saturating_sub(1), y.saturating_sub(1));
    // modifiers (shift 4, alt 8, ctrl 16) do not change what a press means
    match b & !(4 | 8 | 16) {
        0 => Some(Mouse::Left(x, y)),
        2 => Some(Mouse::Right(x, y)),
        64 => Some(Mouse::WheelUp(x, y)),
        65 => Some(Mouse::WheelDown(x, y)),
        _ => None,
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Graphics {
    pub transfer: Option<Transfer>,
    pub cell: Option<(u16, u16)>,
    /// Takes layers as premultiplied BGRA (underlay::kitty::PREMULTIPLIED,
    /// st-fast): it hands them to X without converting them.
    pub premultiplied: bool,
    /// Takes them in memory its compositor can show without a copy
    /// (underlay::kitty::Buffer::create_apart; underterm).
    pub apart: bool,
}

fn wait_input(timeout: Duration) -> bool {
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0)
}

/// A pipe that other threads write to when they have news for the main loop
/// (a page, a picture), so [`Input::keys`] returns at once instead of after
/// its timeout.
fn wake_pipe() -> Option<&'static (rustix::fd::OwnedFd, rustix::fd::OwnedFd)> {
    static PIPE: std::sync::OnceLock<Option<(rustix::fd::OwnedFd, rustix::fd::OwnedFd)>> = std::sync::OnceLock::new();
    PIPE.get_or_init(|| rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK).ok())
        .as_ref()
}

/// Make the main loop's wait for keys return now.
pub fn wake() {
    if let Some((_, w)) = wake_pipe() {
        // a full pipe already holds a wake-up
        let _ = rustix::io::write(w, &[1]);
    }
}

/// Wait for input or a [`wake`]; true when there is input.
fn wait_input_or_wake(timeout: Duration) -> bool {
    let Some((r, _)) = wake_pipe() else { return wait_input(timeout) };
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN), PollFd::new(r, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    if !matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0) {
        return false;
    }
    if !fds[1].revents().is_empty() {
        let mut drain = [0u8; 64];
        while matches!(rustix::io::read(r, &mut drain), Ok(n) if n > 0) {}
    }
    !fds[0].revents().is_empty()
}

fn read_some(buf: &mut Vec<u8>) {
    let mut chunk = [0u8; 1024];
    if let Ok(n) = rustix::io::read(io::stdin(), &mut chunk) {
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn shm_probe_object(name: &str) -> bool {
    use rustix::{fs, shm};
    let Ok(fd) = shm::open(
        name,
        shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
        fs::Mode::RUSR | fs::Mode::WUSR,
    ) else {
        return false;
    };
    fs::ftruncate(&fd, 3).is_ok()
}

/// Ask the terminal for kitty graphics (direct and shared memory) and its cell size.
pub fn probe() -> Graphics {
    let name = format!("/ytcli-probe-{}", std::process::id());
    let shm = shm_probe_object(&name);
    let mut query = Vec::new();
    query.extend_from_slice(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    if shm {
        use base64::Engine;
        let _ = write!(
            query,
            "\x1b_Gi=32,s=1,v=1,a=q,t=s,f=24;{}\x1b\\",
            base64::engine::general_purpose::STANDARD.encode(&name)
        );
    }
    // a format only st-fast knows; others answer with an error, or nothing
    let _ = write!(query, "\x1b_Gi=33,s=1,v=1,a=q,t=d,f={};AAAAAA==\x1b\\", underlay::kitty::PREMULTIPLIED);
    let apart = underlay::kitty::Buffer::create_apart(1, 1, 0).ok();
    if let Some(b) = &apart {
        query.extend_from_slice(b.query(34).as_bytes());
    }
    query.extend_from_slice(b"\x1b[16t\x1b[c");
    let mut replies = Vec::new();
    let mut out = io::stdout().lock();
    if out.write_all(&query).and_then(|_| out.flush()).is_ok() {
        let start = Instant::now();
        let mut da1_at: Option<Instant> = None;
        let answered = |r: &[u8]| find(r, b"_Gi=31;") && (!shm || find(r, b"_Gi=32;"));
        loop {
            // graphics answers can trail the DA1 reply; give them a moment
            let limit = match da1_at {
                Some(at) => at + Duration::from_millis(300),
                None => start + Duration::from_millis(1500),
            };
            let Some(left) = limit.checked_duration_since(Instant::now()) else { break };
            if !wait_input(left) {
                break;
            }
            read_some(&mut replies);
            if da1_at.is_none() && da1_seen(&replies) {
                da1_at = Some(Instant::now());
            }
            if da1_at.is_some() && answered(&replies) {
                break;
            }
        }
    }
    if shm {
        let _ = rustix::shm::unlink(name.as_str());
    }
    let mut g = parse(&replies);
    if g.transfer.is_none() && known_kitty_terminal() {
        g.transfer = Some(Transfer::Zlib);
    }
    g
}

fn da1_seen(bytes: &[u8]) -> bool {
    let mut from = 0;
    while let Some(p) = bytes[from..].windows(3).position(|w| w == b"\x1b[?") {
        let start = from + p + 3;
        let digits = bytes[start..].iter().take_while(|c| c.is_ascii_digit() || **c == b';').count();
        if bytes.get(start + digits) == Some(&b'c') {
            return true;
        }
        from = start;
    }
    false
}

fn known_kitty_terminal() -> bool {
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default().to_lowercase();
    let term = std::env::var("TERM").unwrap_or_default().to_lowercase();
    ["ghostty", "kitty", "wezterm"].iter().any(|t| program.contains(t) || term.contains(t))
        && std::env::var_os("TMUX").is_none()
}

fn parse(r: &[u8]) -> Graphics {
    let kitty = find(r, b"_Gi=31;OK");
    let shm = kitty && find(r, b"_Gi=32;OK");
    let transfer = match (kitty, shm) {
        (true, true) => Some(Transfer::Shared),
        (true, false) => Some(Transfer::Zlib),
        _ => None,
    };
    // CSI 6 ; height ; width t
    let mut cell = None;
    let text = String::from_utf8_lossy(r);
    if let Some(i) = text.find("\x1b[6;") {
        let rest = &text[i + 4..];
        if let Some(end) = rest.find('t') {
            let mut it = rest[..end].split(';').filter_map(|n| n.parse::<u16>().ok());
            if let (Some(h), Some(w)) = (it.next(), it.next())
                && w > 1
                && h > 1
            {
                cell = Some((w, h));
            }
        }
    }
    let premultiplied = shm && find(r, b"_Gi=33;OK");
    let apart = premultiplied && find(r, b"_Gi=34;OK");
    Graphics { transfer, cell, premultiplied, apart }
}

/// Key reader that never turns terminal replies into keys.
#[derive(Default)]
pub struct Input {
    carry: Vec<u8>,
}

impl Input {
    pub fn events(&mut self, timeout: Duration) -> Vec<Event> {
        if self.carry.is_empty() && !wait_input_or_wake(timeout) {
            return Vec::new();
        }
        if wait_input(Duration::ZERO) {
            read_some(&mut self.carry);
        }
        let (mut events, used) = decode(&self.carry);
        self.carry.drain(..used);
        if !self.carry.is_empty() {
            // an unfinished sequence (a key, a mouse report or a terminal
            // reply cut between two reads): the rest comes within
            // milliseconds. A lone ESC that stays alone is the Esc key.
            if wait_input(Duration::from_millis(30)) {
                read_some(&mut self.carry);
                let (more, used) = decode(&self.carry);
                self.carry.drain(..used);
                events.extend(more);
            }
            if self.carry == [0x1b] {
                events.push(Event::Key(Key::Esc));
            }
            self.carry.clear();
        }
        events
    }
}

/// Keys and mouse events in `bytes` and how many bytes were used; an
/// unterminated string sequence (APC/DCS/OSC) at the end is left unused.
fn decode(bytes: &[u8]) -> (Vec<Event>, usize) {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let (key, used) = match rest {
            // string replies: kitty graphics (_), DCS (P), OSC (])
            [0x1b, b'_' | b'P' | b']', ..] => {
                let end = rest[2..].iter().enumerate().find_map(|(j, b)| match b {
                    0x07 => Some(j + 3),
                    0x1b if rest.get(j + 3) == Some(&b'\\') => Some(j + 4),
                    _ => None,
                });
                match end {
                    Some(e) if rest[1] == b'_' => (reply_id(&rest[2..e]).map(Event::Reply), e),
                    Some(e) => (None, e),
                    None => return (keys, i),
                }
            }
            [0x1b, b'[', b'<', ..] => {
                // SGR mouse report: ESC [ < b ; x ; y (M|m)
                match rest[3..].iter().position(|b| *b == b'M' || *b == b'm') {
                    Some(e) => (mouse(&rest[3..3 + e], rest[3 + e]).map(Event::Mouse), e + 4),
                    None if rest.len() < 32 => return (keys, i),
                    None => (None, 3),
                }
            }
            [0x1b, b'[', b'A', ..] => (Some(Event::Key(Key::Up)), 3),
            [0x1b, b'[', b'B', ..] => (Some(Event::Key(Key::Down)), 3),
            [0x1b, b'[', b'C', ..] => (Some(Event::Key(Key::Right)), 3),
            [0x1b, b'[', b'D', ..] => (Some(Event::Key(Key::Left)), 3),
            [0x1b, b'[', b'Z', ..] => (Some(Event::Key(Key::BackTab)), 3),
            [0x1b, b'[', ..] | [0x1b, b'O', ..] => {
                // other CSI/SS3 (also DA1 and size replies): skip to the
                // final byte; without one yet, wait for the rest
                match rest[2..].iter().position(|b| (0x40..=0x7e).contains(b)) {
                    Some(e) => (None, e + 3),
                    None if rest.len() < 64 => return (keys, i),
                    None => (None, rest.len()),
                }
            }
            // ESC at the end: the start of a sequence whose rest is coming,
            // or the Esc key (Input::events tells them apart)
            [0x1b] => return (keys, i),
            [0x1b, ..] => (Some(Event::Key(Key::Esc)), 1),
            [b, ..] => match b {
                3 => (Some(Event::Key(Key::CtrlC)), 1),
                b'\t' => (Some(Event::Key(Key::Tab)), 1),
                b'\r' | b'\n' => (Some(Event::Key(Key::Enter)), 1),
                _ => {
                    let len = match b {
                        0xc0..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf7 => 4,
                        _ => 1,
                    }
                    .min(rest.len());
                    (
                        std::str::from_utf8(&rest[..len]).ok().and_then(|s| s.chars().next()).map(|c| Event::Key(Key::Char(c))),
                        len,
                    )
                }
            },
            [] => break,
        };
        keys.extend(key);
        i += used.max(1);
    }
    (keys, i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_graphics_replies_are_not_keys() {
        let input = b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[6;27;13t\x1b[?62;4cq\x1b[C";
        let (keys, used) = decode(input);
        assert_eq!(
            keys,
            vec![Event::Reply(31), Event::Reply(32), Event::Key(Key::Char('q')), Event::Key(Key::Right)]
        );
        assert_eq!(used, input.len());
        let (keys, used) = decode(b"j\x1b_Gi=31;O");
        assert_eq!(keys, vec![Event::Key(Key::Char('j'))]);
        assert_eq!(used, 1);
        // ESC and a cut sequence at the end wait for the next read
        assert_eq!(decode(b"\x1b"), (vec![], 0));
        assert_eq!(decode(b"k\x1b["), (vec![Event::Key(Key::Char('k'))], 1));
        assert_eq!(decode(b"\x1b[1;5"), (vec![], 0));
        assert_eq!(decode(b"\x1bq").0, vec![Event::Key(Key::Esc), Event::Key(Key::Char('q'))]);
    }

    #[test]
    fn mouse_presses_and_wheel() {
        let (ev, used) = decode(b"\x1b[<0;10;5M\x1b[<0;10;5m\x1b[<64;1;1M\x1b[<65;2;3M\x1b[<2;7;8M\x1b[<32;4;4Mq");
        assert_eq!(
            ev,
            vec![
                Event::Mouse(Mouse::Left(9, 4)),
                Event::Mouse(Mouse::WheelUp(0, 0)),
                Event::Mouse(Mouse::WheelDown(1, 2)),
                Event::Mouse(Mouse::Right(6, 7)),
                Event::Key(Key::Char('q')),
            ]
        );
        assert_eq!(used, 60);
        // a report cut off at the end waits for the rest
        assert_eq!(decode(b"j\x1b[<0;1").1, 1);
    }

    #[test]
    fn parses_graphics_and_cell() {
        let g = parse(b"\x1b[?62;c\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[6;27;13t");
        assert_eq!(g.transfer, Some(Transfer::Shared));
        assert_eq!(g.cell, Some((13, 27)));
        assert!(da1_seen(b"xx\x1b[?62;4c"));
        assert!(!da1_seen(b"\x1b[?62;4"));
        assert_eq!(parse(b"\x1b[?1;2c").transfer, None);
        assert!(!g.premultiplied);
        let st = parse(b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b_Gi=33;OK\x1b\\\x1b[?62;c");
        assert!(st.premultiplied);
        // only with shared memory: that is the path that converts nothing
        assert!(!st.apart);
        assert!(!parse(b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=33;OK\x1b\\").premultiplied);
        assert!(parse(b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b_Gi=33;OK\x1b\\\x1b_Gi=34;OK\x1b\\\x1b[?62;c").apart);
    }
}
