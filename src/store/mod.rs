//! Message stores: what a session must keep to survive a restart and answer a ResendRequest —
//! both sequence numbers and every message it sent (design: `v1.2` D1–D5).

mod memory;

use crate::errors::StoreError;
use chrono::{DateTime, Utc};
pub use memory::MemoryStore;

/// One session's persistent state: the next sender / target sequence numbers and the sent
/// messages, as wire strings (exactly what the counterparty received, header/9/10 final).
///
/// One instance per session, owned by the session as `Box<dyn MessageStore>` and called under
/// its lock — hence `&mut self` writes and `Send` (not `Sync`). Implement it in your own crate
/// to plug in a different backend.
///
/// **Durability contract:** a write returning `Ok` means the change is as durable as this store
/// promises (memory: process lifetime; file: OS page cache, or disk with fsync on). The trait is
/// synchronous in signature only — it says nothing about cost. Any `Err` is session-fatal: the
/// session logs out and disconnects, because a session that can't record what it sent can't
/// honour a resend.
///
/// The store is deliberately dumb: it doesn't validate sequence numbers or interpret FIX range
/// conventions (`EndSeqNo` = 0) — that is the session's job.
pub trait MessageStore: Send {
    /// Stores `msg` under `seq`, replacing any message already there (the later write wins: after
    /// a crash between `set` and `incr_next_sender`, the number is reused for the next message,
    /// which never went out). Does not touch the sequence numbers.
    fn set(&mut self, seq: u32, msg: &str) -> Result<(), StoreError>;

    /// The stored messages with `begin <= seq <= end`, ascending by seq. Missing seqs are
    /// skipped (the caller finds gaps from the returned seqs); `begin > end` is an empty result.
    fn get(&self, begin: u32, end: u32) -> Result<Vec<(u32, String)>, StoreError>;

    /// The MsgSeqNum(34) to stamp on the next outbound message. Infallible: served from memory.
    fn next_sender(&self) -> u32;

    /// The MsgSeqNum(34) expected on the next inbound message. Infallible: served from memory.
    fn next_target(&self) -> u32;

    /// Any value is accepted (no validation); stored messages are left alone.
    fn set_next_sender(&mut self, seq: u32) -> Result<(), StoreError>;

    /// Any value is accepted (no validation); stored messages are left alone.
    fn set_next_target(&mut self, seq: u32) -> Result<(), StoreError>;

    /// Adds one. At `u32::MAX` → `StoreError::SeqNumExhausted` and the number is unchanged (no
    /// wrap: QFJ's `int + 1` silently goes negative).
    fn incr_next_sender(&mut self) -> Result<(), StoreError>;

    /// Adds one. At `u32::MAX` → `StoreError::SeqNumExhausted` and the number is unchanged.
    fn incr_next_target(&mut self) -> Result<(), StoreError>;

    /// When the store was created or last reset; compared against the session schedule to decide
    /// whether a restarted session is still in the same session window.
    fn creation_time(&self) -> DateTime<Utc>;

    /// Starts over: no messages, both sequence numbers 1, creation time `now`.
    fn reset(&mut self, now: DateTime<Utc>) -> Result<(), StoreError>;

    /// Persist an outbound message and consume its number — the session's single call before
    /// sending. The default (two writes) is crash-safe for built-in stores: a crash between them
    /// leaves the number unconsumed and the next message overwrites the record. A transactional
    /// store (e.g. a database) should override it to do both atomically.
    fn set_and_incr_next_sender(&mut self, seq: u32, msg: &str) -> Result<(), StoreError> {
        self.set(seq, msg)?;
        self.incr_next_sender()
    }
}
