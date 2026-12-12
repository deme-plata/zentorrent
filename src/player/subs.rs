//! Subtitles and audio tracks: what a video carries, what to call it, and which
//! subtitle to show.
//!
//! * Tracks INSIDE the file (an MKV's subtitle and audio streams) come from mpv's
//!   `track-list`, which mpv hands over as JSON ([`parse_track_list`]).
//! * Subtitle FILES that ride along in the torrent (`Movie.en.srt` next to the film,
//!   `Subs/2_English.srt`, `Subs/<episode>/3_Danish.srt`) are found here from the
//!   torrent's file list ([`subs_for`]) and handed to mpv once they are on disk.
//! * The viewer's choice is remembered ([`SubPref`]): pick Danish once and the next
//!   episode starts with Danish too; pick Off and subtitles stay off.
//!
//! Everything here is plain data in, plain data out, so it is tested without mpv.

use serde::{Deserialize, Serialize};

/// Subtitle file types mpv reads. `.idx` is VobSub's index; its pictures are in the
/// `.sub` of the same name, which then also has to be on disk.
const SUB_EXT: &[&str] = &["srt", "ass", "ssa", "vtt", "sup", "sub", "idx", "smi", "sami"];

/// Folder names releases put subtitles in.
const SUB_DIRS: &[&str] = &["subs", "sub", "subtitles", "subtitle", "undertekster"];

fn ext_of(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())
}

fn stem_of(name: &str) -> &str {
    name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name)
}

