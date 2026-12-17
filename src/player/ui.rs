//! The player's screens: the now-playing bar (bottom), the playlist panel
//! (right) and the Sound window (equalizer and the other sound settings).

use eframe::egui::{self, Color32, RichText};

use super::audio::{Player, Repeat, PRESETS};
use super::playlist::{Kind, Track};
use super::subs;

#[derive(Default)]
pub struct PlayerUi {
    pub show_playlist: bool,
    pub show_sound: bool,
    /// The visualizer is shown for music unless turned off here.
    pub hide_vis: bool,
    /// "Start over" was clicked: done at the next frame.
    start_over: bool,
    pub vis: super::vis::Vis,
    /// Seek-slider position while it is being dragged.
    seek_drag: Option<f64>,
}

/// What each file of the playing torrent looks like right now.
pub struct Files<'a> {
    /// Bytes downloaded, per file index.
    pub done: &'a [u64],
    /// File sizes, per file index.
    pub len: &'a [u64],
}

impl Files<'_> {
    pub fn complete(&self, f: usize) -> bool {
        matches!((self.done.get(f), self.len.get(f)), (Some(d), Some(l)) if d >= l)
    }
    /// How much of a still-downloading track is here (an archive track: all its volumes).
    pub fn track_percent(&self, t: &Track) -> Option<u64> {
        let parts = if t.parts.is_empty() { std::slice::from_ref(&t.file) } else { &t.parts[..] };
        let (d, l) = parts.iter().fold((0u64, 0u64), |(d, l), &f| (d + self.done.get(f).copied().unwrap_or(0), l + self.len.get(f).copied().unwrap_or(0)));
        (l > 0 && d < l).then(|| d * 100 / l)
    }
}

