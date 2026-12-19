//! The local model: Ollama on this computer, and getting it there.
//!
//! Everything stays on the machine: ZenTorrent only ever talks to
//! `127.0.0.1:11434`. When Ollama is missing, it is installed the way
//! sigil-top does it: the installer named in a manifest signed with
//! ZenTorrent's release key (`zentorrent-ai-latest.json`), checked against
//! Ollama's own published SHA-256 and exact size while it downloads, and
//! never run on a mismatch. An Ollama that is already installed (sigil-top's,
//! or the user's own) is simply used, with the models it already has.

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const BASE: &str = "http://127.0.0.1:11434";
const MANIFEST: &str = "zentorrent-ai-latest.json";

fn client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy() // loopback only: never through a system or VPN proxy
        .connect_timeout(Duration::from_secs(3))
        .timeout(timeout)
        .build()
        .expect("http client")
}

/// Ollama's error text, when it sends one.
async fn fail(r: reqwest::Response) -> String {
    let code = r.status();
    let body = r.text().await.unwrap_or_default();
    match serde_json::from_str::<Value>(&body).ok().and_then(|v| v["error"].as_str().map(str::to_string)) {
        Some(e) => e,
        None => format!("Ollama answered {code}"),
    }
}

pub async fn reachable() -> bool {
    client(Duration::from_secs(2)).get(format!("{BASE}/api/version")).send().await.is_ok_and(|r| r.status().is_success())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub name: String,
    pub size: u64,
    /// Can call tools (ZenTorrent's skills need that).
    pub tools: bool,
}

/// Families known to call tools, for an Ollama too old to list capabilities.
const TOOL_FAMILIES: &[&str] = &["qwen3", "qwen2.5", "lfm3", "gemma4", "llama3.1", "llama3.2", "llama3.3", "mistral", "granite3", "command-r"];

