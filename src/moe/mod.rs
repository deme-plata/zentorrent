//! ✨ Flux MoE — the assistant tab, next to RSS feeds.
//!
//! A local model (Ollama, set up by itself on first use: see `ollama`) with
//! ZenTorrent's own skills (`skills`): an overview of the library, searching
//! the feeds, playing, playlists, and organizing folders (`organize`, always
//! with a preview the user applies, and an Undo).
//!
//! * `ollama`   — the local model: start/install, pick a model, streamed chat
//! * `claude`   — Claude Mythos / Fable 5.2 instead, at Anthropic, on the user's own
//!                API key: only when the user picks it (what is asked leaves the computer)
//! * `skills`   — the system prompt, the tools, and what each tool does
//! * `organize` — folder summaries, checked moves, the undo journal
//! * `gauge`    — live GPU / VRAM / CPU load while an answer is generated
//! * `vm`       — 🐧 Linux virtualize: boot a downloaded Linux image in QEMU

pub mod claude;
pub mod gauge;
pub mod ollama;
pub mod mix;
pub mod organize;
pub mod distros;
pub mod skills;
mod text;
pub mod vm;
pub mod web;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui::{self, Color32, RichText};
use serde_json::{json, Value};

use skills::{Action, Library, Memory, Pick};

/// Model steps per message (tool call → answer → tool call …).
const MAX_STEPS: usize = 6;
/// Earlier messages kept for the model.
const KEEP: usize = 24;

enum Line {
    User(String),
    Moe(String),
    Tool(String),
    Note(String),
    Error(String),
    /// How an answer went: tokens, speed, where the model ran.
    Stats(String),
    /// A proposal waiting for the user (index into `Moe::cards`).
    Card(usize),
    /// Feed results with a Download button each (index into `Moe::picks`).
    Picks(usize),
    /// Commands to copy (how to connect an MCP client).
    Setup(String),
    /// A note with a folder to open (where an organize put things).
    Folder(String, std::path::PathBuf),
}

enum CardState {
    Waiting,
    Done(String),
    Cancelled,
}

struct Card {
    action: Action,
    state: CardState,
}

/// What the background tasks tell the tab.
enum Ev {
    Setup(ollama::Setup),
    /// The models that can use tools, for the picker.
    Models(Vec<String>),
    /// Bigger models from the signed list that could be fetched: (tag, GB).
    Offers(Vec<(String, f64)>),
    /// A model fetched from the picker is ready.
    Pulled(String),
    /// The models folder was changed (and Ollama stopped): start again from there.
    ModelsDir(std::path::PathBuf),
    /// Ollama is not installed; wait for the user's click before downloading it.
    NeedsSetup,
    Text(String),
    /// The answer so far, replaced (its repeated lines taken out).
    Live(String),
    /// Ollama's numbers for one model step.
    Stats(ollama::Stats),
    /// How much of the model is in graphics memory: (total, in VRAM) bytes.
    Residency(u64, u64),
    Tool(String),
    Action(Action),
    /// The turn is over: the messages to remember (assistant + tool), or an error.
    Done(Result<Vec<Value>, String>),
}

