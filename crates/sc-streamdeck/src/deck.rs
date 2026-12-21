//! The deck task: the websocket to the Stream Deck app, the key registry, and event dispatch.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::{SinkExt, StreamExt};
use sc_telemetry_client::FrameReceiver;
use sc_telemetry_proto::v1::TriggerableAction;
use sd_protocol::outbound::SwitchToProfilePayload;
use sd_protocol::{
    event_name, AssistantReply, DeckSink, DeckStream, DeviceInfo, Inbound, Outbound, PluginArgs,
    Settings,
};
use serde_json::json;
use tokio::sync::mpsc::{unbounded_channel, Receiver, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use crate::actions::Drift;
use crate::assistant::{self, AssistantError, Schemas};
use crate::context::{Change, ContextWatch, Flags, Trackers};
use crate::demo::{Demo, DemoMode};
use crate::game::GameSupervisor;
use crate::game_install::{self, Found, Miss};
use crate::game_process::{Edge, GameProcess};
use crate::keys::encoder::{self, Effect, Gesture, Ignored};
use crate::keys::game::key::Press as GameKeyPress;
use crate::keys::{trigger, trigger::TriggerDispatcher, ActionKind, KeyInstance};
use crate::log::Logger;
use crate::outbound::Outbox;
use crate::press::{PressAction, PressSettings};
use crate::profiles::{Decision, InstallQueue, PlacedPage, ProfileSupervisor};
use crate::render::trigger_face::PressEffect;
use crate::settings::{self, GlobalSettings};
use crate::tick::RenderTick;

#[derive(Clone)]
pub struct DeckHandle {
    out: UnboundedSender<Outbound>,
    logger: Arc<Logger>,
}

impl DeckHandle {
    pub fn new(out: UnboundedSender<Outbound>, logger: Arc<Logger>) -> Self {
        Self { out, logger }
    }

    pub fn logger(&self) -> &Arc<Logger> {
        &self.logger
    }

    pub fn send(&self, command: Outbound) {
        let _ = self.out.send(command);
    }

    pub fn show_ok(&self, context: &str) {
        self.send(Outbound::show_ok(context));
    }

    pub fn show_alert(&self, context: &str) {
        self.send(Outbound::show_alert(context));
    }

    pub fn set_state(&self, context: &str, state: u32) {
        self.send(Outbound::set_state(context, state));
    }

    pub fn set_title(&self, context: &str, title: impl Into<String>) {
        self.send(Outbound::set_title(context, title));
    }

    pub fn clear_title(&self, context: &str) {
        self.send(Outbound::clear_title(context));
    }
}

pub fn spawn_writer(
    mut sink: DeckSink,
    mut events: UnboundedReceiver<Outbound>,
    mut render: Receiver<Outbound>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let command = tokio::select! {
                biased;
                command = events.recv() => command,
                command = render.recv() => command,
            };
            let Some(command) = command else {
                break;
            };
            let Ok(json) = command.to_json() else {
                // Logging would recurse into this queue, so drop the one message.
                continue;
            };
            if sink.send(Message::text(json)).await.is_err() {
                return;
            }
        }
        let _ = sink.close().await;
    })
}

const LAUNCH_WINDOW: Duration = Duration::from_secs(180);
const PASSPHRASE_POLL: Duration = Duration::from_secs(2);
const BLIND_POLL_GAP: Duration = Duration::from_secs(10);

enum Lookup {
    Unchanged,
    Done {
        result: Result<Found, Miss>,
        watched: Option<(PathBuf, SystemTime)>,
    },
}

fn look_up(root: Option<PathBuf>, known: Option<(PathBuf, SystemTime)>) -> Lookup {
    if let Some((file, modified)) = known {
        if game_install::modified(&file) == Some(modified) {
            return Lookup::Unchanged;
        }
    }
    let roots = root.map_or_else(game_install::roots, |root| vec![root]);
    if roots.is_empty() {
        return Lookup::Done {
            result: Err(Miss::NoGame),
            watched: None,
        };
    }
    let result = game_install::lookup_in(&roots);
    let file = match &result {
        Ok(found) => Some(found.file.clone()),
        Err(_) => game_install::newest_profile(&roots),
    };
    let watched = file.and_then(|file| {
        let modified = game_install::modified(&file)?;
        Some((file, modified))
    });
    Lookup::Done { result, watched }
}

pub struct Plugin {
    args: PluginArgs,
    deck: DeckHandle,
    keys: HashMap<String, KeyInstance>,
    game: GameSupervisor,
    triggers: Arc<TriggerDispatcher>,
    tick: RenderTick,
    outbox: Arc<Outbox>,
    profiles: ProfileSupervisor,
    watch: ContextWatch,
    install: InstallQueue,
    frames: FrameReceiver,
    stale: bool,
    // The game refused the passphrase; game keys show the PASSPHRASE face.
    locked: bool,
    inspectors: HashMap<String, String>,
    drift: Option<Drift>,
    settings: GlobalSettings,
    settings_received: bool,
    setup_hint_logged: bool,
    last_disconnect: Option<String>,
    demo: Option<Demo>,
    demo_contract: sc_telemetry_client::ContractLatch,
    charging: HashMap<String, (tokio::time::Instant, String)>,
    // Page keys that act on release, by when they went down.
    paging: HashMap<String, tokio::time::Instant>,
    // Dials that went down, by when, to tell a push from a hold.
    dial_downs: HashMap<String, tokio::time::Instant>,
    process: GameProcess,
    launching_until: Option<tokio::time::Instant>,
    launch_unknown_logged: BTreeSet<String>,
    // The app replaces the whole object on a write, so writes start from what it sent.
    raw_globals: serde_json::Map<String, serde_json::Value>,
    placements: HashMap<String, (String, PlacedPage)>,
    game_passphrase: Option<Found>,
    last_miss: Option<Miss>,
    passphrase_poll: Option<tokio::time::Instant>,
    lookup_tx: UnboundedSender<Lookup>,
    lookup_rx: UnboundedReceiver<Lookup>,
    lookup_running: bool,
    lookup_queued: bool,
    watched: Option<(PathBuf, SystemTime)>,
    last_blind_lookup: Option<tokio::time::Instant>,
    pending_launch: bool,
    launch_window: Duration,
    game_root: Option<PathBuf>,
    schemas: Schemas,
}

impl Plugin {
    pub fn new(args: PluginArgs, deck: DeckHandle) -> Self {
        let settings = GlobalSettings::default();
        let game = GameSupervisor::new(settings.addr());

        let mut profiles = ProfileSupervisor::new();
        if let Ok(info) = args.parse_info() {
            for device in &info.devices {
                if let Some(id) = device.id.as_deref() {
                    let _ = profiles.attach(id, device.device_type);
                }
            }
        }

        let (lookup_tx, lookup_rx) = unbounded_channel();

        Self {
            frames: game.frame_receiver(),
            game,
            args,
            deck,
            keys: HashMap::new(),
            triggers: Arc::new(TriggerDispatcher::new()),
            tick: RenderTick::new(),
            outbox: Arc::new(Outbox::new(settings.max_emit_rate)),
            profiles,
            watch: ContextWatch::default(),
            install: InstallQueue::default(),
            stale: false,
            locked: false,
            inspectors: HashMap::new(),
            drift: None,
            settings,
            settings_received: false,
            setup_hint_logged: false,
            last_disconnect: None,
            demo: None,
            demo_contract: sc_telemetry_client::ContractLatch::default(),
            charging: HashMap::new(),
            paging: HashMap::new(),
            dial_downs: HashMap::new(),
            process: GameProcess::default(),
            launching_until: None,
            launch_unknown_logged: BTreeSet::new(),
            raw_globals: serde_json::Map::new(),
            placements: HashMap::new(),
            game_passphrase: None,
            last_miss: None,
            passphrase_poll: None,
            lookup_tx,
            lookup_rx,
            lookup_running: false,
            lookup_queued: false,
            watched: None,
            last_blind_lookup: None,
            pending_launch: false,
            launch_window: LAUNCH_WINDOW,
            game_root: None,
            schemas: Schemas::load_all(&crate::render::art::plugin_dir().unwrap_or_default()),
        }
    }

