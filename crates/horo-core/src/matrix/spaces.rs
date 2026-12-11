//! Space Settings backend: native Matrix Space metadata (name, description,
//! icon, join rules, members, power levels, bans) plus `im.horo.space_profile`
//! state (banner preset, traits, and space tag).

use matrix_sdk::{
    RoomMemberships,
    deserialized_responses::RawAnySyncOrStrippedState,
    ruma::{
        Int, OwnedRoomAliasId, RoomId, UserId,
        events::{
            StateEventType,
            room::{
                canonical_alias::RoomCanonicalAliasEventContent,
                join_rules::{JoinRule, RoomJoinRulesEventContent},
                power_levels::{PowerLevelAction, UserPowerLevel},
            },
        },
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    dto::{RoomMemberDto, RoomMembership, Verification},
    error::{Error, Result},
    matrix::{MatrixCore, directory, roles, rooms},
    media_metadata::strip_location,
};

pub const PROFILE_EVENT_TYPE: &str = "im.horo.space_profile";
pub const RTC_CONFIG_EVENT_TYPE: &str = "im.horo.rtc_config";

/// Admin-configurable LiveKit / WebRTC call defaults and limits, stored as
/// `im.horo.rtc_config` (state key `""`) on a Space or voice room, or published
/// homeserver-wide under `im.horo.rtc_defaults` in `/.well-known/matrix/client`.
///
/// Any `None` field inherits from the next lower layer (room → space →
/// homeserver `.well-known` → built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RtcConfigDto {
    /// Voice microphone Opus bitrate in kbit/s (e.g. 24, 32, 64, 96, 128).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_bitrate_kbps: Option<u32>,
    /// Screen-share audio Opus bitrate in kbit/s (e.g. 32, 64, 96, 128).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_audio_bitrate_kbps: Option<u32>,
    /// Camera VP8 reference bitrate at 720p in kbit/s (e.g. 600, 1200, 2000, 3000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_bitrate_kbps: Option<u32>,
    /// Camera maximum FPS (e.g. 15, 24, 30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_max_fps: Option<u32>,
    /// Screen-share VP8 reference bitrate at 1080p in kbit/s (e.g. 1200, 2500, 4000, 6000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_bitrate_kbps: Option<u32>,
    /// Screen-share max resolution preset ("720p" or "1080p").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_max_resolution: Option<String>,
    /// Screen-share maximum FPS (e.g. 15, 30, 60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_max_fps: Option<u32>,
    /// Optional custom LiveKit focus service URL overriding `.well-known`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub livekit_service_url: Option<String>,
}

