//! One ZenTorrent per user. Double-clicking a .torrent file or a magnet link while
//! ZenTorrent runs (often only in the tray) hands it to the running one, which shows
//! its window: a second engine would fight the first over the same downloads. A plain
//! second start (Start menu, Windows start-up) just brings the running one forward.
//!
//! The running one listens on 127.0.0.1, on a port fixed per data folder, and only
//! hears a request that carries the secret in `instance.key` (in the data folder,
//! 0600 on Unix), so other programs cannot slip torrents in.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

/// How this start went.
pub enum Start {
    /// No ZenTorrent was running: this is it now (listen on this).
    Primary(TcpListener),
    /// The running ZenTorrent took over: this process can exit.
    HandedOff,
    /// The port is taken by something else: run without the hand-over.
    Alone,
    /// The running ZenTorrent (this process id) answered, but its window is frozen.
    Hung(u32),
}

/// What a second start asks the running one to do.
#[derive(Debug, Default, PartialEq)]
pub struct Request {
    /// .torrent files (absolute paths) and magnet links.
    pub open: Vec<String>,
    /// Bring the window forward.
    pub show: bool,
}

/// FNV-1a: the port must be the same for every ZenTorrent version (std's hasher is not).
pub(crate) fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// The one-ZenTorrent port for a data folder: 40000 to 59999. The torrent port comes from the
/// same hash and stays below 40000 (`listen_port_of` in main.rs), so the two never meet.
fn port_of(data_dir: &str) -> u16 {
    40_000 + (fnv(data_dir.as_bytes()) % 20_000) as u16
}

fn addr() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port_of(&crate::seed::data_dir().to_string_lossy())))
}

fn key_path() -> PathBuf {
    crate::seed::data_dir().join("instance.key")
}

/// The shared secret, made on first use.
fn key() -> String {
    if let Ok(k) = std::fs::read_to_string(key_path()) {
        if k.trim().len() == 32 {
            return k.trim().to_string();
        }
    }
    use std::hash::BuildHasher;
    let r = || std::collections::hash_map::RandomState::new().hash_one(std::time::SystemTime::now());
    let k = format!("{:016x}{:016x}", r(), r());
    let _ = std::fs::create_dir_all(crate::seed::data_dir());
    let _ = std::fs::write(key_path(), &k);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(key_path(), std::fs::Permissions::from_mode(0o600));
    }
    k
}

fn pid_path() -> PathBuf {
    crate::seed::data_dir().join("instance.pid")
}

/// The process that last became the running ZenTorrent for this data folder, if that process
/// is still there and still a ZenTorrent (Windows gives the ids of ended processes to new
/// ones). For a start that finds the data in use but gets no answer: the one to offer to end.
pub fn running_pid() -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(pid_path()).ok()?.trim().parse().ok()?;
    (pid != std::process::id() && is_zentorrent(pid)).then_some(pid)
}

fn image_is_zentorrent(path: &str) -> bool {
    std::path::Path::new(path).file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().contains("zentorrent"))
}

#[cfg(windows)]
fn is_zentorrent(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    let mut name = [0u16; 1024];
    let mut len = name.len() as u32;
    // SAFETY: a process handle we opened and close; the buffer is ours and `len` is its size.
    let ok = unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = QueryFullProcessImageNameW(h, 0, name.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok
    };
    ok && image_is_zentorrent(&String::from_utf16_lossy(&name[..len as usize]))
}

#[cfg(not(windows))]
fn is_zentorrent(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|p| image_is_zentorrent(&p.to_string_lossy()))
}