pub async fn models() -> Result<Vec<Model>, String> {
    let r = client(Duration::from_secs(5)).get(format!("{BASE}/api/tags")).send().await.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(fail(r).await);
    }
    let v: Value = r.json().await.map_err(|e| e.to_string())?;
    Ok(v["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let name = m["name"].as_str().or(m["model"].as_str())?.to_string();
                    let tools = match m["capabilities"].as_array() {
                        Some(c) => c.iter().any(|c| c == "tools"),
                        None => TOOL_FAMILIES.iter().any(|f| name.starts_with(f)),
                    };
                    Some(Model { size: m["size"].as_u64().unwrap_or(0), tools, name })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// The model to use: the user's pick if it can use tools, else the best one
/// already pulled (Qwen first: it follows tool instructions best), else None.
/// `big`: this computer can run `DEFAULT` (see `wants_default`).
pub fn choose(models: &[Model], preferred: Option<&str>, big: bool) -> Option<String> {
    let usable: Vec<&Model> = models.iter().filter(|m| m.tools && !m.name.contains("embed")).collect();
    if let Some(p) = preferred {
        if let Some(m) = usable.iter().find(|m| m.name == p) {
            return Some(m.name.clone());
        }
    }
    if big && usable.iter().any(|m| m.name == DEFAULT.0) {
        return Some(DEFAULT.0.to_string());
    }
    // An instruct (non-thinking) Qwen first: measured 2026-10-09, qwen3:4b-instruct called the
    // right tool after 29 tokens where thinking qwen3:4b wrote 340 tokens of monologue first.
    let rank = |n: &str| {
        let fam = ["qwen3", "gemma4", "qwen2.5", "llama3", "mistral"].iter().position(|f| n.starts_with(f)).unwrap_or(9);
        (fam, !n.contains("instruct"))
    };
    usable.iter().min_by_key(|m| (rank(&m.name), std::cmp::Reverse(m.size))).map(|m| m.name.clone())
}

/// Families the model picker shows: the ones ZenTorrent's skills are tested with.
pub const PICKER_FAMILIES: &[&str] = &["qwen", "lfm3"];

/// Small models the picker offers by itself, beside the signed list's: (tag, GB to download,
/// oldest Ollama that runs it). Ollama checks every layer's digest when it pulls. Not pulled
/// unasked: the first set-up still takes the signed list's model.
/// LFM3-1.7B (Liquid AI, 2026-10): made for local agents, calls tools, 256K context.
pub const OFFERS: &[(&str, f64, &str)] = &[(DEFAULT.0, DEFAULT.1, "0.20.2"), ("lfm3:1.7b", 1.1, "0.40.13")];

/// The model Flux MoE uses when it is here and the computer can run it: (tag, GB to
/// download, graphics memory in GB it wants). Measured 2026-11-27 on three everyday
/// requests (overview, organize by genre, a mix): qwen3.5:9b did all three right, where
/// qwen3:4b-instruct did one, asked instead of acting on the second and answered nothing
/// on the third. It is three times the size, so: a first set-up takes it when the
/// graphics card has the memory and the disk has the room; on a computer already set up
/// it is never fetched unasked — the picker offers it, and once it is there it is used.
pub const DEFAULT: (&str, f64, u64) = ("qwen3.5:9b", 6.6, 6);

/// Can this computer run `DEFAULT` well enough to prefer it?
pub fn wants_default() -> bool {
    vram_gb() >= DEFAULT.2
}

/// Ollama's version ("0.40.13"); None when it does not answer.
pub async fn version() -> Option<String> {
    let v: Value = client(Duration::from_secs(2)).get(format!("{BASE}/api/version")).send().await.ok()?.json().await.ok()?;
    v["version"].as_str().map(String::from)
}

/// "0.40.13" is at least "0.40.2": compared number by number.
pub fn at_least(have: &str, need: &str) -> bool {
    let n = |v: &str| v.split(['.', '-']).map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    n(have) >= n(need)
}

// ---------------------------------------------------------------- chat

/// One answer from the model: its text and the tools it wants run.
#[derive(Debug, Default)]
pub struct Reply {
    pub content: String,
    pub tool_calls: Vec<Value>,
    pub stats: Stats,
    /// It was stopped for repeating itself (see `looping`); `content` has each line once.
    pub looped: bool,
    /// Claude only (see `claude`): the answer's blocks as the API sent them, reasoning
    /// included — they go back unchanged with the tool results of the same turn.
    pub raw: Option<Value>,
}

/// The same sentence for the third time: a small model talking in circles (2026-10-18:
/// "I'll now scan your folder to get the full list…" for 2000 tokens, calling nothing).
pub fn looping(text: &str) -> bool {
    let mut seen: std::collections::HashMap<&str, u32> = Default::default();
    text.lines().map(str::trim).filter(|l| l.chars().count() >= 20).any(|l| {
        let n = seen.entry(l).or_insert(0);
        *n += 1;
        *n >= 3
    })
}

/// `text` with each longer line kept once.
pub fn once(text: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    text.lines().filter(|l| l.trim().chars().count() < 20 || seen.insert(l.trim().to_string())).collect::<Vec<_>>().join("\n")
}

/// Ollama's own measurement of one reply (from its final stream line).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Stats {
    pub eval_count: u64,
    pub eval_ns: u64,
    pub prompt_count: u64,
    pub prompt_ns: u64,
    pub load_ns: u64,
    pub total_ns: u64,
}

impl Stats {
    fn from(v: &Value) -> Stats {
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        Stats {
            eval_count: n("eval_count"),
            eval_ns: n("eval_duration"),
            prompt_count: n("prompt_eval_count"),
            prompt_ns: n("prompt_eval_duration"),
            load_ns: n("load_duration"),
            total_ns: n("total_duration"),
        }
    }

    pub fn add(&mut self, o: &Stats) {
        self.eval_count += o.eval_count;
        self.eval_ns += o.eval_ns;
        self.prompt_count += o.prompt_count;
        self.prompt_ns += o.prompt_ns;
        self.load_ns += o.load_ns;
        self.total_ns += o.total_ns;
    }

    /// Answer tokens per second, as Ollama measured them.
    pub fn rate(&self) -> f64 {
        if self.eval_ns == 0 { 0.0 } else { self.eval_count as f64 / (self.eval_ns as f64 / 1e9) }
    }
}

/// How much of `model` is in graphics memory right now: (total bytes, bytes in VRAM).
pub async fn residency(model: &str) -> Option<(u64, u64)> {
    let r = client(Duration::from_secs(3)).get(format!("{BASE}/api/ps")).send().await.ok()?;
    let v: Value = r.json().await.ok()?;
    let m = v["models"].as_array()?.iter().find(|m| m["name"] == model || m["model"] == model)?;
    Some((m["size"].as_u64()?, m["size_vram"].as_u64().unwrap_or(0)))
}

/// Make the model run where the user wants it. Measured 2026-10-10 on Viktor's RTX 2060
/// (Ollama 0.40): once a model was loaded with "CPU only" (num_gpu 0), Ollama keeps that
/// copy for its keep-alive and every later request that does not mention num_gpu reuses it
/// — 4 tok/s on the CPU instead of ~60 on the GPU, though "CPU only" was switched off.
/// num_gpu -1 does not make it reload either.
///
/// And a fresh load lands on the CPU whenever the graphics card is busy at that moment
/// (a browser, another model): measured the same day, a "hi" took 101 s at 3.7 tok/s on
/// the CPU; the same model on the then-free card: 54.6 tok/s, loaded in 8.5 s.
///
/// So: before each message, if CPU only is off and the model sits (partly) in system
/// memory while the card has room for all of it now, unload it; Ollama then places it
/// again by itself. At most every 10 minutes per model, so a model Ollama will not put on
/// the card is not reloaded on every message. Returns true if it unloaded.
pub async fn ensure_placement(model: &str, cpu_only: bool) -> bool {
    static LAST: std::sync::Mutex<Vec<(String, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());
    if cpu_only {
        return false;
    }
    let recent = LAST.lock().unwrap().iter().any(|(m, t)| m == model && t.elapsed() < Duration::from_secs(600));
    if recent {
        return false;
    }
    let Some((total, vram)) = residency(model).await else { return false }; // not loaded: Ollama places it fresh
    let gpu = tokio::task::spawn_blocking(super::gauge::nvidia).await.ok().flatten().map(|g| (g[1], g[2]));
    if !should_move(total, vram, gpu) {
        return false;
    }
    {
        let mut last = LAST.lock().unwrap();
        last.retain(|(m, _)| m != model);
        last.push((model.to_string(), std::time::Instant::now()));
    }
    client(Duration::from_secs(30))
        .post(format!("{BASE}/api/generate"))
        .json(&json!({ "model": model, "keep_alive": 0 }))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// Move the model to the card? `total`/`vram`: its size and the part already on the card
/// (bytes); `gpu`: graphics memory (used, total) in MiB, None without an NVIDIA card. Yes
/// when more than 2 % of it is in system memory and the card has room for that part now,
/// plus 512 MiB to spare (the desktop and the browser need some too).
pub fn should_move(total: u64, vram: u64, gpu: Option<(u64, u64)>) -> bool {
    let Some((used_mb, total_mb)) = gpu else { return false };
    let off_card = total.saturating_sub(vram);
    if total == 0 || off_card <= total / 50 {
        return false;
    }
    let free_mb = total_mb.saturating_sub(used_mb);
    off_card / (1 << 20) + 512 <= free_mb
}

/// `<think>…</think>` some models still put in the text itself.
pub fn strip_thinking(s: &str) -> String {
    // Reasoning that arrives without its opening tag (qwen3 with thinking "off",
    // measured 2026-10-09 on Ollama for Windows) ends at a lone </think>.
    let s = match (s.find("<think>"), s.rfind("</think>")) {
        (None, Some(end)) => &s[end + "</think>".len()..],
        _ => s,
    };
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find("<think>") {
        out.push_str(&rest[..a]);
        match rest[a..].find("</think>") {
            Some(b) => rest = &rest[a + b + "</think>".len()..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Stream one chat turn. `on_text` gets the visible text as it arrives.
///
/// Thinking is switched off: measured 2026-10-09 on qwen3:4b (CPU, loaded box),
/// one "find trance in my feeds" turn spent 8+ minutes writing hidden reasoning
/// before its first tool call. Picking a tool needs no essay. A model that does
/// not know the switch gets the request again without it.
pub async fn chat(base: &str, model: &str, messages: &[Value], tools: &Value, cpu_only: bool, mut on_text: impl FnMut(&str)) -> Result<Reply, String> {
    let mut options = json!({ "num_ctx": 8192, "temperature": 0.3, "num_predict": 2048 });
    if cpu_only {
        options["num_gpu"] = json!(0);
    }
    let mut body = json!({ "model": model, "messages": messages, "tools": tools, "stream": true, "options": options,
                           "keep_alive": "30m", "think": false });
    let send = |body: &Value| {
        client(Duration::from_secs(600)).post(format!("{base}/api/chat")).json(body).send()
    };
    let mut r = match send(&body).await {
        Ok(r) => r,
        // Nobody listening: Ollama was closed or quit (seen 2026-10-10 on Viktor's PC: its
        // tray app was gone, no crash logged). Start it again and ask once more.
        Err(e) if e.is_connect() && base == BASE => {
            wake().await.map_err(|w| format!("the local model did not answer ({e}), and starting Ollama again failed: {w}"))?;
            send(&body).await.map_err(|e| format!("the local model did not answer: {e}"))?
        }
        Err(e) => return Err(format!("the local model did not answer: {e}")),
    };
    if !r.status().is_success() {
        let e = fail(r).await;
        if !e.to_lowercase().contains("think") {
            return Err(e);
        }
        body.as_object_mut().unwrap().remove("think");
        r = send(&body).await.map_err(|e| format!("the local model did not answer: {e}"))?;
        if !r.status().is_success() {
            return Err(fail(r).await);
        }
    }
    let mut reply = Reply::default();
    let mut buf = Vec::new();
    'read: while let Some(chunk) = r.chunk().await.map_err(|e| format!("the local model stopped: {e}"))? {
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
            if let Some(e) = v["error"].as_str() {
                return Err(e.to_string());
            }
            if let Some(t) = v["message"]["content"].as_str().filter(|t| !t.is_empty()) {
                reply.content.push_str(t);
                on_text(t);
                // Going in circles: stop it (closing the stream stops Ollama too).
                if t.contains('\n') && reply.tool_calls.is_empty() && looping(&reply.content) {
                    reply.looped = true;
                    reply.content = once(&reply.content);
                    break 'read;
                }
            }
            if let Some(calls) = v["message"]["tool_calls"].as_array() {
                reply.tool_calls.extend(calls.iter().cloned());
            }
            if v["done"] == true {
                reply.stats = Stats::from(&v);
            }
        }
    }
    reply.content = strip_thinking(&reply.content).trim().to_string();
    Ok(reply)
}

// ---------------------------------------------------------------- setup

/// Progress of getting the model ready, for the tab.
pub enum Setup {
    Line(String),
    Ready(String),
    Failed(String),
}

#[derive(Deserialize, Clone, Debug)]
pub struct Installer {
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct AiManifest {
    pub product: String,
    #[serde(default)]
    pub ollama_version: String,
    /// Largest first: the first that fits this machine is pulled, smaller ones on failure.
    pub models: Vec<String>,
    /// Bigger models (0.9.3+): tried first only on a GPU with their `min_vram_gb`, and
    /// offered in the picker. Kept out of `models`, which older clients walk top-down.
    #[serde(default)]
    pub extra_models: Vec<String>,
    /// Download size per model, GB (for the picker's fit check).
    #[serde(default)]
    pub sizes_gb: std::collections::BTreeMap<String, f64>,
    /// Models only picked automatically on a GPU at least this big (GB of VRAM).
    #[serde(default)]
    pub min_vram_gb: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    pub installers: std::collections::BTreeMap<String, Installer>,
}

pub fn parse_manifest(body: &[u8], sig: &str) -> Result<AiManifest, String> {
    crate::update::verify(body, sig)?;
    let m: AiManifest = serde_json::from_slice(body).map_err(|e| format!("{MANIFEST}: {e}"))?;
    if m.product != "zentorrent-ai" {
        return Err(format!("{MANIFEST} is for '{}'", m.product));
    }
    for (k, i) in &m.installers {
        if i.sha256.len() != 64 || !i.sha256.bytes().all(|b| b.is_ascii_hexdigit()) || !i.url.starts_with("https://") {
            return Err(format!("{MANIFEST}: installer {k} is malformed"));
        }
    }
    Ok(m)
}

pub async fn manifest() -> Result<AiManifest, String> {
    let c = reqwest::Client::builder().http1_only().timeout(Duration::from_secs(30)).build().map_err(|e| e.to_string())?;
    let get = |name: String| {
        let c = c.clone();
        async move {
            let r = c.get(format!("{}/{name}", crate::update::CHANNEL)).send().await.map_err(|e| e.to_string())?;
            if !r.status().is_success() {
                return Err(format!("{name}: HTTP {}", r.status()));
            }
            r.bytes().await.map(|b| b.to_vec()).map_err(|e| e.to_string())
        }
    };
    let body = get(MANIFEST.into()).await?;
    let sig = get(format!("{MANIFEST}.sig")).await?;
    parse_manifest(&body, &String::from_utf8_lossy(&sig))
}

/// Where ZenTorrent keeps an Ollama it installed itself (Linux), and its log.
fn own_dir() -> PathBuf {
    dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")).join("zentorrent").join("ollama")
}

/// An installed Ollama: the usual places, then PATH.
pub fn find_binary() -> Option<PathBuf> {
    let mut c: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        if let Some(d) = dirs::data_local_dir() {
            c.push(d.join("Programs").join("Ollama").join("ollama.exe"));
        }
        if let Ok(p) = std::env::var("ProgramFiles") {
            c.push(PathBuf::from(p).join("Ollama").join("ollama.exe"));
        }
    } else {
        c.push(own_dir().join("bin").join("ollama"));
        c.push("/usr/local/bin/ollama".into());
        c.push("/usr/bin/ollama".into());
    }
    let name = if cfg!(windows) { "ollama.exe" } else { "ollama" };
    if let Some(path) = std::env::var_os("PATH") {
        c.extend(std::env::split_paths(&path).map(|d| d.join(name)));
    }
    c.into_iter().find(|p| p.is_file())
}

fn start(bin: &PathBuf) -> Result<(), String> {
    // Ollama's own Windows install: start its tray app, which runs the server as the
    // user knows it (icon, settings, its updater) — not a second, hidden server.
    let tray = bin.with_file_name("ollama app.exe");
    if cfg!(windows) && tray.is_file() {
        return std::process::Command::new(&tray).spawn().map(|_| ()).map_err(|e| format!("could not start Ollama ({}): {e}", tray.display()));
    }
    std::fs::create_dir_all(own_dir()).map_err(|e| e.to_string())?;
    let log = std::fs::File::create(own_dir().join("serve.log")).map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("serve").stdin(std::process::Stdio::null()).stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn().map(|_| ()).map_err(|e| format!("could not start Ollama ({}): {e}", bin.display()))
}

async fn wait_until_up(secs: u64) -> bool {
    for _ in 0..secs * 2 {
        if reachable().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}

/// Ollama running again if it stopped (installed, but nothing answers on its port).
pub async fn wake() -> Result<(), String> {
    if reachable().await {
        return Ok(());
    }
    let bin = find_binary().ok_or("Ollama is not installed any more — open the Flux MoE tab to set it up again")?;
    start(&bin)?;
    if wait_until_up(30).await {
        Ok(())
    } else {
        Err(format!("Ollama did not start; its log is {}", own_dir().join("serve.log").display()))
    }
}

/// Download `inst` to `dest`, hashing as it streams; refuse any size or SHA-256 mismatch.
async fn download_verified(inst: &Installer, dest: &PathBuf, say: &impl Fn(Setup)) -> Result<(), String> {
    let mut r = reqwest::Client::builder()
        .http1_only()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(4 * 3600))
        .build()
        .map_err(|e| e.to_string())?
        .get(&inst.url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("Ollama download: {e}"))?;
    let tmp = dest.with_extension("part");
    let mut f = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let (mut hash, mut got, mut shown) = (Sha256::new(), 0u64, 0u64);
    while let Some(c) = r.chunk().await.map_err(|e| format!("Ollama download stopped: {e}"))? {
        got += c.len() as u64;
        if got > inst.size_bytes {
            let _ = std::fs::remove_file(&tmp);
            return Err("the Ollama download is larger than the signed manifest says — refused".into());
        }
        hash.update(&c);
        std::io::Write::write_all(&mut f, &c).map_err(|e| format!("{}: {e}", tmp.display()))?;
        if got - shown >= 50 << 20 {
            shown = got;
            say(Setup::Line(format!("  downloading Ollama: {} of {} MB", got >> 20, inst.size_bytes >> 20)));
        }
    }
    drop(f);
    let hex = hex::encode(hash.finalize());
    if got != inst.size_bytes || !hex.eq_ignore_ascii_case(&inst.sha256) {
        let _ = std::fs::remove_file(&tmp);
        return Err("the Ollama download does not match the signed manifest — nothing was run".into());
    }
    std::fs::rename(&tmp, dest).map_err(|e| e.to_string())?;
    say(Setup::Line("  ✓ size and SHA-256 match the signed manifest".into()));
    Ok(())
}

async fn install(m: &AiManifest, say: &impl Fn(Setup)) -> Result<PathBuf, String> {
    let key = crate::update::TARGET;
    let inst = m.installers.get(key).ok_or_else(|| format!("no Ollama installer for {key} yet — install it from ollama.com"))?;
    say(Setup::Line(format!("Installing Ollama {} ({} MB, once)…", m.ollama_version, inst.size_bytes >> 20)));
    let dir = own_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(inst.url.rsplit('/').next().unwrap_or("ollama-installer"));
    download_verified(inst, &file, say).await?;
    let (file2, args, dir2) = (file.clone(), inst.args.clone(), dir.clone());
    let run = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let status = if cfg!(windows) {
            std::process::Command::new(&file2).args(&args).status()
        } else {
            // Linux: a .tar.zst / .tgz unpacked into ZenTorrent's own folder (no root needed).
            let flag = if file2.to_string_lossy().ends_with(".zst") { "--zstd" } else { "-z" };
            std::process::Command::new("tar").args(["-x", flag, "-f"]).arg(&file2).arg("-C").arg(&dir2).status()
        };
        match status {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(format!("the Ollama installer ended with {s}")),
            Err(e) => Err(format!("could not run the Ollama installer: {e}")),
        }
    });
    run.await.map_err(|e| e.to_string())??;
    let _ = std::fs::remove_file(&file);
    find_binary().ok_or_else(|| "Ollama was installed but its program was not found".into())
}

/// Pull `model`, reporting progress now and then.
pub async fn pull(model: &str, say: &impl Fn(Setup)) -> Result<(), String> {
    let mut r = client(Duration::from_secs(4 * 3600))
        .post(format!("{BASE}/api/pull"))
        .json(&json!({ "model": model, "stream": true }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(fail(r).await);
    }
    let (mut buf, mut last) = (Vec::new(), String::new());
    while let Some(c) = r.chunk().await.map_err(|e| e.to_string())? {
        buf.extend_from_slice(&c);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
            if let Some(e) = v["error"].as_str() {
                return Err(e.to_string());
            }
            let status = v["status"].as_str().unwrap_or("");
            let msg = match (v["completed"].as_u64(), v["total"].as_u64()) {
                (Some(c), Some(t)) if t > 0 => format!("  {model}: {status} {}%", c * 100 / t),
                _ => format!("  {model}: {status}"),
            };
            // One line per 10 % step (or new status), not one per chunk.
            let step = |s: &str| s.rsplit_once(' ').map(|(a, p)| format!("{a} {}", p.trim_end_matches('%').parse::<u64>().map(|n| n / 10).unwrap_or(0))).unwrap_or_default();
            if step(&msg) != step(&last) {
                say(Setup::Line(msg.clone()));
                last = msg;
            }
        }
    }
    Ok(())
}

/// Make the model usable: start or install Ollama, then pick a model or pull one.
pub async fn ensure(preferred: Option<String>, say: impl Fn(Setup)) {
    match ensure_inner(preferred, &say).await {
        Ok(m) => say(Setup::Ready(m)),
        Err(e) => say(Setup::Failed(e)),
    }
}

async fn ensure_inner(preferred: Option<String>, say: &impl Fn(Setup)) -> Result<String, String> {
    let mut manifest_cache: Option<AiManifest> = None;
    if !reachable().await {
        let bin = match find_binary() {
            Some(b) => b,
            None => {
                say(Setup::Line("Ollama is not installed here — getting it (it runs the model on this computer).".into()));
                let m = manifest().await.map_err(|e| format!("could not get the signed AI manifest ({e}); install Ollama from ollama.com and press Retry"))?;
                let b = install(&m, say).await?;
                manifest_cache = Some(m);
                b
            }
        };
        say(Setup::Line("Starting Ollama…".into()));
        start(&bin)?;
        if !wait_until_up(30).await {
            return Err(format!("Ollama did not start; its log is {}", own_dir().join("serve.log").display()));
        }
    }
    let have = models().await?;
    let big = wants_default();
    let found = choose(&have, preferred.as_deref(), big);
    // The user's own pick, the default, or an instruct Qwen (the skills are tuned on it), is
    // used as it is. Anything else (a thinking model, a 9 GB gemma on a 6 GB card) is only
    // the fallback: the manifest's model is pulled first.
    if let Some(m) = &found {
        if preferred.as_deref() == Some(m.as_str()) || m == DEFAULT.0 || (m.starts_with("qwen") && m.contains("instruct")) {
            return Ok(m.clone());
        }
    }
    // A first set-up (no model here yet) on a computer that can run the default: take it,
    // when there is room where the models go. If it will not come, a smaller one does.
    if found.is_none() && big && free_disk_gb(&models_dir()).is_none_or(|free| free >= DEFAULT.1 * 1.1 + 1.0) {
        say(Setup::Line(format!("Getting the model {} ({} GB, once)…", DEFAULT.0, DEFAULT.1)));
        match pull(DEFAULT.0, say).await {
            Ok(()) => return Ok(DEFAULT.0.to_string()),
            Err(e) => say(Setup::Line(format!("  {} failed: {e} — taking a smaller one", DEFAULT.0))),
        }
    }
    let m = match manifest_cache {
        Some(m) => m,
        None => match manifest().await {
            Ok(m) => m,
            Err(e) => return found.ok_or_else(|| format!("no model that can use tools is installed, and the signed AI manifest could not be read ({e})")),
        },
    };
    let vram = vram_gb();
    let mut last = String::from("no models in the manifest");
    for tag in m.extra_models.iter().chain(&m.models) {
        if m.min_vram_gb.get(tag).is_some_and(|&need| vram < need) {
            continue; // a big model for big GPUs only; the picker still offers it
        }
        say(Setup::Line(format!("Getting the model {tag} (once)…")));
        match pull(tag, say).await {
            Ok(()) => return Ok(tag.clone()),
            Err(e) => {
                say(Setup::Line(format!("  {tag} failed: {e} — trying a smaller one")));
                last = e;
            }
        }
    }
    match found {
        Some(f) => {
            say(Setup::Line(format!("  using {f}, which is already here")));
            Ok(f)
        }
        None => Err(format!("could not get a model: {last}")),
    }
}

// ---------------------------------------------------------------- will it fit?

/// Graphics memory of the (largest NVIDIA) GPU in GB; 0 = none found.
pub fn vram_gb() -> u64 {
    super::gauge::nvidia().map(|p| p[2] / 1024).unwrap_or(0)
}

/// Where Ollama keeps models: OLLAMA_MODELS, else ~/.ollama/models.
pub fn models_dir() -> PathBuf {
    std::env::var_os("OLLAMA_MODELS")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".ollama").join("models"))
}

