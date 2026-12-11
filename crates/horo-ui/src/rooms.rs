//! Which rooms the sidebar shows, and in what sections: the React store's
//! `filterRooms`, `isInSpace` and `groupRooms` (src/store/index.ts), ported
//! so both apps list the same rooms the same way. Pure, so it's tested here.

use horo_core::{
    dto::{RoomMembership, RoomSummary, SpaceSummary},
    matrix::{categories::Layout, directory::PublicRoom},
};

/// The list's quick filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Unread,
    Dms,
    Muted,
}

/// What narrows the list: the open space, the filter, the search box.
#[derive(Debug, Clone, Default)]
pub struct View<'a> {
    pub space: Option<&'a SpaceSummary>,
    /// All joined spaces; on Home (`space: None`) with no search/filter, rooms
    /// that already live inside a space stay inside their space, as in Discord.
    pub spaces: &'a [SpaceSummary],
    pub filter: Filter,
    pub search: &'a str,
    /// Leave muted rooms out; only applies inside a space, as in Discord.
    pub hide_muted: bool,
}

/// Whether a room belongs to a space. The space's children list is the
/// primary source; a room's own `m.space.parent` is the fallback, since most
/// rooms never set it.
pub fn is_in_space(room: &RoomSummary, space: &SpaceSummary) -> bool {
    space.children.contains(&room.id) || room.parent_spaces.contains(&space.id)
}

/// The joined rooms in a space (not its subspaces).
pub fn in_space<'r>(rooms: &'r [RoomSummary], spaces: &[SpaceSummary], space_id: &str) -> Vec<&'r RoomSummary> {
    let Some(space) = spaces.iter().find(|s| s.id == space_id) else { return Vec::new() };
    rooms.iter().filter(|r| !r.is_space && r.membership == RoomMembership::Joined && is_in_space(r, space)).collect()
}

/// What's new in some rooms, for one mark over all of them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Unread {
    /// Something is, if only a room marked unread by hand, or an invite.
    pub any: bool,
    /// The messages you'd be notified of, as the rooms' own rows count them.
    pub count: u64,
    /// One of them mentions you.
    pub mentioned: bool,
}

/// The [`Unread`] of `rooms`. A space has none of its own to go by: nobody
/// writes in a space, only in its rooms.
pub fn unread<'r>(rooms: impl IntoIterator<Item = &'r RoomSummary>) -> Unread {
    rooms.into_iter().fold(Unread::default(), |sum, room| Unread {
        any: sum.any || room.has_unread || room.membership == RoomMembership::Invited,
        count: sum.count + room.notification_count,
        mentioned: sum.mentioned || room.highlight_count > 0,
    })
}

/// The calls going on in your rooms, the fullest first: not the one you're in
/// (`mine`), nor in rooms you've muted.
pub fn calls<'r>(rooms: &'r [RoomSummary], mine: Option<&str>) -> Vec<&'r RoomSummary> {
    let mut calls: Vec<&RoomSummary> = rooms
        .iter()
        .filter(|r| !r.is_space && !r.is_muted && r.membership == RoomMembership::Joined)
        .filter(|r| r.has_active_call && !r.call_participants.is_empty() && mine != Some(r.id.as_str()))
        .collect();
    calls.sort_by(|a, b| b.call_participants.len().cmp(&a.call_participants.len()).then_with(|| a.name.cmp(&b.name)));
    calls
}

/// Who's in a call, in a few words: "bob", "bob and ana", "bob and 3 more".
pub fn who(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        [one, rest @ ..] => format!("{one} and {} more", rest.len()),
    }
}

/// The joined rooms in a space and in no other space you're in: the ones
/// it's safe to offer to leave with it. Leaving one space shouldn't empty
/// another.
pub fn only_in_space<'r>(rooms: &'r [RoomSummary], spaces: &[SpaceSummary], space_id: &str) -> Vec<&'r RoomSummary> {
    in_space(rooms, spaces, space_id).into_iter().filter(|room| !spaces.iter().any(|other| other.id != space_id && is_in_space(room, other))).collect()
}

/// "a, b, c and 4 more": enough to recognise, short enough to read.
pub fn list_names(names: &[&str], shown: usize) -> String {
    if names.len() <= shown {
        return names.join(", ");
    }
    format!("{} and {} more", names[..shown].join(", "), names.len() - shown)
}

