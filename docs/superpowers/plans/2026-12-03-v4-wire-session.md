# v4 streaming core: wire and session loopback — implementation plan (1 of 3)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the v4 wire and a pure host/client session model, with a two-client loopback proving codec-isolated encode sessions, per-client FEC and feedback, before capture or GPU encode is wired in.

**Architecture:** A new `nesprotocol::v4` module owns IDs, the TLV envelope, control messages, media headers, audio descriptors, Reed-Solomon FEC, reports and clock probes. A new `nessession` crate owns the host-side window catalog, subscriptions and one encode session per `(client, window, codec, profile)`. `nesclient::v4` owns the matching client state. The loopback test drives both through encoded bytes.

**Tech Stack:** Rust 2024, tokio, iroh 1.6.0, `reed-solomon-erasure`, `bytes`.

**Spec:** `docs/superpowers/specs/2026-12-03-v4-streaming-core-design.md`

## Global Constraints

- No v2/v3 wire compatibility. Old `nesprotocol` modules may remain while `v4` is built; no v4 layout reuses an old one.
- One encode session per client per subscribed window. A client with a different codec, profile, bitrate or relay path never shares or alters another client’s session.
- Codec, depth, chroma, resolution and FPS are negotiated once and never change. Only `bitrate_kbps` changes.
- Initial bitrate is the client’s negotiated request, never a lowest-quality cold start.
- No wall-clock timer changes bitrate, FEC, profile or window selection. Decisions consume sample records; thresholds are packet/frame/byte counts.
- Video media, including keyframes, is datagrams. Control, input and stats are reliable. No media payload on the control path.
- Codec and FEC are IDs plus opaque config blocks. Opus and Reed-Solomon are first implementations, not envelope fields.
- FEC is per client and per frame. Zero measured loss means zero repair packets. A lost keyframe is recovered by a new keyframe request, not a retransmit.
- Audio layout is negotiated; never silently downmix. Audio is never synchronized to video.
- 2–4 clients. Encoder budget exhaustion refuses the new subscription with a typed error; never changes an existing client’s profile or bitrate.

## Review Focus

- An H.264 client and an AV1 client on the same window get separate sessions; neither blocks the other.
- One client’s bitrate change, loss or relay path cannot change another client’s encoder, FEC or target.
- Zero measured loss emits no repair packets; a burst is repaired without a retransmit.
- Unknown TLV tags are skipped; an unknown required feature fails explicitly.
- A negotiated profile never changes under congestion; only bitrate moves.

---

### Task 1: Bump iroh to 1.5 and add FEC dependency

**Files:**
- Modify: `Cargo.toml`
- Modify: `apps/neshub/Cargo.toml`
- Modify: `crates/nesprotocol/Cargo.toml`
- Test: existing workspace tests

**Interfaces:**
- Produces: workspace `iroh = "=1.6.0"`, `reed-solomon-erasure = "6"`.

- [x] **Step 1: Change the pins**

`Cargo.toml`: set `iroh = "=1.6.0"`, add `reed-solomon-erasure = "6"`.
`apps/neshub/Cargo.toml`: use `iroh.workspace = true`.
`crates/nesprotocol/Cargo.toml`: add `reed-solomon-erasure.workspace = true`.

- [x] **Step 2: Check the workspace**

Run: `cargo check --workspace`
Expected: resolution succeeds; errors are limited to iroh 1.6 API changes.

- [x] **Step 3: Fix only the iroh API breaks**

Call sites are in `crates/nesclient/src/iroh_recv.rs`, `crates/nesclient/src/lan.rs`, `apps/neshub/src/main.rs` and `apps/neshub/src/session.rs`. Do not change protocol behaviour here.

- [x] **Step 4: Run the tests**

Run: `cargo test --workspace`
Expected: PASS; v2-wire tests remain green.

