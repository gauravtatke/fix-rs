#![allow(dead_code)]

pub mod id;
pub mod schedule;
pub mod settings;
pub(crate) mod state;

pub use id::*;
pub use settings::*;

use crate::application::Application;
use crate::core::dictionary::DataDictionary;
use crate::core::message::{self, Message};
use crate::errors::{
    BusinessMsgReject, InboundMsgError, RejectLogon, SendError, SessionRejectError, StoreError,
};
use crate::session::schedule::SessionSchedule;
use crate::{MessageStore, convert};
use chrono::{DateTime, Utc};
use getset::{CopyGetters, Getters, Setters};
use log::{error, info, warn};
use state::SessionState;
use std::error::Error;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Instant;

// Outcome of an inbound MsgSeqNum check that does NOT end the session. Too low is
// not here: it's fatal, so verify_seq_number returns it as Err and handlers `?` it.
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

// Reads a UTCTimestamp header field for the session's own checks. The parser does
// not validate timestamp formats (validate_tag_value_for_type accepts UTCTimestamp
// as-is), so this is where a malformed one is caught: absent → RequiredTagMissing
// (Reject 373=1), unparseable → IncorrectDataFormatForValue (Reject 373=6).
fn header_timestamp(msg: &Message, tag: u32) -> Result<DateTime<Utc>, SessionRejectError> {
    let raw = msg
        .get_header_field::<String>(tag)
        .map_err(|_| SessionRejectError::RequiredTagMissing { tag })?;
    convert::parse_fix_utc_timestamp(&raw, tag)
        .map_err(|_| SessionRejectError::IncorrectDataFormatForValue { tag })
}

