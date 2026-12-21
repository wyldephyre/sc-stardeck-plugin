// SPDX-FileCopyrightText: Cloud Imperium Games
//
// SPDX-License-Identifier: LicenseRef-StarCitizen-Developer-Terms

use std::time::{Duration, Instant};

use sc_telemetry_client::{
    connect, list_triggerable_actions,
    stream::{self, ChannelReceiver, ConnectionStatus, GameTask},
    trigger_game_action, ClientError, Passphrase, CONNECT_TIMEOUT, RPC_TIMEOUT,
};
use sc_telemetry_mock::{
    sample_frame_heart_rate, sample_frames, AfterFrames, ListActions, MockServer,
};
use sc_telemetry_proto::v1::{
    game_event::GameEventType, ActorContract, ActorFrame, ActorState, ContractDetails, EventsFrame,
    GameEvent, TelemetryStreamResponse, TriggerGameActionStatus,
};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

struct TaskGuard(GameTask);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct SpawnGuard(JoinHandle<()>);

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type Channels = (
    watch::Receiver<Option<TelemetryStreamResponse>>,
    watch::Receiver<ConnectionStatus>,
    ChannelReceiver,
    TaskGuard,
);

fn dial(mock: &MockServer, passphrase: Option<&str>) -> stream::Dial {
    stream::Dial {
        addr: mock.addr().to_string(),
        passphrase: passphrase.map(|p| Passphrase::parse(p).expect("valid").expect("not blank")),
        after_rejection: false,
        fast_until: None,
    }
}

fn spawn_against(mock: &MockServer) -> Channels {
    let (senders, receivers) = stream::channels();
    let task = stream::spawn(dial(mock, None), senders);
    (
        receivers.frames,
        receivers.status,
        receivers.channel,
        TaskGuard(task),
    )
}

async fn wait_for_status(
    status_rx: &mut watch::Receiver<ConnectionStatus>,
    want: &ConnectionStatus,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if *status_rx.borrow_and_update() == *want {
            return;
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("status never reached {want:?} within {timeout:?}"));
        if tokio::time::timeout(remaining, status_rx.changed())
            .await
            .is_err()
        {
            panic!("status never reached {want:?} within {timeout:?}");
        }
    }
}

#[tokio::test]
async fn frames_land_in_the_watch_channel() {
    let mock = MockServer::builder()
        .frames(sample_frames(3))
        .interval(Duration::from_millis(10))
        .hang()
        .actions([("v_lights", "lights_controller")])
        .start()
        .await;

    let (mut frame_rx, mut status_rx, _channel_rx, _task) = spawn_against(&mock);
    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;

    let mut observed: Vec<f32> = Vec::new();
    let collect = async {
        loop {
            if let Some(rate) = frame_rx
                .borrow_and_update()
                .as_ref()
                .and_then(sample_frame_heart_rate)
            {
                if observed.last() != Some(&rate) {
                    observed.push(rate);
                }
                if rate == 62.0 {
                    return;
                }
            }
            frame_rx.changed().await.expect("frame channel stays open");
        }
    };
    tokio::time::timeout(Duration::from_secs(5), collect)
        .await
        .expect("all three frames within 5s");

    assert_eq!(observed.last(), Some(&62.0), "observed: {observed:?}");
    assert!(
        observed.windows(2).all(|pair| pair[0] < pair[1]),
        "frames arrived out of order: {observed:?}"
    );
    assert!(
        observed.iter().all(|rate| (60.0..=62.0).contains(rate)),
        "unexpected frame content: {observed:?}"
    );
    assert_eq!(
        mock.counters().stream_opens,
        1,
        "the stream should not have been reopened"
    );
}

#[tokio::test]
async fn the_last_frame_is_retracted_when_the_session_ends() {
    let mock = MockServer::builder()
        .frames(sample_frames(2))
        .interval(Duration::from_millis(100))
        .end_stream()
        .actions([("v_lights", "lights_controller")])
        .start()
        .await;

    let (mut frame_rx, mut status_rx, _channel_rx, _task) = spawn_against(&mock);

    let deadline = Instant::now() + Duration::from_secs(5);
    while frame_rx.borrow_and_update().is_none() {
        assert!(Instant::now() < deadline, "no frame was ever published");
        frame_rx.changed().await.expect("the watch stays open");
    }

    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::disconnected(),
        Duration::from_secs(5),
    )
    .await;
    assert!(
        frame_rx.borrow().is_none(),
        "a frame from a session that is over is not data"
    );
}