fn split_dir(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub fn is_sub(path: &str) -> bool {
    ext_of(path).is_some_and(|e| SUB_EXT.contains(&e.as_str()))
}

/// A subtitle file in the torrent that belongs to one video.
#[derive(Clone, Debug, PartialEq)]
pub struct SubFile {
    /// Index of the file inside the torrent.
    pub file: usize,
    /// Path inside the torrent.
    pub path: String,
    /// What the menu calls it ("English", "Danish (SDH)", "external").
    pub title: String,
    /// Language code when the name says one (see [`lang_code`]).
    pub lang: Option<&'static str>,
    /// Every file that must be complete before mpv may read it: the file itself, and for
    /// VobSub (`.idx`) also its `.sub`. mpv reads synchronously, so a file still arriving
    /// from peers would freeze the window: it is added only once it is all here.
    pub needs: Vec<usize>,
}

/// The subtitle files in `files` (path inside the torrent, index) that belong to the
/// video at `video`. Same folder: a name that starts with the video's name
/// (`Film.srt`, `Film.en.srt`, `Film.forced.da.srt`). A subtitle folder beside it
/// (`Subs/`, `Subtitles/`): files whose path names the video (`Subs/Film/2_English.srt`,
/// `Subs/Film.en.srt`), or every file there when the folder holds only this one video.
pub fn subs_for(video: &str, files: &[(String, usize)]) -> Vec<SubFile> {
    let video = video.replace('\\', "/");
    let (vdir, vname) = split_dir(&video);
    let vstem = stem_of(vname).to_lowercase();
    let lower = |s: &str| s.to_lowercase();
    // Videos sharing this folder (samples aside): with one, a Subs folder is all its own.
    let videos_here = files
        .iter()
        .filter(|(p, _)| {
            let p = p.replace('\\', "/");
            split_dir(&p).0 == vdir && super::playlist::kind_of(&p) == Some(super::playlist::Kind::Video) && !super::playlist::is_sample(&p)
        })
        .count();
    let by_path: std::collections::HashMap<String, usize> = files.iter().map(|(p, i)| (lower(&p.replace('\\', "/")), *i)).collect();
    let mut out: Vec<SubFile> = Vec::new();
    for (p, i) in files {
        let p = p.replace('\\', "/");
        if !is_sub(&p) {
            continue;
        }
        let (dir, name) = split_dir(&p);
        let stem = stem_of(name);
        let ext = ext_of(&p).unwrap_or_default();
        // A VobSub .sub that has an .idx beside it is that .idx's picture file, not a subtitle on its own.
        if ext == "sub" && by_path.contains_key(&lower(&format!("{}.idx", p.rsplit_once('.').map(|(s, _)| s).unwrap_or(&p)))) {
            continue;
        }
        let tag = if dir == vdir {
            // Beside the video: only names that start with the video's name.
            let ls = lower(stem);
            if !ls.starts_with(&vstem) {
                continue;
            }
            let rest = &stem[vstem.len()..];
            if !(rest.is_empty() || rest.starts_with(['.', '_', '-', ' '])) {
                continue; // "Film 2.srt" is not "Film.srt"'s
            }
            rest.to_string()
        } else {
            // In a subtitle folder inside the video's folder (any depth below it).
            let below = if vdir.is_empty() {
                Some(dir)
            } else {
                dir.strip_prefix(vdir).and_then(|r| r.strip_prefix('/'))
            };
            let Some(below) = below else { continue };
            let first = below.split('/').next().unwrap_or("");
            if !SUB_DIRS.contains(&lower(first).as_str()) {
                continue;
            }
            let lb = lower(below);
            let ls = lower(stem);
            let names_video = lb.split('/').any(|seg| seg == vstem) || ls.starts_with(&vstem);
            if !(names_video || videos_here <= 1) {
                continue;
            }
            if ls.starts_with(&vstem) { stem[vstem.len()..].to_string() } else { stem.to_string() }
        };
        let mut needs = vec![*i];
        if ext == "idx" {
            match by_path.get(&lower(&format!("{}.sub", p.rsplit_once('.').map(|(s, _)| s).unwrap_or(&p)))) {
                Some(&pictures) => needs.push(pictures),
                None => continue, // an index without its pictures shows nothing
            }
        }
        let (title, lang) = describe_tag(&tag);
        out.push(SubFile { file: *i, path: p.clone(), title, lang, needs });
    }
    out.sort_by(|a, b| super::playlist::natural_cmp(&a.path, &b.path));
    out
}

/// "2_English" → ("English", eng); ".en.forced" → ("English (forced)", eng);
/// ".SDH" → ("SDH", none); "" → ("external", none).
fn describe_tag(tag: &str) -> (String, Option<&'static str>) {
    let words: Vec<&str> = tag.split(['.', '_', '-', ' ', '(', ')', '[', ']']).filter(|w| !w.is_empty()).collect();
    // A leading track number ("2_English") says nothing.
    let words: Vec<&str> = words.into_iter().skip_while(|w| w.bytes().all(|b| b.is_ascii_digit())).collect();
    let lang = words.iter().find_map(|w| lang_code(w));
    let extras: Vec<&str> = words.iter().copied().filter(|w| lang_code(w).is_none()).collect();
    let title = match (lang, extras.is_empty()) {
        (Some(code), true) => lang_name(code).to_string(),
        (Some(code), false) => format!("{} ({})", lang_name(code), extras.join(" ")),
        (None, false) => extras.join(" "),
        (None, true) => "external".to_string(),
    };
    (title, lang)
}

// ── languages ───────────────────────────────────────────────────────────────

/// (code, name, every spelling seen in MKV tags and subtitle file names). MKV uses
/// ISO 639-2 in both its B ("ger") and T ("deu") forms, newer files IETF tags
/// ("en-US"); file names use two-letter codes or the language's name.
const LANGS: &[(&str, &str, &[&str])] = &[
    ("eng", "English", &["en", "eng", "english"]),
    ("dan", "Danish", &["da", "dan", "danish", "dansk"]),
    ("swe", "Swedish", &["sv", "swe", "swedish", "svenska"]),
    ("nor", "Norwegian", &["no", "nor", "nob", "nno", "nb", "nn", "norwegian", "norsk", "bokmal", "bokmål"]),
    ("fin", "Finnish", &["fi", "fin", "finnish", "suomi"]),
    ("ice", "Icelandic", &["is", "ice", "isl", "icelandic", "islenska"]),
    ("ger", "German", &["de", "ger", "deu", "german", "deutsch"]),
    ("dut", "Dutch", &["nl", "dut", "nld", "dutch", "nederlands", "flemish"]),
    ("fre", "French", &["fr", "fre", "fra", "french", "francais", "français"]),
    ("spa", "Spanish", &["es", "spa", "spanish", "espanol", "español", "castellano", "latino"]),
    ("por", "Portuguese", &["pt", "por", "portuguese", "portugues", "português", "brazilian"]),
    ("ita", "Italian", &["it", "ita", "italian", "italiano"]),
    ("pol", "Polish", &["pl", "pol", "polish", "polski"]),
    ("cze", "Czech", &["cs", "cze", "ces", "czech"]),
    ("slo", "Slovak", &["sk", "slo", "slk", "slovak"]),
    ("hun", "Hungarian", &["hu", "hun", "hungarian", "magyar"]),
    ("rum", "Romanian", &["ro", "rum", "ron", "romanian"]),
    ("bul", "Bulgarian", &["bg", "bul", "bulgarian"]),
    ("hrv", "Croatian", &["hr", "hrv", "croatian"]),
    ("srp", "Serbian", &["sr", "srp", "scc", "serbian"]),
    ("slv", "Slovenian", &["sl", "slv", "slovenian", "slovene"]),
    ("gre", "Greek", &["el", "gre", "ell", "greek"]),
    ("tur", "Turkish", &["tr", "tur", "turkish"]),
    ("rus", "Russian", &["ru", "rus", "russian"]),
    ("ukr", "Ukrainian", &["uk", "ukr", "ukrainian"]),
    ("est", "Estonian", &["et", "est", "estonian"]),
    ("lav", "Latvian", &["lv", "lav", "latvian"]),
    ("lit", "Lithuanian", &["lt", "lit", "lithuanian"]),
    ("ara", "Arabic", &["ar", "ara", "arabic"]),
    ("heb", "Hebrew", &["he", "heb", "iw", "hebrew"]),
    ("per", "Persian", &["fa", "per", "fas", "persian", "farsi"]),
    ("hin", "Hindi", &["hi", "hin", "hindi"]),
    ("tha", "Thai", &["th", "tha", "thai"]),
    ("vie", "Vietnamese", &["vi", "vie", "vietnamese"]),
    ("ind", "Indonesian", &["id", "ind", "indonesian"]),
    ("may", "Malay", &["ms", "may", "msa", "malay"]),
    ("chi", "Chinese", &["zh", "chi", "zho", "chinese", "chs", "cht", "mandarin"]),
    ("jpn", "Japanese", &["ja", "jpn", "japanese"]),
    ("kor", "Korean", &["ko", "kor", "korean"]),
    ("fil", "Filipino", &["tl", "tgl", "fil", "filipino", "tagalog"]),
];

/// One language, whatever spelling: "en", "eng", "English", "en-US" → "eng".
pub fn lang_code(word: &str) -> Option<&'static str> {
    let w = word.trim().to_lowercase();
    if w.is_empty() {
        return None;
    }
    let find = |w: &str| LANGS.iter().find(|(_, _, spellings)| spellings.contains(&w)).map(|(code, _, _)| *code);
    // "pt-BR", "zh-Hans", "en_US": the part before the region.
    find(&w).or_else(|| w.split(['-', '_']).next().and_then(find))
}