- [x] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock apps/neshub/Cargo.toml crates/nesprotocol/Cargo.toml
git commit -m "build: move to iroh 1.6 and add reed-solomon"
```

---

### Task 2: v4 IDs, envelope and TLV reader

**Files:**
- Create: `crates/nesprotocol/src/v4/mod.rs`
- Create: `crates/nesprotocol/src/v4/ids.rs`
- Create: `crates/nesprotocol/src/v4/wire.rs`
- Modify: `crates/nesprotocol/src/lib.rs` (`pub mod v4;`)
- Modify: `crates/nesprotocol/Cargo.toml` (`thiserror.workspace = true`)
- Test: unit tests in `v4/wire.rs`

**Interfaces:**
- Produces:

```rust
pub type WindowId = u64;
pub type ClientId = u64;
pub type StreamId = u16;
pub type SessionId = u64;

pub const WIRE_VERSION: u16 = 1;

pub struct Envelope { pub kind: u16, pub flags: u16, pub body: Vec<u8> }
pub struct Tlv<'a> { pub tag: u16, pub value: &'a [u8] }

pub fn encode_envelope(out: &mut Vec<u8>, message: &Envelope) -> Result<(), WireError>;
pub fn decode_envelope(buf: &[u8]) -> Result<Envelope, WireError>;
pub fn decode_envelope_prefix(buf: &[u8]) -> Result<(Envelope, usize), WireError>;
pub fn put_tlv(out: &mut Vec<u8>, tag: u16, value: &[u8]);
pub fn read_tlvs(body: &[u8]) -> Result<Vec<Tlv<'_>>, WireError>;
```

`WireError` lives in `v4/mod.rs` and is shared by later modules. Required-feature masks are cumulative; an error names the envelope `kind`.

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn an_envelope_round_trips_with_unknown_tlvs_preserved()
#[test]
fn a_truncated_envelope_is_refused()
#[test]
fn a_tlv_that_runs_past_the_body_is_refused()
#[test]
fn an_unknown_required_feature_is_reported_not_ignored()
```

Required-feature test: body carries `REQUIRED_FEATURES` with an unknown bit; decode returns `WireError::UnsupportedRequiredFeature`.

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesprotocol v4::wire`
Expected: FAIL because `v4` does not exist.

- [x] **Step 3: Implement**

Envelope: `[kind u16][flags u16][length u32][body]`, little-endian. TLV: `[tag u16][length u16][value]`. Reject control bodies over 64 KiB. Unknown optional tags are returned to the caller.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesprotocol v4::wire`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesprotocol/src/v4 crates/nesprotocol/src/lib.rs
git commit -m "feat(protocol): v4 IDs and TLV envelope"
```

---

### Task 3: Reed-Solomon frame FEC

**Files:**
- Create: `crates/nesprotocol/src/v4/fec.rs`
- Modify: `crates/nesprotocol/src/v4/mod.rs` (`pub mod fec;`)
- Test: unit tests in `v4/fec.rs`

**Interfaces:**
- Produces:

```rust
pub const FEC_SCHEME_RS: u16 = 1;
pub const FEC_PREFIX_LEN: usize = 4;

pub struct FecParams {
    pub scheme_id: u16,
    pub data_packets: u16,
    pub repair_packets: u16,
    pub group: u32,
}

pub fn encode_repair(data: &[Vec<u8>], repair: u16) -> Result<Vec<Vec<u8>>, FecError>;
pub fn recover(shards: &mut [Option<Vec<u8>>], data: u16, repair: u16) -> Result<usize, FecError>;
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn zero_repair_returns_no_repair_packets()
#[test]
fn one_lost_data_packet_is_recovered()
#[test]
fn a_burst_of_two_lost_data_packets_is_recovered()
#[test]
fn short_shards_are_padded_and_restored_exactly()
#[test]
fn more_losses_than_repair_packets_fails_without_panicking()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesprotocol v4::fec`
Expected: FAIL.

- [x] **Step 3: Implement**

Pad each shard to the maximum length; encode systematic data plus parity; restore original lengths on recovery. Each shard carries a `FEC_PREFIX_LEN` little-endian payload length so short packets restore exactly. Reject `data == 0`, `data + repair > 256`, and recovery asked with `repair == 0`.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesprotocol v4::fec`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesprotocol/src/v4/fec.rs Cargo.toml crates/nesprotocol/Cargo.toml
git commit -m "feat(protocol): Reed-Solomon frame FEC"
```

---

### Task 4: Audio descriptor and channel layout

**Files:**
- Create: `crates/nesprotocol/src/v4/audio.rs`
- Modify: `crates/nesprotocol/src/v4/mod.rs` (`pub mod audio;`)
- Test: unit tests in `v4/audio.rs`

**Interfaces:**
- Consumes: `v4::ids`, `v4::wire`.
- Produces:

```rust
pub enum ChannelLayout { Stereo, Surround51, Surround71, Custom(u64) }