fn clock(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// The now-playing bar.
pub fn bar(ui: &mut egui::Ui, p: &mut Player, pu: &mut PlayerUi, files: &Files) {
    if std::mem::take(&mut pu.start_over) {
        p.start_over();
    }
    let complete = |f: usize| files.complete(f);
    let live = p.live.lock().unwrap().clone();
    let Some(track) = p.queue.current().cloned() else { return };
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui.button("⏮").on_hover_text("Previous (or back to the start)").clicked() {
            p.prev(&complete);
        }
        let play = if live.paused || live.idle { "▶" } else { "⏸" };
        // The bar's one main action: on Graphite a round button in the accent colour.
        let play = if crate::skin::is_graphite() {
            egui::Button::new(RichText::new(play).size(17.0).color(crate::skin::on_accent()))
                .fill(crate::skin::accent())
                .stroke(egui::Stroke::NONE)
                .corner_radius(15)
                .min_size(egui::vec2(30.0, 30.0))
        } else {
            egui::Button::new(RichText::new(play).size(18.0))
        };
        if ui.add(play).on_hover_text("Play / pause").clicked() {
            if live.idle {
                if let Some(pos) = p.queue.pos {
                    p.jump(pos, &complete);
                }
            } else {
                p.toggle_pause();
            }
        }
        if ui.button("⏭").on_hover_text("Next").clicked() {
            p.next(&complete);
        }
        ui.add_space(6.0);
        let title_w = (ui.available_width() * 0.28).clamp(120.0, 300.0);
        ui.vertical(|ui| {
            ui.set_width(title_w);
            // While streaming, mpv only knows the zt:// URL, whose last part is a number.
            let from_url = live.title.contains("zt://") || live.title.bytes().all(|c| c.is_ascii_digit());
            let title = if live.title.is_empty() || from_url { track.title.clone() } else { live.title.clone() };
            ui.add(egui::Label::new(RichText::new(title).strong()).truncate()).on_hover_text(&track.path);
            // Just carried on from a bookmark: say so, with a way back to the start.
            if let Some((at, _)) = p.resumed.filter(|(_, since)| since.elapsed().as_secs() < 12) {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("↻ resumed at {}", clock(at))).small().color(Color32::from_rgb(120, 190, 255)));
                    if ui.small_button("Start over").on_hover_text("Back to the beginning; the bookmark goes").clicked() {
                        pu.start_over = true;
                    }
                });
            }
            let mut sub = p.queue.torrent.clone();
            if !live.artist.is_empty() {
                sub = format!("{} · {sub}", live.artist);
            }
            if let Some(pc) = files.track_percent(&track) {
                sub = format!("streaming, {pc} % downloaded · {sub}");
            }
            ui.add(egui::Label::new(RichText::new(sub).small().weak()).truncate());
        });
        // Right-hand controls are laid out first (right to left), so they always
        // fit; the seek slider then takes whatever width is left.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("Close")
                .on_hover_text("Stop and close the video window\n(or in the video window: its close button, Esc or Q)")
                .clicked()
            {
                p.stop();
            }
            if ui.selectable_label(pu.show_playlist, "Playlist").clicked() {
                pu.show_playlist = !pu.show_playlist;
            }
            if ui.selectable_label(!pu.hide_vis, "Visualizer").on_hover_text("The music, drawn: spectrum, rings or swarm").clicked() {
                pu.hide_vis = !pu.hide_vis;
            }
            if ui.selectable_label(pu.show_sound, "Sound").on_hover_text("Equalizer and sound settings").clicked() {
                pu.show_sound = !pu.show_sound;
            }
            if track.kind == Kind::Video {
                tracks_menus(ui, p, &live.tracks, &complete);
            }
            ui.spacing_mut().slider_width = 70.0;
            let mut v = p.sound.volume;
            let vr = ui
                .scope(|ui| {
                    crate::skin::bright_sliders(ui);
                    ui.add(egui::Slider::new(&mut v, 0.0..=130.0).show_value(false))
                })
                .inner
                .on_hover_text(format!("Volume {v:.0} %"));
            if vr.changed() {
                p.sound.volume = v;
                p.apply_sound();
            }
            let (glyph, tip, next) = match p.queue.repeat {
                Repeat::Off => ("🔁", "Repeat: off", Repeat::All),
                Repeat::All => ("🔁", "Repeat: all", Repeat::One),
                Repeat::One => ("🔂", "Repeat: this track", Repeat::Off),
            };
            if ui.selectable_label(p.queue.repeat != Repeat::Off, glyph).on_hover_text(tip).clicked() {
                p.queue.repeat = next;
                p.requeue(&complete);
            }
            let shuffle = p.queue.shuffle;
            if ui.selectable_label(shuffle, "🔀").on_hover_text("Shuffle").clicked() {
                let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
                p.queue.set_shuffle(!shuffle, seed);
                p.requeue(&complete);
            }
            // Seek: the slider follows playback; a drag seeks once, when released.
            let dur = if live.duration > 0.0 { live.duration } else { track.duration.unwrap_or(0.0) };
            let mut t = pu.seek_drag.unwrap_or(live.time).min(dur.max(0.0));
            ui.label(RichText::new(clock(dur)).monospace().small());
            ui.spacing_mut().slider_width = (ui.available_width() - 48.0).max(60.0);
            let r = ui
                .scope(|ui| {
                    crate::skin::bright_sliders(ui);
                    ui.add_enabled(dur > 0.0, egui::Slider::new(&mut t, 0.0..=dur.max(0.001)).show_value(false))
                })
                .inner;
            if r.dragged() || r.changed() {
                pu.seek_drag = Some(t);
            }
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                p.seek(t);
                pu.seek_drag = None;
            }
            ui.label(RichText::new(clock(t)).monospace().small());
        });
    });
    if let Some(e) = live.error.as_ref().or(p.error.as_ref()) {
        ui.colored_label(Color32::LIGHT_RED, e);
    }
    ui.add_space(4.0);
}