    /// Reads the Assistant's settings schemas from `dir` instead of the plugin's folder.
    #[must_use]
    pub fn with_plugin_dir(mut self, dir: PathBuf) -> Self {
        self.schemas = Schemas::load_all(&dir);
        self
    }

    /// Searches only `root` for the game profile, never the running processes or default installs.
    #[must_use]
    pub fn with_game_root(mut self, root: PathBuf) -> Self {
        self.game_root = Some(root);
        self
    }

    /// How long a game launch shows STARTING and retries fast.
    #[must_use]
    pub fn with_launch_window(mut self, window: Duration) -> Self {
        self.launch_window = window;
        self
    }

    pub fn outbox(&self) -> Arc<Outbox> {
        Arc::clone(&self.outbox)
    }

    pub fn request_global_settings(&self) {
        self.deck.send(Outbound::GetGlobalSettings {
            context: self.args.plugin_uuid.clone(),
            id: "startup".to_owned(),
        });
    }

    pub async fn run(mut self, mut events: DeckStream) -> anyhow::Result<()> {
        let mut status_rx = self.game.status_receiver();
        let mut actions_rx = self.game.actions_receiver();

        let mut interval = RenderTick::interval();
        let mut lookups = std::mem::replace(&mut self.lookup_rx, unbounded_channel().1);
        for (id, problem) in self.schemas.failures() {
            self.deck
                .logger()
                .warn(format!("no Assistant schema for {id}: {problem}"));
        }

        loop {
            tokio::select! {
                event = events.next() => {
                    match event {
                        None => {
                            self.deck.logger().info("the Stream Deck app closed the connection");
                            break;
                        }
                        Some(Err(error)) => {
                            self.deck.logger().warn(format!("deck socket error: {error}"));
                            break;
                        }
                        Some(Ok(message)) => {
                            if self.on_message(&message).is_break() {
                                break;
                            }
                        }
                    }
                }
                changed = status_rx.changed() => {
                    if changed.is_err() {
                        status_rx = self.game.status_receiver();
                    }
                    let status = status_rx.borrow_and_update().clone();
                    self.on_raw_status_change(&status);
                }
                changed = actions_rx.changed() => {
                    if changed.is_err() {
                        actions_rx = self.game.actions_receiver();
                    }
                    let live = actions_rx.borrow_and_update().clone();
                    self.on_actions_change(live.as_deref());
                }
                _ = interval.tick() => {
                    self.on_render_tick();
                }
                // cancel-safe: `recv` loses no message when another branch wins.
                Some(outcome) = lookups.recv() => {
                    self.on_lookup(outcome);
                }
            }

            if self.game.take_restarted() {
                self.drop_press_state();
                status_rx = self.game.status_receiver();
                actions_rx = self.game.actions_receiver();
                self.frames = self.game.frame_receiver();
                let status = status_rx.borrow_and_update().clone();
                self.on_raw_status_change(&status);
                let live = actions_rx.borrow_and_update().clone();
                self.on_actions_change(live.as_deref());
            }
        }

        self.game.abort();
        Ok(())
    }

    fn on_render_tick(&mut self) {
        let live = self.game.is_connected();
        self.tick.set_starting(self.launching());
        self.tick.set_demo(self.demo.is_some());
        self.tick.set_holding(self.triggers.holding());

        let now = tokio::time::Instant::now();
        let frame = self.frames.borrow_and_update();

        let demo_frame = self.demo.as_ref().map(|demo| demo.frame(now));
        let outcome = match (&self.demo, &demo_frame) {
            (Some(demo), Some(synthetic)) => {
                let deaths = self.settings.demo_mode == DemoMode::DataAndDeaths;
                self.tick.set_life_events(demo.life(now, deaths));
                self.demo_contract.absorb(synthetic);
                self.tick
                    .set_contract(self.demo_contract.current().cloned(), unix_ms());
                self.tick
                    .pass(Some(synthetic), true, &self.keys, &self.outbox, now)
            }
            _ => {
                self.tick.set_life_events(self.game.life());
                self.tick.set_contract(self.game.contract(), unix_ms());
                self.tick
                    .pass(frame.as_ref(), live, &self.keys, &self.outbox, now)
            }
        };
        let _ = self.triggers.tick_holds(&self.deck, &self.outbox, now);
        for problem in crate::render::meter::take_problems() {
            // clone: one copy for the log, one for the status key
            self.deck.logger().warn(problem.clone());
            self.deck.logger().set_last_error(Some(problem));
        }
        // The render tick reads demo frames in demo mode; the context reads only the game.
        let real = self.demo.is_none();
        let flags = Flags::of(
            frame.as_ref(),
            Trackers {
                live,
                dead: real && self.tick.is_dead(),
                stale: real && self.tick.is_stale(),
            },
        );
        let change = self.watch.observe(frame.as_ref(), flags, now);
        drop(frame);
        self.on_launch_tick(now);
        let decision = self.profiles.observe(&self.watch.context(), now);
        self.tick.set_pages(self.profiles.page_views());

        if let Some(switch) = self.install.tick(now) {
            self.send_switch(&switch);
        }

        self.on_context_change(change);
        if let Some(decision) = decision {
            self.on_decision(decision);
        }

        if let Some(stale) = outcome.stale_changed {
            self.on_stale_change(stale);
        }

        if let Some(dead) = outcome.dead_changed {
            self.deck.logger().info(if dead {
                "the player is dead; tinting keys"
            } else {
                "the player is alive again; clearing the death tint"
            });
        }
    }

    fn on_context_change(&self, change: Change) {
        match change {
            Change::None => {}
            Change::Flags => self
                .deck
                .logger()
                .debug(|| format!("game flags are now {:?}", self.watch.context().flags)),
            Change::Regime | Change::Seat => self.deck.logger().info(format!(
                "game context is now {}",
                self.watch.context().describe()
            )),
        }
    }

    fn on_decision(&self, decision: Decision) {
        for warning in decision.warnings {
            self.deck.logger().warn(warning);
        }
        for missing in decision.missing_pages {
            // clone: one copy for the log, one for the status key
            self.deck.logger().warn(missing.clone());
            self.deck.logger().set_last_error(Some(missing));
        }
        if !decision.switches.is_empty() {
            self.deck.logger().info(format!(
                "auto-switching {} deck(s): {}",
                decision.switches.len(),
                self.watch.context().describe()
            ));
        }
        for switch in &decision.switches {
            self.send_switch(switch);
        }
    }

    fn send_switch(&self, switch: &crate::profiles::Switch) {
        self.deck.logger().debug(|| {
            format!(
                "switching deck {} to profile `{}`, page {}",
                switch.device, switch.profile, switch.page
            )
        });
        self.deck.send(Outbound::SwitchToProfile {
            context: self.args.plugin_uuid.clone(),
            device: switch.device.clone(),
            payload: SwitchToProfilePayload {
                profile: crate::profiles::manifest_name(switch.profile),
                page: Some(u32::from(switch.page)),
            },
        });
    }

