//! Downloads that a network or VPN drop left standing still start again by themselves.
//!
//! What happened (Viktor, 2026-12-12): the VPN drops or loses its connection, comes back,
//! and the downloads stay at 0 until each one is paused and resumed by hand. Why: every
//! peer whose connection failed during the drop waits before it is tried again, and the
//! wait grows with each failure. librqbit's schedule was 10 s, 1 min, 6 min, 36 min, then
//! an hour, so a drop of two minutes left the whole swarm "dead" for half an hour or more,
//! and a peer the tracker names again is not retried early (it is already known). Pause +
//! resume throws that state away and asks the trackers and the DHT afresh.
//!
//! This file does two things, for a download that should be getting data:
//! * **retry**: when it was getting data in this run and now has none and no connected
//!   peer for [`RETRY_SECS`], every peer waiting out a failed connection is dialled again
//!   at once (`retry_dead_peers`, a ZenTorrent patch in the vendored librqbit), every
//!   30 s (every 2 min once it has been quiet for 10 min). Cheap: a few connection
//!   attempts, nothing asked of the trackers. This is what starts it again within about
//!   half a minute of the connection coming back.
//! * **restart**: pause + resume (no data is checked again, nothing is lost), which also
//!   asks the trackers and the DHT for peers afresh, when:
//! * **the network came back**: this computer's addresses changed (a VPN adapter went and
//!   came back) and then held still for [`SETTLE_SECS`], and the download has had no data
//!   for [`QUIET_SECS`]; or
//! * **it stalled**: it was getting data or had peers in this run, and has now had no data
//!   and no connected peer for [`STALL_SECS`] (the VPN reconnected without its addresses
//!   changing, a Wi-Fi blip). Restarted again at most every 2, 4, 8, then 10 minutes
//!   while it stays still, so a download whose swarm really is gone is not hammered.
//!   Retries go on in between.
//!
//! The vendored librqbit also retries a failed peer sooner now (10 s doubling up to
//! 10 minutes, see vendor/README-zentorrent.md), which helps when only some peers drop.
//! The decision ([`Watchdog::step`]) is plain data in and out, tested with a made-up clock.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use librqbit::{ManagedTorrent, Session};

/// A download that was getting data, now with no data and no connected peer this long, is restarted.
pub const STALL_SECS: f64 = 90.0;
/// After this computer's addresses change, wait until they have held still this long: a
/// VPN that is reconnecting changes them several times.
pub const SETTLE_SECS: f64 = 8.0;
/// When the network came back: the downloads with no data for at least this long are restarted.
pub const QUIET_SECS: f64 = 20.0;
/// While a download stays still, the gap between restarts doubles from this…
pub const FIRST_GAP: f64 = 120.0;
/// …up to this.
pub const MAX_GAP: f64 = 600.0;
/// Never two restarts of one download closer together than this (a VPN going up and down).
pub const MIN_GAP: f64 = 60.0;
/// A download that was getting data, now with no data and no connected peer this long,
/// has its waiting peers dialled again ([`Act::Retry`])…
pub const RETRY_SECS: f64 = 30.0;
/// …every this often…
pub const RETRY_EVERY: f64 = 30.0;
/// …and once it has been quiet this long, only every [`RETRY_LATE`].
pub const LATE_SECS: f64 = 600.0;
pub const RETRY_LATE: f64 = 120.0;
/// How often the torrents are looked at.
pub const EVERY: Duration = Duration::from_secs(5);

/// What one torrent looks like right now.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen {
    /// Bytes received from peers since the torrent last started (0 again after a restart).
    pub fetched: u64,
    /// Peers connected and talking.
    pub live_peers: u32,
    /// Running, not finished, no error: it should be getting data.
    pub wants_data: bool,
}

/// What to do with a download that stands still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Dial its waiting peers again now.
    Retry,
    /// Pause and resume it: also new peers from the trackers and the DHT.
    Restart(Why),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The network's addresses changed and settled.
    NetworkBack,
    /// No data and no peers for [`STALL_SECS`].
    Stalled,
}

