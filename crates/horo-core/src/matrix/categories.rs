//! Discord-style channel categories, stored as one state event on a space
//! (`im.horo.categories`, state key `""`).
//!
//! Matrix has nothing like a category, and a subspace per category would be
//! a real room every member has to join. So a category is only layout: a
//! name and an ordered list of the space's rooms. Which rooms are in the
//! space is still `m.space.child`'s call; a room listed here that the space
//! no longer holds is skipped, and a child in no category sits on top,
//! uncategorised, in `loose`'s order and then the space's. Clients that
//! don't know the event see the flat list.

use matrix_sdk::{
    deserialized_responses::RawAnySyncOrStrippedState,
    ruma::{RoomId, events::StateEventType},
};
use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, Result},
    matrix::{MatrixCore, roles},
};

pub const EVENT_TYPE: &str = "im.horo.categories";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryDto {
    /// Stable across renames, so collapsing one survives its new name.
    pub id: String,
    pub name: String,
    /// Room ids, in the order the sidebar lists them.
    #[serde(default)]
    pub rooms: Vec<String>,
}

/// The event's content: the categories, and the order of the rooms in none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    #[serde(default)]
    pub categories: Vec<CategoryDto>,
    /// Uncategorised rooms someone has put in order. Ones missing from it
    /// follow, in the space's own order.
    #[serde(default)]
    pub loose: Vec<String>,
}

/// A space's layout, and whether this account may change it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceCategories {
    pub layout: Layout,
    pub can_edit: bool,
}

/// One change to a space's categories. Applied to a fresh read of the event
/// just before writing, so two people editing at once lose as little as
/// possible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    /// A new category at the bottom.
    Create { name: String },
    Rename { id: String, name: String },
    /// Its rooms go back on top, uncategorised.
    Delete { id: String },
    /// Up (`-1`) or down (`1`) one place.
    Shift { id: String, by: isize },
    /// Put a category just before another, or last (a drop).
    MoveCategory { id: String, before: Option<String> },
    /// Put a room at the end of a category, or in none. Out of any other.
    Assign { room: String, category: Option<String> },
    /// Put a room in a category (or none) with that list now in `order`, as
    /// the sidebar showed it after the drop. Rooms the list held that the
    /// sidebar didn't show keep their places after it.
    Place { room: String, category: Option<String>, order: Vec<String> },
}

impl Edit {
    pub fn apply(&self, layout: &mut Layout) {
        let Layout { categories, loose } = layout;
        match self {
            Edit::Create { name } => {
                let name = name.trim();
                if name.is_empty() {
                    return;
                }
                let base = roles::slug(name);
                let mut id = base.clone();
                let mut n = 2;
                while categories.iter().any(|c| c.id == id) {
                    id = format!("{base}-{n}");
                    n += 1;
                }
                categories.push(CategoryDto { id, name: name.to_owned(), rooms: Vec::new() });
            }
            Edit::Rename { id, name } => {
                let name = name.trim();
                if let Some(c) = categories.iter_mut().find(|c| c.id == *id)
                    && !name.is_empty()
                {
                    c.name = name.to_owned();
                }
            }
            Edit::Delete { id } => categories.retain(|c| c.id != *id),
            Edit::Shift { id, by } => {
                if let Some(from) = categories.iter().position(|c| c.id == *id) {
                    let to = from as isize + by;
                    if (0..categories.len() as isize).contains(&to) {
                        categories.swap(from, to as usize);
                    }
                }
            }
            Edit::MoveCategory { id, before } => {
                if before.as_deref() == Some(id.as_str()) {
                    return;
                }
                let Some(from) = categories.iter().position(|c| c.id == *id) else { return };
                let moved = categories.remove(from);
                let to = before.as_ref().and_then(|b| categories.iter().position(|c| c.id == *b)).unwrap_or(categories.len());
                categories.insert(to, moved);
            }
            Edit::Assign { room, category } => {
                // Only drop it from the others once the target is known to
                // exist: a category someone else just deleted shouldn't lose
                // the room its place.
                if let Some(target) = category
                    && !categories.iter().any(|c| c.id == *target)
                {
                    return;
                }
                for c in categories.iter_mut() {
                    c.rooms.retain(|r| r != room);
                }
                loose.retain(|r| r != room);
                if let Some(target) = category
                    && let Some(c) = categories.iter_mut().find(|c| c.id == *target)
                {
                    c.rooms.push(room.clone());
                }
            }
            Edit::Place { room, category, order } => {
                if let Some(target) = category
                    && !categories.iter().any(|c| c.id == *target)
                {
                    return;
                }
                for c in categories.iter_mut() {
                    c.rooms.retain(|r| r != room);
                }
                loose.retain(|r| r != room);
                let list = match category {
                    Some(target) => match categories.iter_mut().find(|c| c.id == *target) {
                        Some(c) => &mut c.rooms,
                        None => return,
                    },
                    None => loose,
                };
                let mut placed: Vec<String> = Vec::new();
                for id in order.iter().chain([room]).chain(list.iter()) {
                    if !placed.contains(id) {
                        placed.push(id.clone());
                    }
                }
                *list = placed;
            }
        }
    }
}