/// "eng" → "English". An unknown code is shown as it is.
pub fn lang_name(code: &str) -> &str {
    LANGS.iter().find(|(c, _, _)| *c == code).map(|(_, name, _)| *name).unwrap_or(code)
}

// ── mpv's track list ────────────────────────────────────────────────────────

/// One entry of mpv's `track-list`: a video, audio or subtitle stream, inside the file
/// or added from beside it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct MediaTrack {
    pub id: i64,
    /// "video", "audio" or "sub".
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub forced: bool,
    #[serde(default)]
    pub external: bool,
    #[serde(default)]
    pub selected: bool,
    /// mpv ≥ 0.37 knows "for the hard of hearing" (SDH) from the file's flags.
    #[serde(default, rename = "hearing-impaired")]
    pub sdh: bool,
    #[serde(default, rename = "external-filename")]
    pub external_filename: Option<String>,
    #[serde(default, rename = "demux-channel-count")]
    pub channels: Option<i64>,
}

impl MediaTrack {
    /// The language this track is in, from its tag or else its title ("English [SDH]").
    /// From a title only words of three letters or more count: "It's" and "No" are
    /// not Italian and Norwegian.
    pub fn language(&self) -> Option<&'static str> {
        self.lang.as_deref().and_then(lang_code).or_else(|| {
            self.title.as_deref().and_then(|t| t.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 3).find_map(lang_code))
        })
    }
}