/// The rooms to list, newest activity first. Spaces are never listed (they
/// are the rail) unless it's an invite to one outside any space.
pub fn filter<'r>(rooms: &'r [RoomSummary], view: &View) -> Vec<&'r RoomSummary> {
    let needle = view.search.trim().to_lowercase();
    let mut visible: Vec<&RoomSummary> = rooms
        .iter()
        .filter(|room| {
            if room.is_space && (room.membership != RoomMembership::Invited || view.space.is_some()) {
                return false;
            }
            if room.is_utility || matches!(room.membership, RoomMembership::Left | RoomMembership::Banned) {
                return false;
            }
            if let Some(space) = view.space {
                if !is_in_space(room, space) || (view.hide_muted && room.is_muted) {
                    return false;
                }
            } else if needle.is_empty()
                && view.filter == Filter::All
                && !room.is_direct
                && room.membership != RoomMembership::Invited
                && view.spaces.iter().any(|s| is_in_space(room, s))
            {
                return false;
            }
            let keep = match view.filter {
                Filter::All => true,
                Filter::Unread => room.has_unread,
                Filter::Dms => room.is_direct,
                Filter::Muted => room.is_muted,
            };
            if !keep {
                return false;
            }
            if !needle.is_empty() {
                let haystack = format!(
                    "{} {} {}",
                    room.name,
                    room.canonical_alias.as_deref().unwrap_or_default(),
                    room.topic.as_deref().unwrap_or_default()
                );
                if !haystack.to_lowercase().contains(&needle) {
                    return false;
                }
            }
            true
        })
        .collect();
    let when = |r: &RoomSummary| r.latest.as_ref().map_or(r.recency, |l| l.timestamp);
    visible.sort_by(|a, b| when(b).cmp(&when(a)).then_with(|| a.name.cmp(&b.name)));
    visible
}

/// The room list's stamp, as `formatStamp`: the time today, "yest", the
/// weekday this week, then the date ("21 oct").
pub fn stamp(timestamp_ms: u64, now: chrono::DateTime<chrono::Local>) -> String {
    use chrono::{Local, TimeZone};
    if timestamp_ms == 0 {
        return String::new();
    }
    let Some(then) = Local.timestamp_millis_opt(timestamp_ms as i64).single() else { return String::new() };
    let days = (now.date_naive() - then.date_naive()).num_days();
    match days {
        d if d <= 0 => then.format("%H:%M").to_string(),
        1 => "yest".into(),
        d if d < 7 => then.format("%a").to_string().to_lowercase(),
        _ => then.format("%-d %b").to_string().to_lowercase(),
    }
}

/// How long ago, as a phone's room list shows it (as Discord's): "now",
/// then minutes, hours, days, months and years ("5m", "2h", "18d", "3mo",
/// "2y"). Nothing for no time.
pub fn ago(timestamp_ms: u64, now_ms: u64) -> String {
    if timestamp_ms == 0 {
        return String::new();
    }
    let minutes = now_ms.saturating_sub(timestamp_ms) / 60_000;
    let (hours, days) = (minutes / 60, minutes / (60 * 24));
    match () {
        _ if minutes < 1 => "now".into(),
        _ if hours < 1 => format!("{minutes}m"),
        _ if days < 1 => format!("{hours}h"),
        _ if days < 30 => format!("{days}d"),
        _ if days < 365 => format!("{}mo", days / 30),
        _ => format!("{}y", days / 365),
    }
}

/// A section of the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Invites,
    DirectMessages,
    /// Text and voice rooms together: where each goes is the space's
    /// order and its categories, not its kind.
    Rooms,
}

impl Section {
    pub fn title(self, in_space: bool) -> &'static str {
        match (self, in_space) {
            (Section::Invites, _) => "invites",
            (Section::DirectMessages, _) => "direct messages",
            (Section::Rooms, true) => "rooms",
            (Section::Rooms, false) => "group chats",
        }
    }
}

