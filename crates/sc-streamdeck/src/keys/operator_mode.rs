//! The operator mode key: shows the seat's operator mode; a press cycles or selects one.

use sc_telemetry_proto::v1::{ActorOperatorMode, TelemetryStreamResponse};
use serde_json::Value as Json;

use crate::keys::KeyInstance;
use crate::outbound::{DrainClass, KeyUpdate};
use crate::render::fit::{self, Slot};
use crate::render::font::Face as FontFace;
use crate::render::gauge::TextSize;
use crate::render::label;
use crate::render::svg::{Anchor, Svg, BEZEL};
use crate::render::{art, Layer};
use crate::style::{self, Face, FaceKind, Rgb, Role, Shade, Theme};
use crate::tick::RenderContext;

pub mod keys {
    pub const PRESS: &str = "om_press";
    pub const WORDS: &str = "om_words";
    pub const FRAME: &str = "om_frame";
    pub const TINT: &str = "om_tint";
    pub const COLOR: &str = "om_color";
    pub const VIEW: &str = "om_view";
    /// A .png of the user's own per mode, in place of the game's icon.
    pub const IMAGES: [&str; 9] = [
        "om_img_flight",
        "om_img_guns",
        "om_img_turret",
        "om_img_missile",
        "om_img_scan",
        "om_img_mining",
        "om_img_quantum",
        "om_img_refuel",
        "om_img_salvage",
    ];
}

/// The game's HUD icon for each mode, as rendered into the bundle.
const ICONS: [&str; 9] = [
    "imgs/sc/5-modes/v_set_flight_mode__icon_common_mode_scm_fly.png",
    "imgs/sc/5-modes/v_set_guns_mode__icon_common_mode_scm_gun.png",
    "imgs/sc/4-seat/v_enter_remote_turret__icon_common_turret.png",
    "imgs/sc/5-modes/missiles_mode__missile_bomb.png",
    "imgs/sc/5-modes/v_set_scan_mode__icon_common_mode_sca.png",
    "imgs/sc/5-modes/v_set_mining_mode__icon_common_mode_scm_min.png",
    "imgs/sc/5-modes/v_set_quantum_mode__quantum_travel.png",
    "imgs/sc/5-modes/v_set_refuel_mode__icon_services_ship2ship_refuel.png",
    "imgs/sc/5-modes/v_set_salvage_mode__icon_common_mode_scm_sal.png",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Unknown,
    Inactive,
    Flight,
    Combat,
    Turret,
    Missile,
    Scanning,
    Mining,
    Quantum,
    Refuel,
    Salvage,
}

impl Mode {
    fn of(value: i32) -> Self {
        match ActorOperatorMode::try_from(value) {
            Ok(ActorOperatorMode::Inactive) => Mode::Inactive,
            Ok(ActorOperatorMode::Flight) => Mode::Flight,
            Ok(ActorOperatorMode::Combat) => Mode::Combat,
            Ok(ActorOperatorMode::Turret) => Mode::Turret,
            Ok(ActorOperatorMode::Missile) => Mode::Missile,
            Ok(ActorOperatorMode::Scanning) => Mode::Scanning,
            Ok(ActorOperatorMode::Mining) => Mode::Mining,
            Ok(ActorOperatorMode::QuantumNavigation) => Mode::Quantum,
            Ok(ActorOperatorMode::Refuel) => Mode::Refuel,
            Ok(ActorOperatorMode::Salvage) => Mode::Salvage,
            Ok(ActorOperatorMode::Unspecified) | Err(_) => Mode::Unknown,
        }
    }

