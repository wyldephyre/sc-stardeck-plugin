// SPDX-FileCopyrightText: Cloud Imperium Games
//
// SPDX-License-Identifier: LicenseRef-StarCitizen-Developer-Terms

//! The game task: connect, stream, publish, reconnect.

use std::{sync::Arc, time::Instant};

use sc_telemetry_proto::v1::{
    game_event::GameEventType, TelemetryStreamRequest, TelemetryStreamResponse, TriggerableAction,
};
use tokio::{
    sync::{watch, Notify},
    task::JoinHandle,
};

use crate::{
    backoff::{retry_delay, BACKOFF_MIN},
    conn, rpc, ClientError, ContractLatch, Link, Passphrase,
};

/// The state of the game task's connection, published on the `status` channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    /// Nothing is connected. `last_error` is `None` before the first attempt and after a clean end.
    Disconnected {
        /// The message of the error that ended the last session, or `None`.
        last_error: Option<String>,
    },
    /// The task is dialling the game or waiting for the allowlist.
    Connecting,
    /// The session is live: the channel and the allowlist are published, and frames can arrive.
    Connected,
    /// Reserved. This crate never sets it.
    Stale,
    /// The game refused the passphrase. The task stops dialling for good: to try a new passphrase,
    /// abort the task and spawn a new one.
    Unauthenticated,
}

impl ConnectionStatus {
    /// `Disconnected` with no `last_error`: the status before the first attempt.
    pub fn disconnected() -> Self {
        Self::Disconnected { last_error: None }
    }
}

/// Sends the newest telemetry frame, or `None` whenever there is no session.
pub type FrameSender = watch::Sender<Option<TelemetryStreamResponse>>;

/// Receives the newest telemetry frame, or `None` whenever there is no session.
pub type FrameReceiver = watch::Receiver<Option<TelemetryStreamResponse>>;

/// Sends the [`ConnectionStatus`].
pub type StatusSender = watch::Sender<ConnectionStatus>;
/// Receives the [`ConnectionStatus`].
pub type StatusReceiver = watch::Receiver<ConnectionStatus>;

/// The live channel, or `None` whenever there is no session.
pub type ChannelSender = watch::Sender<Option<Link>>;

/// Receives the live channel, or `None` whenever there is no session. Pass the channel to
/// [`crate::trigger_game_action`] or [`crate::list_triggerable_actions`].
pub type ChannelReceiver = watch::Receiver<Option<Link>>;

/// The game's allowlist from the connect probe, or `None` whenever there is no session.
pub type ActionsSender = watch::Sender<Option<Arc<[TriggerableAction]>>>;

/// Receives the game's allowlist, or `None` whenever there is no session.
pub type ActionsReceiver = watch::Receiver<Option<Arc<[TriggerableAction]>>>;

/// Sends the [`LifeEvents`] counter.
pub type LifeSender = watch::Sender<LifeEvents>;

/// Receives the [`LifeEvents`] counter.
pub type LifeReceiver = watch::Receiver<LifeEvents>;

/// The tracked contract, kept across the frames that carry only its revision.
pub type ContractSender = watch::Sender<ContractLatch>;

/// Receives the tracked contract. It is empty whenever there is no session.
pub type ContractReceiver = watch::Receiver<ContractLatch>;

/// A death or a revival of the player, taken from the game events in a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifeEvent {
    /// The player died (`ACTOR_DEAD`).
    Died,
    /// The player spawned or respawned (`ACTOR_SPAWN` or `ACTOR_RESPAWN`).
    Revived,
}

/// A counter of life events. Compare `seq` with the value you saw before to detect new events,
/// because a watch channel keeps only the newest value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LifeEvents {
    /// The number of life events seen, wrapping at `u64::MAX`. It is not reset between sessions.
    pub seq: u64,
    /// The newest life event, or `None` before the first.
    pub last: Option<LifeEvent>,
}