/// The category a room is filed under, if any.
pub fn category_of<'c>(categories: &'c [CategoryDto], room: &str) -> Option<&'c CategoryDto> {
    categories.iter().find(|c| c.rooms.iter().any(|r| r == room))
}

/// Read a space's categories.
///
/// Sliding Sync's `RoomListService` doesn't ask for custom state, so this
/// asks the homeserver and falls back to the local store when offline.
pub async fn get(core: &MatrixCore, space_id: &RoomId) -> Result<SpaceCategories> {
    let layout = read(core, space_id).await?;
    let can_edit = can_edit(core, space_id).await.unwrap_or(false);
    Ok(SpaceCategories { layout, can_edit })
}

async fn read(core: &MatrixCore, space_id: &RoomId) -> Result<Layout> {
    use matrix_sdk::ruma::api::{client::state::get_state_event_for_key, error::ErrorKind};

    let event_type = StateEventType::from(EVENT_TYPE);
    let req = get_state_event_for_key::v3::Request::new(space_id.to_owned(), event_type.clone(), String::new());
    match core.client.send(req).await {
        Ok(resp) => return Ok(resp.into_content().deserialize_as_unchecked::<Layout>().unwrap_or_default()),
        Err(err) if matches!(err.client_api_error_kind(), Some(ErrorKind::NotFound)) => return Ok(Layout::default()),
        Err(err) => tracing::debug!("couldn't fetch {EVENT_TYPE} for {space_id} from server, falling back to cache: {err}"),
    }

    let room = core.room(&space_id.to_owned())?;
    let Some(event) = room.get_state_event(event_type, "").await? else {
        return Ok(Layout::default());
    };
    let value = match &event {
        RawAnySyncOrStrippedState::Sync(raw) => raw.deserialize_as_unchecked::<serde_json::Value>(),
        RawAnySyncOrStrippedState::Stripped(raw) => raw.deserialize_as_unchecked::<serde_json::Value>(),
    };
    let Ok(value) = value else { return Ok(Layout::default()) };
    let content = value.get("content").cloned().unwrap_or_default();
    Ok(serde_json::from_value::<Layout>(content).unwrap_or_default())
}

/// Apply `edit` to the space's categories as the server has them now, write
/// them back, and return the result.
pub async fn edit(core: &MatrixCore, space_id: &RoomId, edit: Edit) -> Result<Layout> {
    // A failed read here must not become an empty list written over
    // everyone's categories.
    let mut layout = read(core, space_id).await?;
    edit.apply(&mut layout);
    let room = core.room(&space_id.to_owned())?;
    let body = serde_json::to_value(&layout).map_err(|e| Error::Other(e.to_string()))?;
    room.send_state_event_raw(EVENT_TYPE, "", body).await?;
    Ok(layout)
}