#[derive(Debug)]
struct Memory {
    fetched: u64,
    /// When data last arrived (or when the torrent last started wanting it).
    last_data: f64,
    /// It got data or had a connected peer at some point in this run.
    had_swarm: bool,
    /// Restarts since data last arrived.
    restarts: u32,
    /// The earliest the next "stalled" restart may happen.
    next_ok: f64,
    last_restart: Option<f64>,
    /// The last time its peers were dialled again (a restart counts).
    last_retry: Option<f64>,
    /// It wanted data at the last look (its quiet time counts from when it began to).
    wanted: bool,
}

/// Remembers each torrent between looks, and whether the network changed.
#[derive(Debug, Default)]
pub struct Watchdog {
    torrents: HashMap<String, Memory>,
    net: Option<u64>,
    net_changed: Option<f64>,
    net_pending: bool,
}

/// The wait before restart number `n + 1` of a download that stays still.
pub fn gap(n: u32) -> f64 {
    (FIRST_GAP * 2f64.powi(n.saturating_sub(1).min(16) as i32)).min(MAX_GAP)
}

impl Watchdog {
    /// One look. `now`: seconds on any clock that only goes forward. `net`: a fingerprint
    /// of this computer's addresses (None: unknown). `torrents`: (info-hash, what it looks
    /// like). Returns what to do with which torrent.
    pub fn step(&mut self, now: f64, net: Option<u64>, torrents: &[(String, Seen)]) -> Vec<(String, Act)> {
        if let Some(fp) = net {
            if self.net.is_some_and(|old| old != fp) {
                self.net_changed = Some(now);
                self.net_pending = true;
            }
            self.net = Some(fp);
        }
        let net_back = self.net_pending && self.net_changed.is_some_and(|t| now - t >= SETTLE_SECS);
        if net_back {
            self.net_pending = false;
        }
        // Removed torrents are forgotten; paused ones are remembered (their restarts count on).
        self.torrents.retain(|k, _| torrents.iter().any(|(h, _)| h == k));
        let mut out = Vec::new();
        for (hash, s) in torrents {
            let m = self.torrents.entry(hash.clone()).or_insert(Memory {
                fetched: s.fetched,
                last_data: now,
                had_swarm: false,
                restarts: 0,
                next_ok: 0.0,
                last_restart: None,
                last_retry: None,
                wanted: false,
            });
            if s.fetched > m.fetched {
                // Data again: the waits between restarts start over.
                m.last_data = now;
                m.had_swarm = true;
                m.restarts = 0;
                m.next_ok = 0.0;
            }
            m.fetched = s.fetched;
            if s.live_peers > 0 {
                m.had_swarm = true;
            }
            if !s.wants_data {
                // Paused, finished, checking: the quiet time starts when it wants data again.
                m.wanted = false;
                continue;
            }
            if !m.wanted {
                m.wanted = true;
                m.last_data = now;
            }
            let quiet = now - m.last_data;
            let spaced = m.last_restart.is_none_or(|t| now - t >= MIN_GAP);
            let why = if net_back && quiet >= QUIET_SECS && spaced {
                Some(Why::NetworkBack)
            } else if m.had_swarm && s.live_peers == 0 && quiet >= STALL_SECS && now >= m.next_ok && spaced {
                Some(Why::Stalled)
            } else {
                None
            };
            if let Some(w) = why {
                m.restarts += 1;
                m.next_ok = now + gap(m.restarts);
                m.last_restart = Some(now);
                m.last_retry = Some(now);
                out.push((hash.clone(), Act::Restart(w)));
                continue;
            }
            let every = if quiet >= LATE_SECS { RETRY_LATE } else { RETRY_EVERY };
            if m.had_swarm && s.live_peers == 0 && quiet >= RETRY_SECS && m.last_retry.is_none_or(|t| now - t >= every) {
                m.last_retry = Some(now);
                out.push((hash.clone(), Act::Retry));
            }
        }
        out
    }
}

// ── this computer's addresses ───────────────────────────────────────────────

fn counts(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => !a.is_loopback() && !a.is_unspecified() && !a.is_link_local(),
        IpAddr::V6(a) => !a.is_loopback() && !a.is_unspecified() && (a.segments()[0] & 0xffc0) != 0xfe80,
    }
}