pub struct AudioStreamDescriptor {
    pub stream_id: StreamId,
    pub codec_id: u16,
    pub sample_rate: u32,
    pub channels: u8,
    pub layout: ChannelLayout,
    pub frame_duration_us: u32,
    pub config: Vec<u8>,
    pub fec: Vec<u8>,
}
```

`codec_id == 1` is Opus; mapping family and channel mapping live in `config` as an opaque TLV. No Opus field appears in the descriptor.

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn stereo_five_one_and_seven_one_layouts_round_trip()
#[test]
fn an_unknown_codec_config_is_preserved_byte_for_byte()
#[test]
fn a_layout_with_the_wrong_channel_count_is_refused()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesprotocol v4::audio`
Expected: FAIL.

- [x] **Step 3: Implement**

Layout is `[layout u16][channels u8]`; `Custom` carries a `u64` mask. The channel count travels inside the layout value; there is deliberately no separate channels tag. Audio descriptor fields use `0x0200..=0x021F`. Validate stereo = 2, 5.1 = 6, 7.1 = 8, reject zero sample rate and zero frame duration. `config` and `fec` stay opaque.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesprotocol v4::audio`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesprotocol/src/v4/audio.rs
git commit -m "feat(protocol): v4 audio descriptor and speaker layouts"
```

---

### Task 5: Media header and stream descriptors

**Files:**
- Create: `crates/nesprotocol/src/v4/media.rs`
- Modify: `crates/nesprotocol/src/v4/mod.rs` (`pub mod media;`)
- Test: unit tests in `v4/media.rs`

**Interfaces:**
- Consumes: `v4::ids`, `v4::fec::FecParams`, `v4::audio::AudioStreamDescriptor`.
- Produces:

```rust
pub const MEDIA_VERSION: u8 = 1;
pub enum MediaKind { Video = 0, Audio = 1 }

pub struct MediaHeader {
    pub version: u8,
    pub kind: MediaKind,
    pub flags: u8,
    pub reserved: u8,
    pub stream_id: StreamId,
    pub frame_seq: u32,
    pub packet_index: u16,
    pub packet_count: u16,
    pub sent_us: u64,
    pub ext_len: u16,
}
pub const MEDIA_HEADER_LEN: usize = 24;
pub const FEC_EXT_TAG: u16 = 0x8000;
pub const FEC_EXT_LEN: usize = 14;
pub const TAG_STREAM_DESCRIPTOR_KIND: u16 = 0x0260;
pub const TAG_STREAM_DESCRIPTOR_AUDIO: u16 = 0x0261;
pub fn encode_media_header(out: &mut Vec<u8>, headers: &MediaHeader);
pub fn decode_media_header(buf: &[u8]) -> Result<(MediaHeader, &[u8]), WireError>;
pub fn encode_fec_extension(out: &mut Vec<u8>, fec: &FecParams);
pub fn decode_fec_extension(value: &[u8]) -> Result<FecParams, WireError>;

pub enum StreamDescriptor {
    Video(VideoStreamDescriptor),
    Audio(AudioStreamDescriptor),
}
pub fn encode_stream_descriptor(out: &mut Vec<u8>, descriptor: &StreamDescriptor) -> Result<(), WireError>;
pub fn decode_stream_descriptor(buf: &[u8]) -> Result<StreamDescriptor, WireError>;

pub struct VideoStreamDescriptor {
    pub stream_id: StreamId,
    pub window: WindowId,
    pub session_id: SessionId,
    pub codec_id: u16,
    pub bit_depth: u8,
    pub chroma: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub fec: FecParams,
}
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn a_media_header_round_trips_without_extensions()
#[test]
fn a_media_header_carries_extension_bytes()
#[test]
fn a_media_header_carries_per_frame_fec_params()
#[test]
fn a_video_and_audio_descriptor_round_trip()
#[test]
fn a_header_with_a_packet_index_past_the_count_is_refused()
#[test]
fn a_zero_stream_id_is_refused()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesprotocol v4::media`
Expected: FAIL.

