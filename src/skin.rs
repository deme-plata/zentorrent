//! Skins and see-through backgrounds (Settings → Look).
//!
//! A skin is a whole egui colour set. "Transparency":
//! * Linux (and macOS): only the backgrounds turn see-through, text and buttons stay solid
//!   (the window asks for an alpha channel; needs a desktop with a compositor).
//! * Windows: the whole window (a layered window's opacity). Measured 2026-10-30 on Viktor's
//!   PC: DirectX 12 through DirectComposition (`DxgiFromVisual`) draws the see-through
//!   backgrounds over the pale surface Windows keeps behind every window — removing that
//!   surface (WS_EX_NOREDIRECTIONBITMAP) is only possible when the window is made, and
//!   egui-winit does not offer it. A layered window over `DxgiFromVisual` does fade.
//!
//! The window must open that way, so turning it on takes one restart; after that the slider
//! works live. Saved in prefs as "look".

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;

use eframe::egui::{self, Color32, Stroke};
use serde_json::json;

#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub skin: String,
    /// How see-through the backgrounds are, 0–70 %.
    pub transparency: u8,
}

/// Only the backgrounds fade (not on Windows: there the whole window does).
pub const PANEL_GLASS: bool = !cfg!(windows);

/// Past half, a whole see-through window is hard to read.
pub const MAX_TRANSPARENCY: u8 = if PANEL_GLASS { 70 } else { 50 };

fn alpha(transparency: u8) -> u8 {
    255 - (transparency.min(MAX_TRANSPARENCY) as u32 * 255 / 100) as u8
}

/// Windows: keep the whole window at the chosen opacity (each frame; cheap when unchanged).
pub fn apply_window_alpha(look: &Look) {
    #[cfg(windows)]
    if see_through_window() {
        crate::tray::set_opacity(alpha(look.transparency));
    }
    #[cfg(not(windows))]
    let _ = look;
}

pub struct Skin {
    pub id: &'static str,
    pub name: &'static str,
    /// Panels, the darkest wells (inputs, code), buttons, buttons under the mouse, the accent, text.
    panel: [u8; 3],
    well: [u8; 3],
    widget: [u8; 3],
    hover: [u8; 3],
    accent: [u8; 3],
    text: [u8; 3],
}

const fn skin(id: &'static str, name: &'static str, panel: [u8; 3], well: [u8; 3], widget: [u8; 3], hover: [u8; 3], accent: [u8; 3], text: [u8; 3]) -> Skin {
    Skin { id, name, panel, well, widget, hover, accent, text }
}

/// The colours of the quillon.xyz look ("claw nuance", 2026-12-13): neutral graphite inks,
/// faint grey hairlines between areas, one warm coral for "you are here" and the main
/// action, sea green beside it, and the gold of the title.
pub mod pal {
    use eframe::egui::Color32;
    /// The deepest: the page, wells, screens.
    pub const INK0: Color32 = Color32::from_rgb(12, 12, 15);
    /// A recessed band (the top bar, the sidebar).
    pub const INK1: Color32 = Color32::from_rgb(17, 17, 20);
    /// A surface.
    pub const INK2: Color32 = Color32::from_rgb(23, 23, 26);
    /// A raised surface.
    pub const INK3: Color32 = Color32::from_rgb(31, 31, 35);
    /// Hairlines: between areas, and under the mouse or on raised things.
    pub const LINE: Color32 = Color32::from_rgba_unmultiplied_const(154, 154, 162, 41);
    pub const LINE2: Color32 = Color32::from_rgba_unmultiplied_const(188, 188, 196, 61);
    pub const CORAL: Color32 = Color32::from_rgb(245, 101, 74);
    pub const SEA: Color32 = Color32::from_rgb(79, 200, 174);
    pub const GOLD1: Color32 = Color32::from_rgb(255, 240, 201);
    pub const GOLD2: Color32 = Color32::from_rgb(220, 187, 120);
    pub const GOLD3: Color32 = Color32::from_rgb(143, 111, 58);
    pub const TEXT: Color32 = Color32::from_rgb(246, 241, 231);
    pub const SOFT: Color32 = Color32::from_rgb(194, 187, 174);
    pub const MUTE: Color32 = Color32::from_rgb(150, 143, 131);
}