/// The .torrent files and magnet links on the command line (as Windows passes a
/// double-clicked file), files made absolute for the running ZenTorrent.
pub fn to_open(args: &[String]) -> Vec<String> {
    args.iter()
        .skip(1)
        .filter_map(|a| {
            if a.starts_with("magnet:") {
                Some(a.clone())
            } else if a.to_ascii_lowercase().ends_with(".torrent") {
                std::path::absolute(a).ok().map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect()
}

/// At start: become the running ZenTorrent, or hand `open` to the one running.
pub fn start(open: &[String], show: bool) -> Start {
    let addr = addr();
    if let Ok(l) = TcpListener::bind(addr) {
        key();
        // For a later start that gets no answer from this one (see `running_pid`).
        let _ = std::fs::write(pid_path(), std::process::id().to_string());
        return Start::Primary(l);
    }
    // The port is taken: the running ZenTorrent (perhaps still starting), else something else.
    let req = Request { open: open.to_vec(), show };
    for _ in 0..10 {
        match send(addr, &req) {
            Ok(None) => return Start::HandedOff,
            Ok(Some(pid)) => return Start::Hung(pid),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
    Start::Alone
}

fn encode(key: &str, req: &Request) -> String {
    let mut msg = format!("{key}\n");
    for o in &req.open {
        msg += &format!("open\t{o}\n");
    }
    if req.show {
        msg += "show\n";
    }
    msg + ".\n"
}

/// The request in a message, if its first line is the key.
fn decode(key: &str, r: impl BufRead) -> Option<Request> {
    let mut lines = r.lines();
    if lines.next()?.ok()?.trim() != key {
        return None;
    }
    let mut req = Request::default();
    for line in lines {
        let line = line.ok()?;
        if line == "." {
            return Some(req);
        }
        if let Some(o) = line.strip_prefix("open\t") {
            req.open.push(o.to_string());
        } else if line == "show" {
            req.show = true;
        }
    }
    None
}

/// Hand `req` over. Ok(None): taken; Ok(Some(pid)): ZenTorrent is running but frozen.
fn send(addr: SocketAddr, req: &Request) -> std::io::Result<Option<u32>> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    // The running one first asks its own window whether it answers (up to 4 s).
    s.set_read_timeout(Some(Duration::from_secs(8)))?;
    s.write_all(encode(&key(), req).as_bytes())?;
    let mut ack = String::new();
    BufReader::new(&s).read_line(&mut ack)?;
    match ack.trim() {
        "ok" => Ok(None),
        a => match a.strip_prefix("hung ").and_then(|p| p.parse().ok()) {
            Some(pid) => Ok(Some(pid)),
            None => Err(std::io::Error::other("not a ZenTorrent")),
        },
    }
}

/// The running ZenTorrent: hears second starts on its own thread. This thread answers even
/// when the window is frozen, so it asks `alive` first: a frozen one says "hung <pid>", and
/// the new start offers to end it instead of handing over to a window that never comes.
pub fn listen(l: TcpListener, alive: impl Fn() -> bool + Send + 'static, on: impl Fn(Request) + Send + 'static) {
    let key = key();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(s) = conn else { continue };
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            if let Some(req) = decode(&key, BufReader::new(&s)) {
                if alive() {
                    let _ = (&s).write_all(b"ok\n");
                    on(req);
                } else {
                    let _ = (&s).write_all(format!("hung {}\n", std::process::id()).as_bytes());
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_needs_the_key() {
        let req = Request { open: vec!["C:\\Users\\x\\Downloads\\a.torrent".into(), "magnet:?xt=urn:btih:ab&dn=x".into()], show: true };
        let msg = encode("k1", &req);
        assert_eq!(decode("k1", msg.as_bytes()), Some(req));
        assert_eq!(decode("other", msg.as_bytes()), None, "wrong key");
        assert_eq!(decode("k1", "k1\nopen\tx\n".as_bytes()), None, "cut off before the end mark");
    }

    #[test]
    fn what_to_open_from_the_command_line() {
        let args: Vec<String> = ["zentorrent.exe", "--autostart", "magnet:?xt=urn:btih:ab", "a.TORRENT", "notes.txt"].map(String::from).into();
        let got = to_open(&args);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], "magnet:?xt=urn:btih:ab");
        assert!(std::path::Path::new(&got[1]).is_absolute() && got[1].ends_with("a.TORRENT"));
    }

    #[test]
    fn the_port_is_the_same_for_every_version() {
        assert_eq!(fnv(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn the_torrent_port_is_never_the_one_zentorrent_port() {
        // Up to 0.10.31 the torrent port was 20000 + hash % 40000, which for every second
        // data folder is this module's port, 40000 + hash % 20000.
        let mut clashed = 0;
        for i in 0..2000 {
            let dir = format!("C:\\Users\\user{i}\\AppData\\Roaming\\zentorrent");
            let (own, torrents) = (port_of(&dir), crate::listen_port_of(&dir));
            let before = 20_000 + (fnv(dir.as_bytes()) % 40_000) as u16;
            assert!((40_000..60_000).contains(&own) && (20_000..40_000).contains(&torrents), "{dir}: {own} {torrents}");
            if before == own {
                clashed += 1;
            } else {
                assert_eq!(torrents, before, "an install whose ports were apart keeps its torrent port");
            }
        }
        assert!(clashed > 500, "the old clash is in this sample ({clashed} of 2000)");
    }

    #[test]
    fn only_a_zentorrent_counts_as_the_running_one() {
        assert!(image_is_zentorrent("zentorrent-0.10.31-windows-x64.exe"));
        assert!(image_is_zentorrent(&std::env::temp_dir().join("ZenTorrent").to_string_lossy()));
        assert!(!image_is_zentorrent(&std::env::temp_dir().join("zentorrent").join("explorer.exe").to_string_lossy()), "its folder does not count");
        assert!(!is_zentorrent(0), "no such process");
    }
}
