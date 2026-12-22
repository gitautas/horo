//! Interactive device verification (emoji SAS) and key recovery.
//!
//! This is the machinery behind the design's "new device wants in~" banner and
//! the verified badges in the member list. Requests can arrive two ways — via
//! to-device messages (verifying your own devices) or as an `m.room.message`
//! with `msgtype: m.key.verification.request` (verifying someone else in a DM) —
//! so both paths are handled.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use futures_util::StreamExt;
use matrix_sdk::{
    Client,
    encryption::verification::{
        CancelInfo, SasState, SasVerification, Verification, VerificationRequest,
        VerificationRequestState,
    },
    ruma::{
        DeviceId, OwnedDeviceId, OwnedUserId, UserId,
        events::key::verification::{
            VerificationMethod, request::ToDeviceKeyVerificationRequestEvent,
        },
        events::room::message::{MessageType, OriginalSyncRoomMessageEvent},
    },
};
use matrix_sdk_ui::timeline::EncryptedMessage;
use serde::Serialize;

use crate::{
    error::{Error, Result},
    events::{Event, Host, emit},
    matrix::MatrixCore,
};

/// The verification methods this app can actually carry out. Emoji SAS is the
/// only one the UI implements; advertising anything else invites the other
/// client to pick a flow that dead-ends here.
const SAS_ONLY: &[VerificationMethod] = &[VerificationMethod::SasV1];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationRequestDto {
    pub flow_id: String,
    pub other_user_id: String,
    pub other_device_id: Option<String>,
    pub is_self_verification: bool,
    pub we_started: bool,
    pub state: RequestState,
    /// Why the flow ended, when it ended badly and before SAS ever started —
    /// otherwise there is nothing to show the user but "it stopped".
    pub cancel_reason: Option<String>,
    /// Which side sent the cancel. Without this the UI has to guess, and it
    /// guessed wrong in the direction that matters: `m.user` reads as "the
    /// user cancelled", which a reader takes to mean *them*, when half the
    /// time it was this device.
    pub cancelled_by_us: Option<bool>,
    /// The spec code (`m.user`, `m.timeout`, `m.unknown_method`, …). The
    /// human-readable reason collapses distinct failures into similar
    /// sentences; the code is what makes a bug report actionable.
    pub cancel_code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SasStateDto {
    pub flow_id: String,
    pub other_user_id: String,
    pub state: SasStage,
    /// The seven SAS emoji, once both sides have exchanged keys.
    pub emoji: Option<Vec<SasEmoji>>,
    pub decimals: Option<[u16; 3]>,
    pub cancel_reason: Option<String>,
    pub cancelled_by_us: Option<bool>,
    pub cancel_code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SasEmoji {
    pub symbol: String,
    pub description: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RequestState {
    Created,
    Requested,
    Ready,
    Transitioned,
    Done,
    Cancelled,
}

/// `SasState`, without the payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SasStage {
    Created,
    Started,
    Accepted,
    KeysExchanged,
    Confirmed,
    Done,
    Cancelled,
}

fn request_state(state: &VerificationRequestState) -> RequestState {
    match state {
        VerificationRequestState::Created { .. } => RequestState::Created,
        VerificationRequestState::Requested { .. } => RequestState::Requested,
        VerificationRequestState::Ready { .. } => RequestState::Ready,
        VerificationRequestState::Transitioned { .. } => RequestState::Transitioned,
        VerificationRequestState::Done => RequestState::Done,
        VerificationRequestState::Cancelled(_) => RequestState::Cancelled,
    }
}

/// The one place a request becomes a DTO — for the opening announcement and for
/// every change after it. These were two copies before, and they had already
/// drifted: the change path built the struct by hand, so a field added to
/// `to_dto` reached the UI on the first event and never again.
fn to_dto(request: &VerificationRequest, state: &VerificationRequestState) -> VerificationRequestDto {
    let cancel = match state {
        VerificationRequestState::Cancelled(info) => Some(info),
        _ => None,
    };

    VerificationRequestDto {
        flow_id: request.flow_id().to_owned(),
        other_user_id: request.other_user_id().to_string(),
        other_device_id: None,
        is_self_verification: request.is_self_verification(),
        we_started: request.we_started(),
        state: request_state(state),
        cancel_reason: cancel.map(|c| c.reason().to_owned()),
        cancelled_by_us: cancel.map(CancelInfo::cancelled_by_us),
        cancel_code: cancel.map(|c| c.cancel_code().as_str().to_owned()),
    }
}

/// A cancelled flow is the one outcome the user is owed an explanation for, and
/// the one hardest to reconstruct afterwards — it looks identical in the UI
/// whether we sent the cancel, they did, or a timeout did. Log the attribution
/// at `warn` so a failed verification leaves a trail.
fn log_cancel(flow_id: &str, what: &str, info: &CancelInfo) {
    tracing::warn!(
        "{what} verification {flow_id} cancelled by {} — {} ({})",
        if info.cancelled_by_us() { "us" } else { "them" },
        info.cancel_code().as_str(),
        info.reason(),
    );
}

/// Register handlers for incoming verification requests and keep them running
/// for the life of the session.
pub async fn watch_requests(host: Host, core: Arc<MatrixCore>) {
    let client = core.client.clone();

    // Path 1: another of our own devices asks to verify, over to-device.
    let host_to_device = host.clone();
    let core_to_device = core.clone();
    client.add_event_handler(
        move |event: ToDeviceKeyVerificationRequestEvent, client: Client| {
            let host = host_to_device.clone();
            let core = core_to_device.clone();
            async move {
                let Some(request) = client
                    .encryption()
                    .get_verification_request(&event.sender, &event.content.transaction_id)
                    .await
                else {
                    return;
                };
                tokio::spawn(async move {
                    if incoming_dropped(&host, &core, &request).await {
                        ask_again(host, core, event.sender, Some(event.content.from_device)).await;
                    }
                });
            }
        },
    );

    // Path 2: someone verifies us from inside a room (the DM flow).
    let host_in_room = host.clone();
    let core_in_room = core.clone();
    client.add_event_handler(move |event: OriginalSyncRoomMessageEvent, client: Client| {
        let host = host_in_room.clone();
        let core = core_in_room.clone();
        async move {
            if !matches!(event.content.msgtype, MessageType::VerificationRequest(_)) {
                return;
            }
            let Some(request) = client
                .encryption()
                .get_verification_request(&event.sender, &event.event_id)
                .await
            else {
                return;
            };
            announce(host, core, request).await;
        }
    });

    // Keep this task alive; the handlers above live as long as the client does.
    std::future::pending::<()>().await;
}

/// Whether the SDK threw this new request away at once. It does that to both
/// when one comes in, or goes out, while another with the same user is open:
/// this device asked, and rather than accept, the person pressed verify over
/// there too.
fn crossed(request: &VerificationRequest) -> bool {
    matches!(request.state(), VerificationRequestState::Cancelled(info) if info.cancelled_by_us())
}

/// How soon after a request its cancel comes when an app dropped it itself,
/// rather than a person changing their mind.
const DROPPED_WITHIN: Duration = Duration::from_secs(3);

/// Announce a request from another of our devices, unless it crossed with ours.
/// True when it did, and there's nothing left of either.
///
/// Usually the SDK here sees them cross. But the other device's SDK drops both
/// too, and its cancel for ours can overtake its request: then the request
/// looks fine when it lands, and is cancelled from over there a moment later.
async fn incoming_dropped(host: &Host, core: &Arc<MatrixCore>, request: &VerificationRequest) -> bool {
    if crossed(request) {
        return true;
    }
    let they_dropped_ours = core.verifications.lock().await.iter().any(|r| {
        r.we_started() && r.other_user_id() == request.other_user_id() && r.cancel_info().is_some_and(|info| !info.cancelled_by_us())
    });
    let mut changes = request.changes();
    if !request.is_cancelled() {
        announce(host.clone(), core.clone(), request.clone()).await;
    }
    if !they_dropped_ours {
        return false;
    }
    let cancelled = async {
        while !request.is_cancelled() {
            if changes.next().await.is_none() {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(DROPPED_WITHIN, cancelled).await;
    request.cancel_info().is_some_and(|info| !info.cancelled_by_us())
}

/// How long the second of two devices leaves the other to ask again first.
const ASK_AGAIN_WAIT: Duration = Duration::from_secs(2);

/// Ask our other device afresh after its request and ours cancelled each
/// other, so there's one left to accept instead of two failures. `None` asks
/// all of them, for when we don't know which it was.
///
/// If the other device does this too, the new requests must not cross as well:
/// the higher device ID waits, one that doesn't know the other's waits longer,
/// and either leaves it be if it has been asked by then.
async fn ask_again(host: Host, core: Arc<MatrixCore>, user_id: OwnedUserId, device_id: Option<OwnedDeviceId>) {
    tracing::info!("verification: both devices asked at once; asking again");
    match (&device_id, core.client.device_id()) {
        (Some(theirs), Some(own)) if own < &**theirs => {}
        (Some(_), _) => tokio::time::sleep(ASK_AGAIN_WAIT).await,
        (None, _) => tokio::time::sleep(ASK_AGAIN_WAIT * 2).await,
    }
    let live = |r: &VerificationRequest| r.other_user_id() == user_id && !r.is_done() && !r.is_cancelled();
    if core.verifications.lock().await.iter().any(live) {
        return;
    }
    let asked = match &device_id {
        Some(id) => ask_device(&core, &user_id, id).await,
        None => ask_own_devices(&core, &user_id).await,
    };
    match asked {
        Ok(request) => announce(host, core, request).await,
        Err(e) => tracing::warn!("verification: couldn't ask again: {e}"),
    }
}

async fn ask_device(core: &MatrixCore, user_id: &UserId, device_id: &DeviceId) -> Result<VerificationRequest> {
    core.client
        .encryption()
        .get_device(user_id, device_id)
        .await
        .map_err(|e| Error::Other(e.to_string()))?
        .ok_or_else(|| Error::Other("that device is no longer signed in".into()))?
        .request_verification_with_methods(SAS_ONLY.to_vec())
        .await
        .map_err(|e| Error::Other(format!("couldn't start verification: {e}")))
}

/// Through our own *identity*, not our own device: a `Device`'s request goes
/// to that one device, and for `get_own_device()` that is this one. The
/// request went to ourselves, the SDK drops a request from itself, and nothing
/// ever showed up anywhere else — while the unanswered request sat open here
/// and got every incoming verification cancelled for the next ten minutes (see
/// `cancel_stale`).
async fn ask_own_devices(core: &MatrixCore, user_id: &UserId) -> Result<VerificationRequest> {
    core.client
        .encryption()
        .get_user_identity(user_id)
        .await
        .map_err(|e| Error::Other(e.to_string()))?
        .ok_or_else(|| {
            Error::Other("this account has no cross-signing keys yet, so there's nothing to verify against. set up recovery first.".into())
        })?
        .request_verification_with_methods(SAS_ONLY.to_vec())
        .await
        .map_err(|e| Error::Other(format!("couldn't start verification: {e}")))
}

/// Announce a request we just sent to our own devices, unless theirs landed in
/// the instant before it and it was cancelled at birth: then ask again.
async fn announce_own(host: &Host, core: &Arc<MatrixCore>, user_id: OwnedUserId, device_id: Option<OwnedDeviceId>, request: VerificationRequest) {
    if crossed(&request) {
        tokio::spawn(ask_again(host.clone(), core.clone(), user_id, device_id));
        return;
    }
    announce(host.clone(), core.clone(), request).await;
}

/// Tell the UI about a request, then follow it until it resolves.
async fn announce(host: Host, core: Arc<MatrixCore>, request: VerificationRequest) {
    {
        let mut tracked = core.verifications.lock().await;
        tracked.retain(|r| !r.is_done() && !r.is_cancelled());
        tracked.push(request.clone());
    }
    emit(&host, Event::VerificationRequest(to_dto(&request, &request.state())));

    tokio::spawn(async move {
        let is_self = request.is_self_verification();
        let flow_id = request.flow_id().to_owned();
        let mut changes = request.changes();
        while let Some(state) = changes.next().await {
            if let VerificationRequestState::Cancelled(info) = &state {
                log_cancel(&flow_id, "request", info);
            }

            tracing::info!(flow_id, we_started = request.we_started(), state = ?request_state(&state), "verification request");
            emit(&host, Event::VerificationRequestUpdate(to_dto(&request, &state)));

            // Once the other side picks SAS, start reporting emoji instead.
            if let VerificationRequestState::Transitioned { verification, .. } = &state
                && let Verification::SasV1(sas) = verification
            {
                watch_sas(host.clone(), sas.clone(), request.flow_id().to_owned());
            }

            if matches!(state, VerificationRequestState::Done) {
                // Verifying our own device is what unlocks the history; go and
                // fetch it rather than making the user restart the app.
                if is_self {
                    tokio::spawn(unlock_history(core.clone()));
                }
                break;
            }

            if matches!(state, VerificationRequestState::Cancelled(_)) {
                break;
            }
        }
    });
}

/// How long to wait for the backup decryption key to arrive after a
/// verification, before giving up and retrying with whatever keys we do have.
const BACKUP_WAIT: Duration = Duration::from_secs(30);

/// Pull in the message history a freshly verified device has just earned.
///
/// Verification succeeding is not the end of the story. The other device then
/// sends us our secrets — including the key to the server-side backup — as an
/// `m.secret.send`, and only once *that* lands can the backup be read. Nothing
/// drives the rest on its own, which is why the history used to stay unreadable
/// until the app was restarted and every timeline was rebuilt from scratch.
///
/// So: wait for the backup to come up, download the keys for the rooms the user
/// actually has open, and ask those timelines to decrypt again.
async fn unlock_history(core: Arc<MatrixCore>) {
    let backups = core.client.encryption().backups();

    let deadline = tokio::time::Instant::now() + BACKUP_WAIT;
    while !backups.are_enabled().await && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Snapshot rather than holding the lock across the network calls below —
    // opening a room takes the same lock.
    let open: Vec<_> =
        core.timelines.lock().await.values().map(|open| open.timeline.clone()).collect();

    for timeline in open {
        let room_id = timeline.room().room_id().to_owned();

        // Best-effort: a room with no keys in the backup, or no backup at all,
        // is not an error — the retry below still runs, because the keys may
        // have arrived over to-device gossip instead.
        if let Err(e) = backups.download_room_keys_for_room(&room_id).await {
            tracing::debug!("no backed-up keys for {room_id}: {e}");
        }

        let session_ids = undecryptable_sessions(&timeline).await;
        if session_ids.is_empty() {
            continue;
        }
        tracing::info!("retrying {} undecryptable sessions in {room_id}", session_ids.len());
        timeline.retry_decryption(session_ids).await;
    }
}

/// The Megolm sessions a timeline is currently showing as "can't decrypt".
async fn undecryptable_sessions(timeline: &matrix_sdk_ui::Timeline) -> BTreeSet<String> {
    timeline
        .items()
        .await
        .iter()
        .filter_map(|item| item.as_event())
        .filter_map(|event| match event.content().as_unable_to_decrypt() {
            Some(EncryptedMessage::MegolmV1AesSha2 { session_id, .. }) => Some(session_id.clone()),
            // Olm-encrypted and unknown-algorithm events have no session to
            // retry — no key will ever make them readable.
            _ => None,
        })
        .collect()
}

fn sas_dto(sas: &SasVerification, flow_id: &str, state: &SasState) -> SasStateDto {
    let stage = match state {
        SasState::Created { .. } => SasStage::Created,
        SasState::Started { .. } => SasStage::Started,
        SasState::Accepted { .. } => SasStage::Accepted,
        SasState::KeysExchanged { .. } => SasStage::KeysExchanged,
        SasState::Confirmed => SasStage::Confirmed,
        SasState::Done { .. } => SasStage::Done,
        SasState::Cancelled(_) => SasStage::Cancelled,
    };

    let emoji = sas.emoji().map(|list| {
        list.iter()
            .map(|e| SasEmoji {
                symbol: e.symbol.to_owned(),
                description: e.description.to_owned(),
            })
            .collect()
    });

    let cancel = sas.cancel_info();

    SasStateDto {
        flow_id: flow_id.to_owned(),
        other_user_id: sas.other_user_id().to_string(),
        state: stage,
        emoji,
        decimals: sas.decimals().map(|(a, b, c)| [a, b, c]),
        cancel_reason: cancel.as_ref().map(|c| c.reason().to_owned()),
        cancelled_by_us: cancel.as_ref().map(CancelInfo::cancelled_by_us),
        cancel_code: cancel.as_ref().map(|c| c.cancel_code().as_str().to_owned()),
    }
}

fn watch_sas(host: Host, sas: SasVerification, flow_id: String) {
    tokio::spawn(async move {
        // Subscribe *before* reading the current state. `changes()` only ever
        // yields transitions that happen after the call — it does not replay
        // where the SAS already is — so the state has to be read separately or
        // it is lost. Taking the subscription first makes the race harmless in
        // the only direction that matters: a transition landing in between is
        // queued and seen twice, rather than missed.
        //
        // This is not a corner case. `watch_sas` is spawned when the request
        // reaches `Transitioned`, and by then the SAS is frequently in
        // `Started` already — so the `accept()` below never ran, no emoji ever
        // arrived, and the flow sat there until the other client gave up.
        let mut changes = sas.changes();
        let mut state = sas.state();
        let mut accepted = false;

        loop {
            // `Started` means *they* sent the `m.key.verification.start` and we
            // are the side that has to answer with an `m.key.verification.accept`
            // before either device will send a key. Nothing in the SDK does this
            // for us, so a SAS left in this state simply stalls: no emoji ever
            // arrive, we go silent, and the other client eventually gives up
            // with "verification failed".
            //
            // We reach this state more often than it looks. Even when we started
            // SAS ourselves, the other side usually starts one too, and the spec
            // tie-break discards whichever start came from the lexicographically
            // larger device ID — so on roughly half of all verifications *our*
            // start is the one thrown away and theirs is the one we must accept.
            // That is why this failed for some people and not others.
            if matches!(state, SasState::Started { .. }) && !accepted {
                accepted = true;
                if let Err(e) = sas.accept().await {
                    tracing::error!("couldn't accept SAS verification {flow_id}: {e}");
                }
            }

            if let SasState::Cancelled(info) = &state {
                log_cancel(&flow_id, "sas", info);
            }

            let dto = sas_dto(&sas, &flow_id, &state);
            tracing::info!(flow_id, stage = ?dto.state, emoji = dto.emoji.is_some(), "verification sas");
            emit(&host, Event::SasUpdate(dto));
            if matches!(state, SasState::Done { .. } | SasState::Cancelled(_)) {
                break;
            }

            let Some(next) = changes.next().await else { break };
            state = next;
        }
    });
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------

async fn find_request(
    core: &MatrixCore,
    user_id: &str,
    flow_id: &str,
) -> Result<VerificationRequest> {
    let user_id = UserId::parse(user_id)?;
    core.client
        .encryption()
        .get_verification_request(&user_id, flow_id)
        .await
        .ok_or_else(|| Error::Other("that verification is no longer active".into()))
}

async fn find_sas(core: &MatrixCore, user_id: &str, flow_id: &str) -> Result<SasVerification> {
    let user_id = UserId::parse(user_id)?;
    match core.client.encryption().get_verification(&user_id, flow_id).await {
        Some(Verification::SasV1(sas)) => Ok(sas),
        _ => Err(Error::Other("that verification is no longer active".into())),
    }
}

/// Cancel every unfinished verification we're holding with `user_id`, before
/// starting a new one with them.
///
/// The crypto crate allows one live verification per *user*, not per device:
/// when a request arrives while another with the same user is still open, it
/// cancels both, with `m.user` — so the other device reports "your other
/// device cancelled the verification" and nobody pressed anything. Verifying
/// our own devices is all one user, so any leftover counts: a request this
/// device sent a minute ago and nobody answered, an incoming one put off with
/// "later", a first attempt before a retry. They stay open for ten minutes
/// until the SDK times them out, and every attempt in that window fails.
///
/// Our own leftovers we can close ourselves, before anything new goes out.
/// The cancel is sent first, so the other device has closed its copy by the
/// time the new request lands. Each one's outcome is emitted here, before the
/// new request is announced, so the UI sees the old flow end first and lets
/// the new one take the dialog.
async fn cancel_stale(host: &Host, core: &MatrixCore, user_id: &UserId) {
    let stale: Vec<_> = {
        let mut tracked = core.verifications.lock().await;
        tracked.retain(|r| !r.is_done() && !r.is_cancelled());
        tracked.iter().filter(|r| r.other_user_id() == user_id).cloned().collect()
    };
    for request in stale {
        tracing::info!(flow_id = request.flow_id(), "verification: cancelling a stale request before starting a new one");
        if let Err(e) = request.cancel().await {
            tracing::warn!(flow_id = request.flow_id(), "couldn't cancel stale verification: {e}");
        }
        emit(host, Event::VerificationRequestUpdate(to_dto(&request, &request.state())));
    }
}

/// Say yes to a request `user_id` has already sent us, if there is one, from
/// `device_id` where that matters. False when there was nothing to answer.
///
/// Pressing "verify" on both devices is the natural thing to do, and starting
/// a second request then is what broke it: ours cancelled theirs (see
/// `cancel_stale`), the other device's next press cancelled ours, and neither
/// ever got as far as the emoji.
async fn answer_waiting(core: &MatrixCore, user_id: &UserId, device_id: Option<&DeviceId>) -> Result<bool> {
    let waiting = core.verifications.lock().await.iter().rev().find(|r| asks_us(r, user_id, device_id)).cloned();
    let Some(request) = waiting else { return Ok(false) };
    tracing::info!(flow_id = request.flow_id(), "verification: answering the request already waiting");
    accept_request(&request).await?;
    Ok(true)
}

/// Whether this is a request from `user_id` that's still ours to answer.
fn asks_us(request: &VerificationRequest, user_id: &UserId, device_id: Option<&DeviceId>) -> bool {
    let VerificationRequestState::Requested { other_device_data, .. } = request.state() else { return false };
    !request.we_started()
        && !request.is_passive()
        && request.other_user_id() == user_id
        && device_id.is_none_or(|id| other_device_data.device_id() == id)
}

/// Ask another device (or user) to verify us, or answer them if they've
/// already asked.
pub async fn request(
    host: &Host,
    core: &Arc<MatrixCore>,
    user_id: Option<String>,
) -> Result<()> {
    let encryption = core.client.encryption();

    let request = match user_id {
        // Verifying another person happens in the DM you share with them.
        Some(user_id) => {
            let user_id = UserId::parse(&user_id)?;
            if answer_waiting(core, &user_id, None).await? {
                return Ok(());
            }
            cancel_stale(host, core, &user_id).await;
            let identity = encryption
                .get_user_identity(&user_id)
                .await
                .map_err(|e| Error::Other(e.to_string()))?
                .ok_or_else(|| Error::Other("we don't have that user's keys yet".into()))?;
            identity
                .request_verification_with_methods(SAS_ONLY.to_vec())
                .await
                .map_err(|e| Error::Other(format!("couldn't start verification: {e}")))?
        }
        // Verifying ourselves goes to all our other devices over to-device.
        None => {
            let user_id = core.own_user_id()?;
            if answer_waiting(core, &user_id, None).await? {
                return Ok(());
            }
            cancel_stale(host, core, &user_id).await;
            let request = ask_own_devices(core, &user_id).await?;
            announce_own(host, core, user_id, None, request).await;
            return Ok(());
        }
    };

    announce(host.clone(), core.clone(), request).await;
    Ok(())
}

pub async fn accept(core: &MatrixCore, user_id: &str, flow_id: &str) -> Result<()> {
    accept_request(&find_request(core, user_id, flow_id).await?).await
}

async fn accept_request(request: &VerificationRequest) -> Result<()> {
    // Advertise emoji only. `accept()` would also claim `m.qr_code.show.v1` and
    // `m.reciprocate.v1` — the SDK's defaults, because the `qrcode` feature is
    // on for the crypto crate — and the other client believes us: Element then
    // leads with "scan the code on your other device" for a code this app never
    // draws, and the user is stuck in a flow that cannot finish.
    request.accept_with_methods(SAS_ONLY.to_vec()).await?;
    // Emoji SAS is the only method the UI implements, so drive it directly
    // rather than waiting for the other side to choose. If they start one too,
    // the spec's tie-break picks a winner and `watch_sas` accepts theirs.
    //
    // `start_sas` sends nothing and returns `None` when their app didn't offer
    // emoji. Unless they've started one themselves, nothing will ever arrive,
    // so say so rather than leave the dialog waiting.
    if request.start_sas().await?.is_none() && !matches!(request.state(), VerificationRequestState::Transitioned { .. }) {
        tracing::warn!(flow_id = request.flow_id(), state = ?request.state(), "verification: couldn't start emoji SAS");
        return Err(Error::Other("their app didn't offer emoji verification, the only kind horo can do. cancel, and have them start it again from an app that offers emoji.".into()));
    }
    Ok(())
}

/// The user says the emoji match on both screens.
pub async fn confirm(core: &MatrixCore, user_id: &str, flow_id: &str) -> Result<()> {
    find_sas(core, user_id, flow_id).await?.confirm().await?;
    Ok(())
}

/// The user says the emoji do *not* match — this is a real security signal, so
/// it goes to the server as a mismatch rather than a plain cancel.
pub async fn mismatch(core: &MatrixCore, user_id: &str, flow_id: &str) -> Result<()> {
    find_sas(core, user_id, flow_id).await?.mismatch().await?;
    Ok(())
}

pub async fn cancel(core: &MatrixCore, user_id: &str, flow_id: &str) -> Result<()> {
    if let Ok(sas) = find_sas(core, user_id, flow_id).await {
        sas.cancel().await?;
        return Ok(());
    }
    find_request(core, user_id, flow_id).await?.cancel().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// this account's devices
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub device_id: String,
    pub display_name: Option<String>,
    pub is_verified: bool,
    /// True for the device this app is running as — it can't verify itself.
    pub is_current: bool,
    pub first_seen: u64,
}

/// Every device signed in to this account, current one first.
pub async fn own_devices(core: &MatrixCore) -> Result<Vec<DeviceInfo>> {
    let user_id = core.own_user_id()?;
    let current = core.client.device_id().map(|d| d.to_owned());

    let devices = core
        .client
        .encryption()
        .get_user_devices(&user_id)
        .await
        .map_err(|e| Error::Other(e.to_string()))?;

    let mut out: Vec<DeviceInfo> = devices
        .devices()
        // A deleted device lingers in the store briefly after a sign-out
        // elsewhere; showing it would just invite a pointless verification.
        .filter(|device| !device.is_deleted())
        .map(|device| DeviceInfo {
            device_id: device.device_id().to_string(),
            display_name: device.display_name().map(str::to_owned),
            // NOT `is_verified()`. That is true when a device is *either*
            // cross-signed or locally trusted, and the SDK locally trusts the
            // device it is running on — so our own session would always claim
            // to be verified, including before it ever has been. Only a
            // cross-signature is real evidence.
            is_verified: device.is_verified_with_cross_signing(),
            is_current: current.as_deref() == Some(device.device_id()),
            first_seen: device.first_time_seen_ts().0.into(),
        })
        .collect();

    // This device first, then unverified ones (they're what needs attention),
    // then the rest newest-first.
    out.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then(a.is_verified.cmp(&b.is_verified))
            .then(b.first_seen.cmp(&a.first_seen))
    });
    Ok(out)
}

/// Start verifying one of our own devices.
pub async fn verify_device(host: &Host, core: &Arc<MatrixCore>, device_id: &str) -> Result<()> {
    let user_id = core.own_user_id()?;
    let device_id = matrix_sdk::ruma::OwnedDeviceId::from(device_id);

    if answer_waiting(core, &user_id, Some(&device_id)).await? {
        return Ok(());
    }
    cancel_stale(host, core, &user_id).await;
    let request = ask_device(core, &user_id, &device_id).await?;
    announce_own(host, core, user_id, Some(device_id), request).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// recovery / key backup
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryStatus {
    pub state: RecoveryState,
    pub backup_exists: bool,
    pub cross_signing_ready: bool,
}

/// The SDK's `RecoveryState`, which isn't `Serialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RecoveryState {
    Enabled,
    Disabled,
    Incomplete,
    Unknown,
}

pub async fn recovery_status(core: &MatrixCore) -> Result<RecoveryStatus> {
    use matrix_sdk::encryption::recovery::RecoveryState as Sdk;

    let encryption = core.client.encryption();
    let state = match encryption.recovery().state() {
        Sdk::Enabled => RecoveryState::Enabled,
        Sdk::Disabled => RecoveryState::Disabled,
        Sdk::Incomplete => RecoveryState::Incomplete,
        Sdk::Unknown => RecoveryState::Unknown,
    };

    let cross_signing_ready = encryption
        .cross_signing_status()
        .await
        .is_some_and(|status| status.is_complete());

    Ok(RecoveryStatus {
        state,
        backup_exists: encryption.backups().exists_on_server().await.unwrap_or(false),
        cross_signing_ready,
    })
}

/// Turn on key backup and return the recovery key.
///
/// The key is shown once and never stored by us — losing it means losing access
/// to backed-up message history, which is exactly the trade-off recovery keys
/// exist to make explicit.
pub async fn enable_recovery(core: &MatrixCore) -> Result<String> {
    let key = core
        .client
        .encryption()
        .recovery()
        .enable()
        .wait_for_backups_to_upload()
        .await
        .map_err(|e| Error::Other(format!("couldn't enable recovery: {e}")))?;
    Ok(key)
}

/// Restore access to backed-up keys using a recovery key the user kept.
pub async fn recover(core: &Arc<MatrixCore>, recovery_key: &str) -> Result<()> {
    core.client
        .encryption()
        .recovery()
        .recover(recovery_key)
        .await
        .map_err(|e| Error::Other(format!("that recovery key didn't work: {e}")))?;

    // Same story as a successful verification: the keys are reachable now, but
    // the timelines already on screen won't notice by themselves.
    tokio::spawn(unlock_history(core.clone()));
    Ok(())
}