/// The look of a copy whose owner never chose one.
pub const DEFAULT_SKIN: &str = "graphite";

/// Graphite is the quillon.xyz look and the default since 0.10.30. Midnight is egui's own
/// dark look, ZenTorrent's look until then.
pub const SKINS: &[Skin] = &[
    skin("graphite", "Graphite", [23, 23, 26], [12, 12, 15], [38, 38, 43], [50, 50, 56], [245, 101, 74], [226, 221, 210]),
    skin("midnight", "Midnight", [27, 27, 27], [10, 10, 10], [60, 60, 60], [70, 70, 70], [90, 170, 255], [180, 180, 180]),
    skin("nord", "Nord", [46, 52, 64], [36, 41, 51], [67, 76, 94], [76, 86, 106], [136, 192, 208], [216, 222, 233]),
    skin("dracula", "Dracula", [40, 42, 54], [30, 31, 41], [68, 71, 90], [98, 114, 164], [189, 147, 249], [248, 248, 242]),
    skin("solarized", "Solarized", [0, 43, 54], [0, 33, 43], [7, 54, 66], [38, 74, 84], [38, 139, 210], [147, 161, 161]),
    skin("forest", "Forest", [28, 38, 30], [18, 26, 20], [44, 60, 46], [58, 80, 60], [130, 205, 120], [205, 218, 198]),
    skin("ember", "Ember", [36, 26, 24], [22, 15, 13], [62, 41, 35], [86, 56, 45], [255, 145, 60], [232, 212, 202]),
    skin("synthwave", "Synthwave", [34, 20, 50], [22, 12, 34], [58, 34, 84], [84, 50, 120], [255, 90, 205], [240, 222, 255]),
    skin("oled", "OLED black", [0, 0, 0], [0, 0, 0], [32, 32, 32], [48, 48, 48], [80, 160, 255], [210, 210, 210]),
];

fn c(x: [u8; 3]) -> Color32 {
    Color32::from_rgb(x[0], x[1], x[2])
}

/// `a` moved `t` of the way to `b`.
fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> Color32 {
    let m = |i: usize| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t).round() as u8;
    Color32::from_rgb(m(0), m(1), m(2))
}