#[tokio::test]
async fn list_triggerable_actions_returns_the_allowlist() {
    let mock = MockServer::builder()
        .actions([("v_lights", "lights_controller"), ("mobiglas", "player")])
        .start()
        .await;

    let channel = connect(&mock.addr().to_string(), None)
        .await
        .expect("connect to mock");
    let actions = list_triggerable_actions(&channel)
        .await
        .expect("list actions");

    let names: Vec<&str> = actions.iter().map(|a| a.action_name.as_str()).collect();
    assert_eq!(names, vec!["v_lights", "mobiglas"]);
    assert_eq!(actions[0].category, "lights_controller");
}

#[tokio::test]
async fn a_message_over_the_size_limit_fails_the_call() {
    let huge_name = "a".repeat(sc_telemetry_client::MAX_MESSAGE_BYTES + 1);
    let mock = MockServer::builder()
        .actions([(huge_name.as_str(), "player")])
        .start()
        .await;

    let channel = connect(&mock.addr().to_string(), None)
        .await
        .expect("connect to mock");
    let err = list_triggerable_actions(&channel)
        .await
        .expect_err("a message over the limit must not decode");
    assert!(
        matches!(&err, ClientError::Rpc(status) if status.code() == tonic::Code::OutOfRange),
        "{err:?}"
    );
}

#[tokio::test]
async fn every_trigger_status_maps_back_to_its_variant() {
    let statuses = [
        TriggerGameActionStatus::Unspecified,
        TriggerGameActionStatus::Ok,
        TriggerGameActionStatus::UnknownAction,
        TriggerGameActionStatus::MapInactive,
        TriggerGameActionStatus::RateLimited,
        TriggerGameActionStatus::Failed,
    ];

    let mut builder = MockServer::builder();
    for status in statuses {
        builder = builder.trigger_status_for(status.as_str_name(), status);
    }
    let mock = builder.start().await;

    let channel = connect(&mock.addr().to_string(), None)
        .await
        .expect("connect to mock");
    for expected in statuses {
        let actual = trigger_game_action(&channel, expected.as_str_name(), None)
            .await
            .expect("trigger succeeds at the RPC level");
        assert_eq!(
            actual,
            expected,
            "{} round-tripped wrong",
            expected.as_str_name()
        );
    }

    let calls = mock.counters().trigger_calls;
    let expected_calls: Vec<String> = statuses
        .iter()
        .map(|s| s.as_str_name().to_owned())
        .collect();
    assert_eq!(calls, expected_calls);
}

#[tokio::test]
async fn wait_for_trigger_calls_returns_once_the_press_arrives() {
    let mock = MockServer::builder().start().await;
    let channel = connect(&mock.addr().to_string(), None)
        .await
        .expect("connect to mock");

    let press = tokio::spawn(async move { trigger_game_action(&channel, "v_lights", None).await });

    let calls = mock.wait_for_trigger_calls(1, Duration::from_secs(5)).await;
    assert_eq!(calls, vec!["v_lights".to_owned()]);
    press.await.expect("press task").expect("trigger succeeds");
}