/// Invites first (a question waiting on you), then people, then rooms,
/// text and voice alike. DMs keep `filter`'s newest-first order; rooms are
/// places and stay put: in the space's own order (`order`), then by name.
pub fn group<'r>(rooms: Vec<&'r RoomSummary>, order: &[String]) -> Vec<(Section, Vec<&'r RoomSummary>)> {
    let (invites, joined): (Vec<_>, Vec<_>) = rooms.into_iter().partition(|r| r.membership == RoomMembership::Invited);
    let (dms, mut channels): (Vec<_>, Vec<_>) = joined.into_iter().partition(|r| r.is_direct);
    let position = |r: &RoomSummary| order.iter().position(|id| *id == r.id).unwrap_or(usize::MAX);
    channels.sort_by(|a, b| position(a).cmp(&position(b)).then_with(|| a.name.cmp(&b.name)));

    [(Section::Invites, invites), (Section::DirectMessages, dms), (Section::Rooms, channels)]
        .into_iter()
        .filter(|(_, rooms)| !rooms.is_empty())
        .collect()
}

/// A phone's list outside any space, as Discord's: invites on top under
/// their heading (a question waiting on you), then everyone and every room
/// in one run with no heading, newest first.
#[cfg_attr(desktop, allow(dead_code))]
pub fn recent<'r, 'h>(sections: Vec<(Section, Vec<&'r RoomSummary>, Vec<&'h PublicRoom>)>) -> Vec<Group<'r, 'h>> {
    let mut out = Vec::new();
    let mut rest: Vec<&RoomSummary> = Vec::new();
    for (section, rooms, _) in sections {
        match section {
            Section::Invites => out.push(Group { title: Some(section.title(false).to_owned()), kind: GroupKind::Fixed, rooms, unjoined: Vec::new() }),
            _ => rest.extend(rooms),
        }
    }
    let when = |r: &RoomSummary| r.latest.as_ref().map_or(r.recency, |l| l.timestamp);
    rest.sort_by(|a, b| when(b).cmp(&when(a)).then_with(|| a.name.cmp(&b.name)));
    if !rest.is_empty() {
        out.push(Group { title: None, kind: GroupKind::Fixed, rooms: rest, unjoined: Vec::new() });
    }
    out
}

/// What a run of the sidebar is, which decides what can be dropped on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupKind {
    /// Invites, DMs, or a list outside any space: fixed.
    Fixed,
    /// A space's rooms in no category; their order is the layout's `loose`.
    Loose,
    Category(String),
}

/// One run of the sidebar under one heading.
#[derive(Debug)]
pub struct Group<'r, 'h> {
    /// `None` for a categorised space's loose rooms, which sit on top
    /// with no heading, as in Discord.
    pub title: Option<String>,
    pub kind: GroupKind,
    pub rooms: Vec<&'r RoomSummary>,
    pub unjoined: Vec<&'h PublicRoom>,
}

impl Group<'_, '_> {
    /// The category id, for a category.
    pub fn category(&self) -> Option<&str> {
        match &self.kind {
            GroupKind::Category(id) => Some(id),
            _ => None,
        }
    }

    /// Every room in it, as listed: joined, then the ones to join.
    pub fn ids(&self) -> Vec<String> {
        self.rooms.iter().map(|r| r.id.clone()).chain(self.unjoined.iter().map(|r| r.id.clone())).collect()
    }
}

