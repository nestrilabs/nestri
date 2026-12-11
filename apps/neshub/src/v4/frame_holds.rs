//! Who still reads each compositor frame a host has in flight.
//!
//! nescope exports a committed buffer and holds it until the hub acknowledges
//! the frame, so one ack must be sent when the frame has no reader left — and
//! never before. With the encode running on a worker thread, the host no
//! longer knows that moment when the frame arrives: each session reports
//! `EncodeQueued` when its worker took the frame and `EncodeReleased` when that
//! worker finished with it (encoded, failed, replaced or stopped).
//!
//! This module is that bookkeeping only: one entry per `(window, seq)` and the
//! clients still holding it. The host owns the store release and the ack.
//!
//! # The rules the type enforces
//!
//! - A release removes **one** holder, the one it names. A duplicate release,
//!   or one naming a client that never held the frame, changes nothing and is
//!   reported as such — a refusal path and a late completion both produce
//!   releases the tracker never counted in, and neither may underflow.
//! - The entry disappears with its last holder, so `Last` can be acked exactly
//!   once: a second release for the same frame answers [`Released::Unknown`].
//! - A frame with no holders at all (`begin` then nothing) is free
//!   immediately: `is_free` is what tells the host to ack a frame no session
//!   took. [`FrameHolds::take_free`] is the same rule at shutdown: it gives up
//!   every frame no reader still holds and leaves the rest, because a holder
//!   that outlived the shutdown may still be reading that buffer.

use std::collections::{BTreeMap, BTreeSet};

use nesprotocol::v4::ids::{ClientId, WindowId};

/// What one release did to a frame's holder set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Released {
    /// No entry for this frame: it was never begun, or it is already finished.
    Unknown,
    /// The frame is tracked, but `client` was not one of its holders.
    NotHolding,
    /// That holder is gone; the frame still has other readers.
    StillHeld,
    /// That was the last holder. The entry is gone and the frame is free.
    Last,
}

impl Released {
    /// Whether this release names a frame the tracker did not count in.
    ///
    /// Both answers mean the release changed nothing: a frame that was already
    /// acked, or a holder that was never recorded (a refused submit reports a
    /// release without ever reporting the queue).
    pub fn is_stale(self) -> bool {
        matches!(self, Self::Unknown | Self::NotHolding)
    }
}

/// The compositor frames this host still holds, and who is reading each.
///
/// One entry per `(window, seq)`: the export ring keeps several sequences of
/// one window in flight at once, so a per-window slot would confuse one
/// buffer's ack with another's.
#[derive(Debug, Default)]
pub struct FrameHolds {
    holders: BTreeMap<(WindowId, u32), BTreeSet<ClientId>>,
}

impl FrameHolds {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `(window, seq)` as a frame this host holds.
    ///
    /// Idempotent: a repeat for a frame that already has holders keeps them.
    /// The compositor never reuses a sequence, and an event that names one it
    /// already exported is the same frame, not a new one whose readers would
    /// have to be counted again.
    pub fn begin(&mut self, window: WindowId, seq: u32) {
        self.holders.entry((window, seq)).or_default();
    }

    /// Record that `client` now reads `(window, seq)`.
    ///
    /// Returns whether the frame is tracked. A queue for a frame this host has
    /// already finished is not an error — the session layer may report a
    /// submission whose ack was decided by another path — but it must not
    /// create an entry, or the frame would be acked twice.
    pub fn hold(&mut self, window: WindowId, seq: u32, client: ClientId) -> bool {
        match self.holders.get_mut(&(window, seq)) {
            Some(holders) => {
                holders.insert(client);
                true
            }
            None => false,
        }
    }

    /// Remove exactly `client`'s hold on `(window, seq)`.
    pub fn release(&mut self, window: WindowId, seq: u32, client: ClientId) -> Released {
        let key = (window, seq);
        let Some(holders) = self.holders.get_mut(&key) else {
            return Released::Unknown;
        };
        if !holders.remove(&client) {
            return Released::NotHolding;
        }
        if holders.is_empty() {
            self.holders.remove(&key);
            Released::Last
        } else {
            Released::StillHeld
        }
    }