#[derive(PartialEq)]
enum Status {
    Unknown,
    /// No Ollama here yet: one click sets it up (a few GB, so not without asking).
    NeedsSetup,
    Preparing,
    Ready(String),
    Failed(String),
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Settings {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    cpu_only: bool,
    /// Serve ZenTorrent's tools over MCP (127.0.0.1, with a token).
    #[serde(default)]
    mcp: bool,
    /// Where Ollama keeps the models, when the user moved them (off a full drive).
    #[serde(default)]
    models_dir: Option<std::path::PathBuf>,
    /// The user switched web search (DuckDuckGo) off. Stored the other way round so a
    /// fresh install, and every settings file from before 0.10.31, has it on.
    #[serde(default)]
    no_web: bool,
}

/// A models folder the user picked, waiting for their OK.
#[derive(Clone)]
struct Relocate {
    from: std::path::PathBuf,
    to: std::path::PathBuf,
    /// GB of models in `from`, and GB free where `to` is.
    used_gb: f64,
    free_gb: Option<f64>,
}

fn settings_path() -> std::path::PathBuf {
    crate::seed::data_dir().join("flux-moe.json")
}

/// One answer being generated: what the progress line shows. Dropping it stops
/// the load sampler and the residency poll.
struct Run {
    model: String,
    started: Instant,
    first_text: Option<Instant>,
    /// Streamed text pieces (about one token each) — live, before Ollama's own count.
    pieces: u64,
    stats: ollama::Stats,
    load: Arc<Mutex<gauge::Load>>,
    residency: Option<(u64, u64)>,
    /// Rough size of what the model reads first (≈ 4 characters a token).
    prompt_tokens: usize,
    stop: Arc<AtomicBool>,
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn gb(b: u64) -> f64 {
    b as f64 / (1u64 << 30) as f64
}

/// "3.5 GB, all on the GPU" / "62 % on the GPU, the rest on the CPU" / "on the CPU".
fn placement(total: u64, vram: u64) -> String {
    let pct = if total == 0 { 0 } else { (vram * 100 / total) as u32 };
    match pct {
        99.. => format!("model {:.1} GB, all on the GPU", gb(total)),
        0 => format!("model {:.1} GB, on the CPU", gb(total)),
        p => format!("model {:.1} GB, {p} % on the GPU (the rest on the CPU — slower)", gb(total)),
    }
}

/// The line under an answer.
fn summary(model: &str, s: &ollama::Stats, wall_s: f64, residency: Option<(u64, u64)>) -> String {
    let mut out = format!("{model} · {} tokens · {:.1} tok/s", s.eval_count, s.rate());
    if s.prompt_count > 0 {
        out += &format!(" · read {} tokens in {:.1} s", s.prompt_count, s.prompt_ns as f64 / 1e9);
    }
    if s.load_ns > 500_000_000 {
        out += &format!(" · model loaded in {:.1} s", s.load_ns as f64 / 1e9);
    }
    out += &format!(" · {wall_s:.1} s in all");
    if let Some((t, v)) = residency {
        out += &format!(" · {}", placement(t, v));
    }
    out
}

pub struct Moe {
    status: Status,
    lines: Vec<Line>,
    /// The visible text of the answer being written.
    live: String,
    input: String,
    busy: bool,
    history: Vec<Value>,
    cards: Vec<Card>,
    /// Result lists shown in the chat; `bool` = that row was downloaded.
    picks: Vec<Vec<(Pick, bool)>>,
    events: Arc<Mutex<Vec<Ev>>>,
    memory: Arc<Mutex<Memory>>,
    settings: Settings,
    models: Vec<String>,
    offers: Vec<(String, f64)>,
    /// The picker's "Get …" panel: which model, and whether it fits here.
    offer: Option<(String, ollama::Fit)>,
    /// The picker's Claude panel: the model waiting for the user's OK and API key.
    claude_ask: Option<String>,
    /// "Models folder…": the folder picked, waiting for the user's OK.
    relocate: Option<Relocate>,
    /// The key being typed there (kept only until it is saved or cancelled).
    claude_key: String,
    can_undo: bool,
    /// A message typed this frame, waiting for the app to take a library snapshot.
    pending: Option<String>,
    /// The running answer, so Stop can end it (and the generation in Ollama with it).
    task: Option<tokio::task::JoinHandle<()>>,
    run: Option<Run>,
    /// Typical answer length in tokens (for the progress bar's estimate).
    avg_tokens: f64,
    /// 🐧 Linux virtualize (its own panel; needs no model).
    pub vm: vm::Panel,
}

impl Default for Moe {
    fn default() -> Self {
        let settings: Settings = crate::db::load("flux-moe", Some(&settings_path())).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        // The models folder the user chose holds for everything this run does with Ollama.
        if let Some(dir) = &settings.models_dir {
            std::env::set_var("OLLAMA_MODELS", dir);
        }
        Moe {
            status: Status::Unknown,
            lines: Vec::new(),
            live: String::new(),
            input: String::new(),
            busy: false,
            history: Vec::new(),
            cards: Vec::new(),
            picks: Vec::new(),
            events: Default::default(),
            memory: Default::default(),
            settings,
            models: Vec::new(),
            offers: Vec::new(),
            offer: None,
            claude_ask: None,
            relocate: None,
            claude_key: String::new(),
            can_undo: organize::can_undo(),
            pending: None,
            task: None,
            run: None,
            avg_tokens: 0.0,
            vm: Default::default(),
        }
    }
}

/// One-click questions: (icon, label, what it does, the question sent).
const STARTERS: &[(&str, &str, &str, &str)] = &[
    (
        "✨",
        "What can you do for me?",
        "Five useful things it can do with your library",
        "Now you have access to my data: what can you actually do with it? Name 5 killer things you can do for me with my downloads, media, RSS feeds and folders.",
    ),
    ("📖", "Overview of my library", "What you have, what is downloading, what plays", "Give me an overview of my library: what I have, what is still downloading, and what is playable."),
    ("★", "Top picks from my feeds", "A varied mix of the best torrents in your feeds", "Show me the top picks from my RSS feeds and their history: a varied mix of the best torrents, not one genre."),
    ("🔍", "Find trance in my feeds", "In your feeds and their history, most seeders first", "Find trance in my RSS feeds and history, most seeders first."),
    ("📁", "Organize my music by genre", "Moves are shown first; nothing moves until you Apply", "Organize the music in my download folder into genre folders."),
    ("▶", "Play something", "It picks something good from your library", "Play something from my library — pick something good and tell me what it is."),
];

/// Templates: a click puts the start of a request in the input box, for the user to finish.
const TEMPLATES: &[(&str, &str, &str, &str)] = &[(
    "⚡",
    "Set up an RSS auto-download",
    "A rule that downloads new episodes or releases by themselves — type the show or artist",
    "Auto-download new episodes of ",
)];

impl Moe {
    /// Put a template in the input box, cursor at its end.
    fn template(&mut self, ui: &egui::Ui, text: &str) {
        self.input = text.to_string();
        let id = egui::Id::new("moe-input-text");
        let mut st = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
        st.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(text.chars().count()))));
        st.store(ui.ctx(), id);
        ui.memory_mut(|m| m.request_focus(id));
    }

    fn save_settings(&self) {
        let _ = std::fs::create_dir_all(crate::seed::data_dir());
        let _ = crate::db::save("flux-moe", &serde_json::to_vec_pretty(&self.settings).unwrap_or_default());
    }

    fn push(events: &Arc<Mutex<Vec<Ev>>>, ctx: &egui::Context, ev: Ev) {
        events.lock().unwrap().push(ev);
        ctx.request_repaint();
    }

    /// Start (or retry) getting the model ready.
    /// `install_ok`: the user clicked Set up, so Ollama may be downloaded.
    fn prepare(&mut self, rt: &tokio::runtime::Runtime, ctx: &egui::Context, install_ok: bool) {
        self.status = Status::Preparing;
        let (events, ctx, pick) = (self.events.clone(), ctx.clone(), self.settings.model.clone());
        rt.spawn(async move {
            // Claude was picked and its key is here: nothing local is needed, and nothing is
            // installed for it. The local models still show in the picker when Ollama runs.
            if let Some(m) = pick.clone().filter(|m| claude::is(m) && claude::key().is_some()) {
                Moe::push(&events, &ctx, Ev::Setup(ollama::Setup::Ready(m)));
                if ollama::reachable().await {
                    if let Ok(have) = ollama::models().await {
                        Moe::push(&events, &ctx, Ev::Models(have.into_iter().filter(|m| m.tools).map(|m| m.name).collect()));
                    }
                }
                return;
            }
            if !install_ok && ollama::find_binary().is_none() && !ollama::reachable().await {
                Moe::push(&events, &ctx, Ev::NeedsSetup);
                return;
            }
            ollama::ensure(pick, |s| Moe::push(&events, &ctx, Ev::Setup(s))).await;
            if let Ok(m) = ollama::models().await {
                let names = m.into_iter().filter(|m| m.tools).map(|m| m.name).collect::<Vec<_>>();
                // Models from the signed list that are not here yet, and ZenTorrent's own small
                // offers this Ollama can run: the picker offers them.
                let mut offers: Vec<(String, f64)> = Vec::new();
                if let Ok(man) = ollama::manifest().await {
                    offers.extend(
                        man.extra_models
                            .iter()
                            .chain(&man.models)
                            .filter(|t| !names.contains(t))
                            .filter_map(|t| man.sizes_gb.get(t).map(|gb| (t.clone(), *gb))),
                    );
                }
                let have = ollama::version().await.unwrap_or_default();
                for (tag, gb, need) in ollama::OFFERS {
                    if !names.iter().any(|n| n == tag) && !offers.iter().any(|(t, _)| t == tag) && ollama::at_least(&have, need) {
                        offers.push((tag.to_string(), *gb));
                    }
                }
                Moe::push(&events, &ctx, Ev::Offers(offers));
                Moe::push(&events, &ctx, Ev::Models(names));
            }
        });
    }

    /// Stop Ollama, move the models if asked, point Ollama at the new folder, start again.
    /// Whatever goes wrong before the switch leaves everything as it was (Retry starts Ollama).
    fn start_relocate(&mut self, rt: &tokio::runtime::Runtime, ctx: &egui::Context, r: Relocate, move_them: bool) {
        self.status = Status::Preparing;
        self.lines.push(Line::Note(format!("Changing Flux MoE's models folder to {}…", r.to.display())));
        let (events, ctx) = (self.events.clone(), ctx.clone());
        rt.spawn(async move {
            let say = |t: String| Moe::push(&events, &ctx, Ev::Setup(ollama::Setup::Line(t)));
            let fail = |t: String| Moe::push(&events, &ctx, Ev::Setup(ollama::Setup::Failed(t)));
            if !ollama::stop().await {
                return fail(
                    "Ollama is still running, and it only reads its models folder when it starts. Quit it (its icon by the \
                     clock → Quit Ollama), then choose the folder again. Nothing was changed."
                        .into(),
                );
            }
            if move_them {
                let (from, to, events2, ctx2) = (r.from.clone(), r.to.clone(), events.clone(), ctx.clone());
                let moved =
                    tokio::task::spawn_blocking(move || ollama::move_models(&from, &to, &|t| Moe::push(&events2, &ctx2, Ev::Setup(ollama::Setup::Line(t))))).await;
                match moved {
                    Ok(Ok((files, bytes))) => say(format!("Moved {files} files, {:.1} GB.", bytes as f64 / 1e9)),
                    Ok(Err(e)) => return fail(format!("The models were not moved ({e}). They are still in {}; nothing was changed.", r.from.display())),
                    Err(e) => return fail(format!("The move stopped ({e}). The models are still in {}; nothing was changed.", r.from.display())),
                }
            }
            if let Err(e) = ollama::set_models_dir(&r.to) {
                return fail(e);
            }
            Moe::push(&events, &ctx, Ev::ModelsDir(r.to));
        });
    }

    pub fn send(&mut self, text: String, rt: &tokio::runtime::Runtime, ctx: &egui::Context, mut lib: Library) {
        let Status::Ready(model) = &self.status else { return };
        if self.settings.no_web {
            lib.web = None;
        }
        let model = model.clone();
        self.lines.push(Line::User(text.clone()));
        self.busy = true;
        self.live.clear();
        let mut messages = vec![json!({"role": "system", "content": skills::system(&lib, claude::is(&model))})];
        let start = self.history.len().saturating_sub(KEEP);
        messages.extend(self.history[start..].iter().cloned());
        messages.push(json!({"role": "user", "content": text}));
        self.history.push(json!({"role": "user", "content": text}));
        // Progress: load sampled each second, and where the model sits (Ollama's /api/ps).
        let run = Run {
            model: model.clone(),
            started: Instant::now(),
            first_text: None,
            pieces: 0,
            stats: ollama::Stats::default(),
            load: Default::default(),
            residency: None,
            prompt_tokens: (messages.iter().map(|m| m.to_string().len()).sum::<usize>() + skills::tools_for(lib.web.is_some()).to_string().len()) / 4,
            stop: Arc::new(AtomicBool::new(false)),
        };
        gauge::start(run.load.clone(), run.stop.clone());
        let cloud = claude::is(&model);
        let (events, ctx2, stop, m) = (self.events.clone(), ctx.clone(), run.stop.clone(), model.clone());
        rt.spawn(async move {
            while !cloud && !stop.load(Ordering::Relaxed) {
                if let Some((t, v)) = ollama::residency(&m).await {
                    Moe::push(&events, &ctx2, Ev::Residency(t, v));
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
        self.run = Some(run);
        let (events, ctx, memory, cpu) = (self.events.clone(), ctx.clone(), self.memory.clone(), self.settings.cpu_only);
        self.task = Some(rt.spawn(async move {
            let on = |e: Ev| Moe::push(&events, &ctx, e);
            if !cloud {
                ollama::ensure_placement(&model, cpu).await;
            }
            let base = if cloud { claude::BASE } else { ollama::BASE };
            let r = agent(base, &model, messages, cpu, &lib, &memory, &on).await;
            Moe::push(&events, &ctx, Ev::Done(r));
        }));
    }

    fn drain(&mut self, actions: &mut Vec<Action>) {
        let evs = std::mem::take(&mut *self.events.lock().unwrap());
        for ev in evs {
            match ev {
                Ev::Setup(ollama::Setup::Line(l)) => self.lines.push(Line::Note(l)),
                Ev::Models(m) => self.models = m,
                Ev::Offers(o) => self.offers = o,
                Ev::Pulled(tag) => {
                    self.lines.push(Line::Note(format!("{tag} is ready — Flux MoE uses it now.")));
                    self.offers.retain(|(t, _)| *t != tag);
                    if !self.models.contains(&tag) {
                        self.models.push(tag.clone());
                    }
                    self.settings.model = Some(tag.clone());
                    self.save_settings();
                    self.status = Status::Ready(tag);
                }
                Ev::ModelsDir(dir) => {
                    self.lines.push(Line::Note(format!("Flux MoE's models are now kept in {}.", dir.display())));
                    self.settings.models_dir = Some(dir);
                    self.save_settings();
                    self.models.clear();
                    self.offers.clear();
                    // Starts Ollama again, which reads the folder as it starts.
                    self.status = Status::Unknown;
                }
                Ev::NeedsSetup => self.status = Status::NeedsSetup,
                Ev::Setup(ollama::Setup::Ready(m)) => {
                    self.lines.push(Line::Note(if claude::is(&m) {
                        format!("Flux MoE is ready — {}, at Anthropic: what you ask is sent there, not kept on this computer.", claude::label(&m))
                    } else {
                        format!("Flux MoE is ready — model {m}, on this computer.")
                    }));
                    self.status = Status::Ready(m);
                }
                Ev::Setup(ollama::Setup::Failed(e)) => self.status = Status::Failed(e),
                Ev::Live(t) => self.live = t,
                Ev::Text(t) => {
                    self.live.push_str(&t);
                    if let Some(r) = &mut self.run {
                        r.pieces += 1;
                        r.first_text.get_or_insert_with(Instant::now);
                    }
                }
                Ev::Stats(s) => {
                    if let Some(r) = &mut self.run {
                        r.stats.add(&s);
                    }
                }
                Ev::Residency(t, v) => {
                    if let Some(r) = &mut self.run {
                        r.residency = Some((t, v));
                    }
                }
                Ev::Tool(r) => {
                    self.flush_live();
                    self.lines.push(Line::Tool(r));
                }
                Ev::Action(Action::Picks(p)) => {
                    self.flush_live();
                    self.picks.push(p.into_iter().map(|p| (p, false)).collect());
                    self.lines.push(Line::Picks(self.picks.len() - 1));
                }
                Ev::Action(a) if a.needs_ok() => {
                    self.flush_live();
                    self.cards.push(Card { action: a, state: CardState::Waiting });
                    self.lines.push(Line::Card(self.cards.len() - 1));
                }
                Ev::Action(a) => actions.push(a),
                Ev::Done(r) => {
                    self.busy = false;
                    match r {
                        Ok(msgs) => {
                            // Answers before a tool call were shown when the tool ran; this is the last one.
                            self.live.clear();
                            let last = msgs.last().filter(|m| m["role"] == "assistant").and_then(|m| m["content"].as_str()).unwrap_or("").trim();
                            if !last.is_empty() {
                                self.lines.push(Line::Moe(last.to_string()));
                            }
                            self.history.extend(msgs);
                        }
                        Err(e) => {
                            self.flush_live();
                            self.lines.push(Line::Error(e));
                        }
                    }
                    if let Some(r) = self.run.take() {
                        let wall = r.started.elapsed().as_secs_f64();
                        self.lines.push(Line::Stats(summary(&r.model, &r.stats, wall, r.residency)));
                        if r.stats.eval_count > 0 {
                            // The bar's estimate: a running average of answer lengths.
                            let n = r.stats.eval_count as f64;
                            self.avg_tokens = if self.avg_tokens == 0.0 { n } else { 0.7 * self.avg_tokens + 0.3 * n };
                        }
                    }
                }
            }
        }
    }

    /// Has the user said anything yet (notes from setup don't count)?
    /// An answer is being written right now.
    pub fn busy(&self) -> bool {
        self.busy
    }

    fn talked(&self) -> bool {
        self.lines.iter().any(|l| matches!(l, Line::User(_)))
    }

    fn flush_live(&mut self) {
        let t = ollama::strip_thinking(&std::mem::take(&mut self.live));
        if !t.trim().is_empty() {
            self.lines.push(Line::Moe(t.trim().to_string()));
        }
    }

    /// Is the MCP switch on?
    pub fn mcp_on(&self) -> bool {
        self.settings.mcp
    }

    pub fn mcp_started(&mut self, port: u16, setup: String) {
        self.lines.push(Line::Note(format!(
            "MCP is on: AI clients on this computer can use ZenTorrent's tools at 127.0.0.1:{port} (with the token below). \
             Downloads and file moves they ask for show up here for you to confirm."
        )));
        self.lines.push(Line::Setup(setup));
    }

    pub fn mcp_failed(&mut self, why: String) {
        self.settings.mcp = false;
        self.save_settings();
        self.lines.push(Line::Error(format!("MCP could not start: {why}")));
    }

    /// Something an MCP client asked for that needs the user's OK: a card.
    /// The app finished moving (an organize, or its undo): say so, with the folder to open.
    pub fn moved(&mut self, text: String, folder: Option<std::path::PathBuf>) {
        self.lines.push(match folder {
            Some(f) => Line::Folder(text, f),
            None => Line::Note(text),
        });
        self.can_undo = organize::can_undo();
    }

    pub fn propose(&mut self, a: Action) {
        self.flush_live();
        self.lines.push(Line::Note("🔌 An MCP client asks:".into()));
        self.cards.push(Card { action: a, state: CardState::Waiting });
        self.lines.push(Line::Card(self.cards.len() - 1));
    }

    /// A message the user sent: the app answers with `send` and a fresh library snapshot.
    pub fn take_pending(&mut self) -> Option<String> {
        self.pending.take()
    }

    /// The tab. Returns what the app must do (play, download).
    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, rt: &tokio::runtime::Runtime) -> Vec<Action> {
        let mut actions = Vec::new();
        self.drain(&mut actions);
        if self.status == Status::Unknown {
            self.prepare(rt, ctx, false);
        }
        if self.busy || self.status == Status::Preparing {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        // ── header ──────────────────────────────────────────────
        let current = match &self.status {
            Status::Ready(m) => Some(m.clone()),
            _ => None,
        };
        let failed = matches!(self.status, Status::Failed(_));
        let needs_setup = self.status == Status::NeedsSetup;
        ui.horizontal(|ui| {
            ui.heading("✨ Flux MoE");
            if let Some(m) = &current {
                if claude::is(m) {
                    ui.label(RichText::new("at Anthropic — not on this computer").color(Color32::from_rgb(230, 160, 60)));
                } else {
                    ui.label(RichText::new("on this computer").weak());
                }
                let mut pick = m.clone();
                let mut get: Option<(String, f64)> = None;
                let mut ask_key = false;
                let shown = if claude::is(&pick) { claude::label(&pick) } else { pick.clone() };
                egui::ComboBox::from_id_salt("moe-model").selected_text(shown).show_ui(ui, |ui| {
                    // The families the skills are tested with; the current model always shows.
                    for name in self.models.iter().filter(|n| ollama::PICKER_FAMILIES.iter().any(|f| n.starts_with(f)) || *n == m) {
                        ui.selectable_value(&mut pick, name.clone(), name);
                    }
                    if !self.offers.is_empty() {
                        ui.separator();
                        for (tag, gb) in &self.offers {
                            if ui.selectable_label(false, format!("Get {tag} ({gb:.1} GB)…")).clicked() {
                                get = Some((tag.clone(), *gb));
                            }
                        }
                    }
                    // Not on this computer: Anthropic's models, on the user's own API key.
                    ui.separator();
                    for (id, name) in claude::MODELS {
                        ui.selectable_value(&mut pick, id.to_string(), format!("{name} (at Anthropic, needs an API key)"));
                    }
                    if ui.selectable_label(false, "Anthropic API key…").clicked() {
                        ask_key = true;
                    }
                });
                if ask_key {
                    self.claude_ask = Some(if claude::is(m) { m.clone() } else { claude::MODELS[0].0.to_string() });
                }
                if let Some((tag, gb)) = get {
                    let dir = ollama::models_dir();
                    let drive = dir.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
                    let f = ollama::fit(gb, ollama::vram_gb(), ollama::free_disk_gb(&dir), &drive);
                    self.offer = Some((tag, f));
                }
                if &pick != m {
                    if claude::is(&pick) && claude::key().is_none() {
                        // First say what leaves the computer, and get the key.
                        self.claude_ask = Some(pick);
                    } else {
                        self.settings.model = Some(pick.clone());
                        self.save_settings();
                        self.status = Status::Ready(pick);
                    }
                }
            } else if failed {
                if ui.button("Retry").clicked() {
                    self.prepare(rt, ctx, true);
                }
            } else if !needs_setup {
                ui.spinner();
                ui.label(RichText::new("getting the local model ready…").weak());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .selectable_label(self.vm.open, RichText::new("🐧 Linux virtualize").strong())
                    .on_hover_text("Boot a Linux image you downloaded (.iso / .img) in a virtual machine on this computer")
                    .clicked()
                {
                    self.vm.toggle();
                    ctx.request_repaint();
                }
                if ui.checkbox(&mut self.settings.cpu_only, "CPU only").on_hover_text("Keep the model off the graphics card (slower, cooler).").changed() {
                    self.save_settings();
                }
                let mut web = !self.settings.no_web;
                if crate::moe::web::WEB_SEARCH
                    && ui
                    .checkbox(&mut web, "Web search")
                    .on_hover_text(
                        "Let Flux MoE look things up on the internet with DuckDuckGo (news, the latest album, release dates). \
                         Only the search words leave this computer, through the VPN when it is on; with the VPN wanted \
                         but down, it does not search at all.",
                    )
                    .changed()
                {
                    self.settings.no_web = !web;
                    self.save_settings();
                }
                if ui
                    .checkbox(&mut self.settings.mcp, "MCP")
                    .on_hover_text(
                        "Let AI clients on this computer (Claude Code, Flux MoE elsewhere) use ZenTorrent's tools over MCP. \
                         Only this computer, only with the token; downloads and moves wait for your OK here.",
                    )
                    .changed()
                {
                    self.save_settings();
                }
                if ui
                    .add_enabled(!self.busy && self.status != Status::Preparing, egui::Button::new("Models folder…").small())
                    .on_hover_text(format!("Where the AI models are kept — they are big, and this can be another drive.\nNow: {}", ollama::models_dir().display()))
                    .clicked()
                {
                    let from = ollama::models_dir();
                    if let Some(to) = rfd::FileDialog::new().set_title("A folder for Flux MoE's models").pick_folder() {
                        if to != from {
                            self.relocate = Some(Relocate { used_gb: ollama::models_size(&from) as f64 / 1e9, free_gb: ollama::free_disk_gb(&to), from, to });
                        }
                    }
                }
                if self.can_undo && ui.button("↶ Undo last organize").on_hover_text("Put the last applied moves back").clicked() {
                    // The app puts them back, with the torrents in them.
                    actions.push(Action::UndoMoves);
                    self.can_undo = false;
                    self.lines.push(Line::Note("Undoing the last organize…".into()));
                }
                if self.busy && ui.button("Stop").on_hover_text("Stop this answer").clicked() {
                    if let Some(t) = self.task.take() {
                        t.abort();
                    }
                    self.busy = false;
                    self.flush_live();
                    if let Some(r) = self.run.take() {
                        let wall = r.started.elapsed().as_secs_f64();
                        self.lines.push(Line::Stats(format!("stopped after {wall:.0} s · {}", summary(&r.model, &r.stats, wall, r.residency))));
                    } else {
                        self.lines.push(Line::Note("Stopped.".into()));
                    }
                }
                if self.talked() && !self.busy && ui.button("New chat").clicked() {
                    self.lines.clear();
                    self.history.clear();
                    *self.memory.lock().unwrap() = Memory::default();
                }
            });
        });
        if let Status::Failed(e) = &self.status {
            ui.colored_label(Color32::from_rgb(230, 160, 60), e);
        }
        if self.vm.open {
            self.vm.ui(ui, rt);
            actions.extend(self.vm.take_actions());
        }
        // The picker's "Get …": what it costs and how it would run here, before anything downloads.
        if let Some((tag, f)) = self.offer.clone() {
            egui::Frame::new().fill(Color32::from_rgb(34, 38, 48)).corner_radius(8.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                ui.label(RichText::new(format!("Get {tag}?")).strong());
                ui.label(&f.text);
                ui.horizontal(|ui| {
                    let go = ui.add_enabled(f.can_get, egui::Button::new(RichText::new("Download").strong()));
                    if go.clicked() {
                        let (events, ctx2, t) = (self.events.clone(), ctx.clone(), tag.clone());
                        rt.spawn(async move {
                            let say = |s| Moe::push(&events, &ctx2, Ev::Setup(s));
                            match ollama::pull(&t, &say).await {
                                Ok(()) => Moe::push(&events, &ctx2, Ev::Pulled(t)),
                                Err(e) => say(ollama::Setup::Line(format!("Could not get {t}: {e}"))),
                            }
                        });
                        self.lines.push(Line::Note(format!("Getting {tag} — progress shows here.")));
                        self.offer = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.offer = None;
                    }
                });
            });
        }
        // "Models folder…": where they go, what moves, and that Ollama restarts — before anything happens.
        if let Some(r) = self.relocate.clone() {
            egui::Frame::new().fill(Color32::from_rgb(34, 38, 48)).corner_radius(8.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                ui.label(RichText::new("Keep Flux MoE's models in this folder?").strong());
                let free = r.free_gb.map(|f| format!(" ({f:.1} GB free there)")).unwrap_or_default();
                ui.label(format!("New: {}{free}\nNow: {} ({:.1} GB of models)", r.to.display(), r.from.display(), r.used_gb));
                ui.label(
                    RichText::new(
                        "Ollama is stopped and started again for this: it only reads its models folder when it starts. \
                         Moving copies everything first and removes the old copy only when all of it has arrived.",
                    )
                    .weak(),
                );
                let room = r.free_gb.is_none_or(|f| f >= r.used_gb + 0.5);
                if !room {
                    ui.colored_label(Color32::from_rgb(230, 160, 60), "There is not enough room there for the models you have.");
                }
                ui.horizontal(|ui| {
                    let moved = ui.add_enabled(room && r.used_gb > 0.0, egui::Button::new(RichText::new("Move the models and switch").strong())).clicked();
                    let only = ui
                        .button("Switch without moving")
                        .on_hover_text("The models you have stay where they are (delete them there yourself to free the space); Flux MoE downloads a model into the new folder.")
                        .clicked();
                    if moved || only {
                        self.relocate = None;
                        self.start_relocate(rt, ctx, r.clone(), moved);
                    }
                    if ui.button("Cancel").clicked() {
                        self.relocate = None;
                    }
                });
            });
        }
        // The picker's Claude models: what leaves the computer, and the key, before anything is sent.
        if let Some(model) = self.claude_ask.clone() {
            egui::Frame::new().fill(Color32::from_rgb(34, 38, 48)).corner_radius(8.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                ui.label(RichText::new(format!("Use {}?", claude::label(&model))).strong());
                ui.label(
                    "This model runs at Anthropic, not on this computer. What you ask, and what Flux MoE looks up to answer \
                     (the names of your torrents, files and feed items), is sent to api.anthropic.com over HTTPS and billed \
                     to your Anthropic account. It does not go through the ZenTorrent VPN. Downloads and moves still wait \
                     for your OK here.",
                );
                if model.contains("mythos") {
                    ui.label(RichText::new("Claude Mythos is only for organisations Anthropic has verified. Claude Fable 5.2 is the same model, for every account.").weak());
                }
                ui.horizontal(|ui| {
                    ui.label("Anthropic API key:");
                    ui.add(egui::TextEdit::singleline(&mut self.claude_key).password(true).desired_width(320.0).hint_text("sk-ant-…"));
                });
                let saved = claude::key().is_some();
                ui.horizontal(|ui| {
                    let typed = !self.claude_key.trim().is_empty();
                    let go = ui.add_enabled(typed || saved, egui::Button::new(RichText::new(if typed || !saved { "Save key and use it" } else { "Use it" }).strong()));
                    if go.clicked() {
                        let kept = if typed { claude::save_key(&self.claude_key) } else { Ok(()) };
                        self.claude_key.clear();
                        match kept {
                            Ok(()) => {
                                self.lines.push(Line::Note(format!(
                                    "Flux MoE now uses {}, at Anthropic. Pick a local model in the picker to keep everything on this computer again.",
                                    claude::label(&model)
                                )));
                                self.settings.model = Some(model.clone());
                                self.save_settings();
                                self.status = Status::Ready(model.clone());
                                self.claude_ask = None;
                            }
                            Err(e) => self.lines.push(Line::Error(format!("The key could not be saved: {e}"))),
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        self.claude_key.clear();
                        self.claude_ask = None;
                    }
                });
            });
        }
        if self.status == Status::NeedsSetup {
            ui.add_space(8.0);
            ui.label(
                "Flux MoE runs an AI model on this computer, so nothing you ask leaves it. That needs Ollama \
                 (about 1.6 GB) and a model (about 2.5 GB; 6.6 GB on a graphics card with 6 GB or more), downloaded once \
                 into the models folder (see \"Models folder…\" above to keep it off this drive) and checked against ZenTorrent's \
                 signed list before anything runs.",
            );
            if ui.button(RichText::new("Set up Flux MoE (4 to 8 GB, once)").strong()).clicked() {
                self.prepare(rt, ctx, true);
            }
            if ui
                .button("Or use Claude at Anthropic instead…")
                .on_hover_text("Nothing to download, but what you ask is sent to Anthropic. Needs your own Anthropic API key.")
                .clicked()
            {
                self.claude_ask = Some(claude::MODELS[0].0.to_string());
            }
        }
        ui.separator();

        // ── input (bottom) ──────────────────────────────────────
        let ready = matches!(self.status, Status::Ready(_)) && !self.busy;
        let mut send: Option<String> = None;
        let mut template: Option<String> = None;
        egui::Panel::bottom("moe-input").show(ui, |ui| {
            ui.add_space(6.0);
            // What the last answer offered to do next ("Organize my music"), one click each.
            let last = self.lines.iter().rev().find_map(|l| if let Line::Moe(t) = l { Some(t.as_str()) } else { None });
            let next = if self.busy { Vec::new() } else { last.map(text::follow_ups).unwrap_or_default() };
            if !next.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Try:").small().weak());
                    for f in next {
                        if ui.add_enabled(ready, egui::Button::new(RichText::new(&f).small())).on_hover_text("Ask this").clicked() {
                            send = Some(f);
                        }
                    }
                });
                ui.add_space(2.0);
            }
            let id = egui::Id::new("moe-input-text");
            // Enter sends; Shift+Enter is a new line.
            let enter = ready
                && ui.memory(|m| m.has_focus(id))
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            ui.horizontal(|ui| {
                ui.menu_button("💡", |ui| {
                    ui.label(RichText::new("Ask Flux MoE").small().weak());
                    for (icon, label, hint, prompt) in STARTERS {
                        if ui.add_enabled(ready, egui::Button::new(format!("{icon}  {label}"))).on_hover_text(*hint).clicked() {
                            send = Some(prompt.to_string());
                            ui.close();
                        }
                    }
                    ui.separator();
                    ui.label(RichText::new("Start from a template").small().weak());
                    for (icon, label, hint, text) in TEMPLATES {
                        if ui.add_enabled(ready, egui::Button::new(format!("{icon}  {label}…"))).on_hover_text(*hint).clicked() {
                            template = Some(text.to_string());
                            ui.close();
                        }
                    }
                })
                .response
                .on_hover_text("Questions to start from");
                let edit = ui.add_enabled(
                    ready,
                    egui::TextEdit::multiline(&mut self.input)
                        .id(id)
                        .desired_rows(1)
                        .hint_text("Ask Flux MoE — e.g. “make a playlist of my newest trance”   (Shift+Enter: new line)")
                        .desired_width(ui.available_width() - 70.0),
                );
                if (ui.add_enabled(ready, egui::Button::new(RichText::new("Send").strong())).clicked() || enter) && !self.input.trim().is_empty() {
                    send = Some(std::mem::take(&mut self.input).trim().to_string());
                    edit.request_focus();
                }
            });
            ui.add_space(4.0);
        });
        if send.is_some() {
            self.pending = send;
        }
        if let Some(t) = template.take() {
            self.template(ui, &t);
        }

        // ── transcript ──────────────────────────────────────────
        let mut decided: Option<(usize, bool)> = None;
        let mut grab: Option<(usize, usize)> = None;
        let mut tile: Option<String> = None;
        let mut template: Option<String> = None;
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            if !self.talked() {
                ui.add_space(16.0);
                ui.label(
                    RichText::new(
                        "Flux MoE knows your torrents, your RSS feeds and your folders, and runs on this computer: \
                         nothing you ask leaves it. Moves are always shown first, and you press Apply.",
                    )
                    .weak(),
                );
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(10.0, 10.0);
                    for (icon, label, hint, prompt) in STARTERS {
                        let mut job = egui::text::LayoutJob::default();
                        let body = egui::TextStyle::Body.resolve(ui.style());
                        job.append(&format!("{icon}  {label}\n"), 0.0, egui::TextFormat::simple(body, ui.visuals().strong_text_color()));
                        job.append(hint, 0.0, egui::TextFormat::simple(egui::TextStyle::Small.resolve(ui.style()), ui.visuals().weak_text_color()));
                        let b = egui::Button::new(job).min_size(egui::vec2(290.0, 54.0)).corner_radius(10.0);
                        if ui.add_enabled(ready, b).clicked() {
                            tile = Some(prompt.to_string());
                        }
                    }
                    for (icon, label, hint, text) in TEMPLATES {
                        let mut job = egui::text::LayoutJob::default();
                        let body = egui::TextStyle::Body.resolve(ui.style());
                        job.append(&format!("{icon}  {label}…\n"), 0.0, egui::TextFormat::simple(body, Color32::from_rgb(250, 200, 40)));
                        job.append(hint, 0.0, egui::TextFormat::simple(egui::TextStyle::Small.resolve(ui.style()), ui.visuals().weak_text_color()));
                        let b = egui::Button::new(job).min_size(egui::vec2(290.0, 54.0)).corner_radius(10.0);
                        if ui.add_enabled(ready, b).on_hover_text("Fills in the start; you finish it and press Send").clicked() {
                            template = Some(text.to_string());
                        }
                    }
                });
            }
            for line in &self.lines {
                match line {
                    Line::User(t) => bubble(ui, t, Color32::from_rgb(40, 70, 110), true),
                    Line::Moe(t) => answer(ui, t, true),
                    Line::Tool(t) => {
                        ui.label(RichText::new(format!("  · {t}")).small().color(Color32::from_rgb(140, 170, 200)));
                    }
                    Line::Note(t) => {
                        ui.label(RichText::new(t).small().weak());
                    }
                    Line::Folder(t, dir) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(t).small().color(Color32::from_rgb(120, 200, 140)));
                            if ui.small_button("Open folder").on_hover_text(dir.display().to_string()).clicked() {
                                let _ = crate::open_folder(dir);
                            }
                        });
                    }
                    Line::Setup(t) => {
                        egui::Frame::new().fill(Color32::from_rgb(22, 26, 32)).corner_radius(6.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(t).monospace().size(11.0)).selectable(true).wrap());
                            if ui.small_button("📋 Copy").on_hover_text("Paste it in a terminal").clicked() {
                                ui.ctx().copy_text(t.clone());
                            }
                        });
                    }
                    Line::Error(t) => {
                        ui.colored_label(Color32::from_rgb(230, 120, 100), t);
                    }
                    Line::Stats(t) => {
                        ui.label(RichText::new(t).small().color(Color32::from_rgb(120, 140, 160)));
                        ui.add_space(4.0);
                    }
                    Line::Picks(i) => {
                        if let Some(rows) = self.picks.get(*i) {
                            if let Some(r) = picks_ui(ui, rows) {
                                grab = Some((*i, r));
                            }
                        }
                    }
                    Line::Card(i) => {
                        if let Some(c) = self.cards.get(*i) {
                            if let Some(ok) = card_ui(ui, *i, c) {
                                decided = Some((*i, ok));
                            }
                        }
                    }
                }
            }
            if !self.live.is_empty() {
                answer(ui, &ollama::strip_thinking(&self.live), false);
            }
            if let Some(r) = &self.run {
                progress_ui(ui, r, self.avg_tokens);
            }
        });

        if tile.is_some() {
            self.pending = tile;
        }
        if let Some(t) = template {
            self.template(ui, &t);
        }

        // A Download button in a result list: the click is the user's OK.
        if let Some((list, row)) = grab {
            if let Some((p, done)) = self.picks.get_mut(list).and_then(|l| l.get_mut(row)) {
                *done = true;
                actions.push(Action::Download { title: p.title.clone(), link: p.link.clone(), feed_key: p.feed_key.clone() });
            }
        }
        if let Some((i, ok)) = decided {
            let card = &mut self.cards[i];
            if !ok {
                card.state = CardState::Cancelled;
            } else {
                match &card.action {
                    Action::Moves { root, moves } => {
                        // The app moves them, and moves the torrents in them along.
                        actions.push(Action::ApplyMoves { root: root.clone(), moves: moves.clone() });
                        card.state = CardState::Done("Moving…".into());
                    }
                    Action::Rule { rule, .. } => {
                        card.state = CardState::Done(format!("Rule “{}” added — it is in the RSS feeds tab, under ⚡ Auto-download.", rule.name));
                        actions.push(card.action.clone());
                    }
                    other => {
                        actions.push(other.clone());
                        card.state = CardState::Done("Started — see Downloads.".into());
                    }
                }
            }
        }
        actions
    }
}

