//! The trigger key: fires one allowlisted action per press, or after a hold if destructive.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use parking_lot::Mutex;
use sc_telemetry_client::trigger_game_action;
use sc_telemetry_proto::v1::TriggerGameActionStatus;
use sd_protocol::{ImageSource, Outbound, Settings};
// Paused-clock tests move the render tick and these timestamps together.
use sc_telemetry_client::Link;
use tokio::time::{Duration, Instant};

use crate::deck::DeckHandle;
use crate::keys::KeyInstance;
use crate::outbound::COMPOSITED;
use crate::outbound::{DrainClass, KeyUpdate, Outbox};
use crate::render::art;
use crate::render::hold::{self, Overlay};
use crate::render::stale::Veil;
use crate::render::trigger_face::{keys as face_keys, IconStyle, TriggerFace, TriggerStyle};
use crate::style::{Face, FaceKind, Role, Shade, Theme};
use crate::tick::RenderContext;

/// Start of the adaptive coalescing window: the server's default `trigger_debounce_ms`.
pub const DEFAULT_WINDOW: Duration = Duration::from_millis(200);

pub const MAX_WINDOW: Duration = Duration::from_millis(2_000);

pub const WIDEN_MARGIN: Duration = Duration::from_millis(100);

pub const QUIET_PERIOD: Duration = Duration::from_secs(10);

pub const RPC_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a destructive action is held before it fires; a whole number of [`crate::tick::TICK`]s.
pub const HOLD_DURATION: Duration = Duration::from_millis(1_500);

mod assets {
    include!(concat!(env!("OUT_DIR"), "/action_assets.rs"));
}

pub use assets::{ActionAsset, ACTION_ASSETS};

#[must_use]
pub fn asset(action: &str) -> Option<&'static ActionAsset> {
    ACTION_ASSETS.iter().find(|entry| entry.action == action)
}

/// The glyph colour when the key sets none.
pub(crate) fn trigger_default(action: &str, settings: &Settings) -> Shade {
    if let Some(role) = crate::style::text(settings, face_keys::ICON_ROLE).and_then(Role::from_name)
    {
        return Shade::Role(role);
    }
    if asset(action).is_some_and(|entry| entry.danger) {
        return Shade::Role(Role::Danger);
    }
    Shade::Role(Role::Accent)
}

#[must_use]
pub fn holds_by_default(action: &str) -> bool {
    asset(action).is_some_and(|entry| entry.hold_to_confirm)
}

#[must_use]
pub fn requires_hold(action: &str, settings: &Settings) -> bool {
    crate::settings::hold_to_confirm(settings).unwrap_or_else(|| holds_by_default(action))
}

fn icon_art(action: &str) -> Option<art::Art> {
    art::load(&icon_path(action)?)
}

fn icon_path(action: &str) -> Option<String> {
    let declared = format!("{}.png", asset(action)?.icon);
    if art::load(&declared).is_some() {
        return Some(declared);
    }
    Some(format!("imgs/fallback/{action}.png"))
}