// The MsgSeqNum(34) of an outbound message, read from the message itself (not
// store.next_sender()) so the store and the logs record the number actually on the
// wire. Every outbound message has one: initialize_header stamps it, and a resend
// keeps its stored one. It can only be missing if an on_*_msg_sending hook (which
// gets &mut Message) removed or garbled it — an application bug, hence the panic.
fn outbound_seq_num(msg: &Message) -> u32 {
    msg.get_header_field::<u32>(34)
        .expect("outbound message has MsgSeqNum(34); an on_*_msg_sending hook removed it")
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

    // Before logon, only Logon messages are valid. During logout (sent but
    // not received), only Logout, SequenceReset and ResendRequest are accepted.
    fn valid_logon_state(&self, msg_type: &str) -> bool {
        if !self.state.logon_received {
            return matches!(msg_type, "A");
        }
        if self.state.logout_sent && !self.state.logout_received {
            // ResendRequest (2): the counterparty may find a gap in OUR messages before
            // confirming our Logout, and we must answer it (spec Vol 2: "This allows the
            // Logout initiator to respond to any ResendRequest message"; "the logout
            // initiator should not send any messages unless requested to do so by the
            // logout acceptor via a ResendRequest"). Rejecting it would log out without
            // ever filling the counterparty's gap.
            return matches!(msg_type, "5" | "4" | "2");
        }
        true
    }

    // The single reset point (the reset_on_* call sites and ResetSeqNumFlag all come
    // here): clears connection state (SessionState) and the store — seq numbers back
    // to 1, sent messages dropped, creation time = now. Two clocks on purpose:
    // `now` (monotonic Instant) drives the heartbeat timers; the store's creation
    // time is wall-clock UTC because 9.11 compares it against the session schedule.
    fn reset_session(&mut self, now: Instant) -> Result<(), StoreError> {
        self.state.reset(now);
        self.msg_store.reset(Utc::now())
    }

    // The two session-fatal teardowns. Which one applies depends on whether our
    // outbound side still works:
    //
    // logout_and_disconnect — a PROTOCOL error (bad CompID, seq too low, app vetoed
    // the logon, ...). The store and connection are fine, so tell the counterparty
    // why in a Logout(Text 58), then drop the connection.
    fn logout_and_disconnect(&mut self, err_str: &str) {
        warn!("{} fatal session error, logging out: {}", self.id, err_str);
        let _ = self.generate_logout(Some(err_str));
        self.disconnect();
    }

    // disconnect_on_send_failure — OUR side failed: the store (persist-then-send, or
    // a seq-number write) or the send path itself. No Logout: it would go through the
    // same failing store (send_raw persists before sending), and if it did get out it
    // would hand the counterparty our internal error as Text(58). Just log and drop.
    fn disconnect_on_send_failure(&mut self, err: &impl std::fmt::Display) {
        warn!("{} outbound/store failure, disconnecting: {}", self.id, err);
        self.disconnect();
    }

    /*****************************************************/
    /******** ALL OUTBOUND MESSAGE PROCESSING METHODS *****/
    /*****************************************************/
    // Tears down the connection and resets session to pre-logon state: drops the
    // responder, clears the logon/logout flags, notifies the app (on_logout), and
    // optionally resets sequence numbers. IDEMPOTENT — the whole teardown is gated
    // on the responder still being present, so calling it again on an
    // already-disconnected session is a no-op (on_logout fires exactly once). This
    // matters because several paths can converge on it: the acceptor on EOF/error
    // or a fatal message, next_tick on a timeout, and next_logout on graceful logout.
    pub fn disconnect(&mut self) {
        if let Some(ref responder) = self.responder {
            responder.disconnect();
            self.state.logon_sent = false;
            self.state.logon_received = false;
            self.state.logout_sent = false;
            self.state.logout_received = false;
            info!("{} event: Disconnected", self.id);
            // Disjoint-field borrow: &mut self.app alongside &self.id is fine — the
            // compiler sees they don't overlap. No app parameter needed.
            self.app.on_logout(&self.id);
            // Reset goes last — flags and on_logout must fire regardless.
            if self.reset_on_disconnect {
                // Log only: disconnect is the end of every teardown path, so there is
                // no caller left to act on the error.
                if let Err(e) = self.reset_session(Instant::now()) {
                    warn!("{} store reset on disconnect failed: {}", self.id, e);
                }
            }
        }
        self.responder = None;
    }

    // Builds and sends a BusinessMessageReject (35=j) for an application-level
    // error the app could not handle. Carries the two required fields —
    // RefMsgType(372) and BusinessRejectReason(380) — plus RefSeqNum(45) so the
    // counterparty can correlate the rejected message, and the reason text in
    // Text(58). Routed through send_app_message since 35=j is an application message.
    pub(crate) fn send_business_msg_reject(
        &mut self,
        ref_seq_num: u32,
        ref_msg_type: &str,
        reason: &BusinessMsgReject,
    ) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "j");
        msg.set_body_field(45, ref_seq_num.to_string());
        msg.set_body_field(372, ref_msg_type);
        msg.set_body_field(380, reason.code().to_string());
        msg.set_body_field(58, reason.to_string());
        self.send_app_message(msg)
    }

    // The single outbound path for application messages. Stamps the standard
    // header, gives the app a final peek (which may veto with DonotSend), then
    // serializes and pushes through the responder. DonotSend is a normal "skip"
    // — the message is dropped and the sequence number is left untouched — not
    // an error, so it never tears down the session.
    pub(crate) fn send_app_message(&mut self, mut msg: Message) -> Result<(), SendError> {
        // Mirror QFJ sendRaw: app messages only go out on a logged-on session
        // with a live connection. Guarding here is what makes external-thread
        // senders (a market-data feed calling SessionMap::send) safe — without
        // it, a race against a not-yet-connected or just-disconnected session
        // would panic on send_raw's `responder.unwrap()`.
        if self.responder.is_none() || !self.state.logon_received {
            return Err(SendError::NotLoggedOn);
        }
        self.initialize_header(&mut msg);
        if self.app.on_app_msg_sending(&self.id, &mut msg).is_err() {
            info!("{} outgoing app message vetoed (DonotSend)", self.id);
            return Ok(());
        }
        self.send_raw(&mut msg)?;
        Ok(())
    }

    // Inbound-side handler for a well-formed-but-invalid message: send a Reject
    // and advance the *target* sequence number, since the offending message was
    // received (and consumed) even though it was rejected. Advances ONLY if it was
    // the expected seq (as QFJ): a too-low message is already behind the target, and
    // a too-high one must not skip the gap before it. The target-seq bump
    // lives here — inbound bookkeeping, like the handlers' advance_target — rather
    // than in generate_reject, which stays a pure outbound builder like its siblings.
    // It comes AFTER the Reject is sent (answered → consumed), as everywhere in D2b.
    pub(crate) fn reject_message(
        &mut self,
        seq_num: u32,
        reason: SessionRejectError,
    ) -> Result<(), SendError> {
        self.generate_reject(seq_num, reason)?;
        // An INBOUND store failure, carried as SendError::Store: the caller
        // (reject_or_disconnect) reacts to both the same way — disconnect, no Logout.
        if seq_num == self.msg_store.next_target() {
            self.msg_store.incr_next_target()?;
        }
        Ok(())
    }

    // reject_message + the failure policy, for callers that only need a read-loop
    // signal: Reject sent → Continue (the connection stays up); the Reject could not
    // be persisted/sent → disconnect and Break. Used by on_inbound_error and by the
    // transport's parse-failure path, so the transport never decides what a failed
    // Reject means.
    pub(crate) fn reject_or_disconnect(
        &mut self,
        seq_num: u32,
        reason: SessionRejectError,
    ) -> ControlFlow<()> {
        match self.reject_message(seq_num, reason) {
            Ok(_) => ControlFlow::Continue(()),
            Err(e) => {
                self.disconnect_on_send_failure(&e);
                ControlFlow::Break(())
            }
        }
    }

    // Timer-driven outbound seam for messages the app sends on its own
    // initiative (e.g. a streaming market-data feed) with no inbound trigger.
    // The engine polls the app each tick; the app drains whatever it has queued
    // (fed by its own source thread over a channel) and we send each message.
    // The app still holds no reference to the session — the orchestrator drives.
    pub(crate) fn poll_outbound(&mut self) -> Result<(), Box<dyn Error>> {
        if self.responder.is_none() || !self.state.logon_received {
            return Ok(());
        }
        let outbound = self.app.poll_outbound(&self.id);
        for msg in outbound {
            self.send_app_message(msg)?;
        }
        Ok(())
    }

    // Stamps standard header fields (BeginString, CompIDs, MsgSeqNum, SendingTime)
    // on any outbound message. Shared by admin builders and the outbound app path.
    fn initialize_header(&mut self, msg: &mut Message) {
        msg.set_header_field(8, self.id.begin_string());
        msg.set_header_field(49, self.id.sender_comp_id());
        msg.set_header_field(56, self.id.target_comp_id());
        if let Some(sender_subid) = self.id.sender_sub_id() {
            msg.set_header_field(50, sender_subid);
        }
        if let Some(sender_locid) = self.id.sender_location_id() {
            msg.set_header_field(142, sender_locid);
        }
        if let Some(target_subid) = self.id.target_sub_id() {
            msg.set_header_field(57, target_subid);
        }
        if let Some(target_locid) = self.id.target_location_id() {
            msg.set_header_field(143, target_locid);
        }
        msg.set_sending_time();
        msg.set_header_field(34, self.msg_store.next_sender().to_string());
    }

    // The single outbound exit: finalizes (body length, checksum), persists, then
    // pushes the message through the Responder. Persist-then-send (D5a): the message
    // is stored and its seq num consumed BEFORE any byte goes out, so a seq number is
    // never on the wire without a stored copy to answer a ResendRequest with.
    fn send_raw(&mut self, msg: &mut Message) -> Result<(), SendError> {
        // No connection → error out before touching the store. Storing first would
        // consume a seq num for a message that never left, to be delivered later via
        // resend — QFJ's persist-while-down, rejected in D5d. Also replaces the old
        // responder.unwrap() panic when a send races a disconnect.
        if self.responder.is_none() {
            return Err(SendError::NotLoggedOn);
        }
        let outbound_seq = outbound_seq_num(msg);
        let wire = self.finalize_wire(msg);
        self.msg_store.set_and_incr_next_sender(outbound_seq, &wire)?;
        // A failed socket write needs no rollback: the message is stored and will be
        // resent on request, and the transport detects the dead connection and
        // disconnects. write_wire logs it so the case is visible.
        self.write_wire(&wire, outbound_seq);
        Ok(())
    }

    // The other outbound exit: puts a message on the wire WITHOUT storing it or
    // consuming a seq num. Only for messages that carry an already-used seq — a
    // resent message (its original 34) or a GapFill (the first seq it covers), D7b.
    // Everything else must go through send_raw, or a seq number would be on the wire
    // without a stored copy (D5a). Returns whether the socket write succeeded, so a
    // resend can stop at the first failure instead of writing into a dead socket.
    fn send_unstored(&mut self, msg: &mut Message) -> Result<bool, SendError> {
        if self.responder.is_none() {
            return Err(SendError::NotLoggedOn);
        }
        let outbound_seq = outbound_seq_num(msg);
        let wire = self.finalize_wire(msg);
        Ok(self.write_wire(&wire, outbound_seq))
    }

    // Shared by both exits: BodyLength + CheckSum, then the wire string.
    fn finalize_wire(&self, msg: &mut Message) -> String {
        msg.set_body_len();
        msg.set_checksum();
        let wire = msg.to_string();
        info!("{} outgoing: {}", self.id, message::wire_display(&wire));
        wire
    }

    // Shared by both exits: the socket write. Callers have already checked there is
    // a responder; a disconnect can't happen in between (we hold &mut self).
    fn write_wire(&mut self, wire: &str, outbound_seq: u32) -> bool {
        let sent = self.responder.as_ref().is_some_and(|r| r.send(wire));
        if !sent {
            warn!("{} socket write failed for seq {}", self.id, outbound_seq);
        }
        self.state.last_sent_time = Instant::now();
        sent
    }

    // Builds and sends a SequenceReset-GapFill (35=4, 123=Y) covering [start_seq,
    // new_seq) in a resend (D7b): 34 = the first skipped seq (what the counterparty
    // expects next), 36 NewSeqNo = the seq after the run. 43=Y because it answers a
    // ResendRequest (spec Vol 2 "Resend Request": GapFill with PossDupFlag=Y) — which
    // also lets the counterparty discard a duplicate GapFill quietly; 122 = 52 because
    // a new message has no original send time (spec: "set to same value as
    // SendingTime"). Not stored, no seq consumed → send_unstored. Returns whether it
    // was written.
    fn generate_gap_fill(&mut self, start_seq: u32, new_seq: u32) -> Result<bool, SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "4");
        self.initialize_header(&mut msg);
        msg.set_header_field(34, start_seq.to_string()); // not next_sender: reuses the gap's seq
        msg.set_header_field(43, "Y");
        let sending_time = msg
            .get_header_field::<String>(52)
            .expect("initialize_header just stamped SendingTime(52)");
        msg.set_header_field(122, sending_time);
        msg.set_body_field(36, new_seq.to_string());
        msg.set_body_field(123, "Y");
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.send_unstored(&mut msg)
    }

    // Builds and sends a Logon (MsgType=A) with HeartBtInt.
    fn generate_logon(&mut self) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "A");
        msg.set_body_field(98, "0");
        msg.set_body_field(108, self.state.heartbeat_interval.to_string());
        // ResetSeqNumFlag(141=Y): asks the counterparty to reset its sequence numbers
        // to 1 as well. Sent when we've just reset ours as part of a reset-on-logon
        // handshake — as the initiator kicking it off (reset_sent), or as an acceptor
        // echoing a reset request back in the Logon response (reset_received).
        if self.state.reset_sent || self.state.reset_received {
            msg.set_body_field(141, "Y");
        }
        self.initialize_header(&mut msg);
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.send_raw(&mut msg)
    }

    // Builds and sends a Logout (MsgType=5) with optional Text reason.
    fn generate_logout(&mut self, reason: Option<&str>) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "5");
        self.initialize_header(&mut msg);
        if let Some(reason) = reason {
            msg.set_body_field(58, reason);
        }
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.send_raw(&mut msg)
    }

    // Builds and sends a Heartbeat (MsgType=0). Echoes TestReqID if responding to a TestRequest.
    fn generate_heartbeat(&mut self, test_req_id: Option<&str>) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "0");
        if let Some(test_reqid) = test_req_id {
            msg.set_body_field(112, test_reqid);
        }
        self.initialize_header(&mut msg);
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.send_raw(&mut msg)
    }

    // Builds and sends a session-level Reject (MsgType=3) referencing the
    // offending message via RefSeqNum(45), with SessionRejectReason(373) and,
    // when the reason carries them, Text(58) and RefTagID(371). Pure outbound
    // builder — same shape as the other generate_* methods (send_raw handles the
    // sender seq num); target-seq bookkeeping is the caller's job (reject_message).
    fn generate_reject(
        &mut self,
        ref_seq_num: u32,
        reason: SessionRejectError,
    ) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "3");
        msg.set_body_field(45, ref_seq_num.to_string());
        msg.set_body_field(373, reason.code().to_string());
        if let Some(err_msg) = reason.text() {
            msg.set_body_field(58, err_msg);
        }
        if let Some(tag) = reason.ref_tag() {
            msg.set_body_field(371, tag.to_string());
        }
        self.initialize_header(&mut msg);
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.send_raw(&mut msg)
    }

    // Builds and sends a TestRequest (MsgType=1) with the given TestReqID.
    fn generate_test_request(&mut self, req_id: &str) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "1");
        msg.set_body_field(112, req_id);
        self.initialize_header(&mut msg);
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.send_raw(&mut msg)
    }

    /*****************************************************/
    /******** ALL INBOUND MESSAGE PROCESSING METHODS *****/
    /*****************************************************/

    // Routes a verified inbound message to the appropriate Application callback.
    // Admin messages (MsgType 0-5, A) → on_admin_msg_received; all others → on_app_msg_received.
    //
    // The app-message callback RETURNS the responses it wants sent. Because the
    // returned Vec is owned, the borrow of `self.app` ends the moment the call
    // returns — which frees `self` for the `send_app_message` loop below. This
    // is the whole trick: the app never reaches back into the session, so there
    // is no cycle and no borrow conflict, even though the app lives inside self.
    fn dispatch_to_app(&mut self, msg_type: &str, msg: Message) -> Result<(), InboundMsgError> {
        if is_admin_msg_type(msg_type) {
            // A RejectLogon from the admin callback (app vetoed the logon) is
            // session-fatal, so it still propagates via `?` — next_message
            // classifies it into a Logout + disconnect. Only app-message errors
            // are handled locally below.
            self.app.on_admin_msg_received(&self.id, &msg)?;
        } else {
            // An error from on_app_msg_received is an APPLICATION-level problem
            // (the counterparty's business message broke the app's contract), not
            // a reason to tear down a healthy FIX session. So instead of
            // `?`-propagating it (which would drop the session on one bad order),
            // we translate it into a BusinessMessageReject (35=j) and keep reading.
            //
            // send_app_message keeps its `?`: a SendError means our own outbound
            // pipe is broken, which IS session-fatal and must propagate.
            //
            // The app takes the message by value, so read the seq the reject would
            // reference now, before the move. (msg_type is a separate &str.)
            let ref_seq_num = msg.get_header_field::<u32>(34).unwrap_or(0);
            match self.app.on_app_msg_received(&self.id, msg) {
                Ok(responses) => {
                    for resp in responses {
                        self.send_app_message(resp)?;
                    }
                }
                Err(e) => {
                    // Reply with a BusinessMessageReject (35=j) referencing this
                    // message's seq num and the reason. A SendError here means our
                    // outbound pipe is broken → session-fatal, so propagate it (`?`),
                    // same as the Ok-response path above.
                    error!("{}", e);
                    self.send_business_msg_reject(ref_seq_num, msg_type, &e)?;
                }
            }
        }
        Ok(())
    }

    // Validates BeginString, logon state, and CompID match.
    // Does not check sequence numbers or dispatch to Application callbacks.
    fn verify_msg(&mut self, msg: &Message) -> Result<(), InboundMsgError> {
        let begin_string = msg
            .get_header_field::<String>(8)
            .map_err(|_| SessionRejectError::RequiredTagMissing { tag: 8 })?;
        if self.id.begin_string() != &begin_string {
            return Err(InboundMsgError::BeginStringMismatch {
                expected: self.id.begin_string().clone(),
                received: begin_string,
            });
        }
        let msg_type =
            msg.get_msg_type().map_err(|_| SessionRejectError::RequiredTagMissing { tag: 35 })?;
        self.state.last_received_time = Instant::now();
        self.state.test_request_counter = 0;
        if !self.valid_logon_state(msg_type.as_str()) {
            return Err(InboundMsgError::InvalidStateForMsgType {
                msg_type: msg_type.clone(),
            });
        }
        let sender_compid = msg
            .get_header_field::<String>(49)
            .map_err(|_| SessionRejectError::RequiredTagMissing { tag: 49 })?;
        let target_compid = msg
            .get_header_field::<String>(56)
            .map_err(|_| SessionRejectError::RequiredTagMissing { tag: 56 })?;
        if !self.id.sender_comp_id().eq(&target_compid)
            || !self.id.target_comp_id().eq(&sender_compid)
        {
            return Err(InboundMsgError::CompIdMismatch {
                expected_sender: self.id.sender_comp_id().clone(),
                expected_target: self.id.target_comp_id().clone(),
            });
        }
        Ok(())
    }

    // The inbound check step of every handler except Logout (D10b). Reads 34 and 43
    // once, then runs both checks — the seq check FIRST (too low without 43=Y is
    // fatal before anything else), the PossDup time check SECOND and on every seq
    // (D8c applies at the expected seq too). The returned SeqCheck is the only input
    // to the handler's discard / advance decision; verify_poss_dup only passes or fails.
    fn verify_seq_and_poss_dup(&self, msg: &Message) -> Result<SeqCheck, InboundMsgError> {
        let incoming_seq_num = msg
            .get_header_field::<u32>(34)
            .map_err(|_| SessionRejectError::RequiredTagMissing { tag: 34 })?;
        let poss_dup = is_poss_dup(msg);
        let seq_check = self.verify_seq_number(incoming_seq_num, poss_dup)?;
        self.verify_poss_dup(incoming_seq_num, poss_dup, msg)?;
        Ok(seq_check)
    }

    // Checks MsgSeqNum against the expected target seq. CHECK ONLY — it never
    // advances (D2b): the handler advances via advance_target after the message is
    // fully handled. Too low → Err (fatal) unless PossDupFlag=Y, then
    // Ok(PossDupDuplicate) — a resend of one we already processed (D8a, spec Vol 2
    // test 2e); too high → Ok(TooHigh) + warn; equal → Ok(Expected).
    fn verify_seq_number(
        &self,
        incoming_seq: u32,
        poss_dup: bool,
    ) -> Result<SeqCheck, InboundMsgError> {
        let expected = self.msg_store.next_target();
        if incoming_seq > expected {
            warn!("message seq num {} exceeds expected {}", incoming_seq, expected);
            return Ok(SeqCheck::TooHigh {
                expected,
                received: incoming_seq,
            });
        }
        if incoming_seq < expected {
            warn!("message seq num {} too low, expected {}", incoming_seq, expected);
            return if !poss_dup {
                Err(InboundMsgError::SeqNumTooLow {
                    received: incoming_seq,
                    expected,
                })
            } else {
                Ok(SeqCheck::PossDupDuplicate {
                    expected,
                    received: incoming_seq,
                })
            };
        }
        Ok(SeqCheck::Expected)
    }

    // PossDupFlag=Y sanity check (D8c, spec Vol 2 test 2f): a resend can't have been
    // originally sent AFTER it was resent, so OrigSendingTime(122) > SendingTime(52)
    // means a broken clock/engine → SendingTimeAccuracyProblem (Reject 373=10 on
    // 371=122, then Logout). Equal is fine: a resend within the same second.
    // TODO(9.8): SequenceReset (35=4) is exempt (as QFJ) — skip this check for it.
    fn verify_poss_dup(
        &self,
        incoming_seq: u32,
        poss_dup: bool,
        msg: &Message,
    ) -> Result<(), InboundMsgError> {
        // Absent 122 is accepted (D8d, QFJ RequiresOrigSendingTime=N): some engines
        // omit it. A PRESENT but malformed 122 is not "omitted" → Reject 373=6.
        if !poss_dup || !msg.has_header_field(122) {
            return Ok(());
        }
        let original_sending_time = header_timestamp(msg, 122)?;
        let curr_sending_time = header_timestamp(msg, 52)?;
        if original_sending_time > curr_sending_time {
            return Err(InboundMsgError::SendingTimeAccuracyProblem { seq: incoming_seq });
        }
        Ok(())
    }

    // The last step of every inbound handler: check → act → ADVANCE (D2b,
    // at-least-once). Called only after every fallible step of handling the message
    // (app callback, reply sent), so a failure or crash part-way leaves the message
    // unconsumed and it is resent after reconnect (PossDupFlag=Y). A store error
    // propagates as InboundMsgError::Store → disconnect, no Logout.
    fn advance_target(&mut self, seq_check: SeqCheck) -> Result<(), StoreError> {
        match seq_check {
            SeqCheck::Expected => self.msg_store.incr_next_target(),
            // TODO(9.7): queue the message + ResendRequest (D6/D10). No advance: the
            // expected seq moves only as the gap is filled, never past a missing one.
            SeqCheck::TooHigh { .. } => Ok(()),
            // Already behind the target. Handlers discard before reaching here; Ok, not
            // a panic, so a future handler that forgets can't poison the session mutex.
            SeqCheck::PossDupDuplicate { .. } => Ok(()),
        }
    }

    // Pure routing layer: extracts MsgType and dispatches to the per-type handler,
    // producing a typed SessionError on failure. Carries NO response policy — it just
    // `?`-propagates errors up to next_message, which classifies and acts on them.
    // App-level messages fall through to verify -> seq check -> dispatch_to_app ->
    // advance (the advance is skipped if dispatch fails, so the message isn't consumed).
    fn route_message(&mut self, mut msg: Message) -> Result<(), InboundMsgError> {
        let msg_type =
            msg.get_msg_type().map_err(|_| SessionRejectError::RequiredTagMissing { tag: 35 })?;
        match msg_type.as_str() {
            "A" => self.next_logon(&mut msg),
            "5" => self.next_logout(&mut msg),
            "1" => self.next_test_request(&mut msg),
            "0" => self.next_heartbeat(&mut msg),
            "2" => self.next_resend(&msg),
            _ => {
                self.verify_msg(&msg)?;
                let seq_check = self.verify_seq_and_poss_dup(&msg)?;
                // Discard AFTER verify_poss_dup: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
                if matches!(seq_check, SeqCheck::PossDupDuplicate { .. }) {
                    return Ok(());
                }
                self.dispatch_to_app(&msg_type, msg)?;
                self.advance_target(seq_check)?;
                Ok(())
            }
        }
    }

    // Classify an inbound failure into a FIX response + a read-loop signal. `seq` is
    // the failed message's MsgSeqNum (0 if absent), read by next_message up front:
    // the message itself may already have been moved into the application.
    fn on_inbound_error(&mut self, seq: u32, err: InboundMsgError) -> ControlFlow<()> {
        let err_str = err.to_string();

        // One match, read top to bottom as a classification table — ARM ORDER MATTERS.
        // Match by reference so `err` survives for the Logout text.
        // No unguarded `_` arm on purpose: a new InboundMsgError variant must be
        // classified here deliberately (mirrors `code()` in 7.1). The `_ if` pre-logon
        // arm below doesn't weaken that: guarded arms don't count for exhaustiveness.
        match &err {
            // The app refused a Logon (bad credentials, disabled counterparty) — or, rarely,
            // returned RejectLogon post-logon: for a duplicate Logon on a logged-on session,
            // or (API misuse) from another admin message. Same reaction in every case, so
            // it sits ABOVE the pre-logon gate: the peer passed the identity checks, so a
            // Logout with the reason helps it fix things (as QFJ).
            // The rejected Logon was answered, so it is consumed — advance if it was the
            // expected seq (QFJ: Session.java catch RejectLogon). Must happen BEFORE
            // disconnect(), whose reset_on_disconnect would otherwise be undone by it.
            // Otherwise the counterparty's next Logon looks too high → a pointless gap.
            InboundMsgError::LogonRejected(_) => {
                if seq == self.msg_store.next_target()
                    && let Err(e) = self.msg_store.incr_next_target()
                {
                    warn!("{} advance after rejected Logon failed: {}", self.id, e)
                }
                self.logout_and_disconnect(&err_str);
                ControlFlow::Break(())
            }
            // Pre-logon gate: every OTHER error before logon is a SILENT disconnect. A
            // Reject(35=3) is a post-logon concept, and the peer is unidentified: a Logout
            // would tell it which CompIDs/BeginString are valid (FIX 4.3 Vol 2) and, since
            // 9.3, would consume and store a seq number of the real session.
            // Everything below this arm only ever sees post-logon errors.
            _ if !self.state.logon_received => {
                warn!("{} pre-logon error, disconnecting: {}", self.id, err);
                self.disconnect();
                ControlFlow::Break(())
            }
            // Recoverable: the session's own checks found a session-level violation
            // (e.g. a header field missing → 373=1, malformed → 373=6). Reject with
            // that reason and keep the connection. reject_message advances the target
            // only if this was the expected seq (the bad message was still consumed);
            // advance_target never ran on this path, so never twice.
            InboundMsgError::Reject(reason) => {
                // Log the reason at the session layer for troubleshooting — the
                // outgoing Reject only carries the tag-373 code, not this text.
                warn!("{} rejecting message: {}", self.id, err);
                self.reject_or_disconnect(seq, reason.clone())
            }
            // Fatal: unrecoverable session-level breakage. Log out with the reason as
            // Text(58) so the counterparty sees why, then disconnect.
            InboundMsgError::BeginStringMismatch { .. }
            | InboundMsgError::CompIdMismatch { .. }
            | InboundMsgError::SeqNumTooLow { .. }
            | InboundMsgError::InvalidStateForMsgType { .. }
            | InboundMsgError::OutOfSessionTime => {
                self.logout_and_disconnect(&err_str);
                ControlFlow::Break(())
            }
            // Fatal, but OUR side broke: replying to this message failed (SendErr —
            // in practice the store under persist-then-send) or a store write failed
            // (Store, e.g. a ResetSeqNumFlag reset). No Logout — see
            // disconnect_on_send_failure.
            InboundMsgError::Store(_) | InboundMsgError::SendErr(_) => {
                self.disconnect_on_send_failure(&err);
                ControlFlow::Break(())
            }
            // Fatal, but the spec (Vol 2 test 2f) wants BOTH: Reject 373=10 on tag 122
            // first, then Logout. reject_message advances only if it was the expected
            // seq. If the Reject can't be persisted/sent, it's our side that broke →
            // no Logout (same failing store), as in the arm above.
            InboundMsgError::SendingTimeAccuracyProblem { seq } => {
                match self.reject_message(
                    *seq,
                    SessionRejectError::SendingTimeAccuracyProblem { tag: 122 },
                ) {
                    Ok(_) => self.logout_and_disconnect(&err_str),
                    Err(e) => self.disconnect_on_send_failure(&e),
                }
                ControlFlow::Break(())
            }
        }
    }

    // Inbound entry point. Routes the message, then translates any failure into the
    // correct FIX response and a control signal for the read loop. All the
    // recoverable-vs-fatal *policy* lives here so the acceptor stays dumb: it only
    // learns "keep reading" (Continue) or "this session is done" (Break).
    pub(crate) fn next_message(&mut self, msg: Message) -> ControlFlow<()> {
        // Routing consumes the message (an app message ends up owned by the
        // application), so keep the seq any Reject would reference.
        let seq = msg.get_header_field::<u32>(34).unwrap_or(0);
        match self.route_message(msg) {
            Ok(()) => ControlFlow::Continue(()),
            Err(err) => self.on_inbound_error(seq, err),
        }
    }

    // Handles inbound Logon (MsgType=A). Guards: must be active and in session time.
    // Resets seq nums if ResetSeqNumFlag=Y, verifies, adopts the initiator's HeartBtInt
    // (acceptor), notifies app, and acceptors respond with their own Logon. The target
    // seq advances after the reply is sent and before on_logon (a notification that
    // can't fail): the store is consistent by the time the app hears of the logon.
    // A too-high Logon still completes (D10a) — 9.7 then queues it + ResendRequest.
    fn next_logon(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        if !self.is_active {
            return Err(InboundMsgError::InvalidStateForMsgType {
                msg_type: "A".to_string(),
            });
        }
        if !self.schedule.is_session_time() {
            return Err(InboundMsgError::OutOfSessionTime);
        }

        // Sequence-number reset policy — must precede verify_seq_number so seq 1 is
        // accepted. Two triggers:
        //   - reset_on_logon config: an ACCEPTOR resets here (it hasn't sent anything
        //     yet). An INITIATOR already reset before sending its Logon (see next_tick),
        //     so resetting again here would rewind its sender seq — skip it.
        //   - ResetSeqNumFlag(141=Y): the counterparty asked us to reset. Honor it
        //     unless WE initiated the reset (reset_sent) — for an initiator the 141=Y in
        //     the response is just an acknowledgement, and resetting would rewind us.
        let reset_requested = matches!(msg.get_body_field::<String>(141), Ok(flag) if flag == "Y");
        let need_reset = (self.reset_on_logon && !self.state.is_initiator)
            || (reset_requested && !self.state.reset_sent);
        if need_reset {
            self.reset_session(Instant::now())?;
        }
        // Set deterministically (not just on true): reset_session() above clears it, and a
        // stale value from a prior connection must not make an acceptor echo 141=Y.
        self.state.reset_received = reset_requested;
        self.verify_msg(msg)?;
        let seq_check = self.verify_seq_and_poss_dup(msg)?;
        // A too-low Logon is fatal even with PossDupFlag=Y: discarding it would leave
        // the connection up but never logged on. Not logged on yet → the pre-logon gate
        // makes this a silent disconnect, same as a too-low Logon without 43=Y.
        if let SeqCheck::PossDupDuplicate { expected, received } = seq_check {
            return Err(InboundMsgError::SeqNumTooLow { received, expected });
        }
        // Acceptor adopts the initiator's HeartBtInt (FIX: one value, set by the
        // initiator). u32 rejects negative / oversized values; checked before the app.
        if !self.state.is_initiator {
            self.state.heartbeat_interval = msg
                .get_body_field::<u32>(108)
                .map_err(|_| RejectLogon::new("HeartBtInt (108) must not be negative"))?;
        }
        self.app.on_admin_msg_received(&self.id, msg)?;
        self.state.logon_received = true;
        info!("{} event: Logon received", self.id);
        if !self.state.is_initiator {
            self.state.logon_sent = true;
            self.generate_logon()?;
        }
        self.advance_target(seq_check)?;
        self.app.on_logon(&self.id);
        Ok(())
    }

    // Handles inbound Heartbeat (MsgType=0). Verify, seq check, notify app, advance.
    // No response.
    fn next_heartbeat(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        self.verify_msg(msg)?;
        let seq_check = self.verify_seq_and_poss_dup(msg)?;
        // Discard AFTER verify_poss_dup: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
        if matches!(seq_check, SeqCheck::PossDupDuplicate { .. }) {
            return Ok(());
        }
        self.app.on_admin_msg_received(&self.id, msg)?;
        self.advance_target(seq_check)?;
        Ok(())
    }

    // Handles inbound TestRequest (MsgType=1). Responds with Heartbeat echoing TestReqID,
    // then advances — a reply that can't be sent leaves the TestRequest unconsumed.
    fn next_test_request(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        self.verify_msg(msg)?;
        let seq_check = self.verify_seq_and_poss_dup(msg)?;
        // Discard AFTER verify_poss_dup: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
        if matches!(seq_check, SeqCheck::PossDupDuplicate { .. }) {
            return Ok(());
        }
        self.app.on_admin_msg_received(&self.id, msg)?;
        let test_req_id = msg.get_body_field::<String>(112).ok();
        self.generate_heartbeat(test_req_id.as_deref())?;
        self.advance_target(seq_check)?;
        Ok(())
    }

    // Handles inbound Logout (MsgType=5). If we didn't initiate the logout,
    // responds with our own Logout. Always disconnects after notifying app.
    // Seq (D10b, as QFJ): no seq checks — a Logout is honoured whatever its number,
    // and a gap is recovered at the next Logon. It is still consumed when it IS the
    // expected one (QFJ-750); otherwise, with seqs persisted, the counterparty's next
    // Logon would look too high. The advance must precede disconnect(), whose
    // reset_on_disconnect it would otherwise undo.
    fn next_logout(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        self.verify_msg(msg)?;
        // Deliberately NOT the check → act → advance_target shape of the other handlers:
        //  - No `?` on the check. A too-low Logout is not fatal and reaches the app like
        //    any other; with `?` we'd answer the counterparty's goodbye with our own
        //    Logout "MsgSeqNum too low" and never confirm theirs. Its Err is discarded on
        //    purpose — it only means "not the expected seq". (A MISSING 34 still `?`s
        //    to a Reject 373=1: a message without MsgSeqNum is malformed, Logout or not.)
        //  - No PossDup / OrigSendingTime(122) check (verify_poss_dup) either: a Logout
        //    is honoured whatever its header says.
        //  - Too high is not queued (no 9.7 path). The spec asks for a ResendRequest
        //    before the confirming Logout, but the counterparty usually drops the
        //    connection right after its Logout, cutting the resend off; the gap is
        //    recovered at the next Logon instead (D10a), since the store keeps the seqs.
        //  - So advance_target doesn't fit: there is no TooHigh handling here, only
        //    "advance if it is exactly the expected one", done inline below.
        let incoming_seq_num = msg
            .get_header_field::<u32>(34)
            .map_err(|_| SessionRejectError::RequiredTagMissing { tag: 34 })?;
        let poss_dup = is_poss_dup(msg);
        let is_expected_seq =
            matches!(self.verify_seq_number(incoming_seq_num, poss_dup), Ok(SeqCheck::Expected));
        self.app.on_admin_msg_received(&self.id, msg)?;
        info!("{} event: Logout received", self.id);
        if !self.state.logout_sent {
            self.generate_logout(None)?;
        }
        if is_expected_seq {
            self.msg_store.incr_next_target()?;
        }
        self.disconnect();
        // Reset after the Logout reply went out (it was stamped with the pre-reset
        // sender seq) and after the advance above.
        if self.reset_on_logout {
            // Already disconnected: nobody to tell and nothing left to tear down, so
            // log only. Propagating would send on_inbound_error into a Logout on a
            // session with no responder.
            if let Err(e) = self.reset_session(Instant::now()) {
                warn!("{} reset after logout failed: {}", self.id, e);
            }
        }
        Ok(())
    }

    // Handles inbound ResendRequest (MsgType=2): we are the resender (D7). Same
    // check → act → advance shape as the other handlers. The act walks our stored
    // range: app messages and Rejects are resent (D7a/b), everything else — other
    // admin, a seq missing from the store, a stored message that won't re-parse
    // (D7d), an app veto (D7c) — is skipped, and each run of skipped seqs becomes ONE
    // GapFill sent just before the next resent message (plus a trailing one if the
    // range ends in a run). A too-high ResendRequest is answered too (D10c: waiting
    // for our own gap first could deadlock both sides, QFJ-673); advance_target then
    // leaves it unconsumed (TODO(9.7): queue it).
    fn next_resend(&mut self, resend_req: &Message) -> Result<(), InboundMsgError> {
        self.verify_msg(resend_req)?;
        let seq_check = self.verify_seq_and_poss_dup(resend_req)?;
        // Discard AFTER verify_poss_dup: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
        if matches!(seq_check, SeqCheck::PossDupDuplicate { .. }) {
            return Ok(());
        }
        self.app.on_admin_msg_received(&self.id, resend_req)?;
        // D7f (spec Vol 2: "do not initiate gap fill processing based on a resent
        // ResendRequest"): a PossDup ResendRequest at the expected / too-high seq is
        // a replay of one we already answered — seq bookkeeping only, no resend.
        if is_poss_dup(resend_req) {
            info!("{} PossDup ResendRequest: already answered, not resending", self.id);
            self.advance_target(seq_check)?;
            return Ok(());
        }

        // Range clamping, lenient as QFJ (D7e). N = our next sender seq, so the
        // highest seq we have sent is N − 1. Present-but-out-of-u32 values (e.g. -1)
        // pass the parser's i64 SEQNUM check, hence the 373=6 mapping.
        let next_sender = self.msg_store.next_sender();
        let begin = resend_req
            .get_body_field::<u32>(7)
            .map_err(|_| SessionRejectError::IncorrectDataFormatForValue { tag: 7 })?
            .max(1); // BeginSeqNo 0 → from 1: nothing is stored at 0
        let end = match resend_req
            .get_body_field::<u32>(16)
            .map_err(|_| SessionRejectError::IncorrectDataFormatForValue { tag: 16 })?
        {
            // EndSeqNo 0 means "infinity"; past our last sent seq → clamp to it.
            n if n == 0 || n >= next_sender => next_sender - 1,
            n => n,
        };
        if begin >= next_sender || begin > end {
            // Asks only for unsent seqs, or a backwards range: nothing to resend, no
            // Reject (D7e). Still answered, so still consumed.
            warn!(
                "{} ResendRequest for {}..{} (next sender {}): nothing to resend",
                self.id, begin, end, next_sender
            );
            self.advance_target(seq_check)?;
            return Ok(());
        }

        // TODO(9.10): persist_messages = false → answer the whole range with one
        // GapFill(begin → end + 1) instead of walking the store (D11a).
        // gap_start = the first seq not yet sent or covered by a GapFill. A resendable
        // message beyond it means the seqs in between were skipped → GapFill them.
        let mut gap_start = begin;
        for (seq, wire) in self.msg_store.get(begin, end)? {
            let mut resend = match Message::from_str(&wire, self.data_dict().as_ref()) {
                Ok(msg) => msg,
                Err(e) => {
                    // Our own outbound is never validated (3.9e), so the first parse
                    // of it is here. D7d: log, and let the GapFill cover it.
                    error!("{} stored seq {} failed to re-parse, gap-filling: {e}", self.id, seq);
                    continue;
                }
            };
            let msg_type = resend.get_msg_type().expect("from_str rejects a message without 35");
            // Reject is the only admin message that is resent (spec Vol 2, D7a).
            if is_admin_msg_type(&msg_type) && msg_type != "3" {
                continue;
            }
            // D7b: only the header changes — 43=Y, 122 = the original 52, 52 = now.
            // 34 and the body go out as stored.
            let orig_sending_time = resend.get_header_field::<String>(52).expect(
                "from_str rejects a message without SendingTime(52), a required header field",
            );
            resend.set_header_field(43, "Y");
            resend.set_header_field(122, &orig_sending_time);
            resend.set_sending_time();
            // D7c: the app may veto an app-message resend (e.g. an aged order). It sees
            // the final header (43=Y, 122) but gets a CLONE, so nothing it changes goes
            // out: only 9/10/43/52/122 may differ on a resend (spec Vol 2). Decided
            // BEFORE any GapFill is sent: a vetoed seq just joins the current run.
            // The only on_*_msg_sending call on a resend — none for a resent Reject: the
            // app saw it when it was first sent, and it may not be modified.
            if is_app_msg_type(&msg_type)
                && self.app.on_app_msg_sending(&self.id, &mut resend.clone()).is_err()
            {
                info!(
                    "{} resend of seq {} ({}) vetoed by app, gap-filling",
                    self.id, seq, msg_type
                );
                continue;
            }
            // A failed socket write ends the walk (as QFJ): the connection is dead and
            // the transport will disconnect. The ResendRequest stays unconsumed — its
            // answer is incomplete (D2b) — and the counterparty asks again after
            // reconnecting.
            if seq > gap_start && !self.generate_gap_fill(gap_start, seq)? {
                return Ok(());
            }
            if !self.send_unstored(&mut resend)? {
                return Ok(());
            }
            gap_start = seq + 1;
        }
        if gap_start <= end && !self.generate_gap_fill(gap_start, end + 1)? {
            return Ok(());
        }
        self.advance_target(seq_check)?;
        Ok(())
    }

    // Timer-driven session lifecycle, called periodically by the event loop.
    // Three phases:
    //   1. Pre-logon: initiator sends Logon if in session time, disconnects on timeout
    //   2. Post-logon, outside schedule: initiates graceful Logout
    //   3. Post-logon, in schedule: heartbeat escalation (heartbeat → test request → disconnect)
    // Same split as next_message / route_message: tick_inner does the work and only
    // `?`-propagates; this wrapper is the one place a failure is handled. Every error
    // out of tick_inner is our own send or store failing → disconnect, no Logout.
    pub(crate) fn next_tick(&mut self) {
        if let Err(e) = self.tick_inner() {
            self.disconnect_on_send_failure(&e);
        }
    }

    // The tick body. Each state flag (logon_sent, logout_sent, test_request_counter,
    // last_sent_time) is updated on the line AFTER its send's `?`, so a failed send
    // never records a message as sent.
    fn tick_inner(&mut self) -> Result<(), SendError> {
        let now = Instant::now();
        if self.responder.is_none() || !self.is_active {
            return Ok(());
        }

        // not logged on — initiator tries to connect, acceptor waits
        if !self.state.logon_received {
            if self.schedule.is_session_time() && self.state.is_initiator && !self.state.logon_sent
            {
                // reset_on_logon for an INITIATOR must happen here, before the Logon
                // goes out at seq 1 — resetting on the inbound response instead would
                // rewind the sender seq we just used. reset_sent then tells
                // generate_logon to stamp ResetSeqNumFlag(141=Y) so the peer resets too.
                if self.reset_on_logon {
                    self.reset_session(now)?;
                    self.state.reset_sent = true;
                }
                self.generate_logon()?;
                self.state.logon_sent = true;
            } else if self.state.is_logon_timed_out(now) {
                self.disconnect();
            }
            return Ok(());
        }

        // logged on but session time ended — initiate graceful logout
        if !self.schedule.is_session_time() {
            if !self.state.logout_sent {
                self.generate_logout(None)?;
                self.state.logout_sent = true;
            } else if self.state.is_logout_timed_out(now) {
                self.disconnect();
            }
            return Ok(());
        }

        // logged on, in session time — heartbeat management
        // HeartBtInt 0 = no heartbeats (as QFJ): skip heartbeat / test request / timeout.
        if self.state.heartbeat_interval == 0 {
            return Ok(());
        }
        if self.state.is_timed_out(now) {
            self.disconnect();
        } else if self.state.is_test_request_needed(now) {
            self.generate_test_request("test")?;
            self.state.test_request_counter += 1;
        } else if self.state.is_heartbeat_needed(now) {
            self.generate_heartbeat(None)?;
            self.state.last_sent_time = now;
        }
        Ok(())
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
mod session_tests {
    use super::*;
    use crate::application::Application;
    use crate::errors::{
        BusinessMsgReject, DonotSend, InboundMsgError, RejectLogon, SendError, SessionRejectError,
    };
    use std::collections::VecDeque;
    use std::ops::ControlFlow;
    use std::sync::Mutex;
    use std::time::Duration;

    // Every test session gets a fresh in-memory store (both seqs at 1). Tests set
    // and read seq numbers through `session.msg_store` — the store owns them (D2a).
    fn mem_store() -> Box<dyn MessageStore> {
        Box::new(crate::MemoryStore::new(Utc::now()))
    }

    // Shared state survives after Session drops the responder on disconnect,
    // so tests can still inspect sent messages and disconnect status.
    #[derive(Clone)]
    struct MockState {
        sent_messages: Arc<Mutex<VecDeque<String>>>,
        disconnected: Arc<Mutex<bool>>,
    }

    impl MockState {
        fn new() -> Self {
            Self {
                sent_messages: Arc::new(Mutex::new(VecDeque::new())),
                disconnected: Arc::new(Mutex::new(false)),
            }
        }

        fn sent(&self) -> VecDeque<String> {
            self.sent_messages.lock().unwrap().clone()
        }

        fn is_disconnected(&self) -> bool {
            *self.disconnected.lock().unwrap()
        }
    }

    struct MockResponder {
        state: MockState,
    }

    impl MockResponder {
        fn new(state: MockState) -> Self {
            Self { state }
        }
    }

    impl Responder for MockResponder {
        fn send(&self, msg: &str) -> bool {
            self.state.sent_messages.lock().unwrap().push_back(msg.to_string());
            true
        }

        fn disconnect(&self) {
            *self.state.disconnected.lock().unwrap() = true;
        }
    }

    // Shared, thread-safe record of which callbacks fired. Since the app now
    // moves INTO the session, the test keeps a clone of this handle to inspect
    // calls afterward — the same shared-handle pattern MockState uses for the
    // responder. This is the one real ergonomic cost of app-in-session, and it
    // is small.
    #[derive(Clone)]
    struct AppSpy {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl AppSpy {
        fn new() -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, name: &str) {
            self.calls.lock().unwrap().push(name.to_string());
        }
    }

    struct TestApplication {
        spy: AppSpy,
    }

    impl TestApplication {
        fn new(spy: AppSpy) -> Self {
            Self { spy }
        }
    }

    impl Application for TestApplication {
        fn on_create(&mut self, _session_id: &SessionId) {
            self.spy.record("on_create");
        }
        fn on_logon(&mut self, _session_id: &SessionId) {
            self.spy.record("on_logon");
        }
        fn on_logout(&mut self, _session_id: &SessionId) {
            self.spy.record("on_logout");
        }
        fn on_admin_msg_sending(&mut self, _session_id: &SessionId, _message: &mut Message) {
            self.spy.record("to_admin");
        }
        fn on_admin_msg_received(
            &mut self,
            _session_id: &SessionId,
            _message: &Message,
        ) -> Result<(), RejectLogon> {
            self.spy.record("from_admin");
            Ok(())
        }
        fn on_app_msg_sending(
            &mut self,
            _session_id: &SessionId,
            _message: &mut Message,
        ) -> Result<(), DonotSend> {
            self.spy.record("to_app");
            Ok(())
        }
        fn on_app_msg_received(
            &mut self,
            _session_id: &SessionId,
            _message: Message,
        ) -> Result<Vec<Message>, BusinessMsgReject> {
            self.spy.record("from_app");
            Ok(vec![])
        }
    }

    // Default helper: session with a no-op app inside. Used by tests that don't
    // inspect callbacks (they check sent wire messages or session state).
    fn make_session() -> (Session, MockState) {
        let (session, mock_state, _spy) = make_session_spy();
        (session, mock_state)
    }

    // Session with an inspectable TestApplication inside; returns the spy handle
    // so the test can assert on which callbacks fired.
    fn make_session_spy() -> (Session, MockState, AppSpy) {
        let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
        let state = SessionState::new(30, false, Instant::now());
        let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
        let mock_state = MockState::new();
        let responder = MockResponder::new(mock_state.clone());
        let dd = DataDictionary::default();
        let spy = AppSpy::new();
        let app = Box::new(TestApplication::new(spy.clone()));
        let session = Session::new(
            id,
            state,
            schedule,
            Some(Box::new(responder)),
            dd,
            app,
            None,
            mem_store(),
        );
        (session, mock_state, spy)
    }

    #[test]
    fn test_dispatch_to_app_dispatches_admin_to_from_admin() {
        let (mut session, _, app) = make_session_spy();
        let msg = Message::new();

        for msg_type in &["0", "1", "2", "3", "4", "5", "A"] {
            session.dispatch_to_app(msg_type, msg.clone()).unwrap();
        }

        let calls = app.calls();
        assert_eq!(calls.len(), 7);
        assert!(calls.iter().all(|c| c == "from_admin"));
    }

    #[test]
    fn test_dispatch_to_app_dispatches_app_to_from_app() {
        let (mut session, _, app) = make_session_spy();
        let msg = Message::new();

        for msg_type in &["D", "8", "G", "AE"] {
            session.dispatch_to_app(msg_type, msg.clone()).unwrap();
        }

        let calls = app.calls();
        assert_eq!(calls.len(), 4);
        assert!(calls.iter().all(|c| c == "from_app"));
    }

    #[test]
    fn test_is_admin_msg_type() {
        for t in &["0", "1", "2", "3", "4", "5", "A"] {
            assert!(is_admin_msg_type(t), "{} should be admin", t);
        }
        for t in &["D", "8", "G", "AE", "B", "7"] {
            assert!(!is_admin_msg_type(t), "{} should not be admin", t);
        }
    }

    #[test]
    fn test_valid_logon_state_before_logon() {
        let (session, _) = make_session();
        assert!(session.valid_logon_state("A"));
        assert!(!session.valid_logon_state("0"));
        assert!(!session.valid_logon_state("D"));
    }

    #[test]
    fn test_valid_logon_state_after_logon() {
        let (mut session, _) = make_session();
        session.state.logon_received = true;
        assert!(session.valid_logon_state("A"));
        assert!(session.valid_logon_state("0"));
        assert!(session.valid_logon_state("D"));
        assert!(session.valid_logon_state("5"));
    }

    #[test]
    fn test_valid_logon_state_during_logout() {
        let (mut session, _) = make_session();
        session.state.logon_received = true;
        session.state.logout_sent = true;
        assert!(session.valid_logon_state("5"));
        assert!(session.valid_logon_state("4"));
        // 9.6: the logout initiator must still answer a ResendRequest (spec Vol 2).
        assert!(session.valid_logon_state("2"));
        assert!(!session.valid_logon_state("0"));
        assert!(!session.valid_logon_state("D"));
    }

    // A Logon (35=A) also gets the body fields a real one always carries —
    // EncryptMethod(98) and HeartBtInt(108), both dictionary-required, so the parser
    // never hands the session a Logon without them. 108=30, the session default, so
    // tests that don't care about the interval see no change from adopting it.
    fn make_msg(msg_type: &str, sender: &str, target: &str, seq_num: u32) -> Message {
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, msg_type);
        msg.set_header_field(49, sender);
        msg.set_header_field(56, target);
        msg.set_header_field(34, seq_num.to_string());
        if msg_type == "A" {
            msg.set_body_field(98, "0");
            msg.set_body_field(108, "30");
        }
        msg
    }

    #[test]
    fn test_verify_msg_passes_valid_logon() {
        let (mut session, _) = make_session();
        let msg = make_msg("A", "TARGET", "SENDER", 1);
        assert!(session.verify_msg(&msg).is_ok());
    }

    #[test]
    fn test_verify_msg_rejects_begin_string_mismatch() {
        let (mut session, _) = make_session();
        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        msg.set_header_field(8, "FIX.4.4");
        assert!(session.verify_msg(&msg).is_err());
    }

    #[test]
    fn test_verify_msg_rejects_non_logon_before_logon() {
        let (mut session, _) = make_session();
        let msg = make_msg("D", "TARGET", "SENDER", 1);
        assert!(session.verify_msg(&msg).is_err());
    }

    #[test]
    fn test_verify_msg_rejects_compid_mismatch() {
        let (mut session, _) = make_session();
        session.state.logon_received = true;
        let msg = make_msg("D", "WRONG", "SENDER", 1);
        assert!(session.verify_msg(&msg).is_err());
    }

    // Too low without PossDupFlag=Y: fatal (spec Vol 2 test 2c).
    #[test]
    fn test_verify_seq_number_rejects_low_seq_num() {
        let (mut session, _) = make_session();
        session.msg_store.set_next_target(5).unwrap();
        assert!(matches!(
            session.verify_seq_number(3, false),
            Err(InboundMsgError::SeqNumTooLow {
                received: 3,
                expected: 5
            })
        ));
    }

    // Too low WITH PossDupFlag=Y: a resend we already processed — Ok, not fatal,
    // carrying both numbers (Logon turns it back into SeqNumTooLow with them).
    #[test]
    fn test_verify_seq_number_too_low_poss_dup_is_duplicate() {
        let (mut session, _) = make_session();
        session.msg_store.set_next_target(5).unwrap();
        assert_eq!(
            session.verify_seq_number(3, true).unwrap(),
            SeqCheck::PossDupDuplicate {
                expected: 5,
                received: 3
            }
        );
    }

    // PossDupFlag only changes the too-low outcome: at the expected seq and too high
    // it's the same answer as without it.
    #[test]
    fn test_verify_seq_number_poss_dup_ignored_unless_too_low() {
        let (mut session, _) = make_session();
        session.msg_store.set_next_target(5).unwrap();
        assert_eq!(session.verify_seq_number(5, true).unwrap(), SeqCheck::Expected);
        assert_eq!(
            session.verify_seq_number(9, true).unwrap(),
            SeqCheck::TooHigh {
                expected: 5,
                received: 9
            }
        );
    }

    // Too high is not an error: it comes back in Ok, with both numbers for 9.7.
    #[test]
    fn test_verify_seq_number_too_high_is_ok_too_high() {
        let (session, _) = make_session();
        assert_eq!(
            session.verify_seq_number(10, false).unwrap(),
            SeqCheck::TooHigh {
                expected: 1,
                received: 10
            }
        );
    }

    // D2b: verify_seq_number only CHECKS. The advance is the handler's last step.
    #[test]
    fn test_verify_seq_number_expected_does_not_advance() {
        let (session, _) = make_session();
        assert_eq!(session.verify_seq_number(1, false).unwrap(), SeqCheck::Expected);
        assert_eq!(session.msg_store.next_target(), 1, "check only, no advance");
    }

    #[test]
    fn test_verify_msg_resets_test_request_counter() {
        let (mut session, _) = make_session();
        session.state.logon_received = true;
        session.state.test_request_counter = 3;

        let msg = make_msg("D", "TARGET", "SENDER", 1);
        session.verify_msg(&msg).unwrap();
        assert_eq!(session.state.test_request_counter, 0);
    }

    #[test]
    fn test_next_logon_sets_logon_received() {
        let (mut session, _) = make_session();
        session.is_active = true;
        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        session.next_logon(&mut msg).unwrap();
        assert!(session.state.logon_received);
    }

    #[test]
    fn test_next_logon_acceptor_sends_logon_response() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;
        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        session.next_logon(&mut msg).unwrap();

        assert!(session.state.logon_sent);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "A"));
    }

    #[test]
    fn test_next_logon_initiator_does_not_send_logon_response() {
        let (mut session, mock_state) = make_initiator_session();
        session.is_active = true;

        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        session.next_logon(&mut msg).unwrap();

        assert!(mock_state.sent().is_empty());
    }

    // --- HeartBtInt(108) on Logon ---
    //
    // FIX 4.3 VOL-2: HeartBtInt is "specified by the Logon initiator and echoed back by
    // the Logon acceptor ... the same HeartBtInt value is used by both sides". So an
    // acceptor adopts the initiator's 108 — for its reply and its own timers — while an
    // initiator keeps the value it sent. A missing or non-INT 108 never gets here (the
    // parser rejects it); a negative or out-of-range INT does, and rejects the logon.
    // Each acceptor test starts from interval 5 (a "configured" value) and logs on with
    // a different one, so adopting vs. keeping can't pass by coincidence.

    // A Logon (as the counterparty sends it) with HeartBtInt(108) set to `hb`.
    fn logon_with_heart_bt_int(hb: &str) -> Message {
        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        msg.set_body_field(108, hb);
        msg
    }

    // The acceptor takes the initiator's interval and echoes it in its confirming Logon.
    #[test]
    fn test_acceptor_adopts_and_echoes_initiators_heart_bt_int() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;
        session.state.heartbeat_interval = 5;

        let flow = session.next_message(logon_with_heart_bt_int("60"));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert_eq!(session.state.heartbeat_interval, 60);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "A"));
        assert!(sent_message_contains(&sent[0], 108, "60"));
    }

    // The adopted interval drives the acceptor's own timers: 10s of silence is past the
    // configured 5 (heartbeat / test request due) but well inside the initiator's 60.
    // This is the live symptom (2026-11-21, Banzai 108=30 vs fix-rs 5): a TestRequest
    // every ~7s because each side timed out on a different interval.
    #[test]
    fn test_acceptor_timers_use_adopted_heart_bt_int() {
        let (mut session, _) = make_session();
        session.is_active = true;
        session.state.heartbeat_interval = 5;
        assert_eq!(session.next_message(logon_with_heart_bt_int("60")), ControlFlow::Continue(()));

        let quiet_send = session.state.last_sent_time + Duration::from_secs(10);
        let quiet_recv = session.state.last_received_time + Duration::from_secs(10);
        assert!(!session.state.is_heartbeat_needed(quiet_send));
        assert!(!session.state.is_test_request_needed(quiet_recv));
        // ...and still due at the adopted interval.
        let at_interval = session.state.last_sent_time + Duration::from_secs(60);
        assert!(session.state.is_heartbeat_needed(at_interval));
    }

    // 0 is a valid HeartBtInt (no heartbeats); it's adopted and echoed like any other.
    #[test]
    fn test_acceptor_adopts_zero_heart_bt_int() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;
        session.state.heartbeat_interval = 5;

        assert_eq!(session.next_message(logon_with_heart_bt_int("0")), ControlFlow::Continue(()));
        assert_eq!(session.state.heartbeat_interval, 0);
        assert!(sent_message_contains(&mock_state.sent()[0], 108, "0"));
    }

    // A HeartBtInt that's a valid FIX INT but not a valid interval rejects the logon:
    // negative (QFJ: "HeartBtInt must not be negative"), and one past u32::MAX (parses as
    // the parser's i64, doesn't fit the session's u32). Same outcome as an app veto:
    // Logout(35=5) with a Text(58) reason, disconnect, no confirming Logon, the logon
    // never completes and the configured interval is untouched. Rejected before the app
    // callback, so the application never sees the Logon.
    #[test]
    fn test_acceptor_rejects_invalid_heart_bt_int() {
        for hb in ["-30", "4294967296"] {
            let (mut session, mock_state, app) = make_session_spy();
            session.is_active = true;
            session.state.heartbeat_interval = 5;

            let flow = session.next_message(logon_with_heart_bt_int(hb));

            assert_eq!(flow, ControlFlow::Break(()), "108={hb}");
            assert!(mock_state.is_disconnected(), "108={hb}");
            let sent = mock_state.sent();
            assert_eq!(sent.len(), 1, "108={hb}: only a Logout goes out");
            assert!(sent_message_contains(&sent[0], 35, "5"), "108={hb}");
            assert!(sent[0].contains("\x0158="), "108={hb}: Logout carries a reason");
            assert!(!session.state.logon_received, "108={hb}: logon never completes");
            // Engine checks run before the app: it never saw (let alone approved) the Logon.
            assert!(!app.calls().contains(&"from_admin".to_string()), "108={hb}");
            assert!(!app.calls().contains(&"on_logon".to_string()), "108={hb}");
            assert_eq!(session.state.heartbeat_interval, 5, "108={hb}");
        }
    }

    // The initiator chose the interval when it sent its Logon; the acceptor's echo
    // doesn't change it, even if it disagrees.
    #[test]
    fn test_initiator_keeps_its_own_heart_bt_int() {
        let (mut session, _) = make_initiator_session();
        session.is_active = true;
        session.state.heartbeat_interval = 5;

        session.next_logon(&mut logon_with_heart_bt_int("60")).unwrap();

        assert_eq!(session.state.heartbeat_interval, 5);
    }

    #[test]
    fn test_next_logon_calls_from_admin_and_on_logon() {
        let (mut session, _, app) = make_session_spy();
        session.is_active = true;

        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        session.next_logon(&mut msg).unwrap();

        let calls = app.calls();
        assert!(calls.contains(&"from_admin".to_string()));
        assert!(calls.contains(&"on_logon".to_string()));
    }

    #[test]
    fn test_next_logon_rejects_inactive_session() {
        let (mut session, _) = make_session();
        session.is_active = false;
        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        assert!(session.next_logon(&mut msg).is_err());
        assert!(!session.state.logon_received);
    }

    #[test]
    fn test_next_logon_resets_seq_nums_on_reset_flag() {
        let (mut session, _) = make_session();
        session.is_active = true;
        session.msg_store.set_next_target(10).unwrap();
        session.msg_store.set_next_sender(15).unwrap();

        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        msg.set_body_field(141, "Y");
        session.next_logon(&mut msg).unwrap();

        assert!(session.state.logon_received);
    }

    // --- 8.7: reset_on_logon timing for initiators ---

    // An initiator with reset_on_logon must reset BEFORE sending its Logon (so it
    // goes out at seq 1 with 141=Y), and must NOT rewind its sender seq when the
    // peer's Logon response echoes 141=Y back.
    #[test]
    fn test_initiator_reset_on_logon_keeps_sender_seq_monotonic() {
        let (mut session, mock_state) = make_initiator_session();
        session.is_active = true;
        session.reset_on_logon = true;
        // Pretend a prior session left non-1 sequence numbers.
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(10).unwrap();

        // Tick: resets to 1, sends Logon(35=A, 141=Y) at seq 1, advances sender to 2.
        session.next_tick();
        assert!(session.state.logon_sent);
        assert!(session.state.reset_sent);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "A"));
        assert!(sent_message_contains(&sent[0], 141, "Y"));
        assert!(sent_message_contains(&sent[0], 34, "1"));
        assert_eq!(session.msg_store.next_sender(), 2);

        // Inbound Logon response carrying 141=Y at seq 1 — an acknowledgement, not a
        // trigger to reset again. Sender must stay at 2 (not rewind to 1).
        let mut response = make_msg("A", "TARGET", "SENDER", 1);
        response.set_body_field(141, "Y");
        session.next_logon(&mut response).unwrap();

        assert!(session.state.logon_received);
        assert_eq!(session.msg_store.next_sender(), 2, "sender seq must not rewind");
        assert_eq!(session.msg_store.next_target(), 2);
    }

    // generate_logon stamps 141=Y only during a reset handshake — absent otherwise.
    #[test]
    fn test_generate_logon_omits_reset_flag_without_handshake() {
        let (mut session, mock_state) = make_session(); // acceptor, no reset
        session.generate_logon().unwrap();
        let sent = mock_state.sent();
        assert!(sent_message_contains(&sent[0], 35, "A"));
        assert!(!sent[0].contains("\x01141="), "141 must be absent without a reset handshake");
    }

    // An ACCEPTOR still resets on the inbound Logon (reset_on_logon) — but with no
    // inbound 141 its response carries none either (QFJ echoes only when requested).
    #[test]
    fn test_acceptor_reset_on_logon_resets_without_echoing_flag() {
        let (mut session, mock_state) = make_session(); // is_initiator = false
        session.is_active = true;
        session.reset_on_logon = true;
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(10).unwrap();

        let mut msg = make_msg("A", "TARGET", "SENDER", 1); // no 141
        session.next_logon(&mut msg).unwrap();

        assert!(session.state.logon_received);
        // reset to 1, then the Logon response went out at seq 1 → sender advanced to 2.
        assert_eq!(session.msg_store.next_sender(), 2);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(!sent[0].contains("\x01141="), "no inbound 141 => no echo");
    }

    // An ACCEPTOR that receives 141=Y resets and echoes 141=Y in its Logon response.
    #[test]
    fn test_acceptor_echoes_reset_flag_when_requested() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;
        session.msg_store.set_next_target(10).unwrap();

        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        msg.set_body_field(141, "Y");
        session.next_logon(&mut msg).unwrap();

        assert!(session.state.logon_received);
        let sent = mock_state.sent();
        assert!(sent_message_contains(&sent[0], 141, "Y"), "acceptor should echo 141=Y");
    }

    fn sent_message_contains(wire: &str, tag: u32, expected_value: &str) -> bool {
        let prefix = format!("{}=", tag);
        wire.split('\x01')
            .find(|seg| seg.starts_with(&prefix))
            .map(|seg| &seg[prefix.len()..] == expected_value)
            .unwrap_or(false)
    }

    #[test]
    fn test_generate_logon_sends_correct_message() {
        let (mut session, mock_state) = make_session();
        session.generate_logon().unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);

        let wire = &sent[0];
        assert!(sent_message_contains(wire, 8, "FIX.4.3"));
        assert!(sent_message_contains(wire, 35, "A"));
        assert!(sent_message_contains(wire, 49, "SENDER"));
        assert!(sent_message_contains(wire, 56, "TARGET"));
        assert!(sent_message_contains(wire, 34, "1"));
        assert!(sent_message_contains(wire, 108, "30"));
    }

    #[test]
    fn test_generate_logon_calls_to_admin() {
        let (mut session, _, app) = make_session_spy();
        session.generate_logon().unwrap();

        let calls = app.calls();
        assert_eq!(calls, vec!["to_admin"]);
    }

    #[test]
    fn test_generate_logon_increments_seq_num() {
        let (mut session, _) = make_session();
        assert_eq!(session.msg_store.next_sender(), 1);
        session.generate_logon().unwrap();
        assert_eq!(session.msg_store.next_sender(), 2);
    }

    // --- generate_reject / reject_message ---

    #[test]
    fn test_generate_reject_sends_correct_message() {
        let (mut session, mock_state) = make_session();
        // A field-level reason carries a tag → RefTagID(371) should appear;
        // ValueOutOfRange's tag-373 code is 5.
        session.generate_reject(7, SessionRejectError::ValueOutOfRange { tag: 55 }).unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        let wire = &sent[0];
        assert!(sent_message_contains(wire, 35, "3")); // MsgType = Reject
        assert!(sent_message_contains(wire, 45, "7")); // RefSeqNum = offending seq
        assert!(sent_message_contains(wire, 373, "5")); // SessionRejectReason
        assert!(sent_message_contains(wire, 371, "55")); // RefTagID
        // standard header still stamped by initialize_header
        assert!(sent_message_contains(wire, 8, "FIX.4.3"));
        assert!(sent_message_contains(wire, 49, "SENDER"));
        assert!(sent_message_contains(wire, 56, "TARGET"));
    }

    #[test]
    fn test_generate_reject_message_bearing_reason_sets_text_no_reftag() {
        let (mut session, mock_state) = make_session();
        // `Other` carries a message (→ Text 58) and no tag (→ no RefTagID 371).
        session
            .generate_reject(
                3,
                SessionRejectError::Other {
                    msg: "bad thing".into(),
                },
            )
            .unwrap();

        let sent = mock_state.sent();
        let wire = &sent[0];
        assert!(sent_message_contains(wire, 35, "3"));
        assert!(sent_message_contains(wire, 373, "99")); // Other → 99
        assert!(sent_message_contains(wire, 58, "bad thing")); // Text
        assert!(!wire.contains("\x01371=")); // no RefTagID
    }

    #[test]
    fn test_generate_reject_increments_only_sender_seq() {
        // generate_reject is a pure outbound builder: send_raw bumps the sender
        // seq, but it must NOT touch the target seq (that's reject_message's job).
        let (mut session, _) = make_session();
        assert_eq!(session.msg_store.next_sender(), 1);
        assert_eq!(session.msg_store.next_target(), 1);

        session.generate_reject(1, SessionRejectError::InvalidMessageType).unwrap();

        assert_eq!(session.msg_store.next_sender(), 2);
        assert_eq!(session.msg_store.next_target(), 1); // unchanged
    }

    #[test]
    fn test_reject_message_sends_reject_and_advances_target_seq() {
        // reject_message = generate_reject + advance the target seq (the message
        // was received and consumed even though rejected).
        let (mut session, mock_state) = make_session();
        assert_eq!(session.msg_store.next_target(), 1);

        session.reject_message(1, SessionRejectError::UndefinedTag { tag: 9999 }).unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "3"));
        assert!(sent_message_contains(&sent[0], 373, "3")); // UndefinedTag → 3
        assert!(sent_message_contains(&sent[0], 371, "9999")); // RefTagID
        assert_eq!(session.msg_store.next_target(), 2); // advanced
    }

    #[test]
    fn test_generate_logout_with_reason() {
        let (mut session, mock_state) = make_session();
        session.generate_logout(Some("Session ended")).unwrap();

        let sent = mock_state.sent();
        let wire = &sent[0];
        assert!(sent_message_contains(wire, 35, "5"));
        assert!(sent_message_contains(wire, 58, "Session ended"));
    }

    #[test]
    fn test_generate_logout_without_reason() {
        let (mut session, mock_state) = make_session();
        session.generate_logout(None).unwrap();

        let sent = mock_state.sent();
        let wire = &sent[0];
        assert!(sent_message_contains(wire, 35, "5"));
        assert!(!sent_message_contains(wire, 58, ""));
    }

    #[test]
    fn test_generate_heartbeat_without_test_req_id() {
        let (mut session, mock_state) = make_session();
        session.generate_heartbeat(None).unwrap();

        let sent = mock_state.sent();
        let wire = &sent[0];
        assert!(sent_message_contains(wire, 35, "0"));
        assert!(!wire.contains("112="));
    }

    #[test]
    fn test_generate_heartbeat_with_test_req_id() {
        let (mut session, mock_state) = make_session();
        session.generate_heartbeat(Some("TEST123")).unwrap();

        let sent = mock_state.sent();
        let wire = &sent[0];
        assert!(sent_message_contains(wire, 35, "0"));
        assert!(sent_message_contains(wire, 112, "TEST123"));
    }

    #[test]
    fn test_generate_test_request() {
        let (mut session, mock_state) = make_session();
        session.generate_test_request("REQ456").unwrap();

        let sent = mock_state.sent();
        let wire = &sent[0];
        assert!(sent_message_contains(wire, 35, "1"));
        assert!(sent_message_contains(wire, 112, "REQ456"));
    }

    #[test]
    fn test_multiple_generates_increment_seq_nums() {
        let (mut session, mock_state) = make_session();
        assert_eq!(session.msg_store.next_sender(), 1);

        session.generate_logon().unwrap();
        session.generate_heartbeat(None).unwrap();
        session.generate_test_request("T1").unwrap();
        session.generate_logout(None).unwrap();

        assert_eq!(session.msg_store.next_sender(), 5);

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 4);
        assert!(sent_message_contains(&sent[0], 34, "1"));
        assert!(sent_message_contains(&sent[1], 34, "2"));
        assert!(sent_message_contains(&sent[2], 34, "3"));
        assert!(sent_message_contains(&sent[3], 34, "4"));
    }

    fn make_logged_on_session() -> (Session, MockState) {
        let (mut session, mock_state) = make_session();
        session.is_active = true;
        session.state.logon_received = true;
        (session, mock_state)
    }

    fn make_logged_on_session_spy() -> (Session, MockState, AppSpy) {
        let (mut session, mock_state, spy) = make_session_spy();
        session.is_active = true;
        session.state.logon_received = true;
        (session, mock_state, spy)
    }

    // --- next_heartbeat tests ---

    #[test]
    fn test_next_heartbeat_increments_target_seq_num() {
        let (mut session, _) = make_logged_on_session();
        assert_eq!(session.msg_store.next_target(), 1);

        let mut msg = make_msg("0", "TARGET", "SENDER", 1);
        session.next_heartbeat(&mut msg).unwrap();
        assert_eq!(session.msg_store.next_target(), 2);
    }

    #[test]
    fn test_next_heartbeat_calls_from_admin() {
        let (mut session, _, app) = make_logged_on_session_spy();

        let mut msg = make_msg("0", "TARGET", "SENDER", 1);
        session.next_heartbeat(&mut msg).unwrap();

        let calls = app.calls();
        assert_eq!(calls, vec!["from_admin"]);
    }

    #[test]
    fn test_next_heartbeat_does_not_send_response() {
        let (mut session, mock_state) = make_logged_on_session();

        let mut msg = make_msg("0", "TARGET", "SENDER", 1);
        session.next_heartbeat(&mut msg).unwrap();

        assert!(mock_state.sent().is_empty());
    }

    // --- next_test_request tests ---

    #[test]
    fn test_next_test_request_sends_heartbeat_with_echoed_test_req_id() {
        let (mut session, mock_state) = make_logged_on_session();

        let mut msg = make_msg("1", "TARGET", "SENDER", 1);
        msg.set_body_field(112, "TEST123");
        session.next_test_request(&mut msg).unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "0"));
        assert!(sent_message_contains(&sent[0], 112, "TEST123"));
    }

    #[test]
    fn test_next_test_request_without_test_req_id() {
        let (mut session, mock_state) = make_logged_on_session();

        let mut msg = make_msg("1", "TARGET", "SENDER", 1);
        session.next_test_request(&mut msg).unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "0"));
        assert!(!sent[0].contains("112="));
    }

    #[test]
    fn test_next_test_request_increments_target_seq_num() {
        let (mut session, _) = make_logged_on_session();

        let mut msg = make_msg("1", "TARGET", "SENDER", 1);
        session.next_test_request(&mut msg).unwrap();
        assert_eq!(session.msg_store.next_target(), 2);
    }

    // --- next_logout tests ---

    #[test]
    fn test_next_logout_resets_flags_after_disconnect() {
        let (mut session, _) = make_logged_on_session();

        let mut msg = make_msg("5", "TARGET", "SENDER", 1);
        session.next_logout(&mut msg).unwrap();
        // disconnect() resets all logon/logout flags — session is back to pre-logon state
        assert!(!session.state.logout_received);
        assert!(!session.state.logon_received);
        assert!(!session.state.logout_sent);
        assert!(!session.state.logon_sent);
    }

    #[test]
    fn test_next_logout_sends_response_when_not_initiated() {
        let (mut session, mock_state) = make_logged_on_session();

        let mut msg = make_msg("5", "TARGET", "SENDER", 1);
        session.next_logout(&mut msg).unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"));
    }

    #[test]
    fn test_next_logout_no_response_when_we_initiated() {
        let (mut session, mock_state) = make_logged_on_session();
        session.state.logout_sent = true;

        let mut msg = make_msg("5", "TARGET", "SENDER", 1);
        session.next_logout(&mut msg).unwrap();

        assert!(mock_state.sent().is_empty());
    }

    #[test]
    fn test_next_logout_disconnects() {
        let (mut session, mock_state) = make_logged_on_session();

        let mut msg = make_msg("5", "TARGET", "SENDER", 1);
        session.next_logout(&mut msg).unwrap();

        assert!(mock_state.is_disconnected());
    }

    #[test]
    fn test_next_logout_calls_on_logout() {
        let (mut session, _, app) = make_logged_on_session_spy();

        let mut msg = make_msg("5", "TARGET", "SENDER", 1);
        session.next_logout(&mut msg).unwrap();

        let calls = app.calls();
        assert!(calls.contains(&"on_logout".to_string()));
    }

    // --- next_message default branch (app messages) ---

    #[test]
    fn test_next_message_app_msg_calls_from_app() {
        let (mut session, _, app) = make_logged_on_session_spy();

        let msg = make_msg("D", "TARGET", "SENDER", 1);
        assert_eq!(session.next_message(msg), ControlFlow::Continue(()));

        let calls = app.calls();
        assert_eq!(calls, vec!["from_app"]);
    }

    #[test]
    fn test_next_message_app_msg_increments_target_seq_num() {
        let (mut session, _) = make_logged_on_session();

        let msg = make_msg("D", "TARGET", "SENDER", 1);
        assert_eq!(session.next_message(msg), ControlFlow::Continue(()));
        assert_eq!(session.msg_store.next_target(), 2);
    }

    // --- 7.3c: next_message classify + act (ControlFlow) ---
    //
    // Contract these encode (build the classifier to satisfy them):
    //   next_message(&mut self, Message) -> ControlFlow<()>
    //     Continue(()) => keep reading (processed OK, or a recoverable Reject was sent)
    //     Break(())    => session torn down (fatal error, or any pre-logon error)
    //   post-logon MissingHeaderField -> Reject(35=3) w/ RequiredTagMissing, keep alive
    //   post-logon fatal (CompIdMismatch, ...) -> Logout(35=5) + disconnect
    //   pre-logon ANY error            -> disconnect, NO Reject (Reject is post-logon)
    //   AppError (from on_app_msg_received) -> swallowed in dispatch_to_app, no teardown

    // App whose on_app_msg_received always fails — exercises the AppError path.
    struct FailingApp;
    impl Application for FailingApp {
        fn on_create(&mut self, _s: &SessionId) {}
        fn on_logon(&mut self, _s: &SessionId) {}
        fn on_logout(&mut self, _s: &SessionId) {}
        fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
        fn on_admin_msg_received(
            &mut self,
            _s: &SessionId,
            _m: &Message,
        ) -> Result<(), RejectLogon> {
            Ok(())
        }
        fn on_app_msg_sending(
            &mut self,
            _s: &SessionId,
            _m: &mut Message,
        ) -> Result<(), DonotSend> {
            Ok(())
        }
        fn on_app_msg_received(
            &mut self,
            _s: &SessionId,
            _m: Message,
        ) -> Result<Vec<Message>, BusinessMsgReject> {
            Err(BusinessMsgReject::UnknownMessageTye {
                msg_type: "D".to_string(),
            })
        }
    }

    // An otherwise-well-formed header message of `msg_type` with one header tag omitted.
    fn make_msg_missing(msg_type: &str, missing_tag: u32) -> Message {
        let mut msg = Message::new();
        for (tag, val) in [
            (8u32, "FIX.4.3"),
            (35, msg_type),
            (49, "TARGET"),
            (56, "SENDER"),
        ] {
            if tag != missing_tag {
                msg.set_header_field(tag, val);
            }
        }
        msg.set_header_field(34, "1");
        msg
    }

    // Recoverable: a post-logon app message missing a required header field is
    // Rejected on the wire and the connection stays up. Target seq advances once.
    #[test]
    fn test_next_message_recoverable_field_error_rejects_and_continues() {
        let (mut session, mock_state) = make_logged_on_session();
        let msg = make_msg_missing("D", 49); // NewOrderSingle missing SenderCompID

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "3")); // Reject
        assert!(sent_message_contains(&sent[0], 45, "1")); // RefSeqNum
        assert!(sent_message_contains(&sent[0], 373, "1")); // RequiredTagMissing
        assert!(sent_message_contains(&sent[0], 371, "49")); // RefTagID
        assert!(!mock_state.is_disconnected());
        assert_eq!(session.msg_store.next_target(), 2); // advanced exactly once
    }

    // Fatal: a post-logon CompID mismatch triggers a Logout and disconnect.
    #[test]
    fn test_next_message_fatal_error_logs_out_and_disconnects() {
        let (mut session, mock_state) = make_logged_on_session();
        let msg = make_msg("D", "WRONG", "SENDER", 1); // bad SenderCompID

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5")); // Logout
        assert!(mock_state.is_disconnected());
    }

    // Pre-logon gate: an error that would be a recoverable Reject post-logon must
    // instead disconnect (a Reject is a post-logon concept), with nothing rejected.
    #[test]
    fn test_next_message_pre_logon_error_disconnects_without_reject() {
        let (mut session, mock_state) = make_session();
        session.is_active = true; // but logon_received stays false
        let msg = make_msg_missing("A", 49); // Logon missing SenderCompID

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        assert!(mock_state.sent().iter().all(|w| !sent_message_contains(w, 35, "3")));
    }

    // A business-reject error from on_app_msg_received must NOT tear down the
    // session: the engine replies with a BusinessMessageReject (35=j) and keeps
    // reading. No session Reject (35=3) or Logout (35=5) is involved.
    #[test]
    fn test_next_message_app_error_business_rejects_without_teardown() {
        let (mut session, mock_state) = make_logged_on_session_with_app(Box::new(FailingApp));
        let msg = make_msg("D", "TARGET", "SENDER", 1); // valid header; app errors

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(!mock_state.is_disconnected());
        let sent = mock_state.sent();
        // A BusinessMessageReject went out — but not a session Reject/Logout.
        assert!(sent.iter().any(|w| sent_message_contains(w, 35, "j")));
        assert!(
            sent.iter()
                .all(|w| !sent_message_contains(w, 35, "3") && !sent_message_contains(w, 35, "5"))
        );
    }

    // App that vetoes every logon in on_admin_msg_received — exercises the
    // LogonRejected path (the only source of SessionError::LogonRejected).
    struct RejectingApp;
    impl Application for RejectingApp {
        fn on_create(&mut self, _s: &SessionId) {}
        fn on_logon(&mut self, _s: &SessionId) {}
        fn on_logout(&mut self, _s: &SessionId) {}
        fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
        fn on_admin_msg_received(
            &mut self,
            _s: &SessionId,
            _m: &Message,
        ) -> Result<(), RejectLogon> {
            Err(RejectLogon::new("logon vetoed by application"))
        }
        fn on_app_msg_sending(
            &mut self,
            _s: &SessionId,
            _m: &mut Message,
        ) -> Result<(), DonotSend> {
            Ok(())
        }
        fn on_app_msg_received(
            &mut self,
            _s: &SessionId,
            _m: Message,
        ) -> Result<Vec<Message>, BusinessMsgReject> {
            Ok(vec![])
        }
    }

    // Like make_logged_on_session_with_app, but leaves the session in the
    // pre-logon state (logon_received == false) so the inbound Logon actually
    // runs through next_logon.
    fn make_pre_logon_session_with_app(app: Box<dyn Application>) -> (Session, MockState) {
        let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
        let state = SessionState::new(30, false, Instant::now());
        let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
        let mock_state = MockState::new();
        let responder = MockResponder::new(mock_state.clone());
        let dd = DataDictionary::default();
        let mut session = Session::new(
            id,
            state,
            schedule,
            Some(Box::new(responder)),
            dd,
            app,
            None,
            mem_store(),
        );
        session.is_active = true; // logon_received stays false — pre-logon
        (session, mock_state)
    }

    // Pre-logon LogonRejected: the app vetoes the logon in on_admin_msg_received.
    // Unlike the bad-identity pre-logon errors (which disconnect silently, per FIX
    // 4.3 VOL-2's security exception), a logon rejection sends a Logout(35=5)
    // carrying the reason as Text(58) *before* disconnecting — matching the spec's
    // recommended behavior and QuickFIX/J. The rejected Logon was answered, so it is
    // consumed: on_inbound_error's LogonRejected arm advances the target exactly once
    // (the handler's own advance never ran — the veto `?`-returned before it).
    #[test]
    fn test_next_message_logon_rejected_sends_logout_then_disconnects() {
        let (mut session, mock_state) = make_pre_logon_session_with_app(Box::new(RejectingApp));
        let msg = make_msg("A", "TARGET", "SENDER", 1); // in-sequence Logon

        let flow = session.next_message(msg);

        // Fatal: the session is torn down and logon never completed.
        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        assert!(!session.state.logon_received);

        // Exactly one message went out: a Logout (35=5) with a Text(58) reason —
        // NOT a Reject (35=3) and NOT a confirming Logon (35=A).
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"));
        assert!(!sent_message_contains(&sent[0], 35, "3"));
        assert!(!sent_message_contains(&sent[0], 35, "A"));
        assert!(sent[0].contains("\x0158="), "Logout should carry a Text(58) reason");

        // The rejected Logon was consumed: inbound seq advanced exactly once
        // (in verify_seq_number, before the veto) and was not double-counted here.
        assert_eq!(session.msg_store.next_target(), 2);
    }

    // Pre-logon security exception (FIX 4.3 VOL-2): a Logon whose CompIDs don't
    // match must disconnect SILENTLY — no Logout — so an unauthorized connection
    // attempt learns nothing about which CompIDs/FIX versions are valid. This is
    // the deliberate contrast with LogonRejected (which DOES send a Logout), and
    // it locks in the pre-logon gate's carve-out so a refactor can't regress it.
    #[test]
    fn test_next_message_logon_compid_mismatch_disconnects_silently() {
        let (mut session, mock_state) = make_session();
        session.is_active = true; // logon_received stays false
        let msg = make_msg("A", "WRONG", "SENDER", 1); // wrong SenderCompID(49)

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        assert!(!session.state.logon_received);
        // Nothing went out — not a Logout(35=5), not a Reject(35=3).
        assert!(mock_state.sent().is_empty(), "bad-identity logon must be silent");
    }

    // Response-building for EVERY non-garbled reject reason, including the ones the
    // parser doesn't emit yet (audit Groups A/B). Guarantees that if any of them
    // ever arises, reject_message builds a correct Reject(35=3): SessionRejectReason
    // (373) = the reason's wire code, RefTagID(371) for tag-bearing reasons, Text(58)
    // for message-bearing ones, and RefSeqNum(45) echoed. Garbled markers
    // (InvalidBodyLength/InvalidChecksum) are excluded — they are dropped, never
    // rejected (see the harness garbled test).
    #[test]
    fn test_reject_message_builds_correct_reject_for_every_reason() {
        let reasons = [
            SessionRejectError::InvalidTag { tag: 1 },
            SessionRejectError::RequiredTagMissing { tag: 35 },
            SessionRejectError::TagNotDefinedForMsgType { tag: 44 },
            SessionRejectError::UndefinedTag { tag: 99 },
            SessionRejectError::TagSpecifiedWithoutValue { tag: 58 },
            SessionRejectError::ValueOutOfRange { tag: 54 },
            SessionRejectError::IncorrectDataFormatForValue { tag: 44 },
            SessionRejectError::DecryptionProblem,
            SessionRejectError::SignatureProblem,
            SessionRejectError::CompIdProblem,
            SessionRejectError::SendingTimeAccuracyProblem { tag: 122 },
            SessionRejectError::InvalidMessageType,
            SessionRejectError::XmlValidationError,
            SessionRejectError::TagAppearsMoreThanOnce { tag: 55 },
            SessionRejectError::TagSpecifiedOutOfOrder { tag: 52 },
            SessionRejectError::RepeatingGroupsOutOfOrder { tag: 269 },
            SessionRejectError::IncorrectNumInGroupCountForRepeatingGroup { tag: 268 },
            SessionRejectError::NonDataFieldIncludeSOHChar { tag: 58 },
            SessionRejectError::InvalidUnsupportedAppVersion { msg: "v9".into() },
            SessionRejectError::Other { msg: "boom".into() },
        ];

        for reason in reasons {
            let (mut session, mock_state) = make_logged_on_session();
            let expected_code = reason.code().to_string();
            let expected_tag = reason.ref_tag();
            let expected_text = reason.text().map(|s| s.to_string());

            session.reject_message(7, reason.clone()).unwrap();

            let sent = mock_state.sent();
            assert_eq!(sent.len(), 1, "{:?}: exactly one Reject", reason);
            let wire = &sent[0];
            assert!(sent_message_contains(wire, 35, "3"), "{:?}: is a Reject(35=3)", reason);
            assert!(sent_message_contains(wire, 45, "7"), "{:?}: RefSeqNum(45)", reason);
            assert!(
                sent_message_contains(wire, 373, &expected_code),
                "{:?}: SessionRejectReason(373)",
                reason
            );
            if let Some(tag) = expected_tag {
                assert!(
                    sent_message_contains(wire, 371, &tag.to_string()),
                    "{:?}: RefTagID(371)",
                    reason
                );
            }
            if let Some(text) = expected_text {
                assert!(sent_message_contains(wire, 58, &text), "{:?}: Text(58)", reason);
            }
        }
    }

    // Every BusinessMsgReject reason the application can return builds a correct
    // BusinessMessageReject(35=j): BusinessRejectReason(380) = the reason's code,
    // with RefMsgType(372) and RefSeqNum(45) echoed. (The app EMITS these — this is
    // the app-callback side of "handle every reason right", mirroring the
    // reject-reason test above.)
    #[test]
    fn test_send_business_msg_reject_builds_35j_for_every_reason() {
        let reasons = [
            BusinessMsgReject::Other,
            BusinessMsgReject::UnknownId,
            BusinessMsgReject::UnknownSecurity,
            BusinessMsgReject::UnknownMessageTye {
                msg_type: "D".into(),
            },
            BusinessMsgReject::ApplicationNotAvailable,
            BusinessMsgReject::MissingConditionallyRequiredField { tag: 55 },
            BusinessMsgReject::NotAuthorized,
            BusinessMsgReject::DeliverToFirmNotAvailableAtThisTime,
            BusinessMsgReject::InvalidPriceIncrement,
        ];

        for reason in reasons {
            let (mut session, mock_state) = make_logged_on_session();
            let expected_code = reason.code().to_string();

            session.send_business_msg_reject(9, "V", &reason).unwrap();

            let sent = mock_state.sent();
            assert_eq!(sent.len(), 1, "{:?}: exactly one 35=j", reason);
            let wire = &sent[0];
            assert!(
                sent_message_contains(wire, 35, "j"),
                "{:?}: is a BusinessMessageReject(35=j)",
                reason
            );
            assert!(sent_message_contains(wire, 372, "V"), "{:?}: RefMsgType(372)", reason);
            assert!(sent_message_contains(wire, 45, "9"), "{:?}: RefSeqNum(45)", reason);
            assert!(
                sent_message_contains(wire, 380, &expected_code),
                "{:?}: BusinessRejectReason(380)",
                reason
            );
        }
    }

    // --- 7.6(a): in-process raw-input harness ---
    //
    // Feeds raw SOH-delimited wire strings through the REAL inbound seam
    // (connection::process_inbound_msg -> Message::from_str with the real FIX43
    // dictionary -> garbled-drop / Reject(35=3) / next_message), with a
    // MockResponder instead of a socket. This is the coverage Banzai can't give
    // (it can't inject malformed/invalid messages) and that the other session
    // tests skip (they build Messages directly and use an empty
    // DataDictionary::default(), bypassing from_str + field validation).
    //
    // The wire fixtures below are the same ones exercised in message.rs's parser
    // tests, so their parse outcome (garbled vs. which SessionRejectError) is known.

    // A well-formed FIX43 Logon that parses cleanly (MsgSeqNum 0, CompIDs matching
    // the harness session's reverse identity below).
    const VALID_LOGON: &str = "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=004";

    // `|` is used as a readable stand-in for SOH in the fixtures above.
    fn soh(s: &str) -> String {
        // A real wire message is always SOH-terminated (every field, including CheckSum, ends in
        // SOH), and the tokenizer now requires it — so normalize fixtures to end in one.
        let mut out = s.replace('|', "\x01");
        if !out.ends_with('\x01') {
            out.push('\x01');
        }
        out
    }

    // Parse the real FIX43 dictionary once for the whole harness — from_xml is slow,
    // and each session just needs an owned clone (DataDictionary derives Clone).
    lazy_static::lazy_static! {
        static ref HARNESS_DD: DataDictionary = DataDictionary::from_xml("resources/FIX43.xml");
    }

    // A session with the REAL FIX43 dictionary (so from_str runs full field
    // validation) plus a recording responder. Pre-logon and active; SenderCompID/
    // TargetCompID mirror the FIXIMULATOR/BANZAI wire fixtures' reverse identity.
    fn make_harness_session() -> (Session, MockState) {
        let id = SessionId::new("FIX.4.3", "FIXIMULATOR", "BANZAI");
        let state = SessionState::new(30, false, Instant::now());
        let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
        let mock_state = MockState::new();
        let responder = MockResponder::new(mock_state.clone());
        let dd = HARNESS_DD.clone();
        let app = Box::new(TestApplication::new(AppSpy::new()));
        let mut session = Session::new(
            id,
            state,
            schedule,
            Some(Box::new(responder)),
            dd,
            app,
            None,
            mem_store(),
        );
        session.is_active = true; // logon_received stays false
        (session, mock_state)
    }

    // Garbled (bad BodyLength / CheckSum): a garbled message can't be trusted
    // enough to reference in a Reject, so it is dropped — nothing on the wire, and
    // the connection survives (Continue).
    #[test]
    fn test_harness_garbled_messages_are_dropped_silently() {
        let cases = [
            // checksum's last digit flipped (004 -> 005); body length still correct
            (
                "bad checksum",
                "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=005",
            ),
            // body length flipped (72 -> 73); checked before checksum in from_vec
            (
                "bad body length",
                "8=FIX.4.3|9=73|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=004",
            ),
        ];
        for (label, wire) in cases {
            let (mut session, mock_state) = make_harness_session();
            let flow =
                crate::transport::sync::connection::process_inbound_msg(&mut session, &soh(wire));
            assert_eq!(flow, ControlFlow::Continue(()), "{}: keep reading", label);
            assert!(mock_state.sent().is_empty(), "{}: garbled msg → no response", label);
            assert!(!mock_state.is_disconnected(), "{}: connection survives", label);
        }
    }

    // Well-formed (correct 9/10) but dictionary-invalid: process_inbound_msg replies
    // with a session Reject(35=3) carrying RefSeqNum(45) and SessionRejectReason(373),
    // and keeps the connection alive (Continue). The tag-373 code and RefSeqNum are
    // asserted per case. (RefSeqNum is 0 where MsgSeqNum is absent or unparseable.)
    #[test]
    fn test_harness_wellformed_but_invalid_messages_are_rejected() {
        // (label, wire, expected tag-373 code, expected RefSeqNum)
        let cases = [
            // TestRequest with tag 99999 (not defined anywhere in FIX43.xml) → code 0
            // (InvalidTag, per FIX 4.3 Vol 2 §14a; the near-synonymous UndefinedTag/3 is unused)
            (
                "invalid tag",
                "8=FIX.4.3|9=86|35=1|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|112=TESTID1|99999=garbage|10=213",
                "0",
                "1",
            ),
            // TestRequest with Price(44) — a real tag, but not for msg type 1 → code 2
            (
                "tag not for msg type",
                "8=FIX.4.3|9=81|35=1|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|112=TESTID1|44=15.75|10=082",
                "2",
                "1",
            ),
            // Logon with EncryptMethod(98)=9, outside the declared enum (0-6) → code 5
            (
                "value out of enum range",
                "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=9|108=30|10=013",
                "5",
                "0",
            ),
            // Logon with MsgSeqNum(34)=abc, a non-numeric SEQNUM → code 6. RefSeqNum
            // falls back to 0 since "abc" can't be parsed out of the raw string.
            (
                "incorrect data format",
                "8=FIX.4.3|9=74|35=A|34=abc|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=252",
                "6",
                "0",
            ),
            // Fewer than 3 fields → structural "Other" (code 99); no MsgSeqNum → RefSeqNum 0
            ("structural / too few fields", "8=FIX.4.3|10=000", "99", "0"),
        ];
        for (label, wire, code, ref_seq) in cases {
            let (mut session, mock_state) = make_harness_session();
            let flow =
                crate::transport::sync::connection::process_inbound_msg(&mut session, &soh(wire));
            assert_eq!(flow, ControlFlow::Continue(()), "{}: recoverable, keep reading", label);
            let sent = mock_state.sent();
            assert_eq!(sent.len(), 1, "{}: exactly one Reject", label);
            assert!(sent_message_contains(&sent[0], 35, "3"), "{}: is a Reject(35=3)", label);
            assert!(
                sent_message_contains(&sent[0], 373, code),
                "{}: SessionRejectReason(373)",
                label
            );
            assert!(sent_message_contains(&sent[0], 45, ref_seq), "{}: RefSeqNum(45)", label);
            assert!(!mock_state.is_disconnected(), "{}: connection survives", label);
        }
    }

    // End-to-end positive path: a valid raw Logon parses, dispatches through
    // next_message/next_logon, logs the session on, and the acceptor answers with a
    // confirming Logon(35=A). Proves the Ok arm of process_inbound_msg is wired,
    // start to finish, from a raw string with no socket.
    #[test]
    fn test_harness_valid_logon_parses_and_logs_on() {
        let (mut session, mock_state) = make_harness_session();
        session.msg_store.set_next_target(0).unwrap(); // fixture's MsgSeqNum is 0

        let flow = crate::transport::sync::connection::process_inbound_msg(
            &mut session,
            &soh(VALID_LOGON),
        );

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(session.state.logon_received, "valid Logon logs the session on");
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "A"), "acceptor confirms with a Logon");
        assert!(!mock_state.is_disconnected());
    }

    // The graceful POST-logon LogonRejected arm (7.5 follow-up): if an application
    // returns RejectLogon from a post-logon admin message (an API misuse — the name
    // is logon-specific), the engine must NOT panic. It treats it as fatal: Logout
    // (reason as Text(58)) + disconnect, so the counterparty can reconnect. A
    // ResendRequest(35=2) routes through dispatch_to_app -> on_admin_msg_received,
    // which is where RejectingApp vetoes.
    #[test]
    fn test_next_message_logon_rejected_post_logon_logs_out_gracefully() {
        let (mut session, mock_state) = make_logged_on_session_with_app(Box::new(RejectingApp));
        let msg = make_msg("2", "TARGET", "SENDER", 1); // ResendRequest, in-sequence

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5")); // Logout, not a panic
    }

    // Fatal-group coverage beyond CompIdMismatch: a post-logon SeqNumTooLow is a
    // session-level break — the classifier logs out (reason as Text(58)) and
    // disconnects. (verify_seq_number has a unit test at its own level; this asserts
    // the next_message classification + wire response for the fatal path.)
    #[test]
    fn test_next_message_seq_num_too_low_logs_out_and_disconnects() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store.set_next_target(5).unwrap();
        let msg = make_msg("D", "TARGET", "SENDER", 3); // below expected

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5")); // Logout
    }

    // --- Fatal-group members that aren't easily triggered end-to-end today, tested
    // by classifying them through on_inbound_error directly. ---

    // SendErr = our own outbound side failed while replying on this session. Fatal,
    // and since 9.3 WITHOUT a Logout (disconnect_on_send_failure): the Logout would be
    // persisted through the same failing store. The MockResponder here still works, so
    // an empty `sent` proves the classifier didn't even try.
    #[test]
    fn test_on_inbound_error_send_err_is_fatal_without_logout() {
        let (mut session, mock_state) = make_logged_on_session();
        let flow = session.on_inbound_error(1, InboundMsgError::SendErr(SendError::NotLoggedOn));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        assert!(mock_state.sent().is_empty(), "send failure → no Logout attempt");
    }

    // OutOfSessionTime is emitted only inside next_logon today (pre-logon), so it
    // takes the pre-logon gate: SILENT disconnect, no Logout — a logon outside the
    // session window reveals nothing and just drops.
    #[test]
    fn test_on_inbound_error_out_of_session_time_pre_logon_is_silent() {
        let (mut session, mock_state) = make_session(); // logon_received stays false
        let flow = session.on_inbound_error(1, InboundMsgError::OutOfSessionTime);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        assert!(mock_state.sent().is_empty(), "pre-logon OutOfSessionTime is silent");
    }

    // Reserved forward-looking path: IF a future session-window-close-while-connected
    // path emits OutOfSessionTime POST-logon, the fatal arm sends a Logout and
    // disconnects. Documents that the fatal-arm classification is correct for when
    // that path exists (it isn't emitted post-logon yet).
    #[test]
    fn test_on_inbound_error_out_of_session_time_post_logon_is_fatal() {
        let (mut session, mock_state) = make_logged_on_session();
        let flow = session.on_inbound_error(1, InboundMsgError::OutOfSessionTime);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5")); // Logout
    }

    // send_business_msg_reject builds a well-formed 35=j: the two required fields
    // RefMsgType(372) + BusinessRejectReason(380), plus RefSeqNum(45) and the
    // reason as Text(58).
    #[test]
    fn test_send_business_msg_reject_builds_35j() {
        let (mut session, mock_state) = make_logged_on_session();
        let reason = BusinessMsgReject::MissingConditionallyRequiredField { tag: 55 };

        session.send_business_msg_reject(42, "V", &reason).unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "j")); // BusinessMessageReject
        assert!(sent_message_contains(&sent[0], 45, "42")); // RefSeqNum
        assert!(sent_message_contains(&sent[0], 372, "V")); // RefMsgType
        assert!(sent_message_contains(&sent[0], 380, "5")); // ConditionallyRequiredFieldMissing
        assert!(sent_message_contains(&sent[0], 58, "Conditionally required field is missing: 55"));
    }

    // --- next_tick helpers ---

    fn make_initiator_session() -> (Session, MockState) {
        let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
        let state = SessionState::new(30, true, Instant::now());
        let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
        let mock_state = MockState::new();
        let responder = MockResponder::new(mock_state.clone());
        let dd = DataDictionary::default();
        let app = Box::new(TestApplication::new(AppSpy::new()));
        let session = Session::new(
            id,
            state,
            schedule,
            Some(Box::new(responder)),
            dd,
            app,
            None,
            mem_store(),
        );
        (session, mock_state)
    }

    fn make_session_with_schedule(
        is_initiator: bool,
        schedule: SessionSchedule,
    ) -> (Session, MockState) {
        let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
        let state = SessionState::new(30, is_initiator, Instant::now());
        let mock_state = MockState::new();
        let responder = MockResponder::new(mock_state.clone());
        let dd = DataDictionary::default();
        let app = Box::new(TestApplication::new(AppSpy::new()));
        let session = Session::new(
            id,
            state,
            schedule,
            Some(Box::new(responder)),
            dd,
            app,
            None,
            mem_store(),
        );
        (session, mock_state)
    }

    // A schedule that is always outside session time (window already passed today).
    fn expired_schedule() -> SessionSchedule {
        use chrono::NaiveTime;
        SessionSchedule::new(
            Some(NaiveTime::from_hms_opt(0, 0, 0).unwrap()),
            None,
            Some(NaiveTime::from_hms_opt(0, 0, 1).unwrap()),
            None,
            chrono_tz::UTC,
        )
    }

    // --- next_tick tests: no responder / inactive ---

    #[test]
    fn test_next_tick_no_responder_is_noop() {
        let (mut session, _) = make_session();
        session.responder = None;
        session.is_active = true;
        session.next_tick();
        // no panic, no messages sent
    }

    #[test]
    fn test_next_tick_inactive_is_noop() {
        let (mut session, mock_state) = make_session();
        session.is_active = false;
        session.next_tick();
        assert!(mock_state.sent().is_empty());
    }

    // --- next_tick tests: pre-logon, initiator ---

    #[test]
    fn test_next_tick_initiator_sends_logon_in_session_time() {
        let (mut session, mock_state) = make_initiator_session();
        session.is_active = true;

        session.next_tick();

        assert!(session.state.logon_sent);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "A"));
    }

    #[test]
    fn test_next_tick_initiator_does_not_resend_logon() {
        let (mut session, mock_state) = make_initiator_session();
        session.is_active = true;
        session.state.logon_sent = true;

        session.next_tick();

        assert!(mock_state.sent().is_empty());
    }

    #[test]
    fn test_next_tick_initiator_disconnects_on_logon_timeout() {
        let (mut session, mock_state) = make_initiator_session();
        session.is_active = true;
        session.state.logon_sent = true;
        // Push last_sent_time far enough back to trigger logon timeout (>10s)
        session.state.last_sent_time = Instant::now() - Duration::from_secs(15);

        session.next_tick();

        assert!(mock_state.is_disconnected());
    }

    #[test]
    fn test_next_tick_initiator_no_logon_outside_session_time() {
        let schedule = expired_schedule();
        let (mut session, mock_state) = make_session_with_schedule(true, schedule);
        session.is_active = true;

        session.next_tick();

        assert!(!session.state.logon_sent);
        assert!(mock_state.sent().is_empty());
    }

    // --- next_tick tests: pre-logon, acceptor ---

    #[test]
    fn test_next_tick_acceptor_pre_logon_is_noop() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;

        session.next_tick();

        assert!(mock_state.sent().is_empty());
        assert!(!mock_state.is_disconnected());
    }

    // --- next_tick tests: logged on, outside session time ---

    #[test]
    fn test_next_tick_logged_on_outside_schedule_sends_logout() {
        let schedule = expired_schedule();
        let (mut session, mock_state) = make_session_with_schedule(false, schedule);
        session.is_active = true;
        session.state.logon_received = true;

        session.next_tick();

        assert!(session.state.logout_sent);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"));
    }

    #[test]
    fn test_next_tick_logged_on_outside_schedule_does_not_resend_logout() {
        let schedule = expired_schedule();
        let (mut session, mock_state) = make_session_with_schedule(false, schedule);
        session.is_active = true;
        session.state.logon_received = true;
        session.state.logout_sent = true;

        session.next_tick();

        assert!(mock_state.sent().is_empty());
    }

    #[test]
    fn test_next_tick_logout_timeout_disconnects() {
        let schedule = expired_schedule();
        let (mut session, mock_state) = make_session_with_schedule(false, schedule);
        session.is_active = true;
        session.state.logon_received = true;
        session.state.logout_sent = true;
        // Push last_sent_time back to trigger logout timeout (>2s)
        session.state.last_sent_time = Instant::now() - Duration::from_secs(5);

        session.next_tick();

        assert!(mock_state.is_disconnected());
    }

    // --- next_tick tests: logged on, in session time, heartbeat escalation ---

    #[test]
    fn test_next_tick_sends_heartbeat_when_needed() {
        let (mut session, mock_state) = make_logged_on_session();
        // Push last_sent_time back past heartbeat interval (30s)
        session.state.last_sent_time = Instant::now() - Duration::from_secs(31);
        // Keep last_received_time recent so test request doesn't trigger
        session.state.last_received_time = Instant::now();

        session.next_tick();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "0"));
    }

    #[test]
    fn test_next_tick_sends_test_request_over_heartbeat() {
        let (mut session, mock_state) = make_logged_on_session();
        // No receive for > 1.5x interval (>45s) triggers test request
        session.state.last_received_time = Instant::now() - Duration::from_secs(46);
        session.state.last_sent_time = Instant::now();

        session.next_tick();

        assert_eq!(session.state.test_request_counter, 1);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "1"));
    }

    #[test]
    fn test_next_tick_disconnects_on_timeout() {
        let (mut session, mock_state) = make_logged_on_session();
        // No receive for > 2x interval (>60s) with counter > 1
        session.state.last_received_time = Instant::now() - Duration::from_secs(61);
        session.state.test_request_counter = 2;

        session.next_tick();

        assert!(mock_state.is_disconnected());
        assert!(mock_state.sent().is_empty());
    }

    #[test]
    fn test_next_tick_no_action_when_all_timers_fresh() {
        let (mut session, mock_state) = make_logged_on_session();
        // Both timestamps are recent — nothing should fire
        session.state.last_sent_time = Instant::now();
        session.state.last_received_time = Instant::now();

        session.next_tick();

        assert!(mock_state.sent().is_empty());
        assert!(!mock_state.is_disconnected());
    }

    // --- next_tick tests: HeartBtInt 0 (no heartbeats) ---

    // Interval 0 turns heartbeat management off. Everything is as stale as it gets —
    // an hour since anything was sent or received, two TestRequests already out —
    // which with any other interval would disconnect; with 0 nothing happens at all.
    #[test]
    fn test_next_tick_zero_interval_skips_heartbeat_management() {
        let (mut session, mock_state) = make_logged_on_session();
        session.state.heartbeat_interval = 0;
        session.state.last_sent_time = Instant::now() - Duration::from_secs(3600);
        session.state.last_received_time = Instant::now() - Duration::from_secs(3600);
        session.state.test_request_counter = 2;

        session.next_tick();

        assert!(mock_state.sent().is_empty(), "no Heartbeat / TestRequest");
        assert!(!mock_state.is_disconnected(), "no heartbeat timeout");
    }

    // Interval 0 only switches off heartbeats: the end-of-session Logout still goes out.
    #[test]
    fn test_next_tick_zero_interval_still_logs_out_at_session_end() {
        let (mut session, mock_state) = make_session_with_schedule(false, expired_schedule());
        session.is_active = true;
        session.state.logon_received = true;
        session.state.heartbeat_interval = 0;

        session.next_tick();

        assert!(session.state.logout_sent);
        assert!(sent_message_contains(&mock_state.sent()[0], 35, "5"));
    }

    // ...and an initiator still gives up on a Logon that was never answered.
    #[test]
    fn test_next_tick_zero_interval_still_times_out_logon() {
        let (mut session, mock_state) = make_initiator_session();
        session.is_active = true;
        session.state.heartbeat_interval = 0;
        session.state.logon_sent = true;
        session.state.last_sent_time = Instant::now() - Duration::from_secs(15);

        session.next_tick();

        assert!(mock_state.is_disconnected());
    }

    // --- disconnect tests ---

    #[test]
    fn test_disconnect_clears_responder() {
        let (mut session, _) = make_logged_on_session();
        assert!(session.responder.is_some());
        session.disconnect();
        assert!(session.responder.is_none());
    }

    #[test]
    fn test_disconnect_resets_all_flags() {
        let (mut session, _) = make_logged_on_session();
        session.state.logon_sent = true;
        session.state.logout_sent = true;
        session.state.logout_received = true;

        session.disconnect();

        assert!(!session.state.logon_sent);
        assert!(!session.state.logon_received);
        assert!(!session.state.logout_sent);
        assert!(!session.state.logout_received);
    }

    #[test]
    fn test_disconnect_calls_responder_disconnect() {
        let (mut session, mock_state) = make_logged_on_session();
        assert!(!mock_state.is_disconnected());

        session.disconnect();

        assert!(mock_state.is_disconnected());
    }

    #[test]
    fn test_disconnect_calls_on_logout() {
        let (mut session, _, app) = make_logged_on_session_spy();

        session.disconnect();

        let calls = app.calls();
        assert!(calls.contains(&"on_logout".to_string()));
    }

    #[test]
    fn test_disconnect_without_responder_is_safe() {
        let (mut session, _) = make_session();
        session.responder = None;
        session.disconnect();
        assert!(session.responder.is_none());
    }

    // --- reset flag tests ---

    // reset_session is the one place a reset happens (all 4 call sites go through
    // it): connection state AND the store, together. Pins both halves plus the
    // store's new creation time (read from the wall clock inside reset_session).
    #[test]
    fn test_reset_session_resets_state_and_store_together() {
        let (mut session, _) = make_logged_on_session();
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(8).unwrap();
        session.state.test_request_counter = 2;
        let created_before = session.msg_store.creation_time();
        let wall_before = Utc::now();

        session.reset_session(Instant::now()).unwrap();

        // store half
        assert_eq!(session.msg_store.next_sender(), 1);
        assert_eq!(session.msg_store.next_target(), 1);
        assert!(session.msg_store.creation_time() >= wall_before);
        assert!(session.msg_store.creation_time() >= created_before);
        // state half
        assert!(!session.state.logon_received);
        assert_eq!(session.state.test_request_counter, 0);
    }

    #[test]
    fn test_reset_on_disconnect_resets_seq_nums() {
        let (mut session, _) = make_logged_on_session();
        session.reset_on_disconnect = true;
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(8).unwrap();

        session.disconnect();

        assert_eq!(session.msg_store.next_sender(), 1);
        assert_eq!(session.msg_store.next_target(), 1);
    }

    #[test]
    fn test_no_reset_on_disconnect_preserves_seq_nums() {
        let (mut session, _) = make_logged_on_session();
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(8).unwrap();

        session.disconnect();

        assert_eq!(session.msg_store.next_sender(), 10);
        assert_eq!(session.msg_store.next_target(), 8);
    }

    #[test]
    fn test_reset_on_logon_resets_seq_nums_before_verify() {
        let (mut session, _) = make_session();
        session.is_active = true;
        session.reset_on_logon = true;
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(10).unwrap();

        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        session.next_logon(&mut msg).unwrap();

        assert!(session.state.logon_received);
    }

    #[test]
    fn test_no_reset_on_logon_rejects_low_seq_num() {
        let (mut session, _) = make_session();
        session.is_active = true;
        session.msg_store.set_next_target(10).unwrap();

        let mut msg = make_msg("A", "TARGET", "SENDER", 1);
        assert!(session.next_logon(&mut msg).is_err());
        assert!(!session.state.logon_received);
    }

    #[test]
    fn test_reset_on_logout_resets_seq_nums() {
        let (mut session, _) = make_logged_on_session();
        session.reset_on_logout = true;
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(8).unwrap();

        let mut msg = make_msg("5", "TARGET", "SENDER", 8);
        session.next_logout(&mut msg).unwrap();

        assert_eq!(session.msg_store.next_sender(), 1);
        assert_eq!(session.msg_store.next_target(), 1);
    }

    #[test]
    fn test_no_reset_on_logout_preserves_seq_nums() {
        let (mut session, _) = make_logged_on_session();
        session.msg_store.set_next_sender(10).unwrap();
        session.msg_store.set_next_target(8).unwrap();

        let mut msg = make_msg("5", "TARGET", "SENDER", 8);
        session.next_logout(&mut msg).unwrap();

        // disconnect clears flags but not seq nums; logout response uses seq 10. The
        // Logout itself was the expected seq (8), so it is consumed (QFJ-750) → 9.
        assert_eq!(session.msg_store.next_sender(), 11);
        assert_eq!(session.msg_store.next_target(), 9);
    }

    #[test]
    fn test_next_tick_noop_after_disconnect() {
        let (mut session, mock_state) = make_logged_on_session();
        session.disconnect();

        session.next_tick();

        // No messages sent after disconnect — responder is gone
        assert!(mock_state.sent().is_empty());
    }

    // --- outbound app-message path (the point of app-in-session) ---
    //
    // A configurable business app. It can answer an inbound app message with a
    // canned response (request/response), veto its own outbound sends
    // (DonotSend), and stream messages from an internal queue when polled — the
    // market-data-feed shape: one request in, many messages out over time. It
    // holds NO reference to the session; it only returns messages.
    struct ScriptedApp {
        feed: VecDeque<Message>,
        respond: bool,
        veto: bool,
    }

    impl ScriptedApp {
        fn new(feed: VecDeque<Message>, respond: bool, veto: bool) -> Self {
            Self {
                feed,
                respond,
                veto,
            }
        }
    }

    fn app_msg(msg_type: &str) -> Message {
        let mut m = Message::new();
        m.set_header_field(35, msg_type);
        m
    }

    impl Application for ScriptedApp {
        fn on_create(&mut self, _s: &SessionId) {}
        fn on_logon(&mut self, _s: &SessionId) {}
        fn on_logout(&mut self, _s: &SessionId) {}
        fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
        fn on_admin_msg_received(
            &mut self,
            _s: &SessionId,
            _m: &Message,
        ) -> Result<(), RejectLogon> {
            Ok(())
        }
        fn on_app_msg_sending(
            &mut self,
            _s: &SessionId,
            _m: &mut Message,
        ) -> Result<(), DonotSend> {
            if self.veto { Err(DonotSend) } else { Ok(()) }
        }
        fn on_app_msg_received(
            &mut self,
            _s: &SessionId,
            _m: Message,
        ) -> Result<Vec<Message>, BusinessMsgReject> {
            if self.respond {
                // MarketDataSnapshotFullRefresh-ish reply to the request.
                Ok(vec![app_msg("W")])
            } else {
                Ok(vec![])
            }
        }
        fn poll_outbound(&mut self, _s: &SessionId) -> Vec<Message> {
            // Everything the feed produced since the last poll.
            self.feed.drain(..).collect()
        }
    }

    fn make_logged_on_session_with_app(app: Box<dyn Application>) -> (Session, MockState) {
        let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
        let state = SessionState::new(30, false, Instant::now());
        let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
        let mock_state = MockState::new();
        let responder = MockResponder::new(mock_state.clone());
        let dd = DataDictionary::default();
        let mut session = Session::new(
            id,
            state,
            schedule,
            Some(Box::new(responder)),
            dd,
            app,
            None,
            mem_store(),
        );
        session.is_active = true;
        session.state.logon_received = true;
        (session, mock_state)
    }

    // --- 3.10b: on_app_msg_received takes the message by value ---
    //
    // The app now owns the inbound message; the session reads what it still needs
    // (MsgSeqNum for a Reject / BusinessMessageReject, MsgType) before handing it over.
    // These pin that: the app gets the whole message and can keep it, and the replies
    // built after the move still reference the right message.

    // App that keeps every app message it receives — something only an owned message
    // allows without a clone.
    struct KeepingApp {
        kept: std::sync::Arc<std::sync::Mutex<Vec<Message>>>,
    }
    impl Application for KeepingApp {
        fn on_create(&mut self, _s: &SessionId) {}
        fn on_logon(&mut self, _s: &SessionId) {}
        fn on_logout(&mut self, _s: &SessionId) {}
        fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
        fn on_admin_msg_received(
            &mut self,
            _s: &SessionId,
            _m: &Message,
        ) -> Result<(), RejectLogon> {
            Ok(())
        }
        fn on_app_msg_sending(
            &mut self,
            _s: &SessionId,
            _m: &mut Message,
        ) -> Result<(), DonotSend> {
            Ok(())
        }
        fn on_app_msg_received(
            &mut self,
            _s: &SessionId,
            m: Message,
        ) -> Result<Vec<Message>, BusinessMsgReject> {
            self.kept.lock().unwrap().push(m);
            Ok(vec![])
        }
    }

    // The app receives the inbound message itself — header and body as they arrived —
    // and still has it after the callback returned.
    #[test]
    fn test_app_receives_owned_message_intact() {
        let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = Box::new(KeepingApp { kept: kept.clone() });
        let (mut session, _) = make_logged_on_session_with_app(app);
        let mut msg = make_msg("D", "TARGET", "SENDER", 1);
        msg.set_body_field(11, "ORD-1");

        assert_eq!(session.next_message(msg), ControlFlow::Continue(()));

        let kept = kept.lock().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].get_msg_type().unwrap(), "D");
        assert_eq!(kept[0].get_header_field::<u32>(34).unwrap(), 1);
        assert_eq!(kept[0].get_body_field::<String>(11).unwrap(), "ORD-1");
    }

    // The BusinessMessageReject is built after the app took the message: RefSeqNum (45)
    // and RefMsgType (372) must still be the rejected message's. Seq 5, not 1, so a
    // fallback `0` or a stale value can't pass by accident.
    #[test]
    fn test_business_reject_references_message_moved_into_app() {
        let (mut session, mock_state) = make_logged_on_session_with_app(Box::new(FailingApp));
        session.msg_store.set_next_target(5).unwrap();
        let msg = make_msg("D", "TARGET", "SENDER", 5);

        assert_eq!(session.next_message(msg), ControlFlow::Continue(()));

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "j"));
        assert!(sent_message_contains(&sent[0], 45, "5"));
        assert!(sent_message_contains(&sent[0], 372, "D"));
    }

    // next_message reads MsgSeqNum before routing consumes the message; a session
    // Reject raised during routing still carries it as RefSeqNum (45).
    #[test]
    fn test_reject_references_seq_read_before_routing() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store.set_next_target(5).unwrap();
        let mut msg = make_msg_missing("D", 49); // SenderCompID missing → Reject
        msg.set_header_field(34, "5");

        assert_eq!(session.next_message(msg), ControlFlow::Continue(()));

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "3"));
        assert!(sent_message_contains(&sent[0], 45, "5"));
    }

    // Request/response: inbound app message → app RETURNS a response → the engine
    // sends it. No back-reference into the session, no channels.
    #[test]
    fn test_request_response_send_via_return_value() {
        let app = Box::new(ScriptedApp::new(VecDeque::new(), true, false));
        let (mut session, mock_state) = make_logged_on_session_with_app(app);

        let req = make_msg("V", "TARGET", "SENDER", 1); // MarketDataRequest
        assert_eq!(session.next_message(req), ControlFlow::Continue(()));

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "W"));
    }

    // Streaming: the feed keeps producing after the single request. Two queued
    // ticks are sent on a poll with NO inbound message driving them — this is the
    // "market-data feed continues until logout" case, handled by poll_outbound.
    #[test]
    fn test_poll_outbound_streams_without_inbound_trigger() {
        let mut feed = VecDeque::new();
        feed.push_back(app_msg("W"));
        feed.push_back(app_msg("W"));
        let app = Box::new(ScriptedApp::new(feed, false, false));
        let (mut session, mock_state) = make_logged_on_session_with_app(app);

        session.poll_outbound().unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 2);
        assert!(sent_message_contains(&sent[0], 35, "W"));
        assert!(sent_message_contains(&sent[1], 35, "W"));
        // Sequence numbers advance normally on the unsolicited stream.
        assert!(sent_message_contains(&sent[0], 34, "1"));
        assert!(sent_message_contains(&sent[1], 34, "2"));
    }

    // DonotSend is a normal skip, not an error: the message is dropped, the
    // session is NOT torn down, and the sequence number is left untouched.
    #[test]
    fn test_donotsend_skips_without_error_or_seqnum_bump() {
        let app = Box::new(ScriptedApp::new(VecDeque::new(), true, true));
        let (mut session, mock_state) = make_logged_on_session_with_app(app);
        let seq_before = session.msg_store.next_sender();

        let req = make_msg("V", "TARGET", "SENDER", 1);
        assert_eq!(session.next_message(req), ControlFlow::Continue(()));

        assert!(mock_state.sent().is_empty());
        assert_eq!(session.msg_store.next_sender(), seq_before);
    }

    // QFJ-style outbound market-data push: a feed thread that holds ONLY a
    // SessionMap clone (no session or app reference) streams a snapshot on its
    // own thread, whenever data is available. This is the fix-rs analogue of
    // Session.sendToTarget, and the reason app-in-session needs no back-reference
    // for unsolicited sends — the producer drives, via the registry + lock.
    #[test]
    fn test_session_map_send_pushes_from_external_thread() {
        use crate::transport::SessionMap;

        let (session, mock_state) = make_logged_on_session();
        let id = session.id.clone();
        let map: SessionMap = vec![(id.clone(), session)].into_iter().collect();

        let feed_map = map.clone();
        let feed_id = id.clone();
        std::thread::spawn(move || {
            let mut md = Message::new();
            md.set_header_field(35, "W"); // MarketDataSnapshot
            feed_map.send(&feed_id, md).unwrap();
        })
        .join()
        .unwrap();

        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "W"));
    }

    // --- 9.3: persist-then-send ---
    //
    // send_raw stores every outbound message (stamp seq → finalize → store → send) and
    // a store failure is session-fatal without a Logout. Axes covered:
    //   A. what gets stored: admin, Reject and app messages, byte-identical to the
    //      wire, under the seq on the wire (cardinality: many, in order).
    //   B. not sent → not stored, seq not consumed: app veto (DonotSend), NotLoggedOn,
    //      no responder.
    //   C. store fails: in send_raw itself (set fails / set ok but incr fails), then
    //      from every caller that owns the failure policy — next_tick (logged on and
    //      initiator pre-logon), an inbound admin reply, an app response, a Reject from
    //      on_inbound_error, a Reject from the transport's parse-failure path, a
    //      Logon's ResetSeqNumFlag reset, and resets after a disconnect (log only).
    //   D. pre-logon silent errors consume no seq (the 9.3 reason they must stay silent).

    // A store whose writes fail on demand, wrapping a real MemoryStore for everything
    // else. `fail_set` breaks the outbound record write (so set_and_incr_next_sender
    // fails before anything is sent); `fail_reset` breaks reset only;
    // `fail_incr_target` breaks only the inbound advance (9.4).
    struct FailingStore {
        inner: crate::MemoryStore,
        fail_set: bool,
        fail_reset: bool,
        fail_incr_target: bool,
    }

    impl FailingStore {
        fn failing_set() -> Box<dyn MessageStore> {
            Box::new(Self {
                inner: crate::MemoryStore::new(Utc::now()),
                fail_set: true,
                fail_reset: false,
                fail_incr_target: false,
            })
        }

        fn failing_reset() -> Box<dyn MessageStore> {
            Box::new(Self {
                inner: crate::MemoryStore::new(Utc::now()),
                fail_set: false,
                fail_reset: true,
                fail_incr_target: false,
            })
        }

        // 9.4: only the inbound advance fails — replies still persist and go out.
        fn failing_incr_target() -> Box<dyn MessageStore> {
            Box::new(Self {
                inner: crate::MemoryStore::new(Utc::now()),
                fail_set: false,
                fail_reset: false,
                fail_incr_target: true,
            })
        }

        fn disk_full() -> StoreError {
            StoreError::Io(std::io::Error::other("disk full"))
        }
    }

    impl MessageStore for FailingStore {
        fn set(&mut self, seq: u32, msg: &str) -> Result<(), StoreError> {
            if self.fail_set {
                return Err(Self::disk_full());
            }
            self.inner.set(seq, msg)
        }
        fn get(&self, begin: u32, end: u32) -> Result<Vec<(u32, String)>, StoreError> {
            self.inner.get(begin, end)
        }
        fn next_sender(&self) -> u32 {
            self.inner.next_sender()
        }
        fn next_target(&self) -> u32 {
            self.inner.next_target()
        }
        fn set_next_sender(&mut self, seq: u32) -> Result<(), StoreError> {
            self.inner.set_next_sender(seq)
        }
        fn set_next_target(&mut self, seq: u32) -> Result<(), StoreError> {
            self.inner.set_next_target(seq)
        }
        fn incr_next_sender(&mut self) -> Result<(), StoreError> {
            self.inner.incr_next_sender()
        }
        fn incr_next_target(&mut self) -> Result<(), StoreError> {
            if self.fail_incr_target {
                return Err(Self::disk_full());
            }
            self.inner.incr_next_target()
        }
        fn creation_time(&self) -> chrono::DateTime<Utc> {
            self.inner.creation_time()
        }
        fn reset(&mut self, now: chrono::DateTime<Utc>) -> Result<(), StoreError> {
            if self.fail_reset {
                return Err(Self::disk_full());
            }
            self.inner.reset(now)
        }
    }

    fn stored(session: &Session) -> Vec<(u32, String)> {
        session.msg_store.get(1, u32::MAX).unwrap()
    }

    // A: every kind of outbound message — admin (Logon, Heartbeat, TestRequest), a
    // session Reject, and an app message — is stored under the seq it carries on the
    // wire, and the stored string is byte-identical to what the responder received.
    // This is what 9.6 will resend from, so "close enough" isn't enough.
    #[test]
    fn test_every_outbound_message_is_stored_byte_identical_under_its_seq() {
        let (mut session, mock_state) = make_logged_on_session();

        session.generate_logon().unwrap();
        session.generate_heartbeat(None).unwrap();
        session.generate_test_request("probe").unwrap();
        session.generate_reject(7, SessionRejectError::RequiredTagMissing { tag: 49 }).unwrap();
        session.send_app_message(app_msg("D")).unwrap();

        let sent: Vec<String> = mock_state.sent().into_iter().collect();
        assert_eq!(sent.len(), 5);
        let expected: Vec<(u32, String)> = (1..=5).zip(sent.iter().cloned()).collect();
        assert_eq!(stored(&session), expected, "store == wire, seqs 1..=5 in order");
        for (seq, wire) in &expected {
            assert!(sent_message_contains(wire, 34, &seq.to_string()), "stored under its own 34");
        }
        assert_eq!(session.msg_store.next_sender(), 6);
    }

    // B: an app veto (DonotSend) happens before send_raw — nothing stored, seq kept.
    #[test]
    fn test_vetoed_app_message_is_not_stored() {
        let app = Box::new(ScriptedApp::new(VecDeque::new(), false, true));
        let (mut session, mock_state) = make_logged_on_session_with_app(app);

        session.send_app_message(app_msg("D")).unwrap();

        assert!(mock_state.sent().is_empty());
        assert!(stored(&session).is_empty(), "vetoed → no record");
        assert_eq!(session.msg_store.next_sender(), 1, "vetoed → seq not consumed");
    }

    // B: D5d — an app message while not logged on is refused with NotLoggedOn and NOT
    // stored (no QFJ-style persist-while-down to be delivered later via resend).
    #[test]
    fn test_app_message_while_not_logged_on_is_not_stored() {
        let (mut session, mock_state) = make_session(); // responder present, no logon

        let result = session.send_app_message(app_msg("D"));

        assert!(matches!(result, Err(SendError::NotLoggedOn)));
        assert!(mock_state.sent().is_empty());
        assert!(stored(&session).is_empty());
        assert_eq!(session.msg_store.next_sender(), 1);
    }

    // B: send_raw's own guard. With no responder (e.g. after disconnect) an admin send
    // returns NotLoggedOn — it used to panic on responder.unwrap() — and the guard runs
    // BEFORE the store write, so no record and no consumed seq.
    #[test]
    fn test_send_without_responder_errors_and_stores_nothing() {
        let (mut session, mock_state) = make_logged_on_session();
        session.responder = None;

        let result = session.generate_heartbeat(None);

        assert!(matches!(result, Err(SendError::NotLoggedOn)));
        assert!(mock_state.sent().is_empty());
        assert!(stored(&session).is_empty(), "guard precedes the store write");
        assert_eq!(session.msg_store.next_sender(), 1);
    }

    // C: the store write fails → persist-then-send means nothing reaches the wire and
    // the seq isn't consumed. send_raw only reports (SendError::Store); tearing down is
    // the caller's job, so the connection is still up here.
    #[test]
    fn test_send_raw_store_failure_sends_nothing_and_reports() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store = FailingStore::failing_set();

        let result = session.generate_heartbeat(None);

        assert!(matches!(result, Err(SendError::Store(StoreError::Io(_)))));
        assert!(mock_state.sent().is_empty(), "not persisted → not sent");
        assert_eq!(session.msg_store.next_sender(), 1);
        assert!(!mock_state.is_disconnected(), "policy belongs to the caller");
    }

    // C, special class: the combined call half-succeeds — set() stores the record but
    // incr_next_sender() fails (seq at u32::MAX, SeqNumExhausted). Still nothing is
    // sent. The record left at MAX is the D5a "crash between set and incr" shape: the
    // number was never used on the wire, so a later write to it is harmless.
    #[test]
    fn test_send_raw_seq_exhausted_after_set_sends_nothing() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store.set_next_sender(u32::MAX).unwrap();

        let result = session.generate_heartbeat(None);

        assert!(matches!(result, Err(SendError::Store(StoreError::SeqNumExhausted))));
        assert!(mock_state.sent().is_empty(), "incr failed → not sent");
        assert_eq!(session.msg_store.next_sender(), u32::MAX, "no wrap, number unchanged");
        assert_eq!(session.msg_store.get(u32::MAX, u32::MAX).unwrap().len(), 1);
    }

    // C via next_tick, logged on: the heartbeat can't be persisted → disconnect, and no
    // Logout attempt (it would hit the same store).
    #[test]
    fn test_next_tick_heartbeat_store_failure_disconnects_without_logout() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store = FailingStore::failing_set();
        session.state.last_sent_time = Instant::now() - Duration::from_secs(31);
        session.state.last_received_time = Instant::now();

        session.next_tick();

        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
    }

    // C via next_tick, initiator pre-logon (different state class): the Logon can't be
    // persisted → disconnect, and logon_sent is never set for a Logon that didn't go out.
    #[test]
    fn test_next_tick_initiator_logon_store_failure_disconnects() {
        let (mut session, mock_state) = make_initiator_session();
        session.is_active = true;
        session.msg_store = FailingStore::failing_set();

        session.next_tick();

        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
        assert!(!session.state.logon_sent);
    }

    // C via an inbound admin handler: the Heartbeat answering a TestRequest can't be
    // persisted → SendErr → on_inbound_error → Break + disconnect, no Logout.
    #[test]
    fn test_test_request_reply_store_failure_disconnects_without_logout() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store = FailingStore::failing_set();
        let mut msg = make_msg("1", "TARGET", "SENDER", 1);
        msg.set_body_field(112, "TEST123");

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
    }

    // C via the app-response path: the app's reply to an inbound app message can't be
    // persisted → same fatal outcome, no Logout.
    #[test]
    fn test_app_response_store_failure_disconnects_without_logout() {
        let app = Box::new(ScriptedApp::new(VecDeque::new(), true, false));
        let (mut session, mock_state) = make_logged_on_session_with_app(app);
        session.msg_store = FailingStore::failing_set();

        let flow = session.next_message(make_msg("V", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
    }

    // C via on_inbound_error's Reject arm: a missing header field is normally
    // recoverable (Reject + Continue), but a Reject that can't be persisted turns it
    // fatal — Break + disconnect, no Logout. The target seq isn't advanced either:
    // generate_reject fails before reject_message's incr_next_target.
    #[test]
    fn test_reject_store_failure_turns_recoverable_error_fatal() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store = FailingStore::failing_set();

        let flow = session.next_message(make_msg_missing("D", 49));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // C via the transport's parse-failure path (connection::process_inbound_msg →
    // reject_or_disconnect): same rule, so the read loop gets Break and stops.
    // Fixture: the harness's well-formed TestRequest with undefined tag 99999, which
    // parses to a Reject (see test_harness_wellformed_but_invalid_messages_are_rejected).
    #[test]
    fn test_harness_reject_store_failure_breaks_read_loop() {
        let (mut session, mock_state) = make_harness_session();
        session.msg_store = FailingStore::failing_set();
        let wire = "8=FIX.4.3|9=86|35=1|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|112=TESTID1|99999=garbage|10=213";

        let flow =
            crate::transport::sync::connection::process_inbound_msg(&mut session, &soh(wire));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
    }

    // C, classification: InboundMsgError::Store is fatal without a Logout, same as
    // SendErr (see test_on_inbound_error_send_err_is_fatal_without_logout).
    #[test]
    fn test_on_inbound_error_store_is_fatal_without_logout() {
        let (mut session, mock_state) = make_logged_on_session();

        let flow = session.on_inbound_error(1, InboundMsgError::Store(FailingStore::disk_full()));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        assert!(mock_state.sent().is_empty());
    }

    // C via next_logon: a Logon with ResetSeqNumFlag=Y whose store reset fails. It is
    // still pre-logon, so the gate applies — silent disconnect, no Logon reply — and the
    // session never logs on. (reset_session used to panic here.)
    #[test]
    fn test_logon_reset_store_failure_disconnects_silently() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;
        session.msg_store = FailingStore::failing_reset();
        let mut logon = make_msg("A", "TARGET", "SENDER", 1);
        logon.set_body_field(141, "Y");

        let flow = session.next_message(logon);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
        assert!(!session.state.logon_received);
    }

    // C after a disconnect: reset_on_logout's reset runs after next_logout has
    // disconnected. Its failure is only logged — propagating would send
    // on_inbound_error into a Logout with no responder. The Logout reply still went
    // out, exactly once, and nothing panics.
    #[test]
    fn test_reset_on_logout_store_failure_is_logged_not_propagated() {
        let (mut session, mock_state) = make_logged_on_session();
        session.reset_on_logout = true;
        session.msg_store = FailingStore::failing_reset();

        let flow = session.next_message(make_msg("5", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"), "the Logout reply went out");
        assert!(mock_state.is_disconnected());
    }

    // C inside disconnect(): reset_on_disconnect's reset failure is logged, and the
    // teardown still completes — on_logout fires, the responder is dropped.
    #[test]
    fn test_reset_on_disconnect_store_failure_still_completes_teardown() {
        let (mut session, mock_state, spy) = make_logged_on_session_spy();
        session.reset_on_disconnect = true;
        session.msg_store = FailingStore::failing_reset();

        session.disconnect();

        assert!(mock_state.is_disconnected());
        assert!(spy.calls().contains(&"on_logout".to_string()));
        assert!(session.responder.is_none());
    }

    // D: a pre-logon identity failure stays silent, and so consumes no seq of the real
    // session and stores nothing. Otherwise a stranger's bad Logon would leave a gap
    // the real counterparty has to recover from on its next logon.
    #[test]
    fn test_pre_logon_silent_error_consumes_no_seq() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;

        let flow = session.next_message(make_msg("A", "WRONG", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.sent().is_empty());
        assert!(stored(&session).is_empty());
        assert_eq!(session.msg_store.next_sender(), 1);
    }

    // --- 9.4: advance the inbound seq AFTER processing (D2b) ---
    //
    // Every handler is check → act → advance. The success class (Heartbeat, TestRequest,
    // app message at the expected seq → +1) is covered by the *_increments_target_seq_num
    // tests above. Axes covered here:
    //   A. the act fails part-way → NOT consumed (target unchanged): Logon reply, TestRequest
    //      reply, app response can't be sent. Contrast: a BusinessMessageReject IS a
    //      completed answer → consumed.
    //   B. the advance itself fails → fatal, no Logout — but the reply already went out
    //      (the at-least-once trade-off, stated as a test).
    //   C. too high → still processed, NOT consumed (9.4 interim; 9.7 queues): app message,
    //      Logon (D10a: logon completes).
    //   D. Logout (D10b / QFJ-750): never fails on its seq; consumed only at the expected
    //      seq; advance precedes disconnect (reset_on_disconnect regression).
    //   E. rejected Logon: consumed only at the expected seq; advance precedes disconnect
    //      (reset_on_disconnect regression); an advance failure is only logged.

    // A: the acceptor's Logon reply can't be persisted → the Logon is not consumed.
    #[test]
    fn test_logon_reply_failure_leaves_logon_unconsumed() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;
        session.msg_store = FailingStore::failing_set();

        let flow = session.next_message(make_msg("A", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // A: the Heartbeat answering a TestRequest can't be persisted → not consumed.
    #[test]
    fn test_test_request_reply_failure_leaves_it_unconsumed() {
        let (mut session, _) = make_logged_on_session();
        session.msg_store = FailingStore::failing_set();

        let flow = session.next_message(make_msg("1", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // A: the app's response can't be persisted → the inbound app message is not
    // consumed, so after reconnect it is resent (PossDupFlag=Y) instead of lost.
    #[test]
    fn test_app_response_failure_leaves_app_message_unconsumed() {
        let app = Box::new(ScriptedApp::new(VecDeque::new(), true, false));
        let (mut session, _) = make_logged_on_session_with_app(app);
        session.msg_store = FailingStore::failing_set();

        let flow = session.next_message(make_msg("V", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // A, contrast: the app refusing a message with a BusinessMessageReject is a
    // COMPLETED answer — the message is consumed and the session carries on.
    #[test]
    fn test_business_reject_consumes_the_message() {
        let (mut session, mock_state) = make_logged_on_session_with_app(Box::new(FailingApp));

        let flow = session.next_message(make_msg("D", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "j"));
        assert_eq!(session.msg_store.next_target(), 2);
    }

    // B: the advance itself fails. The act (the Heartbeat reply) has already happened
    // and is on the wire; the TestRequest stays unconsumed, so after reconnect it is
    // resent and answered again — at-least-once. The store failure is fatal without a
    // Logout (InboundMsgError::Store).
    #[test]
    fn test_advance_failure_after_reply_disconnects_without_logout() {
        let (mut session, mock_state) = make_logged_on_session();
        session.msg_store = FailingStore::failing_incr_target();
        let mut msg = make_msg("1", "TARGET", "SENDER", 1);
        msg.set_body_field(112, "TEST123");

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1, "only the Heartbeat reply — no Logout");
        assert!(sent_message_contains(&sent[0], 35, "0"));
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // C: a too-high app message is still delivered (9.4 keeps today's processing; 9.7
    // queues it instead) but NOT consumed — the expected seq never skips past a gap.
    #[test]
    fn test_too_high_app_message_is_delivered_but_not_consumed() {
        let (mut session, _, spy) = make_logged_on_session_spy();

        let flow = session.next_message(make_msg("D", "TARGET", "SENDER", 5));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(spy.calls().contains(&"from_app".to_string()));
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // C, D10a: a too-high Logon (the restart-without-reset case) still completes — the
    // session logs on and the acceptor replies — but is not consumed. With `?` on a
    // too-high Err this would silently disconnect on every such reconnect.
    #[test]
    fn test_too_high_logon_completes_but_is_not_consumed() {
        let (mut session, mock_state) = make_session();
        session.is_active = true;

        let flow = session.next_message(make_msg("A", "TARGET", "SENDER", 5));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(session.state.logon_received);
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "A"), "acceptor replied");
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // D, regression: a too-low Logout is NOT fatal (D10b). It reaches the app and is
    // confirmed with a plain Logout — not answered with "MsgSeqNum too low" — and is not
    // consumed.
    #[test]
    fn test_too_low_logout_is_confirmed_not_rejected() {
        let (mut session, mock_state, spy) = make_logged_on_session_spy();
        session.msg_store.set_next_target(5).unwrap();

        let flow = session.next_message(make_msg("5", "TARGET", "SENDER", 3));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(spy.calls().contains(&"from_admin".to_string()), "app saw the Logout");
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"));
        assert!(!sent[0].contains("\x0158="), "plain confirmation, no error text");
        assert!(mock_state.is_disconnected());
        assert_eq!(session.msg_store.next_target(), 5);
    }

    // D: a too-high Logout is confirmed too, and not consumed (no queue, no resend: the
    // gap is recovered at the next Logon).
    #[test]
    fn test_too_high_logout_is_confirmed_not_consumed() {
        let (mut session, mock_state) = make_logged_on_session();

        let flow = session.next_message(make_msg("5", "TARGET", "SENDER", 9));

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"));
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // D, ordering: the expected-seq Logout's advance happens BEFORE disconnect(), so
    // reset_on_disconnect has the last word and the session restarts at 1 — advancing
    // after the reset would leave it expecting 2.
    #[test]
    fn test_logout_advance_precedes_reset_on_disconnect() {
        let (mut session, _) = make_logged_on_session();
        session.reset_on_disconnect = true;

        let flow = session.next_message(make_msg("5", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Continue(()));

        assert_eq!(session.msg_store.next_target(), 1);
    }

    // E, regression: same ordering for a rejected Logon. Advanced after disconnect, the
    // fresh store (target 1) would match seq 1 and be bumped to 2.
    #[test]
    fn test_rejected_logon_advance_precedes_reset_on_disconnect() {
        let (mut session, _) = make_pre_logon_session_with_app(Box::new(RejectingApp));
        session.reset_on_disconnect = true;

        let flow = session.next_message(make_msg("A", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // E: the consume is guarded by "was it the expected seq" (QFJ). A rejected too-high
    // Logon must not move the expected seq.
    #[test]
    fn test_rejected_too_high_logon_is_not_consumed() {
        let (mut session, mock_state) = make_pre_logon_session_with_app(Box::new(RejectingApp));

        let flow = session.next_message(make_msg("A", "TARGET", "SENDER", 5));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(sent_message_contains(&mock_state.sent()[0], 35, "5"), "still logged out");
        assert_eq!(session.msg_store.next_target(), 1);
    }

    // E: if consuming the rejected Logon fails, that's only logged — the Logout with
    // the reason still goes out and the session still disconnects.
    #[test]
    fn test_rejected_logon_advance_failure_still_logs_out() {
        let (mut session, mock_state) = make_pre_logon_session_with_app(Box::new(RejectingApp));
        session.msg_store = FailingStore::failing_incr_target();

        let flow = session.next_message(make_msg("A", "TARGET", "SENDER", 1));

        assert_eq!(flow, ControlFlow::Break(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"));
        assert!(mock_state.is_disconnected());
    }

    // --- 9.5: inbound PossDupFlag (D8; spec Vol 2 test case 2, rows c/e/f/g) ---
    //
    // Input axes: PossDupFlag(43) Y / absent / N × MsgSeqNum too low / expected / too
    // high × OrigSendingTime(122) earlier / equal / later than SendingTime(52) / absent /
    // malformed × handler (app, Heartbeat, TestRequest, Logon, Logout). Classes:
    //   A. too low + 43=Y, 122 ok or absent → discarded quietly: no callback, no reply,
    //      no advance (D8a). Too low + 43=N → still fatal (2c).
    //   B. 43=Y at the expected seq, 122 ≤ 52 or absent → processed normally (D8b/D8d).
    //      Equal is the boundary: a resend within the same second is fine.
    //   C. 43=Y, 122 > 52 → Reject 373=10 on 371=122, then Logout (D8c) — on ANY seq;
    //      advance only if expected. The check runs BEFORE the discard (a too-low
    //      duplicate with a bad 122 is not discarded quietly).
    //   D. 43=Y with a malformed 122 / malformed or missing 52 → recoverable Reject
    //      373=6 / 373=1 (the parser doesn't validate timestamps).
    //   E. must-not-fire: without 43=Y, 122 is never looked at.
    //   F. Logon: too low + 43=Y is still fatal (discarding would strand the session).
    //   G. Logout: exempt from the PossDup check (D10b: no checks on a Logout).
    // Not covered: SequenceReset's exemption (9.8 — no 35=4 handler yet).

    const SENDING_TIME: &str = "20261222-10:00:05.000";
    const ORIG_EARLIER: &str = "20261222-10:00:00.000";
    const ORIG_LATER: &str = "20261222-10:00:09.000";

    // A message with PossDupFlag=Y and SendingTime(52) = SENDING_TIME, plus
    // OrigSendingTime(122) if given. A TestRequest also gets its TestReqID(112).
    fn poss_dup_msg(msg_type: &str, seq: u32, orig_sending_time: Option<&str>) -> Message {
        let mut msg = make_msg(msg_type, "TARGET", "SENDER", seq);
        msg.set_header_field(43, "Y");
        msg.set_header_field(52, SENDING_TIME);
        if let Some(t) = orig_sending_time {
            msg.set_header_field(122, t);
        }
        if msg_type == "1" {
            msg.set_body_field(112, "TR1");
        }
        msg
    }

    // Logged on, expecting inbound seq 5 — so 3 is too low, 5 expected, 9 too high.
    fn session_expecting_5() -> (Session, MockState, AppSpy) {
        let (mut session, mock_state, spy) = make_logged_on_session_spy();
        session.msg_store.set_next_target(5).unwrap();
        (session, mock_state, spy)
    }

    fn assert_sending_time_reject_then_logout(sent: &VecDeque<String>, ref_seq: &str) {
        assert_eq!(sent.len(), 2, "Reject then Logout, nothing else");
        assert!(sent_message_contains(&sent[0], 35, "3"), "first a Reject");
        assert!(sent_message_contains(&sent[0], 373, "10"), "SendingTime accuracy problem");
        assert!(sent_message_contains(&sent[0], 371, "122"), "RefTagID = OrigSendingTime");
        assert!(sent_message_contains(&sent[0], 45, ref_seq), "RefSeqNum");
        assert!(sent_message_contains(&sent[1], 35, "5"), "then a Logout");
    }

    // A: an app-message resend we already processed — dropped, the app never sees it.
    #[test]
    fn test_poss_dup_too_low_app_msg_is_discarded() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 3, Some(ORIG_EARLIER)));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(mock_state.sent().is_empty(), "no reply of any kind");
        assert!(!spy.calls().contains(&"from_app".to_string()));
        assert_eq!(session.msg_store.next_target(), 5, "no advance");
        assert!(!mock_state.is_disconnected());
    }

    // A: a duplicate TestRequest was answered the first time — no second Heartbeat.
    #[test]
    fn test_poss_dup_too_low_test_request_gets_no_heartbeat() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("1", 3, Some(ORIG_EARLIER)));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(mock_state.sent().is_empty());
        assert!(!spy.calls().contains(&"from_admin".to_string()));
        assert_eq!(session.msg_store.next_target(), 5);
    }

    // A: same for a Heartbeat — not even the admin callback.
    #[test]
    fn test_poss_dup_too_low_heartbeat_is_discarded() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("0", 3, Some(ORIG_EARLIER)));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(mock_state.sent().is_empty());
        assert!(!spy.calls().contains(&"from_admin".to_string()));
        assert_eq!(session.msg_store.next_target(), 5);
    }

    // A + D8d: no OrigSendingTime is lenient — still just a duplicate, discarded.
    #[test]
    fn test_poss_dup_too_low_without_orig_sending_time_is_discarded() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 3, None));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(mock_state.sent().is_empty());
        assert!(!spy.calls().contains(&"from_app".to_string()));
        assert_eq!(session.msg_store.next_target(), 5);
    }

    // A, negative: an explicit 43=N is not a resend — too low stays fatal (spec 2c).
    #[test]
    fn test_poss_dup_n_too_low_is_still_fatal() {
        let (mut session, mock_state, _) = session_expecting_5();
        let mut msg = poss_dup_msg("D", 3, Some(ORIG_EARLIER));
        msg.set_header_field(43, "N");

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Break(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"), "Logout, no Reject");
        assert!(mock_state.is_disconnected());
    }

    // B: a resend at the expected seq is processed and consumed like any message.
    #[test]
    fn test_poss_dup_at_expected_seq_is_processed() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 5, Some(ORIG_EARLIER)));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(spy.calls().contains(&"from_app".to_string()));
        assert!(mock_state.sent().is_empty(), "no Reject");
        assert_eq!(session.msg_store.next_target(), 6);
    }

    // B, boundary: OrigSendingTime == SendingTime (resent within the same instant) is
    // NOT "later" — must be accepted. Catches a `>=` in place of `>`.
    #[test]
    fn test_poss_dup_orig_sending_time_equal_is_accepted() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 5, Some(SENDING_TIME)));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(spy.calls().contains(&"from_app".to_string()));
        assert!(mock_state.sent().is_empty());
        assert_eq!(session.msg_store.next_target(), 6);
    }

    // B + D8d: 43=Y without 122 at the expected seq — accepted (spec 2g would Reject
    // 373=1; QFJ's lenient default instead).
    #[test]
    fn test_poss_dup_without_orig_sending_time_is_accepted() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 5, None));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(spy.calls().contains(&"from_app".to_string()));
        assert!(mock_state.sent().is_empty());
        assert_eq!(session.msg_store.next_target(), 6);
    }

    // B: too high + 43=Y behaves as any too-high message (9.4 interim): processed, not
    // consumed. PossDupFlag doesn't turn a gap into a discard.
    #[test]
    fn test_poss_dup_too_high_is_processed_not_consumed() {
        let (mut session, _, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 9, Some(ORIG_EARLIER)));

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(spy.calls().contains(&"from_app".to_string()));
        assert_eq!(session.msg_store.next_target(), 5);
    }

    // C: 122 later than 52 at the expected seq → Reject 373=10 (371=122), consumed,
    // then Logout + disconnect. The app never sees it.
    #[test]
    fn test_poss_dup_orig_sending_time_later_rejects_then_logs_out() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 5, Some(ORIG_LATER)));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_sending_time_reject_then_logout(&mock_state.sent(), "5");
        assert!(mock_state.is_disconnected());
        assert!(!spy.calls().contains(&"from_app".to_string()));
        assert_eq!(session.msg_store.next_target(), 6, "expected seq → consumed");
    }

    // C: the time check runs BEFORE the discard — a too-low duplicate with a bad 122
    // is not dropped quietly. And it's not consumed: it's already behind the target.
    #[test]
    fn test_poss_dup_too_low_with_bad_orig_sending_time_is_not_discarded() {
        let (mut session, mock_state, _) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 3, Some(ORIG_LATER)));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_sending_time_reject_then_logout(&mock_state.sent(), "3");
        assert_eq!(session.msg_store.next_target(), 5, "too low → no advance");
    }

    // C: too high with a bad 122 — same reaction, and no advance past the gap.
    #[test]
    fn test_poss_dup_too_high_with_bad_orig_sending_time_does_not_advance() {
        let (mut session, mock_state, _) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 9, Some(ORIG_LATER)));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_sending_time_reject_then_logout(&mock_state.sent(), "9");
        assert_eq!(session.msg_store.next_target(), 5, "too high → no advance");
    }

    // C on an admin handler: a TestRequest with a bad 122 is not answered with a
    // Heartbeat — only the Reject and the Logout go out.
    #[test]
    fn test_poss_dup_test_request_with_bad_orig_sending_time_gets_no_heartbeat() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("1", 5, Some(ORIG_LATER)));

        assert_eq!(flow, ControlFlow::Break(()));
        assert_sending_time_reject_then_logout(&mock_state.sent(), "5");
        assert!(!spy.calls().contains(&"from_admin".to_string()));
    }

    // C: the Reject can't be persisted → our side broke: disconnect, no Logout (it
    // would go through the same failing store).
    #[test]
    fn test_poss_dup_bad_orig_sending_time_reject_failure_disconnects_without_logout() {
        let (mut session, mock_state, _) = session_expecting_5();
        session.msg_store = FailingStore::failing_set();
        session.msg_store.set_next_target(5).unwrap();

        let flow = session.next_message(poss_dup_msg("D", 5, Some(ORIG_LATER)));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.sent().is_empty());
        assert!(mock_state.is_disconnected());
    }

    // D: a present but malformed 122 is not "omitted" — Reject 373=6 on 371=122, keep
    // the connection, consume it (expected seq), app doesn't see it.
    #[test]
    fn test_poss_dup_malformed_orig_sending_time_is_rejected() {
        let (mut session, mock_state, spy) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 5, Some("not-a-time")));

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "3"));
        assert!(sent_message_contains(&sent[0], 373, "6"), "incorrect data format");
        assert!(sent_message_contains(&sent[0], 371, "122"));
        assert!(!mock_state.is_disconnected());
        assert!(!spy.calls().contains(&"from_app".to_string()));
        assert_eq!(session.msg_store.next_target(), 6);
    }

    // D: same malformed 122 on a too-low duplicate — Rejected (not discarded), and the
    // Reject does NOT advance the target (reject_message advances only on expected).
    #[test]
    fn test_poss_dup_too_low_malformed_orig_sending_time_rejects_without_advance() {
        let (mut session, mock_state, _) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("D", 3, Some("not-a-time")));

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 373, "6"));
        assert_eq!(session.msg_store.next_target(), 5);
    }

    // D: a valid 122 but a malformed SendingTime(52) — Reject 373=6 on 371=52. (Before
    // 9.5 this was an unwrap → panic with the session mutex held.)
    #[test]
    fn test_poss_dup_malformed_sending_time_is_rejected() {
        let (mut session, mock_state, _) = session_expecting_5();
        let mut msg = poss_dup_msg("D", 5, Some(ORIG_EARLIER));
        msg.set_header_field(52, "garbage");

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 373, "6"));
        assert!(sent_message_contains(&sent[0], 371, "52"));
    }

    // D: a valid 122 but no SendingTime(52) at all — Reject 373=1 on 371=52.
    #[test]
    fn test_poss_dup_missing_sending_time_is_rejected() {
        let (mut session, mock_state, _) = session_expecting_5();
        let mut msg = make_msg("D", "TARGET", "SENDER", 5);
        msg.set_header_field(43, "Y");
        msg.set_header_field(122, ORIG_EARLIER);

        let flow = session.next_message(msg);

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 373, "1"), "required tag missing");
        assert!(sent_message_contains(&sent[0], 371, "52"));
    }

    // E, must-not-fire: without 43=Y, 122 is never looked at — neither a later one nor
    // a malformed one causes a Reject.
    #[test]
    fn test_orig_sending_time_ignored_without_poss_dup() {
        for orig in [ORIG_LATER, "not-a-time"] {
            let (mut session, mock_state, spy) = session_expecting_5();
            let mut msg = make_msg("D", "TARGET", "SENDER", 5);
            msg.set_header_field(52, SENDING_TIME);
            msg.set_header_field(122, orig);

            let flow = session.next_message(msg);

            assert_eq!(flow, ControlFlow::Continue(()), "122={}", orig);
            assert!(mock_state.sent().is_empty(), "122={}: no Reject", orig);
            assert!(spy.calls().contains(&"from_app".to_string()), "122={}", orig);
            assert_eq!(session.msg_store.next_target(), 6, "122={}", orig);
        }
    }

    // F: a too-low Logon is fatal even with 43=Y — a discard would leave the connection
    // up but never logged on. Pre-logon, so the gate makes it silent (as without 43=Y).
    #[test]
    fn test_poss_dup_too_low_logon_is_fatal_not_discarded() {
        let (mut session, mock_state, spy) = make_session_spy();
        session.is_active = true;
        session.msg_store.set_next_target(5).unwrap();

        let flow = session.next_message(poss_dup_msg("A", 3, Some(ORIG_EARLIER)));

        assert_eq!(flow, ControlFlow::Break(()));
        assert!(mock_state.is_disconnected());
        assert!(mock_state.sent().is_empty(), "pre-logon → silent");
        assert!(!session.state.logon_received);
        assert!(!spy.calls().contains(&"on_logon".to_string()));
        assert_eq!(session.msg_store.next_target(), 5);
    }

    // G: a Logout is exempt from the PossDup check (D10b: no checks on a Logout) — even
    // too low with a bad 122, the counterparty's goodbye is confirmed, not Rejected.
    #[test]
    fn test_poss_dup_logout_with_bad_orig_sending_time_is_still_confirmed() {
        let (mut session, mock_state, _) = session_expecting_5();

        let flow = session.next_message(poss_dup_msg("5", 3, Some(ORIG_LATER)));

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = mock_state.sent();
        assert_eq!(sent.len(), 1);
        assert!(sent_message_contains(&sent[0], 35, "5"), "our Logout, no Reject");
        assert!(mock_state.is_disconnected());
        assert_eq!(session.msg_store.next_target(), 5, "too low → not consumed");
    }

    // reject_message consumes the rejected message only if it was the expected seq
    // (as QFJ) — a too-low one is already behind the target, a too-high one must not
    // skip the gap. (The expected case is test_reject_message_sends_reject_and_advances…)
    #[test]
    fn test_reject_message_advances_only_at_expected_seq() {
        for seq in [3, 9] {
            let (mut session, mock_state, _) = session_expecting_5();

            session.reject_message(seq, SessionRejectError::UndefinedTag { tag: 9999 }).unwrap();

            assert_eq!(mock_state.sent().len(), 1, "seq {}: the Reject still goes out", seq);
            assert_eq!(session.msg_store.next_target(), 5, "seq {}: no advance", seq);
        }
    }

    // --- 9.6: answering a ResendRequest (D7, D10c) ---
    //
    // We are the resender. Setup sends real outbound messages through the engine (so
    // the store holds genuine wire strings at seqs 1..), then feeds a ResendRequest.
    // Input axes and classes:
    //   A. store contents × position: app only / admin only / admin at start, middle,
    //      end / Reject (the one admin that is resent) / unparseable stored message
    //      (D7d) / a seq missing from the store → each run of skipped seqs = ONE
    //      GapFill before the next resent message, plus a trailing one.
    //   B. what goes out: a resent message keeps 34 + body, gains 43=Y / 122 = original
    //      52 / new 52, and re-parses (9/10 recomputed); a GapFill is 35=4, 34 = run
    //      start, 36 = run end + 1, 123=Y, 43=Y, 122 = 52. Invariant (D5a): a resend
    //      stores nothing and consumes no seq.
    //   C. range clamping (D7e): EndSeqNo 0 / beyond our last sent / a sub-range;
    //      BeginSeqNo 0 / ≥ next sender; backwards range; nothing sent yet;
    //      out-of-u32 BeginSeqNo (passes the parser's i64 check) → Reject 373=6.
    //   D. app veto (D7c): vetoed seq joins the run — no overlapping GapFills even
    //      when the veto follows an admin run; the app sees 43=Y + 122 but its edits
    //      never reach the wire; callbacks: one on_app_msg_sending per app resend,
    //      none for a resent Reject, on_admin_msg_sending only for GapFills.
    //   E. the ResendRequest's own seq/flags: expected → consumed; too high → still
    //      answered, not consumed (D10c); 43=Y → no resend, consumed (D7f); too low +
    //      43=Y → discarded (9.5).
    //   F. state: after our Logout is sent, a ResendRequest is still answered.
    //   G. a socket write fails mid-resend → stop (as QFJ), ResendRequest unconsumed.
    // Not covered: persist_messages = false (TODO 9.10); a store `get` error (no
    // FailingStore mode for it — it takes the generic Store → disconnect path).

    #[derive(Clone, Copy)]
    enum Out {
        App,     // a BusinessMessageReject (35=j): an app message that re-parses
        AppVeto, // same, but ResendVetoApp vetoes its RESEND (Text 58 = "VETO")
        AppBad,  // a bare 35=D: sent fine (outbound isn't validated), won't re-parse
        Hb,      // Heartbeat
        Rej,     // session Reject (35=3)
        Hole,    // a seq consumed with nothing stored
    }

    fn biz_reject(text: &str) -> Message {
        let mut m = Message::new();
        m.set_header_field(35, "j");
        m.set_body_field(372, "D");
        m.set_body_field(380, "0");
        m.set_body_field(58, text);
        m
    }

    fn send_outbound(session: &mut Session, outbound: &[Out]) {
        for out in outbound {
            match out {
                Out::App => session.send_app_message(biz_reject("ok")).unwrap(),
                Out::AppVeto => session.send_app_message(biz_reject("VETO")).unwrap(),
                Out::AppBad => session.send_app_message(app_msg("D")).unwrap(),
                Out::Hb => session.generate_heartbeat(None).unwrap(),
                Out::Rej => session
                    .generate_reject(1, SessionRejectError::UndefinedTag { tag: 9999 })
                    .unwrap(),
                Out::Hole => {
                    let next = session.msg_store.next_sender();
                    session.msg_store.set_next_sender(next + 1).unwrap();
                }
            }
        }
    }

    fn resend_request(seq: u32, begin: &str, end: &str) -> Message {
        let mut m = make_msg("2", "TARGET", "SENDER", seq);
        m.set_body_field(7, begin);
        m.set_body_field(16, end);
        m
    }

    fn field_value(wire: &str, tag: u32) -> Option<String> {
        let prefix = format!("{}=", tag);
        wire.split('\x01')
            .find(|seg| seg.starts_with(&prefix))
            .map(|seg| seg[prefix.len()..].to_string())
    }

    // "GF 3->5" for a GapFill (34 → NewSeqNo), "j 2" / "3 2" for a resent message
    // (MsgType + its seq): the resend answer reads as one comparable list.
    fn summarize(wire: &str) -> String {
        let f = |tag| field_value(wire, tag).unwrap_or_default();
        if f(35) == "4" {
            format!("GF {}->{}", f(34), f(36))
        } else {
            format!("{} {}", f(35), f(34))
        }
    }

    // A logged-on session that has already sent `outbound`; sent()/calls() only show
    // what happened after setup.
    struct ResendFixture {
        session: Session,
        mock: MockState,
        spy: Option<AppSpy>,
        sent_base: usize,
        calls_base: usize,
    }

    impl ResendFixture {
        fn new(outbound: &[Out]) -> Self {
            let (session, mock, spy) = make_logged_on_session_spy();
            Self::setup(session, mock, Some(spy), outbound)
        }

        fn with_app(app: Box<dyn Application>, outbound: &[Out]) -> Self {
            let (session, mock) = make_logged_on_session_with_app(app);
            Self::setup(session, mock, None, outbound)
        }

        fn setup(
            mut session: Session,
            mock: MockState,
            spy: Option<AppSpy>,
            outbound: &[Out],
        ) -> Self {
            // The real FIX43 dictionary: a resend re-parses stored messages with full
            // validation — the empty default dictionary would reject every one.
            session.data_dict = Arc::new(HARNESS_DD.clone());
            send_outbound(&mut session, outbound);
            let sent_base = mock.sent().len();
            let calls_base = spy.as_ref().map_or(0, |s| s.calls().len());
            Self {
                session,
                mock,
                spy,
                sent_base,
                calls_base,
            }
        }

        fn request(&mut self, seq: u32, begin: &str, end: &str) -> ControlFlow<()> {
            self.session.next_message(resend_request(seq, begin, end))
        }

        fn sent(&self) -> Vec<String> {
            self.mock.sent().into_iter().skip(self.sent_base).collect()
        }

        fn summary(&self) -> Vec<String> {
            self.sent().iter().map(|w| summarize(w)).collect()
        }

        fn calls(&self) -> Vec<String> {
            let spy = self.spy.as_ref().expect("fixture built with the spy app");
            spy.calls().into_iter().skip(self.calls_base).collect()
        }

        fn count_calls(&self, name: &str) -> usize {
            self.calls().iter().filter(|c| *c == name).count()
        }
    }

    // A: only app messages → each resent, no GapFill. The ResendRequest reaches the
    // admin callback and is consumed (expected seq).
    #[test]
    fn test_resend_app_messages_only() {
        let mut fx = ResendFixture::new(&[Out::App, Out::App, Out::App]);

        let flow = fx.request(1, "1", "3");

        assert_eq!(flow, ControlFlow::Continue(()));
        assert_eq!(fx.summary(), ["j 1", "j 2", "j 3"]);
        assert_eq!(fx.count_calls("from_admin"), 1, "the ResendRequest itself");
        assert_eq!(fx.count_calls("to_app"), 3, "one veto check per app resend");
        assert_eq!(fx.session.msg_store.next_target(), 2, "consumed");
    }

    // A: admin runs at the start, in the middle and at the end → one GapFill per run,
    // each just before the next resent message, plus a trailing one.
    #[test]
    fn test_resend_admin_runs_become_one_gap_fill_each() {
        let mut fx = ResendFixture::new(&[Out::Hb, Out::App, Out::Hb, Out::Hb, Out::App, Out::Hb]);

        assert_eq!(fx.request(1, "1", "6"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["GF 1->2", "j 2", "GF 3->5", "j 5", "GF 6->7"]);
        assert_eq!(fx.count_calls("to_admin"), 3, "on_admin_msg_sending once per GapFill");
    }

    // A: nothing resendable at all → a single GapFill over the whole range.
    #[test]
    fn test_resend_admin_only_is_one_gap_fill() {
        let mut fx = ResendFixture::new(&[Out::Hb, Out::Hb, Out::Hb]);

        assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["GF 1->4"]);
    }

    // A: Reject is the one admin message that is resent (spec Vol 2, D7a) — and with
    // no callback: neither a veto check nor on_admin_msg_sending (it may not change).
    #[test]
    fn test_resend_reject_is_resent_without_callbacks() {
        let mut fx = ResendFixture::new(&[Out::Hb, Out::Rej, Out::App]);

        assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["GF 1->2", "3 2", "j 3"]);
        assert_eq!(fx.count_calls("to_admin"), 1, "only the GapFill");
        assert_eq!(fx.count_calls("to_app"), 1, "only the app message");
    }

    // A (D7d): our outbound is never validated, so a stored message can fail to
    // re-parse — it is gap-filled, not a panic, and the walk goes on.
    #[test]
    fn test_resend_unparseable_stored_message_is_gap_filled() {
        let mut fx = ResendFixture::new(&[Out::App, Out::AppBad, Out::App]);

        let flow = fx.request(1, "1", "3");

        assert_eq!(flow, ControlFlow::Continue(()));
        assert_eq!(fx.summary(), ["j 1", "GF 2->3", "j 3"]);
    }

    // A: a seq missing from the store (consumed, never stored) is covered by the
    // GapFill like a skipped admin message.
    #[test]
    fn test_resend_seq_missing_from_store_is_gap_filled() {
        let mut fx = ResendFixture::new(&[Out::App, Out::Hole, Out::App]);

        assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["j 1", "GF 2->3", "j 3"]);
    }

    // B (D7b): only the header changes — 43=Y, 122 = the ORIGINAL 52, a new 52; 34
    // and the body are as stored; 9/10 are recomputed (the resend re-parses).
    #[test]
    fn test_resent_message_changes_only_the_header() {
        let mut fx = ResendFixture::new(&[Out::App]);
        let original = stored(&fx.session)[0].1.clone();

        assert_eq!(fx.request(1, "1", "1"), ControlFlow::Continue(()));

        let sent = fx.sent();
        assert_eq!(sent.len(), 1);
        let resent = &sent[0];
        assert_eq!(field_value(resent, 43).as_deref(), Some("Y"));
        assert_eq!(field_value(resent, 122), field_value(&original, 52), "122 = original 52");
        assert!(field_value(resent, 52).is_some());
        for tag in [34, 35, 49, 56, 372, 380, 58] {
            assert_eq!(field_value(resent, tag), field_value(&original, tag), "tag {} kept", tag);
        }
        assert!(
            Message::from_str(resent, fx.session.data_dict().as_ref()).is_ok(),
            "BodyLength/CheckSum recomputed"
        );
    }

    // B: the GapFill's fields, and it re-parses (a valid 35=4).
    #[test]
    fn test_gap_fill_fields() {
        let mut fx = ResendFixture::new(&[Out::Hb, Out::Hb, Out::App]);

        assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

        let gf = &fx.sent()[0];
        assert_eq!(field_value(gf, 35).as_deref(), Some("4"));
        assert_eq!(field_value(gf, 34).as_deref(), Some("1"), "the first skipped seq");
        assert_eq!(field_value(gf, 36).as_deref(), Some("3"), "NewSeqNo = the next resent seq");
        assert_eq!(field_value(gf, 123).as_deref(), Some("Y"), "GapFill, not Reset");
        assert_eq!(field_value(gf, 43).as_deref(), Some("Y"));
        assert_eq!(field_value(gf, 122), field_value(gf, 52), "122 = 52 for a new message");
        assert!(Message::from_str(gf, fx.session.data_dict().as_ref()).is_ok());
    }

    // B, the D5a invariant: resent messages and GapFills reuse old seqs — nothing is
    // stored and the sender seq doesn't move. (Through send_raw, each would be stored
    // again and burn a new seq.)
    #[test]
    fn test_resend_stores_nothing_and_consumes_no_seq() {
        let mut fx = ResendFixture::new(&[Out::Hb, Out::App, Out::Hb]);
        let stored_before = stored(&fx.session);
        let next_sender_before = fx.session.msg_store.next_sender();

        assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

        assert_eq!(fx.sent().len(), 3, "GF, resend, GF went out");
        assert_eq!(stored(&fx.session), stored_before);
        assert_eq!(fx.session.msg_store.next_sender(), next_sender_before);
    }

    // C: EndSeqNo 0 means "everything" → clamped to our last sent seq.
    #[test]
    fn test_resend_end_zero_means_through_last_sent() {
        let mut fx = ResendFixture::new(&[Out::App, Out::App]);

        assert_eq!(fx.request(1, "1", "0"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["j 1", "j 2"]);
    }

    // C: EndSeqNo beyond our last sent seq → clamped (no GapFill up to 99).
    #[test]
    fn test_resend_end_beyond_last_sent_is_clamped() {
        let mut fx = ResendFixture::new(&[Out::App, Out::Hb]);

        assert_eq!(fx.request(1, "1", "99"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["j 1", "GF 2->3"]);
    }

    // C: BeginSeqNo 0 → from 1 (lenient, D7e) — never a GapFill with 34=0.
    #[test]
    fn test_resend_begin_zero_starts_at_one() {
        let mut fx = ResendFixture::new(&[Out::Hb, Out::App]);

        assert_eq!(fx.request(1, "0", "0"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["GF 1->2", "j 2"]);
    }

    // C: a sub-range — starts mid-store, and ends on an admin message: the trailing
    // GapFill's NewSeqNo is EndSeqNo + 1, not our next sender seq.
    #[test]
    fn test_resend_sub_range_bounds() {
        let mut fx = ResendFixture::new(&[Out::App, Out::Hb, Out::App, Out::Hb, Out::App]);

        assert_eq!(fx.request(1, "2", "4"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["GF 2->3", "j 3", "GF 4->5"]);
    }

    // C: nothing to resend — asks only for unsent seqs, a backwards range, or we've
    // sent nothing yet. No Reject (D7e), no GapFill, and still consumed.
    #[test]
    fn test_resend_nothing_to_resend_is_still_consumed() {
        let cases: [(&[Out], &str, &str); 3] = [
            (&[Out::App, Out::App], "3", "0"), // begin ≥ next sender (3)
            (&[Out::App, Out::App, Out::App], "3", "2"), // backwards
            (&[], "1", "0"),                   // nothing sent yet (next sender 1)
        ];
        for (outbound, begin, end) in cases {
            let mut fx = ResendFixture::new(outbound);

            let flow = fx.request(1, begin, end);

            assert_eq!(flow, ControlFlow::Continue(()), "{}..{}", begin, end);
            assert!(fx.sent().is_empty(), "{}..{}: nothing sent", begin, end);
            assert_eq!(fx.session.msg_store.next_target(), 2, "{}..{}: consumed", begin, end);
        }
    }

    // C: a BeginSeqNo that's a valid i64 but not a seq (-1) gets past the parser's
    // SEQNUM check → Reject 373=6 on tag 7, no resend.
    #[test]
    fn test_resend_out_of_range_begin_is_rejected() {
        let mut fx = ResendFixture::new(&[Out::App]);

        let flow = fx.request(1, "-1", "0");

        assert_eq!(flow, ControlFlow::Continue(()));
        let sent = fx.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(field_value(&sent[0], 35).as_deref(), Some("3"));
        assert_eq!(field_value(&sent[0], 373).as_deref(), Some("6"));
        assert_eq!(field_value(&sent[0], 371).as_deref(), Some("7"));
    }

    // Vetoes the RESEND of any app message whose Text(58) is "VETO" (first sends pass:
    // no 43=Y). Records what it saw, and edits every resend it's shown — those edits
    // must never reach the wire.
    struct ResendVetoApp {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Application for ResendVetoApp {
        fn on_create(&mut self, _s: &SessionId) {}
        fn on_logon(&mut self, _s: &SessionId) {}
        fn on_logout(&mut self, _s: &SessionId) {}
        fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
        fn on_admin_msg_received(
            &mut self,
            _s: &SessionId,
            _m: &Message,
        ) -> Result<(), RejectLogon> {
            Ok(())
        }
        fn on_app_msg_sending(&mut self, _s: &SessionId, m: &mut Message) -> Result<(), DonotSend> {
            if !matches!(m.get_header_field::<String>(43).as_deref(), Ok("Y")) {
                return Ok(());
            }
            self.seen.lock().unwrap().push(format!(
                "seq {} 43=Y 122={}",
                m.get_header_field::<String>(34).unwrap(),
                m.has_header_field(122)
            ));
            let veto = matches!(m.get_body_field::<String>(58).as_deref(), Ok("VETO"));
            m.set_body_field(58, "EDITED");
            if veto { Err(DonotSend) } else { Ok(()) }
        }
        fn on_app_msg_received(
            &mut self,
            _s: &SessionId,
            _m: Message,
        ) -> Result<Vec<Message>, BusinessMsgReject> {
            Ok(vec![])
        }
    }

    fn veto_fixture(outbound: &[Out]) -> (ResendFixture, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let app = Box::new(ResendVetoApp { seen: seen.clone() });
        (ResendFixture::with_app(app, outbound), seen)
    }

    // D (D7c): a vetoed app message is gap-filled like a skipped admin message.
    #[test]
    fn test_resend_vetoed_app_message_is_gap_filled() {
        let (mut fx, _) = veto_fixture(&[Out::App, Out::AppVeto, Out::App]);

        assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["j 1", "GF 2->3", "j 3"]);
    }

    // D: the veto is decided BEFORE any GapFill goes out. A veto right after an admin
    // run must extend that run — one GapFill 1->4 — not send GF 1->2 and then an
    // overlapping GF 1->4 (the counterparty would discard the second as a too-low
    // duplicate and end up re-requesting).
    #[test]
    fn test_resend_veto_after_admin_run_does_not_overlap_gap_fills() {
        let (mut fx, _) = veto_fixture(&[Out::Hb, Out::AppVeto, Out::Hb, Out::App]);

        assert_eq!(fx.request(1, "1", "4"), ControlFlow::Continue(()));

        assert_eq!(fx.summary(), ["GF 1->4", "j 4"]);
    }

    // D: the app is shown the final resend header (43=Y, 122) — that's how it spots a
    // resend and judges its age — but works on a clone: its edit never goes out.
    #[test]
    fn test_resend_app_sees_resend_header_but_cannot_modify() {
        let (mut fx, seen) = veto_fixture(&[Out::App]);

        assert_eq!(fx.request(1, "1", "1"), ControlFlow::Continue(()));

        assert_eq!(*seen.lock().unwrap(), ["seq 1 43=Y 122=true"]);
        assert_eq!(field_value(&fx.sent()[0], 58).as_deref(), Some("ok"), "edit discarded");
    }

    // E (D10c): a too-high ResendRequest is still answered at once — waiting for our
    // own gap first could deadlock both sides — but not consumed (9.7 queues it).
    #[test]
    fn test_too_high_resend_request_is_answered_not_consumed() {
        let mut fx = ResendFixture::new(&[Out::App]);

        let flow = fx.request(5, "1", "0");

        assert_eq!(flow, ControlFlow::Continue(()));
        assert_eq!(fx.summary(), ["j 1"]);
        assert_eq!(fx.session.msg_store.next_target(), 1);
    }

    // E (D7f): a PossDup ResendRequest is a replay of one already answered — no
    // resend, but it still reaches the app and is consumed.
    #[test]
    fn test_poss_dup_resend_request_does_not_resend() {
        let mut fx = ResendFixture::new(&[Out::App]);
        let mut req = resend_request(1, "1", "0");
        req.set_header_field(43, "Y");

        let flow = fx.session.next_message(req);

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(fx.sent().is_empty());
        assert_eq!(fx.count_calls("from_admin"), 1);
        assert_eq!(fx.session.msg_store.next_target(), 2);
    }

    // E (9.5): a too-low PossDup ResendRequest is discarded like any duplicate.
    #[test]
    fn test_too_low_poss_dup_resend_request_is_discarded() {
        let mut fx = ResendFixture::new(&[Out::App]);
        fx.session.msg_store.set_next_target(5).unwrap();
        let mut req = resend_request(3, "1", "0");
        req.set_header_field(43, "Y");

        let flow = fx.session.next_message(req);

        assert_eq!(flow, ControlFlow::Continue(()));
        assert!(fx.sent().is_empty());
        assert_eq!(fx.count_calls("from_admin"), 0);
        assert_eq!(fx.session.msg_store.next_target(), 5);
    }

    // F: after we've sent our Logout, the counterparty may ask for a resend before
    // confirming — it's answered, not treated as a wrong-state message (spec Vol 2).
    #[test]
    fn test_resend_request_answered_after_our_logout() {
        let mut fx = ResendFixture::new(&[Out::App]);
        fx.session.state.logout_sent = true;

        let flow = fx.request(1, "1", "0");

        assert_eq!(flow, ControlFlow::Continue(()));
        assert_eq!(fx.summary(), ["j 1"]);
        assert!(!fx.mock.is_disconnected());
    }

    // Accepts the first `ok_writes` writes, fails every one after; logs all attempts.
    struct FailAfterResponder {
        ok_writes: usize,
        attempts: Arc<Mutex<Vec<String>>>,
    }

    impl Responder for FailAfterResponder {
        fn send(&self, msg: &str) -> bool {
            let mut attempts = self.attempts.lock().unwrap();
            attempts.push(msg.to_string());
            attempts.len() <= self.ok_writes
        }

        fn disconnect(&self) {}
    }

    // G: a failed socket write ends the resend (as QFJ) — nothing more is written
    // into a dead connection — and the ResendRequest stays unconsumed (its answer is
    // incomplete, D2b), so it's asked again after the reconnect.
    #[test]
    fn test_resend_stops_at_first_failed_write() {
        let mut fx = ResendFixture::new(&[Out::App, Out::App, Out::App]);
        let attempts = Arc::new(Mutex::new(Vec::new()));
        fx.session.responder = Some(Box::new(FailAfterResponder {
            ok_writes: 1,
            attempts: attempts.clone(),
        }));

        let flow = fx.request(1, "1", "3");

        assert_eq!(flow, ControlFlow::Continue(()));
        let attempted: Vec<String> =
            attempts.lock().unwrap().iter().map(|w| summarize(w)).collect();
        assert_eq!(attempted, ["j 1", "j 2"], "stops after the failed write of seq 2");
        assert_eq!(fx.session.msg_store.next_target(), 1, "not consumed");
    }
}