impl LifeEvents {
    /// Counts each death, spawn and respawn event in `frame` and ignores other events.
    /// Returns whether the frame held at least one life event.
    pub fn absorb(&mut self, frame: &TelemetryStreamResponse) -> bool {
        let Some(events) = frame.events.as_ref() else {
            return false;
        };
        let mut changed = false;
        for event in &events.events {
            let kind = match GameEventType::try_from(event.r#type) {
                Ok(GameEventType::ActorDead) => LifeEvent::Died,
                Ok(GameEventType::ActorSpawn | GameEventType::ActorRespawn) => LifeEvent::Revived,
                _ => continue,
            };
            self.seq = self.seq.wrapping_add(1);
            self.last = Some(kind);
            changed = true;
        }
        changed
    }
}

/// The sending halves of the watch channels. Pass them to [`spawn`]; the game task owns them.
pub struct Senders {
    /// The newest frame.
    pub frames: FrameSender,
    /// The connection status.
    pub status: StatusSender,
    /// The live channel.
    pub channel: ChannelSender,
    /// The game's allowlist.
    pub actions: ActionsSender,
    /// The life event counter.
    pub life: LifeSender,
    /// The tracked contract.
    pub contract: ContractSender,
}

/// The receiving halves of the watch channels. Clone it to give each consumer its own copy.
#[derive(Clone)]
pub struct Receivers {
    /// The newest frame, or `None` whenever there is no session.
    pub frames: FrameReceiver,
    /// The connection status.
    pub status: StatusReceiver,
    /// The live channel, or `None` whenever there is no session.
    pub channel: ChannelReceiver,
    /// The game's allowlist, or `None` whenever there is no session.
    pub actions: ActionsReceiver,
    /// The life event counter.
    pub life: LifeReceiver,
    /// The tracked contract.
    pub contract: ContractReceiver,
}

/// Makes the watch channels for one game task. The initial values are `None`, an empty counter,
/// an empty contract and [`ConnectionStatus::disconnected`].
pub fn channels() -> (Senders, Receivers) {
    let (frame_tx, frame_rx) = watch::channel(None);
    let (status_tx, status_rx) = watch::channel(ConnectionStatus::disconnected());
    let (channel_tx, channel_rx) = watch::channel(None);
    let (actions_tx, actions_rx) = watch::channel(None);
    let (life_tx, life_rx) = watch::channel(LifeEvents::default());
    let (contract_tx, contract_rx) = watch::channel(ContractLatch::default());
    (
        Senders {
            frames: frame_tx,
            status: status_tx,
            channel: channel_tx,
            actions: actions_tx,
            life: life_tx,
            contract: contract_tx,
        },
        Receivers {
            frames: frame_rx,
            status: status_rx,
            channel: channel_rx,
            actions: actions_rx,
            life: life_rx,
            contract: contract_rx,
        },
    )
}

/// A running game task. Dropping it does not stop the task; call [`GameTask::abort`].
pub struct GameTask {
    handle: JoinHandle<()>,
    reconnect: Arc<Notify>,
}

impl GameTask {
    /// Ends a live session if one is open, then redials immediately. During backoff, skips
    /// the wait. It has no effect after [`ConnectionStatus::Unauthenticated`]: spawn a new
    /// task instead.
    pub fn reconnect_now(&self) {
        self.reconnect.notify_one();
    }