/// A result list from the feeds: each row with its numbers and a Download button.
/// Returns the row whose button was clicked.
fn picks_ui(ui: &mut egui::Ui, rows: &[(Pick, bool)]) -> Option<usize> {
    let mut clicked = None;
    egui::Frame::new()
        .fill(Color32::from_rgb(28, 34, 44))
        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(70, 100, 140)))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (row, (p, done)) in rows.iter().enumerate() {
                ui.horizontal(|ui| {
                    // The button is laid out first (right side), so a long title is cut, never the button.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if *done {
                            ui.label(RichText::new("✓ started").small().color(Color32::from_rgb(120, 200, 140)));
                        } else if ui.button("⬇ Download").on_hover_text("Start this download now — see Downloads").clicked() {
                            clicked = Some(row);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.label(RichText::new(format!("{:>2}", p.id)).monospace().weak());
                            ui.vertical(|ui| {
                                ui.add(egui::Label::new(RichText::new(&p.title).strong()).truncate()).on_hover_text(&p.title);
                                let mut meta = vec![p.feed.clone()];
                                if let Some(s) = p.size {
                                    meta.push(crate::human(s));
                                }
                                if let Some(s) = p.seeders {
                                    meta.push(format!("{s} seeders"));
                                }
                                if let Some(g) = p.grabs {
                                    meta.push(format!("{g} downloads"));
                                }
                                meta.push(format!("seen {} ago", p.seen));
                                if p.freeleech {
                                    meta.push("freeleech".into());
                                }
                                ui.label(RichText::new(meta.join(" · ")).small().weak());
                            });
                        });
                    });
                });
                if row + 1 < rows.len() {
                    ui.separator();
                }
            }
        });
    ui.add_space(4.0);
    clicked
}

