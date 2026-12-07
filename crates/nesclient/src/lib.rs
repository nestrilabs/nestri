//! # nesclient — the part of a Nestri client that is not the screen
//!
//! Everything between a ticket and a decoder: dialling the host, putting media
//! back together from datagrams, playing the sound, carrying input and
//! controllers back. The desktop client (`nesvideo`) and the mobile one both
//! stand on it, and each brings its own decoder and its own window.
//!
//! The types both ends of the decode channel speak live in `nesmedia` and are
//! re-exported here, so an app that only needs the transport names one crate.

pub mod audio;
pub mod gamepad;
pub mod iroh_recv;
pub mod lan;
pub mod reassembly;
pub mod session_record;
pub mod sha256;
pub mod ticket;
pub mod v4;

pub use audio::{
    AudioDecodeHandle, AudioFrame, AudioStartError, spawn_audio_decode, spawn_audio_decode_frames,
};
pub use gamepad::{Gamepads, InjectedEvent, Rumble, RumbleSink};
pub use iroh_recv::{
    AudioRxStats, LinkSecond, PyroRx, ReceiveHandle, VideoRxStats, spawn_receiver,
};
pub use nesmedia::{CursorImage, CursorState, StreamColour, VideoCodec};
pub use reassembly::{DEFAULT_REORDER_TOLERANCE, Reassembler, ReassemblyStats};
pub use session_record::{PathSnapshot, RenderTiming, RenderTimingSummary, Sample, SessionRecord};
pub use ticket::NestriTicket;
