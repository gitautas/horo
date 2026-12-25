//! What the core tells whoever is driving it, and the tasks that produce it.
//!
//! The core never talks to a UI directly. It pushes typed [`Event`]s into a
//! [`Host`], and the host decides what they become: the gpui app feeds them
//! into its own state.

use std::{sync::Arc, time::Duration};

use tokio::task::JoinHandle;

use crate::{
    dto::{RoomsUpdate, SyncState, SyncStatus, TimelineUpdate, TypingUpdate, TypingUser},
    matrix::{MatrixCore, presence::PresenceUpdate, timeline},
    verification::{SasStateDto, VerificationRequestDto},
};

/// Everything the core reports on its own initiative, as opposed to in answer
/// to a call.
#[derive(Debug, Clone)]
pub enum Event {
    /// A batch of diffs to the room list, numbered so a snapshot can say which
    /// batches it already contains.
    Rooms(RoomsUpdate),
    /// Diffs to one open timeline.
    Timeline(TimelineUpdate),
    /// Who is typing in a room with an open timeline.
    Typing(TypingUpdate),
    /// Presence changes for watched users, or the server's support for it.
    Presence(PresenceUpdate),
    /// The sync service's state, for the connection indicator.
    SyncStatus(SyncStatus),
    /// Our own cross-signing state, lowercased from the SDK's
    /// `VerificationState` (`unknown`, `verified`, `unverified`).
    VerificationState(String),
    /// A verification request we have just learned about.
    VerificationRequest(VerificationRequestDto),
    /// A known verification request moved on.
    VerificationRequestUpdate(VerificationRequestDto),
    /// An emoji (SAS) verification moved on.
    SasUpdate(SasStateDto),
    /// A Matrix message announced a newer horo release (`im.horo.release`);
    /// the UI should immediately re-check the signed GitHub release manifest.
    ReleaseAvailable { version: String },
    /// A space gained, lost or changed a room (`m.space.child`). Nothing in
    /// the room list moves for that, so without this a room someone else
    /// adds to a space wouldn't show until something unrelated happened.
    SpaceChanged { space_id: String },
    /// A space's categories (`im.horo.categories`) changed, here or on
    /// another device. The sidebar only read them when the space opened, so
    /// without this a space left open kept the old layout.
    CategoriesChanged { space_id: String },
    /// The server refused something of ours that isn't a message, so it was
    /// taken back: no row in the timeline is there to say so.
    Refused { room_id: String, what: Refused },
}

/// What of ours the server refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Edit,
    Reaction,
    Vote,
    PollEnd,
}

/// What the core needs from the app around it.
///
/// Implementations must be cheap to call from any tokio task: `emit` runs on
/// sync and timeline tasks, and anything slow there holds up the stream.
pub trait EventSink: Send + Sync + 'static {
    /// Deliver an event. Failure (the window is gone, say) is the host's to
    /// swallow: it must never take down the task that produced the event.
    fn emit(&self, event: Event);

    /// Open a URL in the system browser — SSO sign-in sends people there.
    #[cfg(not(target_os = "ios"))]
    fn open_url(&self, url: &str) -> Result<(), String>;

    /// Show an SSO sign-in's page over the app until it goes to an address
    /// of `scheme`'s, and answer with that address. iOS stops an app that
    /// sent people to the browser, along with what it was waiting for.
    #[cfg(target_os = "ios")]
    fn sign_in_at(&self, page: &str, scheme: &str) -> tokio::sync::oneshot::Receiver<Result<String, String>>;
}

/// A shared handle to the app's [`EventSink`].
pub type Host = Arc<dyn EventSink>;

pub fn emit(host: &Host, event: Event) {
    host.emit(event);
}