    fn on_inspector_message(&mut self, payload: &serde_json::Value) {
        if payload
            .get("install_profiles")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            return;
        }
        let switches = self.profiles.install_switches();
        if switches.is_empty() {
            self.deck
                .logger()
                .warn("Install profiles: no attached deck has a StarDeck profile in this build");
            return;
        }
        self.deck.logger().info(format!(
            "Install profiles: switching {} deck(s) to their StarDeck profile, one at a time",
            switches.len()
        ));
        if let Some(switch) = self.install.start(switches, tokio::time::Instant::now()) {
            self.send_switch(&switch);
        }
    }

    fn on_stale_change(&mut self, stale: bool) {
        self.stale = stale;
        let shown = self.shown_status();
        self.report_status(&shown);
    }

    fn on_raw_status_change(&mut self, status: &sc_telemetry_client::ConnectionStatus) {
        if *status != sc_telemetry_client::ConnectionStatus::Connected {
            self.stale = false;
            self.tick.reset_staleness();
        }
        let shown = self.shown_status();
        self.report_status(&shown);
    }

    fn shown_status(&self) -> sc_telemetry_client::ConnectionStatus {
        use sc_telemetry_client::ConnectionStatus as Status;
        let raw = self.game.status();
        if self.stale && raw == Status::Connected {
            Status::Stale
        } else {
            raw
        }
    }

    fn on_message(&mut self, message: &Message) -> std::ops::ControlFlow<()> {
        match message {
            Message::Text(text) => {
                self.on_event(text);
                std::ops::ControlFlow::Continue(())
            }
            Message::Close(_) => {
                self.deck.logger().info("the Stream Deck app said goodbye");
                std::ops::ControlFlow::Break(())
            }
            _ => std::ops::ControlFlow::Continue(()),
        }
    }

    fn on_event(&mut self, raw: &str) {
        let event = match serde_json::from_str::<Inbound>(raw) {
            Ok(event) => event,
            Err(error) => {
                let name = event_name(raw).unwrap_or_else(|| "(unnamed)".to_owned());
                if !self.on_unreadable_request(&name, raw) {
                    self.deck
                        .logger()
                        .warn(format!("unreadable {name} event: {error}"));
                }
                return;
            }
        };

        self.deck.logger().debug(|| describe(&event, raw));

        // TODO(verify): encoder payloads are from Elgato's docs; logged raw at info until seen.
        if encoder::is_encoder_surface(&event) {
            self.deck
                .logger()
                .info(format!("<- encoder event, verbatim: {}", raw.trim()));
        }

        match event {
            Inbound::WillAppear(appear) => {
                let intro = (appear.payload.controller != Some(sd_protocol::Controller::Encoder))
                    .then(|| {
                        appear
                            .payload
                            .coordinates
                            .as_ref()
                            .map(|at| (at.column, at.row))
                    });
                self.on_will_appear(
                    &appear.action,
                    &appear.context,
                    &appear.device,
                    appear.payload.settings,
                );
                if let Some(position) = intro {
                    self.tick.note_appear(&appear.context, position);
                }
            }
            Inbound::WillDisappear(disappear) => {
                self.on_will_disappear(&disappear.context);
            }
            Inbound::DidReceiveSettings(update) => {
                if let Some(key) = self.keys.get_mut(&update.context) {
                    key.settings = update.payload.settings;
                }
            }
            Inbound::DidReceiveGlobalSettings(global) => {
                self.on_global_settings(&global.payload.settings);
            }
            Inbound::KeyDown(press) => {
                self.on_key_down(&press.action, &press.context, press.payload.settings);
            }
            Inbound::PropertyInspectorDidAppear(inspector) => {
                self.on_inspector_appear(&inspector.action, &inspector.context);
            }
            Inbound::PropertyInspectorDidDisappear(inspector) => {
                self.inspectors.remove(&inspector.context);
            }
            Inbound::DialRotate(_)
            | Inbound::DialDown(_)
            | Inbound::DialUp(_)
            | Inbound::TouchTap(_) => {
                let ids = event.ids();
                let tap = match &event {
                    Inbound::TouchTap(touch) => touch.payload.tap_pos,
                    _ => None,
                };
                if let (Some(context), Some(gesture)) = (ids.context, encoder::gesture(&event)) {
                    let context = context.to_owned();
                    self.on_encoder(&context, gesture, tap);
                }
            }
            Inbound::DeviceDidConnect(event) => {
                self.on_device_connect(&event.device, &event.device_info);
            }
            Inbound::DeviceDidDisconnect(event) => {
                self.on_device_disconnect(&event.device);
            }
            Inbound::KeyUp(event) => self.on_key_up(&event.context),
            Inbound::SendToPlugin(message) => self.on_inspector_message(&message.payload),
            Inbound::ApplicationDidLaunch(event) => {
                self.on_application_launch(&event.payload.application);
            }
            Inbound::ApplicationDidTerminate(event) => {
                self.on_application_exit(&event.payload.application);
            }
            Inbound::GetConfigurationContext(request) => {
                let short = request
                    .action
                    .strip_prefix(crate::keys::ACTION_PREFIX)
                    .unwrap_or(&request.action);
                let answer = assistant::configuration_context(&self.schemas, &request.action);
                self.reply(
                    "getConfigurationContext",
                    short,
                    &request.id,
                    answer,
                    Outbound::configuration_context,
                );
            }
            Inbound::InvokeMethod(request) => {
                let answer = assistant::invoke(&request.payload.name, &request.payload.arguments);
                self.reply(
                    "invokeMethod",
                    &request.payload.name,
                    &request.id,
                    answer,
                    Outbound::method_result,
                );
            }
            _ => {}
        }
    }

    fn reply(
        &self,
        event: &str,
        subject: &str,
        id: &str,
        answer: Result<serde_json::Value, AssistantError>,
        wrap: fn(String, AssistantReply) -> Outbound,
    ) {
        let reply = match answer {
            Ok(value) => AssistantReply::Result(value),
            Err(error) => AssistantReply::Error {
                code: error.code(),
                message: error.to_string(),
            },
        };
        self.deck.logger().debug(|| {
            let outcome = match &reply {
                AssistantReply::Result(_) => "ok".to_owned(),
                AssistantReply::Error { code, .. } => code.to_string(),
            };
            format!("assistant: {event} {subject} -> {outcome}")
        });
        self.deck.send(wrap(id.to_owned(), reply));
    }

    // Never logs the serde error: it can quote the request's arguments.
    fn on_unreadable_request(&self, name: &str, raw: &str) -> bool {
        let wrap: fn(String, AssistantReply) -> Outbound = match name {
            "getConfigurationContext" => Outbound::configuration_context,
            "invokeMethod" => Outbound::method_result,
            _ => return false,
        };
        self.deck.logger().warn(format!("unreadable {name} event"));
        let id = serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .and_then(|event| event.get("id")?.as_str().map(str::to_owned));
        let Some(id) = id else {
            return true;
        };
        self.reply(
            name,
            "(unreadable)",
            &id,
            Err(AssistantError::InvalidArguments(
                "StarDeck could not read this request".to_owned(),
            )),
            wrap,
        );
        true
    }

    fn on_encoder(&mut self, context: &str, gesture: Gesture, tap: Option<[u32; 2]>) {
        let Some(key) = self.keys.get(context).cloned() else {
            self.deck
                .logger()
                .warn(format!("{gesture:?} on unknown encoder {context}"));
            return;
        };

        if gesture == Gesture::Release {
            self.triggers.release(&self.deck, &self.outbox, context);
        }
        let gesture = match gesture {
            Gesture::Press => {
                self.dial_downs
                    .insert(context.to_owned(), tokio::time::Instant::now());
                gesture
            }
            Gesture::Release => match self.dial_downs.remove(context) {
                Some(since)
                    if tokio::time::Instant::now()
                        .saturating_duration_since(since)
                        .as_millis()
                        >= encoder::HOLD_MS =>
                {
                    Gesture::Hold
                }
                _ => gesture,
            },
            other => other,
        };
        let effect = self.tick.apply_dial(context, &key, gesture, tap);
        match effect {
            Effect::Moved => self
                .deck
                .logger()
                .debug(|| format!("{gesture:?} moved {} {context}", key.kind.as_str())),
            Effect::OwnPress => {
                let press = PressSettings::from_settings(&key.settings).action();
                self.on_dial_action(context, &key.settings, press, true);
            }
            Effect::Fire(action) => {
                self.on_dial_action(
                    context,
                    &key.settings,
                    PressAction::Game(action.to_owned()),
                    true,
                );
            }
            Effect::Turn { clockwise, count } => {
                let action = crate::keys::instruments::turn_action(&key.settings, clockwise);
                for _ in 0..count {
                    // clone: each detent sends its own copy
                    self.on_dial_action(context, &key.settings, action.clone(), false);
                }
            }
            Effect::Ignored(Ignored::Release) => self.on_key_up(context),
            Effect::Ignored(reason) => self
                .deck
                .logger()
                .debug(|| format!("{gesture:?} on {context} ignored: {reason:?}")),
        }
    }

    /// A push or turn that fires; only a push shows the app's check mark.
    fn on_dial_action(
        &mut self,
        context: &str,
        settings: &Settings,
        press: PressAction,
        pushed: bool,
    ) {
        let app_check = pushed && PressEffect::for_dial(settings).uses_app_check();
        self.triggers.set_own_feedback(context, !app_check);
        if self.demo.is_some() {
            if app_check {
                self.deck.show_ok(context);
            }
            return;
        }
        if !pushed
            && matches!(&press, PressAction::Game(action) if trigger::holds_by_default(action))
        {
            self.deck.logger().warn(format!(
                "a turn of {context} cannot fire a hold-to-confirm action; put it on a push"
            ));
            self.deck.show_alert(context);
            return;
        }
        let charge = if pushed {
            trigger::Charge::from_settings(settings)
        } else {
            trigger::Charge::Tap
        };
        self.on_press_action(context, press, app_check, charge);
    }

    fn on_device_connect(&mut self, device: &str, info: &DeviceInfo) {
        if !self.profiles.attach(device, info.device_type) {
            return;
        }
        let known = self.profiles.can_switch(info.device_type);
        self.deck.logger().info(format!(
            "{} attached as {device} ({}x{} keys, {}){}",
            info.name,
            info.size.columns,
            info.size.rows,
            info.device_type,
            if known {
                ""
            } else {
                ", which this build ships no profiles for"
            }
        ));
    }

    fn on_device_disconnect(&mut self, device: &str) {
        self.placements
            .retain(|_, (placed_on, _)| placed_on != device);
        if self.profiles.detach(device) {
            self.deck
                .logger()
                .info(format!("deck {device} was detached"));
        }
    }

    fn on_will_appear(
        &mut self,
        action_uuid: &str,
        context: &str,
        device: &str,
        settings: Settings,
    ) {
        if let Some(switch) = self.install.appeared(device, tokio::time::Instant::now()) {
            self.send_switch(&switch);
        }
        let placed = crate::profiles::placed_page(&settings);
        let key = KeyInstance::new(action_uuid, device, settings);
        if !key.kind.is_implemented() {
            self.deck.logger().warn(format!(
                "action {action_uuid} is not implemented by this build; the key will not update"
            ));
        }
        let kind = key.kind.clone();
        let first_key = self.keys.is_empty();
        self.keys.insert(context.to_owned(), key);
        self.outbox.register(context);
        self.deck.logger().info(format!(
            "{} key appeared ({} live)",
            kind.as_str(),
            self.keys.len()
        ));

        if first_key {
            self.start_game_task();
        }

        if kind == ActionKind::Status {
            // The face draws its own state words; drop any title an earlier build left on the key.
            self.deck.clear_title(context);
        }

        if let Some((old_device, old)) = self.placements.remove(context) {
            self.profiles.note_gone(&old_device, &old);
        }
        if let Some(placed) = placed {
            let note = self
                .profiles
                .note_page(device, &placed, tokio::time::Instant::now());
            if note.page_changed {
                self.tick.set_pages(self.profiles.page_views());
            }
            if self.profiles.take_installed_change() && self.settings_received {
                self.write_installed();
            }
            self.placements
                .insert(context.to_owned(), (device.to_owned(), placed));
        }
    }

    fn on_key_up(&mut self, context: &str) {
        if let Some(since) = self.paging.remove(context) {
            let held = tokio::time::Instant::now()
                .saturating_duration_since(since)
                .as_millis()
                >= crate::keys::page_nav::HOLD_FOR_HOME_MS;
            self.on_page_key(context, held);
            return;
        }
        if let Some(since) = self.dial_downs.remove(context) {
            self.on_nav_key_up(context, since);
            return;
        }
        self.triggers.release(&self.deck, &self.outbox, context);
        let Some((since, action)) = self.charging.remove(context) else {
            return;
        };
        let held = tokio::time::Instant::now().saturating_duration_since(since);
        let ms = u32::try_from(held.as_millis())
            .unwrap_or(trigger::MAX_HOLD_MS)
            .clamp(50, trigger::MAX_HOLD_MS);
        self.deck
            .logger()
            .debug(|| format!("{context}: `{action}` held for {ms} ms"));
        self.triggers
            .press_for(&self.deck, self.game.channel(), &action, context, Some(ms));
    }

    fn on_nav_key_up(&mut self, context: &str, since: tokio::time::Instant) {
        let Some(key) = self.keys.get(context).cloned() else {
            return;
        };
        let gesture = if tokio::time::Instant::now()
            .saturating_duration_since(since)
            .as_millis()
            >= encoder::HOLD_MS
        {
            Gesture::Hold
        } else {
            Gesture::Release
        };
        if self.tick.apply_dial(context, &key, gesture, None) == Effect::Moved {
            self.deck
                .logger()
                .debug(|| format!("{gesture:?} moved navigation {context}"));
        }
    }

    /// Drops in-flight presses when the game task is replaced, so a hold cannot fire on the new link.
    fn drop_press_state(&mut self) {
        self.triggers.cancel_all(&self.deck, &self.outbox);
        self.charging.clear();
        self.paging.clear();
        self.dial_downs.clear();
    }

    fn on_will_disappear(&mut self, context: &str) {
        self.triggers.forget(context);
        self.charging.remove(context);
        self.paging.remove(context);
        self.dial_downs.remove(context);
        self.inspectors.remove(context);
        self.tick.encoders_mut().forget(context);
        if let Some((device, placed)) = self.placements.remove(context) {
            self.profiles.note_gone(&device, &placed);
        }
        if let Some(key) = self.keys.remove(context) {
            self.outbox.forget(context);
            self.deck.logger().info(format!(
                "{} key disappeared ({} live)",
                key.kind.as_str(),
                self.keys.len()
            ));
        }
    }

    fn on_inspector_appear(&mut self, action_uuid: &str, context: &str) {
        self.inspectors
            .insert(context.to_owned(), action_uuid.to_owned());
        let payload = self.inspector_payload();
        self.deck.send(Outbound::SendToPropertyInspector {
            action: action_uuid.to_owned(),
            context: context.to_owned(),
            payload,
        });
    }

    fn on_actions_change(&mut self, live: Option<&[TriggerableAction]>) {
        let drift = live.map(|live| {
            let drift = crate::actions::drift(live);
            self.report_drift(live.len(), &drift);
            drift
        });
        self.drift = drift;
        self.push_to_inspectors();
    }

    fn report_drift(&self, live_count: usize, drift: &Drift) {
        use crate::actions::sample;

        if drift.is_empty() {
            self.deck.logger().debug(|| {
                format!("the game's {live_count} triggerable actions match this build's allowlist")
            });
            return;
        }

        if !drift.missing_from_game.is_empty() {
            self.deck.logger().warn(format!(
                "{} action(s) this build offers are not in the game's allowlist and will report \
                 UNKNOWN_ACTION if a key is bound to one: {}",
                drift.missing_from_game.len(),
                sample(&drift.missing_from_game)
            ));
        }

        if !drift.unknown_to_plugin.is_empty() {
            self.deck.logger().info(format!(
                "the game offers {} action(s) of {live_count} that this build has no label or \
                 artwork for; they are bindable but will show their raw names: {}",
                drift.unknown_to_plugin.len(),
                sample(&drift.unknown_to_plugin)
            ));
        }
    }

    fn push_to_inspectors(&self) {
        if self.inspectors.is_empty() {
            return;
        }
        let payload = self.inspector_payload();
        for (context, action_uuid) in &self.inspectors {
            self.deck.send(Outbound::SendToPropertyInspector {
                action: action_uuid.clone(),
                context: context.clone(),
                payload: payload.clone(),
            });
        }
    }

    fn inspector_payload(&self) -> serde_json::Value {
        let live = self.game.actions();
        let actions = live.as_ref().map(|actions| {
            actions
                .iter()
                .map(|action| {
                    json!({
                        "name": action.action_name,
                        "category": action.category,
                        "holdable": action.holdable,
                    })
                })
                .collect::<Vec<_>>()
        });
        json!({
            "source": if actions.is_some() { "live" } else { "none" },
            "passphrase_refused": self.locked,
            "actions": actions,
            "drift": self.drift.as_ref().map(|drift| json!({
                "unknown_to_plugin": drift.unknown_to_plugin,
                "missing_from_game": drift.missing_from_game,
            })),
            "profile_switch": {
                "enabled": self.settings.auto_profile_switch,
                "prompted": self.settings.auto_profile_switch_prompted,
                "switchable_devices": self.profiles.switchable(),
            },
            "installed_decks": self.profiles.installed(),
            "passphrase_source": self.passphrase_source(),
        })
    }

    fn passphrase_source(&self) -> serde_json::Value {
        match (&self.game_passphrase, &self.settings.passphrase) {
            (Some(found), _) if self.settings.passphrase_from_game => {
                json!({ "game": found.channel })
            }
            (_, Some(_)) => json!("manual"),
            _ => serde_json::Value::Null,
        }
    }

    /// The demo for a capture pins its content when `SC_STREAMDECK_DEMO_AT` holds seconds.
    fn new_demo(&self) -> Demo {
        let now = tokio::time::Instant::now();
        let Ok(text) = std::env::var("SC_STREAMDECK_DEMO_AT") else {
            return Demo::new(now);
        };
        match text.trim().parse::<f32>() {
            Ok(at) if at.is_finite() => Demo::pinned(now, at),
            _ => {
                self.deck.logger().info(format!(
                    "SC_STREAMDECK_DEMO_AT is not a number of seconds ({text:?}); the demo runs live"
                ));
                Demo::new(now)
            }
        }
    }

    fn on_global_settings(&mut self, payload: &Settings) {
        self.raw_globals = payload.as_object().cloned().unwrap_or_default();
        let source_before = self.passphrase_source();
        let first = !self.settings_received;
        let from_game_before = self.settings.passphrase_from_game;
        let (settings, complaints) = GlobalSettings::parse(payload);
        for complaint in complaints {
            self.deck.logger().warn(complaint);
        }

        if self.deck.logger().set_level(settings.log_level) {
            self.deck
                .logger()
                .info(format!("log level is now {}", settings.log_level.as_str()));
        }

        self.outbox.set_max_emit_rate(settings.max_emit_rate);
        self.tick.set_dead_timeout(settings.dead_timeout);
        self.tick.set_intro(settings.key_intro);
        self.tick.set_terrain(settings.terrain);
        if crate::style::Theme::install(settings.theme) {
            self.outbox.invalidate_all();
            self.deck.logger().info("theme changed");
        }

        if settings.demo_mode.is_on() != self.demo.is_some() {
            self.demo = settings.demo_mode.is_on().then(|| self.new_demo());
            self.deck.logger().info(if self.demo.is_some() {
                "demo mode is on; keys show synthetic data and presses are not sent to the game"
            } else {
                "demo mode is off; keys show the game again"
            });
            if self.demo.is_none() {
                // A demo death must not carry over to the game.
                if self.tick.reset_life(self.game.life()).is_some() {
                    self.deck
                        .logger()
                        .info("the player is alive again; clearing the death tint");
                }
            }
        }
        let demo_changed = settings.demo_mode != self.settings.demo_mode;

        if self.profiles.set_enabled(settings.auto_profile_switch) {
            self.deck.logger().info(if settings.auto_profile_switch {
                "profile auto-switching is on; each deck will follow what you are doing"
            } else {
                "profile auto-switching is off; decks stay on the profile you leave them on"
            });
        }
        self.watch.set_delays(settings.auto_switch.delays);
        // clone: kept by both the supervisor and `self.settings`; small, once per save.
        if self.profiles.set_rules(settings.auto_switch.rules.clone()) {
            self.deck
                .logger()
                .info(format!("auto-switch pages: {}", settings.auto_switch.rules));
        }
        self.profiles.set_manual(
            settings.auto_switch.manual,
            settings.auto_switch.manual_return,
            tokio::time::Instant::now(),
        );
        // clone: kept by both the supervisor and `self.settings`; small, once per save.
        if self
            .profiles
            .set_decks_off(settings.auto_switch.decks_off.clone())
        {
            self.deck
                .logger()
                .info(if settings.auto_switch.decks_off.is_empty() {
                    "every deck auto-switches".to_owned()
                } else {
                    format!(
                        "these decks never auto-switch: {}",
                        settings
                            .auto_switch
                            .decks_off
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                });
        }

        self.profiles.set_on_launch(settings.profile_on_launch);
        // clone: compared with the merged set; small, once per save.
        let mut installed = settings.installed_decks.clone();
        installed.extend(self.profiles.installed().iter().cloned());
        let unrecorded = installed != settings.installed_decks;
        self.profiles.set_installed(installed);
        self.profiles.take_installed_change();

        let addr = settings.addr();
        let changed = addr != self.settings.addr();
        self.settings = settings;
        self.settings_received = true;
        if unrecorded {
            self.write_installed();
        }

        if self.settings.passphrase_from_game {
            if (first || !from_game_before) && !self.process.has_exited() {
                self.request_lookup(false);
                if self.game.status() == sc_telemetry_client::ConnectionStatus::Unauthenticated {
                    self.passphrase_poll = Some(tokio::time::Instant::now() + PASSPHRASE_POLL);
                }
            }
        } else {
            self.game_passphrase = None;
            self.last_miss = None;
            self.passphrase_poll = None;
            self.watched = None;
        }
        self.apply_passphrase();
        if self.passphrase_source() != source_before {
            self.push_to_inspectors();
        }

        if demo_changed && self.demo.is_none() && self.tick.reset_staleness().is_some() {
            self.on_stale_change(false);
        }
        if demo_changed {
            self.sync_lock();
        }

        if changed {
            self.deck
                .logger()
                .info(format!("telemetry endpoint is now {addr}"));
            self.game.set_addr(addr, self.deck.logger());
        }
        if std::mem::take(&mut self.pending_launch) {
            self.start_launch();
        }
    }

    fn on_key_down(&mut self, action_uuid: &str, context: &str, _payload_settings: Settings) {
        // A press with no live key must not reach the game: `willAppear` is what registers it.
        let Some(known) = self.keys.get(context) else {
            self.deck.logger().warn(format!(
                "keyDown for {action_uuid} on unknown context {context}"
            ));
            return;
        };
        // Prefer the registry's copy: `keyDown`'s payload shape is unverified.
        let kind = known.kind.clone();
        let settings = known.settings.clone();
        let settings = &settings;

        let effect = PressEffect::from_settings(settings);
        self.triggers
            .set_own_feedback(context, !effect.uses_app_check());
        self.tick.note_press(context);
        let app_check = effect.uses_app_check();

        let game_press = (kind == ActionKind::Status).then(|| GameKeyPress::of(settings));
        let press = if game_press == Some(GameKeyPress::Reconnect) {
            PressAction::Nothing
        } else if matches!(
            kind,
            ActionKind::Gauge | ActionKind::Boost | ActionKind::Annunciator | ActionKind::Status
        ) {
            PressSettings::from_settings(settings).action()
        } else {
            PressAction::Nothing
        };

        if self.demo.is_some()
            && (matches!(kind, ActionKind::Trigger | ActionKind::StateToggle)
                || press != PressAction::Nothing)
        {
            if app_check {
                self.deck.show_ok(context);
            }
            return;
        }

        let to_the_game = matches!(press, PressAction::Game(_))
            || (press == PressAction::Nothing
                && match kind {
                    ActionKind::Trigger => settings::action_name(settings).is_some(),
                    ActionKind::StateToggle => settings::field_id(settings).is_some(),
                    ActionKind::MasterMode
                    | ActionKind::OperatorMode
                    | ActionKind::QuantumDrive => true,
                    ActionKind::Mission => crate::keys::mission::press_action(settings).is_some(),
                    ActionKind::FlightInstrument => {
                        crate::keys::flight::press_action(settings).is_some()
                    }
                    ActionKind::Pilot => crate::keys::pilot::press_action(settings).is_some(),
                    ActionKind::ShipStatus => {
                        crate::keys::ship::key::press_action(settings).is_some()
                    }
                    _ => false,
                });
        if to_the_game && self.game.channel().is_none() {
            self.deck
                .logger()
                .debug(|| format!("press on {context} while the game is not connected: INOP"));
            self.tick.note_inop(context);
            return;
        }

        if press != PressAction::Nothing {
            let charge = trigger::Charge::from_settings(settings);
            self.on_press_action(context, press, app_check, charge);
            return;
        }

        match kind {
            ActionKind::Trigger => {
                let action = settings::action_name(settings)
                    .unwrap_or_default()
                    .to_owned();
                let charge = if crate::actions::is_holdable(&action) {
                    trigger::Charge::from_settings(settings)
                } else {
                    trigger::Charge::Tap
                };
                match charge {
                    trigger::Charge::WhileHeld => {
                        self.charging.insert(
                            context.to_owned(),
                            (tokio::time::Instant::now(), action.clone()), // clone: kept to fire on keyUp
                        );
                    }
                    trigger::Charge::For(ms) => self.triggers.press_for(
                        &self.deck,
                        self.game.channel(),
                        &action,
                        context,
                        Some(ms),
                    ),
                    trigger::Charge::Tap => self.triggers.press_key(
                        &self.deck,
                        &self.outbox,
                        self.game.channel(),
                        &action,
                        context,
                        settings,
                    ),
                }
            }
            ActionKind::StateToggle => {
                let field_id = settings::field_id(settings).unwrap_or_default().to_owned();
                self.on_state_toggle_press(context, &field_id);
            }
            ActionKind::Status => {
                if let Some(press) = game_press {
                    self.on_status_press(context, press);
                }
            }
            ActionKind::Navigation => {
                self.dial_downs
                    .insert(context.to_owned(), tokio::time::Instant::now());
            }
            ActionKind::PageNav => {
                if crate::keys::page_nav::NavKind::from_settings(settings).waits_for_release() {
                    self.paging
                        .insert(context.to_owned(), tokio::time::Instant::now());
                } else {
                    self.on_page_key(context, false);
                }
            }
            ActionKind::MasterMode => {
                let press = crate::keys::master_mode::MasterStyle::from_settings(settings).press;
                let current = {
                    let frame = self.frames.borrow();
                    frame
                        .as_ref()
                        .and_then(crate::keys::master_mode::reading)
                        .map(|(mode, _)| mode)
                };
                self.triggers.press(
                    &self.deck,
                    self.game.channel(),
                    press.action(current),
                    context,
                );
            }
            ActionKind::OperatorMode => {
                let press =
                    crate::keys::operator_mode::OperatorStyle::from_settings(settings).press;
                self.triggers
                    .press(&self.deck, self.game.channel(), press.action(), context);
            }
            ActionKind::QuantumDrive => {
                if let Some(action) = crate::keys::quantum_drive::press_action(settings) {
                    self.triggers
                        .press(&self.deck, self.game.channel(), action, context);
                }
            }
            ActionKind::Mission => {
                if let Some(action) = crate::keys::mission::press_action(settings) {
                    self.triggers
                        .press(&self.deck, self.game.channel(), action, context);
                }
            }
            ActionKind::FlightInstrument => {
                if let Some(action) = crate::keys::flight::press_action(settings) {
                    self.triggers
                        .press(&self.deck, self.game.channel(), action, context);
                }
            }
            ActionKind::Pilot => {
                if let Some(action) = crate::keys::pilot::press_action(settings) {
                    self.triggers
                        .press(&self.deck, self.game.channel(), action, context);
                }
            }
            ActionKind::ShipStatus => {
                if let Some(action) = crate::keys::ship::key::press_action(settings) {
                    self.triggers
                        .press(&self.deck, self.game.channel(), action, context);
                }
            }
            other => {
                self.deck
                    .logger()
                    .debug(|| format!("press on a {} key is not handled yet", other.as_str()));
            }
        }
    }

    fn on_page_key(&mut self, context: &str, held: bool) {
        let Some(key) = self.keys.get(context) else {
            return;
        };
        let target = crate::keys::page_nav::NavKind::from_settings(&key.settings)
            .target(&key.settings, held);
        let device = key.device.clone(); // clone: `navigate` borrows the supervisor mutably
        match self
            .profiles
            .navigate(&device, target, tokio::time::Instant::now())
        {
            Some(switch) => {
                self.send_switch(&switch);
                self.tick.set_pages(self.profiles.page_views());
            }
            None => self
                .deck
                .logger()
                .debug(|| format!("page key {context}: deck {device} has no StarDeck pages")),
        }
    }

    fn on_press_action(
        &mut self,
        context: &str,
        press: PressAction,
        app_check: bool,
        charge: trigger::Charge,
    ) {
        match press {
            PressAction::Nothing => {}
            PressAction::Game(action) if trigger::holds_by_default(&action) => {
                self.triggers.press_key(
                    &self.deck,
                    &self.outbox,
                    self.game.channel(),
                    &action,
                    context,
                    &Settings::Null,
                );
            }
            PressAction::Game(action) => {
                let charge = if crate::actions::is_holdable(&action) {
                    charge
                } else {
                    trigger::Charge::Tap
                };
                match charge {
                    trigger::Charge::WhileHeld => {
                        self.charging
                            .insert(context.to_owned(), (tokio::time::Instant::now(), action));
                    }
                    trigger::Charge::For(ms) => self.triggers.press_for(
                        &self.deck,
                        self.game.channel(),
                        &action,
                        context,
                        Some(ms),
                    ),
                    trigger::Charge::Tap => {
                        self.triggers
                            .press(&self.deck, self.game.channel(), &action, context);
                    }
                }
            }
            PressAction::Keys(shortcut) => {
                let deck = self.deck.clone(); // clone: the blocking task outlives this borrow
                let context = context.to_owned();
                tokio::task::spawn_blocking(move || match crate::press::send(&shortcut) {
                    Ok(()) if app_check => deck.show_ok(&context),
                    Ok(()) => {}
                    Err(error) => {
                        deck.logger().warn(format!(
                            "the keyboard shortcut on {context} failed: {error}"
                        ));
                        deck.show_alert(&context);
                    }
                });
            }
            PressAction::Invalid(error) => {
                self.deck.logger().warn(format!(
                    "the keyboard shortcut on {context} cannot be sent: {error}; fix it in the \
                     key's settings"
                ));
                self.deck.show_alert(context);
            }
        }
    }

    fn on_state_toggle_press(&mut self, context: &str, field_id: &str) {
        use crate::keys::state_toggle::{self, Press, Swallowed};

        if field_id.is_empty() {
            self.deck.logger().warn(format!(
                "state-toggle key {context} has no field configured; pick one in the Property \
                 Inspector"
            ));
            self.deck.show_alert(context);
            return;
        }
        let Some(def) = sc_field_catalog::field(field_id) else {
            self.deck.logger().warn(format!(
                "state-toggle key {context} is bound to `{field_id}`, which this build has no \
                 catalog entry for"
            ));
            self.deck.show_alert(context);
            return;
        };

        // Drop the frame guard before the press spawns its RPC.
        let state = {
            let frame = self.frames.borrow();
            state_toggle::state(def, frame.as_ref())
        };

        match state_toggle::press(def, state) {
            Press::Fire(action) => {
                let action = action.to_owned();
                self.tick.note_toggle_fired(context, state);
                self.triggers
                    .press(&self.deck, self.game.channel(), &action, context);
            }
            Press::Swallow(Swallowed::NotToggleable) => {
                self.deck.logger().warn(format!(
                    "state-toggle key {context} is bound to `{field_id}`, which has no action to \
                     fire"
                ));
                self.deck.show_alert(context);
            }
            Press::Swallow(reason) => self.deck.logger().debug(|| {
                format!(
                    "press on {context} ignored: `{field_id}` is {} ({reason:?})",
                    state.as_str()
                )
            }),
        }
    }

    fn on_status_press(&mut self, context: &str, press: GameKeyPress) {
        let flowing = self.demo.is_some()
            || self.shown_status() == sc_telemetry_client::ConnectionStatus::Connected;
        if let (GameKeyPress::Cycle(starting), true) = (press, flowing) {
            let view = self.tick.encoders_mut().cycle_game_key(context, starting);
            self.deck.logger().info(format!(
                "game key pressed; showing the {} view",
                view.as_str()
            ));
            return;
        }
        self.deck
            .logger()
            .info("game key pressed; reconnecting now");
        self.start_game_task();
        self.game.reconnect_now();
    }

    /// Locks the game keys while the game refuses the passphrase, outside the demo.
    fn sync_lock(&mut self) {
        let locked = self.demo.is_none()
            && self.game.status() == sc_telemetry_client::ConnectionStatus::Unauthenticated;
        if locked != self.locked {
            self.locked = locked;
            self.tick.set_locked(locked);
            self.push_to_inspectors();
        }
    }

    fn report_status(&mut self, status: &sc_telemetry_client::ConnectionStatus) {
        use sc_telemetry_client::ConnectionStatus as Status;

        self.sync_lock();
        match status {
            Status::Unauthenticated => {
                let hint = sc_telemetry_client::PASSPHRASE_HINT;
                self.deck.logger().warn(hint);
                self.deck.logger().set_last_error(Some(hint.to_owned()));
                if self.settings.passphrase_from_game && !self.process.has_exited() {
                    self.request_lookup(false);
                    self.passphrase_poll = Some(tokio::time::Instant::now() + PASSPHRASE_POLL);
                }
            }
            Status::Connected => {
                self.passphrase_poll = None;
                self.launching_until = None;
                self.deck
                    .logger()
                    .info(format!("connected to the game at {}", self.settings.addr()));
                self.deck.logger().set_last_error(None);
                self.last_disconnect = None;
            }
            Status::Connecting => self
                .deck
                .logger()
                .debug(|| format!("dialling {}", self.settings.addr())),
            Status::Stale => self
                .deck
                .logger()
                .warn("telemetry frames stopped changing; the game may be at the main menu"),
            Status::Disconnected { last_error } => match last_error {
                Some(error) if self.last_disconnect.as_ref() == Some(error) => {
                    self.deck
                        .logger()
                        .debug(|| format!("still disconnected: {error}"));
                }
                Some(error) => {
                    self.deck.logger().warn(format!("disconnected: {error}"));
                    self.deck.logger().set_last_error(Some(error.clone()));
                    self.last_disconnect = Some(error.clone()); // clone: kept to compare the next one
                    self.log_setup_hint();
                }
                None => self
                    .deck
                    .logger()
                    .info("the game closed the telemetry stream"),
            },
        }
    }

    fn launching(&self) -> bool {
        use sc_telemetry_client::ConnectionStatus as Status;
        self.launching_until
            .is_some_and(|until| tokio::time::Instant::now() < until)
            && matches!(
                self.game.status(),
                Status::Connecting | Status::Disconnected { .. }
            )
    }

    fn on_application_launch(&mut self, application: &str) {
        if self.process.launched(application) != Some(Edge::Launched) {
            return;
        }
        if self.settings_received {
            self.start_launch();
        } else {
            self.pending_launch = true;
        }
    }

    fn start_launch(&mut self) {
        self.deck.logger().info("Star Citizen started");
        let deadline = tokio::time::Instant::now() + self.launch_window;
        self.launching_until = Some(deadline);
        self.game.relaunch(deadline, self.deck.logger());

        let plan = self.profiles.launch_switches();
        for device in plan.not_installed {
            if !self.launch_unknown_logged.contains(&device) {
                self.deck.logger().info(format!(
                    "deck {device} has not shown StarDeck yet; open it once or use Install"
                ));
                self.launch_unknown_logged.insert(device);
            }
        }
        if !plan.switches.is_empty() {
            self.deck.logger().info(format!(
                "opening StarDeck on {} deck(s) as the game starts",
                plan.switches.len()
            ));
        }
        for switch in &plan.switches {
            self.send_switch(switch);
        }

        if self.settings.passphrase_from_game {
            self.request_lookup(false);
        }
    }

    fn on_launch_tick(&mut self, now: tokio::time::Instant) {
        if self.launching_until.is_some_and(|until| now >= until) {
            self.launching_until = None;
        }
        let Some(due) = self.passphrase_poll else {
            return;
        };
        if now < due {
            return;
        }
        if self.game.status() == sc_telemetry_client::ConnectionStatus::Unauthenticated {
            self.request_lookup(true);
            self.passphrase_poll = Some(now + PASSPHRASE_POLL);
        } else {
            self.passphrase_poll = None;
        }
    }

    fn request_lookup(&mut self, poll: bool) {
        let now = tokio::time::Instant::now();
        let known = if poll { self.watched.clone() } else { None }; // clone: sent to the blocking task
        if poll
            && known.is_none()
            && self
                .last_blind_lookup
                .is_some_and(|at| now < at + BLIND_POLL_GAP)
        {
            return;
        }
        if self.lookup_running {
            self.lookup_queued |= !poll;
            return;
        }
        self.lookup_running = true;
        if known.is_none() {
            self.last_blind_lookup = Some(now);
        }
        let root = self.game_root.clone(); // clone: sent to the blocking task
        let results = self.lookup_tx.clone(); // clone: the task outlives this borrow
        tokio::spawn(async move {
            let outcome = tokio::task::spawn_blocking(move || look_up(root, known))
                .await
                .unwrap_or(Lookup::Done {
                    result: Err(Miss::NoProfile),
                    watched: None,
                });
            let _ = results.send(outcome);
        });
    }

    fn on_lookup(&mut self, outcome: Lookup) {
        self.lookup_running = false;
        if !self.settings.passphrase_from_game {
            self.lookup_queued = false;
            return;
        }
        let result = match outcome {
            Lookup::Unchanged => None,
            Lookup::Done { result, watched } => {
                self.watched = watched;
                Some(result)
            }
        };
        match result {
            None => {}
            Some(Ok(found)) => {
                let new = self.game_passphrase.as_ref().is_none_or(|old| {
                    old.channel != found.channel || old.passphrase != found.passphrase
                });
                if new {
                    self.deck.logger().info(format!(
                        "passphrase read from the game profile ({})",
                        found.channel
                    ));
                }
                self.last_miss = None;
                self.game_passphrase = Some(found);
                self.apply_passphrase();
                if new {
                    self.push_to_inspectors();
                }
            }
            Some(Err(miss)) => self.note_miss(miss),
        }
        if std::mem::take(&mut self.lookup_queued) {
            self.request_lookup(false);
        }
    }

    fn note_miss(&mut self, miss: Miss) {
        if self.last_miss == Some(miss) {
            return;
        }
        self.last_miss = Some(miss);
        let logger = self.deck.logger();
        match miss {
            Miss::NoGame | Miss::NoProfile => logger.info("game profile not found"),
            Miss::NoPassphrase => logger.info("no passphrase in the game profile"),
            Miss::Invalid => logger.warn("the game profile's passphrase is not valid"),
        }
    }

    fn on_application_exit(&mut self, application: &str) {
        if self.process.terminated(application) == Some(Edge::Exited) {
            self.passphrase_poll = None;
            self.pending_launch = false;
        }
    }

    fn apply_passphrase(&mut self) {
        // clone: the supervisor keeps its own copy to dial with
        let passphrase = match &self.game_passphrase {
            Some(found) if self.settings.passphrase_from_game => Some(found.passphrase.clone()),
            _ => self.settings.passphrase.clone(),
        };
        self.game.set_passphrase(passphrase, self.deck.logger());
    }

    fn write_installed(&mut self) {
        let ids = self
            .profiles
            .installed()
            .iter()
            .map(|id| serde_json::Value::String(id.clone()))
            .collect();
        self.raw_globals.insert(
            settings::INSTALLED_DECKS.to_owned(),
            serde_json::Value::Array(ids),
        );
        self.deck.logger().debug(|| {
            format!(
                "recording the decks that showed StarDeck: {:?}",
                self.profiles.installed()
            )
        });
        self.deck.send(Outbound::SetGlobalSettings {
            context: self.args.plugin_uuid.clone(),
            // clone: the map stays the base of the next write
            payload: serde_json::Value::Object(self.raw_globals.clone()),
        });
        self.push_to_inspectors();
    }

    fn log_setup_hint(&mut self) {
        if self.setup_hint_logged {
            return;
        }
        self.setup_hint_logged = true;
        self.deck.logger().warn(
            "if the game is running, check that `server.game.telemetry.enabled = 1` is in \
             the user.cfg file in the game's installation folder",
        );
    }

    fn start_game_task(&mut self) {
        if self.game.is_running() {
            return;
        }
        if !self.settings_received {
            self.deck.logger().debug(|| {
                "starting the game task before global settings arrived; using defaults".to_owned()
            });
        }
        self.deck.logger().info(format!(
            "connecting to the game telemetry service at {}",
            self.game.addr()
        ));
        self.game.start();
    }
}