/// mpv's `track-list` as text is JSON; anything else (an mpv too old, an empty
/// answer) is no tracks, never a crash.
pub fn parse_track_list(json: &str) -> Vec<MediaTrack> {
    serde_json::from_str(json).unwrap_or_default()
}

/// What a subtitle format is, in words a viewer knows.
fn codec_word(codec: &str) -> Option<&'static str> {
    Some(match codec {
        "subrip" | "srt" => "SRT",
        "ass" | "ssa" => "styled",
        "webvtt" => "WebVTT",
        "mov_text" => "text",
        "hdmv_pgs_subtitle" | "pgssub" => "picture",
        "dvd_subtitle" | "dvdsub" | "dvb_subtitle" | "vobsub" => "picture",
        _ => return None,
    })
}

/// The menu line for a track: "Danish", "English (SDH)", "English · Commentary",
/// "Japanese · 5.1", "Track 3". `external` tracks say "from a file".
pub fn label(t: &MediaTrack) -> String {
    let lang = t.language().map(lang_name);
    let title = t.title.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut s = match (lang, title) {
        (Some(l), Some(ti)) if ti.to_lowercase().contains(&l.to_lowercase()) => ti.to_string(),
        (Some(l), Some(ti)) => format!("{l} · {ti}"),
        (Some(l), None) => l.to_string(),
        (None, Some(ti)) => ti.to_string(),
        (None, None) => t.lang.clone().filter(|l| !l.is_empty()).unwrap_or_else(|| format!("Track {}", t.id)),
    };
    let lower = s.to_lowercase();
    let mut flags = Vec::new();
    if t.forced && !lower.contains("forced") {
        flags.push("forced");
    }
    if t.sdh && !lower.contains("sdh") {
        flags.push("SDH");
    }
    if !flags.is_empty() {
        s = format!("{s} ({})", flags.join(", "));
    }
    if t.kind == "audio" {
        match t.channels {
            Some(6) => s += " · 5.1",
            Some(8) => s += " · 7.1",
            Some(1) => s += " · mono",
            _ => {}
        }
    }
    if t.kind == "sub" {
        if let Some(w) = t.codec.as_deref().and_then(codec_word) {
            s = format!("{s} — {w}");
        }
        if t.external {
            s += " · from a file";
        }
    }
    s
}

// ── which subtitle to show ──────────────────────────────────────────────────

/// What the viewer chose last, kept for the next video.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubPref {
    /// mpv's own choice: subtitles the file marks as default or forced.
    #[default]
    Auto,
    /// Subtitles off.
    Off,
    /// This language (a [`lang_code`]).
    Lang(String),
}

/// The preference a menu choice leaves behind: Off stays off, a track in a known
/// language makes that language the one to look for, a track in no known language
/// says nothing about the next video (back to mpv's choice).
pub fn pref_after_choosing(t: Option<&MediaTrack>) -> SubPref {
    match t {
        None => SubPref::Off,
        Some(t) => t.language().map(|c| SubPref::Lang(c.to_string())).unwrap_or(SubPref::Auto),
    }
}

