//! Host-side v4 session state.
//!
//! This crate owns the decisions a host makes about windows, clients and
//! encoders. It has no capture, GPU work, transport or clock: every decision is
//! taken from an input record, so a caller can drive it deterministically.

pub mod encoder;
pub mod session;
pub mod worker;

pub use encoder::{
    CaptureFormat, CapturedFrame, EncodeError, EncodedFrame, EncodedSlot, EncoderFactory,
    FrameEncoder,
};
pub use session::{
    HostError, HostInput, HostOutput, HostSession, SessionInfo, WindowCatalog, WorkerShutdown,
};
pub use worker::{EncodeWorkerFactory, EncodeWorkerHandle, WorkerResult, WorkerSubmit};