- [x] **Step 3: Implement**

Header is fixed at 24 bytes: `[version u8][kind u8][flags u8][reserved u8][stream u16][frame u32][index u16][count u16][sent_us u64][ext_len u16]`, little-endian, then `ext_len` bytes of TLV extensions, then payload. `decode_media_header` returns the remaining payload without copying. `packet_count` is `K + R`; indices `0..K` are data and `K..K+R` are repair. The per-frame `FEC_EXT_TAG` extension carries `FecParams` (scheme u16, data u16, repair u16, group u32, 10 bytes); without it a packet is unprotected. A sender sizes data payloads to `MTU - MEDIA_HEADER_LEN - ext_len - FEC_PREFIX_LEN`, so a repair packet (largest payload plus the FEC prefix) still fits the path MTU; with the FEC extension `ext_len` is 14. Video descriptor fields use `0x0220..=0x023F`; the audio descriptor is nested as one length-delimited TLV whose inner fields use `0x0200..=0x021F`. Descriptor wrapper tags are `TAG_STREAM_DESCRIPTOR_KIND = 0x0260` and `TAG_STREAM_DESCRIPTOR_AUDIO = 0x0261`, scoped inside a length-delimited value; they are not general control fields. `StreamDescriptor` is a tagged union: a video discriminator plus video fields, or an audio discriminator plus the nested audio body. Reject zero stream id and a packet index at or past packet count.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesprotocol v4::media`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesprotocol/src/v4/media.rs
git commit -m "feat(protocol): v4 media header and stream descriptors"
```

---

### Task 6: Receiver reports and clock probe

**Files:**
- Create: `crates/nesprotocol/src/v4/report.rs`
- Create: `crates/nesprotocol/src/v4/clock.rs`
- Modify: `crates/nesprotocol/src/v4/mod.rs` (`pub mod report; pub mod clock;`)
- Test: unit tests in both modules

**Interfaces:**
- Consumes: `v4::ids`, `v4::wire`.
- Produces:

```rust
pub struct StreamSample {
    pub stream_id: StreamId,
    pub frames: u64,
    pub bytes: u64,
    pub lost_packets: u64,
    pub repaired_packets: u64,
    pub queue_delay_us: u32,
    pub rtt_us: u32,
    pub path: PathKind,
    pub decode_fps: u16,
}
pub struct ReceiverReport { pub sample_seq: u64, pub samples: Vec<StreamSample> }
pub enum PathKind { Direct, Relay, Mixed, Unknown }

pub struct ClockProbe {
    pub nonce: u64,
    pub client_send_us: u64,
    pub host_recv_us: u64,
    pub host_send_us: u64,
    pub client_recv_us: u64,
}
pub fn encode_receiver_report(out: &mut Vec<u8>, report: &ReceiverReport) -> Result<(), WireError>;
pub fn decode_receiver_report(buf: &[u8]) -> Result<ReceiverReport, WireError>;
pub fn encode_clock_probe(out: &mut Vec<u8>, probe: &ClockProbe) -> Result<(), WireError>;
pub fn decode_clock_probe(buf: &[u8]) -> Result<ClockProbe, WireError>;
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn a_receiver_report_round_trips_two_streams()
#[test]
fn a_report_with_no_samples_is_refused()
#[test]
fn a_clock_probe_round_trips_four_timestamps()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesprotocol v4::report` and `cargo test -p nesprotocol v4::clock`
Expected: FAIL.

- [x] **Step 3: Implement**