    /// Whether `(window, seq)` is tracked with no holder left.
    ///
    /// False for a frame the host is not tracking, which is how the frame path
    /// tells "every session deferred this frame" from "still reading it".
    pub fn is_free(&self, window: WindowId, seq: u32) -> bool {
        self.holders
            .get(&(window, seq))
            .is_some_and(BTreeSet::is_empty)
    }

    /// Forget `(window, seq)`, whatever holders it still had.
    ///
    /// Returns whether it was tracked. The caller acks it: a frame given up
    /// with its readers is a frame the compositor must get back exactly once.
    pub fn finish(&mut self, window: WindowId, seq: u32) -> bool {
        self.holders.remove(&(window, seq)).is_some()
    }

    /// Forget every frame of `window`, returning their sequences in order.
    ///
    /// Used when the window closes, changes source or loses its producer: no
    /// reader can finish with a frame whose window is gone, and the compositor
    /// must be told about each one.
    pub fn take_window(&mut self, window: WindowId) -> Vec<u32> {
        let sequences: Vec<u32> = self
            .holders
            .range((window, 0)..=(window, u32::MAX))
            .map(|((_, seq), _)| *seq)
            .collect();
        for seq in &sequences {
            self.holders.remove(&(window, *seq));
        }
        sequences
    }

    /// Forget every frame no reader still holds, returning their sequences.
    ///
    /// Used at shutdown: a frame whose readers are all known done can be
    /// acknowledged, and one that still has a holder must not be — the host
    /// may have abandoned the worker that holds it, and acknowledging a buffer
    /// an encoder is still reading would let the producer reuse it.
    pub fn take_free(&mut self) -> Vec<(WindowId, u32)> {
        let mut free = Vec::new();
        self.holders.retain(|key, holders| {
            if holders.is_empty() {
                free.push(*key);
                false
            } else {
                true
            }
        });
        free
    }

    /// Forget every frame, returning them in `(window, seq)` order.
    ///
    /// Used when the compositor that exported them restarts: its sequences
    /// start again at 1, so nothing may survive that boundary. Every session
    /// on those windows has been closed first, so no worker is still reading
    /// a frame this returns.
    pub fn take_all(&mut self) -> Vec<(WindowId, u32)> {
        std::mem::take(&mut self.holders)
            .into_keys()
            .collect::<Vec<_>>()
    }

    /// How many frames are tracked, with or without holders.
    pub fn len(&self) -> usize {
        self.holders.len()
    }

    /// Whether no frame is tracked.
    ///
    /// Pairs with [`Self::len`]; a caller that only needs "is anything held"
    /// reads this rather than a count.
    #[allow(dead_code)] // Read by the tracker's tests; the host uses `len`.
    pub fn is_empty(&self) -> bool {
        self.holders.is_empty()
    }

