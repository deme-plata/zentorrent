//! The Spectral Engine: ZenTorrent's music visualizer, and the live picture behind the
//! equalizer. (The name and five of its ideas — particles, bass pulses, a 3D swarm, colour
//! themes and full screen — came from ChatGPT "Astra" on 2026-12-17.)
//!
//! The playing track is analysed on its own thread: decoded with symphonia and cut into 64
//! frequency bands 60 times a second with an FFT (rustfft), plus the level of the left and
//! of the right channel. The screens read that at the playing position, between two
//! frames, on a clock that runs smoothly between mpv's position reports.
//! A track still streaming (its file not complete yet) has no analysis: the screens idle.

use std::f32::consts::{PI, TAU};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui::{self, Color32, Pos2, Rect, Stroke};
use rustfft::{num_complex::Complex, Fft, FftPlanner};

use super::audio::{BANDS as EQ_HZ, EQ_RANGE};
use crate::skin::pal;

pub const BANDS: usize = 64;
/// Analysis frames per second of audio.
const FPS: f64 = 60.0;
/// FFT size: at 44.1 kHz, 93 ms of sound and 10.8 Hz per bin.
const WINDOW: usize = 4096;
/// The bands span 20 Hz – 20 kHz, spaced evenly on a log scale: the equalizer's own axis.
pub const LOW_HZ: f32 = 20.0;
pub const HIGH_HZ: f32 = 20_000.0;
/// The loudness range shown, bottom to top.
const RANGE_DB: f32 = 60.0;
/// Bands below 150 Hz are "the bass", up to 2.5 kHz "the mids", the rest "the highs".
const BASS_END: usize = 19;
const MID_END: usize = 45;

/// Where band `b` starts (b may be fractional: `b + 0.5` is its middle).
fn band_hz(b: f32) -> f32 {
    LOW_HZ * (HIGH_HZ / LOW_HZ).powf(b / BANDS as f32)
}

// ── analysis ────────────────────────────────────────────────────────────────

/// One sixtieth of a second of the track: its bands and channel levels, 0–255.
#[derive(Clone, Copy)]
struct Frame {
    bands: [u8; BANDS],
    left: u8,
    right: u8,
}

/// Filled while the analysis thread decodes; `rate` is 0 until the file has been opened.
#[derive(Default)]
struct Track {
    frames: Vec<Frame>,
    rate: f32,
}

struct Analysis {
    path: PathBuf,
    track: Arc<Mutex<Track>>,
}

/// Decode `path` and append its frames to `out` as they are computed.
fn analyse(path: &Path, out: &Mutex<Track>) -> Result<(), String> {
    use symphonia::core::{
        audio::SampleBuffer, codecs::DecoderOptions, errors::Error, formats::FormatOptions, io::MediaSourceStream,
        meta::MetadataOptions, probe::Hint,
    };
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| e.to_string())?;
    let mut format = probed.format;
    let track = format.default_track().ok_or("no audio track")?;
    let id = track.id;
    let rate = track.codec_params.sample_rate.ok_or("no sample rate")? as f32;
    let mut dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|e| e.to_string())?;
    out.lock().unwrap().rate = rate;
    let mut an = Analyser::new(rate);
    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != id {
            continue;
        }
        let decoded = match dec.decode(&packet) {
            Ok(d) => d,
            Err(Error::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buf.copy_interleaved_ref(decoded);
        let frames = an.push(buf.samples(), spec.channels.count());
        if !frames.is_empty() {
            out.lock().unwrap().frames.extend(frames);
        }
    }
    Ok(())
}

/// How a band reads the FFT: the mean of its bins, or (a band narrower than a bin, which
/// is every band below about 200 Hz) the value between the two bins around its middle.
#[derive(Clone, Copy)]
enum Bin {
    Mean(usize, usize),
    Between(usize, f32),
}

/// Samples in, one frame out every `rate / FPS` samples.
struct Analyser {
    hop: f64,
    /// Sample index where the next frame starts, and the index of `mono[0]`.
    next: f64,
    pos: usize,
    mono: Vec<f32>,
    left: Vec<f32>,
    right: Vec<f32>,
    fft: Arc<dyn Fft<f32>>,
    hann: Vec<f32>,
    work: Vec<Complex<f32>>,
    plan: [Bin; BANDS],
    /// +3 dB per octave from 1 kHz (music has less energy up high), at most ±12 dB.
    tilt: [f32; BANDS],
    /// What a full-scale tone reads (dB), so levels are relative to full scale.
    full_scale_db: f32,
    /// Loudest band level so far (dB below full scale): the top of the range shown.
    max_db: f32,
}

impl Analyser {
    fn new(rate: f32) -> Self {
        let top = (WINDOW / 2 - 2) as f32;
        let bin = |hz: f32| (hz * WINDOW as f32 / rate).min(top);
        let mut plan = [Bin::Between(1, 0.0); BANDS];
        let mut tilt = [0.0; BANDS];
        for b in 0..BANDS {
            let (lo, hi) = (bin(band_hz(b as f32)), bin(band_hz(b as f32 + 1.0)));
            plan[b] = if hi - lo >= 1.5 {
                let a = (lo.round() as usize).max(1);
                Bin::Mean(a, (hi.round() as usize).max(a + 1))
            } else {
                let mid = ((lo + hi) / 2.0).max(1.0);
                Bin::Between(mid as usize, mid.fract())
            };
            tilt[b] = (3.0 * (band_hz(b as f32 + 0.5) / 1000.0).log2()).clamp(-12.0, 12.0);
        }
        let hann = (0..WINDOW).map(|i| 0.5 - 0.5 * (TAU * i as f32 / WINDOW as f32).cos()).collect();
        Analyser {
            hop: rate as f64 / FPS,
            next: 0.0,
            pos: 0,
            mono: Vec::new(),
            left: Vec::new(),
            right: Vec::new(),
            fft: FftPlanner::new().plan_fft_forward(WINDOW),
            hann,
            work: vec![Complex::new(0.0, 0.0); WINDOW],
            plan,
            tilt,
            full_scale_db: 20.0 * (WINDOW as f32 / 4.0).log10(),
            max_db: -30.0,
        }
    }

    fn push(&mut self, interleaved: &[f32], channels: usize) -> Vec<Frame> {
        let ch = channels.max(1);
        for f in interleaved.chunks_exact(ch) {
            self.mono.push(f.iter().sum::<f32>() / ch as f32);
            self.left.push(f[0]);
            self.right.push(f[if ch > 1 { 1 } else { 0 }]);
        }
        let mut out = Vec::new();
        while self.next as usize + WINDOW <= self.pos + self.mono.len() {
            out.push(self.frame(self.next as usize - self.pos));
            self.next += self.hop;
            let drop = (self.next as usize).saturating_sub(self.pos).min(self.mono.len());
            self.mono.drain(..drop);
            self.left.drain(..drop);
            self.right.drain(..drop);
            self.pos += drop;
        }
        out
    }

    fn frame(&mut self, start: usize) -> Frame {
        for (i, c) in self.work.iter_mut().enumerate() {
            *c = Complex::new(self.mono[start + i] * self.hann[i], 0.0);
        }
        self.fft.process(&mut self.work);
        let mut bands = [0u8; BANDS];
        for (b, o) in bands.iter_mut().enumerate() {
            let power = match self.plan[b] {
                Bin::Mean(a, z) => self.work[a..z].iter().map(|c| c.norm_sqr()).sum::<f32>() / (z - a) as f32,
                Bin::Between(k, f) => self.work[k].norm_sqr() * (1.0 - f) + self.work[k + 1].norm_sqr() * f,
            };
            let db = 10.0 * (power + 1e-12).log10() - self.full_scale_db + self.tilt[b];
            self.max_db = self.max_db.max(db);
            *o = (((db - (self.max_db - RANGE_DB)) / RANGE_DB).clamp(0.0, 1.0) * 255.0) as u8;
        }
        // Channel levels from the middle quarter of the window: quick enough for a meter.
        let mid = start + WINDOW * 3 / 8..start + WINDOW * 5 / 8;
        let level = |s: &[f32]| {
            let rms = (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt();
            (((20.0 * (rms + 1e-9).log10() + RANGE_DB) / RANGE_DB).clamp(0.0, 1.0) * 255.0) as u8
        };
        Frame { bands, left: level(&self.left[mid.clone()]), right: level(&self.right[mid]) }
    }
}

// ── what the screens draw ───────────────────────────────────────────────────

/// The music right now, as the screens draw it. Everything is 0–1.
#[derive(Clone, Copy)]
pub struct Levels {
    /// The bands, smoothed (fast up, slower down).
    pub bands: [f32; BANDS],
    /// The cap over each band: stays a moment at the top, then falls.
    pub peaks: [f32; BANDS],
    /// Left and right channel level (1 = full scale, 0 = 60 dB below), and their caps.
    pub vu: [f32; 2],
    pub vu_peak: [f32; 2],
    pub bass: f32,
    pub mid: f32,
    pub high: f32,
    /// 1 at a bass hit, falling back to 0 in a fraction of a second.
    pub beat: f32,
    /// The track's sample rate (44,100 until known): the equalizer curve needs it.
    pub rate: f32,
}

impl Default for Levels {
    fn default() -> Self {
        Levels { bands: [0.0; BANDS], peaks: [0.0; BANDS], vu: [0.0; 2], vu_peak: [0.0; 2], bass: 0.0, mid: 0.0, high: 0.0, beat: 0.0, rate: 44_100.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Spectrum,
    Rings,
    Swarm,
    /// The whole track as a coloured wave, the way a DJ deck draws it (Viktor, 2026-12-19:
    /// "the coloured waveform like on the CDJ").
    Waveform,
}

impl Mode {
    const ALL: [Mode; 4] = [Mode::Spectrum, Mode::Rings, Mode::Swarm, Mode::Waveform];
    fn name(self) -> &'static str {
        match self {
            Mode::Spectrum => "Spectrum",
            Mode::Rings => "Rings",
            Mode::Swarm => "Swarm",
            Mode::Waveform => "Waveform",
        }
    }
    fn id(self) -> &'static str {
        match self {
            Mode::Spectrum => "spectrum",
            Mode::Rings => "rings",
            Mode::Swarm => "swarm",
            Mode::Waveform => "waveform",
        }
    }
}

/// A colour theme: three colours, quiet → middle → loud.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    Quillon,
    Aurora,
    Ember,
    Ice,
    Gold,
    Classic,
}

