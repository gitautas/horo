//! MatrixRTC voice calls over a LiveKit SFU.
//!
//! This follows the MSC3401/MSC4143 shape that Element Call uses, so horo can
//! join a call started from Element X and vice versa:
//!
//! 1. Advertise membership by writing an `org.matrix.msc3401.call.member` state
//!    event, keyed by `_<user_id>_<device_id>`, naming the LiveKit focus we'd
//!    like to use. Other clients read this to know who's in the call.
//! 2. Get a short-lived OpenID token from our homeserver — this is how the SFU
//!    verifies we are who we say we are without ever seeing our access token.
//! 3. Trade that token at the LiveKit JWT service for a room-scoped JWT.
//! 4. Hand the JWT and SFU URL to whatever does the media: `livekit-client`
//!    in the Tauri shell's WebView, or this crate's own [`crate::livekit`]
//!    and [`crate::peer`] in the gpui app.
//! 5. If we were first in, send an `m.rtc.notification` so everyone else's
//!    phone rings. A membership on its own is silent: Element only rings for
//!    the notification, and so does the homeserver's push rule for calls.
//!
//! This part needs no media, so it builds without the crate's `media`
//! feature, which is how the Tauri shell uses it.

use std::time::Duration;

use matrix_sdk::ruma::{
    MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, RoomId,
    api::client::account::request_openid_token,
    events::{
        Mentions,
        call::member::{
            ActiveFocus, ActiveLivekitFocus, Application, CallApplicationContent,
            CallMemberEventContent, CallMemberStateKey, CallScope, Focus, LivekitFocus,
        },
        relation::Reference,
        rtc::notification::{CallIntent, NotificationType, RtcNotificationEventContent},
    },
};
use serde::{Deserialize, Serialize};

use horo_core::{
    error::{Error, Result},
    matrix::MatrixCore,
};

/// How long a membership advertisement stays valid before it must be refreshed.
///
/// This is the longest a client that vanished without hanging up (a crash, a
/// laptop lid, a dropped network) keeps showing in the call. Element Call can
/// afford four hours because it also leaves a delayed "hung up" event with the
/// homeserver (MSC4140); ours don't all support that, so the lifetime itself
/// has to stay short.
const MEMBERSHIP_TTL: Duration = Duration::from_secs(10 * 60);

/// How often a client in a call re-publishes its membership: often enough
/// that one failed refresh still leaves the membership standing.
pub const MEMBERSHIP_REFRESH: Duration = Duration::from_secs(4 * 60);

/// How long the other end rings for. Matches `RING_TIMEOUT_MS` in `call.ts`,
/// so a horo on the other end and an Element one give up at the same moment.
const RING_LIFETIME: Duration = Duration::from_secs(45);

/// The Matrix state event type for MatrixRTC call memberships (MSC3401/MSC4143).
const CALL_MEMBER_EVENT_TYPE: &str = "org.matrix.msc3401.call.member";

/// Custom namespaced fields on `org.matrix.msc3401.call.member` advertising
/// whether this participant is currently streaming camera and/or screen so
/// users outside the call can see stream icons in the sidebar roster.
pub const MEDIA_CAMERA_KEY: &str = "im.horo.camera";
pub const MEDIA_SCREEN_KEY: &str = "im.horo.screen";