pub fn render(
    context: &str,
    key: &KeyInstance,
    ctx: &RenderContext<'_>,
    press: Option<u8>,
    composited: impl FnOnce() -> bool,
    already_showing: impl FnOnce(&str) -> bool,
) -> Option<KeyUpdate> {
    let action = crate::settings::action_name(&key.settings)?;
    let style = TriggerStyle::from_settings(
        &key.settings,
        &Theme::current(),
        trigger_default(action, &key.settings),
    );
    let face = Face::from_settings(&key.settings, ctx.dead, FaceKind::Art);
    let custom = crate::style::text(&key.settings, face_keys::ICON_IMAGE);
    let press = press.filter(|_| !style.uses_app_check());
    let veil = ctx.veil();
    let composite = style.is_drawn()
        || face.needs_compositing()
        || press.is_some()
        || custom.is_some()
        || veil.is_some()
        || ctx.must_draw;

    if !composite {
        if style.icon == IconStyle::App {
            return composited().then(|| {
                KeyUpdate::new(
                    DrainClass::Gauge,
                    hold::CLEARED,
                    vec![Outbound::set_image(context, ImageSource::Clear)],
                )
            });
        }
        let path = icon_path(action)?;
        let digest = format!("{COMPOSITED}art:{path}");
        if already_showing(&digest) {
            return None;
        }
        return Some(KeyUpdate::new(
            DrainClass::Gauge,
            digest,
            vec![Outbound::set_image(context, ImageSource::Path(path))],
        ));
    }

    let path = custom.map_or_else(|| icon_path(action), |custom| Some(custom.to_owned()));
    let label = crate::style::text(&key.settings, crate::render::gauge::keys::LABEL_TEXT)
        .or_else(|| asset(action).map(|asset| asset.label))
        .unwrap_or(action);
    let digest = format!(
        "{COMPOSITED}{}\u{1f}{label}\u{1f}{:x}\u{1f}{}\u{1f}{}{}",
        path.as_deref().unwrap_or(""),
        crate::style::hash_of(&style),
        face.digest(),
        press.map_or_else(String::new, |frame| frame.to_string()),
        Veil::digest(veil)
    );
    if already_showing(&digest) {
        return None;
    }
    let icon = path.as_deref().and_then(art::load_background);
    let image = TriggerFace {
        label,
        style,
        face: &face,
        press,
        veil,
    }
    .compose(icon.as_deref())
    .ok()?;
    Some(KeyUpdate::new(
        DrainClass::Gauge,
        digest,
        vec![Outbound::set_image(context, image)],
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TriggerOutcome {
    Status(TriggerGameActionStatus),
    CallFailed(String),
    NotConnected,
    Unconfigured,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feedback {
    ShowOk,
    ShowAlert,
    Silent,
}

pub fn feedback(outcome: &TriggerOutcome) -> Feedback {
    match outcome {
        TriggerOutcome::Status(TriggerGameActionStatus::Ok) => Feedback::ShowOk,
        TriggerOutcome::Status(TriggerGameActionStatus::RateLimited) => Feedback::Silent,
        TriggerOutcome::Status(_)
        | TriggerOutcome::CallFailed(_)
        | TriggerOutcome::NotConnected
        | TriggerOutcome::Unconfigured => Feedback::ShowAlert,
    }
}

pub const PRESS_HOLD: &str = "press_hold";

/// The longest hold the game accepts; it clamps anything longer.
pub const MAX_HOLD_MS: u32 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    Tap,
    For(u32),
    WhileHeld,
}

impl Charge {
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        match crate::style::text(settings, PRESS_HOLD) {
            Some("held") => Charge::WhileHeld,
            Some(text) => text
                .parse::<u32>()
                .ok()
                .filter(|ms| *ms > 0)
                .map_or(Charge::Tap, |ms| Charge::For(ms.min(MAX_HOLD_MS))),
            None => Charge::Tap,
        }
    }
}

#[derive(Default)]
pub struct TriggerDispatcher {
    windows: Mutex<HashMap<String, ActionWindow>>,
    holds: Mutex<HashMap<String, Hold>>,
    own_feedback: Mutex<HashSet<String>>,
}

struct Hold {
    action: String,
    channel: Link,
    started_at: Instant,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HoldOutcome {
    pub repainted: usize,
    pub fired: Vec<String>,
}

struct ActionWindow {
    window: Duration,
    opened_at: Instant,
    last_press: Instant,
    state: WindowState,
}

enum WindowState {
    InFlight { waiters: Vec<String> },
    Settled(TriggerOutcome),
}

enum Decision {
    Attached,
    Reuse(TriggerOutcome),
    Call {
        window: Duration,
        since_previous: Option<Duration>,
    },
}

impl TriggerDispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn press(
        self: &Arc<Self>,
        deck: &DeckHandle,
        channel: Option<Link>,
        action: &str,
        context: &str,
    ) {
        self.press_for(deck, channel, action, context, None);
    }

    pub fn press_for(
        self: &Arc<Self>,
        deck: &DeckHandle,
        channel: Option<Link>,
        action: &str,
        context: &str,
        hold_ms: Option<u32>,
    ) {
        if action.is_empty() {
            deck.logger().warn(format!(
                "trigger key {context} has no action configured; pick one in the Property Inspector"
            ));
            self.report(deck, context, "", &TriggerOutcome::Unconfigured);
            return;
        }

        let Some(channel) = channel else {
            self.report(deck, context, action, &TriggerOutcome::NotConnected);
            return;
        };

        match self.decide(action, context, Instant::now()) {
            Decision::Attached => {}
            Decision::Reuse(outcome) => self.report(deck, context, action, &outcome),
            Decision::Call {
                window,
                since_previous,
            } => {
                let dispatcher = Arc::clone(self);
                let deck = deck.clone();
                let action = action.to_owned();
                tokio::spawn(async move {
                    let outcome = call(&channel, &action, hold_ms).await;
                    let waiters = dispatcher.settle(&action, &outcome, window, since_previous);
                    for context in waiters {
                        dispatcher.report(&deck, &context, &action, &outcome);
                    }
                });
            }
        }
    }

    pub fn press_key(
        self: &Arc<Self>,
        deck: &DeckHandle,
        outbox: &Outbox,
        channel: Option<Link>,
        action: &str,
        context: &str,
        settings: &Settings,
    ) {
        if action.is_empty() || !requires_hold(action, settings) {
            self.press(deck, channel, action, context);
            return;
        }
        let Some(channel) = channel else {
            self.press(deck, None, action, context);
            return;
        };

        {
            let mut holds = self.holds.lock();
            if holds.contains_key(context) {
                deck.logger().debug(|| {
                    format!("{context} is already arming `{action}`; ignoring the press")
                });
                return;
            }
            holds.insert(
                context.to_owned(),
                Hold {
                    action: action.to_owned(),
                    channel,
                    started_at: Instant::now(),
                },
            );
        }

        deck.logger().info(format!(
            "`{action}` is destructive; hold {} ms to confirm",
            HOLD_DURATION.as_millis()
        ));
        self.paint(outbox, context, action, Overlay::new(0));
    }

    pub fn release(&self, deck: &DeckHandle, outbox: &Outbox, context: &str) {
        let Some(hold) = self.holds.lock().remove(context) else {
            return;
        };
        deck.logger().info(format!(
            "`{}` cancelled — released after {} ms of {} ms",
            hold.action,
            Instant::now()
                .saturating_duration_since(hold.started_at)
                .as_millis(),
            HOLD_DURATION.as_millis()
        ));
        restore(outbox, context);
    }

    pub fn forget(&self, context: &str) -> bool {
        self.holds.lock().remove(context).is_some()
    }

    /// Drops every armed hold without firing. Used when the game task is replaced.
    pub fn cancel_all(&self, deck: &DeckHandle, outbox: &Outbox) {
        let contexts: Vec<String> = self.holds.lock().keys().cloned().collect();
        for context in contexts {
            self.release(deck, outbox, &context);
        }
    }

    /// Advances every armed hold; called once per render tick, which is the hold's only clock.
    pub fn tick_holds(
        self: &Arc<Self>,
        deck: &DeckHandle,
        outbox: &Outbox,
        now: Instant,
    ) -> HoldOutcome {
        // Resolved under the lock, acted on after it: firing takes the window lock.
        let mut running = Vec::new();
        let mut complete = Vec::new();
        {
            let mut holds = self.holds.lock();
            holds.retain(|context, held| {
                let elapsed = now.saturating_duration_since(held.started_at);
                if elapsed >= HOLD_DURATION {
                    complete.push((context.clone(), held.action.clone(), held.channel.clone()));
                    return false;
                }
                running.push((
                    context.clone(),
                    held.action.clone(),
                    Overlay::at(elapsed.as_millis(), HOLD_DURATION.as_millis()),
                ));
                true
            });
        }

        let mut outcome = HoldOutcome::default();
        for (context, action, overlay) in running {
            if self.paint(outbox, &context, &action, overlay) {
                outcome.repainted += 1;
            }
        }
        for (context, action, channel) in complete {
            deck.logger().info(format!(
                "`{action}` confirmed by a {} ms hold",
                HOLD_DURATION.as_millis()
            ));
            restore(outbox, &context);
            self.press(deck, Some(channel), &action, &context);
            outcome.fired.push(action);
        }
        outcome
    }

    #[must_use]
    pub fn holding(&self) -> HashSet<String> {
        self.holds.lock().keys().cloned().collect()
    }

    #[must_use]
    pub fn is_holding(&self, context: &str) -> bool {
        self.holds.lock().contains_key(context)
    }

    fn paint(&self, outbox: &Outbox, context: &str, action: &str, overlay: Overlay) -> bool {
        let digest = overlay.digest();
        if outbox.is_current(context, &digest) {
            return false;
        }

        let beneath = icon_art(action);
        let image = match overlay
            .render(beneath.is_some())
            .png_image(beneath.as_deref())
        {
            Ok(image) => image,
            Err(error) => {
                debug_assert!(false, "the hold overlay failed to render: {error}");
                return false;
            }
        };

        outbox.enqueue_if_changed(
            context,
            KeyUpdate::new(
                DrainClass::Flash,
                digest,
                vec![Outbound::set_image(context, image)],
            ),
        )
    }

    pub fn window_for(&self, action: &str) -> Duration {
        self.windows
            .lock()
            .get(action)
            .map_or(DEFAULT_WINDOW, |entry| entry.window)
    }

    fn decide(&self, action: &str, context: &str, now: Instant) -> Decision {
        let mut windows = self.windows.lock();

        let previous = windows.get(action).map(|entry| {
            (
                entry.window,
                entry.opened_at,
                entry.last_press,
                entry.state.is_in_flight(),
            )
        });

        let coalesce = previous.is_some_and(|(window, opened_at, _, in_flight)| {
            in_flight || now.saturating_duration_since(opened_at) < window
        });

        if coalesce {
            let entry = windows
                .get_mut(action)
                .expect("previous was read from this map under the same lock");
            entry.last_press = now;
            return match &mut entry.state {
                WindowState::InFlight { waiters } => {
                    waiters.push(context.to_owned());
                    Decision::Attached
                }
                WindowState::Settled(outcome) => Decision::Reuse(outcome.clone()),
            };
        }

        let window = match previous {
            Some((window, _, last_press, _)) => {
                decayed(window, now.saturating_duration_since(last_press))
            }
            None => DEFAULT_WINDOW,
        };
        let since_previous =
            previous.map(|(_, opened_at, _, _)| now.saturating_duration_since(opened_at));

        windows.insert(
            action.to_owned(),
            ActionWindow {
                window,
                opened_at: now,
                last_press: now,
                state: WindowState::InFlight {
                    waiters: vec![context.to_owned()],
                },
            },
        );

        Decision::Call {
            window,
            since_previous,
        }
    }

    fn settle(
        &self,
        action: &str,
        outcome: &TriggerOutcome,
        window_at_issue: Duration,
        since_previous: Option<Duration>,
    ) -> Vec<String> {
        let mut windows = self.windows.lock();
        let Some(entry) = windows.get_mut(action) else {
            return Vec::new();
        };

        if *outcome == TriggerOutcome::Status(TriggerGameActionStatus::RateLimited) {
            if let Some(gap) = since_previous.filter(|gap| *gap >= window_at_issue) {
                entry.window = entry.window.max((gap + WIDEN_MARGIN).min(MAX_WINDOW));
            }
        }

        match std::mem::replace(&mut entry.state, WindowState::Settled(outcome.clone())) {
            WindowState::InFlight { waiters } => waiters,
            WindowState::Settled(_) => Vec::new(),
        }
    }

    fn report(&self, deck: &DeckHandle, context: &str, action: &str, outcome: &TriggerOutcome) {
        log_outcome(deck, action, context, outcome);
        match feedback(outcome) {
            Feedback::ShowOk if self.own_feedback.lock().contains(context) => {}
            Feedback::ShowOk => deck.show_ok(context),
            Feedback::ShowAlert => deck.show_alert(context),
            Feedback::Silent => {}
        }
    }

    pub fn set_own_feedback(&self, context: &str, own: bool) {
        let mut keys = self.own_feedback.lock();
        if own {
            keys.insert(context.to_owned());
        } else {
            keys.remove(context);
        }
    }
}

impl WindowState {
    fn is_in_flight(&self) -> bool {
        matches!(self, WindowState::InFlight { .. })
    }
}

fn restore(outbox: &Outbox, context: &str) -> bool {
    outbox.enqueue_if_changed(
        context,
        KeyUpdate::new(
            DrainClass::Flash,
            hold::CLEARED,
            vec![Outbound::set_image(context, ImageSource::Clear)],
        ),
    )
}

async fn call(channel: &Link, action: &str, hold_ms: Option<u32>) -> TriggerOutcome {
    match tokio::time::timeout(RPC_TIMEOUT, trigger_game_action(channel, action, hold_ms)).await {
        Ok(Ok(status)) => TriggerOutcome::Status(status),
        Ok(Err(error)) => TriggerOutcome::CallFailed(error.to_string()),
        Err(_elapsed) => TriggerOutcome::CallFailed(format!(
            "the game did not answer within {}s",
            RPC_TIMEOUT.as_secs()
        )),
    }
}

fn log_outcome(deck: &DeckHandle, action: &str, context: &str, outcome: &TriggerOutcome) {
    let logger = deck.logger();
    match outcome {
        TriggerOutcome::Status(TriggerGameActionStatus::UnknownAction) => logger.warn(format!(
            "the game rejected `{action}` as UNKNOWN_ACTION; the plugin's allowlist and the \
             running game version disagree"
        )),
        TriggerOutcome::Status(TriggerGameActionStatus::Unspecified) => logger.warn(format!(
            "`{action}` returned UNSPECIFIED; treating it as FAILED"
        )),
        TriggerOutcome::Status(TriggerGameActionStatus::Filtered) => logger.info(format!(
            "the game is blocking `{action}` right now (FILTERED — a cutscene, a menu, or the \
             pilot incapacitated)"
        )),
        TriggerOutcome::CallFailed(error) => {
            logger.warn(format!("`{action}` could not be sent: {error}"));
        }
        TriggerOutcome::NotConnected => {
            logger.info(format!(
                "`{action}` pressed while not connected to the game"
            ));
        }
        TriggerOutcome::Unconfigured => {}
        TriggerOutcome::Status(status) => {
            let name = status.as_str_name();
            logger.debug(|| format!("`{action}` on {context}: {name}"));
        }
    }
}

fn decayed(window: Duration, quiet: Duration) -> Duration {
    if window <= DEFAULT_WINDOW || quiet < QUIET_PERIOD {
        return window.max(DEFAULT_WINDOW);
    }
    let periods = u32::try_from(quiet.as_millis() / QUIET_PERIOD.as_millis()).unwrap_or(u32::MAX);
    let factor = 1u32 << periods.min(4);
    (window / factor).max(DEFAULT_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;

    use crate::style::Rgb;
    use serde_json::json;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    use crate::log::{LogLevel, Logger};
    use crate::tick::TICK;

    const ASSETS_TOML: &str = include_str!("../../../../assets.toml");

    struct Rig {
        dispatcher: Arc<TriggerDispatcher>,
        deck: DeckHandle,
        events: UnboundedReceiver<Outbound>,
        outbox: Outbox,
    }

    impl Rig {
        fn new() -> Self {
            let (out, events) = unbounded_channel();
            let logger = Arc::new(Logger::new(out.clone()));
            logger.set_level(LogLevel::Debug);
            Self {
                dispatcher: Arc::new(TriggerDispatcher::new()),
                deck: DeckHandle::new(out, logger),
                events,
                outbox: Outbox::default(),
            }
        }

        fn appear(&self, context: &str) {
            self.outbox.register(context);
        }

        fn press(&self, context: &str, action: &str, settings: &Settings) {
            self.dispatcher.press_key(
                &self.deck,
                &self.outbox,
                Some(dead_channel()),
                action,
                context,
                settings,
            );
        }

        fn tick(&self, now: Instant) -> HoldOutcome {
            self.dispatcher.tick_holds(&self.deck, &self.outbox, now)
        }

        fn drain(&self) -> Vec<KeyUpdate> {
            let mut seen = Vec::new();
            while let Some((context, update)) = self.outbox.take_next() {
                assert_eq!(
                    update.class,
                    DrainClass::Flash,
                    "hold overlays drain on the flash class"
                );
                self.outbox.commit(&context, &update.digest);
                seen.push(update);
            }
            seen
        }

        fn events(&mut self) -> Vec<Outbound> {
            let mut seen = Vec::new();
            while let Ok(command) = self.events.try_recv() {
                seen.push(command);
            }
            seen
        }
    }

    fn dead_channel() -> Link {
        Link::new(
            tonic::transport::Channel::from_static("http://127.0.0.1:1").connect_lazy(),
            sc_telemetry_client::Bearer::default(),
        )
    }

    fn issued_a_call(dispatcher: &TriggerDispatcher, action: &str) -> bool {
        dispatcher.windows.lock().contains_key(action)
    }

    fn set_images(commands: &[Outbound]) -> Vec<&Outbound> {
        commands
            .iter()
            .filter(|command| matches!(command, Outbound::SetImage { .. }))
            .collect()
    }

    #[test]
    fn the_danger_list_is_read_out_of_assets_toml() {
        let mut from_file = BTreeSet::new();
        for block in ASSETS_TOML.split("[[asset]]").skip(1) {
            let name = block
                .lines()
                .find_map(|line| line.split_once('=').filter(|(k, _)| k.trim() == "action"))
                .map(|(_, value)| value.trim().trim_matches('"'))
                .expect("every [[asset]] names an action");
            if block
                .lines()
                .any(|line| line.replace(' ', "") == "hold_to_confirm=true")
            {
                from_file.insert(name);
            }
        }

        let compiled: BTreeSet<&str> = ACTION_ASSETS
            .iter()
            .filter(|entry| entry.hold_to_confirm)
            .map(|entry| entry.action)
            .collect();
        assert_eq!(
            compiled, from_file,
            "the compiled table has drifted from assets.toml"
        );
        assert!(
            !compiled.is_empty(),
            "assets.toml marks nothing destructive, so this test proves nothing"
        );
    }

    #[test]
    fn the_destructive_actions_this_build_ships_arm_on_a_hold() {
        for action in ["v_self_destruct", "v_eject", "v_emergency_exit"] {
            if asset(action).is_some() {
                assert!(holds_by_default(action), "`{action}` is destructive");
            }
        }
        assert!(holds_by_default("v_self_destruct"));
        assert!(holds_by_default("v_eject"));

        assert!(!holds_by_default("v_lights"));
        assert!(!holds_by_default("v_toggle_landing_system"));
        assert!(!holds_by_default("v_something_new"));
        assert!(!holds_by_default(""));
    }

    fn theme() -> Theme {
        Theme::default()
            .with(Role::Accent, Rgb(1, 2, 3))
            .with(Role::Mode, Rgb(4, 5, 6))
            .with(Role::Danger, Rgb(7, 8, 9))
    }

    fn glyph(action: &str, settings: &serde_json::Value) -> Rgb {
        TriggerStyle::from_settings(settings, &theme(), trigger_default(action, settings)).color
    }

    #[test]
    fn danger_actions_default_to_the_danger_role() {
        assert_eq!(glyph("v_eject", &json!({})), theme().get(Role::Danger));
        assert_eq!(
            glyph("v_self_destruct", &json!({})),
            theme().get(Role::Danger)
        );
    }

    #[test]
    fn a_role_setting_beats_the_danger_default() {
        let settings = json!({ "icon_color": "role:mode" });
        assert_eq!(glyph("v_eject", &settings), theme().get(Role::Mode));
    }

    #[test]
    fn a_hex_setting_beats_the_danger_default() {
        let settings = json!({ "icon_color": "#00ff00" });
        assert_eq!(
            glyph("v_eject", &settings),
            Rgb::parse("#00ff00").expect("hex")
        );
    }

    #[test]
    fn icon_role_sets_the_default() {
        let settings = json!({ "icon_role": "mode" });
        assert_eq!(glyph("v_invoke_ping", &settings), theme().get(Role::Mode));
    }

    #[test]
    fn a_colour_setting_beats_the_page_role() {
        let settings = json!({ "icon_role": "mode", "icon_color": "role:danger" });
        assert_eq!(glyph("v_invoke_ping", &settings), theme().get(Role::Danger));
    }

    #[test]
    fn default_keeps_the_page_role() {
        let settings = json!({ "icon_role": "mode", "icon_style": "glyph" });
        assert_eq!(glyph("v_eject", &settings), theme().get(Role::Mode));
    }

    #[test]
    fn ordinary_triggers_default_to_accent() {
        assert_eq!(glyph("v_lights", &json!({})), theme().get(Role::Accent));
    }

    #[test]
    fn a_per_key_override_wins_over_the_action_default_in_both_directions() {
        assert!(!requires_hold(
            "v_eject",
            &json!({ "hold_to_confirm": false })
        ));
        assert!(requires_hold(
            "v_lights",
            &json!({ "hold_to_confirm": true })
        ));

        assert!(requires_hold("v_eject", &json!({})));
        assert!(requires_hold(
            "v_eject",
            &json!({ "action_name": "v_eject" })
        ));
        assert!(!requires_hold("v_lights", &json!({})));

        assert!(requires_hold(
            "v_eject",
            &json!({ "hold_to_confirm": "false" })
        ));
        assert!(requires_hold("v_eject", &json!({ "hold_to_confirm": 0 })));
    }

    #[test]
    fn the_hold_is_a_whole_number_of_ticks_and_of_overlay_steps() {
        assert_eq!(HOLD_DURATION, Duration::from_millis(1_500));
        assert_eq!(HOLD_DURATION.as_millis() % TICK.as_millis(), 0);
        assert_eq!(
            HOLD_DURATION.as_millis() / TICK.as_millis(),
            u128::from(hold::STEPS)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_completed_hold_fires_the_action_exactly_once() {
        let rig = Rig::new();
        rig.appear("eject-key");
        let start = Instant::now();
        rig.press("eject-key", "v_eject", &json!({}));

        let mut fired = Vec::new();
        let mut fired_on = None;
        for pass in 0..60u32 {
            let outcome = rig.tick(start + TICK * pass);
            if !outcome.fired.is_empty() {
                fired_on.get_or_insert(pass);
            }
            fired.extend(outcome.fired);
        }

        assert_eq!(fired, vec!["v_eject".to_owned()]);
        assert_eq!(fired_on, Some(hold::STEPS.into()));
        assert!(issued_a_call(&rig.dispatcher, "v_eject"));
        assert!(!rig.dispatcher.is_holding("eject-key"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_completed_hold_puts_the_artwork_back() {
        let rig = Rig::new();
        rig.appear("eject-key");
        let start = Instant::now();
        rig.press("eject-key", "v_eject", &json!({}));

        for pass in 0..=u32::from(hold::STEPS) {
            rig.tick(start + TICK * pass);
        }
        let sent = rig.drain();
        let last = sent.last().expect("the hold painted something");
        assert_eq!(last.digest, hold::CLEARED);
        assert_eq!(
            last.commands,
            vec![Outbound::set_image("eject-key", ImageSource::Clear)],
            "`image: null` is what restores the manifest art"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn releasing_early_fires_nothing_and_restores_the_image() {
        let rig = Rig::new();
        rig.appear("eject-key");
        let start = Instant::now();
        rig.press("eject-key", "v_eject", &json!({}));

        for pass in 0..10u32 {
            assert!(
                rig.tick(start + TICK * pass).fired.is_empty(),
                "pass {pass}"
            );
        }
        rig.dispatcher.release(&rig.deck, &rig.outbox, "eject-key");

        let sent = rig.drain();
        assert_eq!(
            sent.last().map(|update| update.digest.as_str()),
            Some(hold::CLEARED)
        );
        assert_eq!(
            sent.last().map(|update| update.commands.clone()),
            Some(vec![Outbound::set_image("eject-key", ImageSource::Clear)])
        );
        assert!(!rig.dispatcher.is_holding("eject-key"));
        assert!(
            !issued_a_call(&rig.dispatcher, "v_eject"),
            "a cancelled hold must not have reached the game"
        );

        for pass in 10..60u32 {
            let outcome = rig.tick(start + TICK * pass);
            assert!(outcome.fired.is_empty(), "pass {pass}");
            assert_eq!(outcome.repainted, 0, "pass {pass}");
        }
        assert!(rig.drain().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_press_during_a_hold_neither_restarts_it_nor_doubles_it() {
        let rig = Rig::new();
        rig.appear("eject-key");
        let start = Instant::now();
        rig.press("eject-key", "v_eject", &json!({}));

        for pass in 0..10u32 {
            rig.tick(start + TICK * pass);
        }
        rig.press("eject-key", "v_eject", &json!({}));
        assert!(rig.dispatcher.is_holding("eject-key"));
        assert_eq!(rig.dispatcher.holds.lock().len(), 1);

        let mut fired = Vec::new();
        let mut fired_on = None;
        for pass in 10..60u32 {
            let outcome = rig.tick(start + TICK * pass);
            if !outcome.fired.is_empty() {
                fired_on.get_or_insert(pass);
            }
            fired.extend(outcome.fired);
        }
        assert_eq!(fired, vec!["v_eject".to_owned()]);
        assert_eq!(
            fired_on,
            Some(hold::STEPS.into()),
            "the second press restarted the clock"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn will_disappear_mid_hold_cancels_and_leaves_nothing_behind() {
        let rig = Rig::new();
        rig.appear("eject-key");
        let start = Instant::now();
        rig.press("eject-key", "v_eject", &json!({}));
        for pass in 0..8u32 {
            rig.tick(start + TICK * pass);
        }
        assert!(rig.dispatcher.is_holding("eject-key"));

        assert!(rig.dispatcher.forget("eject-key"));
        rig.outbox.forget("eject-key");

        assert!(!rig.dispatcher.is_holding("eject-key"));
        assert!(rig.dispatcher.holds.lock().is_empty());
        assert_eq!(rig.outbox.depth(), 0);
        assert_eq!(rig.outbox.sent_digest("eject-key"), None);
        assert!(
            !rig.dispatcher.forget("eject-key"),
            "forgetting twice must not report a hold that is already gone"
        );

        for pass in 8..60u32 {
            let outcome = rig.tick(start + TICK * pass);
            assert!(outcome.fired.is_empty(), "pass {pass}");
            assert_eq!(outcome.repainted, 0, "pass {pass}");
        }
        assert!(
            !issued_a_call(&rig.dispatcher, "v_eject"),
            "a key that went away must not eject the player"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_after_the_hold_completed_does_nothing() {
        let rig = Rig::new();
        rig.appear("eject-key");
        let start = Instant::now();
        rig.press("eject-key", "v_eject", &json!({}));
        for pass in 0..=u32::from(hold::STEPS) {
            rig.tick(start + TICK * pass);
        }
        rig.drain();

        rig.dispatcher.release(&rig.deck, &rig.outbox, "eject-key");
        assert!(rig.drain().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_opted_out_key_fires_at_once_and_never_arms() {
        let mut rig = Rig::new();
        rig.appear("eject-key");
        rig.press("eject-key", "v_eject", &json!({ "hold_to_confirm": false }));

        assert!(issued_a_call(&rig.dispatcher, "v_eject"));
        assert!(!rig.dispatcher.is_holding("eject-key"));
        assert_eq!(rig.outbox.depth(), 0);
        assert!(set_images(&rig.events()).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ordinary_trigger_key_fires_at_once_and_never_calls_set_image() {
        let mut rig = Rig::new();
        rig.appear("lights-key");
        let start = Instant::now();
        rig.press("lights-key", "v_lights", &json!({}));

        assert!(issued_a_call(&rig.dispatcher, "v_lights"));
        assert!(!rig.dispatcher.is_holding("lights-key"));

        for pass in 0..60u32 {
            let outcome = rig.tick(start + TICK * pass);
            assert_eq!(outcome, HoldOutcome::default(), "pass {pass}");
        }

        assert_eq!(rig.outbox.depth(), 0);
        assert_eq!(
            rig.outbox.sent_digest("lights-key"),
            None,
            "a plain trigger key must still be showing the art the manifest gave it"
        );
        let events = rig.events();
        assert!(
            set_images(&events).is_empty(),
            "a plain trigger key called setImage: {events:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_opted_in_benign_action_arms_like_a_destructive_one() {
        let rig = Rig::new();
        rig.appear("lights-key");
        let start = Instant::now();
        rig.press(
            "lights-key",
            "v_lights",
            &json!({ "hold_to_confirm": true }),
        );

        assert!(rig.dispatcher.is_holding("lights-key"));
        assert!(!issued_a_call(&rig.dispatcher, "v_lights"));

        let mut fired = Vec::new();
        for pass in 0..30u32 {
            fired.extend(rig.tick(start + TICK * pass).fired);
        }
        assert_eq!(fired, vec!["v_lights".to_owned()]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_overlay_advances_one_frame_per_tick_and_then_stops() {
        let rig = Rig::new();
        rig.appear("eject-key");
        let start = Instant::now();
        rig.press("eject-key", "v_eject", &json!({}));

        let armed = rig.drain();
        assert_eq!(
            armed.iter().map(|u| u.digest.as_str()).collect::<Vec<_>>(),
            vec![hold::Overlay::new(0).digest()]
        );

        let mut digests = Vec::new();
        for pass in 0..u32::from(hold::STEPS) {
            rig.tick(start + TICK * pass);
            digests.extend(rig.drain().into_iter().map(|update| update.digest));
        }
        let expected: Vec<String> = (1..hold::STEPS)
            .map(|step| hold::Overlay::new(step).digest())
            .collect();
        assert_eq!(digests, expected);

        rig.tick(start + TICK * u32::from(hold::STEPS));
        assert_eq!(
            rig.drain()
                .into_iter()
                .map(|update| update.digest)
                .collect::<Vec<_>>(),
            vec![hold::CLEARED.to_owned()]
        );
        for pass in u32::from(hold::STEPS) + 1..80 {
            assert_eq!(rig.tick(start + TICK * pass).repainted, 0, "pass {pass}");
        }
        assert!(rig.drain().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_press_with_no_connection_reports_instead_of_arming() {
        let rig = Rig::new();
        rig.appear("eject-key");
        rig.dispatcher.press_key(
            &rig.deck,
            &rig.outbox,
            None,
            "v_eject",
            "eject-key",
            &json!({}),
        );
        assert!(!rig.dispatcher.is_holding("eject-key"));
        assert_eq!(rig.outbox.depth(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unconfigured_key_reports_instead_of_arming() {
        let rig = Rig::new();
        rig.appear("blank-key");
        rig.press("blank-key", "", &json!({ "hold_to_confirm": true }));
        assert!(!rig.dispatcher.is_holding("blank-key"));
        assert_eq!(rig.outbox.depth(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn two_keys_bound_to_one_destructive_action_hold_independently() {
        let rig = Rig::new();
        rig.appear("left");
        rig.appear("right");
        let start = Instant::now();
        rig.press("left", "v_eject", &json!({}));
        for pass in 0..5u32 {
            rig.tick(start + TICK * pass);
        }
        rig.press("right", "v_eject", &json!({}));
        assert_eq!(rig.dispatcher.holds.lock().len(), 2);

        let mut fired = Vec::new();
        for pass in 5..40u32 {
            fired.extend(rig.tick(start + TICK * pass).fired);
        }
        assert_eq!(fired, vec!["v_eject".to_owned(), "v_eject".to_owned()]);
        assert!(rig.dispatcher.holds.lock().is_empty());
    }

    #[test]
    fn the_status_table_matches_section_6_1() {
        use TriggerGameActionStatus as S;
        let expected = [
            (S::Ok, Feedback::ShowOk),
            (S::MapInactive, Feedback::ShowAlert),
            (S::RateLimited, Feedback::Silent),
            (S::UnknownAction, Feedback::ShowAlert),
            (S::Failed, Feedback::ShowAlert),
            (S::Unspecified, Feedback::ShowAlert),
            (S::Filtered, Feedback::ShowAlert),
            (S::HoldNotAllowed, Feedback::ShowAlert),
        ];
        for (status, want) in expected {
            assert_eq!(
                feedback(&TriggerOutcome::Status(status)),
                want,
                "{} is mapped wrong",
                status.as_str_name()
            );
        }
    }

    #[test]
    fn non_status_outcomes_alert_like_failed() {
        assert_eq!(
            feedback(&TriggerOutcome::CallFailed("gone".to_owned())),
            Feedback::ShowAlert
        );
        assert_eq!(feedback(&TriggerOutcome::NotConnected), Feedback::ShowAlert);
        assert_eq!(feedback(&TriggerOutcome::Unconfigured), Feedback::ShowAlert);
    }

    #[test]
    fn the_first_press_of_an_action_opens_a_default_window() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        match dispatcher.decide("v_lights", "key-1", now) {
            Decision::Call {
                window,
                since_previous,
            } => {
                assert_eq!(window, DEFAULT_WINDOW);
                assert_eq!(
                    since_previous, None,
                    "there is no earlier call to compare to"
                );
            }
            _ => panic!("the first press must issue a call"),
        }
    }

    #[test]
    fn a_second_key_inside_the_window_attaches_to_the_outstanding_call() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        assert!(matches!(
            dispatcher.decide("v_lights", "key-2", now + Duration::from_millis(20)),
            Decision::Attached
        ));

        let waiters = dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::Ok),
            DEFAULT_WINDOW,
            None,
        );
        assert_eq!(waiters, vec!["key-1".to_owned(), "key-2".to_owned()]);
    }

    #[test]
    fn a_press_inside_a_settled_window_reuses_the_result() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::MapInactive),
            DEFAULT_WINDOW,
            None,
        );

        match dispatcher.decide("v_lights", "key-2", now + Duration::from_millis(100)) {
            Decision::Reuse(outcome) => assert_eq!(
                outcome,
                TriggerOutcome::Status(TriggerGameActionStatus::MapInactive)
            ),
            _ => panic!("a press inside a settled window must not call again"),
        }
    }

    #[test]
    fn a_press_after_the_window_calls_again() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::Ok),
            DEFAULT_WINDOW,
            None,
        );

        let later = now + DEFAULT_WINDOW + Duration::from_millis(1);
        match dispatcher.decide("v_lights", "key-1", later) {
            Decision::Call { since_previous, .. } => assert_eq!(
                since_previous,
                Some(DEFAULT_WINDOW + Duration::from_millis(1))
            ),
            _ => panic!("a press past the window must issue a fresh call"),
        }
    }

    #[test]
    fn different_actions_do_not_coalesce_with_each_other() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        assert!(matches!(
            dispatcher.decide("v_eject", "key-2", now + Duration::from_millis(1)),
            Decision::Call { .. }
        ));
    }

    #[test]
    fn an_outstanding_call_coalesces_even_past_the_window() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        assert!(matches!(
            dispatcher.decide("v_lights", "key-2", now + Duration::from_secs(1)),
            Decision::Attached
        ));
    }

    #[test]
    fn a_rate_limited_call_widens_the_window() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::Ok),
            DEFAULT_WINDOW,
            None,
        );
        assert_eq!(dispatcher.window_for("v_lights"), DEFAULT_WINDOW);

        let gap = Duration::from_millis(300);
        let _ = dispatcher.decide("v_lights", "key-1", now + gap);
        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::RateLimited),
            DEFAULT_WINDOW,
            Some(gap),
        );

        assert_eq!(dispatcher.window_for("v_lights"), gap + WIDEN_MARGIN);
    }

    #[test]
    fn widening_is_capped() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::RateLimited),
            DEFAULT_WINDOW,
            Some(Duration::from_secs(60)),
        );
        assert_eq!(dispatcher.window_for("v_lights"), MAX_WINDOW);
    }

    #[test]
    fn a_successful_call_never_widens() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::Ok),
            DEFAULT_WINDOW,
            Some(Duration::from_secs(5)),
        );
        assert_eq!(dispatcher.window_for("v_lights"), DEFAULT_WINDOW);
    }

    #[test]
    fn the_window_decays_after_a_quiet_period() {
        let dispatcher = TriggerDispatcher::new();
        let now = Instant::now();
        let _ = dispatcher.decide("v_lights", "key-1", now);
        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::RateLimited),
            DEFAULT_WINDOW,
            Some(Duration::from_millis(700)),
        );
        assert_eq!(
            dispatcher.window_for("v_lights"),
            Duration::from_millis(800)
        );

        let quiet = now + QUIET_PERIOD + Duration::from_millis(1);
        let _ = dispatcher.decide("v_lights", "key-1", quiet);
        assert_eq!(
            dispatcher.window_for("v_lights"),
            Duration::from_millis(400)
        );

        dispatcher.settle(
            "v_lights",
            &TriggerOutcome::Status(TriggerGameActionStatus::Ok),
            Duration::from_millis(400),
            None,
        );
        let much_later = quiet + QUIET_PERIOD * 4;
        let _ = dispatcher.decide("v_lights", "key-1", much_later);
        assert_eq!(dispatcher.window_for("v_lights"), DEFAULT_WINDOW);
    }

    #[test]
    fn decay_arithmetic_stays_in_range() {
        assert_eq!(decayed(DEFAULT_WINDOW, Duration::ZERO), DEFAULT_WINDOW);
        assert_eq!(
            decayed(DEFAULT_WINDOW, QUIET_PERIOD * 1_000),
            DEFAULT_WINDOW
        );
        assert_eq!(decayed(MAX_WINDOW, Duration::ZERO), MAX_WINDOW);
        assert_eq!(decayed(MAX_WINDOW, QUIET_PERIOD), MAX_WINDOW / 2);
        assert_eq!(
            decayed(MAX_WINDOW, Duration::from_secs(60 * 60 * 24 * 7)),
            DEFAULT_WINDOW
        );
    }
}