/// The live panel while an answer is generated (as in sigil-top): what it waits
/// for or how fast it writes, an estimated bar, and the machine's load.
fn progress_ui(ui: &mut egui::Ui, r: &Run, avg_tokens: f64) {
    let elapsed = r.started.elapsed().as_secs_f64();
    egui::Frame::new().fill(Color32::from_rgb(30, 34, 40)).corner_radius(6.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        // Tokens so far: Ollama's own count for finished steps, else the streamed pieces.
        let tokens = r.pieces.max(r.stats.eval_count);
        match r.first_text {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    let what = if r.stats.eval_count > 0 {
                        "using its tools, then reading what they found".to_string()
                    } else {
                        format!("loading the model and reading your request (~{} tokens)", r.prompt_tokens)
                    };
                    ui.label(RichText::new(format!("{what} · {elapsed:.0} s")).weak());
                });
            }
            Some(t0) => {
                let rate = r.pieces as f64 / t0.elapsed().as_secs_f64().max(0.05);
                let target = if avg_tokens > 0.0 { avg_tokens } else { 150.0 };
                // An estimate: never claims done before the model says so.
                let frac = (tokens as f64 / target).min(0.95) as f32;
                let left = match (rate > 0.5).then(|| (target - tokens as f64).max(0.0) / rate) {
                    Some(s) => format!("about {s:.0} s left"),
                    None => "…".into(),
                };
                ui.add(egui::ProgressBar::new(frac).animate(true).text(format!("{tokens} tokens · {rate:.1} tok/s · {left} · {elapsed:.0} s")));
            }
        }
        let l = r.load.lock().map(|l| *l).unwrap_or_default();
        let mut parts = Vec::new();
        if let (Some(g), Some(u), Some(t)) = (l.gpu_pct, l.vram_used_mb, l.vram_total_mb) {
            parts.push(format!("GPU {g} % · VRAM {:.1} / {:.1} GB", u as f64 / 1024.0, t as f64 / 1024.0));
        }
        if let Some(c) = l.gpu_temp_c {
            parts.push(format!("{c} °C"));
        }
        if let Some(c) = l.cpu_pct {
            parts.push(format!("CPU {c} %"));
        }
        if let Some((t, v)) = r.residency {
            parts.push(placement(t, v));
        }
        if !parts.is_empty() {
            let hot = l.gpu_temp_c.is_some_and(|c| c >= 85);
            let color = if hot {
                Color32::from_rgb(230, 120, 100)
            } else if l.gpu_pct.unwrap_or(0) >= 50 {
                Color32::from_rgb(120, 210, 140)
            } else {
                Color32::from_rgb(170, 170, 180)
            };
            let tip = if hot { "The graphics card is hot — tick CPU only to keep the model off it." } else { "Measured every second while Flux MoE answers." };
            ui.label(RichText::new(parts.join(" · ")).small().color(color)).on_hover_text(tip);
        }
    });
}