impl RtcConfigDto {
    /// Overlay `higher` on top of `self`: every `Some` field in `higher` wins.
    pub fn merge(&self, higher: &RtcConfigDto) -> RtcConfigDto {
        RtcConfigDto {
            audio_bitrate_kbps: higher.audio_bitrate_kbps.or(self.audio_bitrate_kbps),
            screen_audio_bitrate_kbps: higher.screen_audio_bitrate_kbps.or(self.screen_audio_bitrate_kbps),
            camera_bitrate_kbps: higher.camera_bitrate_kbps.or(self.camera_bitrate_kbps),
            camera_max_fps: higher.camera_max_fps.or(self.camera_max_fps),
            screen_bitrate_kbps: higher.screen_bitrate_kbps.or(self.screen_bitrate_kbps),
            screen_max_resolution: higher
                .screen_max_resolution
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| self.screen_max_resolution.clone()),
            screen_max_fps: higher.screen_max_fps.or(self.screen_max_fps),
            livekit_service_url: higher
                .livekit_service_url
                .clone()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| self.livekit_service_url.clone()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceTrait {
    pub emoji: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceProfileDto {
    /// Banner gradient preset id (e.g. "pink", "blurple", "coral", ...).
    #[serde(default)]
    pub banner: Option<String>,
    /// Custom uploaded banner image (`mxc://...`). Takes priority over `banner`.
    #[serde(default)]
    pub banner_url: Option<String>,
    /// Short 2-4 char badge tag for the space.
    #[serde(default)]
    pub tag: Option<String>,
    /// Up to 5 short personality/interest traits.
    #[serde(default)]
    pub traits: Vec<SpaceTrait>,
    /// Optional custom invite link base URL (e.g. `https://m.uwu.lt/#/`),
    /// replacing the default `https://matrix.to/#/`.
    #[serde(default)]
    pub link_base: Option<String>,
}

/// Extract the homeserver domain from a Matrix room ID (`!id:domain`) or
/// canonical alias (`#alias:domain`).
pub fn space_server_name(address: &str) -> Option<&str> {
    address.split_once(':').map(|(_, host)| host.trim()).filter(|h| !h.is_empty())
}

/// Build the shareable invite URL for a Space. Uses `link_base` when set;
/// otherwise infers `https://<homeserver>/#/` from the Space's alias/room ID,
/// or from `fallback_host` (the Space's creator/homeserver domain for Matrix
/// v12+ room IDs that omit `:domain`), falling back to `https://matrix.to/#/`.
pub fn space_invite_url(link_base: Option<&str>, address: &str, fallback_host: Option<&str>) -> String {
    let inferred;
    let base = match link_base.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => custom,
        None => match space_server_name(address).or_else(|| fallback_host.map(str::trim).filter(|s| !s.is_empty())) {
            Some(host) => {
                inferred = format!("https://{host}/#/");
                inferred.as_str()
            }
            None => "https://matrix.to/#/",
        },
    };
    if base.ends_with('/') || base.ends_with('#') || base.ends_with('=') {
        format!("{base}{address}")
    } else {
        format!("{base}/{address}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceDetailsDto {
    pub id: String,
    pub name: String,
    pub topic: String,
    pub avatar_url: Option<String>,
    pub canonical_alias: Option<String>,
    /// The signed-in user's homeserver domain (used when creating aliases).
    pub homeserver_domain: String,
    /// The homeserver domain this Space belongs to (from its alias, room ID,
    /// or `m.room.create` sender for v12+ rooms without `:domain`).
    pub space_homeserver: String,
    pub member_count: u64,
    pub join_rule: String,
    pub profile: SpaceProfileDto,
    pub rtc_config: RtcConfigDto,
    pub can_edit_name: bool,
    pub can_edit_topic: bool,
    pub can_edit_avatar: bool,
    pub can_edit_profile: bool,
    pub can_edit_rtc_config: bool,
    pub can_edit_access: bool,
    pub can_edit_alias: bool,
    pub can_manage_roles: bool,
    pub can_kick: bool,
    pub can_ban: bool,
    pub can_change_power: bool,
}

/// Read `im.horo.space_profile` from a Space.
///
/// Sliding Sync's `RoomListService` uses a fixed `required_state` set that
/// doesn't include custom state event types like `im.horo.space_profile`, so
/// the local SDK store won't receive it via sync. Query the homeserver
/// directly and fall back to the local cache only when offline.
pub async fn get_profile(core: &MatrixCore, space_id: &RoomId) -> Result<SpaceProfileDto> {
    use matrix_sdk::ruma::api::{client::state::get_state_event_for_key, error::ErrorKind};

    let req = get_state_event_for_key::v3::Request::new(
        space_id.to_owned(),
        StateEventType::from(PROFILE_EVENT_TYPE),
        String::new(),
    );
    match core.client.send(req).await {
        Ok(resp) => {
            return Ok(resp
                .into_content()
                .deserialize_as_unchecked::<SpaceProfileDto>()
                .unwrap_or_default());
        }
        Err(err) if matches!(err.client_api_error_kind(), Some(ErrorKind::NotFound)) => {
            return Ok(SpaceProfileDto::default());
        }
        Err(err) => {
            tracing::debug!("couldn't fetch {PROFILE_EVENT_TYPE} for {space_id} from server, falling back to cache: {err}");
        }
    }

    let room = core.room(&space_id.to_owned())?;
    let Some(event) = room.get_state_event(StateEventType::from(PROFILE_EVENT_TYPE), "").await? else {
        return Ok(SpaceProfileDto::default());
    };
    let value = match &event {
        RawAnySyncOrStrippedState::Sync(raw) => raw.deserialize_as_unchecked::<serde_json::Value>(),
        RawAnySyncOrStrippedState::Stripped(raw) => raw.deserialize_as_unchecked::<serde_json::Value>(),
    };
    let Ok(value) = value else {
        return Ok(SpaceProfileDto::default());
    };
    let content = value.get("content").cloned().unwrap_or_default();
    Ok(serde_json::from_value(content).unwrap_or_default())
}

/// Write `im.horo.space_profile` to a Space.
pub async fn save_profile(core: &MatrixCore, space_id: &RoomId, profile: &SpaceProfileDto) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    let body = serde_json::to_value(profile).map_err(|e| Error::Other(e.to_string()))?;
    room.send_state_event_raw(PROFILE_EVENT_TYPE, "", body).await?;
    Ok(())
}

/// Read `im.horo.rtc_config` from a Space or voice room (direct homeserver
/// query with offline cache fallback, since Sliding Sync doesn't include
/// custom state event types).
pub async fn get_rtc_config(core: &MatrixCore, room_id: &RoomId) -> Result<RtcConfigDto> {
    use matrix_sdk::ruma::api::{client::state::get_state_event_for_key, error::ErrorKind};

    let req = get_state_event_for_key::v3::Request::new(
        room_id.to_owned(),
        StateEventType::from(RTC_CONFIG_EVENT_TYPE),
        String::new(),
    );
    match core.client.send(req).await {
        Ok(resp) => {
            return Ok(resp
                .into_content()
                .deserialize_as_unchecked::<RtcConfigDto>()
                .unwrap_or_default());
        }
        Err(err) if matches!(err.client_api_error_kind(), Some(ErrorKind::NotFound)) => {
            return Ok(RtcConfigDto::default());
        }
        Err(err) => {
            tracing::debug!("couldn't fetch {RTC_CONFIG_EVENT_TYPE} for {room_id} from server, falling back to cache: {err}");
        }
    }

    let room = core.room(&room_id.to_owned())?;
    let Some(event) = room.get_state_event(StateEventType::from(RTC_CONFIG_EVENT_TYPE), "").await? else {
        return Ok(RtcConfigDto::default());
    };
    let value = match &event {
        RawAnySyncOrStrippedState::Sync(raw) => raw.deserialize_as_unchecked::<serde_json::Value>(),
        RawAnySyncOrStrippedState::Stripped(raw) => raw.deserialize_as_unchecked::<serde_json::Value>(),
    };
    let Ok(value) = value else {
        return Ok(RtcConfigDto::default());
    };
    let content = value.get("content").cloned().unwrap_or_default();
    Ok(serde_json::from_value(content).unwrap_or_default())
}

/// Write `im.horo.rtc_config` to a Space or voice room.
pub async fn save_rtc_config(core: &MatrixCore, room_id: &RoomId, cfg: &RtcConfigDto) -> Result<()> {
    let room = core.room(&room_id.to_owned())?;
    let body = serde_json::to_value(cfg).map_err(|e| Error::Other(e.to_string()))?;
    room.send_state_event_raw(RTC_CONFIG_EVENT_TYPE, "", body).await?;
    Ok(())
}

/// Read optional homeserver-wide RTC defaults from `/.well-known/matrix/client`
/// under `"im.horo.rtc_defaults"`.
pub async fn discover_well_known_rtc_config(homeserver_url: &str) -> Option<RtcConfigDto> {
    let base = url::Url::parse(homeserver_url).ok()?;
    let well_known = base.join("/.well-known/matrix/client").ok()?;
    let body: serde_json::Value = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?
        .get(well_known)
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let block = body.get("im.horo.rtc_defaults")?;
    serde_json::from_value(block.clone()).ok()
}

/// Resolve the effective RTC config for a call in `room_id`, layering:
/// homeserver `.well-known` → parent Space `im.horo.rtc_config` → room `im.horo.rtc_config`.
pub async fn resolve_rtc_config(core: &MatrixCore, room_id: &RoomId, space_id: Option<&RoomId>) -> RtcConfigDto {
    let server_url = core.own_user_id().ok().map(|u| format!("https://{}", u.server_name()));
    let hs_url = core.client.homeserver().to_string();
    let (wk, space_cfg, room_cfg) = tokio::join!(
        async {
            if let Some(url) = &server_url
                && let Some(cfg) = discover_well_known_rtc_config(url).await
            {
                return Some(cfg);
            }
            discover_well_known_rtc_config(&hs_url).await
        },
        async {
            match space_id {
                Some(sid) => get_rtc_config(core, sid).await.unwrap_or_default(),
                None => RtcConfigDto::default(),
            }
        },
        async { get_rtc_config(core, room_id).await.unwrap_or_default() },
    );
    wk.unwrap_or_default().merge(&space_cfg).merge(&room_cfg)
}

/// Read full Space details, permissions, and custom profile for Space Settings.
pub async fn details(core: &MatrixCore, space_id: &RoomId) -> Result<SpaceDetailsDto> {
    let room = core.room(&space_id.to_owned())?;
    let own = core.own_user_id()?;
    let name = room.display_name().await.map(|d| d.to_string()).unwrap_or_else(|_| space_id.to_string());
    let topic = room.topic().unwrap_or_default();
    let avatar_url = room.avatar_url().map(|u| u.to_string());
    let canonical_alias = room.canonical_alias().map(|a| a.to_string());
    let member_count = room.joined_members_count();
    let join_rule = match room.join_rule() {
        Some(JoinRule::Public) => "public",
        Some(JoinRule::Knock) | Some(JoinRule::KnockRestricted(_)) => "knock",
        Some(JoinRule::Restricted(_)) => "restricted",
        _ => "invite",
    }
    .to_owned();
    let (profile, rtc_config) = tokio::join!(
        async { get_profile(core, space_id).await.unwrap_or_default() },
        async { get_rtc_config(core, space_id).await.unwrap_or_default() },
    );

    let (
        can_edit_name,
        can_edit_topic,
        can_edit_avatar,
        can_edit_profile,
        can_edit_rtc_config,
        can_edit_access,
        can_edit_alias,
        can_manage_roles,
        can_kick,
        can_ban,
        can_change_power,
    ) = match room.power_levels().await {
        Ok(pl) => (
            pl.user_can_send_state(&own, StateEventType::RoomName),
            pl.user_can_send_state(&own, StateEventType::RoomTopic),
            pl.user_can_send_state(&own, StateEventType::RoomAvatar),
            pl.user_can_send_state(&own, StateEventType::from(PROFILE_EVENT_TYPE)),
            pl.user_can_send_state(&own, StateEventType::from(RTC_CONFIG_EVENT_TYPE)),
            pl.user_can_send_state(&own, StateEventType::RoomJoinRules),
            pl.user_can_send_state(&own, StateEventType::RoomCanonicalAlias),
            pl.user_can_send_state(&own, StateEventType::from(roles::EVENT_TYPE)),
            pl.user_can_do(&own, PowerLevelAction::Kick),
            pl.user_can_do(&own, PowerLevelAction::Ban),
            pl.user_can_send_state(&own, StateEventType::RoomPowerLevels),
        ),
        Err(_) => (false, false, false, false, false, false, false, false, false, false, false),
    };

    let creator_domain = room
        .get_state_event(StateEventType::RoomCreate, "")
        .await
        .ok()
        .flatten()
        .and_then(|event| {
            let val = match &event {
                RawAnySyncOrStrippedState::Sync(raw) => raw.deserialize_as_unchecked::<serde_json::Value>().ok()?,
                RawAnySyncOrStrippedState::Stripped(raw) => raw.deserialize_as_unchecked::<serde_json::Value>().ok()?,
            };
            val.get("sender")
                .and_then(|v| v.as_str())
                .and_then(space_server_name)
                .map(str::to_owned)
        });
    let space_homeserver = canonical_alias
        .as_deref()
        .and_then(space_server_name)
        .or_else(|| space_server_name(space_id.as_str()))
        .map(str::to_owned)
        .or(creator_domain)
        .unwrap_or_else(|| own.server_name().to_string());

    Ok(SpaceDetailsDto {
        id: space_id.to_string(),
        name,
        topic,
        avatar_url,
        canonical_alias,
        homeserver_domain: own.server_name().to_string(),
        space_homeserver,
        member_count,
        join_rule,
        profile,
        rtc_config,
        can_edit_name,
        can_edit_topic,
        can_edit_avatar,
        can_edit_profile,
        can_edit_rtc_config,
        can_edit_access,
        can_edit_alias,
        can_manage_roles,
        can_kick,
        can_ban,
        can_change_power,
    })
}

/// Rich metadata for a Space or room invite link, used to render Discord-style
/// invite cards in the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceInvitePreview {
    /// Original link as pasted in the message.
    pub raw_link: String,
    /// Resolved Matrix room/space ID (`!id:server`), or empty if unresolved.
    pub room_id: String,
    /// Canonical alias if known (`#alias:server`).
    pub canonical_alias: Option<String>,
    /// Display name of the space or room.
    pub name: String,
    /// Optional description / topic.
    pub topic: Option<String>,
    /// Optional `mxc://` avatar URL.
    pub avatar_url: Option<String>,
    /// Joined member count (0 if unknown / hidden).
    pub member_count: u64,
    /// True when the target is a Matrix Space (`m.space`).
    pub is_space: bool,
    /// Creation timestamp in milliseconds since Unix epoch (from `m.room.create`).
    pub created_at: Option<u64>,
    /// Custom horo space profile (`im.horo.space_profile`): banner, tag, traits.
    pub profile: SpaceProfileDto,
    /// `public` | `knock` | `invite` | `restricted` | `unknown`.
    pub join_rule: String,
    /// Servers to try when joining.
    pub via: Vec<String>,
    /// Local user's current membership in this room/space, if any.
    pub membership: RoomMembership,
}

async fn room_created_at(room: &matrix_sdk::Room) -> Option<u64> {
    let event = room.get_state_event(StateEventType::RoomCreate, "").await.ok()??;
    let val = match &event {
        RawAnySyncOrStrippedState::Sync(raw) => raw.deserialize_as_unchecked::<serde_json::Value>().ok()?,
        RawAnySyncOrStrippedState::Stripped(raw) => raw.deserialize_as_unchecked::<serde_json::Value>().ok()?,
    };
    val.get("origin_server_ts").and_then(|v| v.as_u64())
}

fn membership_from_room_state(state: matrix_sdk::RoomState) -> RoomMembership {
    match state {
        matrix_sdk::RoomState::Joined => RoomMembership::Joined,
        matrix_sdk::RoomState::Invited => RoomMembership::Invited,
        matrix_sdk::RoomState::Knocked => RoomMembership::Knocked,
        matrix_sdk::RoomState::Banned => RoomMembership::Banned,
        matrix_sdk::RoomState::Left => RoomMembership::Left,
    }
}

fn join_rule_label(rule: Option<&JoinRule>) -> String {
    match rule {
        Some(JoinRule::Public) => "public",
        Some(JoinRule::Knock) | Some(JoinRule::KnockRestricted(_)) => "knock",
        Some(JoinRule::Restricted(_)) => "restricted",
        Some(JoinRule::Invite) => "invite",
        _ => "unknown",
    }
    .to_owned()
}

/// Fetch rich preview data for a Matrix space or room invite link (`horo://`,
/// `matrix:`, `https://matrix.to/#/…`, or custom homeserver invite link).
pub async fn preview_invite(core: &MatrixCore, raw_link: &str) -> Result<SpaceInvitePreview> {
    use matrix_sdk::ruma::{
        OwnedRoomId, RoomOrAliasId, UInt,
        api::client::space::get_hierarchy,
        room::RoomType,
    };

    let (target, via) = rooms::parse_join_target(raw_link)
        .ok_or_else(|| Error::Other("not a valid room or space invite link".into()))?;
    let target_id = RoomOrAliasId::parse(target.as_str())?;
    let via_servers = directory::parse_via(&via);

    // 1. Check if we already have this room/space locally (instant for joined/invited spaces).
    let local_room = if let Ok(rid) = OwnedRoomId::try_from(target.as_str()) {
        core.client.get_room(&rid)
    } else if let Ok(alias) = OwnedRoomAliasId::try_from(target.as_str()) {
        core.client.rooms().into_iter().find(|r| {
            r.canonical_alias().as_ref() == Some(&alias)
                || r.alt_aliases().iter().any(|a| a == &alias)
        })
    } else {
        None
    };

    if let Some(room) = local_room
        && matches!(room.state(), matrix_sdk::RoomState::Joined | matrix_sdk::RoomState::Invited)
    {
        let room_id = room.room_id().to_owned();
        let name = room
            .display_name()
            .await
            .map(|d| d.to_string())
            .unwrap_or_else(|_| target.clone());
        let topic = room.topic().filter(|t| !t.trim().is_empty());
        let avatar_url = room.avatar_url().map(|u| u.to_string());
        let canonical_alias = room
            .canonical_alias()
            .map(|a| a.to_string())
            .or_else(|| target.starts_with('#').then(|| target.clone()));
        let member_count = room.joined_members_count();
        let is_space = room.is_space();
        let join_rule = join_rule_label(room.join_rule().as_ref());
        let membership = membership_from_room_state(room.state());
        let (profile, created_at) = tokio::join!(
            async {
                if is_space {
                    get_profile(core, &room_id).await.unwrap_or_default()
                } else {
                    SpaceProfileDto::default()
                }
            },
            room_created_at(&room),
        );

        return Ok(SpaceInvitePreview {
            raw_link: raw_link.to_owned(),
            room_id: room_id.to_string(),
            canonical_alias,
            name,
            topic,
            avatar_url,
            member_count,
            is_space,
            created_at,
            profile,
            join_rule,
            via,
            membership,
        });
    }

    // 2. Ask the homeserver for a remote room/space preview (MSC3266 / summary / hierarchy).
    if let Ok(preview) = core.client.get_room_preview(&target_id, via_servers.clone()).await {
        let room_id = preview.room_id;
        let is_space = preview.room_type == Some(RoomType::Space);
        let canonical_alias = preview
            .canonical_alias
            .map(|a| a.to_string())
            .or_else(|| target.starts_with('#').then(|| target.clone()));
        let name = preview
            .name
            .filter(|n| !n.trim().is_empty())
            .or_else(|| canonical_alias.clone())
            .unwrap_or_else(|| room_id.to_string());
        let topic = preview.topic.filter(|t| !t.trim().is_empty());
        let avatar_url = preview.avatar_url.map(|u| u.to_string());
        let member_count = preview.num_joined_members;
        let membership = preview
            .state
            .map(membership_from_room_state)
            .unwrap_or(RoomMembership::Left);
        let join_rule = preview
            .join_rule
            .map(|r| format!("{r:?}").to_lowercase())
            .unwrap_or_else(|| "unknown".into());
        let profile = if is_space {
            get_profile(core, &room_id).await.unwrap_or_default()
        } else {
            SpaceProfileDto::default()
        };

        return Ok(SpaceInvitePreview {
            raw_link: raw_link.to_owned(),
            room_id: room_id.to_string(),
            canonical_alias,
            name,
            topic,
            avatar_url,
            member_count,
            is_space,
            created_at: None,
            profile,
            join_rule,
            via,
            membership,
        });
    }

    // 3. Fallback: resolve alias (if needed) and query space hierarchy for root summary.
    let mut resolved_via = via.clone();
    let resolved_id: Option<OwnedRoomId> = if let Ok(rid) = OwnedRoomId::try_from(target.as_str()) {
        Some(rid)
    } else if let Ok(alias) = OwnedRoomAliasId::try_from(target.as_str()) {
        match core.client.resolve_room_alias(&alias).await {
            Ok(resp) => {
                for s in resp.servers {
                    let s = s.to_string();
                    if !resolved_via.iter().any(|v| v == &s) {
                        resolved_via.push(s);
                    }
                }
                Some(resp.room_id)
            }
            Err(_) => None,
        }
    } else {
        None
    };

    if let Some(ref rid) = resolved_id {
        let mut req = get_hierarchy::v1::Request::new(rid.clone());
        req.max_depth = Some(UInt::from(0u32));
        req.limit = Some(UInt::from(1u32));
        if let Ok(resp) = core.client.send(req).await
            && let Some(root) = resp.rooms.into_iter().next()
        {
            let s = root.summary;
            let is_space = s.room_type == Some(RoomType::Space);
            let canonical_alias = s
                .canonical_alias
                .map(|a| a.to_string())
                .or_else(|| target.starts_with('#').then(|| target.clone()));
            let name = s
                .name
                .filter(|n| !n.trim().is_empty())
                .or_else(|| canonical_alias.clone())
                .unwrap_or_else(|| rid.to_string());
            let topic = s.topic.filter(|t| !t.trim().is_empty());
            let avatar_url = s.avatar_url.map(|u| u.to_string());
            let member_count = u64::from(s.num_joined_members);
            let join_rule = s.join_rule.as_str().to_owned();
            let profile = if is_space {
                get_profile(core, rid).await.unwrap_or_default()
            } else {
                SpaceProfileDto::default()
            };
            return Ok(SpaceInvitePreview {
                raw_link: raw_link.to_owned(),
                room_id: rid.to_string(),
                canonical_alias,
                name,
                topic,
                avatar_url,
                member_count,
                is_space,
                created_at: None,
                profile,
                join_rule,
                via: resolved_via,
                membership: RoomMembership::Left,
            });
        }
    }

    // 4. Last-resort fallback for private / non-peekable horo:// or matrix: invite links
    // so the message still renders a clean invite card with a join button.
    let lower = raw_link.to_ascii_lowercase();
    if lower.starts_with("horo://") || lower.starts_with("matrix:") || resolved_id.is_some() {
        let canonical_alias = target.starts_with('#').then(|| target.clone());
        return Ok(SpaceInvitePreview {
            raw_link: raw_link.to_owned(),
            room_id: resolved_id.map(|r| r.to_string()).unwrap_or_default(),
            canonical_alias,
            name: target,
            topic: None,
            avatar_url: None,
            member_count: 0,
            is_space: true,
            created_at: None,
            profile: SpaceProfileDto::default(),
            join_rule: "invite".into(),
            via: resolved_via,
            membership: RoomMembership::Left,
        });
    }

    Err(Error::Other("couldn't fetch space preview".into()))
}

/// Upload a custom Space banner image to Matrix media and return its `mxc://` URI.
pub async fn upload_banner(core: &MatrixCore, bytes: Vec<u8>, mime_str: &str) -> Result<String> {
    let mime: mime::Mime = mime_str.parse().map_err(|_| Error::Other("unsupported image format".into()))?;
    let res = core.client.media().upload(&mime, strip_location(bytes)?, None).await?;
    Ok(res.content_uri.to_string())
}

/// Upload a new Space icon (`m.room.avatar`).
pub async fn upload_avatar(core: &MatrixCore, space_id: &RoomId, bytes: Vec<u8>, mime_str: &str) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    let mime: mime::Mime = mime_str.parse().map_err(|_| Error::Other("unsupported image format".into()))?;
    room.upload_avatar(&mime, strip_location(bytes)?, None).await?;
    Ok(())
}

/// Remove the Space's icon (`m.room.avatar`).
pub async fn remove_avatar(core: &MatrixCore, space_id: &RoomId) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    room.remove_avatar().await?;
    Ok(())
}