/// Whether this account may change `im.horo.categories` in the space.
pub async fn can_edit(core: &MatrixCore, space_id: &RoomId) -> Result<bool> {
    let room = core.room(&space_id.to_owned())?;
    let own = core.own_user_id()?;
    let Ok(pl) = room.power_levels().await else {
        return Ok(false);
    };
    Ok(pl.user_can_send_state(&own, StateEventType::from(EVENT_TYPE)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cat(id: &str, rooms: &[&str]) -> CategoryDto {
        CategoryDto { id: id.into(), name: id.into(), rooms: rooms.iter().map(|r| (*r).into()).collect() }
    }

    fn layout(categories: Vec<CategoryDto>, loose: &[&str]) -> Layout {
        Layout { categories, loose: loose.iter().map(|r| (*r).into()).collect() }
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|r| (*r).into()).collect()
    }

    #[test]
    fn content_round_trips_and_tolerates_missing_fields() {
        let json = serde_json::json!({ "categories": [{ "id": "a", "name": "A" }] });
        let parsed: Layout = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, layout(vec![CategoryDto { id: "a".into(), name: "A".into(), rooms: vec![] }], &[]));
        let empty: Layout = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty, Layout::default());
    }

    #[test]
    fn creating_gives_each_category_its_own_id() {
        let mut l = Layout::default();
        Edit::Create { name: "Voice Channels".into() }.apply(&mut l);
        Edit::Create { name: "voice channels".into() }.apply(&mut l);
        Edit::Create { name: "   ".into() }.apply(&mut l);
        assert_eq!(l.categories.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["voice-channels", "voice-channels-2"]);
        assert_eq!(l.categories[0].name, "Voice Channels");
    }

    #[test]
    fn assigning_moves_a_room_out_of_its_old_place() {
        let mut l = layout(vec![cat("a", &["!1", "!2"]), cat("b", &["!3"])], &["!4"]);
        Edit::Assign { room: "!1".into(), category: Some("b".into()) }.apply(&mut l);
        assert_eq!(l, layout(vec![cat("a", &["!2"]), cat("b", &["!3", "!1"])], &["!4"]));
        Edit::Assign { room: "!4".into(), category: Some("a".into()) }.apply(&mut l);
        assert_eq!(l, layout(vec![cat("a", &["!2", "!4"]), cat("b", &["!3", "!1"])], &[]));
        Edit::Assign { room: "!3".into(), category: None }.apply(&mut l);
        assert_eq!(l.categories[1].rooms, ["!1"]);
    }

    #[test]
    fn moving_into_a_missing_category_leaves_the_room_where_it_was() {
        let mut l = layout(vec![cat("a", &["!1"])], &[]);
        Edit::Assign { room: "!1".into(), category: Some("gone".into()) }.apply(&mut l);
        Edit::Place { room: "!1".into(), category: Some("gone".into()), order: strings(&["!1"]) }.apply(&mut l);
        assert_eq!(l, layout(vec![cat("a", &["!1"])], &[]));
    }

    #[test]
    fn placing_takes_the_dropped_order_and_keeps_unseen_rooms_after_it() {
        let mut l = layout(vec![cat("a", &["!1", "!hidden", "!2"]), cat("b", &["!3"])], &[]);
        // !3 dropped between !1 and !2; the sidebar didn't show !hidden.
        Edit::Place { room: "!3".into(), category: Some("a".into()), order: strings(&["!1", "!3", "!2"]) }.apply(&mut l);
        assert_eq!(l, layout(vec![cat("a", &["!1", "!3", "!2", "!hidden"]), cat("b", &[])], &[]));
        // Out to the uncategorised rooms, on top.
        Edit::Place { room: "!2".into(), category: None, order: strings(&["!2", "!x", "!y"]) }.apply(&mut l);
        assert_eq!(l.loose, ["!2", "!x", "!y"]);
        assert_eq!(l.categories[0].rooms, ["!1", "!3", "!hidden"]);
    }

    #[test]
    fn shifting_and_moving_categories() {
        let mut l = layout(vec![cat("a", &[]), cat("b", &[]), cat("c", &[])], &[]);
        let order = |l: &Layout| l.categories.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        Edit::Shift { id: "a".into(), by: -1 }.apply(&mut l);
        assert_eq!(order(&l), ["a", "b", "c"]);
        Edit::Shift { id: "a".into(), by: 1 }.apply(&mut l);
        assert_eq!(order(&l), ["b", "a", "c"]);
        Edit::MoveCategory { id: "c".into(), before: Some("b".into()) }.apply(&mut l);
        assert_eq!(order(&l), ["c", "b", "a"]);
        Edit::MoveCategory { id: "c".into(), before: None }.apply(&mut l);
        assert_eq!(order(&l), ["b", "a", "c"]);
    }

    #[test]
    fn deleting_and_renaming() {
        let mut l = layout(vec![cat("a", &["!1"]), cat("b", &[])], &[]);
        Edit::Rename { id: "b".into(), name: " games ".into() }.apply(&mut l);
        assert_eq!(l.categories[1].name, "games");
        Edit::Delete { id: "a".into() }.apply(&mut l);
        assert_eq!(l.categories.len(), 1);
        assert!(category_of(&l.categories, "!1").is_none());
    }
}