impl Theme {
    pub const ALL: [Theme; 6] = [Theme::Quillon, Theme::Aurora, Theme::Ember, Theme::Ice, Theme::Gold, Theme::Classic];
    pub fn name(self) -> &'static str {
        match self {
            Theme::Quillon => "Quillon",
            Theme::Aurora => "Aurora",
            Theme::Ember => "Ember",
            Theme::Ice => "Ice",
            Theme::Gold => "Gold",
            Theme::Classic => "Classic",
        }
    }
    fn id(self) -> &'static str {
        match self {
            Theme::Quillon => "quillon",
            Theme::Aurora => "aurora",
            Theme::Ember => "ember",
            Theme::Ice => "ice",
            Theme::Gold => "gold",
            Theme::Classic => "classic",
        }
    }
    fn next(self) -> Theme {
        let i = Theme::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Theme::ALL[(i + 1) % Theme::ALL.len()]
    }
    /// Quillon is the quillon.xyz palette (sea, gold, coral); Classic is the swarm's first
    /// look (seeders green, leechers blue, private trackers purple).
    fn stops(self) -> [Color32; 3] {
        let c = Color32::from_rgb;
        match self {
            Theme::Quillon => [pal::SEA, pal::GOLD2, pal::CORAL],
            Theme::Aurora => [c(64, 214, 150), c(84, 168, 255), c(192, 124, 255)],
            Theme::Ember => [c(206, 72, 44), c(255, 152, 54), c(255, 232, 156)],
            Theme::Ice => [c(62, 112, 222), c(112, 202, 255), c(236, 248, 255)],
            Theme::Gold => [pal::GOLD3, pal::GOLD2, pal::GOLD1],
            Theme::Classic => [c(60, 170, 90), c(70, 130, 220), c(170, 120, 230)],
        }
    }
    /// The waveform's colours for the lows, the mids and the highs. Quillon (the default)
    /// wears a DJ deck's: deep blue bass, amber mids, white highs. The other themes use
    /// their own three colours, quiet to loud.
    fn wave_colours(self) -> [Color32; 3] {
        match self {
            Theme::Quillon => [Color32::from_rgb(40, 104, 255), Color32::from_rgb(255, 160, 44), Color32::from_rgb(236, 241, 255)],
            t => t.stops(),
        }
    }

    /// The colour of loudness `t` (0 quiet – 1 loud).
    pub fn heat(self, t: f32) -> Color32 {
        let [a, b, c] = self.stops();
        let t = t.clamp(0.0, 1.0);
        if t < 0.5 { a.lerp_to_gamma(b, t * 2.0) } else { b.lerp_to_gamma(c, t * 2.0 - 1.0) }
    }
}

/// The playing position, running smoothly between mpv's reports of it.
struct Clock {
    t: f64,
    at: Instant,
    seen: f64,
    seen_at: Instant,
}

/// A spark thrown off a peak or a bass hit. `x` runs 0–1 across the bands, `y` is a height
/// in levels (0 the floor, 1 the top); each view places it its own way.
#[derive(Clone, Copy)]
struct Spark {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    age: f32,
    life: f32,
    heat: f32,
}

/// What the player screen keeps between frames.
pub struct Vis {
    analysis: Option<Analysis>,
    clock: Option<Clock>,
    last: Option<Instant>,
    lv: Levels,
    /// Per band: seconds its cap still hangs, and how fast it is falling.
    hold: [f32; BANDS],
    fall: [f32; BANDS],
    vu_hold: [f32; 2],
    vu_fall: [f32; 2],
    /// The bass over the last third of a second and over the last few frames, and time
    /// since the last hit.
    bass_avg: f32,
    bass_fast: f32,
    since_beat: f32,
    sparks: Vec<Spark>,
    /// Age in seconds of each bass pulse still spreading.
    pulses: Vec<f32>,
    /// How far the swarm has turned (added up frame by frame: the mids speed it up).
    spin: f32,
    seed: u32,
    /// The chosen view and colours (read from the settings at first use).
    prefs: Option<(Mode, Theme)>,
    /// The visualizer fills the whole screen.
    pub full: bool,
    /// Average seconds between pictures while 60 a second are asked for, and whether this
    /// computer turned out too slow for that.
    frame_secs: f32,
    slow: bool,
    /// The playing position the pictures are drawn at (seconds), set by `update`.
    t: f64,
    /// The waveform's whole-track strip, one entry per pixel column, made from this many
    /// analysis frames at this width (made again when either changes).
    overview: Option<(usize, usize, Vec<[f32; 3]>)>,
    /// Where a drag along that strip would jump to (0–1), while the button is held.
    scrub: Option<f32>,
}

impl Default for Vis {
    fn default() -> Self {
        Vis {
            analysis: None,
            clock: None,
            last: None,
            lv: Levels::default(),
            hold: [0.0; BANDS],
            fall: [0.0; BANDS],
            vu_hold: [0.0; 2],
            vu_fall: [0.0; 2],
            bass_avg: 0.0,
            bass_fast: 0.0,
            since_beat: 1.0,
            sparks: Vec::new(),
            pulses: Vec::new(),
            spin: 0.0,
            seed: 0x9E37_79B9,
            prefs: None,
            full: false,
            frame_secs: 0.016,
            slow: false,
            t: 0.0,
            overview: None,
            scrub: None,
        }
    }
}

fn mean(b: &[f32]) -> f32 {
    b.iter().sum::<f32>() / b.len().max(1) as f32
}

impl Vis {
    /// Move everything on to now and return the levels to draw: `time` seconds into the
    /// file at `path` (None: nothing to analyse), playing at `speed`, in a window that has
    /// the keyboard or not. A file not seen before starts its analysis.
    pub fn update(&mut self, path: Option<&Path>, time: f64, playing: bool, speed: f64, focused: bool) -> Levels {
        let now = Instant::now();
        let dt = self.last.replace(now).map(|t| now.duration_since(t).as_secs_f32()).unwrap_or(0.0).min(0.1);
        self.keep_up(dt, focused);
        let t = self.position(time, playing, speed, now);
        self.t = t;
        let target = match path {
            Some(p) => {
                if self.analysis.as_ref().is_none_or(|a| a.path != p) {
                    self.overview = None;
                    self.scrub = None;
                    let track = Arc::new(Mutex::new(Track::default()));
                    let (out, file) = (track.clone(), p.to_path_buf());
                    let _ = std::thread::Builder::new().name("zt-vis".into()).spawn(move || {
                        let _ = analyse(&file, &out);
                    });
                    self.analysis = Some(Analysis { path: p.to_path_buf(), track });
                }
                sample(&self.analysis.as_ref().unwrap().track.lock().unwrap(), t)
            }
            None => {
                self.analysis = None;
                None
            }
        };
        let live = target.is_some() && playing;
        let (tb, tl, tr, rate) = target.filter(|_| playing).unwrap_or(([0.0; BANDS], 0.0, 0.0, self.lv.rate));
        self.lv.rate = rate;
        self.step(&tb, [tl, tr], live, dt);
        self.lv
    }

    /// 60 pictures a second in the window being used, 30 behind another one; and 30 from
    /// then on when a computer has not kept up with 60 for a second or two.
    fn keep_up(&mut self, dt: f32, focused: bool) {
        if !focused || self.slow {
            self.frame_secs = 0.016;
            return;
        }
        let dt = dt.min(0.04); // one long hiccup is not a slow computer
        self.frame_secs += (dt - self.frame_secs) * (dt / 2.0).min(1.0);
        self.slow = self.frame_secs > 0.024;
    }

    /// How long until the next picture.
    pub fn pace(&self, focused: bool) -> std::time::Duration {
        std::time::Duration::from_millis(if focused && !self.slow { 16 } else { 33 })
    }

    /// The position to read the analysis at. mpv reports the position in steps; between
    /// two reports the clock runs on by itself, and each report pulls it a fifth of the
    /// way to where mpv says (a jump of more than a quarter second is a seek: go there).
    fn position(&mut self, time: f64, playing: bool, speed: f64, now: Instant) -> f64 {
        let Some(c) = self.clock.as_mut().filter(|_| playing) else {
            self.clock = Some(Clock { t: time, at: now, seen: time, seen_at: now });
            return time;
        };
        let mut t = c.t + now.duration_since(c.at).as_secs_f64() * speed;
        if time != c.seen {
            let off = time - t;
            t = if off.abs() > 0.25 { time } else { t + off * 0.2 };
            c.seen = time;
            c.seen_at = now;
        } else if now.duration_since(c.seen_at).as_secs_f64() > 0.6 {
            // Nothing new from mpv for a while (buffering, the end): do not run ahead.
            t = time;
        }
        c.t = t;
        c.at = now;
        t
    }