/// An answer from Flux MoE: its Markdown shown formatted; Copy once it is finished.
fn answer(ui: &mut egui::Ui, text: &str, done: bool) {
    egui::Frame::new().fill(Color32::from_rgb(38, 38, 44)).corner_radius(8.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        ui.set_max_width(ui.available_width() * 0.9);
        text::show(ui, text);
        if done && ui.small_button("📋 Copy").on_hover_text("Copy this answer").clicked() {
            ui.ctx().copy_text(text.to_string());
        }
    });
    ui.add_space(4.0);
}

fn bubble(ui: &mut egui::Ui, text: &str, fill: Color32, right: bool) {
    let layout = if right { egui::Layout::right_to_left(egui::Align::TOP) } else { egui::Layout::left_to_right(egui::Align::TOP) };
    ui.with_layout(layout, |ui| {
        egui::Frame::new().fill(fill).corner_radius(8.0).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
            ui.set_max_width(ui.available_width() * 0.8);
            // Top-down inside the bubble: in a question's right-to-left layout a label does
            // not wrap, it grows to the left past the edge, and its start was cut off.
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.add(egui::Label::new(text).wrap().selectable(true));
            });
        });
    });
    ui.add_space(4.0);
}

/// A proposal card. Returns Some(true) on Apply, Some(false) on Cancel.
fn card_ui(ui: &mut egui::Ui, i: usize, c: &Card) -> Option<bool> {
    let mut out = None;
    egui::Frame::new().fill(Color32::from_rgb(34, 44, 38)).stroke(egui::Stroke::new(1.0, Color32::from_rgb(90, 160, 110))).corner_radius(8.0).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        match &c.action {
            Action::Download { title, link, feed_key } => {
                ui.label(RichText::new("Download?").strong());
                ui.label(title);
                // Not from one of your feeds (an MCP client's link): say where it comes from.
                if feed_key.is_empty() {
                    let from = if link.starts_with("magnet:") { "a magnet link".to_string() } else { crate::rss::display_url(link) };
                    ui.label(RichText::new(format!("from {from}")).small().weak());
                }
            }
            Action::Rule { rule, matched, examples } => {
                ui.label(RichText::new("Add this auto-download rule?").strong());
                ui.label(RichText::new(&rule.name).strong().color(Color32::from_rgb(250, 200, 40)));
                ui.label(RichText::new(format!("Understood as:  {}", crate::autodl::plan(&rule.query, rule.quality).describe())).small());
                ui.label(
                    RichText::new(if *matched == 0 {
                        "Nothing seen in your feeds matches yet; it will catch new items that do.".to_string()
                    } else {
                        format!("It would have caught {matched} item{} seen so far, e.g.:", if *matched == 1 { "" } else { "s" })
                    })
                    .small()
                    .weak(),
                );
                for t in examples.iter().take(3) {
                    ui.label(RichText::new(format!("  · {t}")).small().weak());
                }
                ui.label(RichText::new("From now on, new items that match download by themselves.").small().weak());
            }
            Action::Moves { root, moves } => {
                ui.label(RichText::new(format!("Move {} item{} in {}", moves.len(), if moves.len() == 1 { "" } else { "s" }, root.display())).strong());
                egui::ScrollArea::vertical().id_salt(("moves", i)).max_height(220.0).show(ui, |ui| {
                    for m in moves {
                        let from = m.from.strip_prefix(root).unwrap_or(&m.from).to_string_lossy().into_owned();
                        let to = m.to.strip_prefix(root).unwrap_or(&m.to).to_string_lossy().into_owned();
                        ui.label(RichText::new(format!("{from}  →  {to}/")).monospace().small());
                    }
                });
            }
            _ => {}
        }
        match &c.state {
            CardState::Waiting => {
                ui.horizontal(|ui| {
                    let go = match c.action {
                        Action::Download { .. } => "Download",
                        Action::Rule { .. } => "Add rule",
                        _ => "Apply",
                    };
                    if ui.button(RichText::new(go).strong()).clicked() {
                        out = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        out = Some(false);
                    }
                });
            }
            CardState::Done(t) => {
                ui.label(RichText::new(format!("✓ {t}")).color(Color32::from_rgb(120, 200, 140)));
            }
            CardState::Cancelled => {
                ui.label(RichText::new("Cancelled — nothing changed.").weak());
            }
        }
    });
    ui.add_space(4.0);
    out
}