Reports carry sample counts and measured levels, not decisions. Report fields use `0x0240..=0x025F`; `sample_seq` is a `u64` sample number, never a scheduled tick or timeout. A report with zero samples or a zero stream id is refused. `PathKind` values are 0 Direct, 1 Relay, 2 Mixed, 3 Unknown; unknown values decode as `Unknown`. `ClockProbe` is a fixed 40-byte little-endian value: nonce plus four `u64` timestamps.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesprotocol v4::report` and `cargo test -p nesprotocol v4::clock`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesprotocol/src/v4/report.rs crates/nesprotocol/src/v4/clock.rs
git commit -m "feat(protocol): v4 reports and clock probe"
```

---

### Task 7: Control messages and window catalog

**Files:**
- Create: `crates/nesprotocol/src/v4/control.rs`
- Modify: `crates/nesprotocol/src/v4/mod.rs` (`pub mod control;`)
- Test: unit tests in `v4/control.rs`

**Interfaces:**
- Consumes: `v4::ids`, `v4::wire`, `v4::media::StreamDescriptor`, `v4::report::ReceiverReport`, `v4::clock::ClockProbe`.
- Produces:

```rust
pub struct WindowInfo {
    pub id: WindowId,
    pub title: String,
    pub app_id: Option<String>,
    pub role: WindowRole,
    pub width: u32,
    pub height: u32,
    pub focused: bool,
    pub fullscreen: bool,
    pub primary: bool,
    pub sources: CaptureSources,
    pub has_overlays: bool,
}
pub enum WindowRole { Regular, Dialog, Popup, Unknown(u8) }
pub struct CaptureSources { /* bitflags: COMPOSITOR, LAYER */ }

pub struct ClientProfile {
    pub codec_id: u16,
    pub bit_depth: u8,
    pub chroma: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub initial_bitrate_kbps: u32,
    pub audio_layouts: u16,
}

pub enum ControlMessage {
    Hello { version: u16, features: u64, profile: ClientProfile },
    WindowOpened(WindowInfo),
    WindowChanged(WindowInfo),
    WindowClosed(WindowId),
    PrimaryChanged(Option<WindowId>),
    Subscribe { window: WindowId, profile: ClientProfile },
    Unsubscribe { window: WindowId },
    StreamAssigned { window: WindowId, stream: StreamId, descriptor: StreamDescriptor },
    ReceiverReport(ReceiverReport),
    BitrateUpdate { window: WindowId, bitrate_kbps: u32 },
    RequestKeyframe { window: WindowId, stream: StreamId },
    ClockProbe(ClockProbe),
    Error { code: u16, message: String },
}

pub enum DecodedControl {
    Message(ControlMessage),
    Unknown { kind: u16, flags: u16 },
}
pub fn encode_control_message(message: &ControlMessage) -> Result<Envelope, WireError>;
pub fn decode_control_message(envelope: &Envelope) -> Result<DecodedControl, WireError>;
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn every_control_message_round_trips()
#[test]
fn a_window_id_of_zero_is_refused()
#[test]
fn a_profile_with_zero_size_or_fps_is_refused()
#[test]
fn an_unknown_window_role_survives_as_unknown()
#[test]
fn a_client_profile_is_a_fixed_twenty_byte_record()
#[test]
fn an_unknown_control_kind_decodes_as_unknown()
#[test]
fn an_all_layouts_profile_is_accepted()
#[test]
fn a_stream_assignment_window_mismatch_is_refused()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesprotocol v4::control`
Expected: FAIL.

- [x] **Step 3: Implement**