/// The name Element Call sends and every client listens for. Ruma sends the
/// stable `m.rtc.notification`, which matrix-js-sdk (Element Web and Desktop)
/// doesn't know yet.
const RTC_NOTIFICATION: &str = "org.matrix.msc4075.rtc.notification";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallCredentials {
    /// WebSocket URL of the SFU, e.g. `wss://livekit.example.org`.
    pub livekit_url: String,
    /// Room-scoped JWT for `livekit-client` to connect with.
    pub jwt: String,
    /// The LiveKit room name — the Matrix room ID, so every client agrees.
    pub alias: String,
    pub room_id: String,
    /// We started this call and rang the other end, so the caller should hear
    /// ringback until someone picks up.
    pub ringing: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallParticipants {
    pub room_id: String,
    pub user_ids: Vec<String>,
    pub is_active: bool,
}

#[derive(Deserialize)]
struct SfuResponse {
    jwt: String,
    url: String,
}

/// The LiveKit SFU our own homeserver advertises, for a call we're starting.
/// Joining someone else's call uses *their* focus instead, so we land on
/// their SFU rather than a second, disconnected one.
async fn own_focus(core: &MatrixCore) -> Result<String> {
    // Per the Matrix spec, `.well-known/matrix/client` lives on the user's
    // server name (e.g. `matrix.org`), not the delegated homeserver base URL
    // (e.g. `matrix-client.matrix.org`, which 404s on `.well-known`). Try the
    // server name first, then fall back to the resolved homeserver URL.
    if let Ok(user_id) = core.own_user_id() {
        let server_url = format!("https://{}", user_id.server_name());
        if let Some(url) = horo_core::matrix::auth::discover_livekit_focus(&server_url).await {
            return Ok(url);
        }
    }
    horo_core::matrix::auth::discover_livekit_focus(core.client.homeserver().as_str())
        .await
        .ok_or_else(|| {
            Error::Other(
                "no livekit server configured — ask your homeserver admin to advertise \
                 one in .well-known"
                    .into(),
            )
        })
}

/// Read the focus out of the oldest live membership, matching the
/// `oldest_membership` focus-selection rule the MSC specifies.
async fn focus_from_existing_members(core: &MatrixCore, room_id: &RoomId) -> Option<String> {
    let room = core.client.get_room(room_id)?;
    let events = room.get_state_events_static::<CallMemberEventContent>().await.ok()?;

    let mut candidates: Vec<(u64, String)> = Vec::new();

    for raw in events {
        let Ok(event) = raw.deserialize() else { continue };
        let Some(original) = event.as_sync().and_then(|sync| sync.as_original()) else {
            continue;
        };
        let origin_ts: u64 = original.origin_server_ts.0.into();

        for membership in original.content.active_memberships(Some(original.origin_server_ts)) {
            for focus in membership.foci_preferred() {
                if let Focus::Livekit(livekit) = focus {
                    candidates.push((origin_ts, livekit.service_url.clone()));
                }
            }
        }
    }

    candidates.sort_by_key(|(ts, _)| *ts);
    candidates.into_iter().next().map(|(_, url)| url)
}

fn state_key(core: &MatrixCore) -> Result<CallMemberStateKey> {
    let user_id = core.own_user_id()?;
    let device_id = core
        .client
        .device_id()
        .ok_or_else(|| Error::Other("no device id on this session".into()))?
        .to_owned();
    // `underscore: true` produces the `_@user:server_DEVICE` form Element Call
    // writes; the leading underscore keeps the key legal for older servers.
    Ok(CallMemberStateKey::new(user_id, Some(device_id.to_string()), true))
}

/// Announce that we're in the call, and get credentials for the SFU.
pub async fn join(core: &MatrixCore, room_id: &RoomId, video: bool) -> Result<CallCredentials> {
    join_with_focus(core, room_id, video, None).await
}

/// Like [`join`], with an optional LiveKit focus service URL override (used
/// when starting a call in a Space/room with a custom `im.horo.rtc_config`).
pub async fn join_with_focus(
    core: &MatrixCore,
    room_id: &RoomId,
    video: bool,
    focus_override: Option<String>,
) -> Result<CallCredentials> {
    join_with_media(core, room_id, video, false, focus_override).await
}

/// [`join_with_focus`], with our camera and screen-share flags as they stand.
async fn join_with_media(
    core: &MatrixCore,
    room_id: &RoomId,
    video: bool,
    screen: bool,
    focus_override: Option<String>,
) -> Result<CallCredentials> {
    let room = core.room(&room_id.to_owned())?;
    // Read before our own membership goes in: nobody here yet means we are the
    // one starting the call, and the one who has to ring everyone else.
    let existing = focus_from_existing_members(core, room_id).await;
    // Except in a voice room, where the call is the room: walking into one is
    // like walking into a Discord voice channel, and nobody gets pinged for that.
    // The notification also counts as the room's latest message, which jumped
    // the room to the top of everyone's sidebar each time someone came in.
    let starting = existing.is_none() && !is_voice_room(&room);
    let service_url = match existing {
        Some(url) => url,
        None => match focus_override.map(|u| u.trim().to_owned()).filter(|u| !u.is_empty()) {
            Some(url) => url,
            None => own_focus(core).await?,
        },
    };
    let alias = room_id.to_string();

    let membership = publish(core, &room, &service_url, video, screen).await?;

    // Get the SFU token only after the membership is published: if the token
    // request fails we still want other clients to see us trying to join, and
    // the caller retries rather than silently sitting outside the call.
    let mut credentials = match fetch_credentials(core, &service_url, &alias).await {
        Ok(credentials) => credentials,
        Err(e) => {
            // Don't leave a phantom participant behind on failure.
            let _ = leave(core, room_id).await;
            return Err(e);
        }
    };

    // Only once we can actually take the call: ringing someone into a call we
    // then fail to join would have them answer to an empty room.
    if starting {
        match notify(&room, membership, video).await {
            Ok(rang) => credentials.ringing = rang,
            // The call itself is fine; they'll see it in the room list, they
            // just won't be rung for it.
            Err(e) => tracing::warn!("couldn't send the call notification: {e}"),
        }
    }

    Ok(credentials)
}

/// Write our `call.member` state event, good for [`MEMBERSHIP_TTL`].
async fn publish(
    core: &MatrixCore,
    room: &matrix_sdk::Room,
    service_url: &str,
    camera: bool,
    screen: bool,
) -> Result<OwnedEventId> {
    // Every client uses the Matrix room ID as the LiveKit room name, which is
    // what puts us all in the same SFU room.
    let alias = room.room_id().to_string();
    let device_id = core
        .client
        .device_id()
        .ok_or_else(|| Error::Other("no device id on this session".into()))?
        .to_owned();

    let content = CallMemberEventContent::new(
        Application::Call(CallApplicationContent::new(String::new(), CallScope::Room)),
        device_id,
        ActiveFocus::Livekit(ActiveLivekitFocus::new()),
        vec![Focus::Livekit(LivekitFocus::new(alias, service_url.to_owned()))],
        None,
        Some(MEMBERSHIP_TTL),
    );
    let mut body = serde_json::to_value(&content)?;
    if let Some(obj) = body.as_object_mut() {
        obj.insert(MEDIA_CAMERA_KEY.into(), serde_json::Value::Bool(camera));
        obj.insert(MEDIA_SCREEN_KEY.into(), serde_json::Value::Bool(screen));
    }

    let key = state_key(core)?;
    Ok(room.send_state_event_raw(CALL_MEMBER_EVENT_TYPE, key.as_ref(), body).await?.event_id)
}

fn is_voice_room(room: &matrix_sdk::Room) -> bool {
    let room_type = room.room_type().map(|t| t.as_str().to_owned());
    room.is_call() || horo_core::matrix::rooms::is_call_room_type(room_type.as_deref())
}

/// Tell the room a call has started. Returns whether that rings phones.
///
/// A DM rings; a group room gets an ordinary notification. That is Element
/// Call's rule and ours (`notify.ts` rings for DMs only), since a group call
/// that rings forty phones is how a room ends up muted.
async fn notify(room: &matrix_sdk::Room, membership: OwnedEventId, video: bool) -> Result<bool> {
    let ring = room.is_direct().await.unwrap_or(false);
    let content = notification(membership, ring, video, MilliSecondsSinceUnixEpoch::now());
    room.send_raw(RTC_NOTIFICATION, serde_json::to_value(&content)?).await?;
    Ok(ring)
}

fn notification(
    membership: OwnedEventId,
    ring: bool,
    video: bool,
    now: MilliSecondsSinceUnixEpoch,
) -> RtcNotificationEventContent {
    let kind = if ring { NotificationType::Ring } else { NotificationType::Notification };
    let mut content = RtcNotificationEventContent::new(now, RING_LIFETIME, kind);
    content.mentions = Some(Mentions::with_room_mention());
    content.relates_to = Some(Reference::new(membership));
    content.call_intent = Some(if video { CallIntent::Video } else { CallIntent::Audio });
    content
}

async fn fetch_credentials(
    core: &MatrixCore,
    service_url: &str,
    alias: &str,
) -> Result<CallCredentials> {
    let user_id = core.own_user_id()?;
    let device_id = core
        .client
        .device_id()
        .ok_or_else(|| Error::Other("no device id on this session".into()))?
        .to_string();

    // The OpenID token is a deliberately narrow credential: the SFU can use it
    // to ask our homeserver "is this really @user:server?" and nothing else.
    let openid = core
        .client
        .send(request_openid_token::v3::Request::new(user_id))
        .await
        .map_err(|e| Error::Other(format!("homeserver refused an openid token: {e}")))?;

    let endpoint = url::Url::parse(service_url)
        .and_then(|base| base.join("/sfu/get"))
        .map_err(|e| Error::Other(format!("bad livekit service url: {e}")))?;

    let body = serde_json::json!({
        "room": alias,
        "openid_token": {
            "access_token": openid.access_token,
            "token_type": openid.token_type.to_string(),
            "matrix_server_name": openid.matrix_server_name.to_string(),
            "expires_in": openid.expires_in.as_secs(),
        },
        "device_id": device_id,
    });

    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?
        .post(endpoint)
        .json(&body)
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(Error::Other(format!("livekit token service said {status}: {text}")));
    }

    let sfu: SfuResponse = response.json().await?;

    Ok(CallCredentials {
        livekit_url: sfu.url,
        jwt: sfu.jwt,
        alias: alias.to_owned(),
        room_id: alias.to_owned(),
        ringing: false,
    })
}