/// The local UTC clock in Unix milliseconds; 0 if the clock reads before 1970.
fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

fn describe(event: &Inbound, raw: &str) -> String {
    let name = event_name(raw).unwrap_or_else(|| "(unnamed)".to_owned());
    let ids = event.ids();
    match (ids.action, ids.context) {
        (Some(action), Some(context)) => format!("<- {name} {action} {context}"),
        (None, Some(context)) => format!("<- {name} {context}"),
        _ => match ids.device {
            Some(device) => format!("<- {name} device {device}"),
            None => format!("<- {name}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn describe_names_the_event_and_its_ids() {
        let raw = r#"{"event":"willAppear","action":"com.cloudimperiumgames.stardeck.trigger",
            "context":"ctx","device":"dev","payload":{}}"#;
        let event = serde_json::from_str::<Inbound>(raw).expect("captured shape");
        assert_eq!(
            describe(&event, raw),
            "<- willAppear com.cloudimperiumgames.stardeck.trigger ctx"
        );
    }

    #[test]
    fn describe_falls_back_to_the_device_or_the_bare_name() {
        let raw = r#"{"event":"systemDidWakeUp"}"#;
        let event = serde_json::from_str::<Inbound>(raw).expect("captured shape");
        assert_eq!(describe(&event, raw), "<- systemDidWakeUp");

        let raw = r#"{"event":"deviceDidDisconnect","device":"dev"}"#;
        let event = serde_json::from_str::<Inbound>(raw).expect("captured shape");
        assert_eq!(describe(&event, raw), "<- deviceDidDisconnect device dev");
    }

    #[test]
    fn the_handle_emits_exactly_the_command_it_is_asked_for() {
        let (tx, mut rx) = unbounded_channel();
        let deck = DeckHandle::new(tx, Arc::new(Logger::new(unbounded_channel().0)));

        deck.show_ok("ctx");
        deck.show_alert("ctx");
        deck.set_state("ctx", 2);
        deck.clear_title("ctx");

        assert_eq!(rx.try_recv().expect("showOk"), Outbound::show_ok("ctx"));
        assert_eq!(
            rx.try_recv().expect("showAlert"),
            Outbound::show_alert("ctx")
        );
        assert_eq!(
            rx.try_recv().expect("setState"),
            Outbound::set_state("ctx", 2)
        );
        assert_eq!(
            rx.try_recv().expect("setTitle"),
            Outbound::clear_title("ctx")
        );
    }
}