#[tokio::test]
async fn a_failing_trigger_rpc_surfaces_as_an_error() {
    let mock = MockServer::builder()
        .fail_trigger(tonic::Code::PermissionDenied, "trigger_actions_enabled=0")
        .start()
        .await;

    let channel = connect(&mock.addr().to_string(), None)
        .await
        .expect("connect to mock");
    let error = trigger_game_action(&channel, "v_lights", None)
        .await
        .expect_err("a failed RPC is not a status");

    match error {
        ClientError::Rpc(status) => {
            assert_eq!(status.code(), tonic::Code::PermissionDenied);
        }
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

#[tokio::test]
async fn connected_is_withheld_until_list_triggerable_actions_succeeds() {
    let mock = MockServer::builder()
        .frames(sample_frames(3))
        .interval(Duration::from_millis(10))
        .fail_list_actions(tonic::Code::Unimplemented, "some other listener")
        .start()
        .await;

    let (frame_rx, status_rx, _channel_rx, _task) = spawn_against(&mock);

    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(500) {
        assert_ne!(
            *status_rx.borrow(),
            ConnectionStatus::Connected,
            "reported connected without a successful ListTriggerableActions"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let counters = mock.counters();
    assert!(
        !counters.list_actions_calls.is_empty(),
        "should have tried at least once"
    );
    assert_eq!(
        counters.stream_opens, 0,
        "the stream must not be opened before the service is proven to be the game"
    );
    assert!(
        frame_rx.borrow().is_none(),
        "no frames should have been published"
    );

    mock.reconfigure(|behaviour| behaviour.list_actions = ListActions::Ok(Vec::new()));

    let mut status_rx = status_rx;
    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
    mock.wait_for_stream_opens(1, Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_listener_that_never_answers_the_probe_is_abandoned_and_retried() {
    let mock = MockServer::builder()
        .frames(sample_frames(3))
        .list_actions(ListActions::Hang)
        .start()
        .await;

    let (_frame_rx, status_rx, _channel_rx, _task) = spawn_against(&mock);

    mock.wait_for_list_actions_calls(2, RPC_TIMEOUT + Duration::from_secs(5))
        .await;
    assert_ne!(*status_rx.borrow(), ConnectionStatus::Connected);
    assert_eq!(mock.counters().stream_opens, 0);
}

#[tokio::test]
async fn the_live_channel_is_published_while_connected_and_withdrawn_on_teardown() {
    let mock = MockServer::builder()
        .frames(sample_frames(1))
        .interval(Duration::from_millis(5))
        .abort()
        .actions([("v_lights", "lights_controller")])
        .start()
        .await;

    let (_frame_rx, mut status_rx, mut channel_rx, _task) = spawn_against(&mock);
    assert!(
        channel_rx.borrow_and_update().is_none(),
        "no channel may be published before a session proves the listener is the game"
    );

    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;

    let published = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if channel_rx.borrow_and_update().is_some() {
                return;
            }
            channel_rx
                .changed()
                .await
                .expect("channel watch stays open");
        }
    })
    .await;
    assert!(
        published.is_ok(),
        "reaching Connected must publish a channel"
    );

    let withdrawn = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if channel_rx.borrow_and_update().is_none() {
                return;
            }
            channel_rx
                .changed()
                .await
                .expect("channel watch stays open");
        }
    })
    .await;
    assert!(
        withdrawn.is_ok(),
        "a torn-down session must withdraw its channel"
    );
}

#[tokio::test]
async fn aborting_the_task_withdraws_the_channel() {
    let mock = MockServer::builder()
        .frames(sample_frames(1))
        .interval(Duration::from_millis(5))
        .hang()
        .actions([("v_lights", "lights_controller")])
        .start()
        .await;

    let (senders, mut receivers) = stream::channels();
    let task = stream::spawn(dial(&mock, None), senders);

    tokio::time::timeout(Duration::from_secs(5), async {
        while receivers.channel.borrow_and_update().is_none() {
            receivers
                .channel
                .changed()
                .await
                .expect("channel watch stays open");
        }
    })
    .await
    .expect("a channel is published within 5s");

    task.abort();

    tokio::time::timeout(Duration::from_secs(5), async {
        while receivers.channel.borrow_and_update().is_some() {
            receivers
                .channel
                .changed()
                .await
                .expect("channel watch stays open");
        }
    })
    .await
    .expect("aborting withdraws the channel within 5s");
}