    /// How many clients still hold `(window, seq)`.
    ///
    /// `None` for a frame the host is not tracking; a test uses it to prove a
    /// refused submit created no phantom holder.
    pub fn holders(&self, window: WindowId, seq: u32) -> Option<usize> {
        self.holders.get(&(window, seq)).map(BTreeSet::len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: WindowId = 3;
    const SEQ: u32 = 11;

    /// One frame, two sessions: it is free only after both release it, and the
    /// first release reports that the other is still reading.
    #[test]
    fn the_last_holder_is_what_frees_a_frame() {
        let mut holds = FrameHolds::new();
        holds.begin(WINDOW, SEQ);
        assert!(holds.hold(WINDOW, SEQ, 1));
        assert!(holds.hold(WINDOW, SEQ, 2));
        assert_eq!(holds.holders(WINDOW, SEQ), Some(2));
        assert!(!holds.is_free(WINDOW, SEQ), "two readers, still held");

        assert_eq!(holds.release(WINDOW, SEQ, 1), Released::StillHeld);
        assert!(!holds.is_free(WINDOW, SEQ), "one reader is still working");
        assert_eq!(holds.release(WINDOW, SEQ, 2), Released::Last);
        assert_eq!(
            holds.holders(WINDOW, SEQ),
            None,
            "the last release removed the entry"
        );
        assert_eq!(
            holds.release(WINDOW, SEQ, 2),
            Released::Unknown,
            "a duplicate release cannot free the frame twice"
        );
    }

    /// A frame no session took is free as soon as it is registered.
    #[test]
    fn a_frame_with_no_holders_is_free_at_once() {
        let mut holds = FrameHolds::new();
        holds.begin(WINDOW, SEQ);
        assert!(holds.is_free(WINDOW, SEQ));
        assert!(
            !holds.is_free(WINDOW + 1, SEQ),
            "another window is untracked"
        );
        assert!(holds.finish(WINDOW, SEQ), "the free frame is finished");
        assert!(!holds.finish(WINDOW, SEQ), "and cannot be finished twice");
    }

    /// A release naming a client that never held the frame is ignored: the
    /// refused-submit path reports one and must not free a frame another
    /// client is reading.
    #[test]
    fn a_release_from_a_client_that_never_held_the_frame_changes_nothing() {
        let mut holds = FrameHolds::new();
        holds.begin(WINDOW, SEQ);
        assert!(holds.hold(WINDOW, SEQ, 1));

        assert_eq!(holds.release(WINDOW, SEQ, 2), Released::NotHolding);
        assert_eq!(
            holds.holders(WINDOW, SEQ),
            Some(1),
            "the real holder is untouched"
        );
        assert_eq!(holds.release(WINDOW, SEQ, 1), Released::Last);
    }

    /// Sequences of one window are separate frames: releasing one leaves the
    /// other, exactly as the export ring requires.
    #[test]
    fn sequences_of_one_window_are_tracked_apart() {
        let mut holds = FrameHolds::new();
        holds.begin(WINDOW, 1);
        holds.begin(WINDOW, 2);
        assert!(holds.hold(WINDOW, 1, 1));
        assert!(holds.hold(WINDOW, 2, 1));

        assert_eq!(holds.release(WINDOW, 1, 1), Released::Last);
        assert_eq!(holds.holders(WINDOW, 2), Some(1));
        assert!(!holds.is_free(WINDOW, 2));
    }

    /// A repeat of `begin` for a live frame keeps its holders; closing a
    /// window or the whole tracker returns every sequence once.
    #[test]
    fn a_repeat_begin_keeps_holders_and_window_and_all_takes_return_each_once() {
        let mut holds = FrameHolds::new();
        holds.begin(WINDOW, 1);
        assert!(holds.hold(WINDOW, 1, 7));
        holds.begin(WINDOW, 1);
        assert_eq!(
            holds.holders(WINDOW, 1),
            Some(1),
            "a repeated begin does not forget the reader"
        );

        holds.begin(WINDOW, 2);
        holds.begin(WINDOW + 1, 1);
        assert_eq!(holds.take_window(WINDOW), vec![1, 2]);
        assert_eq!(holds.len(), 1, "the other window is untouched");

        assert_eq!(holds.take_all(), vec![(WINDOW + 1, 1)]);
        assert!(holds.is_empty());
        assert!(holds.take_all().is_empty());
    }

    /// A hold for an untracked frame is refused, so a late queue cannot
    /// resurrect a frame the host already acknowledged.
    #[test]
    fn a_hold_for_an_untracked_frame_is_refused() {
        let mut holds = FrameHolds::new();
        assert!(!holds.hold(WINDOW, SEQ, 1));
        assert!(holds.is_empty());
        assert_eq!(holds.release(WINDOW, SEQ, 1), Released::Unknown);
        assert!(holds.release(WINDOW, SEQ, 1).is_stale());
    }

    /// Shutdown acknowledges only the frames whose readers are done: a frame a
    /// reader still holds stays tracked, because acknowledging it could hand
    /// its pixels to a new frame while an encoder is still reading them.
    #[test]
    fn take_free_returns_only_frames_no_reader_holds() {
        let mut holds = FrameHolds::new();
        holds.begin(WINDOW, 1);
        holds.begin(WINDOW, 2);
        assert!(holds.hold(WINDOW, 2, 1));
        holds.begin(WINDOW + 1, 3);

        assert_eq!(
            holds.take_free(),
            vec![(WINDOW, 1), (WINDOW + 1, 3)],
            "the frames with no holder are given up in key order"
        );
        assert_eq!(
            holds.holders(WINDOW, 2),
            Some(1),
            "the frame a reader still holds is untouched"
        );
        assert_eq!(
            holds.take_all(),
            vec![(WINDOW, 2)],
            "the held frame is only forgotten when the reader is"
        );
        assert!(holds.is_empty());
        assert!(holds.take_free().is_empty());
    }
}
