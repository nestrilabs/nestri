//! Rebuilding media frames from QUIC datagrams and reliable streams.
//!
//! Media arrives as datagrams (see `nesprotocol::datagram` for why), so what
//! a stream used to provide for free has to be rebuilt here: putting fragments
//! back together, putting frames back in order, and deciding when to stop
//! waiting for something that may never arrive.
//!
//! # Why not a fixed playout delay
//!
//! The usual answer is a playout buffer: hold every frame a set time past its
//! own timestamp, so anything arriving out of order still has room to be put
//! back in place. That is the right call for a broadcast, where the delay buys
//! smoothness nobody can feel and keeps every viewer in sync with every other.
//!
//! It is the wrong call here. Nestri has one viewer and they are playing a game:
//! the delay would land on every input they make, and a buffer deep enough to
//! matter is deep enough to feel. A cloud-gaming client should be late only when
//! the network actually made it late.
//!
//! So frames are released the moment they are in order — zero added delay on a
//! clean link, which is the common case and the one worth optimising.
//!
//! # Deciding a frame is gone, without guessing
//!
//! A gap in the sequence is the hard part, and the tempting answer is a timer:
//! wait N milliseconds, then give up. Every such timer is a bet about the
//! network, it has to be retuned for every frame rate and every path, and it is
//! wrong in both directions at once — too long on a LAN, too short over wifi.
//! There is better evidence available here, so none of the decisions below rest
//! on a clock.
//!
//! **A frame that overtook the one we want is the evidence.** Datagrams are
//! never retransmitted, so fragments arrive in roughly the order they were sent.
//! For the missing frame's fragments to still be in flight, the path would have
//! to have reordered them past every fragment of the frames that did arrive.
//! Reordering by one frame is ordinary; by [`DEFAULT_REORDER_TOLERANCE`] frames
//! it does not happen. So a gap is abandoned once that many *completed* frames
//! are waiting behind it — no clock, and the same rule at 30fps as at 240.
//!
//! Counting completed frames is what makes it sound. A partial frame proves
//! nothing: its fragments may be arriving concurrently with the ones we want.
//!
//! **A keyframe on a reliable stream removes the question entirely.** We do not
//! have to estimate whether it is coming, because QUIC will deliver it or the
//! connection will die trying. So a gap that an inbound keyframe would close
//! waits for that stream to *resolve* — a definite event, not a duration — and
//! the only bound on the wait is the connection's own liveness, which already
//! bounds everything else.
//!
//! That wait is targeted: only a gap at or before the inbound keyframe's own
//! sequence number gets it, since a keyframe cannot repair a gap that is already
//! ahead of it.
//!
//! # Two arrival paths
//!
//! Not every frame comes in as fragments. Keyframes arrive whole, on a reliable
//! stream of their own (see `nesprotocol::reliable`), and go through
//! [`Reassembler::push_whole`] instead. Past that entry point they are ordered
//! and released exactly like anything else, so where a frame came from changes
//! nothing about when it is shown.
//!
//! Three things do follow from the transport, and all three are handled here:
//!
//! - **A keyframe is routinely late.** A reliable stream waits for
//!   retransmission and for flow control, so a keyframe often lands *after*
//!   deltas that follow it in sequence — sometimes after the sequence has
//!   already moved past it. Discarding it as stale, the way a late delta is
//!   rightly discarded, would throw away the one frame that can end a freeze.
//! - **A keyframe settles a gap.** Nothing before a keyframe can be worth
//!   waiting for, since the keyframe does not depend on any of it. A gap with a
//!   keyframe already waiting is resolved at once.
//! - **An inbound keyframe holds a gap open**, as above. This is the one that
//!   makes the other two worth having: without it the gap is abandoned before
//!   the keyframe lands, the frames behind it are written off, and when the
//!   keyframe finally decodes the next delta references one of those written-off
//!   frames — so the picture breaks again immediately. A stream that flashes once
//!   per keyframe interval instead of freezing outright is not the goal.
//!
//! Holding those frames costs nothing, which is what justifies it: not one of
//! them can be decoded until the keyframe arrives anyway, so releasing them
//! early would gain exactly nothing.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nesprotocol::datagram::{DatagramHeader, PARTIAL_TIMEOUT_MS, seq_older_than};

/// How many completed frames may pile up behind a gap before the missing frame
/// is written off.
///
/// Two means one frame is allowed to overtake another, which is the reordering a
/// path does on its own; a second overtake is not something that happens without
/// the frame being genuinely gone.
///
/// A count rather than a duration on purpose. It carries the same meaning at any
/// frame rate, bitrate and RTT, so there is nothing to retune per stream or per
/// deployment, and it reacts as fast as the evidence arrives instead of always
/// costing its full budget.
pub const DEFAULT_REORDER_TOLERANCE: usize = 2;

/// Ceiling on frames held waiting for a gap to fill.
///
/// The reorder tolerance bounds this during normal loss. This is the backstop
/// for the one case that overrides it — waiting on an inbound keyframe stream —
/// so that a stream which stalls cannot grow the buffer without limit while the
/// connection takes its time noticing.
const MAX_READY_FRAMES: usize = 64;

/// Ceiling on tracked inbound keyframe streams.
///
/// The sender bounds itself to a couple at once; this only stops a misbehaving
/// one from growing the list without limit.
const MAX_INBOUND_KEYFRAMES: usize = 8;

/// Fragments of a frame that has not fully arrived.
struct Partial {
    parts: Vec<Option<Vec<u8>>>,
    received: usize,
    bytes: usize,
    /// First-arrival time, for giving up on a frame that never completes.
    started: Instant,
}