#[tokio::test]
async fn reconnect_now_ends_a_hung_live_session() {
    let mock = MockServer::builder()
        .frames(sample_frames(1))
        .interval(Duration::from_millis(5))
        .hang()
        .actions([("v_lights", "lights_controller")])
        .start()
        .await;

    let (senders, mut receivers) = stream::channels();
    let task = TaskGuard(stream::spawn(dial(&mock, None), senders));
    wait_for_status(
        &mut receivers.status,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
    mock.wait_for_stream_opens(1, Duration::from_secs(5)).await;

    task.0.reconnect_now();
    mock.wait_for_stream_opens(2, Duration::from_secs(3)).await;
    wait_for_status(
        &mut receivers.status,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test]
async fn reconnect_now_short_circuits_the_backoff_sleep() {
    let mock = MockServer::builder()
        .fail_list_actions(tonic::Code::Unimplemented, "some other listener")
        .start()
        .await;

    let (senders, _receivers) = stream::channels();
    let task = TaskGuard(stream::spawn(dial(&mock, None), senders));

    let calls = mock
        .wait_for_list_actions_calls(4, Duration::from_secs(20))
        .await;
    let last_unforced = calls[3];

    task.0.reconnect_now();
    let forced = mock
        .wait_for_list_actions_calls(5, Duration::from_secs(5))
        .await;
    let gap = forced[4].duration_since(last_unforced);

    assert!(
        gap < Duration::from_secs(1),
        "the forced redial waited {gap:?}; the backoff sleep was not interrupted"
    );
}

#[tokio::test]
async fn a_dropped_stream_reconnects() {
    let mock = MockServer::builder()
        .frames(sample_frames(1))
        .interval(Duration::from_millis(5))
        .abort()
        .actions([("v_lights", "lights_controller")])
        .start()
        .await;

    let (_frame_rx, mut status_rx, _channel_rx, _task) = spawn_against(&mock);
    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;

    mock.wait_for_stream_opens(3, Duration::from_secs(10)).await;

    let counters = mock.counters();
    assert!(
        counters.list_actions_calls.len() >= 3,
        "every reconnect must re-prove the listener: {counters:?}"
    );
    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test]
async fn reconnect_backoff_grows() {
    let mock = MockServer::builder()
        .frames(sample_frames(1))
        .interval(Duration::from_millis(5))
        .abort()
        .fail_list_actions_after(1, [("v_lights", "lights_controller")])
        .start()
        .await;

    let (_frame_rx, _status_rx, _channel_rx, _task) = spawn_against(&mock);
    let calls = mock
        .wait_for_list_actions_calls(3, Duration::from_secs(15))
        .await;

    let first = calls[1].duration_since(calls[0]);
    let second = calls[2].duration_since(calls[1]);

    assert!(
        (Duration::from_millis(750)..Duration::from_millis(1450)).contains(&first),
        "first backoff {first:?} outside the ~1 s rung"
    );
    assert!(
        (Duration::from_millis(1550)..Duration::from_millis(2900)).contains(&second),
        "second backoff {second:?} outside the ~2 s rung"
    );
    assert!(
        second > first.mul_f64(1.25),
        "backoff did not grow: {first:?} then {second:?}"
    );
}

#[tokio::test]
async fn a_launch_window_redials_within_two_seconds() {
    let mock = MockServer::builder()
        .fail_list_actions(tonic::Code::Unimplemented, "the game is still loading")
        .start()
        .await;

    let launch = stream::Dial {
        fast_until: Some(tokio::time::Instant::now() + Duration::from_secs(60)),
        ..dial(&mock, None)
    };
    let (senders, _receivers) = stream::channels();
    let _task = TaskGuard(stream::spawn(launch, senders));

    let calls = mock
        .wait_for_list_actions_calls(4, Duration::from_secs(8))
        .await;
    for (attempt, pair) in calls.windows(2).enumerate() {
        let gap = pair[1].duration_since(pair[0]);
        assert!(
            gap < Duration::from_millis(2500),
            "retry {attempt} waited {gap:?} inside the launch window"
        );
    }
}

#[tokio::test]
async fn a_malformed_frame_ends_the_session_instead_of_publishing_garbage() {
    let mock = MockServer::builder()
        .frames(sample_frames(3))
        .interval(Duration::from_millis(100))
        .corrupt_frames([1])
        .hang()
        .actions([("v_lights", "lights_controller")])
        .start()
        .await;

    let (mut frame_rx, mut status_rx, _channel_rx, _task) = spawn_against(&mock);

    let (published_tx, mut published_rx) = tokio::sync::mpsc::unbounded_channel();
    let monitor = SpawnGuard(tokio::spawn(async move {
        while frame_rx.changed().await.is_ok() {
            let observed = frame_rx
                .borrow_and_update()
                .as_ref()
                .map(|frame| (frame.actor.is_some(), sample_frame_heart_rate(frame)));
            if published_tx.send(observed).is_err() {
                return;
            }
        }
    }));

    mock.wait_for_stream_opens(2, Duration::from_secs(5)).await;
    drop(monitor);

    let counters = mock.counters();
    assert!(
        counters.frames_corrupted >= 1,
        "the mock should have corrupted at least one frame: {counters:?}"
    );
    assert!(
        counters.list_actions_calls.len() >= 2,
        "each reconnect re-proves the service: {counters:?}"
    );

    let mut published = Vec::new();
    while let Ok(observed) = published_rx.try_recv() {
        published.push(observed);
    }
    let frames: Vec<_> = published.iter().flatten().collect();
    assert!(
        !frames.is_empty(),
        "the first frame should have been published: {published:?}"
    );
    for observed in &frames {
        assert_eq!(
            **observed,
            (true, Some(60.0)),
            "a desynced frame reached the watch channel: {published:?}"
        );
    }

    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test]
async fn a_malformed_frame_is_reported_as_such() {
    let mock = MockServer::builder()
        .frames(sample_frames(2))
        .interval(Duration::from_millis(10))
        .corrupt_frames([1])
        .hang()
        .start()
        .await;

    let (_frame_rx, mut status_rx, _channel_rx, _task) = spawn_against(&mock);

    let deadline = Instant::now() + Duration::from_secs(5);
    let last_error = loop {
        if let ConnectionStatus::Disconnected {
            last_error: Some(error),
        } = &*status_rx.borrow_and_update()
        {
            break error.clone();
        }
        assert!(
            Instant::now() < deadline,
            "no disconnect reason was ever published"
        );
        let _ = tokio::time::timeout(Duration::from_millis(200), status_rx.changed()).await;
    };

    assert!(
        last_error.contains("malformed telemetry frame"),
        "the tooltip should name the cause, got: {last_error}"
    );
}

#[tokio::test]
async fn connecting_to_a_closed_port_fails_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);

    let started = Instant::now();
    let error = connect(&addr.to_string(), None)
        .await
        .expect_err("a closed port cannot connect");
    let elapsed = started.elapsed();

    assert!(
        elapsed < CONNECT_TIMEOUT + Duration::from_secs(2),
        "connect hung for {elapsed:?}; the {CONNECT_TIMEOUT:?} timeout did not apply"
    );
    assert!(
        matches!(error, ClientError::Connect { .. }),
        "expected a connect error, got {error:?}"
    );
}