    /// Stops the task. The channels keep the last values the task published.
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// Returns whether the task has ended. The task runs until [`GameTask::abort`] stops it, or
    /// until it panics.
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

const MIN_SESSION_FOR_BACKOFF_RESET: std::time::Duration = BACKOFF_MIN;

/// The game throttles every call for a second after a burst of wrong passphrases.
pub const AUTH_RETRY_GAP: std::time::Duration = std::time::Duration::from_secs(1);

/// Where to dial and with which passphrase. `after_rejection` waits [`AUTH_RETRY_GAP`] before the first call.
pub struct Dial {
    /// The game's address: `host:port` or a full URI. The game listens on `127.0.0.1:2942` by default.
    pub addr: String,
    /// The passphrase from Options > Comms, FOIP, VR & Head Tracking in the game, or `None` to send
    /// no `authorization` header.
    pub passphrase: Option<Passphrase>,
    /// If `true`, the task waits [`AUTH_RETRY_GAP`] before its first call. Set it when the game
    /// rejected the previous passphrase.
    pub after_rejection: bool,
    /// Until this instant, retries wait at most [`crate::LAUNCH_RETRY_CAP`].
    pub fast_until: Option<tokio::time::Instant>,
}

/// Starts the game task on the current tokio runtime and returns its handle.
///
/// The task connects, fetches the allowlist, streams frames and publishes them on `senders`.
/// After a session ends, it reconnects with backoff. When the game rejects the passphrase, it sets
/// [`ConnectionStatus::Unauthenticated`] and stops dialling: abort it and spawn a new task with
/// another passphrase. Dropping the returned [`GameTask`] does not stop the task.
/// Panics when called outside a tokio runtime.
pub fn spawn(dial: Dial, senders: Senders) -> GameTask {
    let reconnect = Arc::new(Notify::new());
    let handle = tokio::spawn({
        let reconnect = Arc::clone(&reconnect);
        async move { run(dial, senders, reconnect).await }
    });
    GameTask { handle, reconnect }
}

async fn run(dial: Dial, senders: Senders, reconnect: Arc<Notify>) {
    let Dial {
        addr,
        passphrase,
        after_rejection,
        fast_until,
    } = dial;
    let mut attempt: u32 = 0;
    let mut skip_backoff = false;
    if after_rejection {
        tokio::time::sleep(AUTH_RETRY_GAP).await;
    }

    loop {
        senders.status.send_replace(ConnectionStatus::Connecting);

        let started = Instant::now();
        let outcome = {
            let _published = PublishedSession(&senders);
            tokio::select! {
                biased;
                () = reconnect.notified() => {
                    skip_backoff = true;
                    tracing::info!(addr, "reconnect requested; ending the current attempt");
                    Ok(())
                }
                outcome = session(&addr, passphrase.as_ref(), &senders) => outcome,
            }
        };

        match outcome {
            Err(ClientError::Unauthenticated) => {
                tracing::warn!(addr, "the game refused the telemetry passphrase");
                senders
                    .status
                    .send_replace(ConnectionStatus::Unauthenticated);
                // Retrying with the same passphrase only feeds the game's throttle.
                std::future::pending::<()>().await;
            }
            Ok(()) => {
                tracing::info!(addr, "telemetry stream ended");
                senders
                    .status
                    .send_replace(ConnectionStatus::disconnected());
            }
            Err(error) => {
                tracing::warn!(addr, %error, "telemetry session failed");
                senders.status.send_replace(ConnectionStatus::Disconnected {
                    last_error: Some(error.to_string()),
                });
            }
        }

        if started.elapsed() >= MIN_SESSION_FOR_BACKOFF_RESET {
            attempt = 0;
        }

        if skip_backoff {
            skip_backoff = false;
            attempt = 0;
            continue;
        }

        let delay = retry_delay(attempt, tokio::time::Instant::now(), fast_until);
        attempt = attempt.saturating_add(1);
        tracing::debug!(addr, ?delay, attempt, "backing off before reconnect");
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = reconnect.notified() => {
                tracing::info!(addr, "reconnect requested; redialling now");
                attempt = 0;
            }
        }
    }
}

struct PublishedSession<'a>(&'a Senders);

impl Drop for PublishedSession<'_> {
    fn drop(&mut self) {
        self.0.channel.send_if_modified(|published| {
            let was_published = published.is_some();
            *published = None;
            was_published
        });
        self.0.frames.send_if_modified(|published| {
            let was_published = published.is_some();
            *published = None;
            was_published
        });
        self.0.actions.send_if_modified(|published| {
            let was_published = published.is_some();
            *published = None;
            was_published
        });
        self.0.contract.send_if_modified(ContractLatch::clear);
    }
}

async fn session(
    addr: &str,
    passphrase: Option<&Passphrase>,
    senders: &Senders,
) -> Result<(), ClientError> {
    let channel = conn::connect(addr, passphrase).await?;

    let actions = rpc::list_triggerable_actions(&channel).await?;
    tracing::info!(addr, actions = actions.len(), "connected to game telemetry");

    // Channel and allowlist before status, so whatever reacts to `Connected` finds them set.
    senders.actions.send_replace(Some(Arc::from(actions)));
    senders.channel.send_replace(Some(channel.clone()));
    senders.status.send_replace(ConnectionStatus::Connected);

    pump_frames(channel, senders).await
}

