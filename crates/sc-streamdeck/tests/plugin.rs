mod common;

use std::time::Duration;

use common::{
    game_faces, is_set_title, log_line, shows_game_face, FakeApp, GameFace, PLUGIN_UUID, STATUS,
    TRIGGER,
};
use sc_telemetry_mock::MockServer;
use sc_telemetry_proto::v1::TriggerGameActionStatus;
use serde_json::json;

const KEY: &str = "CONTEXT000000000000000000000001";
const OTHER_KEY: &str = "CONTEXT000000000000000000000002";

async fn game() -> MockServer {
    MockServer::builder()
        .actions([("v_lights", "lights_controller")])
        .trigger_status(TriggerGameActionStatus::Ok)
        .hang()
        .start()
        .await
}

#[tokio::test]
async fn the_plugin_registers_and_asks_for_its_settings() {
    let mut app = FakeApp::start().await;

    let request = app
        .wait_for(|command| command["event"] == "getGlobalSettings")
        .await;
    assert_eq!(
        request["context"], PLUGIN_UUID,
        "plugin-wide settings are addressed to the plugin UUID, not to a key"
    );

    app.shutdown().await;
}

#[tokio::test]
async fn nothing_is_dialled_until_a_key_appears() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;

    app.collect_quietly().await;
    assert!(
        game.counters().list_actions_calls.is_empty(),
        "the plugin dialled before any key existed"
    );

    app.will_appear(TRIGGER, KEY, json!({ "action_name": "v_lights" }))
        .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.shutdown().await;
}

#[tokio::test]
async fn the_status_key_follows_the_connection() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;

    app.will_appear(STATUS, KEY, json!({})).await;

    let cleared = app.wait_for(|command| is_set_title(command, KEY)).await;
    assert!(
        cleared["payload"]["title"].is_null(),
        "a working connection needs no tooltip: {cleared}"
    );
    let in_game = game_faces(GameFace::InGame, false);
    app.wait_for(|command| shows_game_face(command, KEY, &in_game))
        .await;

    app.shutdown().await;
}

#[tokio::test]
async fn a_disconnect_writes_no_text_on_the_status_key() {
    let game = MockServer::builder()
        .actions([("v_lights", "lights_controller")])
        .frames(sc_telemetry_mock::sample_frames(1))
        .interval(Duration::from_millis(5))
        .abort()
        .start()
        .await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    app.will_appear(STATUS, KEY, json!({})).await;

    app.wait_for(|command| {
        log_line(command).is_some_and(|line| {
            line.contains("disconnected:") || line.contains("closed the telemetry stream")
        })
    })
    .await;
    let seen = app.collect_for(Duration::from_secs(2)).await;
    assert!(
        !seen
            .iter()
            .any(|command| is_set_title(command, KEY) && !command["payload"]["title"].is_null()),
        "the disconnected picture carries no text: {seen:?}"
    );

    app.shutdown().await;
}

#[tokio::test]
async fn pressing_the_status_key_forces_a_redial() {
    let game = MockServer::builder()
        .fail_list_actions(tonic::Code::Unimplemented, "not the game")
        .start()
        .await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    app.will_appear(STATUS, KEY, json!({})).await;

    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;
    let before = game.counters().list_actions_calls.len();

    app.key_down(STATUS, KEY, json!({})).await;
    game.wait_for_list_actions_calls(before + 1, Duration::from_secs(5))
        .await;

    app.shutdown().await;
}

#[tokio::test]
async fn a_trigger_press_reaches_the_game_and_reports_back() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    app.will_appear(
        TRIGGER,
        KEY,
        json!({ "action_name": "v_lights", "press_effect": "check" }),
    )
    .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.key_down(
        TRIGGER,
        KEY,
        json!({ "action_name": "v_lights", "press_effect": "check" }),
    )
    .await;

    let feedback = app.wait_for(|command| command["event"] == "showOk").await;
    assert_eq!(feedback["context"], KEY);
    assert_eq!(game.counters().trigger_calls, vec!["v_lights".to_owned()]);

    app.shutdown().await;
}

#[tokio::test]
async fn a_gauge_given_a_game_action_fires_it() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    let settings = json!({
        "field_id": "alt",
        "press_kind": "game",
        "press_action": "v_lights",
        "press_effect": "check"
    });
    app.will_appear(sc_streamdeck::keys::GAUGE, KEY, settings.clone())
        .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.key_down(sc_streamdeck::keys::GAUGE, KEY, settings)
        .await;

    let feedback = app.wait_for(|command| command["event"] == "showOk").await;
    assert_eq!(feedback["context"], KEY);
    assert_eq!(game.counters().trigger_calls, vec!["v_lights".to_owned()]);

    app.shutdown().await;
}