/// One user message: model ↔ tools until the model answers in words. Everything
/// it does is reported through `on` (the tab's event queue, or `--ask`'s printer).
async fn agent(
    base: &str,
    model: &str,
    mut messages: Vec<Value>,
    cpu_only: bool,
    lib: &Library,
    memory: &Mutex<Memory>,
    on: &(impl Fn(Ev) + Sync),
) -> Result<Vec<Value>, String> {
    let tools = skills::tools_for(lib.web.is_some());
    let first_new = messages.len();
    // A Claude model answers from Anthropic, on the user's key; anything else is local.
    let key = match claude::is(model) {
        true => Some(claude::key().ok_or_else(|| "no Anthropic API key is saved — choose \"Anthropic API key…\" in the model picker".to_string())?),
        false => None,
    };
    // The tools called this turn, and whether the model was already sent back once for
    // claiming something it did not do.
    let mut used: Vec<String> = Vec::new();
    let mut nudged = false;
    let mut cut_off = false;
    let mut looped = false;
    for _ in 0..MAX_STEPS {
        let step = match &key {
            Some(k) => claude::chat(base, k, model, &messages, &tools, |t| on(Ev::Text(t.to_string()))).await,
            None => ollama::chat(base, model, &messages, &tools, cpu_only, |t| on(Ev::Text(t.to_string()))).await,
        };
        let reply = match step {
            Ok(r) => r,
            // A tool call cut off mid-way (Ollama: "invalid tool call arguments … unexpected end
            // of JSON input"): once, ask for a shorter one instead of ending the answer.
            Err(e) if e.contains("invalid tool call arguments") && !cut_off => {
                cut_off = true;
                on(Ev::Tool("its tool call was cut off — asked it for a shorter one".into()));
                messages.push(json!({"role": "user", "content":
                    "[ZenTorrent] Your last tool call was cut off before it ended, so it did not run. Call it again, \
                     shorter: for make_playlist give the file ids (numbers) torrent_files or scan_folder returned, \
                     not paths, and at most 40 tracks."}));
                continue;
            }
            Err(e) => return Err(e),
        };
        on(Ev::Stats(reply.stats));
        if reply.looped {
            on(Ev::Live(reply.content.clone()));
        }
        let mut said = json!({"role": "assistant", "content": reply.content, "tool_calls": reply.tool_calls});
        if let Some(raw) = &reply.raw {
            said["claude"] = raw.clone();
        }
        messages.push(said);
        // Talking in circles ("I'll scan the folder again…" over and over, calling nothing): it
        // was stopped; once, tell it to act, then give up.
        if reply.looped && reply.tool_calls.is_empty() {
            if looped {
                on(Ev::Tool("it kept repeating itself — stopped; nothing was done".into()));
                return Ok(remember(messages.split_off(first_new)));
            }
            looped = true;
            on(Ev::Tool("it started repeating itself — stopped it and asked it to act".into()));
            messages.push(json!({"role": "user", "content":
                "[ZenTorrent] You were repeating the same sentences without calling a tool, so nothing happened. \
                 Call the tool now — for a mix or playlist by mood or genre that is make_mix with words describing \
                 it — or answer in one or two sentences."}));
            continue;
        }
        if reply.tool_calls.is_empty() {
            // "Now playing…" with no play: nothing happened. Send it back once to really do it.
            match skills::unbacked_claim(&reply.content, &used) {
                Some(note) if !nudged => {
                    nudged = true;
                    on(Ev::Tool("it said it was done without doing it — asked it to really do it".into()));
                    messages.push(json!({"role": "user", "content": note}));
                    continue;
                }
                Some(_) => on(Ev::Tool("it said it was done, but called no tool: nothing was started or saved".into())),
                None => {}
            }
            // "I can't search the internet" while it can (or "I searched" without searching):
            // once, send it back to search.
            if lib.web.is_some() && !nudged {
                if let Some(note) = skills::web_nudge(&reply.content, &used) {
                    nudged = true;
                    on(Ev::Tool("it said it could not search, or had searched without doing it — reminded it that it can".into()));
                    messages.push(json!({"role": "user", "content": note}));
                    continue;
                }
            }
            return Ok(remember(messages.split_off(first_new)));
        }
        for call in &reply.tool_calls {
            let name = call["function"]["name"].as_str().unwrap_or("");
            used.push(name.to_string());
            // Some models send the arguments as a JSON string.
            let args = match &call["function"]["arguments"] {
                Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                v => v.clone(),
            };
            // The web search waits on the internet, so it runs here (no lock held), not in `run`.
            let out = if name == skills::SEARCH_WEB && lib.web.is_some() {
                skills::search_web(&args, lib).await
            } else {
                let mut mem = memory.lock().unwrap();
                skills::run(name, &args, lib, &mut mem)
            };
            on(Ev::Tool(out.receipt));
            if let Some(a) = out.action {
                on(Ev::Action(a));
            }
            let mut content = out.for_model.to_string();
            if content.len() > 12_000 {
                let mut cut = 12_000;
                while !content.is_char_boundary(cut) {
                    cut -= 1;
                }
                content.truncate(cut);
                content.push_str("…(cut)");
            }
            messages.push(json!({"role": "tool", "tool_name": name, "content": content}));
        }
    }
    Ok(remember(messages.split_off(first_new)))
}

/// What a turn leaves in the history. Claude's own blocks (its reasoning among them) are
/// only good inside the turn that made them: the next message has a new skill prompt and
/// a trimmed history, and Anthropic's API refuses reasoning replayed against a changed
/// conversation. So they stay behind; the text and the tool calls are remembered.
fn remember(mut msgs: Vec<Value>) -> Vec<Value> {
    for m in &mut msgs {
        if let Some(o) = m.as_object_mut() {
            o.remove("claude");
        }
    }
    msgs
}

