//! Rebuilding a lost torrent list.
//!
//! The engine keeps its list of torrents in `<session folder>/session.json`,
//! and each torrent's metadata in `<info hash>.torrent` next to it. When
//! `session.json` is empty or unreadable — ZenTorrent ≤ 0.9.0 could leave it
//! empty when it closed mid-save — the engine refuses to start. Instead, the
//! damaged file is set aside and the list is rebuilt from the `.torrent` files:
//! each torrent goes back to the folder its files are found in on disk.
//!
//! The other way round, a healthy list can name a torrent whose `.torrent` file
//! is gone; the engine then waits for it and never starts (`lost_torrents`).

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

/// Repair `<dir>/session.json` if it is damaged. `saves` = folders torrents may
/// have been saved to (the current "Save to" first). Returns what was done.
pub fn session(dir: &Path, saves: &[PathBuf]) -> Option<String> {
    let db = dir.join("session.json");
    let bytes = std::fs::read(&db).ok()?;
    if serde_json::from_slice::<Value>(&bytes).is_ok_and(|v| v["torrents"].is_object()) {
        return None; // healthy
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let aside = dir.join(format!("session.json.damaged-{stamp}"));
    if let Err(e) = std::fs::rename(&db, &aside) {
        return Some(format!("the torrent list {} is damaged and could not be set aside: {e}", db.display()));
    }
    let mut torrents = Map::new();
    let mut found = 0usize;
    for t in plan(dir, saves) {
        found += t.found as usize;
        torrents.insert(torrents.len().to_string(), t.entry);
    }
    let n = torrents.len();
    let text = serde_json::to_vec(&json!({ "torrents": torrents })).unwrap_or_default();
    let tmp = dir.join("session.json.tmp");
    if let Err(e) = std::fs::write(&tmp, &text).and_then(|_| std::fs::rename(&tmp, &db)) {
        return Some(format!("could not rebuild the torrent list: {e}"));
    }
    Some(format!(
        "The saved torrent list was damaged, so it was rebuilt from the {n} saved torrents ({found} found on disk, \
         {} start from scratch). The damaged file is kept as {}.",
        n - found,
        aside.display()
    ))
}

/// Look after list entries whose `<info hash>.torrent` is gone (or empty). The engine would
/// ask such a torrent's peers for its metadata again before it starts at all, and for a
/// private torrent no peer hands that out: ZenTorrent then never opened, with no window and
/// nothing in crash.log (2026-12-19 to 21: one entry of 59, on a system drive with 0.3 GB
/// free). A copy with the same info hash in `saves` (where a browser keeps the .torrent
/// files it downloaded) is put back; without one the entry is taken off the list, and the
/// list as it was is kept beside it. Returns what was done.
pub fn lost_torrents(dir: &Path, saves: &[PathBuf]) -> Option<String> {
    let db = dir.join("session.json");
    let bytes = std::fs::read(&db).ok()?;
    let mut list: Value = serde_json::from_slice(&bytes).ok()?;
    let saved = |hash: &str| std::fs::metadata(dir.join(format!("{hash}.torrent"))).is_ok_and(|m| m.len() > 0);
    // (id in the list, info hash, where its files go)
    let lost: Vec<(String, String, String)> = list["torrents"]
        .as_object()?
        .iter()
        .filter_map(|(id, t)| {
            let hash = t["info_hash"].as_str()?;
            (!saved(hash)).then(|| (id.clone(), hash.to_string(), t["output_folder"].as_str().unwrap_or_default().to_string()))
        })
        .collect();
    if lost.is_empty() {
        return None;
    }
    let copies = copies_in(saves, &lost.iter().map(|l| l.1.as_str()).collect::<Vec<_>>());
    let (mut back, mut off) = (Vec::new(), Vec::new());
    for (id, hash, folder) in &lost {
        match copies.get(hash.as_str()) {
            Some(copy) if std::fs::copy(copy, dir.join(format!("{hash}.torrent"))).is_ok() => {
                back.push(copy.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| hash.clone()));
            }
            _ => off.push((id, format!("{folder} ({})", &hash[..hash.len().min(8)]))),
        }
    }
    let mut msg = format!("The saved .torrent file of {} torrent(s) was missing; ZenTorrent cannot start with that.", lost.len());
    if !back.is_empty() {
        msg += &format!(" Put back from your folders: {}.", back.join(", "));
    }
    if !off.is_empty() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let aside = dir.join(format!("session.json.before-repair-{stamp}"));
        if let Some(torrents) = list["torrents"].as_object_mut() {
            for (id, _) in &off {
                torrents.remove(id.as_str());
            }
        }
        let text = serde_json::to_vec(&list).unwrap_or_default();
        let tmp = dir.join("session.json.tmp");
        let names = off.iter().map(|o| o.1.as_str()).collect::<Vec<_>>().join(", ");
        match std::fs::copy(&db, &aside).and_then(|_| std::fs::write(&tmp, &text)).and_then(|_| std::fs::rename(&tmp, &db)) {
            Ok(()) => msg += &format!(" Taken off the list (add them again): {names}. The list as it was is kept as {}.", aside.display()),
            Err(e) => msg += &format!(" Could not take these off the list ({e}); they are left out of this run: {names}."),
        }
    }
    Some(msg)
}