    /// One step of `dt` seconds towards the target levels: smoothing, caps, the beat,
    /// sparks and pulses. Independent of how often it is called.
    fn step(&mut self, tb: &[f32; BANDS], tv: [f32; 2], live: bool, dt: f32) {
        let up = 1.0 - (-dt / 0.016).exp();
        let down = 1.0 - (-dt / 0.13).exp();
        for b in 0..BANDS {
            // A band jumping over its cap throws a spark now and then.
            if live && tb[b] > self.lv.peaks[b] + 0.04 && tb[b] > 0.45 && self.rnd() < 0.45 {
                let (vx, vy, life) = ((self.rnd() - 0.5) * 0.05, 0.22 + self.rnd() * 0.40, 0.45 + self.rnd() * 0.6);
                self.spark(Spark { x: (b as f32 + 0.5) / BANDS as f32, y: tb[b], vx, vy, age: 0.0, life, heat: tb[b] });
            }
            let l = &mut self.lv.bands[b];
            *l += (tb[b] - *l) * if tb[b] > *l { up } else { down };
            let l = *l;
            cap(&mut self.lv.peaks[b], &mut self.hold[b], &mut self.fall[b], l, dt);
        }
        for s in 0..2 {
            let l = &mut self.lv.vu[s];
            *l += (tv[s] - *l) * if tv[s] > *l { up } else { 1.0 - (-dt / 0.25).exp() };
            let l = *l;
            cap(&mut self.lv.vu_peak[s], &mut self.vu_hold[s], &mut self.vu_fall[s], l, dt);
        }
        self.lv.bass = mean(&self.lv.bands[..BASS_END]);
        self.lv.mid = mean(&self.lv.bands[BASS_END..MID_END]);
        self.lv.high = mean(&self.lv.bands[MID_END..]);

        // A bass hit: the bass stepping clear of its own recent average while it is still
        // rising (a note that is held is one hit, not a row of them).
        let bass = mean(&tb[..BASS_END]);
        self.since_beat += dt;
        if live && bass > self.bass_avg + 0.06 && bass > self.bass_fast + 0.08 && bass > 0.30 && self.since_beat > 0.16 {
            self.since_beat = 0.0;
            self.lv.beat = 1.0;
            if self.pulses.len() < 6 {
                self.pulses.push(0.0);
            }
            for _ in 0..12 {
                let (x, y, vx, vy, life) = (self.rnd(), 0.08 + self.rnd() * bass, (self.rnd() - 0.5) * 0.12, 0.30 + self.rnd() * 0.55, 0.5 + self.rnd() * 0.7);
                let heat = 0.55 + self.rnd() * 0.45;
                self.spark(Spark { x, y, vx, vy, age: 0.0, life, heat });
            }
        }
        self.bass_avg += (bass - self.bass_avg) * (1.0 - (-dt / 0.35).exp());
        self.bass_fast += (bass - self.bass_fast) * (1.0 - (-dt / 0.06).exp());
        self.lv.beat *= (-dt / 0.16).exp();

        for s in &mut self.sparks {
            s.age += dt;
            s.x += s.vx * dt;
            s.y += s.vy * dt;
            s.vy -= 0.85 * dt;
        }
        self.sparks.retain(|s| s.age < s.life && s.y > -0.02);
        for age in &mut self.pulses {
            *age += dt;
        }
        self.pulses.retain(|age| *age < PULSE_SECS);
        self.spin += dt * (1.0 + 1.4 * self.lv.mid);
    }

    fn spark(&mut self, s: Spark) {
        if self.sparks.len() < 220 {
            self.sparks.push(s);
        }
    }

    /// 0–1, xorshift: sparks need no better.
    fn rnd(&mut self) -> f32 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 17;
        self.seed ^= self.seed << 5;
        (self.seed >> 8) as f32 / 16_777_216.0
    }

    fn prefs(&mut self) -> (Mode, Theme) {
        *self.prefs.get_or_insert_with(|| {
            let v = crate::pref("visualizer").unwrap_or_default();
            let mode = Mode::ALL.into_iter().find(|m| Some(m.id()) == v["mode"].as_str()).unwrap_or(Mode::Spectrum);
            let theme = Theme::ALL.into_iter().find(|t| Some(t.id()) == v["theme"].as_str()).unwrap_or(Theme::Quillon);
            (mode, theme)
        })
    }

    /// The colours chosen for the visualizer (the equalizer's picture wears them too).
    pub fn theme(&mut self) -> Theme {
        self.prefs().1
    }

    fn choose(&mut self, mode: Mode, theme: Theme) {
        self.prefs = Some((mode, theme));
        crate::set_pref("visualizer", serde_json::json!({ "mode": mode.id(), "theme": theme.id() }));
    }

    /// Fill the whole screen, or go back into the window.
    pub fn set_full(&mut self, ctx: &egui::Context, on: bool) {
        if self.full != on {
            self.full = on;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        }
    }
}

/// A cap rests on its level, hangs 0.4 s when the level drops, then falls faster and faster.
fn cap(peak: &mut f32, hold: &mut f32, fall: &mut f32, level: f32, dt: f32) {
    if level >= *peak {
        (*peak, *hold, *fall) = (level, 0.4, 0.0);
    } else if *hold > 0.0 {
        *hold -= dt;
    } else {
        *fall += 2.6 * dt;
        *peak = (*peak - *fall * dt).max(level);
    }
}

/// The track at `t` seconds: bands, left, right (0–1) and its sample rate. The frame whose
/// window is CENTRED on `t`, blended with the next one. None: not analysed that far yet.
fn sample(track: &Track, t: f64) -> Option<([f32; BANDS], f32, f32, f32)> {
    if track.rate <= 0.0 {
        return None;
    }
    let at = ((t - WINDOW as f64 / (2.0 * track.rate as f64)) * FPS).max(0.0);
    let (i, k) = (at as usize, at.fract() as f32);
    let a = track.frames.get(i)?;
    let b = track.frames.get(i + 1).unwrap_or(a);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * k) / 255.0;
    let mut bands = [0.0; BANDS];
    for (o, (x, y)) in bands.iter_mut().zip(a.bands.iter().zip(&b.bands)) {
        *o = mix(*x, *y);
    }
    Some((bands, mix(a.left, b.left), mix(a.right, b.right), track.rate))
}

const PULSE_SECS: f32 = 0.9;
/// The views keep this much clear at the top: the buttons sit there.
const TOP: f32 = 40.0;

// ── the equalizer's curve ───────────────────────────────────────────────────

/// What the equalizer does to a sound at `hz`, in dB, at sample rate `fs`: the sum of its
/// bands, each the peaking filter that ffmpeg's `equalizer` builds from "one octave wide,
/// this many dB" (the filter mpv runs for us, see `Sound::af`). Bands left flat (under
/// 0.1 dB) are not in the chain, and not in the sum.
pub fn eq_db(gains: &[f32; 10], hz: f32, fs: f32) -> f32 {
    gains.iter().zip(EQ_HZ).filter(|(g, _)| g.abs() >= 0.1).map(|(&g, f0)| peak_db(g, f0 as f32, hz, fs)).sum()
}

fn peak_db(gain: f32, f0: f32, hz: f32, fs: f32) -> f32 {
    use std::f64::consts::{LN_2, PI, TAU};
    let (gain, f0, hz, fs) = (gain as f64, f0 as f64, hz as f64, fs as f64);
    if f0 >= fs * 0.49 {
        return 0.0; // the band is above what this file can hold
    }
    let a = 10f64.powf(gain / 40.0);
    let w0 = TAU * f0 / fs;
    let alpha = w0.sin() * (LN_2 / 2.0 * w0 / w0.sin()).sinh();
    let (b0, b1, b2) = (1.0 + alpha * a, -2.0 * w0.cos(), 1.0 - alpha * a);
    let (a0, a1, a2) = (1.0 + alpha / a, -2.0 * w0.cos(), 1.0 - alpha / a);
    let w = (TAU * hz / fs).min(PI);
    let (c1, c2) = (w.cos(), (2.0 * w).cos());
    let num = b0 * b0 + b1 * b1 + b2 * b2 + 2.0 * (b0 * b1 + b1 * b2) * c1 + 2.0 * b0 * b2 * c2;
    let den = a0 * a0 + a1 * a1 + a2 * a2 + 2.0 * (a0 * a1 + a1 * a2) * c1 + 2.0 * a0 * a2 * c2;
    (10.0 * (num / den).log10()) as f32
}

/// What a drag on the equalizer's picture did this frame.
#[derive(Default)]
pub struct EqEdit {
    /// A band moved: the picture follows at once.
    pub changed: bool,
    /// The mouse let go (or a click, or a double-click): time to change the sound.
    pub commit: bool,
}