#[tokio::test]
async fn a_malformed_address_is_rejected_without_dialling() {
    let error = connect("not a host", None)
        .await
        .expect_err("an unparseable authority is not dialable");
    assert!(
        matches!(error, ClientError::InvalidEndpoint { .. }),
        "expected an endpoint error, got {error:?}"
    );
}

#[tokio::test]
async fn a_frozen_stream_keeps_republishing_the_last_frame() {
    let mock = MockServer::builder()
        .frames(sample_frames(2))
        .interval(Duration::from_millis(5))
        .after_frames(AfterFrames::Freeze)
        .start()
        .await;

    let (frame_rx, mut status_rx, _channel_rx, _task) = spawn_against(&mock);
    wait_for_status(
        &mut status_rx,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
    mock.wait_for_frames_sent(20, Duration::from_secs(5)).await;

    assert_eq!(
        frame_rx.borrow().as_ref().and_then(sample_frame_heart_rate),
        Some(61.0),
        "a frozen backend should keep the last frame arriving unchanged"
    );
    assert_eq!(mock.counters().stream_opens, 1);
}

fn spawn_with(mock: &MockServer, passphrase: Option<&str>) -> Channels {
    let (senders, receivers) = stream::channels();
    let task = stream::spawn(dial(mock, passphrase), senders);
    (
        receivers.frames,
        receivers.status,
        receivers.channel,
        TaskGuard(task),
    )
}

async fn protected(passphrase: &str) -> MockServer {
    MockServer::builder()
        .frames(sample_frames(3))
        .interval(Duration::from_millis(5))
        .actions([("v_lights", "lights_controller")])
        .passphrase(passphrase)
        .start()
        .await
}

#[tokio::test]
async fn the_right_passphrase_connects_and_streams() {
    let mock = protected("pilot-vanguard-missile").await;
    let (_frames, mut status, _channel, _task) = spawn_with(&mock, Some("pilot-vanguard-missile"));
    wait_for_status(
        &mut status,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
    mock.wait_for_frames_sent(3, Duration::from_secs(5)).await;
    assert_eq!(mock.counters().rejected_calls, 0);
}

#[tokio::test]
async fn a_wrong_passphrase_stops_after_one_refusal() {
    let mock = protected("pilot-vanguard-missile").await;
    let (_frames, mut status, _channel, task) = spawn_with(&mock, Some("Pilot-Vanguard-Missile"));
    wait_for_status(
        &mut status,
        &ConnectionStatus::Unauthenticated,
        Duration::from_secs(5),
    )
    .await;

    task.0.reconnect_now();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        mock.counters().rejected_calls,
        1,
        "never retried with the same passphrase"
    );
    assert_eq!(*status.borrow(), ConnectionStatus::Unauthenticated);
}

#[tokio::test]
async fn no_passphrase_is_refused_by_a_protected_game_and_accepted_by_an_old_one() {
    let mock = protected("pilot-vanguard-missile").await;
    let (_frames, mut status, _channel, _task) = spawn_with(&mock, None);
    wait_for_status(
        &mut status,
        &ConnectionStatus::Unauthenticated,
        Duration::from_secs(5),
    )
    .await;

    let old = MockServer::builder().frames(sample_frames(1)).start().await;
    let (_frames, mut status, _channel, _task) = spawn_with(&old, None);
    wait_for_status(
        &mut status,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test]
async fn a_regenerated_passphrase_ends_the_open_stream_as_unauthenticated() {
    let mock = MockServer::builder()
        .frames(sample_frames(1))
        .interval(Duration::from_millis(5))
        .freeze()
        .passphrase("old-words-here")
        .start()
        .await;
    let (_frames, mut status, _channel, _task) = spawn_with(&mock, Some("old-words-here"));
    wait_for_status(
        &mut status,
        &ConnectionStatus::Connected,
        Duration::from_secs(5),
    )
    .await;

    mock.reconfigure(|behaviour| behaviour.passphrase = Some("new-words-here".to_owned()));
    wait_for_status(
        &mut status,
        &ConnectionStatus::Unauthenticated,
        Duration::from_secs(5),
    )
    .await;
}

fn life_frame(kind: GameEventType) -> TelemetryStreamResponse {
    TelemetryStreamResponse {
        events: Some(EventsFrame {
            events: vec![GameEvent {
                r#type: kind as i32,
            }],
        }),
        ..TelemetryStreamResponse::default()
    }
}

fn contract_frame(revision: u32, title: Option<&str>) -> TelemetryStreamResponse {
    TelemetryStreamResponse {
        actor: Some(ActorFrame {
            state: Some(ActorState {
                tracked_contract: Some(ActorContract {
                    revision,
                    details: title.map(|title| ContractDetails {
                        title: title.to_owned(),
                        ..ContractDetails::default()
                    }),
                }),
                ..ActorState::default()
            }),
            ..ActorFrame::default()
        }),
        ..TelemetryStreamResponse::default()
    }
}

#[tokio::test]
async fn life_events_are_counted_from_the_stream() {
    let mock = MockServer::builder()
        .frames([
            life_frame(GameEventType::ActorDead),
            life_frame(GameEventType::ActorRespawn),
        ])
        .interval(Duration::from_millis(10))
        .hang()
        .start()
        .await;

    let (senders, mut receivers) = stream::channels();
    let _task = TaskGuard(stream::spawn(dial(&mock, None), senders));

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let life = *receivers.life.borrow_and_update();
            if life.seq >= 2 {
                assert_eq!(life.last, Some(sc_telemetry_client::LifeEvent::Revived));
                return;
            }
            receivers
                .life
                .changed()
                .await
                .expect("life watch stays open");
        }
    })
    .await
    .expect("death then respawn within 5s");
}