fn with_alpha(col: Color32, a: u8) -> Color32 {
    let [r, g, b, _] = col.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

impl Skin {
    /// The skin's own colours for its button in Settings: (background, accent).
    pub fn swatch(&self) -> (Color32, Color32) {
        (c(self.panel), c(self.accent))
    }
}

/// Graphite: more than six colours make this look. Surfaces sit on a darker page, every
/// button and box has a hairline round it, windows cast a deep soft shadow, and coral is
/// kept for two things only: where you are, and what you are pressing.
fn graphite(v: &mut egui::Visuals) {
    use pal::*;
    let rgb = Color32::from_rgb;
    // The two hairlines as they look over a surface, made solid (strokes over see-through
    // panels would otherwise change with what is behind the window).
    let (hair, hair2) = (rgb(44, 44, 49), rgb(63, 63, 69));
    v.panel_fill = INK2;
    v.window_fill = rgb(27, 27, 31);
    v.extreme_bg_color = INK0;
    v.code_bg_color = INK1;
    v.faint_bg_color = rgb(28, 28, 32);
    v.window_stroke = Stroke::new(1.0, hair2);
    v.window_corner_radius = egui::CornerRadius::same(10);
    v.menu_corner_radius = egui::CornerRadius::same(8);
    v.window_shadow = egui::Shadow { offset: [0, 14], blur: 36, spread: 0, color: Color32::from_black_alpha(150) };
    v.popup_shadow = egui::Shadow { offset: [0, 8], blur: 22, spread: 0, color: Color32::from_black_alpha(130) };
    v.hyperlink_color = SEA;
    v.warn_fg_color = GOLD2;
    v.error_fg_color = rgb(255, 122, 104);
    // "You are here" is a soft warm tint (coral, a fifth of the way into the surface), not a
    // block of colour: the page has many chosen things at once.
    v.selection.bg_fill = rgb(72, 40, 37);
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.slider_trailing_fill = true;
    let round = egui::CornerRadius::same(4); // more, and an empty checkbox looks like a round radio button
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = INK2;
    w.noninteractive.weak_bg_fill = INK2;
    w.noninteractive.bg_stroke = Stroke::new(1.0, hair);
    w.noninteractive.fg_stroke = Stroke::new(1.0, SOFT);
    w.inactive.bg_fill = rgb(38, 38, 43);
    w.inactive.weak_bg_fill = rgb(34, 34, 39);
    w.inactive.bg_stroke = Stroke::new(1.0, hair2);
    w.inactive.fg_stroke = Stroke::new(1.0, rgb(226, 221, 210));
    w.hovered.bg_fill = rgb(50, 50, 56);
    w.hovered.weak_bg_fill = rgb(46, 46, 52);
    w.hovered.bg_stroke = Stroke::new(1.0, rgb(120, 120, 128));
    w.hovered.fg_stroke = Stroke::new(1.5, TEXT);
    w.active.bg_fill = rgb(124, 60, 49);
    w.active.weak_bg_fill = rgb(124, 60, 49);
    w.active.bg_stroke = Stroke::new(1.0, CORAL);
    w.active.fg_stroke = Stroke::new(2.0, Color32::WHITE);
    w.open.bg_fill = rgb(44, 44, 50);
    w.open.weak_bg_fill = rgb(44, 44, 50);
    w.open.bg_stroke = Stroke::new(1.0, hair2);
    w.open.fg_stroke = Stroke::new(1.0, TEXT);
    for x in [&mut w.noninteractive, &mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
        x.corner_radius = round;
    }
}

/// The accent of the look in use (as 0xRRGGBB) and whether that look is Graphite: a few
/// widgets drawn by hand (the tabs, the play button, the title) ask for them.
static ACCENT: AtomicU32 = AtomicU32::new(0x5A_AA_FF);
static GRAPHITE: AtomicBool = AtomicBool::new(false);

/// Put `look` on the window. Every look is a dark one, so egui is told to stay dark: it
/// follows the system otherwise, and on a Windows PC in light mode it dropped the look for
/// its own light colours one frame later (seen 2026-12-17: white boxes on dark panels).
pub fn apply(ctx: &egui::Context, look: &Look) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals(look));
    let [r, g, b] = SKINS.iter().find(|s| s.id == look.skin).map_or([90, 170, 255], |s| s.accent);
    ACCENT.store(u32::from_be_bytes([0, r, g, b]), Ordering::Relaxed);
    GRAPHITE.store(look.skin == "graphite", Ordering::Relaxed);
}

pub fn accent() -> Color32 {
    let [_, r, g, b] = ACCENT.load(Ordering::Relaxed).to_be_bytes();
    Color32::from_rgb(r, g, b)
}

/// Text that reads on top of the accent: dark on a bright accent, light on a dark one.
pub fn on_accent() -> Color32 {
    let a = accent();
    if 0.299 * a.r() as f32 + 0.587 * a.g() as f32 + 0.114 * a.b() as f32 > 140.0 { pal::INK0 } else { Color32::WHITE }
}

pub fn is_graphite() -> bool {
    GRAPHITE.load(Ordering::Relaxed)
}

/// The app's name in the top bar: gold on Graphite, as on quillon.xyz.
pub fn title(text: &str) -> egui::RichText {
    let t = egui::RichText::new(text).heading();
    if is_graphite() { t.color(pal::GOLD2) } else { t }
}

/// The one main action of a screen: filled with the accent on Graphite.
pub fn primary(text: &str) -> egui::Button<'static> {
    if is_graphite() {
        egui::Button::new(egui::RichText::new(text.to_string()).color(on_accent()).strong()).fill(accent()).stroke(Stroke::NONE)
    } else {
        egui::Button::new(text.to_string())
    }
}