/// Set (or create) the Space's canonical alias `#<localpart>:<homeserver>`.
pub async fn set_canonical_alias(core: &MatrixCore, space_id: &RoomId, localpart: &str) -> Result<String> {
    let room = core.room(&space_id.to_owned())?;
    let own = core.own_user_id()?;
    let clean = localpart.trim().trim_start_matches('#');
    if clean.is_empty() {
        let mut content = RoomCanonicalAliasEventContent::new();
        content.alt_aliases = room.alt_aliases();
        room.send_state_event(content).await?;
        return Ok(String::new());
    }
    let full = if clean.contains(':') {
        format!("#{clean}")
    } else {
        format!("#{clean}:{}", own.server_name())
    };
    let alias = OwnedRoomAliasId::try_from(full.as_str())
        .map_err(|e| Error::Other(format!("invalid room alias '{full}': {e}")))?;

    // Register the alias on the homeserver unless it already resolves to this space.
    if let Err(err) = core.client.create_room_alias(&alias, space_id).await {
        let already_ours = core
            .client
            .resolve_room_alias(&alias)
            .await
            .is_ok_and(|res| res.room_id == space_id);
        if !already_ours {
            return Err(Error::Other(err.to_string()));
        }
    }

    let mut content = RoomCanonicalAliasEventContent::new();
    content.alias = Some(alias.clone());
    content.alt_aliases = room.alt_aliases();
    room.send_state_event(content).await?;
    Ok(alias.to_string())
}

