use crate::errors::StoreError;
use crate::store::MessageStore;
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

/// A [`MessageStore`] that lives only as long as the process: nothing survives a restart, so a
/// restarted session starts again at sequence number 1. For tests, and for sessions that don't
/// need recovery. `BTreeMap` keeps messages ordered by seq, so `get` is a range scan.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    /// Sent messages by MsgSeqNum(34), as wire strings. Ordered, so a resend range is one
    /// `range` call and comes back ascending; gaps are simply absent keys.
    seq_msg_map: BTreeMap<u32, String>,
    /// Next outbound MsgSeqNum — what `next_sender` returns.
    sender_seq: u32,
    /// Next expected inbound MsgSeqNum — what `next_target` returns.
    target_seq: u32,
    /// Set by `new` / `reset`; the caller's clock, never read here.
    creation_time: DateTime<Utc>,
}

impl MemoryStore {
    /// An empty store: both sequence numbers 1, created at `now` (the caller supplies the time —
    /// stores never read the clock).
    pub fn new(now: DateTime<Utc>) -> Self {
        Self {
            seq_msg_map: BTreeMap::new(),
            sender_seq: 1,
            target_seq: 1,
            creation_time: now,
        }
    }
}

// Behaviour is documented on the trait; comments here cover only what this implementation adds.
// Nothing here can fail with Io/Corrupt — every write is `Ok` except an `incr_*` at u32::MAX.
impl MessageStore for MemoryStore {
    fn set(&mut self, seq: u32, msg: &str) -> Result<(), StoreError> {
        // `insert` replaces an existing entry — the trait's "later write wins".
        self.seq_msg_map.insert(seq, String::from(msg));
        Ok(())
    }

    fn get(&self, begin: u32, end: u32) -> Result<Vec<(u32, String)>, StoreError> {
        // Required, not just a shortcut: `BTreeMap::range` panics when start > end, and a
        // panic here would poison the session's Mutex.
        if begin > end {
            return Ok(Vec::new());
        }
        // Inclusive range (`..=`) so `end = u32::MAX` needs no `end + 1` that would overflow.
        // Owned copies: the caller re-parses and edits them for a resend; the store keeps its own.
        let range_result = self
            .seq_msg_map
            .range(begin..=end)
            .map(|(seq, msg)| (*seq, String::from(msg)))
            .collect::<Vec<(u32, String)>>();
        Ok(range_result)
    }

    fn next_sender(&self) -> u32 {
        self.sender_seq
    }

    fn next_target(&self) -> u32 {
        self.target_seq
    }

    fn set_next_sender(&mut self, seq: u32) -> Result<(), StoreError> {
        self.sender_seq = seq;
        Ok(())
    }

    fn set_next_target(&mut self, seq: u32) -> Result<(), StoreError> {
        self.target_seq = seq;
        Ok(())
    }

    // `checked_add` + `?`: on overflow we return before the assignment, so the number stays at
    // u32::MAX instead of wrapping to 0 (release) or panicking (debug). Note the result must be
    // assigned back — `checked_add` returns the new value, it doesn't modify the field.
    fn incr_next_sender(&mut self) -> Result<(), StoreError> {
        self.sender_seq = self.sender_seq.checked_add(1).ok_or(StoreError::SeqNumExhausted)?;
        Ok(())
    }

    // Same overflow handling as `incr_next_sender`.
    fn incr_next_target(&mut self) -> Result<(), StoreError> {
        self.target_seq = self.target_seq.checked_add(1).ok_or(StoreError::SeqNumExhausted)?;
        Ok(())
    }

    fn creation_time(&self) -> DateTime<Utc> {
        self.creation_time
    }

    fn reset(&mut self, now: DateTime<Utc>) -> Result<(), StoreError> {
        self.seq_msg_map.clear();
        self.sender_seq = 1;
        self.target_seq = 1;
        self.creation_time = now;
        Ok(())
    }
}