/// On Graphite, sliders in this `ui` fill their travelled part with a clear coral (the
/// soft "chosen" tint would hardly show on a thin rail): the seek bar and the volume.
pub fn bright_sliders(ui: &mut egui::Ui) {
    if is_graphite() {
        ui.visuals_mut().selection.bg_fill = Color32::from_rgb(168, 74, 57);
    }
}

/// The frame of a bar along an edge (top bar, sidebar, player): on Graphite a recessed
/// band, a shade darker than the surface beside it. As see-through as the panels are.
pub fn band(ui: &egui::Ui) -> egui::Frame {
    let frame = egui::Frame::side_top_panel(ui.style());
    if is_graphite() { frame.fill(with_alpha(pal::INK1, ui.visuals().panel_fill.a())) } else { frame }
}

pub fn visuals(look: &Look) -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    if look.skin == "graphite" {
        graphite(&mut v);
    } else if let Some(s) = SKINS.iter().find(|s| s.id == look.skin && s.id != "midnight") {
        v.panel_fill = c(s.panel);
        v.window_fill = c(s.panel);
        v.extreme_bg_color = c(s.well);
        v.code_bg_color = c(s.well);
        v.faint_bg_color = mix(s.panel, s.widget, 0.3);
        v.window_stroke = Stroke::new(1.0, c(s.widget));
        v.hyperlink_color = c(s.accent);
        v.selection.bg_fill = mix(s.panel, s.accent, 0.45);
        v.selection.stroke = Stroke::new(1.0, c(s.text));
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = c(s.panel);
        w.noninteractive.weak_bg_fill = c(s.panel);
        w.noninteractive.bg_stroke = Stroke::new(1.0, c(s.widget));
        w.noninteractive.fg_stroke = Stroke::new(1.0, mix(s.panel, s.text, 0.8));
        w.inactive.bg_fill = c(s.widget);
        w.inactive.weak_bg_fill = c(s.widget);
        w.inactive.fg_stroke = Stroke::new(1.0, c(s.text));
        w.hovered.bg_fill = c(s.hover);
        w.hovered.weak_bg_fill = c(s.hover);
        w.hovered.bg_stroke = Stroke::new(1.0, c(s.accent));
        w.hovered.fg_stroke = Stroke::new(1.5, mix(s.text, [255, 255, 255], 0.5));
        w.active.bg_fill = mix(s.hover, s.accent, 0.5);
        w.active.weak_bg_fill = mix(s.hover, s.accent, 0.5);
        w.active.bg_stroke = Stroke::new(1.0, c(s.accent));
        w.active.fg_stroke = Stroke::new(2.0, Color32::WHITE);
        w.open.bg_fill = c(s.hover);
        w.open.weak_bg_fill = c(s.hover);
        w.open.fg_stroke = Stroke::new(1.0, c(s.text));
    }
    if look.transparency > 0 && PANEL_GLASS {
        let a = alpha(look.transparency);
        v.panel_fill = with_alpha(v.panel_fill, a);
        v.faint_bg_color = with_alpha(v.faint_bg_color, a);
        // Text boxes a little more solid; menus and dialogs stay readable over anything.
        v.extreme_bg_color = with_alpha(v.extreme_bg_color, a.saturating_add(40));
        v.window_fill = with_alpha(v.window_fill, a.max(225));
    }
    v
}

pub fn load() -> Look {
    let v = crate::pref("look").unwrap_or_default();
    let skin = v["skin"].as_str().filter(|s| SKINS.iter().any(|k| k.id == *s)).unwrap_or(DEFAULT_SKIN);
    Look { skin: skin.into(), transparency: v["transparency"].as_u64().unwrap_or(0).min(MAX_TRANSPARENCY as u64) as u8 }
}

pub fn save(look: &Look) {
    crate::set_pref("look", json!({ "skin": look.skin, "transparency": look.transparency }));
}

static SEE_THROUGH: OnceLock<bool> = OnceLock::new();