    fn short(self) -> &'static str {
        match self {
            Mode::Unknown => "---",
            Mode::Inactive => "OFF",
            Mode::Flight => "FLIGHT",
            Mode::Combat => "GUNS",
            Mode::Turret => "TURRET",
            Mode::Missile => "MSL",
            Mode::Scanning => "SCAN",
            Mode::Mining => "MINE",
            Mode::Quantum => "QT",
            Mode::Refuel => "FUEL",
            Mode::Salvage => "SALV",
        }
    }

    fn full(self) -> &'static str {
        match self {
            Mode::Unknown => "---",
            Mode::Inactive => "INACTIVE",
            Mode::Flight => "FLIGHT",
            Mode::Combat => "COMBAT",
            Mode::Turret => "TURRET",
            Mode::Missile => "MISSILES",
            Mode::Scanning => "SCANNING",
            Mode::Mining => "MINING",
            Mode::Quantum => "QUANTUM",
            Mode::Refuel => "REFUEL",
            Mode::Salvage => "SALVAGE",
        }
    }

    /// The mode's place in `ICONS` and `keys::IMAGES`; `None` for no mode.
    fn slot(self) -> Option<usize> {
        Some(match self {
            Mode::Unknown | Mode::Inactive => return None,
            Mode::Flight => 0,
            Mode::Combat => 1,
            Mode::Turret => 2,
            Mode::Missile => 3,
            Mode::Scanning => 4,
            Mode::Mining => 5,
            Mode::Quantum => 6,
            Mode::Refuel => 7,
            Mode::Salvage => 8,
        })
    }

    fn tone(self) -> Rgb {
        let theme = Theme::current();
        match self {
            Mode::Unknown | Mode::Inactive => theme.get(Role::Absent),
            Mode::Flight => theme.get(Role::Accent),
            Mode::Combat | Mode::Turret | Mode::Missile => theme.get(Role::Danger),
            Mode::Scanning => theme.get(Role::Charge),
            Mode::Mining | Mode::Salvage | Mode::Refuel => theme.get(Role::Caution),
            Mode::Quantum => theme.get(Role::Mode),
        }
    }
}

/// The seat's operator mode; `None` when the player is not seated or the mode is unmapped.
#[must_use]
pub fn reading(frame: &TelemetryStreamResponse) -> Option<Mode> {
    let value = frame.actor.as_ref()?.state.as_ref()?.operator_mode?;
    Some(Mode::of(value))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Press {
    #[default]
    Forward,
    Back,
    Set(&'static str),
}

impl Press {
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "forward" => Press::Forward,
            "back" => Press::Back,
            "flight" => Press::Set("v_set_flight_mode"),
            "guns" => Press::Set("v_set_guns_mode"),
            "scan" => Press::Set("v_set_scan_mode"),
            "mining" => Press::Set("v_set_mining_mode"),
            "quantum" => Press::Set("v_set_quantum_mode"),
            "salvage" => Press::Set("v_set_salvage_mode"),
            "refuel" => Press::Set("v_set_refuel_mode"),
            _ => return None,
        })
    }

    #[must_use]
    pub fn action(self) -> &'static str {
        match self {
            Press::Forward => "v_operator_mode_cycle_forward",
            Press::Back => "v_operator_mode_cycle_back",
            Press::Set(action) => action,
        }
    }
}

/// What the key shows for the mode: its name, its icon, or both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum View {
    #[default]
    Word,
    Icon,
    IconWord,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OperatorStyle {
    pub press: Press,
    pub view: View,
    pub full_words: bool,
    pub frame: bool,
    pub tint_by_mode: bool,
    pub colour: Rgb,
    pub label_show: bool,
    pub label_size: TextSize,
    pub label: String,
    pub label_color: Rgb,
    pub font: FontFace,
}

impl OperatorStyle {
    #[must_use]
    pub fn from_settings(settings: &Json) -> Self {
        use crate::render::gauge::keys as gauge_keys;
        Self {
            press: style::text(settings, keys::PRESS)
                .and_then(Press::parse)
                .unwrap_or_default(),
            view: match style::text(settings, keys::VIEW) {
                Some("icon") => View::Icon,
                Some("icon_word") => View::IconWord,
                _ => View::Word,
            },
            full_words: style::text(settings, keys::WORDS) == Some("full"),
            frame: style::flag(settings, keys::FRAME, true),
            tint_by_mode: style::flag(settings, keys::TINT, true),
            colour: style::color(settings, keys::COLOR, Shade::Role(Role::Accent)),
            label_show: style::flag(settings, gauge_keys::LABEL_SHOW, true),
            label_size: label::setting(settings),
            label: style::text(settings, gauge_keys::LABEL_TEXT)
                .unwrap_or("OPER")
                .to_owned(),
            label_color: style::color(settings, gauge_keys::LABEL_COLOR, Shade::Role(Role::Label)),
            font: style::text(settings, gauge_keys::VALUE_FONT)
                .and_then(FontFace::parse)
                .unwrap_or(FontFace::Condensed),
        }
    }

