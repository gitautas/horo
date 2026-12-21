//! The windows' contents.

pub mod app;
pub mod avatar;
pub mod composer;
pub mod content;
pub mod create_room;
pub mod emoji_picker;
pub mod explore;
pub mod invite_pane;
pub mod invite_to_space;
pub mod leave_space;
pub mod category_dialog;
pub mod lightbox;
pub mod login;
pub mod menu;
pub mod modal;
pub mod pack_settings;
#[cfg(not(desktop))]
pub mod pages;
pub mod profile;
pub mod message_search;
pub mod quick_switcher;
pub mod room_info;
pub mod room_settings;
pub mod rtc_debug;
pub mod shell;
pub mod security;
pub mod selectable;
pub mod settings;
pub mod space_settings;
#[cfg(not(desktop))]
pub mod swipe;
pub mod timeline;
pub mod title_bar;
pub mod verification;
pub mod voice;