/// At start: does the window open see-through (Transparency above 0)?
pub fn open_see_through() -> bool {
    *SEE_THROUGH.get_or_init(|| load().transparency > 0)
}

/// Is the window that opened see-through?
pub fn see_through_window() -> bool {
    SEE_THROUGH.get().copied().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midnight_is_the_old_look_and_skins_differ() {
        let midnight = visuals(&Look { skin: "midnight".into(), transparency: 0 });
        assert_eq!(midnight.panel_fill, egui::Visuals::dark().panel_fill);
        let nord = visuals(&Look { skin: "nord".into(), transparency: 0 });
        assert_eq!(nord.panel_fill, Color32::from_rgb(46, 52, 64));
        assert_eq!(nord.hyperlink_color, Color32::from_rgb(136, 192, 208));
        let ids: std::collections::HashSet<_> = SKINS.iter().map(|s| s.id).collect();
        assert_eq!(ids.len(), SKINS.len(), "ids are unique");
    }

    /// Graphite carries the quillon.xyz stylesheet's own values (quillon-claw-nuance-v1.css).
    #[test]
    fn graphite_is_the_quillon_look_and_the_default() {
        assert!(SKINS.iter().any(|s| s.id == DEFAULT_SKIN));
        let g = visuals(&Look { skin: "graphite".into(), transparency: 0 });
        assert_eq!(g.panel_fill, Color32::from_rgb(0x17, 0x17, 0x1a), "--qc-ink-2, a surface");
        assert_eq!(g.extreme_bg_color, Color32::from_rgb(0x0c, 0x0c, 0x0f), "--qc-ink-0, the page");
        assert_eq!(g.widgets.active.bg_stroke.color, Color32::from_rgb(0xf5, 0x65, 0x4a), "--qc-coral");
        assert_eq!(g.hyperlink_color, Color32::from_rgb(0x4f, 0xc8, 0xae), "--qc-sea");
        assert_ne!(g.widgets.inactive.bg_stroke, Stroke::NONE, "a hairline round every button");
        // The hairline constant is the stylesheet's rgba(154,154,162,0.16).
        assert_eq!(pal::LINE.to_srgba_unmultiplied()[3], 41);
        // See-through still works on it.
        let glass = visuals(&Look { skin: "graphite".into(), transparency: 40 });
        assert_eq!(glass.panel_fill.to_srgba_unmultiplied()[3], if PANEL_GLASS { 153 } else { 255 });
    }

    /// A PC in light mode says so in its first frame: the look must survive it.
    #[test]
    fn a_light_mode_pc_keeps_the_look() {
        let ctx = egui::Context::default();
        let look = Look { skin: "graphite".into(), transparency: 0 };
        apply(&ctx, &look);
        let light = egui::RawInput { system_theme: Some(egui::Theme::Light), ..Default::default() };
        let mut seen = None;
        for _ in 0..2 {
            let _ = ctx.run_ui(light.clone(), |ui| seen = Some(ui.visuals().clone()));
        }
        assert_eq!(seen.unwrap().extreme_bg_color, visuals(&look).extreme_bg_color);
    }

    #[test]
    fn transparency_touches_backgrounds_only() {
        if !PANEL_GLASS {
            return; // Windows fades the whole window instead
        }
        let solid = visuals(&Look { skin: "dracula".into(), transparency: 0 });
        let glass = visuals(&Look { skin: "dracula".into(), transparency: 40 });
        assert_eq!(solid.panel_fill.a(), 255);
        assert_eq!(glass.panel_fill.to_srgba_unmultiplied()[3], 153, "40 % see-through");
        assert!(glass.window_fill.a() >= 225, "menus stay readable");
        assert_eq!(glass.widgets.inactive.fg_stroke, solid.widgets.inactive.fg_stroke, "text stays solid");
        let most = visuals(&Look { skin: "dracula".into(), transparency: 100 });
        assert_eq!(most.panel_fill.to_srgba_unmultiplied()[3], 77, "capped at 70 %");
    }
}