/// Lay [`group`]'s sections out for a space (`in_space`) under its layout.
/// Invites and DMs keep their sections. The rooms in no category come
/// first, in `loose`'s order and then the space's, headed "rooms" only
/// while there are no categories; each category follows with its rooms in
/// its own order. Empty categories show only when `show_empty` (not while
/// searching or filtering), so a fresh one has somewhere to drop into.
/// Outside a space the sections stay as they are.
pub fn arrange<'r, 'h>(
    sections: Vec<(Section, Vec<&'r RoomSummary>, Vec<&'h PublicRoom>)>,
    layout: &Layout,
    in_space: bool,
    show_empty: bool,
) -> Vec<Group<'r, 'h>> {
    if !in_space {
        return sections
            .into_iter()
            .map(|(section, rooms, unjoined)| Group { title: Some(section.title(false).to_owned()), kind: GroupKind::Fixed, rooms, unjoined })
            .collect();
    }
    let categories = &layout.categories;
    let mut out = Vec::new();
    let (mut rooms, mut unjoined) = (Vec::new(), Vec::new());
    for (section, r, u) in sections {
        match section {
            Section::Invites | Section::DirectMessages => {
                out.push(Group { title: Some(section.title(true).to_owned()), kind: GroupKind::Fixed, rooms: r, unjoined: u })
            }
            Section::Rooms => {
                rooms.extend(r);
                unjoined.extend(u);
            }
        }
    }
    // A room filed twice (two people editing at once) shows under the
    // first category only.
    let home = |id: &str| categories.iter().find(|c| c.rooms.iter().any(|r| r == id)).map(|c| c.id.as_str());
    let in_order = |list: &[String], id: &str| list.iter().position(|r| r == id).unwrap_or(usize::MAX);

    let mut loose: Vec<&RoomSummary> = rooms.iter().copied().filter(|r| home(&r.id).is_none()).collect();
    loose.sort_by_key(|r| in_order(&layout.loose, &r.id));
    let mut loose_unjoined: Vec<&PublicRoom> = unjoined.iter().copied().filter(|r| home(&r.id).is_none()).collect();
    loose_unjoined.sort_by_key(|r| in_order(&layout.loose, &r.id));
    if !loose.is_empty() || !loose_unjoined.is_empty() {
        let title = categories.is_empty().then(|| Section::Rooms.title(true).to_owned());
        out.push(Group { title, kind: GroupKind::Loose, rooms: loose, unjoined: loose_unjoined });
    }
    for category in categories {
        let mut mine: Vec<&RoomSummary> = rooms.iter().copied().filter(|r| home(&r.id) == Some(category.id.as_str())).collect();
        mine.sort_by_key(|r| in_order(&category.rooms, &r.id));
        let mut theirs: Vec<&PublicRoom> = unjoined.iter().copied().filter(|r| home(&r.id) == Some(category.id.as_str())).collect();
        theirs.sort_by_key(|r| in_order(&category.rooms, &r.id));
        if mine.is_empty() && theirs.is_empty() && !show_empty {
            continue;
        }
        out.push(Group { title: Some(category.name.clone()), kind: GroupKind::Category(category.id.clone()), rooms: mine, unjoined: theirs });
    }
    out
}