#[tokio::test]
async fn a_late_contract_revision_does_not_rewind_the_watch() {
    let mock = MockServer::builder()
        .frames([
            contract_frame(3, Some("Cargo Haul")),
            contract_frame(4, None),
            contract_frame(3, Some("Cargo Haul")),
        ])
        .interval(Duration::from_millis(20))
        .hang()
        .start()
        .await;

    let (senders, mut receivers) = stream::channels();
    let _task = TaskGuard(stream::spawn(dial(&mock, None), senders));

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if receivers
                .contract
                .borrow_and_update()
                .current()
                .is_some_and(|kept| kept.revision == 4)
            {
                return;
            }
            receivers
                .contract
                .changed()
                .await
                .expect("contract watch stays open");
        }
    })
    .await
    .expect("revision 4 within 5s");

    mock.wait_for_frames_sent(3, Duration::from_secs(5)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let kept = receivers.contract.borrow();
    let kept = kept.current().expect("still tracking");
    assert_eq!(kept.revision, 4, "a late revision 3 must not rewind");
    assert!(kept.pending());
}

#[tokio::test]
async fn the_tracked_contract_is_cleared_when_the_session_ends() {
    let mock = MockServer::builder()
        .frames([contract_frame(3, Some("Cargo Haul"))])
        .interval(Duration::from_millis(10))
        .hang()
        .start()
        .await;

    let (senders, mut receivers) = stream::channels();
    let task = TaskGuard(stream::spawn(dial(&mock, None), senders));

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if receivers.contract.borrow_and_update().current().is_some() {
                return;
            }
            receivers
                .contract
                .changed()
                .await
                .expect("contract watch stays open");
        }
    })
    .await
    .expect("contract published within 5s");

    task.0.abort();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if receivers.contract.borrow_and_update().current().is_none() {
                return;
            }
            receivers
                .contract
                .changed()
                .await
                .expect("contract watch stays open");
        }
    })
    .await
    .expect("aborting withdraws the contract within 5s");
}