/// `zentorrent --ask "<question>"`: one Flux MoE turn in the terminal, against the
/// real local model and the real folder — but actions are only printed, never done.
pub async fn ask(question: &str, mut lib: Library, cpu_only: bool, model: Option<String>) -> Result<(), String> {
    use std::io::Write;
    let settings: Settings = crate::db::load("flux-moe", Some(&settings_path())).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if settings.no_web {
        lib.web = None;
    }
    let cpu_only = cpu_only || settings.cpu_only;
    // A Claude model (--model, or the tab's pick) answers from Anthropic: no local model is touched.
    let cloud = model.as_deref().or(settings.model.as_deref()).filter(|m| claude::is(m)).map(str::to_string);
    let model = match cloud.clone() {
        Some(m) => m,
        None => {
            // Installed but stopped (closed from the tray, or quit by itself): start it again.
            ollama::wake().await?;
            let have = ollama::models().await?;
            // --model: that model or an error, never a quiet fallback (it is for comparing models).
            if let Some(m) = model.as_deref().filter(|m| !have.iter().any(|x| x.name == *m && x.tools)) {
                return Err(format!("{m} is not installed here, or cannot use tools (ollama pull {m})"));
            }
            ollama::choose(&have, model.as_deref().or(settings.model.as_deref()), ollama::wants_default()).ok_or("no model that can use tools is installed")?
        }
    };
    let base = if cloud.is_some() { claude::BASE } else { ollama::BASE };
    let place = if cloud.is_some() { " (at Anthropic)" } else if cpu_only { " (CPU only)" } else { "" };
    println!("Flux MoE · {model}{place} · {}", lib.folder.display());
    let started = std::time::Instant::now();
    let messages = vec![json!({"role": "system", "content": skills::system(&lib, cloud.is_some())}), json!({"role": "user", "content": question})];
    let memory = Mutex::new(Memory::default());
    let totals = Mutex::new(ollama::Stats::default());
    let print = |ev: Ev| {
        match ev {
            Ev::Text(t) => print!("{t}"),
            Ev::Stats(s) => totals.lock().unwrap().add(&s),
            Ev::Tool(r) => println!("\n  · {r}"),
            Ev::Action(Action::Moves { root, moves }) => {
                println!("\n  [would ask the user to apply {} moves in {}]", moves.len(), root.display());
                for m in &moves {
                    println!("     {}  →  {}/", m.from.strip_prefix(&root).unwrap_or(&m.from).display(), m.to.strip_prefix(&root).unwrap_or(&m.to).display());
                }
            }
            Ev::Action(a) => println!("\n  [would {a:?}]"),
            _ => {}
        }
        let _ = std::io::stdout().flush();
    };
    if cloud.is_none() && ollama::ensure_placement(&model, cpu_only).await {
        println!("  (the model was on the CPU though a GPU is here — reloading it onto the GPU)");
    }
    agent(base, &model, messages, cpu_only, &lib, &memory, &print).await?;
    let s = *totals.lock().unwrap();
    let residency = if cloud.is_some() { None } else { ollama::residency(&model).await };
    println!("\n({})", summary(&model, &s, started.elapsed().as_secs_f64(), residency));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    /// A one-connection-per-reply stand-in for Ollama's /api/chat: each request
    /// gets the next canned NDJSON stream; the request bodies are returned.
    fn fake_ollama(replies: Vec<Vec<Value>>) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for lines in replies {
                let (mut s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if h == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                seen.push(serde_json::from_slice(&body).unwrap());
                let out: String = lines.iter().map(|l| l.to_string() + "\n").collect();
                write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n{out}").unwrap();
            }
            seen
        });
        (base, h)
    }

    fn library() -> Library {
        let entry = |title: &str, seeders| crate::history::Entry {
            title: title.into(),
            link: format!("https://tracker.example/dl?id=1&passkey=SECRET-{title}"),
            feed: "Music".into(),
            in_feed: true,
            seeders: Some(seeders),
            ..Default::default()
        };
        Library { feeds: vec![entry("Trance Classics 2026", 300), entry("Uplifting Trance 2025", 77), entry("Jazz Night", 9)], ..Default::default() }
    }

    #[test]
    fn a_tool_call_runs_the_skill_and_the_answer_comes_back() {
        let (base, server) = fake_ollama(vec![
            vec![
                json!({"message": {"role": "assistant", "content": "", "tool_calls": [
                    {"function": {"name": "search_feeds", "arguments": {"query": "trance", "sort": "seeders"}}}]}, "done": false}),
                json!({"done": true, "eval_count": 29, "eval_duration": 1_000_000_000u64, "prompt_eval_count": 2114, "prompt_eval_duration": 2_000_000_000u64}),
            ],
            vec![
                json!({"message": {"content": "Top pick: Trance Classics 2026 (300 seeders)."}, "done": false}),
                json!({"message": {"content": " Want it? ", "tool_calls": [
                    {"function": {"name": "download", "arguments": "{\"id\": 1}"}}]}, "done": false}),
                json!({"done": true}),
            ],
            vec![json!({"message": {"content": "Waiting for you to press Download."}, "done": true})],
        ]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let events = Mutex::new(Vec::new());
        let on = |e: Ev| events.lock().unwrap().push(e);
        let memory = Mutex::new(Memory::default());
        let msgs = vec![json!({"role": "system", "content": skills::SYSTEM}), json!({"role": "user", "content": "find trance"})];
        let out = rt.block_on(agent(&base, "qwen3:4b", msgs, true, &library(), &memory, &on)).unwrap();
        let requests = server.join().unwrap();

        // The model got the tools, no thinking, CPU only; then the tool's answer.
        assert_eq!(requests[0]["think"], false);
        assert_eq!(requests[0]["options"]["num_gpu"], 0);
        assert!(requests[0]["tools"].as_array().unwrap().len() >= 8);
        let tool_msg = requests[1]["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").unwrap();
        let text = tool_msg["content"].as_str().unwrap();
        assert!(text.contains("Trance Classics 2026") && !text.contains("SECRET") && !text.contains("https://"), "{text}");

        // The tab saw the receipts, the streamed text and a download that waits for the user.
        let evs = events.into_inner().unwrap();
        assert!(evs.iter().any(|e| matches!(e, Ev::Tool(r) if r.contains("searched your feeds"))));
        assert!(evs.iter().any(|e| matches!(e, Ev::Stats(s) if s.eval_count == 29 && s.prompt_count == 2114)), "Ollama's numbers reach the tab");
        assert!(evs.iter().any(|e| matches!(e, Ev::Action(Action::Download { title, .. }) if title == "Trance Classics 2026")));
        assert_eq!(out.last().unwrap()["content"], "Waiting for you to press Download.");
        assert_eq!(out.iter().filter(|m| m["role"] == "tool").count(), 2);
    }

    /// A Claude model: the same loop, against Anthropic's API. Its own blocks (reasoning,
    /// call ids) go back unchanged with the tool result, and are not kept after the turn.
    #[test]
    fn a_claude_model_runs_the_same_skills() {
        use claude::testing::{answer, fake};
        std::env::set_var("ANTHROPIC_API_KEY", "sk-test-agent");
        let (base, server) = fake(vec![
            (200, answer(Some("Search the feeds."), "", &[("search_feeds", json!({"query": "trance", "sort": "seeders"}))], "tool_use")),
            (200, answer(None, "Top pick: Trance Classics 2026 (300 seeders).", &[], "end_turn")),
        ]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let events = Mutex::new(Vec::new());
        let on = |e: Ev| events.lock().unwrap().push(e);
        let memory = Mutex::new(Memory::default());
        let msgs = vec![json!({"role": "system", "content": skills::SYSTEM}), json!({"role": "user", "content": "find trance"})];
        let out = rt.block_on(agent(&base, "claude-mythos-5-2", msgs, false, &library(), &memory, &on)).unwrap();
        let requests = server.join().unwrap();

        // Anthropic's shapes: the key in its header, the skill prompt as `system`, no Ollama options.
        let (head, first) = &requests[0];
        assert!(head.contains("x-api-key: sk-test-agent"), "{head}");
        assert_eq!(first["model"], "claude-mythos-5-2");
        assert_eq!(first["system"], skills::SYSTEM);
        assert!(first["tools"].as_array().unwrap().iter().all(|t| t["input_schema"]["type"] == "object") && first["tools"].as_array().unwrap().len() >= 8);
        assert!(first.get("options").is_none() && first.get("think").is_none());
        // Step two: its reasoning and call come back as sent, and the result answers that call.
        let second = requests[1].1["messages"].as_array().unwrap();
        assert_eq!(second[1]["content"][0], json!({"type": "thinking", "thinking": "Search the feeds.", "signature": "sig-abc"}));
        assert_eq!(second[1]["content"][1]["id"], "toolu_0");
        let result = &second[2]["content"][0];
        assert_eq!(result["tool_use_id"], "toolu_0");
        let text = result["content"].as_str().unwrap();
        assert!(text.contains("Trance Classics 2026") && !text.contains("SECRET") && !text.contains("https://"), "{text}");

        let evs = events.into_inner().unwrap();
        assert!(evs.iter().any(|e| matches!(e, Ev::Tool(r) if r.contains("searched your feeds"))));
        assert!(evs.iter().any(|e| matches!(e, Ev::Stats(s) if s.eval_count == 41)));
        assert_eq!(out.last().unwrap()["content"], "Top pick: Trance Classics 2026 (300 seeders).");
        assert!(out.iter().all(|m| m.get("claude").is_none()), "its blocks are not kept for the next message");
        assert_eq!(out.iter().filter(|m| m["role"] == "tool").count(), 1);
    }

    /// 2026-10-15: "workout mix do it now and play" — the model scanned, then wrote "Playlist
    /// saved … Now playing" without calling make_playlist, and nothing played. Now it is
    /// sent back, makes the playlist, and the player gets the files.
    #[test]
    fn a_claim_without_the_tool_is_sent_back_and_then_done() {
        let dir = std::env::temp_dir().join(format!("zt-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("01 - Distant Space.flac"), dir.join("02 - Undeniable.flac"));
        std::fs::write(&a, b"fLaC").unwrap();
        std::fs::write(&b, b"fLaC").unwrap();
        let (pa, pb) = (a.to_string_lossy().into_owned(), b.to_string_lossy().into_owned());
        let (base, server) = fake_ollama(vec![
            vec![json!({"message": {"content": "", "tool_calls": [{"function": {"name": "scan_folder", "arguments": {}}}]}, "done": true})],
            vec![json!({"message": {"content": "Here's your Workout Mix. ✅ Playlist saved as Workout Mix.m3u8. Now playing: Distant Space!"}, "done": true})],
            vec![json!({"message": {"content": "", "tool_calls": [{"function": {"name": "make_playlist",
                "arguments": {"name": "Workout Mix", "files": [pa, pb], "play": true}}}]}, "done": true})],
            vec![json!({"message": {"content": "Done — Workout Mix is playing."}, "done": true})],
        ]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let events = Mutex::new(Vec::new());
        let on = |e: Ev| events.lock().unwrap().push(e);
        let memory = Mutex::new(Memory::default());
        let lib = Library { folder: dir.clone(), ..Default::default() };
        let msgs = vec![json!({"role": "system", "content": skills::SYSTEM}), json!({"role": "user", "content": "workout mix do it now and play"})];
        rt.block_on(agent(&base, "qwen3:4b", msgs, true, &lib, &memory, &on)).unwrap();
        let requests = server.join().unwrap();

        assert_eq!(requests.len(), 4, "scan, false claim, the tool after the nudge, the answer");
        let nudge = requests[2]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
        assert!(nudge.starts_with("[ZenTorrent] Nothing happened") && nudge.contains("make_playlist"), "{nudge}");
        let evs = events.into_inner().unwrap();
        assert!(evs.iter().any(|e| matches!(e, Ev::Tool(t) if t.contains("without doing it"))), "the user sees it was sent back");
        assert!(
            evs.iter().any(|e| matches!(e, Ev::Action(Action::PlayFiles { name, files }) if name == "Workout Mix" && files.len() == 2)),
            "the player gets the playlist"
        );
        assert!(dir.join("Playlists/Workout Mix.m3u8").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in DuckDuckGo: answers `n` POSTs with `page`, and hands back what was asked.
    fn fake_duckduckgo(page: String, n: usize) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/html/", l.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for _ in 0..n {
                let (mut s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if h == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                asked.push(String::from_utf8(body).unwrap());
                write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=UTF-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len()).unwrap();
            }
            asked
        });
        (url, h)
    }

    /// 2026-12-19, Viktor: "can you search duckduckgo for me for latest eminem album?" — qwen3
    /// answered it could not search the internet. Now: told once that it can, it calls
    /// search_web, the search goes out, and the results come back to it.
    #[test]
    fn i_cant_search_is_sent_back_and_the_search_runs() {
        use super::web::tests::{page, result};
        let html = page(&[
            &result("", "https://en.wikipedia.org/wiki/Example_Album", "Example Album - Wikipedia",
                "Example Album is the twelfth studio <b>album</b> by the artist, released on July 12, 2024."),
            &result("", "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567", "a magnet", ""),
        ]);
        let (ddg, ddg_server) = fake_duckduckgo(html, 1);
        *super::web::TEST_ENDPOINT.lock().unwrap() = Some(ddg);
        let (base, server) = fake_ollama(vec![
            vec![json!({"message": {"content": "I can't search the internet or services like DuckDuckGo. I only work with your local media."}, "done": true})],
            vec![json!({"message": {"content": "", "tool_calls": [{"function": {"name": "search_web", "arguments": {"query": "Example latest album"}}}]}, "done": true})],
            vec![json!({"message": {"content": "The latest is Example Album (July 2024), says en.wikipedia.org."}, "done": true})],
        ]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let events = Mutex::new(Vec::new());
        let on = |e: Ev| events.lock().unwrap().push(e);
        let memory = Mutex::new(Memory::default());
        let lib = Library { web: Some(reqwest::Client::new()), ..library() };
        let msgs = vec![json!({"role": "system", "content": skills::system(&lib, false)}), json!({"role": "user", "content": "can you search duckduckgo for me for latest eminem album?"})];
        rt.block_on(agent(&base, "qwen3:4b", msgs, true, &lib, &memory, &on)).unwrap();
        *super::web::TEST_ENDPOINT.lock().unwrap() = None;
        let requests = server.join().unwrap();
        let asked = ddg_server.join().unwrap();

        assert_eq!(requests.len(), 3, "the refusal, the search after the reminder, the answer");
        let offered: Vec<&str> = requests[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["function"]["name"].as_str()).collect();
        assert!(offered.contains(&"search_web"), "{offered:?}");
        let prompt = requests[0]["messages"][0]["content"].as_str().unwrap();
        assert!(prompt.contains("search_web") && prompt.contains("only DuckDuckGo"), "the prompt explains it, DuckDuckGo only");
        let nudge = requests[1]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
        assert!(nudge.contains("You CAN search the web"), "{nudge}");
        assert_eq!(asked, vec!["q=Example+latest+album".to_string()], "only the search words go out");
        let tool_msg = requests[2]["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(tool_msg["role"], "tool");
        let content = tool_msg["content"].as_str().unwrap();
        assert!(content.contains("Example Album - Wikipedia") && content.contains("en.wikipedia.org"), "{content}");
        assert!(!content.contains("magnet:"), "a magnet never reaches the model: {content}");
        let evs = events.into_inner().unwrap();
        assert!(evs.iter().any(|e| matches!(e, Ev::Tool(t) if t == "searched DuckDuckGo for “Example latest album” — 1 result")), "the user sees the search");
    }

    /// Web search off (the switch, a VPN that is wanted but down, MCP): the tool is not
    /// offered, the prompt does not mention it, and "I can't search" is left alone.
    #[test]
    fn without_a_web_client_there_is_no_web_search() {
        let (base, server) = fake_ollama(vec![vec![json!({"message": {"content": "I can't search the internet."}, "done": true})]]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let memory = Mutex::new(Memory::default());
        let lib = library();
        let msgs = vec![json!({"role": "system", "content": skills::system(&lib, false)}), json!({"role": "user", "content": "search the web for X"})];
        rt.block_on(agent(&base, "qwen3:4b", msgs, true, &lib, &memory, &|_| {})).unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1, "no reminder without the tool");
        assert!(!requests[0]["tools"].to_string().contains("search_web"));
        let prompt = requests[0]["messages"][0]["content"].as_str().unwrap();
        assert!(!prompt.contains("search_web") && prompt.contains("nothing leaves it."), "{prompt}");
        assert!(crate::mcp::tools().iter().all(|t| t["name"] != "search_web"), "MCP never offers it");
    }

    /// 2026-10-15: "mix playlist from torrents and start play" — three torrent_files listings,
    /// then make_playlist with the full paths, cut off ("unexpected end of JSON input").
    /// Now the listing gives ids, a cut-off call is sent back once, and ids make the playlist.
    #[test]
    fn a_cut_off_tool_call_is_retried_and_ids_make_the_playlist() {
        let dir = std::env::temp_dir().join(format!("zt-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let album = dir.join("ASOT 1298");
        std::fs::create_dir_all(&album).unwrap();
        for f in ["01-intro.flac", "02-trance.flac", "album.nfo"] {
            std::fs::write(album.join(f), b"x").unwrap();
        }
        let torrent = skills::Torrent {
            hash: "h".into(),
            name: "Armin van Buuren - A State of Trance 1298".into(),
            state: "seeding".into(),
            progress: 1.0,
            files: vec![("01-intro.flac".into(), 1 << 20), ("02-trance.flac".into(), 1 << 20), ("album.nfo".into(), 100)],
            root: album.clone(),
            ..Default::default()
        };
        let (base, server) = fake_ollama(vec![
            vec![json!({"message": {"content": "", "tool_calls": [{"function": {"name": "torrent_files", "arguments": {"torrent": "State of Trance"}}}]}, "done": true})],
            // What Ollama says when the model's arguments were cut off.
            vec![json!({"error": "llama-server returned invalid tool call arguments for \"make_playlist\": unexpected end of JSON input"})],
            vec![json!({"message": {"content": "", "tool_calls": [{"function": {"name": "make_playlist",
                "arguments": {"name": "Trance Mix", "files": [1, "2"], "play": true}}}]}, "done": true})],
            vec![json!({"message": {"content": "Trance Mix is playing."}, "done": true})],
        ]);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let events = Mutex::new(Vec::new());
        let on = |e: Ev| events.lock().unwrap().push(e);
        let memory = Mutex::new(Memory::default());
        let lib = Library { folder: dir.clone(), torrents: vec![torrent], ..Default::default() };
        let msgs = vec![json!({"role": "system", "content": skills::SYSTEM}), json!({"role": "user", "content": "mix playlist from torrents and start play"})];
        let r = rt.block_on(agent(&base, "qwen3:4b", msgs, true, &lib, &memory, &on));
        let requests = server.join().unwrap();
        assert!(r.is_ok(), "{r:?}");

        // The listing: names and ids, no full paths, the .nfo only counted.
        let listing = requests[1]["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
        assert!(listing.contains("\"id\":1") && listing.contains("\"id\":2") && listing.contains("\"other_files\":1"), "{listing}");
        assert!(!listing.contains(&album.join("01-intro.flac").to_string_lossy().to_string()), "no full paths per file: {listing}");
        let retry = requests[2]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
        assert!(retry.contains("cut off") && retry.contains("ids"), "{retry}");
        let evs = events.into_inner().unwrap();
        assert!(evs.iter().any(|e| matches!(e, Ev::Action(Action::PlayFiles { files, .. }) if files == &[album.join("01-intro.flac"), album.join("02-trance.flac")])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claims_need_their_tool() {
        let said = "✅ Playlist saved as Workout Mix.m3u8 in your Downloads/Playlists/ folder. Now playing: \"Distant Space\"";
        let note = skills::unbacked_claim(said, &["scan_folder".into()]).unwrap();
        assert!(note.contains("play (or make_playlist with play=true)") && note.contains("make_playlist"));
        assert_eq!(skills::unbacked_claim(said, &["make_playlist".into()]), None, "it did make (and play) it");
        assert_eq!(skills::unbacked_claim("Would you like me to make a playlist and play it?", &[]), None, "an offer is not a claim");
        assert!(skills::unbacked_claim("Jeg har lavet listen, den spiller nu.", &[]).is_some(), "Danish too");
        assert!(skills::unbacked_claim("I've moved the albums into Trance.", &["scan_folder".into()]).is_some());
    }

    #[test]
    fn the_summary_says_how_it_went() {
        let s = ollama::Stats { eval_count: 29, eval_ns: 1_000_000_000, prompt_count: 2114, prompt_ns: 2_000_000_000, load_ns: 1_500_000_000, total_ns: 0 };
        let t = summary("qwen3:4b-instruct", &s, 4.3, Some((3_760_000_000, 3_760_000_000)));
        assert_eq!(t, "qwen3:4b-instruct · 29 tokens · 29.0 tok/s · read 2114 tokens in 2.0 s · model loaded in 1.5 s · 4.3 s in all · model 3.5 GB, all on the GPU");
        assert!(placement(5_030_000_000, 3_880_000_000).contains("77 % on the GPU"));
        assert!(placement(3_000_000_000, 0).ends_with("on the CPU"));
    }
}