/// The .torrent files in `folders` (not in folders inside them) that have one of these info hashes.
fn copies_in(folders: &[PathBuf], hashes: &[&str]) -> std::collections::HashMap<String, PathBuf> {
    let mut found = std::collections::HashMap::new();
    for f in folders {
        let Ok(rd) = std::fs::read_dir(f) else { continue };
        let mut files: Vec<PathBuf> =
            rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("torrent"))).collect();
        files.sort();
        for p in files {
            // A .torrent is small; something else with that ending is not read in.
            if std::fs::metadata(&p).map_or(true, |m| m.len() > 16 << 20) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else { continue };
            let Ok(t) = librqbit::torrent_from_bytes(&bytes) else { continue };
            let hash = t.info_hash.as_string();
            if hashes.contains(&hash.as_str()) {
                found.entry(hash).or_insert(p);
            }
        }
    }
    found
}

/// One torrent of a rebuilt list.
pub struct Planned {
    pub name: String,
    pub folder: PathBuf,
    /// Its files were found there (else it starts from scratch in `folder`).
    pub found: bool,
    entry: Value,
}

/// What a rebuild would do, without writing anything (`--repair-session`).
pub fn plan(dir: &Path, saves: &[PathBuf]) -> Vec<Planned> {
    // Torrents were saved to "Save to" or a folder in it (it is not remembered between runs).
    let mut bases: Vec<PathBuf> = Vec::new();
    for s in saves {
        bases.push(s.clone());
        if let Ok(rd) = std::fs::read_dir(s) {
            let mut subs: Vec<PathBuf> = rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
            subs.sort();
            bases.extend(subs);
        }
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "torrent")).collect())
        .unwrap_or_default();
    entries.sort();
    entries.iter().filter_map(|p| rebuild_one(p, &bases)).collect()
}