/// Public or restricted rooms in `space` from its hierarchy that we haven't
/// joined yet, text and voice together, in the space's own order.
/// Only shown when `filter == Filter::All`: filters like "unread" or "muted"
/// don't apply to rooms we aren't in.
pub fn unjoined_in_space<'a>(
    space: &SpaceSummary,
    hierarchy: &'a [PublicRoom],
    rooms: &[RoomSummary],
    filter: Filter,
    search: &str,
) -> Vec<&'a PublicRoom> {
    if filter != Filter::All {
        return Vec::new();
    }
    let needle = search.trim().to_lowercase();
    let mut visible: Vec<&PublicRoom> = hierarchy
        .iter()
        .filter(|r| {
            !r.is_space
                && (r.join_rule == "public" || r.join_rule == "restricted")
                && space.children.contains(&r.id)
                && r.members > 0
                && !rooms.iter().any(|x| x.id == r.id && matches!(x.membership, RoomMembership::Joined | RoomMembership::Invited))
                && (needle.is_empty() || r.name.as_deref().unwrap_or_default().to_lowercase().contains(&needle))
        })
        .collect();
    let position = |r: &PublicRoom| space.children.iter().position(|id| *id == r.id).unwrap_or(usize::MAX);
    visible.sort_by(|a, b| {
        position(a)
            .cmp(&position(b))
            .then_with(|| a.name.as_deref().unwrap_or_default().to_lowercase().cmp(&b.name.as_deref().unwrap_or_default().to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    visible
}

#[cfg(test)]
mod tests {
    use super::*;
    use horo_core::dto::LatestEvent;

    #[test]
    fn ago_counts_down_to_the_biggest_unit() {
        let now = 1_000_000_000_000;
        let minute = 60_000;
        assert_eq!(ago(0, now), "");
        assert_eq!(ago(now - 30_000, now), "now");
        assert_eq!(ago(now - 5 * minute, now), "5m");
        assert_eq!(ago(now - 2 * 60 * minute, now), "2h");
        assert_eq!(ago(now - 18 * 24 * 60 * minute, now), "18d");
        assert_eq!(ago(now - 95 * 24 * 60 * minute, now), "3mo");
        assert_eq!(ago(now - 800 * 24 * 60 * minute, now), "2y");
        // A clock a little behind the server's isn't the future.
        assert_eq!(ago(now + minute, now), "now");
    }

    #[test]
    fn recent_puts_invites_on_top_then_everything_newest_first() {
        let latest = |at: u64| Some(LatestEvent { sender: "@a:x".into(), sender_name: None, body: "hi".into(), timestamp: at });
        let invite = RoomSummary { membership: RoomMembership::Invited, ..room("!i", "invite") };
        let dm = RoomSummary { is_direct: true, latest: latest(10), ..room("!d", "dm") };
        let group = RoomSummary { latest: latest(20), ..room("!g", "group") };
        let quiet = RoomSummary { recency: 5, ..room("!q", "quiet") };
        let sections = super::group(vec![&invite, &dm, &group, &quiet], &[]).into_iter().map(|(s, r)| (s, r, Vec::new())).collect();
        let groups = recent(sections);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].title.as_deref(), Some("invites"));
        assert_eq!(groups[1].title, None);
        assert_eq!(groups[1].ids(), ["!g", "!d", "!q"]);
    }

    fn room(id: &str, name: &str) -> RoomSummary {
        RoomSummary {
            id: id.into(),
            name: name.into(),
            topic: None,
            canonical_alias: None,
            avatar_url: None,
            is_direct: false,
            dm_user_id: None,
            is_encrypted: false,
            is_space: false,
            is_utility: false,
            is_muted: false,
            notify_mode: None,
            membership: RoomMembership::Joined,
            notification_count: 0,
            highlight_count: 0,
            has_unread: false,
            is_marked_unread: false,
            member_count: 2,
            latest: None,
            recency: 0,
            parent_spaces: Vec::new(),
            has_active_call: false,
            call_participants: Vec::new(),
            call_media: std::collections::HashMap::new(),
            is_video_room: false,
        }
    }

    fn space(id: &str, children: &[&str]) -> SpaceSummary {
        SpaceSummary {
            id: id.into(),
            name: id.into(),
            avatar_url: None,
            children: children.iter().map(|c| c.to_string()).collect(),
            notification_count: 0,
            highlight_count: 0,
        }
    }

    #[test]
    fn calls_are_the_ones_you_could_join() {
        let call = |id: &str, people: &[&str]| RoomSummary { has_active_call: true, call_participants: people.iter().map(|p| p.to_string()).collect(), ..room(id, id) };
        let muted = RoomSummary { is_muted: true, ..call("!muted", &["@a:x"]) };
        let rooms = [room("!quiet", "quiet"), call("!small", &["@a:x"]), muted, call("!mine", &["@me:x"]), call("!big", &["@a:x", "@b:x"]), call("!over", &[])];
        assert_eq!(ids(&calls(&rooms, Some("!mine"))), ["!big", "!small"]);
        assert_eq!(ids(&calls(&rooms, None)), ["!big", "!mine", "!small"]);
    }

    #[test]
    fn who_names_two_or_counts_the_rest() {
        let names = |n: usize| ["bob", "ana", "cy", "di"][..n].iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(who(&names(1)), "bob");
        assert_eq!(who(&names(2)), "bob and ana");
        assert_eq!(who(&names(4)), "bob and 3 more");
    }

    #[test]
    fn a_space_is_as_unread_as_its_rooms() {
        let mut rooms = vec![room("!quiet", "quiet"), room("!busy", "busy"), room("!pinged", "pinged"), room("!elsewhere", "elsewhere")];
        let spaces = [space("!s", &["!quiet", "!busy", "!pinged"])];
        let of = |rooms: &[RoomSummary]| unread(in_space(rooms, &spaces, "!s"));
        assert_eq!(of(&rooms), Unread::default());

        (rooms[3].has_unread, rooms[3].notification_count) = (true, 9);
        assert_eq!(of(&rooms), Unread::default(), "another space's rooms are no matter");

        rooms[0].has_unread = true;
        assert_eq!(of(&rooms), Unread { any: true, count: 0, mentioned: false }, "marked unread by hand");

        (rooms[1].has_unread, rooms[1].notification_count) = (true, 3);
        (rooms[2].has_unread, rooms[2].notification_count, rooms[2].highlight_count) = (true, 2, 1);
        assert_eq!(of(&rooms), Unread { any: true, count: 5, mentioned: true });
    }

    fn ids(rooms: &[&RoomSummary]) -> Vec<String> {
        rooms.iter().map(|r| r.id.clone()).collect()
    }

    #[test]
    fn stamps_read_like_the_webview_builds() {
        use chrono::{Local, TimeZone};
        let now = Local.with_ymd_and_hms(2026, 11, 22, 15, 0, 0).unwrap();
        let at = |y, m, d, h, min| Local.with_ymd_and_hms(y, m, d, h, min, 0).unwrap().timestamp_millis() as u64;
        assert_eq!(stamp(at(2026, 11, 22, 9, 5), now), "09:05");
        assert_eq!(stamp(at(2026, 11, 21, 23, 0), now), "yest");
        assert_eq!(stamp(at(2026, 11, 19, 12, 0), now), "thu");
        assert_eq!(stamp(at(2026, 10, 21, 12, 0), now), "21 oct");
        assert_eq!(stamp(0, now), "");
    }

    #[test]
    fn spaces_utility_rooms_and_left_rooms_are_not_listed() {
        let mut s = room("!s", "a space");
        s.is_space = true;
        let mut pack = room("!p", "stickers");
        pack.is_utility = true;
        let mut left = room("!l", "gone");
        left.membership = RoomMembership::Left;
        let mut invited_space = room("!is", "come in");
        invited_space.is_space = true;
        invited_space.membership = RoomMembership::Invited;
        let rooms = vec![s, pack, left, room("!r", "general"), invited_space];
        let shown = filter(&rooms, &View::default());
        assert_eq!(ids(&shown), ["!is", "!r"].map(String::from));
    }

    #[test]
    fn a_space_shows_its_children_and_rooms_that_name_it_as_parent() {
        let mut parented = room("!b", "b");
        parented.parent_spaces = vec!["!s".into()];
        let rooms = vec![room("!a", "a"), parented, room("!c", "c")];
        let s = space("!s", &["!a"]);
        let shown = filter(&rooms, &View { space: Some(&s), ..Default::default() });
        assert_eq!(ids(&shown), ["!a", "!b"].map(String::from));
    }

    #[test]
    fn newest_first_and_search_matches_name_alias_and_topic() {
        let mut old = room("!old", "old news");
        old.recency = 1;
        let mut new = room("!new", "fresh");
        new.latest = Some(LatestEvent { sender: "@a:x".into(), sender_name: None, body: "hi".into(), timestamp: 5 });
        new.topic = Some("Rust and gpui".into());
        let rooms = vec![old, new];
        assert_eq!(ids(&filter(&rooms, &View::default())), ["!new", "!old"].map(String::from));
        assert_eq!(ids(&filter(&rooms, &View { search: "GPUI", ..Default::default() })), ["!new"].map(String::from));
    }

    #[test]
    fn sections_put_invites_first_and_keep_rooms_in_the_spaces_order() {
        let mut invite = room("!i", "invite");
        invite.membership = RoomMembership::Invited;
        let mut dm = room("!d", "bob");
        dm.is_direct = true;
        let mut voice = room("!v", "lounge");
        voice.is_video_room = true;
        let rooms = [room("!z", "zeta"), room("!a", "alpha"), invite, dm, voice];
        let refs: Vec<&RoomSummary> = rooms.iter().collect();
        let groups = group(refs, &["!z".to_string()]);
        let shape: Vec<(Section, Vec<String>)> = groups.iter().map(|(s, r)| (*s, ids(r))).collect();
        assert_eq!(
            shape,
            vec![
                (Section::Invites, vec!["!i".into()]),
                (Section::DirectMessages, vec!["!d".into()]),
                (Section::Rooms, vec!["!z".into(), "!a".into(), "!v".into()]),
            ]
        );
    }

    #[test]
    fn a_spaces_own_rooms_leave_out_ones_another_space_holds() {
        let rooms = vec![room("!a", "a"), room("!b", "b"), room("!c", "c")];
        let spaces = vec![space("!s", &["!a", "!b"]), space("!t", &["!b"])];
        assert_eq!(ids(&in_space(&rooms, &spaces, "!s")), ["!a", "!b"]);
        assert_eq!(ids(&only_in_space(&rooms, &spaces, "!s")), ["!a"]);
        assert!(in_space(&rooms, &spaces, "!nope").is_empty());
        assert_eq!(list_names(&["a", "b"], 3), "a, b");
        assert_eq!(list_names(&["a", "b", "c", "d", "e"], 3), "a, b, c and 2 more");
    }

    #[test]
    fn unjoined_space_rooms_keep_joinable_non_members_in_space_order() {
        let pub_room = |id: &str, name: &str, voice: bool, rule: &str, members: u64| PublicRoom {
            id: id.into(),
            name: Some(name.into()),
            topic: None,
            alias: None,
            avatar_url: None,
            members,
            is_space: false,
            is_voice: voice,
            join_rule: rule.into(),
            via: Vec::new(),
        };
        let s = space("!s", &["!joined", "!b", "!a", "!v", "!priv", "!empty"]);
        let hierarchy = vec![
            pub_room("!joined", "already in", false, "public", 3),
            pub_room("!a", "alpha", false, "restricted", 2),
            pub_room("!b", "beta", false, "public", 5),
            pub_room("!v", "lounge", true, "public", 1),
            pub_room("!priv", "secret", false, "invite", 4),
            pub_room("!empty", "deleted", false, "public", 0),
            pub_room("!stale", "removed from space", false, "public", 2),
        ];
        let joined = vec![room("!joined", "already in")];
        let all = unjoined_in_space(&s, &hierarchy, &joined, Filter::All, "");
        assert_eq!(all.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["!b", "!a", "!v"]);
        assert!(unjoined_in_space(&s, &hierarchy, &joined, Filter::Unread, "").is_empty());
        let filtered = unjoined_in_space(&s, &hierarchy, &joined, Filter::All, "alp");
        assert_eq!(filtered.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["!a"]);
    }

    fn cat(id: &str, rooms: &[&str]) -> horo_core::matrix::categories::CategoryDto {
        horo_core::matrix::categories::CategoryDto { id: id.into(), name: id.into(), rooms: rooms.iter().map(|r| (*r).into()).collect() }
    }

    #[test]
    fn without_categories_a_space_has_one_rooms_section_in_loose_order() {
        let (a, b, c) = (room("!a", "a"), room("!b", "b"), room("!c", "c"));
        let layout = Layout { categories: vec![], loose: vec!["!c".into()] };
        let groups = arrange(vec![(Section::Rooms, vec![&a, &b, &c], vec![])], &layout, true, true);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].title.as_deref(), Some("rooms"));
        assert_eq!(groups[0].kind, GroupKind::Loose);
        assert_eq!(groups[0].ids(), ["!c", "!a", "!b"]);
    }

    #[test]
    fn outside_a_space_the_sections_stay_fixed() {
        let a = room("!a", "a");
        let groups = arrange(vec![(Section::Rooms, vec![&a], vec![])], &Layout::default(), false, true);
        assert_eq!((groups[0].title.as_deref(), &groups[0].kind), (Some("group chats"), &GroupKind::Fixed));
    }

    #[test]
    fn categories_hold_their_rooms_in_their_order_and_loose_rooms_go_on_top() {
        let (a, b, c) = (room("!a", "a"), room("!b", "b"), room("!c", "c"));
        let mut v = room("!v", "v");
        v.is_video_room = true;
        let layout = Layout { categories: vec![cat("chat", &["!c", "!v", "!a"]), cat("empty", &["!gone"])], loose: vec![] };
        let groups = arrange(vec![(Section::Rooms, vec![&a, &b, &c, &v], vec![])], &layout, true, true);
        assert_eq!(groups.len(), 3);
        assert_eq!((groups[0].title.as_deref(), groups[0].ids()), (None, vec!["!b".to_owned()]));
        assert_eq!(groups[1].ids(), ["!c", "!v", "!a"]);
        assert_eq!(groups[2].category(), Some("empty"));
        assert!(groups[2].rooms.is_empty());

        let groups = arrange(vec![(Section::Rooms, vec![&a, &b, &c, &v], vec![])], &layout, true, false);
        assert_eq!(groups.len(), 2, "empty categories hide while searching");
    }

    #[test]
    fn a_room_filed_twice_shows_once() {
        let a = room("!a", "a");
        let layout = Layout { categories: vec![cat("x", &["!a"]), cat("y", &["!a"])], loose: vec![] };
        let groups = arrange(vec![(Section::Rooms, vec![&a], vec![])], &layout, true, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].category(), Some("x"));
    }

    #[test]
    fn home_hides_space_channels_until_searched() {
        let mut dm = room("!dm", "alice");
        dm.is_direct = true;
        let in_server = room("!chan", "general");
        let standalone = room("!group", "friends");
        let spaces = vec![space("!s", &["!chan"])];
        let rooms = vec![dm, in_server, standalone];

        let home = filter(&rooms, &View { spaces: &spaces, ..Default::default() });
        assert_eq!(ids(&home), ["!dm", "!group"].map(String::from));

        let searched = filter(&rooms, &View { spaces: &spaces, search: "gen", ..Default::default() });
        assert_eq!(ids(&searched), ["!chan"].map(String::from));
    }
}