/// Keep Ollama's models in `dir` from now on. It is Ollama's own setting, the variable
/// OLLAMA_MODELS: set for this run of ZenTorrent (and so for an Ollama it starts), and on
/// Windows for the user as well, so the Ollama that Windows starts by itself looks there
/// too. Ollama reads it when it starts.
pub fn set_models_dir(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::env::set_var("OLLAMA_MODELS", dir);
    user_env::set("OLLAMA_MODELS", &dir.to_string_lossy())
}

#[cfg(windows)]
mod user_env {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// One of the user's own environment variables (HKCU\Environment: no admin rights).
    pub fn set(name: &str, value: &str) -> Result<(), String> {
        let (key, name_w, data) = (wide("Environment"), wide(name), wide(value));
        // SAFETY: NUL-terminated UTF-16 strings that outlive the call; size in bytes.
        let r = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name_w.as_ptr(), REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
        if r != ERROR_SUCCESS {
            return Err(format!("could not set {name} for your Windows account (error {r})"));
        }
        // Tell the running programs (Explorer, which starts the others) that the variables changed.
        // SAFETY: a NUL-terminated string that outlives the call; no result is wanted.
        unsafe { SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, key.as_ptr() as isize, SMTO_ABORTIFHUNG, 2000, std::ptr::null_mut()) };
        Ok(())
    }
}