fn rebuild_one(path: &Path, saves: &[PathBuf]) -> Option<Planned> {
    let bytes = std::fs::read(path).ok()?;
    let t = librqbit::torrent_from_bytes(&bytes).ok()?;
    let hash = t.info_hash.as_string();
    let info = t.info.data.validate().ok()?;
    let name = info.name().map(|n| n.to_string());
    let files: Vec<PathBuf> = info.iter_file_details().map(|f| f.filename.to_pathbuf()).collect();
    let first = files.first()?;
    // Where the files are: a torrent's own folder (0.8.2+), or loose in the save folder (older).
    let candidates: Vec<PathBuf> = saves
        .iter()
        .flat_map(|s| [crate::torrent_folder(s, files.len(), name.as_deref()), s.clone()])
        .collect();
    let hit = candidates.iter().find(|c| c.join(first).exists()).cloned();
    let folder = hit.clone().unwrap_or_else(|| candidates.first().cloned().unwrap_or_default());
    Some(Planned {
        name: name.unwrap_or_else(|| hash.clone()),
        entry: json!({ "info_hash": hash, "trackers": [], "output_folder": folder, "only_files": null, "is_paused": false }),
        folder,
        found: hit.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn benc(v: &Value) -> Vec<u8> {
        match v {
            Value::Number(n) => format!("i{}e", n).into_bytes(),
            Value::String(s) => [format!("{}:", s.len()).into_bytes(), s.as_bytes().to_vec()].concat(),
            Value::Array(a) => [b"l".to_vec(), a.iter().flat_map(benc).collect(), b"e".to_vec()].concat(),
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                [b"d".to_vec(), keys.iter().flat_map(|k| [benc(&json!(k)), benc(&o[*k])].concat()).collect(), b"e".to_vec()].concat()
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn an_empty_list_is_rebuilt_from_the_torrent_files() {
        let root = std::env::temp_dir().join(format!("zt-repair-{}", std::process::id()));
        let (dir, save) = (root.join("session"), root.join("Downloads"));
        std::fs::create_dir_all(&dir).unwrap();
        // An album already downloaded into its own folder, and a single file not downloaded yet.
        let album = json!({"announce": "http://t/a", "info": {"name": "Artist - Album", "piece length": 16384, "pieces": "01234567890123456789",
            "files": [{"length": 1, "path": ["01.flac"]}, {"length": 1, "path": ["02.flac"]}]}});
        let single = json!({"announce": "http://t/a", "info": {"name": "film.mkv", "piece length": 16384, "pieces": "01234567890123456789", "length": 5}});
        for (n, t) in [("a", &album), ("b", &single)] {
            std::fs::write(dir.join(format!("{n}.torrent")), benc(t)).unwrap();
        }
        std::fs::create_dir_all(save.join("Artist - Album")).unwrap();
        std::fs::write(save.join("Artist - Album/01.flac"), b"x").unwrap();
        std::fs::write(dir.join("session.json"), b"").unwrap();

        let msg = session(&dir, &[save.clone()]).expect("repaired");
        assert!(msg.contains("2 saved torrents") && msg.contains("1 found"), "{msg}");
        let db: Value = serde_json::from_slice(&std::fs::read(dir.join("session.json")).unwrap()).unwrap();
        let folders: Vec<&str> = db["torrents"].as_object().unwrap().values().map(|t| t["output_folder"].as_str().unwrap()).collect();
        assert!(folders.contains(&save.join("Artist - Album").to_str().unwrap()));
        assert!(folders.contains(&save.to_str().unwrap()), "a single file goes in the save folder");
        assert!(std::fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("session.json.damaged-")));
        assert_eq!(session(&dir, &[save]), None, "a healthy list is left alone");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_entry_without_its_torrent_file_is_put_back_or_taken_off() {
        let root = std::env::temp_dir().join(format!("zt-lost-{}", std::process::id()));
        let (dir, downloads) = (root.join("session"), root.join("Downloads"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&downloads).unwrap();
        let film = |name: &str| benc(&json!({"announce": "http://t/a", "info": {"name": name, "piece length": 16384, "pieces": "01234567890123456789", "length": 5}}));
        let hash = |bytes: &[u8]| librqbit::torrent_from_bytes(bytes).unwrap().info_hash.as_string();
        // a: its .torrent is in place. b: gone, but the browser's copy is in Downloads.
        // c: an empty file (a write that failed half way) and no copy anywhere.
        let (a, b, c) = (film("a.mkv"), film("b.mkv"), film("c.mkv"));
        let (ha, hb, hc) = (hash(&a), hash(&b), hash(&c));
        std::fs::write(dir.join(format!("{ha}.torrent")), &a).unwrap();
        std::fs::write(dir.join(format!("{hc}.torrent")), b"").unwrap();
        std::fs::write(downloads.join("b from the browser.torrent"), &b).unwrap();
        std::fs::write(downloads.join("broken.torrent"), b"not a torrent").unwrap();
        std::fs::write(downloads.join("notes.txt"), &c).unwrap();
        let save = root.join("save");
        let entry = |h: &str| json!({"info_hash": h, "trackers": ["http://t/a"], "output_folder": save, "only_files": null, "is_paused": false});
        let list = json!({"torrents": {"3": entry(&ha), "7": entry(&hb), "9": entry(&hc)}});
        std::fs::write(dir.join("session.json"), serde_json::to_vec(&list).unwrap()).unwrap();

        let msg = lost_torrents(&dir, &[root.join("no such folder"), downloads.clone()]).expect("repaired");
        assert!(msg.contains("2 torrent(s)") && msg.contains("b from the browser.torrent") && msg.contains(&hc[..8]), "{msg}");
        assert_eq!(std::fs::read(dir.join(format!("{hb}.torrent"))).unwrap(), b, "b's .torrent is back, byte for byte");
        let db: Value = serde_json::from_slice(&std::fs::read(dir.join("session.json")).unwrap()).unwrap();
        let mut ids: Vec<&str> = db["torrents"].as_object().unwrap().keys().map(String::as_str).collect();
        ids.sort();
        assert_eq!(ids, ["3", "7"], "c is off the list; a and b keep their ids");
        assert_eq!(db["torrents"]["7"], entry(&hb), "what stays is unchanged");
        let aside = std::fs::read_dir(&dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("session.json.before-repair-")).expect("kept");
        assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(aside.path()).unwrap()).unwrap(), list, "the list as it was");
        assert_eq!(lost_torrents(&dir, &[downloads]), None, "nothing left to do");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