/// Withdraw our membership. Sending empty content is how the MSC spells
/// "hung up"; redacting would lose the history other clients rely on.
pub async fn leave(core: &MatrixCore, room_id: &RoomId) -> Result<()> {
    let room = core.room(&room_id.to_owned())?;
    let content = CallMemberEventContent::new_empty(None);
    room.send_state_event_for_key(&state_key(core)?, content).await?;
    Ok(())
}

/// Update our `im.horo.camera` / `im.horo.screen` flags on our active
/// `org.matrix.msc3401.call.member` state event so users outside the call see
/// live webcam / screen-share icons in the voice room roster.
pub async fn update_media(core: &MatrixCore, room_id: &RoomId, camera: bool, screen: bool) -> Result<()> {
    let room = core.room(&room_id.to_owned())?;
    let key = state_key(core)?;
    let Some(mut content) = own_member_content(&room, key.as_ref()).await else {
        return Ok(());
    };
    let Some(obj) = content.as_object_mut() else {
        return Ok(());
    };
    // Only update while our membership is actually active (not empty `{}`).
    if obj.get("application").is_none() && obj.get("memberships").is_none() {
        return Ok(());
    }
    let cur_cam = obj.get(MEDIA_CAMERA_KEY).and_then(|v| v.as_bool()).unwrap_or(false);
    let cur_scr = obj.get(MEDIA_SCREEN_KEY).and_then(|v| v.as_bool()).unwrap_or(false);
    if cur_cam == camera && cur_scr == screen {
        return Ok(());
    }
    obj.insert(MEDIA_CAMERA_KEY.into(), serde_json::Value::Bool(camera));
    obj.insert(MEDIA_SCREEN_KEY.into(), serde_json::Value::Bool(screen));
    room.send_state_event_raw(CALL_MEMBER_EVENT_TYPE, key.as_ref(), content).await?;
    Ok(())
}

