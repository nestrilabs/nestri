# v4 Plan 2A: layer-capture end-to-end Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stream one Vulkan layer-captured 1080p60 window end-to-end through the v4 wire and iroh 1.6, with a real client window, as the first executable slice of Plan 2.

**Architecture:** Keep `nescapture` as the encoder and its existing Unix IPC as the capture boundary. A v4 mode in `neshub` parses those encoded frames, feeds them through `nessession` with a pre-encoded `FrameEncoder`, and carries v4 control plus media datagrams over one iroh connection. A v4 mode in `nesvideo` owns one client session, decodes with `nesrecon`, and presents one fullscreen window. This slice deliberately uses one synthetic window (`window 1`) and no FEC parity; compositor-first capture and real per-client encoders are Plan 2B, dynamic FEC is Plan 3.

**Tech Stack:** Rust 2024, iroh 1.6.0, `nessession`, `nesclient::v4`, `nesrecon`, `nesprotocol::v4`, existing `nescapture` Vulkan layer.

**Spec:** `docs/superpowers/specs/2026-12-03-v4-streaming-core-design.md`

## Global Constraints

- One client and one window in this slice. The window id is `1`; the host synthesises its catalog entry from configured 1920x1080 at 60 FPS.
- Capture is the existing `nescapture` implicit layer. It is not compositor-first; Plan 2B adds the compositor path. Do not claim it captures overlays or non-Vulkan windows.
- The v4 wire is used unchanged. No v2/v3 compatibility. Codec/profile are negotiated once; only bitrate moves.
- FEC is absent in 2A (`repair_packets = 0`, no `FEC_EXT_TAG`). Dynamic FEC is Plan 3. Do not add a fake FEC extension.
- PyroWave is a registered v4 codec id (`4`) because it is the preferred LAN-only codec, but 2A does not implement its v4 framing or client decoder. A PyroWave profile is refused explicitly until that implementation lands; do not silently treat it as H.264.
- Media stays on datagrams; control, input and reports stay on the reliable control stream.
- Keyframes are requested through the v4 `RequestKeyframe` control message and forwarded to `nescapture` as `MSG_IDR_REQUEST`.
- A failed encoder/session is isolated to that client. One client never changes another client's target or profile.
- No wall-clock timer changes bitrate, FEC, profile or window selection.
- Do not add business logic (accounts, fleet, billing) or a second client core.

## Review Focus

- A 1080p encoded frame split at the 1150-byte media-datagram budget reassembles to identical bytes; no datagram exceeds the budget after the 24-byte media header. The budget is below QUIC's 1200-byte initial path MTU minus its datagram overhead (about 1162 bytes).
- The first frame after `Subscribe` is a keyframe, and a keyframe request reaches `nescapture` exactly once.
- A bitrate update reaches only the subscribed client's encoder adapter; it does not rebuild the stream or change the profile.
- Control bytes never carry media payload; media datagrams never decode as a control envelope.
- A layer capture with no window identity is represented honestly as window 1, not as a real catalog window.

---

### Task 1: v4 codec IDs and layer-capture IPC parsing

**Files:**
- Create: `crates/nesprotocol/src/v4/codec.rs`
- Modify: `crates/nesprotocol/src/v4/mod.rs` (`pub mod codec;`)
- Create: `apps/neshub/src/v4/capture.rs`
- Create: `apps/neshub/src/v4/mod.rs`
- Modify: `apps/neshub/src/main.rs` (module declaration only)
- Test: unit tests in `codec.rs` and `capture.rs`

**Interfaces:**
- Consumes: `nesprotocol::{decode_ipc_frame, DecodedIpcFrame, CODEC_H264, CODEC_H265, CODEC_AV1, FLAG_KEYFRAME, FLAG_RECONFIG}`.
- Produces:

```rust
pub const CODEC_ID_H264: u16 = 1;
pub const CODEC_ID_H265: u16 = 2;
pub const CODEC_ID_AV1: u16 = 3;
pub const CODEC_ID_PYROWAVE: u16 = 4;

pub fn codec_id_from_ipc(codec: u8) -> Option<u16>;
pub fn ipc_codec_from_id(codec_id: u16) -> Option<u8>;

pub struct EncodedCapture {
    pub window: WindowId,
    pub seq: u32,
    pub sent_us: u64,
    pub codec_id: u16,
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

pub fn parse_capture(datagram: &[u8]) -> Option<EncodedCapture>;
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn v4_codec_ids_are_nonzero_and_round_trip_to_ipc_including_pyrowave()
#[test]
fn an_ipc_video_frame_becomes_an_encoded_capture()
#[test]
fn a_reconfiguration_flag_is_not_a_keyframe()
#[test]
fn a_short_or_non_ipc_datagram_is_refused()
```

Parse test values: `timestamp_ms = 1234`, width `1920`, height `1080`, `.data` exactly the IPC payload; `sent_us == 1_234_000`; `seq == 1234`.

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesprotocol v4::codec` and `cargo test -p neshub v4::capture`
Expected: FAIL because the modules do not exist.

- [x] **Step 3: Implement**

Map v2 IPC codec constants to nonzero v4 ids, including `CODEC_PYROWAVE` to `CODEC_ID_PYROWAVE = 4`; reject unknown codecs. Parse only `stream_type == STREAM_VIDEO`; use `FLAG_KEYFRAME` for `keyframe`; ignore `FLAG_RECONFIG` for the boolean. Use `window = 1` and `seq = timestamp_ms` (the IPC has no separate sequence). `sent_us` is `timestamp_ms * 1000`; document that it is the encoder's monotonic timestamp, not wall-clock epoch. The parser accepts PyroWave, but 2A's pre-encoded factory refuses a PyroWave profile until the v4 PyroWave framing/decoder exists.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesprotocol v4::codec` and `cargo test -p neshub v4::capture`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesprotocol/src/v4/codec.rs crates/nesprotocol/src/v4/mod.rs apps/neshub/src/v4
git commit -m "feat(v4): map layer capture into v4 codec ids"
```

---

### Task 2: Pre-encoded encoder adapter for `HostSession`

**Files:**
- Create: `apps/neshub/src/v4/encoded.rs`
- Modify: `apps/neshub/src/v4/mod.rs`
- Test: unit tests in `encoded.rs`

**Interfaces:**
- Consumes: `nessession::{EncoderFactory, FrameEncoder, EncodeError, CapturedFrame, EncodedFrame}`, `nesprotocol::v4::control::ClientProfile`.
- Produces:

```rust
pub struct EncodedSlot(/* Arc<Mutex<Option<(u32, EncodedFrame)>>> */);
impl EncodedSlot {
    pub fn new() -> Self;
    pub fn publish(&self, seq: u32, frame: EncodedFrame);
    pub fn clear(&self);
}

pub struct CaptureFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bit_depth: u8,
    pub chroma: u8,
}