async fn trigger_calls_after(game: &MockServer, wait: Duration) -> Vec<String> {
    tokio::time::sleep(wait).await;
    game.counters().trigger_calls
}

#[tokio::test]
async fn a_gauge_given_self_destruct_fires_it_only_after_the_hold() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    let settings = json!({
        "field_id": "alt",
        "press_kind": "game",
        "press_action": "v_self_destruct",
    });
    app.will_appear(sc_streamdeck::keys::GAUGE, KEY, settings.clone())
        .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.key_down(sc_streamdeck::keys::GAUGE, KEY, settings)
        .await;

    assert!(trigger_calls_after(&game, Duration::from_millis(700))
        .await
        .is_empty());
    assert_eq!(
        trigger_calls_after(&game, Duration::from_millis(1500)).await,
        vec!["v_self_destruct".to_owned()]
    );

    app.shutdown().await;
}

#[tokio::test]
async fn a_gauge_given_eject_released_early_never_fires_it() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    let settings = json!({
        "field_id": "alt",
        "press_kind": "game",
        "press_action": "v_eject",
    });
    app.will_appear(sc_streamdeck::keys::GAUGE, KEY, settings.clone())
        .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.key_down(sc_streamdeck::keys::GAUGE, KEY, settings.clone())
        .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    app.key_up(sc_streamdeck::keys::GAUGE, KEY, settings).await;

    assert!(trigger_calls_after(&game, Duration::from_millis(2000))
        .await
        .is_empty());

    app.shutdown().await;
}

#[tokio::test]
async fn a_gauge_press_with_feedback_off_fires_without_the_check_mark() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    let settings = json!({
        "field_id": "alt",
        "press_kind": "game",
        "press_action": "v_lights",
        "press_effect": "none",
    });
    app.will_appear(sc_streamdeck::keys::GAUGE, KEY, settings.clone())
        .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.key_down(sc_streamdeck::keys::GAUGE, KEY, settings)
        .await;
    let seen = app.collect_for(Duration::from_millis(1000)).await;

    assert_eq!(game.counters().trigger_calls, vec!["v_lights".to_owned()]);
    assert!(
        !seen.iter().any(|command| command["event"] == "showOk"),
        "a ✓ was shown with feedback off"
    );

    app.shutdown().await;
}

#[tokio::test]
async fn pressing_a_connected_game_key_steps_its_view_without_redialling() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    app.will_appear(STATUS, KEY, json!({})).await;
    let in_game = game_faces(GameFace::InGame, false);
    app.wait_for(|command| shows_game_face(command, KEY, &in_game))
        .await;

    app.key_down(STATUS, KEY, json!({})).await;
    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("showing the FPS view"))
    })
    .await;
    app.key_down(STATUS, KEY, json!({})).await;
    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("showing the server FPS view"))
    })
    .await;
    assert_eq!(game.counters().list_actions_calls.len(), 1);

    let reconnect = json!({ "press_kind": "reconnect" });
    app.will_appear(STATUS, KEY, reconnect.clone()).await;
    app.key_down(STATUS, KEY, reconnect).await;
    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("game key pressed; reconnecting now"))
    })
    .await;

    app.shutdown().await;
}

#[tokio::test]
async fn a_status_key_given_an_action_fires_it_instead_of_reconnecting() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    let settings = json!({ "press_action": "v_lights", "press_effect": "check" });
    app.will_appear(STATUS, KEY, settings.clone()).await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.key_down(STATUS, KEY, settings).await;
    app.wait_for(|command| command["event"] == "showOk").await;
    assert_eq!(game.counters().trigger_calls, vec!["v_lights".to_owned()]);
    assert_eq!(game.counters().list_actions_calls.len(), 1);

    app.shutdown().await;
}

#[tokio::test]
async fn a_trigger_press_before_the_game_is_up_shows_inop_and_then_its_own_face() {
    let mut app = FakeApp::start().await;
    app.send_global_settings("127.0.0.1:1", "debug").await;
    app.will_appear(TRIGGER, KEY, json!({ "action_name": "v_lights" }))
        .await;
    app.collect_quietly().await;

    app.key_down(TRIGGER, KEY, json!({ "action_name": "v_lights" }))
        .await;

    let inop = sc_streamdeck::render::inop::image().expect("the INOP face renders");
    let inop = serde_json::to_value(&inop).expect("an image serialises");
    let shown = app
        .wait_for(|command| command["event"] == "setImage" && command["context"] == KEY)
        .await;
    assert_eq!(shown["payload"]["image"], inop);

    let after = app
        .wait_for(|command| command["event"] == "setImage" && command["context"] == KEY)
        .await;
    assert_ne!(
        after["payload"]["image"], inop,
        "INOP gives way to the key's own face"
    );
    assert!(
        !app.collect_quietly()
            .await
            .iter()
            .any(|command| command["event"] == "showAlert"),
        "INOP replaces the app's alert"
    );

    app.shutdown().await;
}