async fn own_member_content(room: &matrix_sdk::Room, state_key: &str) -> Option<serde_json::Value> {
    let ev_type = matrix_sdk::ruma::events::StateEventType::from(CALL_MEMBER_EVENT_TYPE);
    let raw = room.get_state_event(ev_type, state_key).await.ok()??;
    let json = match &raw {
        matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Sync(r) => {
            r.deserialize_as_unchecked::<serde_json::Value>()
        }
        matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState::Stripped(r) => {
            r.deserialize_as_unchecked::<serde_json::Value>()
        }
    }
    .ok()?;
    json.get("content").cloned()
}

/// Re-publish our membership so it doesn't expire mid-call.
pub async fn refresh(core: &MatrixCore, room_id: &RoomId) -> Result<()> {
    // Checked up front so a call that emptied out while we were in it ends here,
    // rather than quietly starting a fresh one on our own SFU.
    let service_url = focus_from_existing_members(core, room_id)
        .await
        .ok_or_else(|| Error::Other("call is no longer active".into()))?;
    let room = core.room(&room_id.to_owned())?;
    let (camera, screen) = match own_member_content(&room, state_key(core)?.as_ref()).await {
        Some(content) => (
            content.get(MEDIA_CAMERA_KEY).and_then(|v| v.as_bool()).unwrap_or(false),
            content.get(MEDIA_SCREEN_KEY).and_then(|v| v.as_bool()).unwrap_or(false),
        ),
        None => (false, false),
    };
    // Only the membership: the SFU token we hold is still good, and fetching
    // one every few minutes would be wasted round trips. Never rings either.
    publish(core, &room, &service_url, camera, screen).await.map(|_| ())
}

/// Who is currently in the call, for the participant tiles and the room list dot.
pub async fn participants(core: &MatrixCore, room_id: &RoomId) -> Result<CallParticipants> {
    let room = core.room(&room_id.to_owned())?;
    Ok(CallParticipants {
        room_id: room_id.to_string(),
        user_ids: room.active_room_call_participants().iter().map(|u| u.to_string()).collect(),
        is_active: room.has_active_room_call(),
    })
}

/// Every room with a call in progress — drives the call indicator in the sidebar.
pub async fn active_calls(core: &MatrixCore) -> Result<Vec<OwnedRoomId>> {
    Ok(core
        .client
        .joined_rooms()
        .into_iter()
        .filter(|room| room.has_active_room_call())
        .map(|room| room.room_id().to_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::{owned_event_id, uint};
    use serde_json::json;

    use super::*;

    /// The shape Element Call sends, which is what Element X and Web ring for.
    #[test]
    fn notification_matches_element_call() {
        let content = notification(
            owned_event_id!("$member"),
            true,
            false,
            MilliSecondsSinceUnixEpoch(uint!(1_000)),
        );

        assert_eq!(
            serde_json::to_value(&content).unwrap(),
            json!({
                "sender_ts": 1_000,
                "lifetime": 45_000,
                "m.mentions": { "room": true },
                "m.relates_to": { "rel_type": "m.reference", "event_id": "$member" },
                "notification_type": "ring",
                "m.call.intent": "audio",
            }),
        );
    }
}