/// The equalizer as a picture you can touch: the music as it will sound behind (and a
/// faint line where it was before the equalizer), the equalizer's own curve over it, and
/// a handle per band. Drag a handle, or drag across the bands to draw a curve;
/// double-click a band to set it flat.
pub fn eq_graph(ui: &mut egui::Ui, eq: &mut [f32; 10], lv: Option<&Levels>, theme: Theme, height: f32) -> EqEdit {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), egui::Sense::hover());
    let plot = Rect::from_min_max(rect.min + egui::vec2(34.0, 20.0), rect.max - egui::vec2(12.0, 20.0));
    let span = (HIGH_HZ / LOW_HZ).ln();
    let x_of = |hz: f32| plot.left() + plot.width() * (hz / LOW_HZ).ln() / span;
    let y_of = |db: f32| plot.center().y - db / EQ_RANGE * plot.height() / 2.0;
    let fs = lv.map_or(44_100.0, |l| l.rate);

    // The mouse: one area for the whole picture, so a drag can run across the bands.
    let mut edit = EqEdit::default();
    let resp = ui.interact(plot.expand2(egui::vec2(10.0, 8.0)), ui.id().with("zt-eq-graph"), egui::Sense::click_and_drag());
    let pointer = resp.interact_pointer_pos().or(resp.hover_pos());
    let near = pointer.map(|p| (0..10).min_by(|&a, &b| (x_of(EQ_HZ[a] as f32) - p.x).abs().total_cmp(&(x_of(EQ_HZ[b] as f32) - p.x).abs())).unwrap());
    if let (Some(p), Some(i)) = (pointer, near) {
        if resp.double_clicked() {
            edit.changed = eq[i] != 0.0;
            eq[i] = 0.0;
            edit.commit = true;
        } else if resp.dragged() || resp.clicked() {
            let db = ((plot.center().y - p.y) / (plot.height() / 2.0) * EQ_RANGE).clamp(-EQ_RANGE, EQ_RANGE);
            let db = if db.abs() < 0.4 { 0.0 } else { (db * 2.0).round() / 2.0 };
            edit.changed = eq[i] != db;
            eq[i] = db;
            edit.commit = resp.clicked();
        }
    }
    edit.commit |= resp.drag_stopped();
    let resp = resp.on_hover_cursor(egui::CursorIcon::ResizeVertical);
    let active = near.filter(|_| resp.hovered() || resp.dragged());

    let p = ui.painter_at(rect);
    p.rect_filled(rect, 8.0, pal::INK0);
    p.rect_stroke(rect, 8.0, Stroke::new(1.0, pal::LINE), egui::StrokeKind::Inside);
    let small = egui::FontId::proportional(10.0);
    for db in [-12.0f32, -6.0, 0.0, 6.0, 12.0] {
        let y = y_of(db);
        p.hline(plot.x_range(), y, Stroke::new(1.0, if db == 0.0 { pal::LINE2 } else { pal::LINE }));
        let label = if db == 0.0 { "0 dB".to_string() } else { format!("{db:+.0}") };
        p.text(egui::pos2(plot.left() - 6.0, y), egui::Align2::RIGHT_CENTER, label, small.clone(), pal::MUTE);
    }

    // The music: each band as it will sound (its level plus what the equalizer adds there).
    let shaped = eq.iter().any(|g| g.abs() >= 0.1);
    if let Some(lv) = lv {
        let w = plot.width() / BANDS as f32;
        let mut mesh = egui::Mesh::default();
        let mut before = Vec::with_capacity(BANDS);
        for b in 0..BANDS {
            let heard = (lv.bands[b] + eq_db(eq, band_hz(b as f32 + 0.5), fs) / RANGE_DB).clamp(0.0, 1.0);
            let x = plot.left() + b as f32 * w;
            bar(&mut mesh, x + 0.5, x + w - 0.5, plot.bottom(), heard, plot.height(), theme, 0.50);
            before.push(egui::pos2(x + w / 2.0, plot.bottom() - lv.bands[b] * plot.height()));
        }
        p.add(egui::Shape::mesh(mesh));
        if shaped {
            p.line(before, Stroke::new(1.0, pal::TEXT.gamma_multiply(0.28)));
        }
    }

    // The equalizer's curve, and the area between it and the flat line.
    let curve: Vec<Pos2> = (0..=160)
        .map(|k| {
            let hz = LOW_HZ * (HIGH_HZ / LOW_HZ).powf(k as f32 / 160.0);
            egui::pos2(x_of(hz), y_of(eq_db(eq, hz, fs).clamp(-EQ_RANGE - 1.5, EQ_RANGE + 1.5)))
        })
        .collect();
    if shaped {
        let (zero, tint) = (y_of(0.0), pal::CORAL.gamma_multiply(0.13));
        let mut mesh = egui::Mesh::default();
        for (k, pt) in curve.iter().enumerate() {
            mesh.colored_vertex(*pt, tint);
            mesh.colored_vertex(egui::pos2(pt.x, zero), tint);
            if k > 0 {
                let i = (k as u32 - 1) * 2;
                mesh.add_triangle(i, i + 1, i + 2);
                mesh.add_triangle(i + 1, i + 3, i + 2);
            }
        }
        p.add(egui::Shape::mesh(mesh));
    }
    p.line(curve, Stroke::new(2.0, pal::CORAL));

    // The handles, each on its own track, with its value above and its pitch below.
    for (i, hz) in EQ_HZ.into_iter().enumerate() {
        let (x, on) = (x_of(hz as f32), active == Some(i));
        p.vline(x, plot.y_range(), Stroke::new(1.0, if on { pal::LINE2 } else { pal::LINE }));
        let at = egui::pos2(x, y_of(eq[i]));
        if on {
            p.circle_filled(at, 11.0, pal::CORAL.gamma_multiply(0.18));
            p.circle_filled(at, 6.5, pal::CORAL);
            p.circle_stroke(at, 6.5, Stroke::new(1.0, pal::GOLD1));
        } else {
            p.circle_filled(at, 5.0, pal::INK3);
            p.circle_stroke(at, 5.0, Stroke::new(1.5, pal::CORAL));
        }
        let value = if eq[i] == 0.0 { "0".to_string() } else { format!("{:+.1}", eq[i]).replace(".0", "") };
        let col = if on { pal::TEXT } else if eq[i] == 0.0 { pal::MUTE } else { pal::SOFT };
        p.text(egui::pos2(x, rect.top() + 5.0), egui::Align2::CENTER_TOP, value, small.clone(), col);
        let label = if hz >= 1000 { format!("{}k", hz / 1000) } else { hz.to_string() };
        p.text(egui::pos2(x, rect.bottom() - 5.0), egui::Align2::CENTER_BOTTOM, label, small.clone(), if on { pal::TEXT } else { pal::SOFT });
    }
    edit
}

// ── the visualizer ──────────────────────────────────────────────────────────

/// The visualizer, `size` big: the chosen view, and over it (top right) the buttons that
/// switch view, colours and full screen. In full screen a double-click or Esc leaves, and
/// the buttons and the mouse pointer hide while the mouse rests.
/// The visualizer. `dur` is the track's length as the player knows it (0 = not yet).
/// Returns where to jump to (seconds), when the waveform's strip was clicked or dragged.
pub fn show(ui: &mut egui::Ui, vis: &mut Vis, size: egui::Vec2, title: &str, note: Option<&str>, dur: f64) -> Option<f64> {
    let (mode, theme) = vis.prefs();
    let (rect, canvas) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    let p = ui.painter_at(rect);
    let t = ui.input(|i| i.time) as f32;
    let mut strip = None;
    match mode {
        Mode::Spectrum => spectrum_view(&p, rect, vis, theme),
        Mode::Rings => rings_view(&p, rect, vis, theme, t),
        Mode::Swarm => swarm_view(&p, rect, vis, theme, t),
        Mode::Waveform => strip = waveform_view(&p, rect, vis, theme, dur),
    }
    // The waveform's strip: click to jump, or drag along it and let go.
    let mut jump = None;
    let mut on_strip = false;
    if let Some((over, total)) = strip {
        let frac = |q: Pos2| ((q.x - over.left()) / over.width()).clamp(0.0, 1.0);
        let pressed_on = ui.input(|i| i.pointer.press_origin()).is_some_and(|q| over.expand(6.0).contains(q));
        if let Some(h) = canvas.hover_pos().filter(|q| over.expand(6.0).contains(*q)) {
            on_strip = true;
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            let at = vis.scrub.unwrap_or(frac(h)) as f64 * total;
            p.text(egui::pos2(h.x, over.top() - 3.0), egui::Align2::CENTER_BOTTOM, mmss(at), egui::FontId::monospace(11.0), pal::TEXT);
        }
        if canvas.dragged() && pressed_on {
            if let Some(q) = canvas.interact_pointer_pos() {
                vis.scrub = Some(frac(q));
            }
        }
        if canvas.drag_stopped() {
            if let Some(f) = vis.scrub.take() {
                jump = Some(f as f64 * total);
            }
        }
        // On the frame a click is reported the button is already up, and egui no longer
        // knows where the press began: judge a click by where it happened.
        if canvas.clicked() {
            if let Some(q) = canvas.interact_pointer_pos().filter(|q| over.expand(6.0).contains(*q)) {
                jump = Some(frac(q) as f64 * total);
            }
        }
    }
    if let Some(n) = note {
        p.text(rect.left_top() + egui::vec2(12.0, 10.0), egui::Align2::LEFT_TOP, n, egui::FontId::proportional(11.5), pal::MUTE);
    }
    let rested = ui.input(|i| i.pointer.time_since_last_movement()) > 2.5;
    let mut want_full = None;
    if vis.full {
        if rested {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        } else {
            p.text(rect.left_bottom() + egui::vec2(16.0, -12.0), egui::Align2::LEFT_BOTTOM, title, egui::FontId::proportional(15.0), pal::SOFT);
        }
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            want_full = Some(false);
        }
    }
    if !(vis.full && rested) && rect.width() > 300.0 {
        let strip = Rect::from_min_max(egui::pos2(rect.left() + 8.0, rect.top() + 7.0), egui::pos2(rect.right() - 8.0, rect.top() + 31.0));
        let mut pick = (mode, theme);
        ui.scope_builder(egui::UiBuilder::new().max_rect(strip).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let full = if vis.full { "Exit full screen" } else { "Full screen" };
            if chip(ui, false, full).on_hover_text("Also: double-click the picture. Esc leaves full screen.").clicked() {
                want_full = Some(!vis.full);
            }
            if chip(ui, false, &format!("Colours: {}", theme.name())).on_hover_text("The next colour theme").clicked() {
                pick.1 = theme.next();
            }
            for m in Mode::ALL.into_iter().rev() {
                if chip(ui, m == mode, m.name()).clicked() {
                    pick.0 = m;
                }
            }
        });
        if pick != (mode, theme) {
            vis.choose(pick.0, pick.1);
        }
    }
    if canvas.double_clicked() && !on_strip {
        want_full = Some(!vis.full);
    }
    if let Some(on) = want_full {
        vis.set_full(ui.ctx(), on);
    }
    jump
}