/// A frame that is whole and waiting for its turn.
struct Ready {
    seq: u16,
    body: Vec<u8>,
    /// A decoder can start here. Lets a gap be settled at once, since nothing
    /// older can be a prerequisite for this frame.
    keyframe: bool,
}

/// A keyframe stream that has been accepted but has not yet delivered.
///
/// Tracked by sequence number so the wait it justifies is targeted: a gap only
/// holds for a keyframe that could actually close it.
struct InboundKeyframe {
    seq: u16,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReassemblyStats {
    /// Frames handed to the decoder.
    pub released: u64,
    /// Frames abandoned because a fragment never arrived.
    pub incomplete: u64,
    /// Frames skipped over because enough frames passed them by.
    pub skipped: u64,
    /// How many separate times the sequence was skipped forward.
    ///
    /// `skipped` alone cannot be read: it counts sequence numbers passed over,
    /// so a hundred of them is either one jump across a hundred frames or a
    /// hundred jumps of one, and those are opposite faults. The first is the
    /// sequence pointer running away from the stream; the second is ordinary
    /// per-frame loss. Dividing the two gives the average jump, which says
    /// which.
    pub skip_events: u64,
    /// Skips taken because a keyframe was already waiting, rather than because
    /// the gap ran out of patience. Separated because only the second kind is
    /// `reorder_tolerance`'s doing, and only the second kind asks for an IDR.
    pub skip_by_keyframe: u64,
    /// The largest single forward jump, in frames. One jump of several hundred
    /// is a wedge; a steady stream of ones and twos is loss.
    pub skip_max_jump: u64,
    /// Of the frames skipped over, the ones no fragment of ever arrived.
    ///
    /// This is the only counter here that sees a frame vanish whole.
    /// `incomplete` cannot: it counts frames that started arriving and never
    /// finished, so a frame the wire dropped entirely never creates a partial
    /// and is never counted. Nor can QUIC's `lost_packets`, which tracks
    /// reliable packets and media rides on datagrams. Between them those two
    /// zeroes read as "the path is clean" while whole frames were going
    /// missing in bursts.
    pub never_arrived: u64,
    /// Of the frames skipped over, the ones we were holding and threw away.
    ///
    /// The number that decides whether `reorder_tolerance` is wrong. Frames we
    /// never received are the path's doing and no tuning recovers them; frames
    /// we had in hand and discarded because the gap in front of them ran out of
    /// patience are ours, and every one of them also breaks the reference chain
    /// for everything after it.
    pub discarded_held: u64,
    /// Datagrams for frames already released or already given up on.
    pub stale_fragments: u64,
    /// Fragments received more than once. QUIC can duplicate; not an error.
    pub duplicate_fragments: u64,
    /// Frames that arrived whole on a reliable stream rather than as fragments.
    /// Keyframes take that path, so under a steady stream this tracks the
    /// keyframe interval.
    pub reliable: u64,
    /// Bytes of frame body actually handed to the decoder.
    ///
    /// The measure of what the path delivered, as distinct from what was sent
    /// or what arrived: a frame missing one fragment contributes nothing here,
    /// which is right, because it contributed nothing to the picture either.
    /// When the sender is saturating the link this *is* its measured capacity,
    /// and it is the number a sender has no way to work out for itself.
    pub released_bytes: u64,
    /// Keyframes released out of order because the sequence had already moved
    /// past them. Expected under loss — a retransmitted keyframe is late by
    /// design — and the mechanism that ends a freeze rather than a fault.
    pub late_keyframes: u64,
}

/// Reassembles and orders the frames of one media kind.
///
/// One instance per kind — video and audio share a connection's single datagram
/// flow but number their frames independently, so they must not share state.
pub struct Reassembler {
    /// `"video"` or `"audio"`, for the logs alone. The two number their frames
    /// independently, so without it their skip lines interleave into one
    /// sequence that appears to run backwards.
    kind: &'static str,
    partials: HashMap<u16, Partial>,
    ready: Vec<Ready>,
    /// The sequence number we are waiting to release. `None` before the first
    /// frame, when whatever arrives first sets the starting point.
    next_seq: Option<u16>,
    /// When the current gap was first noticed, for the liveness backstop alone.
    /// Nothing about ordinary release timing depends on it.
    gap_since: Option<Instant>,
    /// How many completed frames may wait behind a gap before it is abandoned.
    reorder_tolerance: usize,
    partial_timeout: Duration,
    /// Keyframe streams accepted but not yet resolved. Each is a reason to hold
    /// a gap it could close — and only such a gap.
    inbound: Vec<InboundKeyframe>,
    idr_needed: bool,
    pub stats: ReassemblyStats,
}

impl Reassembler {
    /// A reassembler tolerating `reorder_tolerance` frames behind a gap.
    ///
    /// See [`DEFAULT_REORDER_TOLERANCE`]. A tolerance below 2 gives up on the
    /// first frame to overtake and is clamped, since that would write off
    /// ordinary path reordering as loss.
    pub fn new(kind: &'static str, reorder_tolerance: usize) -> Self {
        Self {
            kind,
            partials: HashMap::new(),
            ready: Vec::new(),
            next_seq: None,
            gap_since: None,
            reorder_tolerance: reorder_tolerance.max(2),
            partial_timeout: Duration::from_millis(PARTIAL_TIMEOUT_MS),
            inbound: Vec::new(),
            idr_needed: false,
            stats: ReassemblyStats::default(),
        }
    }

