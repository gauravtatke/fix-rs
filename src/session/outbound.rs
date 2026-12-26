// Outbound: the app send API, the admin builders (send_*: build a message and
// send it), and the wire layer under them (transmit / transmit_unstored: stamp,
// finalize, persist, write).

use super::Session;
use crate::core::message::{self, Message};
use crate::errors::{BusinessMsgReject, SendError, SessionRejectError};
use log::{info, warn};
use std::error::Error;
use std::time::Instant;

// The MsgSeqNum(34) of an outbound message, read from the message itself (not
// store.next_sender()) so the store and the logs record the number actually on the
// wire. Every outbound message has one: initialize_header stamps it, and a resend
// keeps its stored one. It can only be missing if an on_*_msg_sending hook (which
// gets &mut Message) removed or garbled it — an application bug, hence the panic.
pub(super) fn outbound_seq_num(msg: &Message) -> u32 {
    msg.get_header_field::<u32>(34)
        .expect("outbound message has MsgSeqNum(34); an on_*_msg_sending hook removed it")
}

impl Session {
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
        // would reach the app callback and only then fail in transmit (NotLoggedOn).
        if self.responder.is_none() || !self.state.logon_received {
            return Err(SendError::NotLoggedOn);
        }
        self.initialize_header(&mut msg);
        if self.app.on_app_msg_sending(&self.id, &mut msg).is_err() {
            info!("{} outgoing app message vetoed (DonotSend)", self.id);
            return Ok(());
        }
        self.transmit(&mut msg)?;
        Ok(())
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

    // Builds and sends a Logon (MsgType=A) with HeartBtInt.
    pub(super) fn send_logon(&mut self) -> Result<(), SendError> {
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
        self.transmit(&mut msg)
    }

    // Builds and sends a Logout (MsgType=5) with optional Text reason.
    pub(super) fn send_logout(&mut self, reason: Option<&str>) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "5");
        self.initialize_header(&mut msg);
        if let Some(reason) = reason {
            msg.set_body_field(58, reason);
        }
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.transmit(&mut msg)
    }

    // Builds and sends a Heartbeat (MsgType=0). Echoes TestReqID if responding to a TestRequest.
    pub(super) fn send_heartbeat(&mut self, test_req_id: Option<&str>) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "0");
        if let Some(test_reqid) = test_req_id {
            msg.set_body_field(112, test_reqid);
        }
        self.initialize_header(&mut msg);
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.transmit(&mut msg)
    }

    // Builds and sends a TestRequest (MsgType=1) with the given TestReqID.
    pub(super) fn send_test_request(&mut self, req_id: &str) -> Result<(), SendError> {
        let mut msg = Message::new();
        msg.set_header_field(35, "1");
        msg.set_body_field(112, req_id);
        self.initialize_header(&mut msg);
        self.app.on_admin_msg_sending(&self.id, &mut msg);
        self.transmit(&mut msg)
    }

    // Builds and sends a session-level Reject (MsgType=3) referencing the
    // offending message via RefSeqNum(45), with SessionRejectReason(373) and,
    // when the reason carries them, Text(58) and RefTagID(371). Pure outbound
    // builder — same shape as the other send_* builders (transmit handles the
    // sender seq num); target-seq bookkeeping is the caller's job (reject_received).
    pub(super) fn send_reject(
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
        self.transmit(&mut msg)
    }

    // Stamps standard header fields (BeginString, CompIDs, MsgSeqNum, SendingTime)
    // on any outbound message. Shared by admin builders and the outbound app path.
    pub(super) fn initialize_header(&mut self, msg: &mut Message) {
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
    pub(super) fn transmit(&mut self, msg: &mut Message) -> Result<(), SendError> {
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
    // Everything else must go through transmit, or a seq number would be on the wire
    // without a stored copy (D5a). Returns whether the socket write succeeded, so a
    // resend can stop at the first failure instead of writing into a dead socket.
    pub(super) fn transmit_unstored(&mut self, msg: &mut Message) -> Result<bool, SendError> {
        if self.responder.is_none() {
            return Err(SendError::NotLoggedOn);
        }
        let outbound_seq = outbound_seq_num(msg);
        let wire = self.finalize_wire(msg);
        Ok(self.write_wire(&wire, outbound_seq))
    }

    // Shared by both exits: BodyLength + CheckSum, then the wire string.
    pub(super) fn finalize_wire(&self, msg: &mut Message) -> String {
        msg.set_body_len();
        msg.set_checksum();
        let wire = msg.to_string();
        info!("{} outgoing: {}", self.id, message::wire_display(&wire));
        wire
    }

    // Shared by both exits: the socket write. Callers have already checked there is
    // a responder; a disconnect can't happen in between (we hold &mut self).
    pub(super) fn write_wire(&mut self, wire: &str, outbound_seq: u32) -> bool {
        let sent = self.responder.as_ref().is_some_and(|r| r.send(wire));
        if !sent {
            warn!("{} socket write failed for seq {}", self.id, outbound_seq);
        }
        self.state.last_sent_time = Instant::now();
        sent
    }
}