async fn pump_frames(channel: Link, senders: &Senders) -> Result<(), ClientError> {
    let mut client = crate::service_client(&channel);
    let mut stream = client
        .telemetry_stream(TelemetryStreamRequest {})
        .await?
        .into_inner();

    loop {
        match stream.message().await {
            Ok(Some(frame)) => {
                if frame.events.is_some() {
                    senders.life.send_if_modified(|life| life.absorb(&frame));
                }
                senders
                    .contract
                    .send_if_modified(|contract| contract.absorb(&frame));
                senders.frames.send_replace(Some(frame));
            }
            Ok(None) => return Ok(()),
            Err(status) if is_decode_error(&status) => {
                tracing::warn!(%status, "malformed telemetry frame; reconnecting");
                return Err(ClientError::MalformedFrame {
                    message: status.message().to_owned(),
                });
            }
            Err(status) => return Err(status.into()),
        }
    }
}

fn is_decode_error(status: &tonic::Status) -> bool {
    status.code() == tonic::Code::Internal
        && status
            .message()
            .starts_with("failed to decode Protobuf message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_telemetry_proto::v1::game_event::GameEventType;
    use tonic::{Code, Status};

    #[test]
    fn prost_decode_failures_are_recognised() {
        for message in [
            "failed to decode Protobuf message: invalid varint",
            "failed to decode Protobuf message: TelemetryStreamResponse.vehicle: invalid wire type value: 7",
            "failed to decode Protobuf message: invalid tag value: 0",
        ] {
            assert!(
                is_decode_error(&Status::internal(message)),
                "should be classed as a malformed frame: {message}"
            );
        }
    }

    #[test]
    fn framing_and_transport_failures_are_not_decode_errors() {
        let transport = [
            Status::internal(
                "protocol error: received message with compressed-flag but no grpc-encoding was specified",
            ),
            Status::new(
                Code::OutOfRange,
                "Error, decoded message length too large: found 9 bytes, the limit is: 4 bytes",
            ),
            Status::unavailable("transport error"),
            // A server reporting its own decode failure is remote, not a local bad frame.
            Status::new(Code::Unknown, "failed to decode Protobuf message: whatever"),
        ];
        for status in transport {
            assert!(
                !is_decode_error(&status),
                "should be classed as transport loss: {status:?}"
            );
        }
    }

    #[test]
    fn status_starts_disconnected_with_no_error() {
        let (tx, _rx) = watch::channel(ConnectionStatus::disconnected());
        assert_eq!(
            *tx.borrow(),
            ConnectionStatus::Disconnected { last_error: None }
        );
    }

    fn event_frame(kinds: &[GameEventType]) -> TelemetryStreamResponse {
        TelemetryStreamResponse {
            events: Some(sc_telemetry_proto::v1::EventsFrame {
                events: kinds
                    .iter()
                    .map(|kind| sc_telemetry_proto::v1::GameEvent {
                        r#type: *kind as i32,
                    })
                    .collect(),
            }),
            ..TelemetryStreamResponse::default()
        }
    }

    #[test]
    fn life_events_count_deaths_and_respawns_and_ignore_the_rest() {
        let mut life = LifeEvents::default();
        assert!(!life.absorb(&TelemetryStreamResponse::default()));
        assert!(!life.absorb(&event_frame(&[GameEventType::ActorEnterSeat])));
        assert_eq!(life, LifeEvents::default());

        assert!(life.absorb(&event_frame(&[
            GameEventType::ActorDead,
            GameEventType::ActorDowned,
            GameEventType::ActorRespawn,
        ])));
        assert_eq!(life.seq, 2);
        assert_eq!(life.last, Some(LifeEvent::Revived));

        assert!(life.absorb(&event_frame(&[GameEventType::ActorSpawn])));
        assert_eq!(life.seq, 3);
        assert_eq!(life.last, Some(LifeEvent::Revived));
    }
}