/// A fingerprint of every network adapter's addresses (loopback and link-local left
/// out): it changes when a VPN adapter goes away or comes back, or Wi-Fi changes.
/// None when the system would not say.
pub fn fingerprint() -> Option<u64> {
    use network_interface::{NetworkInterface, NetworkInterfaceConfig};
    let mut all: Vec<String> = NetworkInterface::show()
        .ok()?
        .into_iter()
        .flat_map(|i| {
            let name = i.name;
            i.addr.into_iter().map(|a| a.ip()).filter(|ip| counts(*ip)).map(move |ip| format!("{name}={ip}"))
        })
        .collect();
    all.sort();
    all.dedup();
    let h = blake3::hash(all.join("\n").as_bytes());
    let v = u64::from_le_bytes(h.as_bytes()[..8].try_into().ok()?);
    Some(v.max(1)) // 0 means "unknown" between the threads
}

/// Reads the fingerprint every few seconds on its own thread (asking the system can take
/// a moment on Windows; the window must not wait for it).
fn watch_addresses() -> Arc<AtomicU64> {
    let fp = Arc::new(AtomicU64::new(0));
    let out = fp.clone();
    let _ = std::thread::Builder::new().name("netwatch".into()).spawn(move || {
        loop {
            fp.store(fingerprint().unwrap_or(0), Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(4));
        }
    });
    out
}

// ── the glue: real torrents ─────────────────────────────────────────────────

fn seen_of(h: &ManagedTorrent) -> Seen {
    let s = h.stats();
    let live = s.live.as_ref();
    Seen {
        fetched: live.map(|l| l.snapshot.fetched_bytes).unwrap_or(0),
        live_peers: live.map(|l| l.snapshot.peer_stats.live).unwrap_or(0),
        wants_data: live.is_some() && !s.finished && s.error.is_none() && !h.is_paused(),
    }
}

/// The watchdog with real torrents: shared by the window and `zentorrent serve`.
pub struct Guard {
    dog: Watchdog,
    net: Arc<AtomicU64>,
    born: Instant,
    at: Instant,
}

impl Default for Guard {
    fn default() -> Self {
        Self::new()
    }
}

impl Guard {
    pub fn new() -> Guard {
        Guard { dog: Watchdog::default(), net: watch_addresses(), born: Instant::now(), at: Instant::now() }
    }

    /// True once every [`EVERY`] (and then counts from now): time for a look.
    pub fn due(&mut self) -> bool {
        if self.at.elapsed() < EVERY {
            return false;
        }
        self.at = Instant::now();
        true
    }