/// m:ss
fn mmss(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// A band's 0–255 reading as amplitude relative to the floor of its range: 10^(60 dB·v/20).
/// Looked up, not computed: the strip reads every band of every frame of a track.
static AMPLITUDE: std::sync::LazyLock<[f32; 256]> =
    std::sync::LazyLock::new(|| std::array::from_fn(|i| 10f32.powf(RANGE_DB / 20.0 * i as f32 / 255.0)));

/// One analysis frame as the waveform draws it: the heights (0–1) of its lows, mids and
/// highs. The height is how loud the frame is (its louder channel over -48…0 dBFS,
/// squared, so a kick stands well clear of what lies between kicks); the three colours
/// share it by the balance of the bands' amplitudes. That balance is a ratio, so it does
/// not depend on the analysis's loudness reference, which rises while a track is decoded:
/// a quiet intro still looks quiet.
fn wave(f: &Frame) -> [f32; 3] {
    let level = f.left.max(f.right) as f32 / 255.0; // 0 = -60 dBFS, 1 = 0 dBFS
    let dbfs = level * RANGE_DB - RANGE_DB;
    let a = ((dbfs + 48.0) / 48.0).clamp(0.0, 1.0);
    let amp = a * a;
    let part = |r: std::ops::Range<usize>| {
        let n = r.len() as f32;
        f.bands[r].iter().map(|&b| AMPLITUDE[b as usize]).sum::<f32>() / n
    };
    let (lo, mid, hi) = (part(0..BASS_END), part(BASS_END..MID_END), part(MID_END..BANDS));
    let top = lo.max(mid).max(hi).max(1e-6);
    [amp * (lo / top).sqrt(), amp * (mid / top).sqrt(), amp * (hi / top).sqrt()]
}

/// The tallest of each part over frames `a..b` (what a column wider than a frame shows).
fn wave_max(frames: &[Frame], a: usize, b: usize) -> Option<[f32; 3]> {
    let b = b.min(frames.len());
    if a >= b {
        return frames.get(a).map(wave);
    }
    Some(frames[a..b].iter().map(wave).fold([0.0; 3], |m, w| [m[0].max(w[0]), m[1].max(w[1]), m[2].max(w[2])]))
}

/// One column of the wave around `mid`: the three parts, tallest behind, each brightest
/// at the middle line.
fn wave_column(m: &mut egui::Mesh, x0: f32, x1: f32, mid: f32, half: f32, h: [f32; 3], colours: [Color32; 3], alpha: f32) {
    let mut order = [0, 1, 2];
    order.sort_by(|&i, &j| h[j].total_cmp(&h[i]));
    for i in order {
        let v = h[i] * half;
        if v < 0.5 {
            continue;
        }
        let c = colours[i].gamma_multiply(alpha);
        let edge = colours[i].gamma_multiply(alpha * 0.62);
        quad(m, Rect::from_min_max(egui::pos2(x0, mid - v), egui::pos2(x1, mid)), edge, c);
        quad(m, Rect::from_min_max(egui::pos2(x0, mid), egui::pos2(x1, mid + v)), c, edge);
    }
}

/// Waveform: eight seconds of the track scrolling past a fixed playhead (what has played
/// to its left, a little dimmer), and under it the whole track as one strip, played part
/// dimmed, that can be clicked or dragged to jump. Returns the strip and the length it
/// stands for, for `show` to make it clickable.
fn waveform_view(p: &egui::Painter, rect: Rect, vis: &mut Vis, theme: Theme, dur: f64) -> Option<(Rect, f64)> {
    backdrop(p, rect);
    let colours = theme.wave_colours();
    let oh = (rect.height() * 0.17).clamp(16.0, 48.0);
    let over = Rect::from_min_max(egui::pos2(rect.left() + 14.0, rect.bottom() - 10.0 - oh), egui::pos2(rect.right() - 14.0, rect.bottom() - 10.0));
    let zoom = Rect::from_min_max(egui::pos2(rect.left(), rect.top() + 38.0), egui::pos2(rect.right(), over.top() - 20.0));
    let track = vis.analysis.as_ref().map(|a| a.track.clone())?;
    let track = track.lock().unwrap();
    let rate = if track.rate > 0.0 { track.rate as f64 } else { 44_100.0 };
    // Frame i is centred half a window after i/60 s.
    let lead = WINDOW as f64 / (2.0 * rate);
    let frame_at = |secs: f64| ((secs - lead) * FPS).max(0.0) as usize;
    let analysed = track.frames.len() as f64 / FPS + lead;
    let total = dur.max(analysed).max(0.001);
    let now = vis.t.clamp(0.0, total);

    // The wave around the playhead.
    if zoom.height() > 12.0 {
        let (mid, half) = (zoom.center().y, zoom.height() / 2.0 - 2.0);
        let span = if zoom.width() < 520.0 { 6.0 } else { 8.0 };
        let px_per_s = zoom.width() as f64 / span;
        let head = zoom.center().x;
        p.line_segment([egui::pos2(zoom.left(), mid), egui::pos2(zoom.right(), mid)], Stroke::new(1.0, pal::LINE));
        let mut m = egui::Mesh::default();
        let step = 2.0;
        let mut x = zoom.left();
        while x < zoom.right() {
            let t0 = now + (x - head) as f64 / px_per_s;
            let t1 = t0 + step as f64 / px_per_s;
            if t1 > 0.0 && t0 < analysed {
                if let Some(h) = wave_max(&track.frames, frame_at(t0), frame_at(t1).max(frame_at(t0) + 1)) {
                    wave_column(&mut m, x, x + step - 0.4, mid, half, h, colours, if x < head { 0.66 } else { 1.0 });
                }
            }
            x += step;
        }
        p.add(egui::Shape::mesh(m));
        // A faint tick every second, so the scrolling reads as time.
        let first = (now - span / 2.0).ceil();
        let mut s = first;
        while s <= now + span / 2.0 {
            let tx = head + ((s - now) * px_per_s) as f32;
            p.line_segment([egui::pos2(tx, zoom.bottom() - 4.0), egui::pos2(tx, zoom.bottom())], Stroke::new(1.0, pal::LINE2));
            s += 1.0;
        }
        p.line_segment([egui::pos2(head, zoom.top()), egui::pos2(head, zoom.bottom())], Stroke::new(2.0, pal::CORAL));
        p.circle_filled(egui::pos2(head, zoom.top() + 2.0), 3.0, pal::CORAL);
    }

    // The whole track.
    p.rect_filled(over, 3.0, pal::INK2);
    let cols = over.width().max(1.0) as usize;
    let have = track.frames.len();
    if vis.overview.as_ref().is_none_or(|(n, w, _)| *n != have || *w != cols) {
        let heights = (0..cols)
            .map(|c| {
                let (t0, t1) = (c as f64 / cols as f64 * total, (c + 1) as f64 / cols as f64 * total);
                if t0 >= analysed {
                    return [0.0; 3];
                }
                wave_max(&track.frames, frame_at(t0), frame_at(t1).max(frame_at(t0) + 1)).unwrap_or([0.0; 3])
            })
            .collect();
        vis.overview = Some((have, cols, heights));
    }
    let played = over.left() + (now / total) as f32 * over.width();
    if let Some((_, _, heights)) = &vis.overview {
        let (mid, half) = (over.center().y, over.height() / 2.0 - 1.5);
        let mut m = egui::Mesh::default();
        for (c, h) in heights.iter().enumerate() {
            let x = over.left() + c as f32;
            wave_column(&mut m, x, x + 1.0, mid, half, *h, colours, if x < played { 0.42 } else { 0.95 });
        }
        p.add(egui::Shape::mesh(m));
    }
    p.line_segment([egui::pos2(played, over.top() - 2.0), egui::pos2(played, over.bottom() + 2.0)], Stroke::new(2.0, pal::CORAL));
    if let Some(f) = vis.scrub {
        let x = over.left() + f * over.width();
        p.line_segment([egui::pos2(x, over.top() - 2.0), egui::pos2(x, over.bottom() + 2.0)], Stroke::new(1.5, pal::TEXT));
    }
    let small = egui::FontId::monospace(11.0);
    p.text(egui::pos2(over.left(), over.top() - 3.0), egui::Align2::LEFT_BOTTOM, mmss(now), small.clone(), pal::SOFT);
    p.text(egui::pos2(over.right(), over.top() - 3.0), egui::Align2::RIGHT_BOTTOM, format!("-{}", mmss(total - now)), small, pal::SOFT);
    Some((over, total))
}

/// A small dark button over the picture; the chosen one wears the coral line.
fn chip(ui: &mut egui::Ui, on: bool, text: &str) -> egui::Response {
    let (fill, line, ink) = if on { (pal::INK3, pal::CORAL, pal::TEXT) } else { (pal::INK1.gamma_multiply(0.85), pal::LINE2, pal::SOFT) };
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(11.5).color(ink))
            .fill(fill)
            .stroke(Stroke::new(1.0, line))
            .corner_radius(11)
            .min_size(egui::vec2(0.0, 22.0)),
    )
}

/// A screen, not a hole: a shade lighter at the top than at the bottom.
fn backdrop(p: &egui::Painter, rect: Rect) {
    let mut m = egui::Mesh::default();
    quad(&mut m, rect, pal::INK1, pal::INK0);
    p.add(egui::Shape::mesh(m));
}

/// A rectangle whose colour runs from `top` to `bottom`.
fn quad(m: &mut egui::Mesh, r: Rect, top: Color32, bottom: Color32) {
    let i = m.vertices.len() as u32;
    m.colored_vertex(r.left_top(), top);
    m.colored_vertex(r.right_top(), top);
    m.colored_vertex(r.right_bottom(), bottom);
    m.colored_vertex(r.left_bottom(), bottom);
    m.add_triangle(i, i + 1, i + 2);
    m.add_triangle(i, i + 2, i + 3);
}

/// One bar from `base` up to level `v` of height `h`: the quiet colour at its foot, the
/// colour of its own loudness at its top.
#[allow(clippy::too_many_arguments)]
fn bar(m: &mut egui::Mesh, x0: f32, x1: f32, base: f32, v: f32, h: f32, theme: Theme, alpha: f32) {
    if v <= 0.004 {
        return;
    }
    let y = |u: f32| base - u * h;
    let (foot, half) = (theme.heat(0.0).gamma_multiply(alpha * 0.8), theme.heat(0.5).gamma_multiply(alpha));
    if v <= 0.5 {
        quad(m, Rect::from_min_max(egui::pos2(x0, y(v)), egui::pos2(x1, base)), theme.heat(v).gamma_multiply(alpha), foot);
    } else {
        quad(m, Rect::from_min_max(egui::pos2(x0, y(0.5)), egui::pos2(x1, base)), half, foot);
        quad(m, Rect::from_min_max(egui::pos2(x0, y(v)), egui::pos2(x1, y(0.5))), theme.heat(v).gamma_multiply(alpha), half);
    }
}