    /// Take one datagram's fragment. Returns the frames now releasable, in order.
    pub fn push(&mut self, header: DatagramHeader, payload: &[u8], now: Instant) -> Vec<Vec<u8>> {
        // A frame already released, or already skipped past, cannot be un-played.
        if let Some(next) = self.next_seq
            && seq_older_than(header.seq, next)
        {
            self.stats.stale_fragments += 1;
            self.partials.remove(&header.seq);
            return Vec::new();
        }

        let total = header.total as usize;
        if total == 1 {
            self.admit(header.seq, payload.to_vec(), false);
        } else {
            let partial = self.partials.entry(header.seq).or_insert_with(|| Partial {
                parts: vec![None; total],
                received: 0,
                bytes: 0,
                started: now,
            });

            // A header claiming a different fragment count for a frame we are
            // already assembling cannot be reconciled with what we have.
            if partial.parts.len() != total {
                self.partials.remove(&header.seq);
                return self.drain(now);
            }

            let index = header.index as usize;
            if partial.parts[index].is_none() {
                partial.bytes += payload.len();
                partial.received += 1;
                partial.parts[index] = Some(payload.to_vec());
            } else {
                self.stats.duplicate_fragments += 1;
            }

            if partial.received == total {
                let partial = self.partials.remove(&header.seq).expect("just checked");
                let mut body = Vec::with_capacity(partial.bytes);
                for part in partial.parts.into_iter() {
                    body.extend_from_slice(&part.expect("frame is complete"));
                }
                self.admit(header.seq, body, false);
            }
        }

        self.expire_partials(now);
        self.drain(now)
    }

    /// Take a frame that arrived whole on a reliable stream.
    ///
    /// `keyframe` says whether the decoder can start from this frame, which is
    /// what licenses the two departures from [`push`]:
    ///
    /// - It is never too late. A reliable stream is slower than the datagrams
    ///   around it, so a keyframe can arrive after the sequence has moved past
    ///   it. Rather than discard it as stale, release it on its own, immediately
    ///   and out of order, and let the decoder resynchronise. This is the path
    ///   that ends a freeze, so it must not be the path that drops the frame.
    /// - It settles an open gap. A keyframe depends on nothing before it, so a
    ///   gap waiting on a delta has nothing left to gain; see [`drain`].
    ///
    /// A reliably-delivered frame that is *not* a keyframe gets none of that and
    /// is ordered like any other.
    ///
    /// [`push`]: Self::push
    /// [`drain`]: Self::drain
    pub fn push_whole(
        &mut self,
        seq: u16,
        body: Vec<u8>,
        keyframe: bool,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        self.stats.reliable += 1;
        // Whatever fragments of this frame the datagram path collected are moot
        // now that the whole thing is here.
        self.partials.remove(&seq);

        let past_it = self.next_seq.is_some_and(|next| seq_older_than(seq, next));
        if past_it {
            if !keyframe {
                // Same rule as a late delta: releasing it now would hand the
                // decoder frames out of order for no gain.
                self.stats.stale_fragments += 1;
                return Vec::new();
            }
            // Out of order on purpose. The sequence pointer stays where it is:
            // everything between this frame and there was released or written
            // off already, so rewinding would only re-open closed gaps.
            self.stats.released += 1;
            self.stats.released_bytes += body.len() as u64;
            self.stats.late_keyframes += 1;
            self.idr_needed = false;
            let mut released = vec![body];
            released.extend(self.drain(now));
            return released;
        }

        self.admit(seq, body, keyframe);
        self.expire_partials(now);
        self.drain(now)
    }

    /// Release anything now due without new input.
    ///
    /// Releasing is driven by arrivals, so on a live stream this has nothing to
    /// do. It exists for the stalled one: fragments of a frame that never
    /// completed have to stop occupying memory, and a gap whose frame has been
    /// declared gone has to stop holding the frames behind it.
    pub fn tick(&mut self, now: Instant) -> Vec<Vec<u8>> {
        self.expire_partials(now);
        self.drain(now)
    }

    /// When [`tick`] next has something to do, if anything.
    ///
    /// Only ever the liveness backstop: ordinary releases are driven by arrivals
    /// and need no timer at all.
    ///
    /// `None` while a keyframe stream is bringing the frame a gap is waiting
    /// for. There is nothing to wake up for in that case — the stream resolving
    /// is the event, and it arrives by its own route. Reporting the backstop
    /// here anyway would hand the caller a deadline that has already passed and
    /// that a tick cannot clear, which is a busy loop rather than a wait.
    ///
    /// [`tick`]: Self::tick
    pub fn next_deadline(&self) -> Option<Instant> {
        let since = self.gap_since?;
        let want = self.next_seq?;
        if self.keyframe_inbound_for(want) {
            return None;
        }
        Some(since + self.partial_timeout)
    }

    /// A keyframe stream has been accepted and will deliver frame `seq`.
    ///
    /// Told separately from the frame itself, and earlier, because the point is
    /// to hold a gap *before* the keyframe lands — by the time it arrives, a gap
    /// abandoned in the meantime has already done its damage.
    pub fn note_keyframe_inbound(&mut self, seq: u16) {
        if self.inbound.len() >= MAX_INBOUND_KEYFRAMES {
            return;
        }
        self.inbound.push(InboundKeyframe { seq });
    }

    /// An inbound keyframe stream has resolved, one way or the other: the frame
    /// arrived, or the stream failed and it never will.
    pub fn note_keyframe_settled(&mut self, seq: u16) {
        if let Some(index) = self.inbound.iter().position(|kf| kf.seq == seq) {
            self.inbound.swap_remove(index);
        }
    }