Encode each variant as a tagged TLV body. The 16-bit envelope `kind` is the message discriminator (`0x0100..=0x01FF`); these are envelope kinds, not TLV tags. General field tags use `0x0262..=0x7FFF`. Envelope-level tags are `0x0001..=0x00FF` (including `TAG_REQUIRED_FEATURES = 0x0001`); audio descriptor fields are `0x0200..=0x021F`; video descriptor fields are `0x0220..=0x023F`; report/clock fields are `0x0240..=0x025F`; descriptor-scoped wrapper tags are `0x0260..=0x0261` and must stay inside their length-delimited value; media-extension tags are `0x8000..=0xFFFF`. `WindowInfo` is carried as one nested `TAG_WINDOW_INFO` record with its fields inside; `ClientProfile` is a fixed 20-byte record `[codec u16][bit_depth u8][chroma u8][width u32][height u32][fps u16][initial_bitrate u32][audio_layouts u16]` carried as one TLV value, not a nested TLV list. `ClientProfile` rejects zero width, height or FPS. `audio_layouts` is a bitmask: bit 15 means Custom, bit N (1..=15) means layout id N, bit 0 is reserved and masked off; `0xFFFF` is accepted. `StreamAssigned` requires a video descriptor's window to equal the message window and the descriptor stream to equal the message stream. Unknown control kinds decode to `DecodedControl::Unknown { kind, flags }`; a caller ignores them unless the message is a response to a pending request.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesprotocol v4::control`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesprotocol/src/v4/control.rs
git commit -m "feat(protocol): v4 control and window catalog messages"
```

---

### Task 8: Host session core with per-client encode sessions

**Files:**
- Create: `crates/nessession/Cargo.toml`
- Create: `crates/nessession/src/lib.rs`
- Create: `crates/nessession/src/session.rs`
- Create: `crates/nessession/src/encoder.rs`
- Create: `crates/nesprotocol/src/v4/errors.rs`
- Modify: `crates/nesprotocol/src/v4/mod.rs` (`pub mod errors;`)
- Modify: `Cargo.toml` workspace members
- Test: unit tests in `crates/nessession/src/session.rs`

**Interfaces:**
- Consumes: `nesprotocol::v4::{ids, control, media, fec, report, errors}`.
- Produces:

```rust
pub struct HostSession { /* windows, clients, sessions */ }

pub enum HostInput {
    Control { client: ClientId, message: ControlMessage },
    Frame(CapturedFrame),
    ClientGone(ClientId),
    Report { client: ClientId, report: ReceiverReport },
}

pub enum HostOutput {
    Control { client: ClientId, message: ControlMessage },
    Video { client: ClientId, datagram: Vec<u8> },
    Audio { client: ClientId, datagram: Vec<u8> },
}

pub trait EncoderFactory {
    fn create(&mut self, profile: &ClientProfile, window: WindowId) -> Result<Box<dyn FrameEncoder>, EncodeError>;
}
pub trait FrameEncoder {
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError>;
    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError>;
    fn request_keyframe(&mut self) -> Result<(), EncodeError> { Ok(()) }
}
pub struct CapturedFrame { pub window: WindowId, pub seq: u32, pub width: u32, pub height: u32, pub sent_us: u64, pub bytes: Vec<u8> }
pub struct EncodedFrame { pub data: Vec<Vec<u8>>, pub keyframe: bool }
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn two_clients_with_different_codecs_get_different_sessions()
#[test]
fn a_second_client_with_the_same_profile_still_gets_its_own_session()
#[test]
fn a_bitrate_update_reaches_only_that_clients_session()
#[test]
fn a_window_close_drops_every_session_for_it()
#[test]
fn an_encoder_budget_error_refuses_only_the_new_client()
#[test]
fn a_failed_encoder_is_recreated_once_then_retired()
#[test]
fn each_encoded_frame_gets_a_monotonic_frame_seq()
#[test]
fn a_stale_receiver_report_is_ignored()
#[test]
fn a_hello_with_the_wrong_wire_version_is_refused()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nessession`
Expected: FAIL because the crate does not exist.

- [x] **Step 3: Implement**

`HostSession` stores `WindowCatalog`, `ClientState` and `HashMap<SessionId, ClientSession>`. A session key is `(client, window, codec_id, profile)`. Never look up by window alone. `set_bitrate_kbps` is per session. Refuse a Subscribe until an accepted Hello; a Hello whose `version != WIRE_VERSION` is refused. If `EncoderFactory::create` fails, emit `ControlMessage::Error` for that client and leave every other session untouched. If an encoder fails after creation, recreate it once with the same profile and request a keyframe from the replacement; if that fails, retire the session and emit one Error. Each session owns a monotonic frame counter; every EncodedFrame gets the next `frame_seq`, even if one capture produces several. Stamp `sent_us` from `CapturedFrame`. Store the last report `sample_seq` and ignore a report that is not newer. Handle `RequestKeyframe` only for the exact `(client, window, stream)` session. Error codes live in `nesprotocol::v4::errors` (`0x0301..=0x0309`), not in the host crate; Task 9 imports the same constants.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nessession`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add Cargo.toml crates/nessession crates/nesprotocol/src/v4/errors.rs crates/nesprotocol/src/v4/mod.rs
git commit -m "feat(host): per-client encode session registry"
```

---

### Task 9: Client session core

**Files:**
- Create: `crates/nesclient/src/v4/mod.rs`
- Create: `crates/nesclient/src/v4/session.rs`
- Create: `crates/nesclient/src/v4/catalog.rs`
- Modify: `crates/nesclient/src/lib.rs` (`pub mod v4;`)
- Test: unit tests in `v4/session.rs`

**Interfaces:**
- Consumes: `nesprotocol::v4::{control, media, report, clock, errors}`.
- Produces:

```rust
pub struct ClientSession { /* catalog, subscriptions, streams, feedback */ }