/// Listen for live `m.room.message` events carrying `"im.horo.release": { "version": "…" }`
/// (posted by GitHub Actions after publishing a release) and notify the UI so it
/// immediately checks the signed GitHub manifest instead of waiting for the next poll.
pub fn register_release_listener(host: Host, client: &matrix_sdk::Client) {
    use matrix_sdk::ruma::{events::room::message::SyncRoomMessageEvent, serde::Raw};

    client.add_event_handler(move |raw: Raw<SyncRoomMessageEvent>| {
        let host = host.clone();
        async move {
            let Ok(value) = raw.deserialize_as_unchecked::<serde_json::Value>() else {
                return;
            };
            let Some(version) = value
                .get("content")
                .and_then(|c| c.get("im.horo.release"))
                .and_then(|r| r.get("version"))
                .and_then(|v| v.as_str())
                .map(|v| v.trim().trim_start_matches('v'))
                .filter(|v| !v.is_empty())
            else {
                return;
            };
            if crate::update::is_newer(version, env!("CARGO_PKG_VERSION")) {
                emit(&host, Event::ReleaseAvailable { version: version.to_owned() });
            }
        }
    });
}

/// Tell the UI when a space's rooms change, whoever changed them, so a
/// room made in a space shows up for everyone in it straight away.
pub fn register_space_listener(host: Host, client: &matrix_sdk::Client) {
    use matrix_sdk::{
        Room,
        ruma::events::{SyncStateEvent, space::child::SpaceChildEventContent},
    };

    let host_for_categories = host.clone();
    client.add_event_handler(move |_: SyncStateEvent<SpaceChildEventContent>, room: Room| {
        let host = host.clone();
        async move {
            emit(&host, Event::SpaceChanged { space_id: room.room_id().to_string() });
        }
    });

    // A custom type has no typed content, so take every state event raw and
    // pick ours out by its `type`.
    client.add_event_handler(move |raw: matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncStateEvent>, room: Room| {
        let host = host_for_categories.clone();
        async move {
            if raw.get_field::<String>("type").ok().flatten().as_deref() == Some(crate::matrix::categories::EVENT_TYPE) {
                emit(&host, Event::CategoriesChanged { space_id: room.room_id().to_string() });
            }
        }
    });
}

/// First wait before restarting something that stopped on an error (sync, or
/// sending), doubled on each failure in a row up to [`RETRY_MAX`].
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Mirror the sync service's state so the UI can show a connection indicator,
/// and restart it when it stops on an error.
///
/// Offline mode only covers the network going away. Anything else (a 5xx from
/// the proxy, a sliding sync session the server dropped) leaves the service
/// stopped until someone calls `start()` again, and until then nothing new
/// arrives: no messages, no notifications, no incoming calls.
pub fn spawn_sync_status_task(host: Host, core: Arc<MatrixCore>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut states = core.sync_service.state();
        let mut retry = RETRY_MIN;

        // Sync is started before this task subscribes, and a subscriber only
        // hears about later changes, so start from where it already is. Without
        // this the UI never hears "running" at all, and an error that happened
        // before we got here would never be retried.
        let mut current = Some(states.next_now());

        loop {
            let state = match current.take() {
                Some(state) => Some(state),
                None => states.next().await,
            };
            let Some(state) = state else { break };

            use matrix_sdk_ui::sync_service::State;
            let (sync_state, message) = match &state {
                State::Idle => (SyncState::Idle, None),
                State::Running => (SyncState::Running, None),
                State::Terminated => (SyncState::Terminated, None),
                State::Error { .. } => (SyncState::Error, Some("sync stopped — retrying".to_owned())),
                State::Offline => (SyncState::Offline, Some("offline".to_owned())),
            };

            emit(&host, Event::SyncStatus(SyncStatus { state: sync_state, message }));

            match state {
                State::Running => retry = RETRY_MIN,
                State::Error(error) => {
                    tracing::warn!("sync stopped: {error}; restarting in {retry:?}");
                    tokio::time::sleep(retry).await;
                    retry = (retry * 2).min(RETRY_MAX);
                    // Signing out stops the service on purpose; don't fight it.
                    if core.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    core.sync_service.start().await;
                }
                _ => {}
            }
        }
    })
}