    /// Whether a keyframe stream still open could close a gap at `want`.
    ///
    /// A keyframe at or after `want` will resolve the gap: either it *is* the
    /// frame we want, or [`drain`] jumps the sequence to it when it lands. One
    /// already behind `want` can do neither, so it is no reason to wait.
    ///
    /// [`drain`]: Self::drain
    fn keyframe_inbound_for(&self, want: u16) -> bool {
        self.inbound.iter().any(|kf| !seq_older_than(kf.seq, want))
    }

    /// Whether a keyframe should be requested, clearing the flag.
    ///
    /// Set when frames are dropped. Inter-frame prediction means everything
    /// after a dropped frame decodes against references that never arrived, so
    /// the picture stays broken until the encoder starts over.
    pub fn take_idr_request(&mut self) -> bool {
        std::mem::take(&mut self.idr_needed)
    }

    fn admit(&mut self, seq: u16, body: Vec<u8>, keyframe: bool) {
        if self.ready.iter().any(|f| f.seq == seq) {
            self.stats.duplicate_fragments += 1;
            return;
        }
        self.ready.push(Ready {
            seq,
            body,
            keyframe,
        });
    }

    /// Index of the oldest frame waiting, by sequence order.
    fn oldest_ready(&self) -> Option<usize> {
        self.oldest_matching(|_| true)
    }

    /// Index of the oldest keyframe waiting, if any.
    fn oldest_keyframe_ready(&self) -> Option<usize> {
        self.oldest_matching(|f| f.keyframe)
    }

    fn oldest_matching(&self, keep: impl Fn(&Ready) -> bool) -> Option<usize> {
        self.ready
            .iter()
            .enumerate()
            .filter(|(_, f)| keep(f))
            .reduce(|acc, item| {
                if seq_older_than(item.1.seq, acc.1.seq) {
                    item
                } else {
                    acc
                }
            })
            .map(|(index, _)| index)
    }

    fn drain(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut released = Vec::new();

        loop {
            if self.ready.is_empty() {
                self.gap_since = None;
                break;
            }

            // The first frame of a session sets the starting point; there is no
            // gap to wait on when nothing has come before.
            let Some(want) = self.next_seq else {
                let index = self.oldest_ready().expect("ready is not empty");
                self.release(index, &mut released);
                continue;
            };

            if let Some(index) = self.ready.iter().position(|f| f.seq == want) {
                self.release(index, &mut released);
                continue;
            }

            // The frame we want is missing. A keyframe already waiting settles
            // that at once: it depends on nothing before it, so no earlier frame
            // is worth another moment, and nothing after it needs repairing.
            if let Some(index) = self.oldest_keyframe_ready() {
                let landed = self.ready[index].seq;
                self.skip_to(landed, want, false);
                continue;
            }

            if self.gap_since.is_none() {
                self.gap_since = Some(now);
            }
            if !self.give_up_on(want, now) {
                break;
            }

            // Written off. Jump to the oldest frame we do have, count what was
            // passed over, and ask for a keyframe to repair the reference chain
            // the skipped frames were part of.
            let index = self.oldest_ready().expect("ready is not empty");
            let landed = self.ready[index].seq;
            self.skip_to(landed, want, true);
        }

        released
    }

    /// Whether the frame at `want` should be written off.
    ///
    /// Every branch is a count or a definite event; none of them is a guess
    /// about how long the network ought to take.
    fn give_up_on(&self, want: u16, now: Instant) -> bool {
        // Holding the buffer is the one thing that cannot be allowed without
        // limit, so this applies whatever else is true.
        if self.ready.len() >= MAX_READY_FRAMES {
            return true;
        }

        // A reliable stream is bringing this frame, or one that supersedes it.
        // There is nothing to estimate: wait for the stream to resolve.
        if self.keyframe_inbound_for(want) {
            return false;
        }

        // Enough completed frames have overtaken it that the path would have had
        // to reorder its fragments past all of them.
        if self.ready.len() >= self.reorder_tolerance {
            return true;
        }

        // Liveness backstop, for the stream that goes quiet with a gap open: no
        // further frame arrives, so the count above can never be reached and the
        // frames already waiting would be held indefinitely.
        //
        // This is the age at which a frame's own fragments are declared gone
        // (`PARTIAL_TIMEOUT_MS`), applied to a frame whose fragments may never
        // have shown up at all — the same judgement, not a second opinion about
        // it. It is deliberately far too coarse to serve as a playout deadline,
        // because it is not one: while frames are arriving the count decides
        // first, every time, and this never fires.
        self.gap_since
            .is_some_and(|since| now.duration_since(since) >= self.partial_timeout)
    }

    /// Abandon the gap at `want` and pick the sequence back up at `landed`.
    fn skip_to(&mut self, landed: u16, want: u16, needs_idr: bool) {
        let jump = landed.wrapping_sub(want) as u64;

        // Split the jump into what the path never delivered and what we were
        // holding and are about to drop. Walking the range is bounded by the
        // jump, and a jump long enough to matter is rare; the cap keeps a
        // pathological one from costing more than it explains.
        const ATTRIBUTE_LIMIT: u64 = 1024;
        let mut never_arrived = 0u64;
        let mut discarded_held = 0u64;
        let mut seq = want;
        for _ in 0..jump.min(ATTRIBUTE_LIMIT) {
            if self.ready.iter().any(|f| f.seq == seq) || self.partials.contains_key(&seq) {
                discarded_held += 1;
            } else {
                never_arrived += 1;
            }
            seq = seq.wrapping_add(1);
        }
        self.stats.never_arrived += never_arrived;
        self.stats.discarded_held += discarded_held;

        self.stats.skipped += jump;
        self.stats.skip_events += 1;
        self.stats.skip_max_jump = self.stats.skip_max_jump.max(jump);
        if !needs_idr {
            self.stats.skip_by_keyframe += 1;
        }
        tracing::trace!(
            kind = self.kind,
            want,
            landed,
            jump,
            never_arrived,
            discarded_held,
            needs_idr,
            ready = self.ready.len(),
            partials = self.partials.len(),
            inbound = self.inbound.len(),
            "reassembly skip",
        );
        // Frames older than the one we are jumping to cannot be decoded through
        // it, and leaving them here would strand them: from now on the loop only
        // looks for `next_seq` or the oldest frame, and they are neither.
        self.ready.retain(|f| !seq_older_than(f.seq, landed));
        self.next_seq = Some(landed);
        self.gap_since = None;
        if needs_idr {
            self.idr_needed = true;
        }
    }