/// What to set mpv's `sid` to for `pref` on this file: `Some("no")`, `Some("<id>")`,
/// or None to leave it as it is (mpv's choice, or the remembered language is already
/// showing, or this file has no subtitle in it). A full subtitle beats a forced one
/// (forced = only the lines in a foreign language), the file's default beats the rest.
pub fn choose_sub(tracks: &[MediaTrack], pref: &SubPref) -> Option<String> {
    let subs: Vec<&MediaTrack> = tracks.iter().filter(|t| t.kind == "sub").collect();
    match pref {
        SubPref::Auto => None,
        SubPref::Off => subs.iter().any(|t| t.selected).then(|| "no".to_string()),
        SubPref::Lang(want) => {
            let want = lang_code(want).unwrap_or(want.as_str());
            let mut fits: Vec<&&MediaTrack> = subs.iter().filter(|t| t.language() == Some(want)).collect();
            if fits.is_empty() {
                return None;
            }
            if fits.iter().any(|t| t.selected) {
                return None; // already showing this language (maybe the SDH one, by choice)
            }
            fits.sort_by_key(|t| (t.forced, !t.default, t.external, t.id));
            Some(fits[0].id.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<(String, usize)> {
        paths.iter().enumerate().map(|(i, p)| (p.to_string(), i)).collect()
    }

    fn titles(v: &[SubFile]) -> Vec<(&str, &str)> {
        v.iter().map(|s| (s.path.as_str(), s.title.as_str())).collect()
    }

    #[test]
    fn subtitles_beside_the_film_are_found_by_name() {
        let f = files(&[
            "Film.2020.1080p/Film.2020.1080p.mkv",
            "Film.2020.1080p/Film.2020.1080p.srt",
            "Film.2020.1080p/Film.2020.1080p.da.srt",
            "Film.2020.1080p/Film.2020.1080p.en.forced.srt",
            "Film.2020.1080p/Other.Film.srt",
            "Film.2020.1080p/Film.2020.1080pX.srt",
            "Film.2020.1080p/Film.2020.1080p.nfo",
        ]);
        let s = subs_for("Film.2020.1080p/Film.2020.1080p.mkv", &f);
        assert_eq!(
            titles(&s),
            vec![
                ("Film.2020.1080p/Film.2020.1080p.da.srt", "Danish"),
                ("Film.2020.1080p/Film.2020.1080p.en.forced.srt", "English (forced)"),
                ("Film.2020.1080p/Film.2020.1080p.srt", "external"),
            ]
        );
        assert_eq!(s[0].lang, Some("dan"));
        assert_eq!(s[0].needs, vec![2]);
    }

    #[test]
    fn a_subs_folder_belongs_to_the_one_film_beside_it() {
        // The common film layout: Subs/<n>_<Language>.srt next to one film.
        let f = files(&[
            "Film (2020)/Film.2020.mkv",
            "Film (2020)/Sample/Film.2020.sample.mkv",
            "Film (2020)/Subs/2_English.srt",
            "Film (2020)/Subs/3_Danish.srt",
            "Film (2020)/Subs/4_English (SDH).srt",
        ]);
        let s = subs_for("Film (2020)/Film.2020.mkv", &f);
        assert_eq!(
            titles(&s),
            vec![
                ("Film (2020)/Subs/2_English.srt", "English"),
                ("Film (2020)/Subs/3_Danish.srt", "Danish"),
                ("Film (2020)/Subs/4_English (SDH).srt", "English (SDH)"),
            ]
        );
    }

    #[test]
    fn a_season_pack_gives_each_episode_only_its_own_subtitles() {
        // The TV layout: Subs/<episode name>/<n>_<Language>.srt.
        let f = files(&[
            "Show.S01/Show.S01E01.mkv",
            "Show.S01/Show.S01E02.mkv",
            "Show.S01/Subs/Show.S01E01/2_English.srt",
            "Show.S01/Subs/Show.S01E02/2_English.srt",
            "Show.S01/Subs/Show.S01E02/3_Danish.srt",
            "Show.S01/Subs/Show.S01E01.sv.srt",
        ]);
        let e1 = subs_for("Show.S01/Show.S01E01.mkv", &f);
        assert_eq!(
            titles(&e1),
            vec![("Show.S01/Subs/Show.S01E01.sv.srt", "Swedish"), ("Show.S01/Subs/Show.S01E01/2_English.srt", "English")]
        );
        let e2 = subs_for("Show.S01/Show.S01E02.mkv", &f);
        assert_eq!(e2.len(), 2, "{e2:?}");
        assert!(e2.iter().all(|s| s.path.contains("S01E02")));
    }

    #[test]
    fn a_film_at_the_top_with_a_subs_folder() {
        let f = files(&["Film.mkv", "Subs/English.srt", "Subs/dansk.srt", "readme.txt"]);
        let s = subs_for("Film.mkv", &f);
        assert_eq!(titles(&s), vec![("Subs/dansk.srt", "Danish"), ("Subs/English.srt", "English")]);
    }

    #[test]
    fn vobsub_needs_its_pictures_and_lists_once() {
        let f = files(&["Film/Film.mkv", "Film/Film.idx", "Film/Film.sub", "Film/Lonely.idx"]);
        let s = subs_for("Film/Film.mkv", &f);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(s[0].path, "Film/Film.idx");
        assert_eq!(s[0].needs, vec![1, 2], "the .idx and its .sub must both be on disk");
    }

    #[test]
    fn music_and_other_files_have_no_subtitles() {
        let f = files(&["Album/01 - Song.flac", "Album/cover.jpg", "Album/Subs/x.srt"]);
        // Not a video folder, but the function is only asked for videos; asked anyway it
        // finds nothing that names the track and the folder holds no video.
        assert!(subs_for("Album/01 - Song.flac", &f).iter().all(|s| s.path.starts_with("Album/Subs")));
        assert!(!is_sub("Album/cover.jpg"));
        assert!(is_sub("x/Y.SRT"));
    }

    #[test]
    fn languages_in_every_spelling() {
        for (w, code) in [("en", "eng"), ("ENG", "eng"), ("English", "eng"), ("en-US", "eng"), ("dansk", "dan"), ("da", "dan"), ("ger", "ger"), ("deu", "ger"), ("pt-BR", "por"), ("zh-Hans", "chi"), ("nob", "nor")] {
            assert_eq!(lang_code(w), Some(code), "{w}");
        }
        assert_eq!(lang_code("1080p"), None);
        assert_eq!(lang_code("x264"), None);
        assert_eq!(lang_name("dan"), "Danish");
        assert_eq!(lang_name("xyz"), "xyz");
        // A track without a language tag: its title counts, but not two-letter words.
        let t = |title: &str| MediaTrack { id: 1, kind: "sub".into(), title: Some(title.into()), ..Default::default() };
        assert_eq!(t("It's No Commentary").language(), None, "not Italian, not Norwegian");
        assert_eq!(t("English [SDH]").language(), Some("eng"));
        assert_eq!(t("Dansk").language(), Some("dan"));
    }

    /// mpv's own JSON for an MKV with English and Danish subtitles (shape from mpv 0.37).
    const TRACKS: &str = r#"[
        {"id":1,"type":"video","src-id":0,"albumart":false,"default":true,"forced":false,"external":false,"selected":true,"codec":"h264"},
        {"id":1,"type":"audio","src-id":1,"lang":"jpn","default":true,"forced":false,"external":false,"selected":true,"codec":"aac","demux-channel-count":6},
        {"id":2,"type":"audio","src-id":2,"lang":"eng","title":"Commentary","default":false,"forced":false,"external":false,"selected":false,"codec":"aac","demux-channel-count":2},
        {"id":1,"type":"sub","src-id":3,"lang":"eng","default":true,"forced":false,"external":false,"selected":true,"codec":"subrip"},
        {"id":2,"type":"sub","src-id":4,"lang":"eng","title":"Signs","default":false,"forced":true,"external":false,"selected":false,"codec":"ass"},
        {"id":3,"type":"sub","src-id":5,"lang":"dan","default":false,"forced":false,"external":false,"selected":false,"codec":"hdmv_pgs_subtitle"},
        {"id":4,"type":"sub","title":"Danish","default":false,"forced":false,"external":true,"selected":false,"codec":"subrip","external-filename":"/d/Subs/3_Danish.srt"}
    ]"#;

    #[test]
    fn mpv_track_list_reads_and_names() {
        let t = parse_track_list(TRACKS);
        assert_eq!(t.len(), 7);
        let names: Vec<String> = t.iter().map(label).collect();
        assert_eq!(names[1], "Japanese · 5.1");
        assert_eq!(names[2], "English · Commentary");
        assert_eq!(names[3], "English — SRT");
        assert_eq!(names[4], "English · Signs (forced) — styled");
        assert_eq!(names[5], "Danish — picture");
        assert_eq!(names[6], "Danish — SRT · from a file");
        assert!(parse_track_list("not json").is_empty());
        assert!(parse_track_list("").is_empty());
    }

    #[test]
    fn the_remembered_choice_picks_the_track() {
        let t = parse_track_list(TRACKS);
        assert_eq!(choose_sub(&t, &SubPref::Auto), None, "mpv's own choice stands");
        assert_eq!(choose_sub(&t, &SubPref::Off).as_deref(), Some("no"));
        // Danish: the file's own Danish beats the one from a file (both full, neither default).
        assert_eq!(choose_sub(&t, &SubPref::Lang("dan".into())).as_deref(), Some("3"));
        // English is already showing: leave it (it may be the SDH one, chosen on purpose).
        assert_eq!(choose_sub(&t, &SubPref::Lang("eng".into())), None);
        // A language the file does not have: leave mpv's choice.
        assert_eq!(choose_sub(&t, &SubPref::Lang("swe".into())), None);
        // Off when nothing is showing: nothing to do.
        let none: Vec<MediaTrack> = t.iter().cloned().map(|mut x| { x.selected &= x.kind != "sub"; x }).collect();
        assert_eq!(choose_sub(&none, &SubPref::Off), None);
        // Only a forced track in that language: better than nothing.
        let forced_only: Vec<MediaTrack> = t.iter().filter(|x| x.id != 1 || x.kind != "sub").cloned().map(|mut x| { x.selected &= x.kind != "sub"; x }).collect();
        assert_eq!(choose_sub(&forced_only, &SubPref::Lang("eng".into())).as_deref(), Some("2"));
    }

    #[test]
    fn choosing_in_the_menu_sets_what_is_remembered() {
        let t = parse_track_list(TRACKS);
        assert_eq!(pref_after_choosing(None), SubPref::Off);
        assert_eq!(pref_after_choosing(Some(&t[5])), SubPref::Lang("dan".into()));
        assert_eq!(pref_after_choosing(Some(&t[6])), SubPref::Lang("dan".into()), "an external file named Danish");
        let unknown = MediaTrack { id: 9, kind: "sub".into(), ..Default::default() };
        assert_eq!(pref_after_choosing(Some(&unknown)), SubPref::Auto);
        // Saved and read back.
        let json = serde_json::to_string(&SubPref::Lang("dan".into())).unwrap();
        assert_eq!(serde_json::from_str::<SubPref>(&json).unwrap(), SubPref::Lang("dan".into()));
        assert_eq!(serde_json::from_str::<SubPref>("\"off\"").unwrap(), SubPref::Off);
    }
}