pub struct PreEncodedFactory { /* slots, command sink, capture codec, format */ }
impl PreEncodedFactory {
    pub fn new(window: WindowId, codec_id: u16, format: CaptureFormat, commands: impl CaptureCommands + 'static) -> Self;
    pub fn slot(&self, window: WindowId) -> Option<EncodedSlot>;
}
impl EncoderFactory for PreEncodedFactory { /* create */ }

pub trait CaptureCommands: Send {
    fn request_keyframe(&self) -> Result<(), EncodeError>;
    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError>;
}
```

`PreEncodedFactory::create` refuses a profile whose `codec_id`, width, height, fps, bit_depth or chroma does not match the capture format, and always refuses PyroWave in 2A. The factory stores the capture format, codec and command sink at construction. `EncodedSlotEncoder` holds an `awaiting_keyframe` flag: it returns no packets until the first keyframe after creation or a keyframe request.

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn a_published_frame_is_returned_by_the_session_encoder()
#[test]
fn a_stale_slot_frame_is_not_returned_for_a_newer_capture_event()
#[test]
fn a_delta_is_not_returned_before_a_keyframe()
#[test]
fn a_profile_with_the_wrong_codec_is_refused()
#[test]
fn a_pyrowave_profile_is_refused_until_v4_pyrowave_exists()
#[test]
fn a_bitrate_change_reaches_only_the_command_sink()
#[test]
fn a_keyframe_request_reaches_only_the_command_sink()
#[test]
fn a_dropped_command_is_reported_not_swallowed()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p neshub v4::encoded`
Expected: FAIL.

- [x] **Step 3: Implement**

`EncodedSlotEncoder::encode` clones the slot's `(seq, EncodedFrame)` only when `frame.seq` matches; on a mismatch it returns `Ok(Vec::new())` rather than the wrong frame. An empty/cleared slot also returns `Ok(Vec::new())` so a capture gap does not retire the session. `awaiting_keyframe` starts true; a non-keyframe returns `Ok(Vec::new())` until a keyframe arrives; `request_keyframe` sets it true. `set_bitrate_kbps` calls the sink and does not mutate the frame. `request_keyframe` calls the sink. Do not block the host loop on the command socket; the sink is a `std::sync::mpsc::Sender` or a non-blocking Unix datagram sender, and a rejected send returns `EncodeError::Failed`. Before this adapter consumes `parse_capture`, tighten the parser: require `datagram.len() == IPC_HEADER_LEN + payload_len`, reject an empty payload and zero width/height, use checked arithmetic, and add tests for a trailing byte, a header-only frame, and a near-`u32::MAX` declared length.

- [x] **Step 4: Run the tests**

Run: `cargo test -p neshub v4::encoded`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add apps/neshub/src/v4/encoded.rs apps/neshub/src/v4/mod.rs
git commit -m "feat(v4): pre-encoded host encoder adapter"
```

---

### Task 3: v4 host control endpoint and synthetic window catalog

**Files:**
- Create: `apps/neshub/src/v4/host.rs`
- Modify: `apps/neshub/src/v4/mod.rs`
- Modify: `apps/neshub/src/main.rs` (`--v4` flag and branch)
- Modify: `crates/nesprotocol/src/v4/mod.rs` (re-export `ALPN_V4`)
- Test: unit tests in `host.rs`

**Interfaces:**
- Consumes: `nessession::{HostSession, HostInput, HostOutput}`, `nesprotocol::v4::{control, media, wire}`, `iroh`.
- Produces:

```rust
pub const ALPN_V4: &[u8] = b"/nestri/v4/1"; // re-exported from nesprotocol::v4

pub struct V4HostConfig {
    pub window: WindowId,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub codec_id: u16,
}

pub struct V4Host { /* HostSession, config */ }
impl V4Host {
    pub fn new(factory: PreEncodedFactory, config: V4HostConfig) -> Self;
    pub fn handle(&mut self, event: V4Event) -> Vec<V4Output>;
}
pub enum V4Event {
    Control { client: ClientId, bytes: Vec<u8> },
    Frame { captured: CapturedFrame, encoded: EncodedFrame, codec_id: u16 },
    ClientGone(ClientId),
}
pub enum V4Output {
    Control { client: ClientId, bytes: Vec<u8> },
    Video { client: ClientId, datagram: Vec<u8> },
}

pub struct V4Server { /* endpoint, host, event rx */ }
impl V4Server {
    pub fn new(endpoint: iroh::Endpoint, host: V4Host, events: tokio::sync::mpsc::Receiver<V4Event>) -> Self;
    pub async fn run(self) -> anyhow::Result<()>;
}
```

`ALPN_V4` is declared once in `crates/nesprotocol/src/v4/mod.rs`; `apps/neshub` re-exports it for the host and client crates use it directly.

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn the_synthetic_window_is_advertised_after_hello()
#[test]
fn subscribe_returns_one_stream_assigned_for_window_one()
#[test]
fn an_unknown_control_kind_is_ignored()
#[test]
fn a_video_output_is_a_media_datagram_not_a_control_envelope()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p neshub v4::host`
Expected: FAIL.

- [x] **Step 3: Implement**

`V4Host::new` stores `config.codec_id`, opens the synthetic `WindowInfo` in `HostSession`, obtains the window's `EncodedSlot`, and stores the catalog. `Control` decodes an `Envelope`, calls `decode_control_message`, ignores `DecodedControl::Unknown`, and feeds `HostInput::Control`. Encode every `HostOutput::Control` with `encode_control_message` then `encode_envelope`; encode `HostOutput::Video` as the already-built datagram. `Frame { captured, encoded, codec_id }` ignores the frame when `codec_id != config.codec_id` or when `captured.width/height` disagree with the advertised window (a 720p layer must not be advertised as 1080p); otherwise it publishes `encoded` into the slot with `captured.seq` and immediately calls `HostInput::Frame(captured)` in the same task, so the slot cannot be overwritten between event and encode. `ClientGone` calls `HostInput::ClientGone`. Never put media bytes in a control output.

The control stream is **client-opened**: the client opens one bidi stream and sends Hello immediately. The host accepts that stream; a host-opened idle stream is not visible to the peer. The frame format is `[u32 LE length][envelope]`, with `length <= MAX_CONTROL_BODY + ENVELOPE_HEADER_LEN`; implement `encode_control_frame`/`decode_control_frame` once in `crates/nesprotocol/src/v4/wire.rs` and use them from both host and client. A control-read EOF or framing error ends the session (do not silently drop the control branch). Bound each control write with a short timeout so a client that stops reading cannot freeze media; timeout ends the session. Bound `accept_bi` with a short timeout and close the connection on expiry. `V4Server::run` loops on `endpoint.accept()`, not one shot. A failed QUIC handshake, a non-`ALPN_V4` connection, or a peer that drops before the control stream is accepted must close that connection and `warn!`, then return to `accept()`; none may terminate the host or the capture task. It serves one active client at a time: while a session is active, close a second connection instead of starting a second session. When the active client ends, close that connection and return to `accept()` so a reconnect does not require a hub restart. A malformed control frame that cannot be decoded must not be silently dropped: if it has a decodable envelope and `FLAG_REQUEST`, answer with `ControlMessage::Error` (and `warn!` with the kind); if even the envelope is unreadable, close that connection with a non-zero application code and `warn!`. Forward incoming envelopes to the event loop as `V4Event::Control`, and write `V4Output::Control`/`Video` back on the same connection.

- [x] **Step 4: Run the tests**

Run: `cargo test -p neshub v4::host`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add apps/neshub/src/v4/host.rs apps/neshub/src/v4/mod.rs apps/neshub/src/main.rs crates/nesprotocol/src/v4/mod.rs
git commit -m "feat(v4): host control and synthetic window catalog"
```

---

### Task 4: Layer-capture ingest and encoder command bridge

**Files:**
- Create: `apps/neshub/src/v4/capture_loop.rs`
- Modify: `apps/neshub/src/v4/mod.rs`
- Modify: `apps/neshub/src/v4/host.rs` (wire `EncodedSlot` and `CaptureCommands`)
- Test: unit tests in `capture_loop.rs`

**Interfaces:**
- Consumes: `parse_capture`, `EncodedCapture`, `EncodedSlot`, `PreEncodedFactory`, `V4Host`, existing `MSG_IDR_REQUEST` and `encode_bitrate_only` helpers.
- Produces:

```rust
pub struct CaptureLoop { /* socket, expected codec, host event sender */ }
impl CaptureLoop {
    pub fn new(video_ipc: PathBuf, codec_id: u16, events: mpsc::Sender<V4Event>) -> Self;
    pub async fn run(self) -> anyhow::Result<()>;
}

pub struct DatagramCommands { /* command socket path */ }
impl CaptureCommands for DatagramCommands { /* send v2 commands */ }
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn a_capture_datagram_publishes_a_keyframe_to_the_slot()
#[test]
fn a_multi_mtu_capture_is_split_into_bounded_payloads()
#[test]
fn a_bitrate_command_encodes_the_v2_settings_datagram()
#[test]
fn a_keyframe_command_encodes_the_idr_request()
#[test]
fn a_malformed_capture_datagram_is_dropped_not_sent()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p neshub v4::capture_loop`
Expected: FAIL.

- [x] **Step 3: Implement**

Read Unix datagrams from `NESCAPTURE_IPC_PATH` (default `/tmp/nestri-video.sock`). `CaptureLoop::new` takes the expected `codec_id`; drop and count any frame whose parsed `codec_id` differs, and fail startup if the configured capture codec (`NESCAPTURE_CODEC`) is known to differ. `nescapture` defaults to AV1 when unpinned, so a fixed H.264 factory must not silently consume AV1 bytes. Keep a `u32` frame counter starting at 0; use it as `CapturedFrame.seq`, not the IPC millisecond timestamp, so two frames in the same millisecond cannot collide in the pre-encoded slot. For each valid frame, split `capture.data` into chunks of `MAX_MEDIA_PAYLOAD = 1150 - nesprotocol::v4::media::MEDIA_HEADER_LEN` bytes (1126), build `EncodedFrame { data: chunks, keyframe: capture.keyframe }`, and send `V4Event::Frame { captured: CapturedFrame { window: 1, seq: next_frame_seq, width, height, sent_us, bytes: Vec::new() }, encoded, codec_id: capture.codec_id }` to the host task; the host also rejects a codec mismatch. 1150 is a conservative media-datagram budget: QUIC's 1200-byte initial path MTU carries only about 1162 bytes of datagram payload, so a 24-byte header plus 1176 bytes would be refused before PMTUD. Do not use 1200 as the budget. `DatagramCommands` binds/connects to `/tmp/nescapture-cmd.sock` and sends `[MSG_IDR_REQUEST]` or a `MSG_ENCODE_SETTINGS` bitrate command. Keyframe requests must not sleep on the host loop: `DatagramCommands` owns a small background command worker fed by a channel; `request_keyframe` enqueues and returns immediately, and the worker retries a keyframe up to 3 times over ~250 ms when the layer socket is not bound yet. A full/closed queue is reported as `EncodeError::Failed`; a final worker failure is logged with the socket path. Bitrate stays a single attempt. Drop malformed datagrams and increment a counter; do not emit media.

- [x] **Step 4: Run the tests**

Run: `cargo test -p neshub v4::capture_loop`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add apps/neshub/src/v4/capture_loop.rs apps/neshub/src/v4/host.rs apps/neshub/src/v4/mod.rs
git commit -m "feat(v4): ingest layer capture and bridge encoder commands"
```

---

### Task 5: v4 client transport over iroh 1.6

**Files:**
- Create: `crates/nesclient/src/v4/transport.rs`
- Modify: `crates/nesclient/src/v4/mod.rs`
- Test: unit tests in `transport.rs` for encode/decode; integration in Task 7

**Interfaces:**
- Consumes: `nesclient::v4::{ClientSession, ClientInput, ClientOutput, ClientError}`, `nesprotocol::v4::{wire, control, media}`, `iroh`.
- Produces:

```rust
pub struct V4Client {
    pub session: ClientSession,
    connection: iroh::endpoint::Connection,
    control_send: iroh::endpoint::SendStream,
    control_recv: iroh::endpoint::RecvStream,
}

pub enum V4Event {
    Frame { window: WindowId, stream: StreamId, header: MediaHeader, extensions: Vec<u8>, data: Vec<u8> },
    Audio { stream: StreamId, header: MediaHeader, extensions: Vec<u8>, data: Vec<u8> },
    Closed,
}

impl V4Client {
    pub async fn connect(ticket: &NestriTicket, profile: ClientProfile) -> anyhow::Result<Self>;
    pub async fn send(&mut self, outputs: Vec<ClientOutput>) -> anyhow::Result<()>;
    pub async fn next(&mut self) -> anyhow::Result<V4Event>;
}
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn client_outputs_map_to_control_messages()
#[test]
fn a_two_message_control_buffer_is_drained_with_prefix_decode()
#[test]
fn a_media_datagram_is_handed_to_the_session_with_header_and_extensions()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesclient v4::transport`
Expected: FAIL.

- [x] **Step 3: Implement**

Connect with `Endpoint::connect(ticket.endpoint_addr, ALPN_V4)`, open one bidirectional control stream and send Hello immediately (the host accepts that stream). `connect` builds `ClientSession::new(profile)` and sends `hello()` before returning. Control writes are owned by a dedicated writer task fed by an `mpsc` of whole frames, so a cancelled `send`/`next` can never tear a frame and `next` never awaits a control write. `send` maps `ClientOutput::{Hello, Subscribe, Unsubscribe, BitrateUpdate, RequestKeyframe, Feedback, ClockProbe}` to `ControlMessage`, encodes with `encode_control_message` + `encode_envelope`, then enqueues one `encode_control_frame` (`[u32 LE length][envelope]`). `next` selects between control items and `recv_datagram`: control items are `Frame(bytes)`, `Eof`, or `Failed(error)`; complete bytes go through `decode_control_frame`; control output goes through `ClientInput::ControlBytes`; datagrams through `ClientInput::MediaDatagram`. Return only `Frame`/`Audio` outputs. `Ok(Closed)` only for EOF or a clean application close; a reset, framing violation or control/write failure is `Err`. Never conflate the two.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesclient v4::transport`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesclient/src/v4/transport.rs crates/nesclient/src/v4/mod.rs
git commit -m "feat(v4): iroh client transport"
```

---

### Task 6: `nesvideo --v4` one-window presentation

**Files:**
- Create: `apps/nesvideo/src/v4.rs`
- Modify: `apps/nesvideo/src/main.rs` (`--v4`, `--codec`, `--bitrate-kbps`)
- Modify: `apps/nesvideo/src/lib.rs` (v4 decoder/receiver wiring)
- Test: unit tests in `v4.rs` for codec mapping and control mapping; manual acceptance in Task 7

**Interfaces:**
- Consumes: `nesclient::v4::transport::V4Client`, `nesrecon::{spawn_video_decode, VideoCodec, Delivery}`, existing `WinitSurface`/window setup.
- Produces:

```rust
pub struct V4SessionConfig {
    pub ticket: NestriTicket,
    pub codec: VideoCodec,
    pub bitrate_kbps: u32,
}

pub fn codec_from_v4_id(codec_id: u16) -> Option<VideoCodec>;
pub fn spawn_v4_session(config: V4SessionConfig, app: &mut App) -> anyhow::Result<()>;
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn v4_codec_ids_map_to_nesrecon_codecs_including_pyrowave()
#[test]
fn a_frame_output_carries_the_expected_codec()
#[test]
fn a_keyframe_request_is_emitted_when_the_decoder_has_no_keyframe()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesvideo v4`
Expected: FAIL.

- [x] **Step 3: Implement**

`--v4` bypasses the v2 `spawn_receiver` path. Connect `V4Client`, call `select(1)`, and feed `Frame.data` to `nesrecon::spawn_video_decode` with the descriptor's codec. Media datagrams arrive out of order, so a small per-stream reassembler is required: slot by `packet_index`, track the newest accepted `frame_seq` and the last delivered unit, ignore datagrams and completed units older than those (wrapping comparison), and deliver only a complete unit. 2A has no repair packets; reject or drop a frame whose `packet_count` includes repair rather than filling K slots forever. `codec_from_v4_id` maps id 4 to `VideoCodec::PyroWave` for registry completeness, but 2A does not select it because the host refuses a PyroWave profile until v4 PyroWave framing exists; an unknown descriptor codec is logged and the stream skipped, never decoded under a guessed fallback. Poll `ClientSession::last_status()` after `send`/`next`; a refusal for the selected window closes the window with the status message instead of waiting for frames that will never come. Use the existing winit window and `PresentSurface`; no audio, overlay or lobby in this slice. On decoder `idr_tx`, call `V4Client::send(vec![ClientOutput::RequestKeyframe { window: 1, stream }])`. On `V4Event::Closed`, close the window cleanly. Reject v4-incompatible CLI flags (depth/chroma/dump) instead of silently ignoring them. Keep the v2 path untouched when `--v4` is absent.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesvideo v4`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add apps/nesvideo/src/v4.rs apps/nesvideo/src/main.rs apps/nesvideo/src/lib.rs
git commit -m "feat(nesvideo): v4 one-window client mode"
```

---

### Task 7: End-to-end acceptance and 1080p60 baseline

**Files:**
- Create: `apps/neshub/src/v4/e2e_tests.rs`
- Modify: `apps/neshub/src/v4/mod.rs`
- Create: `docs/v4-plan2a-acceptance.md`

**Interfaces:**
- Consumes: `V4Host`, `V4Client`, `PreEncodedFactory`, `EncodedSlot`, `DatagramCommands`.
- Produces: a repeatable host/client test and a manual baseline record.

- [x] **Step 1: Write the failing end-to-end test**

```rust
#[tokio::test]
async fn one_client_receives_one_window_over_v4_iroh()
#[tokio::test]
async fn a_multi_datagram_frame_arrives_with_indices_and_reassembles()
#[tokio::test]
async fn a_client_request_keyframe_reaches_the_command_sink_once()
```

Start a host endpoint and a client endpoint in-process. Send Hello, receive the synthetic window, select 1, receive StreamAssigned, send `V4Event::Frame` with one H.264 keyframe (the host, not the test, publishes the slot), assert the client receives exactly one frame with the same bytes and header fields and the catalog has exactly one window. Then request a bitrate update and assert only the host's command sink receives it. Assert no control envelope contains the media payload and the media datagram does not decode as a control envelope. A one-window slice cannot observe wrong-window routing at the client; assert an injected unknown-stream datagram is ignored instead of claiming frame.window proves routing.

- [x] **Step 2: Run the test**

Run: `cargo test -p neshub v4::e2e_tests`
Expected: FAIL until the host and client tasks are wired.

- [x] **Step 3: Implement the in-process host/client tasks**

Use real iroh endpoints bound to local addresses, the v4 control stream and datagrams. The test host uses a `TestCaptureSink` instead of a Unix socket so it can publish bytes directly; the test must send the event, not publish the slot itself. The test must fail if the client receives a payload different from the published one, if the host stops publishing the slot, if the catalog advertises more than one window, or if an unknown-stream datagram is not ignored. One synthetic window means wrong-window routing is not observable at the client; state that limitation rather than asserting frame.window as proof. The multi-datagram test publishes more than `MAX_MEDIA_PAYLOAD` bytes, asserts the client sees the expected `packet_index`/`packet_count` sequence, and feeds the datagrams through `nesvideo`'s `FrameAssembler` to prove the split/reassembly seam. The client-keyframe test sends `ClientOutput::RequestKeyframe` after subscribing and asserts the `TestCaptureSink` receives exactly one `Keyframe` beyond the subscribe-time request.

- [x] **Step 4: Run the test and the workspace**

Run: `cargo test -p neshub v4::e2e_tests`
Expected: PASS.

Run: `cargo test --workspace`
Expected: PASS.

- [x] **Step 5: Run the manual 1080p60 baseline**

```bash
cargo build --release -p neshub -p nesvideo -p nescapture
NESCAPTURE_ENABLE=1 NESCAPTURE_CODEC=h264 NESCAPTURE_FPS=60 \
  nescope --width 1920 --height 1080 --fps 60 -- vkcube
./target/release/neshub --v4 --relay none
DISABLE_NESCAPTURE=1 ./target/release/nesvideo --v4 --codec h264 --bitrate-kbps 10000
```

The client must not run its own capture layer: with the layer enabled it captures itself, mixes its window into window 1, and steals the global `/tmp/nescapture-cmd.sock` from the real encoder. Record host and client from the same run; use client v4 counters for received frames/s, decode FPS and datagram counts, not the client's own capture probe. This is compositor-output capture (nescope's swapchain), not per-window/vkcube capture; say so in the acceptance headline and table.

Record in `docs/v4-plan2a-acceptance.md`: host/client commit, GPU and driver, capture resolution/FPS, encoded frames/s, received frames/s, decode FPS, end-to-end latency if the existing overlay provides it, and any dropped/malformed datagrams. A run is not accepted on "connected"; it must show frames reaching the client at the target rate.

- [x] **Step 6: Commit**

```bash
git add apps/neshub/src/v4/e2e_tests.rs apps/neshub/src/v4/mod.rs docs/v4-plan2a-acceptance.md
git commit -m "test(v4): one-window layer-capture end-to-end"
```

---

### Task 8: Operational docs and v2/v4 boundary

**Files:**
- Create: `docs/v4-plan2a.md`
- Modify: `apps/neshub/README.md`
- Modify: `apps/nesvideo/README.md`

- [x] **Step 1: Document the slice**

State exactly what `--v4` does: layer capture only, synthetic window 1, H.264 in the 2A host (H.265/AV1 are registered in the codec list but the 2A `--v4` path pins H.264 and refuses a different `NESCAPTURE_CODEC`), one client, no FEC, no audio, no compositor. State the v2 path is unchanged and the two modes do not interoperate.

- [x] **Step 2: Document the known boundary**

List: no overlay capture, no window catalog, no multiple windows, no per-client encoder, no dynamic FEC, no audio, no input. Each item names its follow-on (Plan 2B or Plan 3).

- [x] **Step 3: Verify commands**

Run: `cargo test --workspace`
Run: `cargo check --workspace`
Expected: PASS; warnings are the pre-existing `nesrecon`/`nesdoctor` warnings.

- [x] **Step 4: Commit**

```bash
git add docs/v4-plan2a.md apps/neshub/README.md apps/nesvideo/README.md
git commit -m "docs: describe v4 layer-capture slice"
```

---

## Follow-on: Plan 2B

Plan 2B adds compositor-first capture without changing the v4 wire or the client core:

- `nescope` window catalog with stable IDs and titles.
- compositor render/export to a DMA-BUF ring.
- source completeness selector and layer fallback.
- surface-to-window mapping for the layer.
- real per-client `pixelforge` encoder sessions.

That plan must replace the synthetic window 1 and the pre-encoded adapter; it must not fork the client or add a second wire.

## Self-Review

- **Spec coverage:** v4 wire, iroh 1.6, one-window layer capture, keyframe request, bitrate isolation, control/media separation, client decode/present, and a real 1080p60 baseline are assigned. Compositor capture, audio, FEC and multi-client are explicitly Plan 2B/3.
- **Type consistency:** `EncodedCapture`, `EncodedSlot`, `PreEncodedFactory`, `V4Host`, `V4Event`, `V4Client` and `V4SessionConfig` are defined once and consumed by later tasks; codec ids are nonzero and map both ways.
- **Ordering:** codec/parser → pre-encoded adapter → host control → capture ingest → client transport → presentation → acceptance. Each task compiles on the previous task's types.
- **Proportion:** the plan names interfaces and tests; it does not transcribe codec or Vulkan bodies.
- **Known gap:** the layer IPC has no window identity; this slice uses window 1 and says so. Plan 2B owns the real catalog.