    fn release(&mut self, index: usize, out: &mut Vec<Vec<u8>>) {
        let frame = self.ready.swap_remove(index);
        self.next_seq = Some(frame.seq.wrapping_add(1));
        self.gap_since = None;
        self.stats.released += 1;
        self.stats.released_bytes += frame.body.len() as u64;
        if frame.keyframe {
            // A keyframe repairs the reference chain, so a request queued by a
            // skip earlier in this same pass has already been answered. Sending
            // it anyway costs another keyframe on a link that just demonstrated
            // it is struggling.
            self.idr_needed = false;
        }
        out.push(frame.body);
    }

    fn expire_partials(&mut self, now: Instant) {
        let timeout = self.partial_timeout;
        let before = self.partials.len();
        self.partials
            .retain(|_, partial| now.duration_since(partial.started) < timeout);
        self.stats.incomplete += (before - self.partials.len()) as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::datagram::DGRAM_VIDEO;

    const TOLERANCE: usize = DEFAULT_REORDER_TOLERANCE;

    fn new() -> Reassembler {
        Reassembler::new("test", TOLERANCE)
    }

    fn header(seq: u16, index: u16, total: u16) -> DatagramHeader {
        DatagramHeader {
            kind: DGRAM_VIDEO,
            seq,
            index,
            total,
        }
    }

    /// One whole frame in one datagram.
    fn whole(r: &mut Reassembler, seq: u16, body: &[u8], now: Instant) -> Vec<Vec<u8>> {
        r.push(header(seq, 0, 1), body, now)
    }

    /// A keyframe off the reliable stream.
    fn keyframe(r: &mut Reassembler, seq: u16, body: &[u8], now: Instant) -> Vec<Vec<u8>> {
        r.push_whole(seq, body.to_vec(), true, now)
    }

    #[test]
    fn in_order_frames_pass_straight_through() {
        let mut r = new();
        let t = Instant::now();

        assert_eq!(whole(&mut r, 10, b"a", t), vec![b"a".to_vec()]);
        assert_eq!(whole(&mut r, 11, b"b", t), vec![b"b".to_vec()]);
        assert_eq!(whole(&mut r, 12, b"c", t), vec![b"c".to_vec()]);
        assert_eq!(r.stats.released, 3);
        assert_eq!(r.stats.skipped, 0);
        assert!(!r.take_idr_request(), "clean delivery needs no keyframe");
    }

    #[test]
    fn one_frame_overtaking_another_costs_nothing() {
        let mut r = new();
        let t = Instant::now();

        assert_eq!(whole(&mut r, 10, b"a", t), vec![b"a".to_vec()]);
        // 12 overtakes 11: held, not released, not dropped.
        assert!(whole(&mut r, 12, b"c", t).is_empty());
        // 11 lands right behind it — no clock involved, so it does not matter
        // whether this took a microsecond or a second.
        let released = whole(&mut r, 11, b"b", t);
        assert_eq!(released, vec![b"b".to_vec(), b"c".to_vec()]);
        assert_eq!(r.stats.skipped, 0);
        assert!(
            !r.take_idr_request(),
            "nothing was lost, order was restored"
        );
    }

    #[test]
    fn a_gap_is_written_off_once_enough_frames_have_passed_it() {
        let mut r = new();
        let t = Instant::now();

        assert_eq!(whole(&mut r, 10, b"a", t), vec![b"a".to_vec()]);
        assert!(whole(&mut r, 12, b"c", t).is_empty(), "11 is missing");

        // The second frame to overtake 11 is the evidence: the path would have
        // had to reorder 11's fragments past both of these.
        let released = whole(&mut r, 13, b"d", t);
        assert_eq!(released, vec![b"c".to_vec(), b"d".to_vec()]);
        assert_eq!(r.stats.skipped, 1);
        assert!(r.take_idr_request(), "a dropped frame breaks prediction");
        assert!(!r.take_idr_request(), "the flag clears when taken");
    }

    #[test]
    fn the_decision_does_not_depend_on_the_clock() {
        // The same arrivals, spread over a second instead of an instant, must
        // produce exactly the same output. This is the property a timer-based
        // window could not offer, and the reason frame rate no longer matters.
        let mut fast = new();
        let mut slow = new();
        let t = Instant::now();

        for (i, r) in [&mut fast, &mut slow].into_iter().enumerate() {
            let step = if i == 0 {
                Duration::ZERO
            } else {
                Duration::from_millis(100)
            };
            whole(r, 10, b"a", t);
            whole(r, 12, b"c", t + step);
            whole(r, 13, b"d", t + step * 2);
        }

        assert_eq!(fast.stats.released, slow.stats.released);
        assert_eq!(fast.stats.skipped, slow.stats.skipped);
    }

    #[test]
    fn an_incomplete_frame_is_no_evidence_that_another_is_lost() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        assert!(whole(&mut r, 12, b"c", t).is_empty(), "11 is missing");

        // 13 arrives in pieces and never completes. Its fragments may well be
        // interleaved with 11's, so they say nothing about whether 11 is coming
        // and must not count toward writing it off.
        assert!(r.push(header(13, 0, 3), b"ddd", t).is_empty());
        assert!(r.push(header(13, 1, 3), b"eee", t).is_empty());
        assert_eq!(r.stats.skipped, 0, "11 is still being waited for");

        // 11 turns up after all.
        let released = whole(&mut r, 11, b"b", t);
        assert_eq!(released, vec![b"b".to_vec(), b"c".to_vec()]);
        assert_eq!(r.stats.skipped, 0);
    }