#[tokio::test]
async fn a_key_down_before_will_appear_does_not_reach_the_game() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;

    app.key_down(TRIGGER, KEY, json!({ "action_name": "v_lights" }))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        game.counters().trigger_calls.is_empty(),
        "an unregistered key must not fire a game action"
    );

    let settings = json!({ "action_name": "v_lights", "press_effect": "check" });
    app.will_appear(TRIGGER, KEY, settings.clone()).await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;
    app.key_down(TRIGGER, KEY, settings).await;
    app.wait_for(|command| command["event"] == "showOk").await;
    assert_eq!(game.counters().trigger_calls, vec!["v_lights".to_owned()]);

    app.shutdown().await;
}

#[tokio::test]
async fn a_key_up_without_a_key_down_sends_nothing() {
    let game = game().await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    app.will_appear(TRIGGER, KEY, json!({ "action_name": "v_lights" }))
        .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;

    app.key_up(TRIGGER, KEY, json!({ "action_name": "v_lights" }))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(game.counters().trigger_calls.is_empty());

    app.shutdown().await;
}

#[tokio::test]
async fn the_status_key_reconnects_a_hung_stream() {
    let game = MockServer::builder()
        .actions([("v_lights", "lights_controller")])
        .frames(sc_telemetry_mock::sample_frames(1))
        .interval(Duration::from_millis(5))
        .hang()
        .start()
        .await;
    let mut app = FakeApp::start().await;
    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    app.will_appear(STATUS, KEY, json!({ "press_kind": "reconnect" }))
        .await;
    game.wait_for_stream_opens(1, Duration::from_secs(5)).await;

    app.key_down(STATUS, KEY, json!({ "press_kind": "reconnect" }))
        .await;
    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("game key pressed; reconnecting now"))
    })
    .await;
    game.wait_for_stream_opens(2, Duration::from_secs(3)).await;

    app.shutdown().await;
}

#[tokio::test]
async fn keys_are_registered_and_torn_down() {
    let mut app = FakeApp::start().await;
    app.send_global_settings("127.0.0.1:1", "debug").await;

    app.will_appear(TRIGGER, KEY, json!({})).await;
    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("trigger key appeared (1 live)"))
    })
    .await;

    app.will_appear(STATUS, OTHER_KEY, json!({})).await;
    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("status key appeared (2 live)"))
    })
    .await;

    app.will_disappear(TRIGGER, KEY).await;
    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("trigger key disappeared (1 live)"))
    })
    .await;

    app.shutdown().await;
}

#[tokio::test]
async fn the_log_level_setting_is_obeyed() {
    let mut app = FakeApp::start().await;

    app.will_appear(TRIGGER, KEY, json!({})).await;
    let quiet = app.collect_quietly().await;
    let lines: Vec<&str> = quiet.iter().filter_map(log_line).collect();
    assert!(
        lines.is_empty(),
        "the default level must not log routine events: {lines:?}"
    );

    app.send_global_settings("127.0.0.1:1", "debug").await;
    app.will_appear(TRIGGER, OTHER_KEY, json!({})).await;
    app.wait_for(|command| log_line(command).is_some_and(|line| line.starts_with("DEBUG <- ")))
        .await;

    app.send_global_settings("127.0.0.1:1", "error").await;
    app.collect_quietly().await;
    app.will_disappear(TRIGGER, OTHER_KEY).await;
    let quiet = app.collect_quietly().await;
    let lines: Vec<&str> = quiet.iter().filter_map(log_line).collect();
    assert!(lines.is_empty(), "the level went back down: {lines:?}");

    app.shutdown().await;
}

#[tokio::test]
async fn an_endpoint_change_redials() {
    let game = game().await;
    let mut app = FakeApp::start().await;

    app.will_appear(STATUS, KEY, json!({})).await;
    app.collect_quietly().await;
    assert!(game.counters().list_actions_calls.is_empty());

    app.send_global_settings(&game.addr().to_string(), "debug")
        .await;
    game.wait_for_list_actions_calls(1, Duration::from_secs(5))
        .await;
    let in_game = game_faces(GameFace::InGame, false);
    app.wait_for(|command| shows_game_face(command, KEY, &in_game))
        .await;

    app.shutdown().await;
}

#[tokio::test]
async fn an_unmodelled_event_is_ignored() {
    let mut app = FakeApp::start().await;
    app.send_global_settings("127.0.0.1:1", "debug").await;

    app.send(json!({ "event": "somethingNewInSevenPointOne", "payload": { "x": 1 } }))
        .await;
    app.will_appear(TRIGGER, KEY, json!({})).await;

    app.wait_for(|command| {
        log_line(command).is_some_and(|line| line.contains("trigger key appeared"))
    })
    .await;

    app.shutdown().await;
}
