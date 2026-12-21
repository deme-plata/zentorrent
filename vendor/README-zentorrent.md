# Vendored librqbit 9.0.1

An unmodified copy of librqbit 9.0.1 from crates.io (MIT OR Apache-2.0, see its LICENSE files),
plus the six changes described below. First, in `librqbit/src/torrent_state/live/mod.rs`:

```rust
pub fn ratelimits(&self) -> &Limits { &self.ratelimits }
```

Upstream sets a torrent's download/upload limits only when the torrent is added; the limiter
itself already supports changing them at runtime (`Limits::set_download_bps`). Exposing it lets
ZenTorrent's Details panel change one torrent's speed limits instantly, without removing and
re-adding (and re-hashing) the torrent.

To upgrade librqbit: copy the new version here, re-apply the getter (search "ZenTorrent patch"),
and bump the version in Cargo.toml.

Second (VPN, `src/vpn.rs`), in `librqbit/src/session.rs` where the HTTP client gets its proxy:
`socks5://` is rewritten to `socks5h://`, so tracker host names are resolved by the proxy (the
IronTunnel relay) instead of locally. Measured before the patch: one DNS query per tracker name
from the ZenTorrent process to the local resolver while every byte of traffic was tunnelled.
Only runs when a proxy is configured, i.e. only with the VPN on.

Third (2026-10-10), in `librqbit/src/session_persistence/json.rs`: every file the session store
writes (`session.json` via its `.tmp`, the `.bitv` progress files, the stored `.torrent` copies) is
flushed and `sync_all`ed before it is renamed into place or dropped. Upstream calls `write_all` on a
tokio `File` and renames straight after; tokio only *queues* that write, so an exit right after a
save (closing ZenTorrent) left `session.json` EMPTY — and the engine then refuses to start
("error deserializing session database: EOF while parsing"). Search "ZenTorrent patch".

Fourth (2026-10-12), in `librqbit/src/storage/` and `torrent_state/live/mod.rs`: files are opened
**read-only**, get write access only when data is written to them (`OpenedFile::ensure_writable`),
and lose it again once every piece of the file has completed (`TorrentStorage::on_file_completed`,
called from `on_piece_completed`; upstream had the comment "reopen it read only" but no reopen).
`ensure_file_length` leaves a file that already has its length alone. Why: upstream kept every
file open read+write while seeding, and on Windows a handle with write access blocks programs
that open files sharing reads only. WinRAR could not extract finished RAR sets ("the process
cannot access the file because it is being used by another process", Viktor 2026-10-12, three
torrents). Measured on Linux via /proc/<pid>/fdinfo: 0.8.4 seeding = O_RDWR on every file; patched
= O_RDONLY on every file, including one downloaded during the run. Search "ZenTorrent patch".

Fifth (2026-10-18), in `librqbit/src/session_persistence/json.rs`: `next_id` hands each id out once
(`next_free`). Upstream returned "highest stored id + 1", and a torrent is stored only after its add
has finished, so adds at the same moment all got the same id and `add_torrent_internal` returned the
first torrent (AlreadyManaged) for the others: dropping three .torrent files on the window added one,
the other two vanished without an error (traced 2026-10-18: three adds, all `Ok(id 11)`, same
torrent). Search "ZenTorrent patch".

Fifth (2026-12-12), in `librqbit/src/torrent_state/live/peer/stats/atomic.rs` (`fn backoff`): a
peer whose connection failed is retried sooner. Upstream waits 10 s, then ×6 each time (1 min,
6 min, 36 min) up to an hour; a VPN or network drop of a minute or two therefore left every
peer of a download waiting half an hour or more, and the download stayed at 0 after the
connection was back until it was paused and resumed by hand (Viktor's report). Now ×2 up to
10 minutes (10 s, 20 s, 40 s, 80 s, 160 s, 320 s, 600 s …); the one-day limit after which a
peer is dropped is unchanged. ZenTorrent's own `src/netwatch.rs` additionally restarts a
download a drop left still. Search "ZenTorrent patch".

Sixth (2026-12-12), in `librqbit/src/torrent_state/live/mod.rs`: `TorrentStateLive::retry_dead_peers()`
puts every peer that waits out a failed connection (state Dead, dialled by us) back in the queue
at once, its wait starting over. The twin of upstream's `reconnect_all_not_needed_peers`. The
network watchdog calls it every 30 s while a download that was getting data has none and no
connected peer, so after a VPN drop it starts again within about half a minute of the
connection coming back, without asking the trackers (that is what its slower full restart
does). Search "ZenTorrent patch".

Seventh (2026-12-19), in `librqbit/src/session.rs`: the tracker client is built `.http1_only()`.
ZenTorrent 0.10.31 turns on reqwest's `http2` feature for Flux MoE's web search (DuckDuckGo
answers HTTP/1.1 with a robot check), and Cargo turns a feature on for every user of the same
crate, so without this line trackers reached over HTTPS would start getting HTTP/2. With it they
see exactly what they saw before. Search "ZenTorrent patch".

Eighth (2026-12-21), in `librqbit/src/session_persistence/json.rs` (`update_db`): a torrent's
`.torrent` copy is written beside its place, flushed and renamed in (complete or not there); one
that is already saved is left alone; and when it cannot be saved the torrent is not put on the
list (the add fails with the reason). Upstream truncated and rewrote every stored `.torrent` at
every start (each restored torrent is stored again), only warned when that failed, and listed
the torrent anyway. Found on a system drive with 0.3 GB free: `session.json` named a torrent
whose `.torrent` was not there. Search "ZenTorrent patch".

Ninth (2026-12-21), in `librqbit/src/session.rs` (the restore in `Session::new_with_opts`) and
`session_persistence/mod.rs` (`SerializedTorrent::has_torrent_bytes`): a stored torrent without
its `.torrent` file is skipped with a warning. Upstream re-adds it as a magnet inside
`new_with_opts`, which returns only when every restored add has finished; for a private torrent
no peer hands out the metadata, so the session never started. ZenTorrent calls `new_with_opts`
before its window exists: 0.10.31 did not open for two days (three hidden processes, nothing in
crash.log). `src/repair.rs` (`lost_torrents`) now puts the file back or takes the entry off the
list before the engine starts; this is the backstop. Search "ZenTorrent patch".