#[cfg(not(windows))]
mod user_env {
    pub fn set(_: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Stop Ollama, so that it starts again reading a new models folder. True when nothing
/// answers on its port any more. On Windows its tray program and its server are ended;
/// elsewhere ZenTorrent does not end a program it may not have started, and only looks.
pub async fn stop() -> bool {
    if !reachable().await {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        for image in ["ollama app.exe", "ollama.exe"] {
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/IM", image])
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        for _ in 0..20 {
            if !reachable().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    !reachable().await
}

fn files_under(dir: &std::path::Path, out: &mut Vec<(PathBuf, u64)>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        match e.metadata() {
            Ok(m) if m.is_dir() => files_under(&p, out),
            Ok(m) => out.push((p, m.len())),
            Err(_) => {}
        }
    }
}

/// The parts of a models folder that are Ollama's: the model files and their lists.
const MODEL_PARTS: [&str; 2] = ["blobs", "manifests"];

/// Bytes of models in `dir`.
pub fn models_size(dir: &std::path::Path) -> u64 {
    let mut files = Vec::new();
    for part in MODEL_PARTS {
        files_under(&dir.join(part), &mut files);
    }
    files.iter().map(|f| f.1).sum()
}

/// Move Ollama's models from `from` to `to`. Everything is copied first; only when all of
/// it has arrived, at its full size, is the old copy removed — a move that stops half-way
/// leaves the models where they were. Returns (files, bytes) moved. Ollama must not be running.
pub fn move_models(from: &std::path::Path, to: &std::path::Path, say: &dyn Fn(String)) -> Result<(u64, u64), String> {
    if to.starts_with(from) || from.starts_with(to) {
        return Err("the new folder and the old one are inside each other".into());
    }
    let mut files = Vec::new();
    for part in MODEL_PARTS {
        files_under(&from.join(part), &mut files);
    }
    let total: u64 = files.iter().map(|f| f.1).sum();
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    if let Some(free) = free_disk_gb(to).filter(|&free| free * 1e9 < total as f64 + 5e8) {
        return Err(format!("{:.1} GB of models, and only {free:.1} GB free there", total as f64 / 1e9));
    }
    let (mut done, mut told) = (0u64, 0u64);
    for (src, len) in &files {
        let dst = to.join(src.strip_prefix(from).map_err(|e| e.to_string())?);
        if let Some(dir) = dst.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        // Already there at its full size (a move that was stopped and is run again): not copied twice.
        if dst.metadata().map(|m| m.len()).ok() != Some(*len) {
            let copied = std::fs::copy(src, &dst).map_err(|e| format!("{}: {e}", src.display()))?;
            if copied != *len {
                return Err(format!("{} arrived {copied} bytes long, not {len}", dst.display()));
            }
        }
        done += len;
        if done - told >= 1 << 30 {
            told = done;
            say(format!("  moved {:.1} of {:.1} GB", done as f64 / 1e9, total as f64 / 1e9));
        }
    }
    for part in MODEL_PARTS {
        let old = from.join(part);
        if old.exists() {
            if let Err(e) = std::fs::remove_dir_all(&old) {
                say(format!("  the models are in the new folder; the old copy in {} could not be removed ({e}) — delete it yourself", old.display()));
            }
        }
    }
    Ok((files.len() as u64, total))
}

/// Free space on the drive holding `path` (or its nearest existing parent), GB.
pub fn free_disk_gb(path: &std::path::Path) -> Option<f64> {
    let mut p = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free = 0u64;
        // SAFETY: a NUL-terminated path and a valid out-pointer; the other two are optional.
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
        };
        (ok != 0).then(|| free as f64 / 1e9)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: a NUL-terminated path and a valid out-pointer.
        (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as f64 * s.f_frsize as f64 / 1e9)
    }
    #[cfg(not(any(windows, unix)))]
    {
        None
    }
}

/// Whether a model of `size_gb` can be fetched and how well it would run here.
#[derive(Debug, Clone, PartialEq)]
pub struct Fit {
    /// Enough free disk to download it.
    pub can_get: bool,
    pub text: String,
}

pub fn fit(size_gb: f64, vram_gb: u64, free_gb: Option<f64>, drive: &str) -> Fit {
    if let Some(free) = free_gb.filter(|&f| f < size_gb * 1.1 + 1.0) {
        return Fit {
            can_get: false,
            text: format!("Needs about {:.0} GB of disk; {drive} has {free:.1} GB free — make room there first.", size_gb * 1.1 + 1.0),
        };
    }
    let run = if vram_gb == 0 {
        "No GPU found: it would run on the CPU — very slow for a model this size.".to_string()
    } else if vram_gb as f64 >= size_gb * 1.15 {
        format!("Fits your GPU ({vram_gb} GB) — fast.")
    } else {
        let pct = ((vram_gb as f64 / (size_gb * 1.15)) * 100.0).min(99.0) as u32;
        format!("Your GPU has {vram_gb} GB: about {pct} % of it runs there, the rest on the CPU — slow.")
    };
    Fit { can_get: true, text: format!("{size_gb:.1} GB download. {run}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn talking_in_circles_is_noticed_and_said_once() {
        // From Viktor's chat, 2026-10-18.
        let (a, b, c) = (
            "I'll now scan your folder to get the full list of media files with their IDs.",
            "Please wait—scanning your downloads folder for media files...",
            "Let me do that now.",
        );
        let twice = [a, b, c, a, b, c].join("\n");
        assert!(!looping(&twice), "twice is not yet a loop");
        let thrice = [a, b, c, a, b, c, a].join("\n");
        assert!(looping(&thrice));
        assert_eq!(once(&thrice), [a, b, c, c].join("\n"), "longer lines once; short ones as they were");
        assert!(!looping("ok\nok\nok\nok"), "short lines (\"ok\", a list of numbers) are not a loop");
    }

    #[test]
    fn the_model_goes_to_the_card_when_there_is_room() {
        let gb = |g: f64| (g * (1u64 << 30) as f64) as u64;
        let model = gb(3.61);
        // Viktor's RTX 2060 after the browser: 242 MiB of 6144 used. On the CPU → move.
        assert!(should_move(model, 0, Some((242, 6144))));
        // The card busy (another model, 4.9 GB used): leave it, no reload for nothing.
        assert!(!should_move(model, 0, Some((5000, 6144))));
        // Already on the card, or no NVIDIA card at all: nothing to do.
        assert!(!should_move(model, model, Some((4036, 6144))));
        assert!(!should_move(model, 0, None));
        // Partly on the card (60 %): the rest fits now → move it all.
        assert!(should_move(model, model * 6 / 10, Some((2400, 6144))));
    }

    #[test]
    fn models_move_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!("zt-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (from, to) = (dir.join("C").join("models"), dir.join("D").join("ollama"));
        let put = |root: &std::path::Path, rel: &str, bytes: &[u8]| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        };
        put(&from, "blobs/sha256-aaaa", &[1u8; 5000]);
        put(&from, "blobs/sha256-bbbb", &[2u8; 300]);
        put(&from, "manifests/registry.ollama.ai/library/qwen3.5/9b", b"{\"layers\":[]}");
        put(&from, "history.txt", b"not a model: stays");
        assert_eq!(models_size(&from), 5000 + 300 + 13);
        // A first try that was stopped: one file there in full, one only in part.
        put(&to, "blobs/sha256-aaaa", &[1u8; 5000]);
        put(&to, "blobs/sha256-bbbb", &[2u8; 7]);

        let said = std::sync::Mutex::new(Vec::new());
        assert_eq!(move_models(&from, &to, &|t| said.lock().unwrap().push(t)), Ok((3, 5313)));
        assert_eq!(std::fs::read(to.join("blobs/sha256-bbbb")).unwrap(), vec![2u8; 300], "the part-file was replaced by the whole one");
        assert_eq!(std::fs::read(to.join("manifests/registry.ollama.ai/library/qwen3.5/9b")).unwrap(), b"{\"layers\":[]}");
        assert_eq!(models_size(&to), 5313);
        assert!(!from.join("blobs").exists() && !from.join("manifests").exists(), "the old copy is gone");
        assert!(from.join("history.txt").exists(), "what is not a model is left alone");
        assert!(move_models(&to, &to.join("inner"), &|_| {}).is_err(), "not into itself");
        assert_eq!(models_size(&to), 5313, "and nothing was touched by that");
        assert_eq!(move_models(&dir.join("nothing-here"), &dir.join("E"), &|_| {}), Ok((0, 0)), "nothing to move is not an error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thinking_is_not_shown() {
        assert_eq!(strip_thinking("<think>hmm</think>Hello"), "Hello");
        assert_eq!(strip_thinking("A<think>x</think>B<think>y</think>C"), "ABC");
        assert_eq!(strip_thinking("A<think>unfinished"), "A");
        assert_eq!(strip_thinking("Okay, the user wants trance.\n</think>\n\nHere you go."), "\n\nHere you go.");
    }

    #[test]
    fn versions_and_offers() {
        assert!(at_least("0.40.13", "0.40.13"));
        assert!(at_least("0.41.0", "0.40.13"));
        assert!(at_least("0.40.13-rc1", "0.40.13"));
        assert!(!at_least("0.40.2", "0.40.13"));
        assert!(!at_least("", "0.40.13"));
        for (tag, gb, _) in OFFERS {
            assert!(PICKER_FAMILIES.iter().any(|f| tag.starts_with(f)), "{tag} would be offered but not shown");
            assert!(*gb > 0.0);
        }
    }

    #[test]
    fn the_best_tool_model_is_chosen() {
        let m = |n: &str, s, t| Model { name: n.into(), size: s, tools: t };
        let have = vec![m("gemma4:latest", 9, true), m("qwen3:4b-instruct", 3, true), m("qwen3:8b", 5, true), m("llava:7b", 4, false), m("nomic-embed-text", 1, true)];
        assert_eq!(choose(&have, None, false).as_deref(), Some("qwen3:4b-instruct"), "instruct before a bigger thinking model");
        assert_eq!(choose(&have, Some("gemma4:latest"), false).as_deref(), Some("gemma4:latest"));
        assert_eq!(choose(&have, Some("llava:7b"), false).as_deref(), Some("qwen3:4b-instruct"), "a pick that can't use tools is not used");
        let with_lfm = [have.clone(), vec![m("lfm3:1.7b", 1, true)]].concat();
        assert_eq!(choose(&with_lfm, Some("lfm3:1.7b"), false).as_deref(), Some("lfm3:1.7b"), "LFM3 when picked");
        assert_eq!(choose(&with_lfm, None, false).as_deref(), Some("qwen3:4b-instruct"), "the default stays");
        // qwen3.5:9b, once it is here: used on a computer that can run it, not on one that cannot,
        // and never over the user's own pick.
        let with_default = [have.clone(), vec![m("qwen3.5:9b", 6, true)]].concat();
        assert_eq!(choose(&with_default, None, true).as_deref(), Some("qwen3.5:9b"));
        assert_eq!(choose(&with_default, None, false).as_deref(), Some("qwen3:4b-instruct"));
        assert_eq!(choose(&with_default, Some("qwen3:8b"), true).as_deref(), Some("qwen3:8b"));
        assert_eq!(choose(&have, None, true).as_deref(), Some("qwen3:4b-instruct"), "not here: not chosen (and not fetched unasked)");
        assert_eq!(choose(&[m("llava:7b", 4, false)], None, true), None);
    }

    #[test]
    fn the_fit_check_is_honest() {
        // Viktor's laptop: RTX 2060 6 GB, 8.6 GB free on C:.
        let f = fit(17.7, 6, Some(8.6), "C:");
        assert!(!f.can_get && f.text.contains("make room"), "{}", f.text);
        let f = fit(17.7, 6, Some(40.0), "C:");
        assert!(f.can_get && f.text.contains("29 %") && f.text.contains("slow"), "{}", f.text);
        assert!(fit(17.7, 24, Some(40.0), "C:").text.contains("fast"));
        assert!(fit(2.5, 0, None, "C:").text.contains("CPU"));
    }

    #[test]
    fn an_unsigned_manifest_is_refused() {
        let body = br#"{"product":"zentorrent-ai","models":["qwen3:4b"],"installers":{}}"#;
        assert!(parse_manifest(body, &"00".repeat(64)).unwrap_err().contains("INVALID"));
    }
}
