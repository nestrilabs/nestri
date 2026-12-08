# v4 Plan 3D — Reed-Solomon video FEC

**Status:** accepted design. Implementation follows
`docs/superpowers/plans/2026-12-07-v4-plan3d.md`.

**Goal:** each video client gets per-frame Reed-Solomon repair sized from its
own measured loss, with no retransmission and no timer-driven adaptation.

## Decisions

1. **Per client, per frame.** Every client has its own encode session; repair
   packets are computed over that client's own packetisation.
2. **Measured loss only.** `R` comes from the client's receiver report. Zero
   measured loss means `R = 0` and no FEC extension. No startup probe and no
   wall-clock ratchet.
3. **Split groups.** A frame is cut into one or more independent FEC groups,
   each with at most 224 data + 32 repair packets. Groups share `frame_seq` and
   carry `group_index`/`group_count`; a loss in one group does not invalidate
   another. The client reassembles the frame when every group is complete.
4. **Repair budget.** Repair bytes are capped at 25% of encoded video payload
   over the report window, with at most 32 repair packets per group. A
   protected frame with a small K may carry one repair packet to avoid leaving
   tiny frames unprotected; the window cap still applies.
5. **Keyframes are not special.** A keyframe uses the same formula; its size
   simply produces more groups/repair. A lost and unrecoverable keyframe is
   answered by a new keyframe request, never by retransmitting fragments.
6. **Intra-refresh is deferred.** Pixelforge has no intra-refresh encode mode
   yet, so 3D adds no recovery-mode descriptor and no client suppression. When
   it lands, the rule is one keyframe at session start; if it is lost and
   unrecoverable, encode a replacement until the client can decode. Until then
   the existing keyframe-request path is the only fallback.

## Wire changes

The FEC extension value grows from 10 to 12 bytes:

```text
scheme_id u16 | data u16 | repair u16 | group u32 | group_count u8 | group_index u8
```

The 4-byte TLV header makes each protected datagram's extension 16 bytes. The
media payload budget becomes
`1150 - 24 - 16 - 4 = 1106` bytes, including the FEC shard prefix.

`packet_index`/`packet_count` are group-local; `frame_seq` plus
`group_index`/`group_count` identify the frame. `packet_count` is `K + R` for
that group. `group_count` is at least 1; `group_index < group_count`.
`group` remains the per-stream group identifier and is compared for equality
across packets of one group.

The descriptor's `data_packets`/`repair_packets` remain the negotiated ceiling;
per-frame values never exceed them.

## Policy

For a frame cut into `K` data packets, with measured loss fraction `p` and
longest burst `b` from the latest report interval:

```text
R = ceil(K * p + b) capped by 32 and by the 25% window byte budget
R = 0 when the latest interval says zero loss and zero burst
```

Loss is measured over consecutive report deltas, not lifetime totals. The host
keeps the previous accepted report's `lost_packets`/`received_packets` per
client stream and subtracts them from the next accepted report's counters: the
first report establishes the baseline, so `p = 0` until a second report
arrives. A counter that regresses rebaselines and contributes zero loss for
that interval. Reports are ordered by `sample_seq`, so a replay or an older
report changes nothing. The policy is pure and testable; no clock is consulted.

## Receiver report additions

`StreamSample` gains additive TLV fields:

- `received_packets` — packets actually received for the stream;
- `longest_burst` — longest consecutive missing run, in packets;
- `unrecoverable_frames` — frames that could not be reassembled after FEC.

Existing `lost_packets` and `repaired_packets` stay. Unknown fields remain
skippable per the wire's TLV rule.

## Client recovery

The client buffers a frame's groups by `(frame_seq, group_index)`, checks
`group_count` and per-group `K/R` from the extension, and calls the existing
`fec::recover` with the group's data and repair shards. A recovered shard keeps
its payload length from the shard prefix. Complete frames are delivered once,
in `frame_seq` order, and incomplete groups are counted as unrecoverable after
the frame deadline. No retransmission and no reference to audio.

## Out of scope

- Intra-refresh encode mode and its recovery descriptor (deferred).
- Audio FEC (Opus in-band FEC is already in Plan 3C).
- Retransmission of keyframe fragments.
- FEC for control messages.