    fn colour(&self, mode: Mode) -> Rgb {
        let theme = Theme::current();
        match mode {
            Mode::Unknown | Mode::Inactive => theme.get(Role::Absent),
            _ if self.tint_by_mode => mode.tone(),
            _ => self.colour,
        }
    }
}

#[must_use]
pub fn render(
    context: &str,
    key: &KeyInstance,
    ctx: &RenderContext<'_>,
    already_showing: impl FnOnce(&str) -> bool,
) -> Option<KeyUpdate> {
    let style = OperatorStyle::from_settings(&key.settings);
    let face = Face::from_settings(&key.settings, ctx.dead, FaceKind::Drawn);
    let mode = ctx.frame.and_then(reading).unwrap_or(Mode::Unknown);
    let veil = ctx.veil();
    let icon = icon_of(&style, &key.settings, mode);

    let digest = format!(
        "om{mode:?}\u{1f}{icon:?}\u{1f}{:x}\u{1f}{}{}",
        style::hash_of(&style),
        face.digest(),
        crate::render::stale::Veil::digest(veil)
    );
    if already_showing(&digest) {
        return None;
    }

    let image = draw(&style, &face, mode, icon, veil).ok()?;
    Some(KeyUpdate::new(
        DrainClass::Gauge,
        digest,
        vec![sd_protocol::Outbound::set_image(context, image)],
    ))
}

/// The user's own image per mode, in `keys::IMAGES` order.
#[must_use]
pub fn images(settings: &Json) -> Vec<Option<String>> {
    keys::IMAGES
        .iter()
        .map(|key| style::text(settings, key).map(str::to_owned))
        .collect()
}

/// The icon a mode shows, and whether it is the user's own image; `None` in the word view.
fn icon_of<'a>(style: &OperatorStyle, settings: &'a Json, mode: Mode) -> Option<(&'a str, bool)> {
    if style.view == View::Word {
        return None;
    }
    let slot = mode.slot()?;
    style::text(settings, keys::IMAGES[slot])
        .map(|path| (path, true))
        .or(Some((ICONS[slot], false)))
}

const INSET: f32 = BEZEL + 8.0;
const WIDTH: f32 = 144.0 - 2.0 * INSET;
const BODY_TOP: f32 = INSET + 12.0;

/// Where the caption, icon and word go; a caption reaching below `BODY_TOP` pushes the rest down.
#[derive(Debug, PartialEq)]
struct Layout {
    caption: Option<label::Spot>,
    icon_top: f32,
    icon_size: f32,
    baseline: f32,
    largest: f32,
}

fn layout(style: &OperatorStyle, glyph: bool) -> Layout {
    let caption = (style.label_show && !style.label.is_empty())
        .then(|| label::Spot::fit(&style.label, style.label_size));
    let (icon_size, icon_top) = if style.view == View::IconWord {
        (66.0, 30.0)
    } else {
        (80.0, 36.0)
    };
    let (baseline, largest) = match (glyph, style.view) {
        (false, _) => (92.0, 40.0_f32),
        (true, View::IconWord) => (122.0, 20.0),
        (true, _) => (0.0, 0.0),
    };
    let extra = caption
        .as_ref()
        .map_or(0.0, |spot| spot.baseline - BODY_TOP);
    if extra <= 0.0 {
        return Layout {
            caption,
            icon_top,
            icon_size,
            baseline,
            largest,
        };
    }
    let (anchor, bottom) = (BODY_TOP, 144.0 - INSET);
    let k = (bottom - anchor - extra) / (bottom - anchor);
    let place = |y: f32| anchor + extra + (y - anchor) * k;
    Layout {
        caption,
        icon_top: place(icon_top),
        icon_size: icon_size * k,
        baseline: place(baseline),
        largest: largest * k,
    }
}