/// Spectrum: 64 bars (32 in a narrow window) with falling caps, their mirror image below,
/// sparks off the peaks, a floor that lights up on the bass, and left/right level meters.
fn spectrum_view(p: &egui::Painter, rect: Rect, vis: &Vis, theme: Theme) {
    backdrop(p, rect);
    let lv = &vis.lv;
    let meters = if rect.width() > 520.0 { 62.0 } else { 0.0 };
    let plot = Rect::from_min_max(rect.min + egui::vec2(14.0, TOP), rect.max - egui::vec2(14.0 + meters, 22.0));
    if plot.width() < 60.0 || plot.height() < 40.0 {
        return;
    }
    let mirror = (plot.height() * 0.20).min(72.0);
    let base = plot.bottom() - mirror;
    let h = base - plot.top();
    let small = egui::FontId::proportional(10.0);
    for k in 1..5 {
        p.hline(plot.x_range(), plot.top() + h * k as f32 * 12.0 / RANGE_DB, Stroke::new(1.0, pal::LINE));
    }
    let span = (HIGH_HZ / LOW_HZ).ln();
    for (hz, label) in [(50.0f32, "50"), (100.0, "100"), (200.0, "200"), (500.0, "500"), (1000.0, "1k"), (2000.0, "2k"), (5000.0, "5k"), (10_000.0, "10k")] {
        let x = plot.left() + plot.width() * (hz / LOW_HZ).ln() / span;
        p.vline(x, plot.top()..=base, Stroke::new(1.0, pal::LINE.gamma_multiply(0.55)));
        p.text(egui::pos2(x, rect.bottom() - 5.0), egui::Align2::CENTER_BOTTOM, label, small.clone(), pal::MUTE);
    }

    // The floor lights up on a bass hit.
    let mut mesh = egui::Mesh::default();
    if lv.beat > 0.02 {
        let glow = Rect::from_min_max(egui::pos2(plot.left(), base - h * 0.55), egui::pos2(plot.right(), base));
        quad(&mut mesh, glow, Color32::TRANSPARENT, theme.heat(1.0).gamma_multiply(0.26 * lv.beat));
    }
    let n = if plot.width() / BANDS as f32 >= 5.0 { BANDS } else { BANDS / 2 };
    let (w, per) = (plot.width() / n as f32, BANDS / n);
    let gap = (w * 0.24).clamp(1.0, 4.0);
    let mut caps = egui::Mesh::default();
    for i in 0..n {
        let of = |a: &[f32; BANDS]| a[i * per..(i + 1) * per].iter().copied().fold(0.0, f32::max);
        let (v, pk) = (of(&lv.bands), of(&lv.peaks));
        let (x0, x1) = (plot.left() + i as f32 * w + gap / 2.0, plot.left() + (i + 1) as f32 * w - gap / 2.0);
        // A faint column up to the cap, the bar, and the bar's mirror image fading out below.
        quad(&mut mesh, Rect::from_min_max(egui::pos2(x0, base - pk * h), egui::pos2(x1, base)), Color32::TRANSPARENT, theme.heat(pk).gamma_multiply(0.10));
        bar(&mut mesh, x0, x1, base, v, h, theme, 0.96);
        quad(&mut mesh, Rect::from_min_max(egui::pos2(x0, base + 2.0), egui::pos2(x1, base + 2.0 + v * mirror)), theme.heat(v * 0.7).gamma_multiply(0.24), Color32::TRANSPARENT);
        if pk > 0.01 {
            let y = base - pk * h;
            caps.add_colored_rect(Rect::from_min_max(egui::pos2(x0, y - 2.0), egui::pos2(x1, y)), pal::GOLD1.gamma_multiply(0.35 + 0.6 * pk));
        }
    }
    p.add(egui::Shape::mesh(mesh));
    // The bars as rows of lights: a dark hairline every fourth pixel.
    let mut y = base - 4.0;
    while y > plot.top() {
        p.hline(plot.x_range(), y, Stroke::new(1.0, pal::INK0.gamma_multiply(0.5)));
        y -= 4.0;
    }
    p.add(egui::Shape::mesh(caps));
    p.hline(plot.x_range(), base, Stroke::new(1.0, pal::LINE2));
    if lv.beat > 0.02 {
        p.hline(plot.x_range(), base, Stroke::new(1.0 + 1.5 * lv.beat, theme.heat(1.0).gamma_multiply(0.9 * lv.beat)));
    }
    for s in &vis.sparks {
        let (pos, a) = (egui::pos2(plot.left() + s.x * plot.width(), base - s.y * h), 1.0 - s.age / s.life);
        if plot.contains(pos) && pos.y < base {
            p.circle_filled(pos, 0.8 + 1.6 * a, theme.heat(s.heat).gamma_multiply(a));
        }
    }

    // Left and right, as two meters with their own caps and a dB scale.
    if meters > 0.0 {
        let x = plot.right() + 16.0;
        let mut mesh = egui::Mesh::default();
        for side in 0..2 {
            let (x0, x1) = (x + side as f32 * 14.0, x + side as f32 * 14.0 + 9.0);
            p.rect_filled(Rect::from_min_max(egui::pos2(x0, plot.top()), egui::pos2(x1, base)), 2.0, pal::INK0);
            bar(&mut mesh, x0, x1, base, lv.vu[side], h, theme, 0.96);
            p.text(egui::pos2((x0 + x1) / 2.0, rect.bottom() - 5.0), egui::Align2::CENTER_BOTTOM, ["L", "R"][side], small.clone(), pal::MUTE);
        }
        p.add(egui::Shape::mesh(mesh));
        let mut y = base - 4.0;
        while y > plot.top() {
            p.hline(x..=x + 23.0, y, Stroke::new(1.0, pal::INK0.gamma_multiply(0.5)));
            y -= 4.0;
        }
        for side in 0..2 {
            let (x0, y) = (x + side as f32 * 14.0, base - lv.vu_peak[side] * h);
            if lv.vu_peak[side] > 0.01 {
                p.hline(x0..=x0 + 9.0, y, Stroke::new(2.0, pal::GOLD1));
            }
        }
        for db in [0.0f32, -12.0, -24.0, -36.0, -48.0] {
            let y = base - (1.0 + db / RANGE_DB) * h;
            p.text(egui::pos2(x + 28.0, y), egui::Align2::LEFT_CENTER, format!("{db:.0}"), egui::FontId::proportional(9.0), pal::MUTE);
        }
    }
}

/// Rings: the spectrum bent into a circle, bass at the bottom, the two halves mirror
/// images. Every bass hit sends a ring outwards; the disc in the middle carries the left
/// and right levels as two arcs.
fn rings_view(p: &egui::Painter, rect: Rect, vis: &Vis, theme: Theme, t: f32) {
    backdrop(p, rect);
    let lv = &vis.lv;
    let c = rect.center() + egui::vec2(0.0, 6.0);
    let r_max = (rect.height() * 0.44).min(rect.width() * 0.47);
    if r_max < 30.0 {
        return;
    }
    // A window is usually wider than it is high: beside the circle the same spectrum runs
    // outwards as two wings, bass next to the circle, each bar mirrored about the middle.
    let wing = rect.right() - 18.0 - (c.x + r_max + 26.0);
    if wing > 90.0 {
        let n = if wing / BANDS as f32 >= 4.0 { BANDS } else { BANDS / 2 };
        let (w, per, tall) = (wing / n as f32, BANDS / n, rect.height() * 0.36);
        let mut mesh = egui::Mesh::default();
        for i in 0..n {
            let v = lv.bands[i * per..(i + 1) * per].iter().copied().fold(0.0, f32::max);
            if v < 0.01 {
                continue;
            }
            let (col, off) = (theme.heat(v), c.x + r_max + 26.0 - c.x + i as f32 * w);
            for side in [-1.0, 1.0] {
                let (x0, x1) = (c.x + side * off, c.x + side * (off + w - (w * 0.3).max(1.0)));
                let x = x0.min(x1)..=x0.max(x1);
                let up = Rect::from_x_y_ranges(x.clone(), c.y - v * tall..=c.y);
                quad(&mut mesh, up, col.gamma_multiply(0.10), col.gamma_multiply(0.62));
                quad(&mut mesh, Rect::from_x_y_ranges(x, c.y..=c.y + v * tall), col.gamma_multiply(0.62), col.gamma_multiply(0.10));
            }
        }
        p.add(egui::Shape::mesh(mesh));
    }
    let r0 = r_max * 0.36 * (1.0 + 0.07 * lv.beat);
    let len = r_max - r0;
    p.circle_stroke(c, r0 + len * 0.5, Stroke::new(1.0, pal::LINE));
    p.circle_stroke(c, r_max, Stroke::new(1.0, pal::LINE));
    for age in &vis.pulses {
        let u = age / PULSE_SECS;
        let r = r0 + (r_max * 1.35 - r0) * (1.0 - (1.0 - u) * (1.0 - u));
        p.circle_stroke(c, r, Stroke::new(0.5 + 2.5 * (1.0 - u), theme.heat(1.0).gamma_multiply(0.55 * (1.0 - u))));
    }
    for k in 1..=4 {
        p.circle_filled(c, r0 * (0.9 + 0.09 * k as f32), theme.heat(0.5).gamma_multiply(0.025 + 0.06 * lv.bass));
    }
    // Band b sits at angle `(b + ½) / BANDS` of a half turn up from the bottom, on both sides.
    let sway = 0.05 * (t * 0.35).sin();
    let dir = |u: f32, side: f32| {
        let a = PI / 2.0 + side * u * PI + sway;
        egui::vec2(a.cos(), a.sin())
    };
    let thick = (PI * r0 / BANDS as f32 * 0.74).clamp(1.5, 8.0);
    for b in 0..BANDS {
        let (v, pk, u) = (lv.bands[b], lv.peaks[b], (b as f32 + 0.5) / BANDS as f32);
        for side in [-1.0, 1.0] {
            let d = dir(u, side);
            p.line_segment([c + d * r0, c + d * (r0 + (v * len).max(1.0))], Stroke::new(thick, theme.heat(v).gamma_multiply(0.94)));
            if pk > 0.02 {
                p.circle_filled(c + d * (r0 + pk * len + 3.0), thick * 0.3 + 0.6, pal::GOLD1.gamma_multiply(0.3 + 0.6 * pk));
            }
        }
    }
    for s in &vis.sparks {
        let (a, side) = (1.0 - s.age / s.life, if s.x < 0.5 { -1.0 } else { 1.0 });
        let d = dir((s.x - 0.5).abs() * 2.0, side);
        p.circle_filled(c + d * (r0 + s.y * len * 1.1), 0.8 + 1.6 * a, theme.heat(s.heat).gamma_multiply(a));
    }
    let disc = r0 * 0.86;
    p.circle_filled(c, disc, pal::INK1);
    p.circle_stroke(c, disc, Stroke::new(1.5, theme.heat(0.5 + 0.5 * lv.beat)));
    for (side, sign) in [(0usize, -1.0f32), (1, 1.0)] {
        let arc = |upto: f32| -> Vec<Pos2> {
            (0..=24).map(|k| c + dir(0.08 + 0.84 * upto * k as f32 / 24.0, sign) * (disc * 0.74)).collect()
        };
        p.line(arc(1.0), Stroke::new(3.0, pal::LINE));
        if lv.vu[side] > 0.02 {
            p.line(arc(lv.vu[side]), Stroke::new(3.0, theme.heat(lv.vu[side])));
        }
    }
}