    #[test]
    fn a_frame_arriving_after_its_gap_was_written_off_is_discarded() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        whole(&mut r, 12, b"c", t);
        whole(&mut r, 13, b"d", t);

        // 11 finally shows up, long past useful. Releasing it now would hand the
        // decoder frames out of order.
        assert!(whole(&mut r, 11, b"b", t).is_empty());
        assert_eq!(r.stats.stale_fragments, 1);
        assert_eq!(r.stats.released, 3);
    }

    #[test]
    fn a_quiet_stream_with_a_gap_open_does_not_hold_frames_forever() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        // 11 is lost and the stream stops. One frame is waiting, which is not
        // enough to write 11 off, and no further frame is coming to make it so.
        assert!(whole(&mut r, 12, b"c", t).is_empty());
        assert!(r.tick(t + Duration::from_millis(100)).is_empty());

        // The backstop is the age at which a frame is declared gone, not a
        // playout deadline — coarse on purpose, and only ever reached here.
        let released = r.tick(t + Duration::from_millis(PARTIAL_TIMEOUT_MS + 1));
        assert_eq!(released, vec![b"c".to_vec()]);
        assert_eq!(r.stats.skipped, 1);
        assert!(r.take_idr_request());
    }

    #[test]
    fn multi_fragment_frames_reassemble_in_any_arrival_order() {
        let mut r = new();
        let t = Instant::now();

        assert!(r.push(header(1, 2, 3), b"ccc", t).is_empty());
        assert!(r.push(header(1, 0, 3), b"aaa", t).is_empty());
        let released = r.push(header(1, 1, 3), b"bbb", t);
        assert_eq!(released, vec![b"aaabbbccc".to_vec()]);
        assert_eq!(r.stats.released, 1);
    }

    #[test]
    fn duplicate_fragments_do_not_complete_a_frame_early() {
        let mut r = new();
        let t = Instant::now();

        assert!(r.push(header(1, 0, 3), b"aaa", t).is_empty());
        assert!(
            r.push(header(1, 0, 3), b"aaa", t).is_empty(),
            "a repeat must not be counted as progress"
        );
        assert!(r.push(header(1, 1, 3), b"bbb", t).is_empty());
        let released = r.push(header(1, 2, 3), b"ccc", t);
        assert_eq!(released, vec![b"aaabbbccc".to_vec()]);
        assert_eq!(r.stats.duplicate_fragments, 1);
    }

    #[test]
    fn a_frame_missing_a_fragment_forever_is_eventually_forgotten() {
        let mut r = new();
        let t = Instant::now();

        r.push(header(1, 0, 3), b"aaa", t);
        r.push(header(1, 1, 3), b"bbb", t);
        assert_eq!(r.stats.incomplete, 0);

        r.tick(t + Duration::from_millis(PARTIAL_TIMEOUT_MS + 1));
        assert_eq!(r.stats.incomplete, 1, "its fragments stop occupying memory");
    }

    #[test]
    fn sequence_wraparound_is_not_a_gap() {
        let mut r = new();
        let t = Instant::now();

        assert_eq!(whole(&mut r, 65534, b"a", t), vec![b"a".to_vec()]);
        assert_eq!(whole(&mut r, 65535, b"b", t), vec![b"b".to_vec()]);
        assert_eq!(whole(&mut r, 0, b"c", t), vec![b"c".to_vec()]);
        assert_eq!(whole(&mut r, 1, b"d", t), vec![b"d".to_vec()]);
        assert_eq!(r.stats.skipped, 0);
        assert!(!r.take_idr_request());
    }

    #[test]
    fn a_gap_across_the_wrap_counts_the_short_way_round() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 65534, b"a", t);
        whole(&mut r, 1, b"d", t);
        whole(&mut r, 2, b"e", t);

        // 65535 and 0 were passed over — two frames, not sixty-five thousand.
        assert_eq!(r.stats.skipped, 2);
    }

    #[test]
    fn the_first_frame_starts_the_sequence_wherever_it_lands() {
        let mut r = new();
        let t = Instant::now();

        // Joining a session already in flight: no gap, nothing was missed.
        assert_eq!(whole(&mut r, 9000, b"a", t), vec![b"a".to_vec()]);
        assert_eq!(r.stats.skipped, 0);
        assert!(!r.take_idr_request());
    }

    #[test]
    fn a_tolerance_below_two_is_clamped() {
        // Zero tolerance would write off a frame the instant anything overtook
        // it, turning ordinary path reordering into loss.
        let mut r = Reassembler::new("test", 0);
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        assert!(whole(&mut r, 12, b"c", t).is_empty());
        let released = whole(&mut r, 11, b"b", t);
        assert_eq!(released, vec![b"b".to_vec(), b"c".to_vec()]);
        assert_eq!(r.stats.skipped, 0);
    }

    #[test]
    fn a_keyframe_off_the_stream_is_ordered_like_any_other_frame() {
        let mut r = new();
        let t = Instant::now();

        assert_eq!(whole(&mut r, 10, b"a", t), vec![b"a".to_vec()]);
        assert_eq!(keyframe(&mut r, 11, b"K", t), vec![b"K".to_vec()]);
        assert_eq!(whole(&mut r, 12, b"c", t), vec![b"c".to_vec()]);
        assert_eq!(r.stats.reliable, 1);
        assert_eq!(r.stats.late_keyframes, 0);
        assert!(!r.take_idr_request());
    }

    #[test]
    fn a_keyframe_settles_a_gap_at_once() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        // 11 is lost for good. 12 is a keyframe, so there is nothing to wait
        // for: it does not depend on 11.
        let released = keyframe(&mut r, 12, b"K", t);
        assert_eq!(released, vec![b"K".to_vec()]);
        assert_eq!(r.stats.skipped, 1);
        assert!(
            !r.take_idr_request(),
            "the keyframe is the repair; asking for another wastes one"
        );
    }

    #[test]
    fn frames_older_than_a_keyframe_are_not_stranded_in_the_buffer() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        // 11 never arrives; 12 and 13 predict through it, so a keyframe at 14
        // makes both undecodable.
        whole(&mut r, 12, b"c", t);
        let released = keyframe(&mut r, 14, b"K", t);
        assert_eq!(released, vec![b"K".to_vec()]);
        assert!(
            r.ready.is_empty(),
            "12 was dropped, not left behind: {} still held",
            r.ready.len()
        );
    }

    #[test]
    fn a_keyframe_arriving_after_the_sequence_moved_past_it_is_still_released() {
        let mut r = new();
        let t = Instant::now();

        // The gap at 11 is written off, so 12 and 13 go through and a keyframe
        // is asked for. But one was already in flight on its stream.
        whole(&mut r, 10, b"a", t);
        whole(&mut r, 12, b"c", t);
        whole(&mut r, 13, b"d", t);
        assert!(r.take_idr_request());

        // Keyframe 11 finally arrives. A delta this late is rightly discarded,
        // but discarding this is what would leave the picture frozen.
        let released = keyframe(&mut r, 11, b"K", t);
        assert_eq!(released, vec![b"K".to_vec()]);
        assert_eq!(r.stats.late_keyframes, 1);
        assert_eq!(r.stats.stale_fragments, 0, "not stale, just late");
    }

    #[test]
    fn a_late_keyframe_does_not_rewind_the_sequence() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        whole(&mut r, 12, b"c", t);
        whole(&mut r, 13, b"d", t);
        keyframe(&mut r, 11, b"K", t);

        // 14 follows 13, which is where the sequence actually is. Rewinding to
        // the keyframe would have re-opened the closed gap and held 14 back.
        assert_eq!(whole(&mut r, 14, b"e", t), vec![b"e".to_vec()]);
    }

    #[test]
    fn a_reliable_frame_that_is_not_a_keyframe_gets_no_special_treatment() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        whole(&mut r, 12, b"c", t);
        whole(&mut r, 13, b"d", t);

        // Same lateness as the keyframe case, but nothing licenses releasing
        // this out of order — the decoder cannot start from it.
        assert!(r.push_whole(11, b"b".to_vec(), false, t).is_empty());
        assert_eq!(r.stats.stale_fragments, 1);
        assert_eq!(r.stats.late_keyframes, 0);
    }

    #[test]
    fn a_keyframe_supersedes_fragments_of_the_same_frame() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        // The keyframe started down the datagram path (a fallback send) and also
        // arrived whole on a stream. Whichever completes first wins; the other
        // must not linger as a partial.
        assert!(r.push(header(11, 0, 3), b"KKK", t).is_empty());
        assert_eq!(keyframe(&mut r, 11, b"K", t), vec![b"K".to_vec()]);

        r.tick(t + Duration::from_millis(PARTIAL_TIMEOUT_MS + 1));
        assert_eq!(
            r.stats.incomplete, 0,
            "the partial was dropped, not timed out"
        );
    }

    #[test]
    fn an_inbound_keyframe_holds_a_gap_open_however_many_frames_pass() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        // Its stream is accepted; the frame itself is still being retransmitted.
        r.note_keyframe_inbound(11);

        // Frames pile up well past the tolerance. None of them is evidence about
        // a frame QUIC has undertaken to deliver, so none of them writes it off.
        for seq in 12..20u16 {
            assert!(whole(&mut r, seq, b"x", t).is_empty());
        }
        assert!(r.tick(t + Duration::from_secs(5)).is_empty());
        assert_eq!(r.stats.skipped, 0);

        // The retransmission lands. Everything behind it follows, in order, so
        // every one of those frames decodes.
        r.note_keyframe_settled(11);
        let released = keyframe(&mut r, 11, b"K", t);
        assert_eq!(released.len(), 9, "the keyframe and the eight behind it");
        assert_eq!(released[0], b"K".to_vec());
        assert_eq!(r.stats.skipped, 0);
        assert_eq!(
            r.stats.late_keyframes, 0,
            "late on the wire, not out of order"
        );
        assert!(!r.take_idr_request());
    }

    #[test]
    fn no_deadline_is_reported_while_a_stream_is_bringing_the_frame() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        whole(&mut r, 12, b"c", t);
        assert_eq!(
            r.next_deadline(),
            Some(t + Duration::from_millis(PARTIAL_TIMEOUT_MS)),
            "the liveness backstop, and nothing finer"
        );

        // Waiting on a definite event, so there is no deadline to report. A
        // stale one here would be a deadline a tick cannot clear — the caller
        // would wake, release nothing, and wake again immediately.
        r.note_keyframe_inbound(11);
        assert_eq!(r.next_deadline(), None);

        r.note_keyframe_settled(11);
        assert_eq!(
            r.next_deadline(),
            Some(t + Duration::from_millis(PARTIAL_TIMEOUT_MS))
        );
    }

    #[test]
    fn an_inbound_keyframe_behind_the_gap_does_not_hold_it() {
        let mut r = new();
        let t = Instant::now();

        // A keyframe stream for 5 is still open, but the sequence is long past
        // it. It cannot repair a gap at 11, so it is no reason to wait for one.
        whole(&mut r, 10, b"a", t);
        r.note_keyframe_inbound(5);

        whole(&mut r, 12, b"c", t);
        let released = whole(&mut r, 13, b"d", t);
        assert_eq!(released, vec![b"c".to_vec(), b"d".to_vec()]);
        assert_eq!(r.stats.skipped, 1);
    }

    #[test]
    fn a_failed_keyframe_stream_releases_the_gap_at_once() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        r.note_keyframe_inbound(11);
        assert!(whole(&mut r, 12, b"c", t).is_empty());
        assert!(
            whole(&mut r, 13, b"d", t).is_empty(),
            "waiting on the stream"
        );

        // The stream is reset: the frame is not coming after all. There is
        // nothing left to wait for and nothing to time out — the evidence for
        // writing 11 off was already in hand.
        r.note_keyframe_settled(11);
        let released = r.tick(t);
        assert_eq!(released, vec![b"c".to_vec(), b"d".to_vec()]);
        assert_eq!(r.stats.skipped, 1);
        assert!(r.take_idr_request());
    }

    #[test]
    fn an_inbound_keyframe_adds_no_delay_when_nothing_is_missing() {
        let mut r = new();
        let t = Instant::now();

        // A keyframe stream is open throughout. It licenses waiting on a gap,
        // and there is no gap, so it changes nothing at all.
        r.note_keyframe_inbound(50);

        assert_eq!(whole(&mut r, 10, b"a", t), vec![b"a".to_vec()]);
        assert_eq!(whole(&mut r, 11, b"b", t), vec![b"b".to_vec()]);
        assert_eq!(r.next_deadline(), None, "no gap, so nothing is waiting");

        // And reordering inside the tolerance still costs nothing either.
        assert!(whole(&mut r, 13, b"d", t).is_empty());
        assert_eq!(
            whole(&mut r, 12, b"c", t),
            vec![b"c".to_vec(), b"d".to_vec()]
        );
        assert_eq!(r.stats.skipped, 0);
    }

    #[test]
    fn overlapping_keyframe_streams_are_tracked_by_sequence() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 10, b"a", t);
        r.note_keyframe_inbound(11);
        r.note_keyframe_inbound(30);
        whole(&mut r, 12, b"c", t);
        whole(&mut r, 13, b"d", t);

        // The later stream resolving must not cancel the earlier one's hold.
        r.note_keyframe_settled(30);
        assert!(r.tick(t).is_empty(), "11 is still on its way");

        r.note_keyframe_settled(11);
        assert_eq!(r.tick(t), vec![b"c".to_vec(), b"d".to_vec()]);
    }

    #[test]
    fn the_buffer_is_bounded_even_while_waiting_for_a_keyframe() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 0, b"a", t);
        // A keyframe stream that never resolves must not let the buffer grow
        // without limit. Memory is the one bound nothing overrides.
        r.note_keyframe_inbound(1);
        for seq in 2..300u16 {
            whole(&mut r, seq, b"x", t);
        }
        assert!(
            r.ready.len() <= MAX_READY_FRAMES,
            "held {} frames, cap is {MAX_READY_FRAMES}",
            r.ready.len()
        );
    }

    #[test]
    fn a_runaway_sender_cannot_grow_the_buffer_without_bound() {
        let mut r = new();
        let t = Instant::now();

        whole(&mut r, 0, b"a", t);
        for seq in 2..200u16 {
            whole(&mut r, seq, b"x", t);
        }
        assert!(
            r.ready.len() <= MAX_READY_FRAMES,
            "held {} frames, cap is {MAX_READY_FRAMES}",
            r.ready.len()
        );
    }
}

