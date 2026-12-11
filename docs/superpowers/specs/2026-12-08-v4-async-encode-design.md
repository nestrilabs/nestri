# v4 async encode design — compositor path

**Status:** accepted direction. Implementation follows
`docs/superpowers/plans/2026-12-08-v4-async-encode.md`.

**Goal:** stop one client's compositor encode from blocking capture, the host
loop, or another client. Capture may run ahead of an encoder and keep the
newest frame, matching `nescapture`: replace the oldest waiting frame, never
backpressure the compositor.

## Scope

Compositor path only. The layer path already encodes on `nescapture`'s encoder
thread; its per-window/per-client encode isolation is a separate piece. The
async work moves compositor import/encode off the host loop.

## Export ring

`nescope` currently holds exactly one `wl_buffer` per window until
`BufferAck`; that serialises capture before encode. It becomes a bounded hold
ring of **4** buffers per window:

- a commit exports while fewer than four frames are held;
- `BufferAck { window, seq }` releases exactly that sequence;
- a late ack for an already-released sequence is ignored;
- `cancel`, close and `cancel_all` drop every held buffer for the window;
- sequence numbers remain per window, monotonic and never reused.

Four matches `nescapture`'s capture ring and bounds the frame latency the
compositor can be ahead by. It is a constant, not a configurable knob yet.

## Frame lifetime

`neshub` keeps imported frames keyed by `(window, seq)` until the frame's last
reader is done. A frame is released when every session that received it has
either completed its encode or dropped it. The hold is an `Arc`; the DMA-BUF is
not copied and is not released early.

`BufferAck` is emitted:

- immediately when a frame has no target session;
- immediately when a pending frame is replaced before any worker took it;
- once the in-flight encode and all target sessions release the frame.

An ack is never emitted merely because a frame was imported.

## Encoding

One worker per active encode session. The worker owns that session's encoder
and encode-time state; the host loop owns connections, control, reports and
packetisation.

- One frame in flight per session.
- One pending slot holding the newest captured frame for that session.
- A newer frame replaces the pending frame; the replaced frame is released
  immediately.
- When the worker frees, it takes the newest pending frame.
- There is no frame queue beyond in-flight + pending.
- A replaced **captured** frame causes no forced keyframe: the encoder's
  reference chain only ever sees frames it actually encodes, and encoded
  `frame_seq` remains contiguous.
- Encoder failure, source loss, profile change and explicit client keyframe
  requests keep the existing handling.

A worker returns encoded output to the host loop, which applies per-client
packetisation, FEC and queues exactly as it does now. No network or control
work runs on the worker.

## Ordering and shutdown

- Control messages for a session are applied in order at the host loop; an
  encode job carries the frame and timestamp it was dispatched with.
- A session close drains or cancels its worker and releases every frame it
  still holds; no `BufferAck` is lost.
- Host or compositor shutdown releases all held frames and joins or abandons
  workers within a bounded time.
- A worker panic is treated as an encoder failure for that session only; the
  frame it held is released and the client is retired with the existing
  encoder error path.

## Out of scope

- Layer encode isolation or re-encoding the shared layer stream per client.
- Multiple in-flight frames per session.
- Changing the compositor's frame cadence or adding a capture queue beyond the
  four-buffer export ring.
