#![allow(dead_code)]

// The session state machine. `Session` is one struct (here) whose impl is split by
// direction and concern, one `impl Session` block per file:
//   inbound.rs    receive_message → route_inbound → handle_* per MsgType, the
//                 verify_* / check_* steps, handle_inbound_error (classification)
//   outbound.rs   send_app_message, the send_* admin builders, and the wire layer
//                 under them (transmit / transmit_unstored)
//   recovery.rs   gap recovery: handle_resend_request, send_gap_fill (9.6–9.8)
//   lifecycle.rs  tick, disconnect and the fatal teardowns, reset_session
// Naming: handle_* reacts to a message the counterparty SENT; send_* builds one
// and sends it. Methods in those files are pub(super) so siblings and tests/ can
// call them; the transport-facing entry points are pub(crate).

pub mod id;
mod inbound;
mod lifecycle;
mod outbound;
mod recovery;
pub mod schedule;
pub mod settings;
pub(crate) mod state;

pub use id::*;
pub use settings::*;

use crate::application::Application;
use crate::core::dictionary::DataDictionary;
use crate::core::message::Message;
use crate::session::schedule::SessionSchedule;
use crate::{MessageStore, convert};
use getset::{CopyGetters, Getters, Setters};
use state::SessionState;
use std::sync::Arc;

// Outcome of an inbound MsgSeqNum check that does NOT end the session. Too low is
// not here: it's fatal, so check_seq returns it as Err and handlers `?` it.
// Too high is a normal protocol event (a gap), not a failure — the handler still
// acts (e.g. completes a Logon, D10a) — so it travels in Ok and every handler must
// say what it does with it. Carried to advance_target once the message is handled.
// PossDupDuplicate: too low but PossDupFlag=Y — a resend we already processed. Not
// fatal: handlers discard it (no app callback, no reply, no advance), except Logon,
// which turns it back into SeqNumTooLow. Carries the numbers for that.
#[derive(Debug, PartialEq)]
pub(crate) enum SeqCheck {
    TooHigh { expected: u32, received: u32 },
    Expected,
    PossDupDuplicate { expected: u32, received: u32 },
}

#[derive(CopyGetters, Getters, Setters)]
pub struct Session {
    #[getset(get = "pub")]
    id: SessionId,
    #[getset(get_copy = "pub")]
    is_active: bool,
    // Config flags that control *when* Session calls reset_session() —
    // kept here (not in SessionState) because they're policy decisions,
    // not mutable runtime state.
    #[getset(get_copy = "pub")]
    reset_on_logon: bool,
    #[getset(get_copy = "pub")]
    reset_on_logout: bool,
    #[getset(get_copy = "pub")]
    reset_on_disconnect: bool,
    #[getset(get = "pub")]
    state: SessionState,
    #[getset(get = "pub")]
    schedule: SessionSchedule,
    #[getset(set = "pub")]
    responder: Option<Box<dyn Responder>>,
    #[getset(get = "pub")]
    data_dict: Arc<DataDictionary>,
    // The session OWNS its application. There is no back-edge: the app never
    // holds a reference to the session. Inbound callbacks *return* the messages
    // they want sent (Vec<Message>), and the session sends them — so the
    // ownership graph is a one-way Session -> app, with no cycle to leak.
    app: Box<dyn Application>,
    #[getset(get = "pub")]
    reconnect_interval: Option<u16>,
    msg_store: Box<dyn MessageStore>,
}

fn is_admin_msg_type(msg_type: &str) -> bool {
    matches!(msg_type, "0" | "1" | "2" | "3" | "4" | "5" | "A")
}

fn is_app_msg_type(msg_type: &str) -> bool {
    !is_admin_msg_type(msg_type)
}

// PossDupFlag(43)=Y? Absent counts as N (spec: "treated as original transmissions").
// A malformed value can't get here — the parser checks Boolean fields are Y/N.
fn is_poss_dup(msg: &Message) -> bool {
    msg.get_header_field::<String>(43)
        .and_then(|s| convert::parse_fix_bool(&s, 43))
        .unwrap_or(false)
}

impl Session {
    pub(crate) fn new(
        id: SessionId,
        state: SessionState,
        schedule: SessionSchedule,
        responder: Option<Box<dyn Responder>>,
        dictionary: DataDictionary,
        app: Box<dyn Application>,
        reconnect_interval: Option<u16>,
        store_impl: Box<dyn MessageStore>,
    ) -> Self {
        Self {
            id,
            is_active: false,
            reset_on_logon: false,
            reset_on_logout: false,
            reset_on_disconnect: false,
            state,
            schedule,
            responder,
            data_dict: Arc::new(dictionary),
            app,
            reconnect_interval,
            msg_store: store_impl,
        }
    }
}

pub trait Responder: Send + Sync {
    fn send(&self, msg: &str) -> bool;
    fn disconnect(&self);
}

#[cfg(test)]
mod responder_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct MockResponder {
        sent_messages: Mutex<VecDeque<String>>,
        disconnected: Mutex<bool>,
    }

    impl MockResponder {
        fn new() -> Self {
            Self {
                sent_messages: Mutex::new(VecDeque::new()),
                disconnected: Mutex::new(false),
            }
        }

        fn is_disconnected(&self) -> bool {
            *self.disconnected.lock().unwrap()
        }
    }

    impl Responder for MockResponder {
        fn send(&self, msg: &str) -> bool {
            self.sent_messages.lock().unwrap().push_back(msg.to_string());
            true
        }

        fn disconnect(&self) {
            *self.disconnected.lock().unwrap() = true;
        }
    }

    #[test]
    fn test_send_captures_messages_in_order() {
        let mock = MockResponder::new();
        assert!(mock.send("8=FIX.4.3\x0135=A\x01"));
        assert!(mock.send("8=FIX.4.3\x0135=0\x01"));

        let sent = mock.sent_messages.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], "8=FIX.4.3\x0135=A\x01");
        assert_eq!(sent[1], "8=FIX.4.3\x0135=0\x01");
    }

    #[test]
    fn test_disconnect_sets_disconnected_flag() {
        let mock = MockResponder::new();
        assert!(!mock.is_disconnected());

        mock.disconnect();
        assert!(mock.is_disconnected());
    }

    fn _assert_send<T: Send>() {}

    #[test]
    fn test_session_is_send() {
        _assert_send::<Session>();
    }
}

#[cfg(test)]
mod tests;