#[tokio::test]
async fn a_session_that_stays_up_resets_the_backoff() {
    let mock = MockServer::builder()
        .frames(sample_frames(12))
        .interval(Duration::from_millis(100))
        .abort()
        .fail_list_actions_after(1, [("v_lights", "lights_controller")])
        .start()
        .await;

    let (_frame_rx, _status_rx, _channel_rx, _task) = spawn_against(&mock);
    let calls = mock
        .wait_for_list_actions_calls(3, Duration::from_secs(15))
        .await;

    let after_long_session = calls[1].duration_since(calls[0]);
    let after_failed_retry = calls[2].duration_since(calls[1]);
    assert!(
        (Duration::from_millis(1800)..Duration::from_millis(2800)).contains(&after_long_session),
        "a session longer than 1 s should reset backoff to ~1 s after ~1.2 s of frames, waited {after_long_session:?}"
    );
    assert!(
        (Duration::from_millis(1550)..Duration::from_millis(2900)).contains(&after_failed_retry),
        "the next failed retry should climb to the ~2 s rung, waited {after_failed_retry:?}"
    );
}

#[tokio::test]
async fn a_unary_call_with_a_wrong_passphrase_is_unauthenticated() {
    let mock = protected("pilot-vanguard-missile").await;
    let wrong = Passphrase::parse("nope").expect("valid");
    let link = connect(&mock.addr().to_string(), wrong.as_ref())
        .await
        .expect("socket up");
    let error = trigger_game_action(&link, "v_lights", None)
        .await
        .expect_err("refused");
    assert!(matches!(error, ClientError::Unauthenticated), "{error:?}");
}