/// Keep every room's send queue going.
///
/// The SDK turns a room's queue off after any failed send and leaves turning
/// it back on to us. Until then nothing else sent in that room goes out.
///
/// A message the server refuses is set aside, so the rest can go on at once.
/// One that failed on the way stays first in line, and trying it again waits:
/// for sync to be back when we're offline, else a little longer each time.
pub fn spawn_send_queue_task(host: Host, core: Arc<MatrixCore>) -> JoinHandle<()> {
    use matrix_sdk::send_queue::RoomSendQueueUpdate as Update;
    use matrix_sdk_ui::sync_service::State;
    use tokio::{sync::broadcast::error::RecvError, time::Instant};

    // Listening from here on, not from when the task gets its turn: a room
    // opened before that starts sending right away.
    let mut updates = core.client.send_queue().subscribe();
    let mut states = core.sync_service.state();

    tokio::spawn(async move {
        let queues = core.client.send_queue();
        let mut wait = RETRY_MIN;
        let mut retry_at: Option<Instant> = None;

        // What the last run left unsent, in rooms that may not be opened.
        queues.set_enabled(true).await;

        loop {
            tokio::select! {
                update = updates.recv() => match update.map(|u| (u.room_id, u.update)) {
                    Ok((room_id, Update::SendError { is_recoverable: false, .. })) => {
                        if let Some(room) = core.client.get_room(&room_id) {
                            room.send_queue().set_enabled(true);
                        }
                        if let Err(e) = timeline::take_back_refused(&host, &core, &room_id).await {
                            tracing::warn!("taking back what was refused in {room_id}: {e}");
                        }
                        // For as long as it's there, the SDK would call it the
                        // room's latest message, whatever comes after it.
                        let latest = core.client.latest_events().await;
                        latest.forget_room(&room_id).await;
                        let _ = latest.listen_to_room(&room_id).await;
                    }
                    // Falling behind, we may have missed a failure.
                    Ok((_, Update::SendError { .. })) | Err(RecvError::Lagged(_)) => {
                        if retry_at.is_none() {
                            retry_at = Some(Instant::now() + wait);
                            wait = (wait * 2).min(RETRY_MAX);
                        }
                    }
                    Ok((_, Update::SentEvent { .. })) => wait = RETRY_MIN,
                    Ok(_) => {}
                    Err(RecvError::Closed) => break,
                },
                state = states.next() => match state {
                    Some(State::Running) => {
                        retry_at = None;
                        queues.set_enabled(true).await;
                    }
                    Some(_) => {}
                    None => break,
                },
                _ = tokio::time::sleep_until(retry_at.unwrap_or_else(Instant::now)), if retry_at.is_some() => {
                    retry_at = None;
                    // Offline, there's no use until sync says it's back.
                    if !matches!(states.get(), State::Offline) {
                        queues.set_enabled(true).await;
                    }
                }
            }
        }
    })
}

/// Watch our own cross-signing state, and surface verification requests from
/// our other devices — the "new device wants in~" banner in the design.
pub fn spawn_verification_task(host: Host, core: Arc<MatrixCore>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let encryption = core.client.encryption();

        let host_for_state = host.clone();
        let state_task = tokio::spawn(async move {
            let mut states = encryption.verification_state();
            while let Some(state) = states.next().await {
                emit(
                    &host_for_state,
                    Event::VerificationState(format!("{state:?}").to_lowercase()),
                );
            }
        });

        crate::verification::watch_requests(host, core).await;
        state_task.abort();
    })
}

/// Typing notifications for one room. Started when a timeline opens and dropped
/// when it closes, so we're not subscribed to rooms nobody is looking at.
pub fn spawn_typing_task(
    host: Host,
    core: Arc<MatrixCore>,
    room_id: matrix_sdk::ruma::OwnedRoomId,
) -> Option<JoinHandle<()>> {
    let room = core.client.get_room(&room_id)?;
    let (_drop_guard, mut stream) = room.subscribe_to_typing_notifications();

    Some(tokio::spawn(async move {
        // Keep the subscription alive for as long as the task runs.
        let _drop_guard = _drop_guard;

        while let Ok(user_ids) = stream.recv().await {
            let own = core.client.user_id().map(|u| u.to_owned());

            let mut users = Vec::new();
            for user_id in user_ids {
                // The server echoes our own typing notice back; the UI never
                // wants to be told that it is typing.
                if own.as_deref() == Some(&user_id) {
                    continue;
                }
                let display_name = room
                    .get_member_no_sync(&user_id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|m| m.display_name().map(str::to_owned));
                users.push(TypingUser { user_id: user_id.to_string(), display_name });
            }

            emit(&host, Event::Typing(TypingUpdate { room_id: room_id.to_string(), users }));
        }
    }))
}