/// Swarm: your client in the middle, 72 peers circling it on three leaning orbits in real
/// 3D (nearer is bigger and brighter), each one a frequency band: louder flies further
/// out. The mids speed the swarm up, the highs make it sparkle, a bass hit sends a ring
/// out across the floor. The spectrum runs along the bottom.
fn swarm_view(p: &egui::Painter, rect: Rect, vis: &Vis, theme: Theme, t: f32) {
    backdrop(p, rect);
    let lv = &vis.lv;
    let c = rect.center() - egui::vec2(0.0, rect.height() * 0.02);
    let s = (rect.width() * 0.40).min(rect.height() * 0.60);
    let [seed_col, leech_col, private_col] = theme.stops();
    // Turn about the upright axis, look down on it a little, and let distance shrink it.
    let (cam_s, cam_c) = (t * 0.11).sin_cos();
    let (tilt_s, tilt_c) = 0.40f32.sin_cos();
    let project = |x: f32, y: f32, z: f32| -> (Pos2, f32, f32) {
        let (x, z) = (x * cam_c + z * cam_s, z * cam_c - x * cam_s);
        let (y, z) = (y * tilt_c - z * tilt_s, y * tilt_s + z * tilt_c);
        let k = 2.8 / (2.8 + z);
        (c + egui::vec2(x, y) * (s * k), z, k)
    };
    let orbit = |a: f32, r: f32, lean: f32| -> (Pos2, f32, f32) {
        let (x, z) = (r * a.cos(), r * a.sin());
        project(x, -z * lean.sin(), z * lean.cos())
    };
    let (core, _, _) = project(0.0, 0.0, 0.0);

    // Bass pulses: rings spreading over the floor.
    for age in &vis.pulses {
        let u = age / PULSE_SECS;
        let r = 0.15 + 1.25 * (1.0 - (1.0 - u) * (1.0 - u));
        let ring: Vec<Pos2> = (0..=48).map(|k| project(r * (k as f32 / 48.0 * TAU).cos(), 0.0, r * (k as f32 / 48.0 * TAU).sin()).0).collect();
        p.line(ring, Stroke::new(0.5 + 2.0 * (1.0 - u), private_col.gamma_multiply(0.5 * (1.0 - u))));
    }

    // Peers: (position, depth, size factor, colour, level, the three places it just was).
    let mut peers: Vec<(Pos2, f32, f32, Color32, f32, [Pos2; 3])> = (0..72)
        .map(|i| {
            let shell = i % 3;
            let lvl = lv.bands[(i * 7 + shell * 3) % BANDS];
            let speed = [0.34f32, -0.22, 0.15][shell];
            let a = i as f32 * 2.399_963 + vis.spin * speed;
            let r = (0.42 + 0.21 * shell as f32) * (1.0 + 0.30 * lvl);
            let lean = [0.14f32, 0.58, -0.42][shell];
            let (pos, z, k) = orbit(a, r, lean);
            let was = [1.0f32, 2.0, 3.0].map(|j| orbit(a - j * 0.06 * speed.signum(), r, lean).0);
            let col = if i % 7 == 0 { private_col } else if i % 2 == 0 { seed_col } else { leech_col };
            (pos, z, k, col, lvl, was)
        })
        .collect();
    peers.sort_by(|a, b| b.1.total_cmp(&a.1));
    let peer = |&(pos, z, k, col, lvl, was): &(Pos2, f32, f32, Color32, f32, [Pos2; 3])| {
        let near = (0.5 - z * 0.5).clamp(0.0, 1.0);
        p.line_segment([core, pos], Stroke::new(1.0, col.gamma_multiply(0.04 + 0.40 * lvl)));
        let size = (1.8 + 5.5 * lvl) * k;
        for (j, w) in was.iter().enumerate() {
            p.circle_filled(*w, size * (0.75 - 0.18 * j as f32), col.gamma_multiply((0.26 - 0.07 * j as f32) * (0.4 + 0.6 * near)));
        }
        if lvl > 0.45 {
            p.circle_filled(pos, size * 2.6, col.gamma_multiply(0.10 * lvl));
        }
        p.circle_filled(pos, size, col.gamma_multiply(0.35 + 0.65 * near));
    };
    for x in peers.iter().filter(|x| x.1 > 0.0) {
        peer(x);
    }
    // Your client: a glow that breathes with the bass.
    let glow = 10.0 + 24.0 * lv.bass + 6.0 * lv.beat;
    for k in (1..=5).rev() {
        p.circle_filled(core, glow * (1.0 + k as f32 * 0.5), Color32::from_rgba_unmultiplied(150, 185, 255, (8.0 + 22.0 * lv.bass) as u8));
    }
    p.circle_filled(core, glow, Color32::from_rgb(228, 238, 255));
    for x in peers.iter().filter(|x| x.1 <= 0.0) {
        peer(x);
    }
    // Highs: sparkles that come and go (positions fixed per tenth of a second).
    let tick = (t * 10.0) as u32;
    for k in 0..(lv.high * 28.0) as u32 {
        let h = (k.wrapping_mul(2_654_435_761) ^ tick.wrapping_mul(40_503)).wrapping_mul(2_246_822_519);
        let (a, r) = ((h % 6283) as f32 / 1000.0, 0.3 + (h >> 16) as f32 / 65_535.0 * 0.9);
        let (pos, _, k) = project(r * a.cos(), ((h >> 8) % 100) as f32 / 100.0 * 0.5 - 0.3, r * a.sin());
        p.circle_filled(pos, (1.0 + 1.4 * lv.high) * k, Color32::from_white_alpha((80.0 + 160.0 * lv.high) as u8));
    }
    // The spectrum along the bottom.
    let strip = Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - rect.height() * 0.15), rect.max);
    let w = strip.width() / BANDS as f32;
    let mut mesh = egui::Mesh::default();
    for (b, v) in lv.bands.iter().enumerate() {
        let x = strip.left() + b as f32 * w;
        bar(&mut mesh, x + 1.0, x + w - 1.0, strip.bottom(), *v, strip.height(), theme, 0.36);
    }
    p.add(egui::Shape::mesh(mesh));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame whose louder channel sits at `dbfs`, its bands `lo`/`mid`/`hi` (0–255).
    fn frame(dbfs: f32, lo: u8, mid: u8, hi: u8) -> Frame {
        let level = (((dbfs + RANGE_DB) / RANGE_DB).clamp(0.0, 1.0) * 255.0) as u8;
        let mut bands = [0u8; BANDS];
        for (b, o) in bands.iter_mut().enumerate() {
            *o = if b < BASS_END { lo } else if b < MID_END { mid } else { hi };
        }
        Frame { bands, left: level, right: level / 2 }
    }

    #[test]
    fn the_wave_is_loudness_shared_by_the_balance_of_the_parts() {
        // Silence draws nothing.
        assert_eq!(wave(&frame(-60.0, 200, 200, 200)), [0.0; 3]);
        // A kick: loud, mostly bass. The bass part is the tallest and as tall as the frame is loud.
        let kick = wave(&frame(-3.0, 250, 150, 90));
        assert!(kick[0] > kick[1] && kick[1] > kick[2], "{kick:?}");
        let a = (45.0f32 / 48.0).powi(2);
        assert!((kick[0] - a).abs() < 0.02, "{kick:?} vs {a}");
        // A hi-hat: the highs lead.
        let hat = wave(&frame(-12.0, 60, 120, 240));
        assert!(hat[2] > hat[1] && hat[1] > hat[0], "{hat:?}");
        // The same music 20 dB quieter is drawn smaller, in the same proportions.
        let soft = wave(&frame(-23.0, 250, 150, 90));
        assert!(soft[0] < kick[0] * 0.5);
        assert!(((soft[1] / soft[0]) - (kick[1] / kick[0])).abs() < 1e-4);
    }

    /// The analysis scales the bands against the loudest moment found SO FAR, so the
    /// same sound reads higher in a quiet intro than after the drop. The wave must not
    /// care: its colours come from ratios between the parts, its height from the
    /// channel level, which is against full scale.
    #[test]
    fn a_shifted_band_reference_does_not_change_the_wave() {
        let early = wave(&frame(-30.0, 230, 190, 150)); // read against a low reference
        let late = wave(&frame(-30.0, 190, 150, 110)); // the same sound, reference 9.4 dB higher
        for i in 0..3 {
            assert!((early[i] - late[i]).abs() < 1e-3, "{early:?} vs {late:?}");
        }
        // And a quiet intro stays visibly smaller than the drop.
        let drop = wave(&frame(-4.0, 190, 150, 110));
        assert!(early[0] < drop[0] * 0.4, "{early:?} vs {drop:?}");
    }

    #[test]
    fn a_column_wider_than_a_frame_shows_its_tallest_frame() {
        let frames = vec![frame(-40.0, 200, 100, 100), frame(-3.0, 250, 150, 90), frame(-40.0, 100, 100, 200)];
        let m = wave_max(&frames, 0, 3).unwrap();
        assert_eq!(m[0], wave(&frames[1])[0]);
        assert!(m[2] >= wave(&frames[2])[2]);
        // Past the end of what is analysed: nothing.
        assert!(wave_max(&frames, 5, 9).is_none());
    }

    #[test]
    fn the_waveform_is_a_view_that_is_remembered_by_name() {
        assert!(Mode::ALL.contains(&Mode::Waveform));
        let ids: Vec<&str> = Mode::ALL.iter().map(|m| m.id()).collect();
        assert_eq!(ids, ["spectrum", "rings", "swarm", "waveform"]);
        assert_eq!(mmss(185.9), "3:05");
        // Quillon's waveform wears a DJ deck's colours: blue lows, amber mids, white highs.
        let [lo, mid, hi] = Theme::Quillon.wave_colours();
        assert!(lo.b() > lo.r() && mid.r() > mid.b() && hi.r() > 220 && hi.g() > 220 && hi.b() > 220);
    }

    /// One second of a tone at 44.1 kHz, stereo; the right channel half as loud.
    fn tone(hz: f32) -> Vec<f32> {
        (0..44_100).flat_map(|i| {
            let s = (TAU * hz * i as f32 / 44_100.0).sin() * 0.5;
            [s, s * 0.5]
        })
        .collect()
    }

    fn frames_of(hz: f32) -> Vec<Frame> {
        let mut an = Analyser::new(44_100.0);
        tone(hz).chunks(4096).flat_map(|chunk| an.push(chunk, 2)).collect()
    }

    fn loudest(f: &Frame) -> usize {
        (0..BANDS).max_by_key(|&b| f.bands[b]).unwrap()
    }

    #[test]
    fn a_tone_lights_its_own_band_60_times_a_second() {
        let frames = frames_of(1000.0);
        // (44100 - 4096) / 735 hops + 1 = 55 frames from one second.
        assert_eq!(frames.len(), 55);
        let last = frames.last().unwrap();
        let b = loudest(last);
        assert!(band_hz(b as f32) <= 1000.0 && 1000.0 < band_hz(b as f32 + 1.0), "band {b} ({:.0}–{:.0} Hz)", band_hz(b as f32), band_hz(b as f32 + 1.0));
        assert!(last.bands[b] > 200 && last.bands[0] < 60 && last.bands[BANDS - 1] < 60, "{:?}", last.bands);
    }

    /// Below about 200 Hz a band is narrower than one FFT bin. A bass tone must still light
    /// the band where its pitch is (to within one band: the FFT cannot tell closer).
    #[test]
    fn bass_tones_sit_where_their_pitch_is() {
        for hz in [40.0f32, 60.0, 100.0, 160.0] {
            let frames = frames_of(hz);
            let b = loudest(frames.last().unwrap()) as f32;
            let own = (hz / LOW_HZ).ln() / (HIGH_HZ / LOW_HZ).ln() * BANDS as f32;
            assert!((b + 0.5 - own).abs() <= 1.5, "{hz} Hz lit band {b} ({:.0}–{:.0} Hz), its own is {own:.1}", band_hz(b), band_hz(b + 1.0));
        }
    }

    #[test]
    fn left_and_right_are_measured_apart() {
        let frames = frames_of(1000.0);
        let f = frames.last().unwrap();
        // 0.5 peak = -9.0 dB RMS; half of that is 6.0 dB lower. One step of 255 = 0.235 dB.
        let db = |v: u8| v as f32 / 255.0 * RANGE_DB - RANGE_DB;
        assert!((db(f.left) + 9.03).abs() < 0.5, "left {} dB", db(f.left));
        assert!((db(f.left) - db(f.right) - 6.02).abs() < 0.5, "left {} dB, right {} dB", db(f.left), db(f.right));
    }

    #[test]
    fn bands_cover_the_range_in_order() {
        let an = Analyser::new(48_000.0);
        let first = |b: Bin| match b {
            Bin::Mean(a, _) | Bin::Between(a, _) => a,
        };
        assert!(an.plan.windows(2).all(|w| first(w[1]) >= first(w[0])));
        assert!(an.plan.iter().all(|b| matches!(*b, Bin::Mean(a, z) if a >= 1 && z > a && z <= WINDOW / 2) || matches!(*b, Bin::Between(k, _) if k >= 1 && k + 1 < WINDOW / 2)));
    }

    /// The frame read at time t is the one whose window has t in its middle.
    #[test]
    fn the_picture_is_read_at_the_middle_of_its_window() {
        let mut track = Track { frames: Vec::new(), rate: 44_100.0 };
        for i in 0..200u8 {
            track.frames.push(Frame { bands: [i; BANDS], left: i, right: i });
        }
        let lead = WINDOW as f64 / (2.0 * 44_100.0);
        let (bands, ..) = sample(&track, lead + 100.0 / FPS).unwrap();
        assert!((bands[0] * 255.0 - 100.0).abs() < 0.01);
        let (bands, ..) = sample(&track, lead + 100.5 / FPS).unwrap();
        assert!((bands[0] * 255.0 - 100.5).abs() < 0.01, "half-way between two frames");
        assert!(sample(&track, 60.0).is_none(), "not analysed that far yet");
    }

    /// The same music gives the same picture at 30 and at 144 frames a second.
    #[test]
    fn levels_do_not_depend_on_the_frame_rate() {
        let run = |fps: f32| {
            let mut v = Vis::default();
            let mut target = [0.0; BANDS];
            target[10] = 0.8;
            for _ in 0..(0.5 * fps) as usize {
                v.step(&target, [0.7, 0.7], true, 1.0 / fps);
            }
            for _ in 0..(0.2 * fps) as usize {
                v.step(&[0.0; BANDS], [0.0, 0.0], true, 1.0 / fps);
            }
            (v.lv.bands[10], v.lv.peaks[10])
        };
        let (slow, fast) = (run(30.0), run(144.0));
        assert!((slow.0 - fast.0).abs() < 0.03, "{slow:?} vs {fast:?}");
        assert!(slow.1 > 0.75 && fast.1 > 0.75, "the cap still hangs after 0.2 s: {slow:?} {fast:?}");
    }

    #[test]
    fn a_bass_hit_is_one_beat_one_pulse() {
        let mut v = Vis::default();
        let (quiet, mut hit) = ([0.1; BANDS], [0.1; BANDS]);
        hit[..BASS_END].fill(0.9);
        for _ in 0..60 {
            v.step(&quiet, [0.3, 0.3], true, 1.0 / 60.0);
        }
        assert!(v.pulses.is_empty() && v.lv.beat < 0.01);
        v.step(&hit, [0.8, 0.8], true, 1.0 / 60.0);
        assert!(v.lv.beat > 0.5 && !v.sparks.is_empty());
        for _ in 0..29 {
            v.step(&hit, [0.8, 0.8], true, 1.0 / 60.0);
        }
        assert_eq!(v.pulses.len(), 1, "a note held half a second is one hit, not a row of them");
        // Silence (nothing analysed, or paused) never counts as a hit.
        let mut v = Vis::default();
        for _ in 0..30 {
            v.step(&hit, [0.8, 0.8], false, 1.0 / 60.0);
        }
        assert!(v.pulses.is_empty() && v.sparks.is_empty());
    }

    /// The curve drawn is the filter mpv runs: on 2026-12-17 sines from 31 Hz to 19 kHz went
    /// through ffmpeg 6.1's `equalizer=f=…:width_type=o:width=1:gain=…` (four settings, two of
    /// them presets), and level out minus level in matched this formula to 0.001 dB.
    #[test]
    fn the_curve_is_the_filter() {
        let mut eq = [0.0; 10];
        assert_eq!(eq_db(&eq, 1000.0, 44_100.0), 0.0, "flat is flat");
        eq[5] = 6.0; // the 1 kHz band
        assert!((eq_db(&eq, 1000.0, 44_100.0) - 6.0).abs() < 0.01, "full gain at the band's own pitch");
        let half = eq_db(&eq, 1000.0 * 2f32.powf(0.5), 44_100.0);
        assert!((half - 3.0).abs() < 0.25, "about half the dB at the edge of its octave, got {half}");
        assert!(eq_db(&eq, 100.0, 44_100.0).abs() < 0.2 && eq_db(&eq, 10_000.0, 44_100.0).abs() < 0.2, "far away it does nothing");
        // Two neighbours add up: 3 + 3 dB half-way between them, and each lifts the other's top.
        eq[4] = 6.0;
        assert!((eq_db(&eq, 707.0, 44_100.0) - 6.0).abs() < 0.1);
        assert!((eq_db(&eq, 1000.0, 44_100.0) - 7.13).abs() < 0.1);
        // A band above what the file can hold is left out, not a NaN.
        let mut top = [0.0; 10];
        top[9] = 6.0;
        assert_eq!(eq_db(&top, 8000.0, 32_000.0), 0.0);
        assert!(eq_db(&top, 16_000.0, 44_100.0).is_finite());
    }

    #[test]
    fn a_slow_computer_gets_half_the_pictures() {
        let run = |dt: f32, secs: f32, focused: bool| {
            let mut v = Vis::default();
            for _ in 0..(secs / dt) as usize {
                v.keep_up(dt, focused);
            }
            v
        };
        assert_eq!(run(1.0 / 60.0, 60.0, true).pace(true).as_millis(), 16);
        assert_eq!(run(1.0 / 50.0, 60.0, true).pace(true).as_millis(), 16, "a 50 Hz screen is not slow");
        assert_eq!(run(0.040, 3.0, true).pace(true).as_millis(), 33, "25 a second is all it can do");
        assert_eq!(run(0.033, 60.0, false).pace(true).as_millis(), 16, "30 in the background is what we asked for");
        let mut v = run(1.0 / 60.0, 5.0, true);
        for _ in 0..5 {
            v.keep_up(0.1, true);
        }
        assert_eq!(v.pace(true).as_millis(), 16, "half a second of hiccups is forgiven");
    }

    #[test]
    fn a_theme_runs_quiet_to_loud() {
        for t in Theme::ALL {
            let [quiet, _, loud] = t.stops();
            assert_eq!(t.heat(0.0), quiet);
            assert_eq!(t.heat(1.0), loud);
            assert_eq!(t.next().next().next().next().next().next(), t, "six themes, round and round");
        }
    }
}