fn draw(
    style: &OperatorStyle,
    face: &Face,
    mode: Mode,
    icon: Option<(&str, bool)>,
    veil: Option<crate::render::stale::Veil>,
) -> Result<sd_protocol::ImageSource, crate::render::RenderError> {
    let colour = style.colour(mode);
    let halo = Some(face.color);
    let Layout {
        icon_top,
        icon_size,
        ..
    } = layout(style, true);
    let glyph = icon.and_then(|(path, own)| {
        let x = 72.0 - icon_size / 2.0;
        if own {
            let art = art::load_background(path)?;
            crate::render::trigger_face::place_art(&art, x, icon_top, icon_size).ok()
        } else {
            let art = art::load(path)?;
            crate::render::trigger_face::place_glyph(&art, colour, x, icon_top, icon_size).ok()
        }
    });

    let background = face.background.as_deref().and_then(art::load_background);
    let mut base = Svg::new();
    base.face(face, face.color);
    let beneath: Vec<Layer<'_>> = background
        .as_deref()
        .map(Layer::opaque)
        .into_iter()
        .collect();
    let base = base.finish().rasterise_layers(&beneath)?;
    let mut svg = Svg::new();

    if style.frame && !matches!(mode, Mode::Unknown | Mode::Inactive) {
        svg.border(3.0, colour, 0.85);
    }

    let Layout {
        caption,
        baseline,
        largest,
        ..
    } = layout(style, glyph.is_some());
    if let Some(spot) = caption {
        spot.draw_centred(&mut svg, style.label_color, halo);
    }

    let word = if style.full_words {
        mode.full()
    } else {
        mode.short()
    };
    let word = fit::fit_in(
        word,
        Slot::new(WIDTH, largest.max(1.0), 12.0),
        style.font,
        false,
    );
    if largest > 0.0 {
        svg.text_in(
            72.0,
            baseline,
            word.size,
            colour,
            Anchor::Middle,
            &word.text,
            halo,
            style.font,
            false,
        );
    }

    if face.tinted {
        svg.dead_tint_for(face);
    }

    let mut layers = vec![Layer::opaque(&base)];
    if let Some(glyph) = glyph.as_ref() {
        layers.push(Layer::opaque(glyph));
    }
    svg.finish().png_image_veiled(&layers, veil)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_telemetry_proto::v1::{ActorFrame, ActorState};
    use serde_json::json;

    use crate::tick::FlashPhase;

    fn frame(mode: Option<i32>) -> TelemetryStreamResponse {
        TelemetryStreamResponse {
            actor: Some(ActorFrame {
                state: Some(ActorState {
                    operator_mode: mode,
                    ..ActorState::default()
                }),
                ..ActorFrame::default()
            }),
            ..TelemetryStreamResponse::default()
        }
    }

    fn ctx(frame: Option<&TelemetryStreamResponse>) -> RenderContext<'_> {
        RenderContext {
            frame,
            phase: FlashPhase::at(0),
            stale: false,
            live: true,
            dead: false,
            tick: 0,
            must_draw: false,
        }
    }

    fn digest(frame: Option<&TelemetryStreamResponse>) -> String {
        let key = KeyInstance::new(crate::keys::OPERATOR_MODE, "DEVICE0", json!({}));
        render("k", &key, &ctx(frame), |_| false)
            .expect("paints")
            .digest
    }

    #[test]
    fn each_mode_reads_as_itself_and_an_unset_mode_is_unknown() {
        let mining = frame(Some(ActorOperatorMode::Mining as i32));
        assert!(digest(Some(&mining)).starts_with("omMining"));
        assert!(digest(Some(&frame(None))).starts_with("omUnknown"));
        assert!(digest(None).starts_with("omUnknown"));
    }

    #[test]
    fn an_ordinal_the_build_does_not_know_reads_unknown() {
        assert_eq!(Mode::of(99), Mode::Unknown);
    }

    #[test]
    fn every_action_a_press_can_fire_is_in_the_allowlist() {
        for text in [
            "forward", "back", "flight", "guns", "scan", "mining", "quantum", "salvage", "refuel",
        ] {
            let action = Press::parse(text).expect("a known press").action();
            assert!(
                crate::actions::known()
                    .iter()
                    .any(|known| known.name == action),
                "`{action}` is not in actions.toml"
            );
        }
        assert_eq!(Press::default().action(), "v_operator_mode_cycle_forward");
    }

    #[test]
    fn the_icon_view_names_the_game_icon_or_the_users_own_image() {
        let icon = OperatorStyle::from_settings(&json!({ "om_view": "icon" }));
        let word = OperatorStyle::from_settings(&json!({}));
        let own = json!({ "om_view": "icon", "om_img_mining": "C:/art/drill.png" });
        assert_eq!(icon_of(&word, &json!({}), Mode::Mining), None);
        assert_eq!(icon_of(&icon, &json!({}), Mode::Inactive), None);
        assert_eq!(
            icon_of(&icon, &json!({}), Mode::Mining),
            Some((ICONS[5], false))
        );
        assert_eq!(
            icon_of(&icon, &own, Mode::Mining),
            Some(("C:/art/drill.png", true))
        );
        assert_eq!(icon_of(&icon, &own, Mode::Salvage), Some((ICONS[8], false)));
    }

    #[test]
    fn every_game_icon_is_in_the_bundle() {
        let bundle = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(crate::BUNDLE_DIR);
        for icon in ICONS {
            assert!(bundle.join(icon).is_file(), "{icon} is not in the bundle");
        }
    }

    fn caption_size(settings: &Json) -> f32 {
        let style = OperatorStyle::from_settings(settings);
        layout(&style, false).caption.expect("a caption").size
    }

    #[test]
    fn operator_label_obeys_an_explicit_size() {
        for (size, nominal) in [("s", 16.0), ("m", 20.0), ("l", 26.0), ("xl", 32.0)] {
            let settings = json!({ "label_size": size, "label_text": "MODE" });
            assert_eq!(caption_size(&settings), nominal, "{size}");
        }
    }

    #[test]
    fn operator_auto_label_is_centred_on_the_spot_row() {
        let style = OperatorStyle::from_settings(&json!({}));
        let caption = layout(&style, false).caption.expect("a caption");
        assert_eq!(caption, label::Spot::fit("OPER", TextSize::Auto));
        assert_eq!(caption.size, label::STANDARD.0);
        let own = OperatorStyle::from_settings(&json!({ "label_text": "OPERATOR" }));
        assert_eq!(
            layout(&own, false).caption.expect("a caption").text,
            "OPERATOR"
        );
        let short = OperatorStyle::from_settings(&json!({ "label_text": "MODE" }));
        let caption = layout(&short, false).caption.expect("a caption");
        assert_eq!(caption.size, label::STANDARD.0);
        assert_eq!(caption.baseline, label::spot_baseline(label::STANDARD.0));
    }

    #[test]
    fn operator_label_off_keeps_the_body_in_place() {
        for (view, glyph, expected) in [
            ("", false, (36.0, 80.0, 92.0, 40.0)),
            ("icon", true, (36.0, 80.0, 0.0, 0.0)),
            ("icon_word", true, (30.0, 66.0, 122.0, 20.0)),
            ("icon_word", false, (30.0, 66.0, 92.0, 40.0)),
        ] {
            let shown = layout(
                &OperatorStyle::from_settings(&json!({ "om_view": view, "label_show": false })),
                glyph,
            );
            assert_eq!(
                (
                    shown.icon_top,
                    shown.icon_size,
                    shown.baseline,
                    shown.largest
                ),
                expected,
                "{view} {glyph}"
            );
        }
    }

    #[test]
    fn operator_label_clears_the_body() {
        for (view, size) in ["", "icon", "icon_word"]
            .into_iter()
            .flat_map(|view| [(view, ""), (view, "xl")])
        {
            let style =
                OperatorStyle::from_settings(&json!({ "om_view": view, "label_size": size }));
            for glyph in [false, true] {
                let shown = layout(&style, glyph);
                let caption = shown.caption.as_ref().expect("a caption");
                let caption_bottom = caption.baseline;
                assert!(
                    shown.icon_top >= caption_bottom,
                    "{view}: icon at {}",
                    shown.icon_top
                );
                assert!(shown.icon_top + shown.icon_size <= 144.0 - INSET, "{view}");
                if shown.largest > 0.0 {
                    let (top, bottom) = label::cap_box(shown.baseline, shown.largest);
                    assert!(top >= caption_bottom, "{view}: word at {top}");
                    assert!(bottom <= 144.0 - INSET, "{view}");
                }
            }
        }
    }
}