pub enum ClientInput { ControlBytes(Vec<u8>), MediaDatagram(Vec<u8>) }
pub enum ClientOutput {
    Hello { version: u16, features: u64, profile: ClientProfile },
    Subscribe { window: WindowId, profile: ClientProfile },
    Unsubscribe { window: WindowId },
    BitrateUpdate { window: WindowId, kbps: u32 },
    RequestKeyframe { window: WindowId, stream: StreamId },
    Frame { window: WindowId, stream: StreamId, header: MediaHeader, extensions: Vec<u8>, data: Vec<u8> },
    Audio { stream: StreamId, header: MediaHeader, extensions: Vec<u8>, data: Vec<u8> },
    Feedback(ReceiverReport),
    ClockProbe(ClockProbe),
}

impl ClientSession {
    pub fn new(profile: ClientProfile) -> Self;
    pub fn hello(&mut self) -> Vec<ClientOutput>;
    pub fn select(&mut self, window: WindowId) -> Vec<ClientOutput>;
    pub fn deselect(&mut self, window: WindowId) -> Vec<ClientOutput>;
    pub fn request_keyframe(&mut self, window: WindowId) -> Vec<ClientOutput>;
    pub fn handle(&mut self, input: ClientInput) -> Result<Vec<ClientOutput>, ClientError>;
    pub fn request_bitrate(&mut self, window: WindowId, kbps: u32) -> Vec<ClientOutput>;
}
```

- [x] **Step 1: Write failing tests**

```rust
#[test]
fn a_window_catalog_opens_and_closes_without_dropping_other_subscriptions()
#[test]
fn a_subscribe_emits_the_negotiated_profile_and_waits_for_stream_assigned()
#[test]
fn an_unknown_control_message_does_not_change_state()
#[test]
fn a_media_datagram_is_routed_to_its_window_stream()
#[test]
fn an_opened_window_is_not_subscribed_until_selected()
#[test]
fn a_frame_carries_its_media_header_and_extensions()
#[test]
fn a_malformed_media_datagram_is_dropped_and_counted()
#[test]
fn a_window_changed_to_not_primary_clears_the_primary_hint()
#[test]
fn a_reassignment_retires_the_previous_stream_route()
```

- [x] **Step 2: Run the tests**

Run: `cargo test -p nesclient v4::session`
Expected: FAIL.

- [x] **Step 3: Implement**

Keep `HashMap<WindowId, WindowInfo>`, `HashMap<StreamId, StreamState>` and a `HashMap<WindowId, Subscription>`. Catalog messages are metadata, not selection: `select(window)` emits exactly one `Subscribe`; `deselect(window)` emits exactly one `Unsubscribe`; `WindowOpened` alone never subscribes. Accept `StreamAssigned` only for a selected window; a reassignment retires the previous route for that window (or the prior audio route). Route media by header stream id; carry the full `MediaHeader` and extension bytes on Frame/Audio so the FEC layer can see frame_seq, packet index and the FEC extension. Drop and count a malformed media datagram; keep control decode errors fatal. Import `v4::errors` and retire a subscription on a subscription-refusal code. Require an assigned stream before emitting a bitrate update. Clear the catalog primary hint when a primary window changes to non-primary.

- [x] **Step 4: Run the tests**

Run: `cargo test -p nesclient v4::session`
Expected: PASS.

- [x] **Step 5: Commit**

```bash
git add crates/nesclient/src/v4 crates/nesclient/src/lib.rs
git commit -m "feat(client): v4 session and window subscriptions"
```

---

### Task 10: Two-client loopback with FEC and isolation

**Files:**
- Create: `crates/nessession/tests/v4_loopback.rs`
- Modify: `crates/nessession/Cargo.toml` (dev-dependency on `nesclient`)
- Test: `crates/nessession/tests/v4_loopback.rs`

**Interfaces:**
- Consumes: `nessession::{HostSession, HostInput, HostOutput, CapturedFrame, EncoderFactory}`, `nesclient::v4::{ClientSession, ClientInput, ClientOutput}`, `nesprotocol::v4`.
- Produces: the Plan 1 acceptance harness.

- [x] **Step 1: Write the failing loopback test**

```rust
#[test]
fn two_clients_decode_the_same_window_with_independent_sessions()
```

Create a mock `EncoderFactory` that records created sessions. Client A advertises AV1, client B H.264. Both clients receive the window catalog, then call `ClientSession::select(7)`. Assert:

- two sessions with distinct `session_id`s are created;
- changing A’s bitrate calls `set_bitrate_kbps` only on A’s encoder;
- a frame reaches both clients with its media header and extensions intact;
- a Reed-Solomon group built for B’s encoded frame survives one lost data shard and is recovered without changing A’s stream (the real sender’s dynamic per-frame FEC is Plan 3; this harness proves the codec and per-client stream separation);
- no media bytes go through the control envelope path.

- [x] **Step 2: Run the test**

Run: `cargo test -p nessession --test v4_loopback`
Expected: FAIL because the harness and wire paths are incomplete.

- [x] **Step 3: Implement the mock factory and byte loop**

Encode control messages with `encode_envelope`, decode them in each `ClientSession`, and route media with `encode_media_header`. The mock encoder returns two data packets per frame. Feed each client’s control/media bytes separately; build B’s FEC group from the encoded packets with `encode_repair`, drop one data shard, and call `recover`. Assert the recovered shard equals the original and A’s stream/encoder calls are untouched.

- [x] **Step 4: Run the loopback test**

Run: `cargo test -p nessession --test v4_loopback`
Expected: PASS.

- [x] **Step 5: Run the workspace tests**

Run: `cargo test --workspace`
Expected: PASS.

- [x] **Step 6: Commit**

```bash
git add crates/nessession/tests crates/nessession/Cargo.toml
git commit -m "test: v4 two-client loopback with per-client FEC"
```

---

## Follow-on plans

This plan stops at a tested wire and session model. It deliberately does not touch capture or GPU encode.

- **Plan 2 — compositor-first capture and one-window end-to-end:** `nescope` window catalog and DMA-BUF export; `nescapture` surface-to-window mapping; source completeness selector; real `pixelforge` encoder sessions; iroh 1.6 transport; one client, one window, 1080p60.
- **Plan 3 — multi-window, audio and multi-client:** native-window presentation, capture switching, audio layout negotiation with Opus in-band FEC/PLC, dynamic Reed-Solomon in the real sender, relay/client isolation, 2–4 clients.

## Self-Review

- **Spec coverage:** envelope, IDs, control/window catalog, media header, audio layout, RS FEC, reports/clock, per-client sessions, client subscriptions and two-client isolation are covered. Capture, GPU encode, real iroh transport, multi-window presentation and Opus FEC/PLC are explicitly in Plans 2–3.
- **Type consistency:** `WindowId`, `ClientId`, `StreamId`, `SessionId`, `ClientProfile`, `FecParams` are defined once; `HostSession` and `ClientSession` consume the same v4 types.
- **Ordering:** each task compiles on the types from earlier tasks; control is last because it references stream, report and clock types.
- **Placeholders:** none; follow-on plans are named.