/// A video's Subtitles menu (inside the file, from files beside it, off) and, when it
/// has more than one, its Audio menu (another language, a commentary).
fn tracks_menus(ui: &mut egui::Ui, p: &mut Player, tracks: &[subs::MediaTrack], complete: &dyn Fn(usize) -> bool) {
    let subs_list: Vec<&subs::MediaTrack> = tracks.iter().filter(|t| t.kind == "sub").collect();
    let audio_list: Vec<&subs::MediaTrack> = tracks.iter().filter(|t| t.kind == "audio").collect();
    let waiting = p.subs_waiting(complete);
    if audio_list.len() > 1 {
        let on = audio_list.iter().find(|t| t.selected).map(|t| subs::label(t)).unwrap_or_default();
        let mut pick = None;
        ui.menu_button("Audio", |ui| {
            for t in &audio_list {
                if ui.selectable_label(t.selected, subs::label(t)).clicked() {
                    pick = Some(t.id);
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text(format!("Sound track: {on}"));
        if let Some(id) = pick {
            p.choose_audio(id);
        }
    }
    if subs_list.is_empty() && waiting.is_empty() {
        ui.add_enabled(false, egui::Button::new("No subtitles"))
            .on_disabled_hover_text("This video has no subtitles inside it, and none came with it in the torrent");
        return;
    }
    let showing = subs_list.iter().find(|t| t.selected);
    let text = match showing {
        Some(t) => format!("Subtitles: {}", t.language().map(subs::lang_name).unwrap_or("on")),
        None => "Subtitles: off".to_string(),
    };
    // None = nothing clicked; Some(None) = Off; Some(Some(t)) = that track.
    let mut pick: Option<Option<subs::MediaTrack>> = None;
    ui.menu_button(text, |ui| {
        if ui.selectable_label(showing.is_none(), "Off").clicked() {
            pick = Some(None);
            ui.close();
        }
        for t in &subs_list {
            if ui.selectable_label(t.selected, subs::label(t)).clicked() {
                pick = Some(Some((*t).clone()));
                ui.close();
            }
        }
        for w in &waiting {
            ui.label(RichText::new(format!("{w} — still downloading, appears here when it is in")).small().weak());
        }
        ui.separator();
        ui.label(RichText::new("Your choice carries on to the next videos.\nIn the video window, J switches subtitles.").small().weak());
    })
    .response
    .on_hover_text("Choose the subtitles: the ones inside the video, and any that came with it in the torrent");
    if let Some(choice) = pick {
        p.choose_subtitle(choice.as_ref());
    }
}

/// The playlist panel: click to play, drag to reorder.
pub fn playlist(ui: &mut egui::Ui, p: &mut Player, files: &Files) {
    let complete = |f: usize| files.complete(f);
    let total: f64 = p.queue.order.iter().filter_map(|&i| p.queue.tracks[i].duration).sum();
    ui.add_space(6.0);
    ui.strong("Playlist");
    ui.label(
        RichText::new(format!(
            "{} · {} tracks{}",
            p.queue.torrent,
            p.queue.order.len(),
            if total > 0.0 { format!(" · {}", clock(total)) } else { String::new() }
        ))
        .small()
        .weak(),
    );
    ui.separator();
    let mut play = None;
    let mut moved: Option<(usize, usize)> = None;
    let mut remove = None;
    egui::ScrollArea::vertical().show(ui, |ui| {
        for (pos, &ti) in p.queue.order.iter().enumerate() {
            let t = &p.queue.tracks[ti];
            let current = p.queue.pos == Some(pos);
            let id = egui::Id::new(("zt-pl", pos));
            let row = ui.dnd_drag_source(id, pos, |ui| {
                ui.horizontal(|ui| {
                    ui.set_width(ui.available_width());
                    // Right side first, then the number and the title in what is left, the
                    // title cut at its END. Laid out the other way round a long title made
                    // the row wider than the panel, and the panel (pinned to the window's
                    // right edge) cut off the START: the track number and first words.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !current && ui.small_button("x").on_hover_text("Remove from the playlist").clicked() {
                            remove = Some(pos);
                        }
                        if let Some(pc) = files.track_percent(t) {
                            ui.label(RichText::new(format!("{pc} %")).small().color(Color32::from_rgb(230, 190, 80)))
                                .on_hover_text("still downloading: plays as a stream");
                        }
                        if let Some(d) = t.duration {
                            ui.label(RichText::new(clock(d)).small().weak().monospace());
                        }
                        if let Some(at) = p.marks.get(&super::bookmark::key(&p.queue.hash, &t.path)) {
                            ui.label(RichText::new(format!("↻ {}", clock(at))).small().color(Color32::from_rgb(120, 190, 255)))
                                .on_hover_text("Bookmarked: carries on here");
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let n = RichText::new(format!("{:>2}", pos + 1)).monospace().weak();
                            ui.label(if current { RichText::new("▶").color(Color32::from_rgb(90, 200, 120)) } else { n });
                            let title = if current { RichText::new(&t.title).strong() } else { RichText::new(&t.title) };
                            ui.add(egui::Label::new(title).truncate()).on_hover_text(format!("{}
{}", t.title, t.path));
                        });
                    });
                });
            });
            let resp = row.response.interact(egui::Sense::click());
            if current {
                ui.painter().rect_stroke(resp.rect, 4.0, egui::Stroke::new(1.0, Color32::from_rgb(90, 200, 120)), egui::StrokeKind::Inside);
            }
            if resp.double_clicked() || resp.clicked() {
                play = Some(pos);
            }
            if let Some(from) = resp.dnd_release_payload::<usize>() {
                moved = Some((*from, pos));
            }
        }
    });
    if let Some(at) = remove {
        p.queue.remove(at);
        p.requeue(&complete);
    } else if let Some((from, to)) = moved {
        p.queue.move_item(from, to);
        p.requeue(&complete);
    } else if let Some(pos) = play {
        p.jump(pos, &complete);
    }
}

/// The Sound window: the 10-band equalizer as a picture to drag (the music behind it, as
/// it will sound), its presets, and the other sound settings.
pub fn sound(ctx: &egui::Context, p: &mut Player, open: &mut bool, levels: Option<&super::vis::Levels>, theme: super::vis::Theme) {
    let mut apply = false;
    egui::Window::new("Sound").open(open).resizable(false).default_width(580.0).show(ctx, |ui| {
        let edit = super::vis::eq_graph(ui, &mut p.sound.eq, levels, theme, 236.0);
        // The picture follows the mouse at once; the sound changes when the mouse lets go
        // (re-building mpv's filter chain on every pixel of a drag would stutter).
        let moved = egui::Id::new("zt-eq-moved");
        if edit.changed {
            p.sound.preset = "Custom".into();
            ui.data_mut(|d| d.insert_temp(moved, true));
        }
        if edit.commit && ui.data_mut(|d| d.remove_temp::<bool>(moved)).unwrap_or(false) {
            apply = true;
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Preset");
            egui::ComboBox::from_id_salt("zt-eq-preset").selected_text(p.sound.preset.clone()).show_ui(ui, |ui| {
                for (name, gains) in PRESETS {
                    if ui.selectable_label(p.sound.preset == name, name).clicked() {
                        p.sound.preset = name.to_string();
                        p.sound.eq = gains;
                        apply = true;
                    }
                }
            });
            if ui.small_button("Reset").clicked() {
                p.sound.eq = [0.0; 10];
                p.sound.preset = "Flat".into();
                apply = true;
            }
        });
        ui.label(
            RichText::new(
                "Drag a point up or down, or drag across the bands to draw a curve; double-click a band to set it flat. \
                 The bars are the music as it will sound, the thin line is how it was before the equalizer.",
            )
            .small()
            .weak(),
        );
        ui.separator();
        egui::Grid::new("zt-sound").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            ui.label("Even out loudness");
            apply |= ui.checkbox(&mut p.sound.normalize, "loud and quiet tracks play at the same level").changed();
            ui.end_row();
            ui.label("ReplayGain");
            ui.horizontal(|ui| {
                for (v, l) in [("no", "off"), ("track", "per track"), ("album", "per album")] {
                    if ui.selectable_label(p.sound.replaygain == v, l).clicked() {
                        p.sound.replaygain = v.into();
                        apply = true;
                    }
                }
            });
            ui.end_row();
            ui.label("");
            apply |= ui
                .add_enabled(p.sound.replaygain == "track", egui::Checkbox::new(&mut p.sound.measure, "measure tracks that have no ReplayGain tags"))
                .on_hover_text(
                    "ZenTorrent measures how loud such a track is (EBU R128) and plays it at the same level as tagged ones. \
                     A track is measured the first time it is queued, so the very first play of a track is still as recorded. \
                     Nothing in the file is changed.",
                )
                .changed();
            ui.end_row();
            ui.label("Track changes");
            apply |= ui
                .checkbox(&mut p.sound.lead_in, "the equalizer carries on across tracks (FLAC, WAV)")
                .on_hover_text(
                    "Without this, the equalizer starts every track from nothing, which is a small click at the change in \
                     continuous music (live albums, mixes). With it, the next track is prepared with the last second of the \
                     one before, which only the equalizer hears. Lossless files of the same format only; MP3 and AAC change \
                     tracks as before. Not yet tried on Windows: if a second of the previous track is heard again at a \
                     change, turn this off.",
                )
                .changed();
            ui.end_row();
            ui.label("Headphones");
            apply |= ui.checkbox(&mut p.sound.crossfeed, "crossfeed (less tiring hard-panned stereo)").changed();
            ui.end_row();
            ui.label("Stereo width");
            let r = ui.add(egui::Slider::new(&mut p.sound.width, 0.0..=2.5).step_by(0.05).custom_formatter(|v, _| {
                if (v - 1.0).abs() < 0.01 { "as recorded".into() } else if v < 0.01 { "mono".into() } else { format!("{v:.2}×") }
            }));
            apply |= r.drag_stopped() || (r.changed() && !r.dragged());
            ui.end_row();
            ui.label("Speed");
            let r = ui.add(egui::Slider::new(&mut p.sound.speed, 0.5..=2.0).step_by(0.05).suffix("×").text("pitch stays the same"));
            apply |= r.drag_stopped() || (r.changed() && !r.dragged());
            ui.end_row();
        });
    });
    if apply {
        p.apply_sound();
    }
}