#[cfg(test)]
mod released_bytes_tests {
    use super::*;

    fn header(seq: u16, index: u16, total: u16) -> DatagramHeader {
        DatagramHeader {
            kind: 0,
            seq,
            index,
            total,
        }
    }

    /// Goodput is what reached the decoder, not what reached the host.
    #[test]
    fn only_completed_frames_are_counted() {
        let mut r = Reassembler::new("video", DEFAULT_REORDER_TOLERANCE);
        let now = Instant::now();

        // One whole frame of 40 bytes, in two fragments.
        r.push(header(0, 0, 2), &[0u8; 20], now);
        let out = r.push(header(0, 1, 2), &[0u8; 20], now);
        assert_eq!(out.len(), 1);
        assert_eq!(r.stats.released_bytes, 40);

        // A frame that starts and never finishes contributes nothing, which is
        // the whole point: it cost the path bandwidth and produced no picture,
        // so counting it would tell a controller the link is carrying more than
        // it is.
        r.push(header(1, 0, 2), &[0u8; 20], now);
        assert_eq!(r.stats.released_bytes, 40);
    }

    #[test]
    fn a_keyframe_arriving_late_still_counts_what_it_delivered() {
        // Keyframes come off their own stream and can be released out of order.
        // They are frames the decoder used, so their bytes are goodput too.
        let mut r = Reassembler::new("video", DEFAULT_REORDER_TOLERANCE);
        let now = Instant::now();
        let body = vec![7u8; 100];
        let out = r.push_whole(5, body, true, now);
        assert!(!out.is_empty());
        assert_eq!(r.stats.released_bytes, 100);
    }
}