/// Set the Space's `m.room.join_rules` ("invite", "knock", or "public").
pub async fn set_join_rule(core: &MatrixCore, space_id: &RoomId, rule: &str) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    let join_rule = match rule {
        "public" => JoinRule::Public,
        "knock" => JoinRule::Knock,
        _ => JoinRule::Invite,
    };
    room.send_state_event(RoomJoinRulesEventContent::new(join_rule)).await?;
    Ok(())
}

/// List banned users in a Space.
pub async fn banned_members(core: &MatrixCore, space_id: &RoomId) -> Result<Vec<RoomMemberDto>> {
    let room = core.room(&space_id.to_owned())?;
    let members = room.members(RoomMemberships::BAN).await?;
    Ok(members
        .into_iter()
        .map(|m| RoomMemberDto {
            user_id: m.user_id().to_string(),
            display_name: m.display_name().map(str::to_owned),
            avatar_url: m.avatar_url().map(|u| u.to_string()),
            power_level: match m.power_level() {
                UserPowerLevel::Infinite => i64::MAX,
                UserPowerLevel::Int(v) => v.into(),
                _ => 0,
            },
            membership: "ban".to_owned(),
            is_ignored: m.is_ignored(),
            verification: Verification::Unverified,
        })
        .collect())
}

pub async fn kick_member(core: &MatrixCore, space_id: &RoomId, user_id: &str) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    let uid = UserId::parse(user_id)?;
    room.kick_user(&uid, None).await?;
    Ok(())
}

