//! horo's Matrix layer, independent of any UI.
//!
//! A host (the gpui app, or `horo-call` in a terminal) implements [`events::EventSink`] and hands it
//! in when a session starts; from then on the core reports changes through it
//! as typed [`events::Event`]s, and answers calls through the functions in
//! [`matrix`] and [`verification`].

pub mod dto;
pub mod error;
pub mod events;
pub mod gif;
pub mod link_preview;
pub mod matrix;
pub mod media_metadata;
pub mod update;
pub mod verification;

pub use error::{Error, Result};
pub use events::{Event, EventSink, Host, Refused};
pub use matrix::{MatrixCore, core::AppState};
