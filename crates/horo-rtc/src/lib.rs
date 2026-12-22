//! horo's calls, from the Matrix room down to the speaker.
//!
//! - [`matrixrtc`]: the MatrixRTC side, as Element Call does it: the call
//!   membership, LiveKit credentials from the homeserver's OpenID token, and
//!   ringing. Its functions are re-exported here.
//! - [`livekit`]: LiveKit signalling, the WebSocket half of joining a room.
//! - [`peer`]: one WebRTC peer connection over str0m, with host UDP, ICE-TCP
//!   and TURN candidates gathered together.
//! - [`turn`]: the sans-I/O TURN client behind the relayed candidates.
//! - [`audio`]: Opus, echo cancellation, the jitter buffer, the mixer and the
//!   noise gate.
//! - [`video`]: VP8 through libvpx, decoding what LiveKit's web clients
//!   send and encoding what we send.
//! - [`devices`]: microphones and loudspeakers through cpal, converted to the
//!   audio path's 48 kHz mono 20 ms frames.
//! - `android`: horo's Java on Android phones, called from Rust.
//! - [`call`]: the call engine, which puts the rest together into one
//!   participant in a LiveKit room, reconnecting as networks come and go.
//!
//! The `horo-call` binary (`cli` feature) is a terminal client for MatrixRTC
//! calls built on all of it.
//!
//! Everything but [`matrixrtc`] sits behind the `media` feature (on by
//! default).

pub mod matrixrtc;

#[cfg(all(feature = "media", target_os = "android"))]
pub mod android;
#[cfg(feature = "media")]
pub mod audio;
#[cfg(feature = "media")]
pub mod call;
#[cfg(feature = "media")]
pub mod devices;
#[cfg(feature = "media")]
pub mod livekit;
#[cfg(feature = "media")]
mod downlink;
#[cfg(feature = "media")]
pub mod peer;
#[cfg(feature = "media")]
pub mod turn;
#[cfg(feature = "media")]
pub mod video;
#[cfg(feature = "media")]
pub mod voice;

pub use matrixrtc::{CallCredentials, CallParticipants, MEMBERSHIP_REFRESH, active_calls, join, join_with_focus, leave, participants, refresh, update_media};

#[cfg(feature = "media")]
pub use peer::{IceConnectionState, Impairment, Peer, PeerConfig, PeerError, PeerEvent, TurnServer};
#[cfg(feature = "media")]
pub use str0m::media::{MediaKind, Mid};
