//! neshub's v4 host: layer capture on one side, the v4 wire on the other.
//!
//! Plan 2A is the thinnest end-to-end slice: one Vulkan layer-captured window,
//! encoded by `nescapture`, carried over the v4 wire to one real client. The
//! modules here turn the layer's existing IPC into v4 captures and feed a
//! `nessession` host with a pre-encoded encoder adapter.

pub mod audio_ipc;
pub mod capture;
pub mod capture_loop;
pub mod compositor_import;
#[cfg(test)]
mod e2e_tests;
pub mod encode_worker;
pub mod encoded;
pub mod frame_holds;
pub mod frame_store;
pub mod host;
pub mod hybrid_factory;
pub mod input_lease;
pub mod multi_client;
pub mod pixelforge_encoder;
#[cfg(test)]
mod two_window_tests;
pub mod window_ipc;

/// The one ALPN a v4 connection speaks, re-exported for the host binary.
pub use nesprotocol::v4::ALPN_V4;