#[cfg(test)]
mod memory_store_tests {
    // Partitions (each test names its class):
    // - fresh store: seqs, contents, creation time
    // - get: empty store / single seq present+absent / inclusive bounds / gaps / insertion order
    //   / begin > end / bounds at 0 and u32::MAX
    // - set: new seq / existing seq (later wins)
    // - independence: messages vs seq numbers, sender vs target
    // - incr: normal / just below MAX / at MAX (error, unchanged)
    // - set_and_incr_next_sender (trait default, via dyn): normal / at MAX
    // - reset: clears everything, new creation time, store usable afterwards
    use super::MemoryStore;
    use crate::errors::StoreError;
    use crate::store::MessageStore;
    use assert_matches::assert_matches;
    use chrono::{DateTime, TimeZone, Utc};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 5, 8, 0, 0).unwrap()
    }

    fn t1() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 6, 8, 0, 0).unwrap()
    }

    /// Store holding "m2", "m3", "m5", "m8" (gaps at 1, 4, 6, 7), inserted out of order.
    fn store_with_gaps() -> MemoryStore {
        let mut s = MemoryStore::new(t0());
        for seq in [5, 2, 8, 3] {
            s.set(seq, &format!("m{seq}")).unwrap();
        }
        s
    }

    fn seqs(v: &[(u32, String)]) -> Vec<u32> {
        v.iter().map(|(seq, _)| *seq).collect()
    }

    // ---- fresh store ----

    #[test]
    fn new_store_starts_at_one_empty_with_given_creation_time() {
        let s = MemoryStore::new(t0());
        assert_eq!(s.next_sender(), 1);
        assert_eq!(s.next_target(), 1);
        assert_eq!(s.creation_time(), t0());
        assert!(s.get(0, u32::MAX).unwrap().is_empty());
    }

    // ---- get ----

    #[test]
    fn get_single_seq_present_returns_that_message() {
        let s = store_with_gaps();
        assert_eq!(s.get(3, 3).unwrap(), vec![(3, "m3".to_string())]);
    }

    #[test]
    fn get_single_seq_absent_returns_empty() {
        let s = store_with_gaps();
        assert!(s.get(4, 4).unwrap().is_empty());
    }

    #[test]
    fn get_is_inclusive_at_both_ends_and_excludes_neighbours() {
        // 2 and 8 are stored, so both bounds are hits; 5 sits inside.
        let s = store_with_gaps();
        assert_eq!(seqs(&s.get(2, 8).unwrap()), vec![2, 3, 5, 8]);
        // Shrinking either bound by one drops exactly that end.
        assert_eq!(seqs(&s.get(3, 7).unwrap()), vec![3, 5]);
    }

    #[test]
    fn get_skips_gaps_and_returns_ascending_regardless_of_insertion_order() {
        let s = store_with_gaps();
        assert_eq!(
            s.get(1, 10).unwrap(),
            vec![
                (2, "m2".to_string()),
                (3, "m3".to_string()),
                (5, "m5".to_string()),
                (8, "m8".to_string()),
            ]
        );
    }

    #[test]
    fn get_range_entirely_inside_a_gap_or_past_the_end_is_empty() {
        let s = store_with_gaps();
        assert!(s.get(6, 7).unwrap().is_empty());
        assert!(s.get(9, 100).unwrap().is_empty());
    }

    #[test]
    fn get_begin_greater_than_end_is_empty_not_a_panic() {
        // BTreeMap::range panics when start > end; the store must guard it. A backwards
        // ResendRequest range is the session's to interpret, not a store crash.
        let s = store_with_gaps();
        assert!(s.get(8, 2).unwrap().is_empty());
    }

    #[test]
    fn get_end_zero_has_no_infinity_meaning() {
        // EndSeqNo=0 means "to the end" on the wire; the session resolves that before calling.
        // To the store, (1, 0) is just begin > end.
        let s = store_with_gaps();
        assert!(s.get(1, 0).unwrap().is_empty());
    }

    #[test]
    fn get_with_bounds_at_zero_and_u32_max_returns_everything() {
        let mut s = store_with_gaps();
        s.set(u32::MAX, "last").unwrap();
        let got = s.get(0, u32::MAX).unwrap();
        assert_eq!(seqs(&got), vec![2, 3, 5, 8, u32::MAX]);
        assert_eq!(s.get(u32::MAX, u32::MAX).unwrap(), vec![(u32::MAX, "last".to_string())]);
    }

    // ---- set ----

    #[test]
    fn set_existing_seq_overwrites_later_write_wins() {
        // D5a crash case: a message saved but whose number was never consumed is replaced by
        // the next message stamped with that number.
        let mut s = MemoryStore::new(t0());
        s.set(4, "first").unwrap();
        s.set(4, "second").unwrap();
        assert_eq!(s.get(1, 10).unwrap(), vec![(4, "second".to_string())]);
    }

    // ---- independence of messages and seq numbers ----

    #[test]
    fn set_does_not_change_sequence_numbers() {
        let mut s = MemoryStore::new(t0());
        s.set(7, "m7").unwrap();
        assert_eq!(s.next_sender(), 1);
        assert_eq!(s.next_target(), 1);
    }

    #[test]
    fn lowering_next_sender_keeps_stored_messages() {
        let mut s = store_with_gaps();
        s.set_next_sender(9).unwrap();
        s.set_next_sender(1).unwrap();
        assert_eq!(seqs(&s.get(1, 10).unwrap()), vec![2, 3, 5, 8]);
    }

    #[test]
    fn set_next_accepts_any_value_without_validation() {
        // Including 0 and MAX: validating NewSeqNo etc. is the session's job (D9).
        let mut s = MemoryStore::new(t0());
        s.set_next_sender(0).unwrap();
        s.set_next_target(u32::MAX).unwrap();
        assert_eq!(s.next_sender(), 0);
        assert_eq!(s.next_target(), u32::MAX);
    }

    #[test]
    fn sender_and_target_move_independently() {
        let mut s = MemoryStore::new(t0());
        s.incr_next_sender().unwrap();
        s.incr_next_sender().unwrap();
        assert_eq!((s.next_sender(), s.next_target()), (3, 1));
        s.incr_next_target().unwrap();
        assert_eq!((s.next_sender(), s.next_target()), (3, 2));
        s.set_next_target(40).unwrap();
        assert_eq!((s.next_sender(), s.next_target()), (3, 40));
        s.set_next_sender(10).unwrap();
        assert_eq!((s.next_sender(), s.next_target()), (10, 40));
    }

    // ---- incr ----

    #[test]
    fn incr_continues_from_a_set_value() {
        let mut s = MemoryStore::new(t0());
        s.set_next_sender(100).unwrap();
        s.set_next_target(200).unwrap();
        s.incr_next_sender().unwrap();
        s.incr_next_target().unwrap();
        assert_eq!((s.next_sender(), s.next_target()), (101, 201));
    }

    #[test]
    fn incr_just_below_max_reaches_max() {
        let mut s = MemoryStore::new(t0());
        s.set_next_sender(u32::MAX - 1).unwrap();
        s.set_next_target(u32::MAX - 1).unwrap();
        s.incr_next_sender().unwrap();
        s.incr_next_target().unwrap();
        assert_eq!((s.next_sender(), s.next_target()), (u32::MAX, u32::MAX));
    }

    #[test]
    fn incr_next_sender_at_max_is_exhausted_and_unchanged() {
        let mut s = MemoryStore::new(t0());
        s.set_next_sender(u32::MAX).unwrap();
        assert_matches!(s.incr_next_sender(), Err(StoreError::SeqNumExhausted));
        assert_eq!(s.next_sender(), u32::MAX); // no wrap to 0
        assert_eq!(s.next_target(), 1);
    }

    #[test]
    fn incr_next_target_at_max_is_exhausted_and_unchanged() {
        let mut s = MemoryStore::new(t0());
        s.set_next_target(u32::MAX).unwrap();
        assert_matches!(s.incr_next_target(), Err(StoreError::SeqNumExhausted));
        assert_eq!(s.next_target(), u32::MAX);
        assert_eq!(s.next_sender(), 1);
    }

    // ---- set_and_incr_next_sender (trait default) — driven through dyn, as the session will ----

    #[test]
    fn set_and_incr_stores_message_and_consumes_number() {
        let mut s: Box<dyn MessageStore> = Box::new(MemoryStore::new(t0()));
        let seq = s.next_sender();
        s.set_and_incr_next_sender(seq, "m1").unwrap();
        let seq = s.next_sender();
        s.set_and_incr_next_sender(seq, "m2").unwrap();
        assert_eq!(s.next_sender(), 3);
        assert_eq!(s.get(1, 2).unwrap(), vec![(1, "m1".to_string()), (2, "m2".to_string())]);
        assert_eq!(s.next_target(), 1);
    }

    #[test]
    fn set_and_incr_at_max_stores_message_but_reports_exhausted() {
        // set runs first, so the record is written; the number is not consumed. The session
        // treats the Err as fatal and never sends, so the stored record is harmless (D5a).
        let mut s: Box<dyn MessageStore> = Box::new(MemoryStore::new(t0()));
        s.set_next_sender(u32::MAX).unwrap();
        assert_matches!(
            s.set_and_incr_next_sender(u32::MAX, "last"),
            Err(StoreError::SeqNumExhausted)
        );
        assert_eq!(s.next_sender(), u32::MAX);
        assert_eq!(s.get(u32::MAX, u32::MAX).unwrap(), vec![(u32::MAX, "last".to_string())]);
    }

    // ---- reset ----

    #[test]
    fn reset_clears_messages_seqs_and_sets_creation_time() {
        let mut s = store_with_gaps();
        s.set_next_sender(9).unwrap();
        s.set_next_target(42).unwrap();
        s.reset(t1()).unwrap();
        assert_eq!(s.next_sender(), 1);
        assert_eq!(s.next_target(), 1);
        assert_eq!(s.creation_time(), t1());
        assert!(s.get(0, u32::MAX).unwrap().is_empty());
    }

    #[test]
    fn store_is_usable_after_reset() {
        let mut s = store_with_gaps();
        s.reset(t1()).unwrap();
        s.set_and_incr_next_sender(1, "fresh").unwrap();
        assert_eq!(s.next_sender(), 2);
        assert_eq!(s.get(1, 10).unwrap(), vec![(1, "fresh".to_string())]);
    }

    // ---- trait object bounds ----

    #[test]
    fn boxed_store_is_send() {
        // Sessions live in Arc<Mutex<Session>> shared across threads, so the boxed store must
        // be Send. Compile-time check.
        fn assert_send<T: Send>() {}
        assert_send::<Box<dyn MessageStore>>();
    }
}
