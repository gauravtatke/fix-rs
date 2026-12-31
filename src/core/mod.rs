//! Version-neutral protocol core: the FIX wire model and the runtime `DataDictionary` it is
//! parsed and validated against. Split by concern:
//!
//! - `message.rs`: `Message` (header + body + trailer): section accessors, group helpers,
//!   BodyLength / CheckSum, SendingTime, session-id extraction, `Display` (serialization).
//! - `field_map.rs`: `StringField`, `FieldMap` (+ `FieldMapIter`), `Group`.
//! - `parse.rs`: `parse_str` (behind `Message::from_str`) and the header / body / trailer / group
//!   parsers, plus the lenient raw-string helpers the transport uses before any parse (session
//!   id, MsgSeqNum, log display).
//! - `validate.rs`: the dictionary checks `parse.rs` runs (required, known tag, duplicates,
//!   ordering, value type and range).
//! - `dictionary.rs`: `DataDictionary`, loaded from the FIX XML (e.g. `resources/FIX43.xml`).
//! - `tests/`: one file per area, shared fixtures in `tests/mod.rs`.
//!
//! The wire-model types are re-exported here, so callers import `crate::core::{FieldMap, Group,
//! Message}` without knowing which file each lives in.

pub mod dictionary;
mod field_map;
mod message;
mod parse;
mod validate;

#[cfg(test)]
mod tests;

pub use field_map::{FieldMap, FieldMapIter, Group, StringField};
pub use message::{Message, SOH};
pub(crate) use parse::{reverse_session_id_from_raw, seq_num_from_raw, wire_display};

use crate::errors::SessionRejectError;

type SessionResult<T> = Result<T, SessionRejectError>;
