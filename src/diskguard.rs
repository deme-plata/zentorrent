//! Downloads must not fill the disk. On 2026-10-10 Viktor's C: reached 0 bytes free while
//! two episodes downloaded into Downloads: Ollama quit (Flux MoE stopped answering), its
//! own update stopped at exactly 1 GiB, and the downloads could not go on either.
//!
//! So: below `LOW_GB` free on the drive ZenTorrent saves to, it pauses the downloads that
//! are running and says why; once `OK_GB` are free again it resumes exactly those (not the
//! ones the user paused). The gap between the two keeps it from flapping.

pub const LOW_GB: f64 = 2.0;
pub const OK_GB: f64 = 4.0;
/// After "Continue anyway": downloads run on until this little is left, and stop there,
/// so the drive never reaches 0 bytes (where Windows and Ollama broke on 2026-10-10).
pub const FLOOR_GB: f64 = 0.3;

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Pause what is downloading.
    Pause,
    /// Resume what we paused.
    Resume,
    Nothing,
}

/// `free_gb`: free space where downloads go (None: unknown, do nothing);
/// `we_paused`: some downloads are paused by this guard right now;
/// `anyway`: the user pressed "Continue anyway" (pause only at [`FLOOR_GB`]).
pub fn step(free_gb: Option<f64>, we_paused: bool, anyway: bool) -> Step {
    let low = if anyway { FLOOR_GB } else { LOW_GB };
    match free_gb {
        Some(f) if f < low => Step::Pause,
        Some(f) if f >= OK_GB && we_paused => Step::Resume,
        _ => Step::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_when_nearly_full_and_resumes_with_room() {
        assert_eq!(step(Some(0.0), false, false), Step::Pause, "Viktor's C: on 2026-10-10");
        assert_eq!(step(Some(1.9), true, false), Step::Pause, "new downloads started meanwhile are paused too");
        assert_eq!(step(Some(3.0), true, false), Step::Nothing, "between the marks: stay paused, no flapping");
        assert_eq!(step(Some(4.0), true, false), Step::Resume);
        assert_eq!(step(Some(40.0), false, false), Step::Nothing, "plenty of room, nothing of ours paused");
        assert_eq!(step(None, true, false), Step::Nothing, "unknown: leave things as they are");
    }

    #[test]
    fn continue_anyway_runs_on_to_the_floor() {
        assert_eq!(step(Some(0.9), false, true), Step::Nothing, "Viktor 2026-10-15: 0.9 GB free, Continue anyway");
        assert_eq!(step(Some(0.29), false, true), Step::Pause, "never down to 0 bytes");
        assert_eq!(step(Some(4.0), true, true), Step::Resume);
    }

    /// `App::disk_at` began as "a minute before now", so the first look came at once. On
    /// Windows an `Instant` counts from when the PC started: in its first minute there is
    /// no such moment, and the subtraction panicked ("overflow when subtracting duration
    /// from instant"). That ended every start with Windows that came so early, 0.10.1 to
    /// 0.10.31 (Viktor's PC, 27 Nov to 27 Dec 2026: 11 crashes, each 41-58 s after it
    /// started). Linux never panics there, so here only reading the source catches it.
    /// "Not yet" is `Option<Instant>`; "how long ago" is `.elapsed()`.
    #[test]
    fn no_moment_before_now_is_asked_of_the_clock() {
        let needle = ["Instant::now()", "-"].join(" ");
        let mut dirs = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut found = Vec::new();
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let src = std::fs::read_to_string(&p).unwrap();
                    for (i, l) in src.lines().enumerate() {
                        if l.split("//").next().unwrap().contains(&needle) {
                            found.push(format!("{}:{}", p.display(), i + 1));
                        }
                    }
                }
            }
        }
        assert!(found.is_empty(), "panics on Windows in the first minute after it starts: {found:?}");
    }
}