    /// Look at the torrents (name, handle): dial the waiting peers of the ones the network
    /// left standing still, restart those still for longer. Returns (name, why) for each
    /// restart begun (retries are quiet). Call when [`Guard::due`].
    pub fn check<'a>(
        &mut self,
        rt: &tokio::runtime::Handle,
        sess: &Arc<Session>,
        torrents: impl Iterator<Item = (&'a str, &'a Arc<ManagedTorrent>)>,
    ) -> Vec<(String, Why)> {
        let list: Vec<(&str, &Arc<ManagedTorrent>)> = torrents.collect();
        let seen: Vec<(String, Seen)> = list.iter().map(|(_, h)| (h.info_hash().as_string(), seen_of(h))).collect();
        let net = match self.net.load(Ordering::Relaxed) {
            0 => None,
            v => Some(v),
        };
        let mut done = Vec::new();
        for (hash, act) in self.dog.step(self.born.elapsed().as_secs_f64(), net, &seen) {
            let Some((name, h)) = list.iter().find(|(_, h)| h.info_hash().as_string() == hash) else { continue };
            let why = match act {
                Act::Retry => {
                    if let Some(live) = h.live() {
                        live.retry_dead_peers();
                    }
                    continue;
                }
                Act::Restart(why) => why,
            };
            let (sess, h) = (sess.clone(), Arc::clone(h));
            rt.spawn(async move {
                // Paused by the user meanwhile: leave it.
                if h.is_paused() || sess.pause(&h).await.is_err() {
                    return;
                }
                // Resuming must not fail quietly: a download left paused would look stopped by hand.
                for _ in 0..3 {
                    if sess.unpause(&h).await.is_ok() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                tracing::warn!("network watchdog: could not resume {} after a restart", h.info_hash().as_string());
            });
            done.push((name.to_string(), why));
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(fetched: u64, peers: u32) -> Seen {
        Seen { fetched, live_peers: peers, wants_data: true }
    }

    type Log = Vec<(f64, String, Act)>;

    /// Steps the watchdog from `from` to `to` (5 s apart), each torrent as `f(now)` says.
    fn run(dog: &mut Watchdog, from: f64, to: f64, net: impl Fn(f64) -> Option<u64>, f: impl Fn(f64) -> Vec<(String, Seen)>) -> Log {
        let mut out = Vec::new();
        let mut t = from;
        while t <= to {
            for (h, a) in dog.step(t, net(t), &f(t)) {
                out.push((t, h, a));
            }
            t += 5.0;
        }
        out
    }

    fn restarts(r: &Log) -> Vec<(f64, &str, Why)> {
        r.iter().filter_map(|(t, h, a)| match a {
            Act::Restart(w) => Some((*t, h.as_str(), *w)),
            Act::Retry => None,
        }).collect()
    }

    fn retries(r: &Log) -> Vec<f64> {
        r.iter().filter(|x| x.2 == Act::Retry).map(|x| x.0).collect()
    }

    #[test]
    fn a_vpn_drop_that_leaves_the_download_still() {
        // Data flows to t=100, the VPN drops (no data, no peers), comes back at t=220 with
        // the same addresses (WireGuard keeps its inner address), peers stay in their waits.
        let mut dog = Watchdog::default();
        let seen = |t: f64| {
            let s = if t <= 100.0 { running((t * 1000.0) as u64, 12) } else { running(100_000, 0) };
            vec![("a".to_string(), s)]
        };
        let r = run(&mut dog, 0.0, 400.0, |_| Some(7), seen);
        // Its waiting peers are dialled again 30 s after the last data, then every 30 s:
        // once the connection is back, it starts again within about half a minute.
        assert_eq!(retries(&r)[..2], [130.0, 160.0], "{r:?}");
        assert!(retries(&r).windows(2).all(|w| w[1] - w[0] <= 60.0), "{r:?}");
        // 90 s after the last data a full restart (new peers from the trackers), then the
        // next after FIRST_GAP (120 s), not every 5 s.
        assert_eq!(restarts(&r), vec![(190.0, "a", Why::Stalled), (310.0, "a", Why::Stalled)], "{r:?}");
    }

    #[test]
    fn a_long_quiet_download_is_retried_less_often() {
        let mut dog = Watchdog::default();
        let seen = |t: f64| vec![("a".to_string(), if t <= 100.0 { running((t * 10.0) as u64, 2) } else { running(1000, 0) })];
        let r = run(&mut dog, 0.0, 1600.0, |_| Some(1), seen);
        let late: Vec<f64> = r.iter().filter(|x| x.0 >= 700.0).map(|x| x.0).collect();
        assert!(late.windows(2).all(|w| w[1] - w[0] >= RETRY_LATE), "after 10 quiet minutes, every 2 min at most: {r:?}");
        assert!(late.len() >= 4, "but it keeps trying: {r:?}");
    }

    #[test]
    fn the_gap_between_restarts_grows_and_stops_at_ten_minutes() {
        assert_eq!([gap(1), gap(2), gap(3), gap(4), gap(5), gap(40)], [120.0, 240.0, 480.0, 600.0, 600.0, 600.0]);
    }

    #[test]
    fn when_the_vpn_adapter_comes_back_every_quiet_download_restarts() {
        // Two downloads, quiet since t=50 (the drop). The adapter disappears at t=60
        // (fingerprint 1 → 2) and returns at t=180 (→ 3). 8 s after it settled, both
        // restart at once (new peers from the trackers). One that kept getting data
        // (another route) is left alone.
        let mut dog = Watchdog::default();
        let net = |t: f64| Some(if t < 60.0 { 1 } else if t < 180.0 { 2 } else { 3 });
        let seen = |t: f64| {
            let quiet = if t <= 50.0 { (t * 10.0) as u64 } else { 500 };
            vec![
                ("a".to_string(), running(quiet, if t <= 50.0 { 5 } else { 0 })),
                ("b".to_string(), running(quiet, if t <= 50.0 { 3 } else { 0 })),
                ("c".to_string(), running((t * 10.0) as u64, 4)),
            ]
        };
        let r = run(&mut dog, 0.0, 200.0, net, seen);
        // The drop itself (t=60, settled at 70) also counts as a change; that restart is
        // harmless. The one that matters comes 8 s after the adapter returned.
        let back: Vec<(f64, &str, Why)> = restarts(&r).into_iter().filter(|x| x.0 >= 180.0).collect();
        assert_eq!(back, vec![(190.0, "a", Why::NetworkBack), (190.0, "b", Why::NetworkBack)], "{r:?}");
        assert!(r.iter().all(|x| x.1 != "c"), "a download still getting data is never touched: {r:?}");
    }

    #[test]
    fn a_flapping_network_does_not_restart_on_every_flap() {
        // The fingerprint changes every 5 s for a minute: it never holds still 8 s, so
        // nothing happens until it does.
        let mut dog = Watchdog::default();
        let net = |t: f64| Some(if t < 100.0 { 1 } else if t < 160.0 { ((t / 5.0) as u64) % 2 + 10 } else { 99 });
        let seen = |_t: f64| vec![("a".to_string(), running(0, 0))];
        let r = run(&mut dog, 0.0, 200.0, net, seen);
        assert_eq!(restarts(&r), vec![(170.0, "a", Why::NetworkBack)], "{r:?}");
        assert!(retries(&r).is_empty(), "it never had a peer: nothing to dial again: {r:?}");
    }

    #[test]
    fn paused_finished_and_never_started_downloads_are_left_alone() {
        let mut dog = Watchdog::default();
        let paused = Seen { fetched: 0, live_peers: 0, wants_data: false };
        // A torrent that never had a peer in this run (a dead swarm, or the VPN was already
        // down at start): no retries or restarts every few minutes; only a network change.
        let r = run(&mut dog, 0.0, 1000.0, |_| Some(1), |_| vec![("p".to_string(), paused), ("never".to_string(), running(0, 0))]);
        assert!(r.is_empty(), "{r:?}");
    }

    #[test]
    fn a_resumed_download_gets_its_full_quiet_time() {
        // Got data, paused by the user for ten minutes, resumed: connecting takes a moment,
        // it must not be retried or restarted the instant it is resumed.
        let mut dog = Watchdog::default();
        let seen = |t: f64| {
            let s = if t < 50.0 {
                running((t * 100.0) as u64, 3)
            } else if t < 650.0 {
                Seen { fetched: 0, live_peers: 0, wants_data: false }
            } else {
                running(0, 0)
            };
            vec![("a".to_string(), s)]
        };
        let r = run(&mut dog, 0.0, 760.0, |_| Some(1), seen);
        assert_eq!(retries(&r).first(), Some(&680.0), "30 s after it was resumed at 650: {r:?}");
        assert_eq!(restarts(&r).first().map(|x| x.0), Some(740.0), "90 s after it was resumed: {r:?}");
    }

    #[test]
    fn data_again_resets_the_wait() {
        // Stalled twice (190, 310), then data flows again at 320–400, then stalls: the
        // gap is back to the first one.
        let mut dog = Watchdog::default();
        let seen = |t: f64| {
            let s = if t <= 100.0 {
                running((t * 10.0) as u64, 4)
            } else if (320.0..=400.0).contains(&t) {
                running((t * 10.0) as u64, 4) // after the restart: counting from 0 again, then up
            } else if t < 320.0 {
                running(0, 0)
            } else {
                running(4000, 0)
            };
            vec![("a".to_string(), s)]
        };
        let r = run(&mut dog, 0.0, 700.0, |_| Some(1), seen);
        let times: Vec<f64> = restarts(&r).iter().map(|x| x.0).collect();
        assert_eq!(times, vec![190.0, 310.0, 490.0, 610.0], "{r:?}");
    }

    #[test]
    fn addresses_that_do_not_count() {
        assert!(!counts("127.0.0.1".parse().unwrap()));
        assert!(!counts("169.254.3.4".parse().unwrap()));
        assert!(!counts("fe80::1".parse().unwrap()));
        assert!(!counts("::1".parse().unwrap()));
        assert!(counts("10.2.0.2".parse().unwrap()), "a VPN adapter's address");
        assert!(counts("2a01:4f8::1".parse().unwrap()));
    }

    /// End to end with real engines, on this machine only (run by hand, a few minutes):
    ///   ZT_E2E_DIR=<scratch folder> fluxc test --release -- --ignored e2e_ --nocapture
    /// A seeder and a downloader (two librqbit sessions), a tracker that names the seeder
    /// by a relay's address, and the relay standing in for the VPN: its open connections
    /// are cut and new ones refused for ZT_E2E_OUTAGE seconds (default 120), then it is
    /// back. Prints how long after the path came back data flowed again.
    /// ZT_E2E_NO_WATCHDOG=1 runs it without the watchdog (the control: only librqbit's own
    /// peer retries).
    #[test]
    #[ignore]
    fn e2e_a_cut_and_restored_path() {
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Some(dir) = std::env::var_os("ZT_E2E_DIR").map(std::path::PathBuf::from) else {
            eprintln!("set ZT_E2E_DIR to a scratch folder");
            return;
        };
        let outage: f64 = std::env::var("ZT_E2E_OUTAGE").ok().and_then(|v| v.parse().ok()).unwrap_or(120.0);
        let watchdog = std::env::var_os("ZT_E2E_NO_WATCHDOG").is_none();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let (seed_dir, leech_dir) = (dir.join("seed"), dir.join("leech"));
            let _ = std::fs::remove_dir_all(&leech_dir);
            std::fs::create_dir_all(&seed_dir).unwrap();
            std::fs::create_dir_all(&leech_dir).unwrap();
            let blob = seed_dir.join("blob.bin");
            if !blob.exists() {
                let (mut x, mut buf) = (0x9E37_79B9_7F4A_7C15u64, Vec::with_capacity(48 << 20));
                while buf.len() < 48 << 20 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    buf.extend_from_slice(&x.to_le_bytes());
                }
                std::fs::write(&blob, &buf).unwrap();
            }

            // The relay ("the VPN"): 127.0.0.1:relay → the seeder. Cut = open pipes closed,
            // the port closed (connections refused); back = listening again.
            let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let relay_port = relay.local_addr().unwrap().port();
            let up = Arc::new(AtomicBool::new(true));
            let cuts = Arc::new(AtomicU64::new(0));

            // The tracker: every announce gets the relay's address.
            let tracker = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let tracker_port = tracker.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut c, _)) = tracker.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = c.read(&mut buf).await;
                        let mut body = b"d8:intervali1800e5:peers6:".to_vec();
                        body.extend([127, 0, 0, 1]);
                        body.extend(relay_port.to_be_bytes());
                        body.push(b'e');
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = c.write_all(head.as_bytes()).await;
                        let _ = c.write_all(&body).await;
                    });
                }
            });

            let torrent = librqbit::create_torrent(
                &blob,
                librqbit::CreateTorrentOptions {
                    name: Some("blob.bin"),
                    trackers: vec![format!("http://127.0.0.1:{tracker_port}/announce")],
                    piece_length: Some(256 * 1024),
                },
                &librqbit::spawn_utils::BlockingSpawner::new(4),
            )
            .await
            .unwrap();
            let bytes = torrent.as_bytes().unwrap();

            let quiet = |listen: Option<librqbit::ListenerOptions>, trackers: bool, up_bps: Option<u32>| librqbit::SessionOptions {
                dht: None,
                disable_trackers: !trackers,
                persistence: None,
                fastresume: false,
                listen,
                disable_local_service_discovery: true,
                ratelimits: librqbit::limits::LimitsConfig { upload_bps: up_bps.and_then(std::num::NonZeroU32::new), download_bps: None },
                ..Default::default()
            };
            let listen = librqbit::ListenerOptions {
                mode: librqbit::ListenerMode::TcpOnly,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                enable_upnp_port_forwarding: false,
                ..Default::default()
            };
            // The seeder sends 1 MiB/s, so the download takes long enough to cut it halfway.
            let seeder = Session::new_with_opts(seed_dir.clone(), quiet(Some(listen), false, Some(1 << 20))).await.unwrap();
            let seed_port = seeder.listen_addr().unwrap().port();
            let add = |folder: &std::path::Path| librqbit::AddTorrentOptions {
                output_folder: Some(folder.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            };
            let s = seeder.add_torrent(librqbit::AddTorrent::from_bytes(bytes.clone()), Some(add(&seed_dir))).await.unwrap();
            let sh = s.into_handle().unwrap();
            while !sh.stats().finished {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }

            {
                let (up, cuts) = (up.clone(), cuts.clone());
                tokio::spawn(async move {
                    let mut listener = Some(relay);
                    loop {
                        if !up.load(Ordering::Relaxed) {
                            listener = None;
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                        if listener.is_none() {
                            listener = tokio::net::TcpListener::bind(("127.0.0.1", relay_port)).await.ok();
                        }
                        let Some(l) = listener.as_ref() else { continue };
                        let Ok(Ok((mut a, _))) = tokio::time::timeout(Duration::from_millis(100), l.accept()).await else { continue };
                        let (cuts, mine) = (cuts.clone(), cuts.load(Ordering::Relaxed));
                        tokio::spawn(async move {
                            let Ok(mut b) = tokio::net::TcpStream::connect(("127.0.0.1", seed_port)).await else { return };
                            tokio::select! {
                                _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                                _ = async { while cuts.load(Ordering::Relaxed) == mine { tokio::time::sleep(Duration::from_millis(50)).await } } => {}
                            }
                        });
                    }
                });
            }

            let leecher = Session::new_with_opts(leech_dir.clone(), quiet(None, true, None)).await.unwrap();
            let l = leecher.add_torrent(librqbit::AddTorrent::from_bytes(bytes), Some(add(&leech_dir))).await.unwrap();
            let h = l.into_handle().unwrap();
            let mut guard = Guard::new();
            let t0 = Instant::now();
            let (mut cut_at, mut back_at, mut back_have, mut again_at) = (None::<f64>, None::<f64>, 0u64, None::<f64>);
            println!("watchdog {}, outage {outage} s", if watchdog { "ON" } else { "OFF (control)" });
            let mut last_print = -10.0;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let el = t0.elapsed().as_secs_f64();
                let st = h.stats();
                let have = st.progress_bytes;
                let ps = st.live.as_ref().map(|l| { let p = &l.snapshot.peer_stats; (p.live, p.dead, p.queued, p.connecting) });
                if el - last_print >= 5.0 {
                    last_print = el;
                    let p = ps.map(|(live, dead, queued, connecting)| format!("live {live} dead {dead} queued {queued} connecting {connecting}")).unwrap_or_else(|| "(not live)".into());
                    println!("{el:6.1}s  have {:5.1} MiB  {p}", have as f64 / 1048576.0);
                }
                if cut_at.is_none() && have >= 8 << 20 {
                    up.store(false, Ordering::Relaxed);
                    cuts.fetch_add(1, Ordering::Relaxed);
                    cut_at = Some(el);
                    println!("{el:6.1}s  --- path CUT (the VPN drops)");
                }
                if let (Some(c), None) = (cut_at, back_at) {
                    if el - c >= outage {
                        up.store(true, Ordering::Relaxed);
                        back_at = Some(el);
                        back_have = have;
                        println!("{el:6.1}s  --- path BACK");
                    }
                }
                if let (Some(b), None) = (back_at, again_at) {
                    if have > back_have {
                        again_at = Some(el);
                        println!("{el:6.1}s  === data again, {:.1} s after the path came back", el - b);
                    }
                }
                if watchdog && guard.due() {
                    for (_, why) in guard.check(&tokio::runtime::Handle::current(), &leecher, std::iter::once(("blob", &h))) {
                        println!("{el:6.1}s  --- watchdog restart ({why:?})");
                    }
                }
                if st.finished || again_at.is_some_and(|a| el - a > 15.0) || back_at.is_some_and(|b| el - b > 900.0) {
                    break;
                }
            }
            let took = again_at.zip(back_at).map(|(a, b)| a - b);
            println!("RESULT watchdog={watchdog} outage={outage} s → data again after {took:?} s");
            assert!(took.is_some(), "no data within 15 min of the path coming back");
        });
    }
}