pub async fn ban_member(core: &MatrixCore, space_id: &RoomId, user_id: &str) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    let uid = UserId::parse(user_id)?;
    room.ban_user(&uid, None).await?;
    Ok(())
}

pub async fn unban_member(core: &MatrixCore, space_id: &RoomId, user_id: &str) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    let uid = UserId::parse(user_id)?;
    room.unban_user(&uid, None).await?;
    Ok(())
}

pub async fn set_member_power(core: &MatrixCore, space_id: &RoomId, user_id: &str, level: i64) -> Result<()> {
    let room = core.room(&space_id.to_owned())?;
    let uid = UserId::parse(user_id)?;
    let int = Int::new(level).ok_or_else(|| Error::Other("power level out of range".into()))?;
    room.update_power_levels(vec![(&uid, int)]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_profile_round_trips() {
        let profile = SpaceProfileDto {
            banner: Some("pink".into()),
            banner_url: Some("mxc://example.org/banner123".into()),
            tag: Some("UWU".into()),
            traits: vec![SpaceTrait { emoji: "🎮".into(), label: "gaming".into() }],
            link_base: Some("https://m.uwu.lt/#/".into()),
        };
        let json = serde_json::to_value(&profile).unwrap();
        let back: SpaceProfileDto = serde_json::from_value(json).unwrap();
        assert_eq!(back, profile);
    }

    #[test]
    fn builds_space_invite_url_with_default_or_custom_domain() {
        assert_eq!(space_invite_url(None, "#uwu:m.uwu.lt", None), "https://m.uwu.lt/#/#uwu:m.uwu.lt");
        assert_eq!(space_invite_url(Some(""), "!abc:m.uwu.lt", None), "https://m.uwu.lt/#/!abc:m.uwu.lt");
        assert_eq!(
            space_invite_url(None, "!tHiLP8bmfunepCDWy17dZ13wLUCLONkyQB6zvHBwsY4", Some("m.uwu.lt")),
            "https://m.uwu.lt/#/!tHiLP8bmfunepCDWy17dZ13wLUCLONkyQB6zvHBwsY4"
        );
        assert_eq!(
            space_invite_url(None, "!tHiLP8bmfunepCDWy17dZ13wLUCLONkyQB6zvHBwsY4", None),
            "https://matrix.to/#/!tHiLP8bmfunepCDWy17dZ13wLUCLONkyQB6zvHBwsY4"
        );
        assert_eq!(space_invite_url(Some("https://matrix.to/#/"), "#uwu:m.uwu.lt", Some("m.uwu.lt")), "https://matrix.to/#/#uwu:m.uwu.lt");
        assert_eq!(space_invite_url(Some("https://uwu.lt/join"), "#uwu:m.uwu.lt", None), "https://uwu.lt/join/#uwu:m.uwu.lt");
    }

    #[test]
    fn rtc_config_round_trips_and_merges_layers() {
        let base = RtcConfigDto {
            audio_bitrate_kbps: Some(32),
            screen_audio_bitrate_kbps: Some(64),
            camera_bitrate_kbps: Some(1200),
            camera_max_fps: Some(30),
            screen_bitrate_kbps: Some(2500),
            screen_max_resolution: Some("1080p".into()),
            screen_max_fps: Some(30),
            livekit_service_url: Some("https://lk.example.org".into()),
        };
        let json = serde_json::to_value(&base).unwrap();
        let back: RtcConfigDto = serde_json::from_value(json).unwrap();
        assert_eq!(back, base);

        let override_cfg = RtcConfigDto {
            audio_bitrate_kbps: Some(96),
            screen_max_fps: Some(60),
            ..Default::default()
        };
        let merged = base.merge(&override_cfg);
        assert_eq!(merged.audio_bitrate_kbps, Some(96));
        assert_eq!(merged.screen_max_fps, Some(60));
        assert_eq!(merged.camera_bitrate_kbps, Some(1200));
        assert_eq!(merged.livekit_service_url.as_deref(), Some("https://lk.example.org"));
    }
}
