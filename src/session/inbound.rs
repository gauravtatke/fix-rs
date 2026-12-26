// Inbound processing: the receive_message entry point, routing, the error
// classification table (handle_inbound_error), the per-MsgType handlers
// (handle_*: reacting to a message the counterparty SENT us), and the checks
// they share (verify_*, check_*). Gap recovery lives in recovery.rs.

use super::{SeqCheck, Session, is_admin_msg_type, is_poss_dup};
use crate::convert;
use crate::core::message::Message;
use crate::errors::{InboundMsgError, RejectLogon, SendError, SessionRejectError, StoreError};
use chrono::{DateTime, Utc};
use log::{error, info, warn};
use std::ops::ControlFlow;
use std::time::Instant;

// Reads a UTCTimestamp header field for the session's own checks. The parser does
// not validate timestamp formats (validate_tag_value_for_type accepts UTCTimestamp
// as-is), so this is where a malformed one is caught: absent → RequiredTagMissing
// (Reject 373=1), unparseable → IncorrectDataFormatForValue (Reject 373=6).
pub(super) fn header_timestamp(
    msg: &Message,
    tag: u32,
) -> Result<DateTime<Utc>, SessionRejectError> {
    let raw = msg
        .get_header_field::<String>(tag)
        .map_err(|_| SessionRejectError::RequiredTagMissing { tag })?;
    convert::parse_fix_utc_timestamp(&raw, tag)
        .map_err(|_| SessionRejectError::IncorrectDataFormatForValue { tag })
}

// Checks an inbound MsgSeqNum against the expected target seq. A pure decision:
// it can't advance anything (D2b) — the handler advances via advance_target once
// the message is fully handled. Too low → Err (fatal) unless PossDupFlag=Y, then
// Ok(PossDupDuplicate) — a resend of one we already processed (D8a, spec Vol 2
// test 2e); too high → Ok(TooHigh) + warn; equal → Ok(Expected).
pub(super) fn check_seq(
    incoming: u32,
    expected: u32,
    poss_dup: bool,
) -> Result<SeqCheck, InboundMsgError> {
    if incoming > expected {
        warn!("message seq num {} exceeds expected {}", incoming, expected);
        return Ok(SeqCheck::TooHigh {
            expected,
            received: incoming,
        });
    }
    if incoming < expected {
        warn!("message seq num {} too low, expected {}", incoming, expected);
        return if !poss_dup {
            Err(InboundMsgError::SeqNumTooLow {
                received: incoming,
                expected,
            })
        } else {
            Ok(SeqCheck::PossDupDuplicate {
                expected,
                received: incoming,
            })
        };
    }
    Ok(SeqCheck::Expected)
}

// The PossDupFlag=Y sanity check (D8c, spec Vol 2 test 2f); the caller runs it only
// on a message with 43=Y. A resend can't have been originally sent AFTER it was
// resent, so OrigSendingTime(122) > SendingTime(52) means a broken clock/engine →
// SendingTimeAccuracyProblem (Reject 373=10 on 371=122, then Logout). Equal is
// fine: a resend within the same second. `seq` only goes into the error.
// TODO(9.8): SequenceReset (35=4) is exempt (as QFJ) — skip this check for it.
pub(super) fn check_orig_sending_time(msg: &Message, seq: u32) -> Result<(), InboundMsgError> {
    // Absent 122 is accepted (D8d, QFJ RequiresOrigSendingTime=N): some engines
    // omit it. A PRESENT but malformed 122 is not "omitted" → Reject 373=6.
    if !msg.has_header_field(122) {
        return Ok(());
    }
    let original_sending_time = header_timestamp(msg, 122)?;
    let curr_sending_time = header_timestamp(msg, 52)?;
    if original_sending_time > curr_sending_time {
        return Err(InboundMsgError::SendingTimeAccuracyProblem { seq });
    }
    Ok(())
}

impl Session {
    // Inbound entry point. Routes the message, then translates any failure into the
    // correct FIX response and a control signal for the read loop. All the
    // recoverable-vs-fatal *policy* lives here so the acceptor stays dumb: it only
    // learns "keep reading" (Continue) or "this session is done" (Break).
    // QFJ: Session.next(Message)
    pub(crate) fn receive_message(&mut self, msg: Message) -> ControlFlow<()> {
        // Routing consumes the message (an app message ends up owned by the
        // application), so keep the seq any Reject would reference.
        let seq = msg.get_header_field::<u32>(34).unwrap_or(0);
        match self.route_inbound(msg) {
            Ok(()) => ControlFlow::Continue(()),
            Err(err) => self.handle_inbound_error(seq, err),
        }
    }

    // Pure routing layer: extracts MsgType and dispatches to the per-type handler,
    // producing a typed SessionError on failure. Carries NO response policy — it just
    // `?`-propagates errors up to receive_message, which classifies and acts on them.
    // App-level messages fall through to verify -> seq check -> deliver_to_app ->
    // advance (the advance is skipped if dispatch fails, so the message isn't consumed).
    pub(super) fn route_inbound(&mut self, mut msg: Message) -> Result<(), InboundMsgError> {
        let msg_type =
            msg.get_msg_type().map_err(|_| SessionRejectError::RequiredTagMissing { tag: 35 })?;
        match msg_type.as_str() {
            "A" => self.handle_logon(&mut msg),
            "5" => self.handle_logout(&mut msg),
            "1" => self.handle_test_request(&mut msg),
            "0" => self.handle_heartbeat(&mut msg),
            "2" => self.handle_resend_request(&msg),
            _ => {
                self.verify_msg(&msg)?;
                let seq_check = self.verify_seq_and_poss_dup(&msg)?;
                // Discard AFTER check_orig_sending_time: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
                if matches!(seq_check, SeqCheck::PossDupDuplicate { .. }) {
                    return Ok(());
                }
                self.deliver_to_app(&msg_type, msg)?;
                self.advance_target(seq_check)?;
                Ok(())
            }
        }
    }

    // Classify an inbound failure into a FIX response + a read-loop signal. `seq` is
    // the failed message's MsgSeqNum (0 if absent), read by receive_message up front:
    // the message itself may already have been moved into the application.
    pub(super) fn handle_inbound_error(
        &mut self,
        seq: u32,
        err: InboundMsgError,
    ) -> ControlFlow<()> {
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
            // that reason and keep the connection. reject_received advances the target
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
            // first, then Logout. reject_received advances only if it was the expected
            // seq. If the Reject can't be persisted/sent, it's our side that broke →
            // no Logout (same failing store), as in the arm above.
            InboundMsgError::SendingTimeAccuracyProblem { seq } => {
                match self.reject_received(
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

    // Handles inbound Logon (MsgType=A). Guards: must be active and in session time.
    // Resets seq nums if ResetSeqNumFlag=Y, verifies, adopts the initiator's HeartBtInt
    // (acceptor), notifies app, and acceptors respond with their own Logon. The target
    // seq advances after the reply is sent and before on_logon (a notification that
    // can't fail): the store is consistent by the time the app hears of the logon.
    // A too-high Logon still completes (D10a) — 9.7 then queues it + ResendRequest.
    // QFJ: Session.nextLogon
    pub(super) fn handle_logon(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        if !self.is_active {
            return Err(InboundMsgError::InvalidStateForMsgType {
                msg_type: "A".to_string(),
            });
        }
        if !self.schedule.is_session_time() {
            return Err(InboundMsgError::OutOfSessionTime);
        }

        // Sequence-number reset policy — must precede the seq check so seq 1 is
        // accepted. Two triggers:
        //   - reset_on_logon config: an ACCEPTOR resets here (it hasn't sent anything
        //     yet). An INITIATOR already reset before sending its Logon (see tick),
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
            self.send_logon()?;
        }
        self.advance_target(seq_check)?;
        self.app.on_logon(&self.id);
        Ok(())
    }

    // Handles inbound Heartbeat (MsgType=0). Verify, seq check, notify app, advance.
    // No response.
    // QFJ: Session.nextHeartBeat
    pub(super) fn handle_heartbeat(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        self.verify_msg(msg)?;
        let seq_check = self.verify_seq_and_poss_dup(msg)?;
        // Discard AFTER check_orig_sending_time: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
        if matches!(seq_check, SeqCheck::PossDupDuplicate { .. }) {
            return Ok(());
        }
        self.app.on_admin_msg_received(&self.id, msg)?;
        self.advance_target(seq_check)?;
        Ok(())
    }

    // Handles inbound TestRequest (MsgType=1). Responds with Heartbeat echoing TestReqID,
    // then advances — a reply that can't be sent leaves the TestRequest unconsumed.
    // QFJ: Session.nextTestRequest
    pub(super) fn handle_test_request(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        self.verify_msg(msg)?;
        let seq_check = self.verify_seq_and_poss_dup(msg)?;
        // Discard AFTER check_orig_sending_time: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
        if matches!(seq_check, SeqCheck::PossDupDuplicate { .. }) {
            return Ok(());
        }
        self.app.on_admin_msg_received(&self.id, msg)?;
        let test_req_id = msg.get_body_field::<String>(112).ok();
        self.send_heartbeat(test_req_id.as_deref())?;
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
    // QFJ: Session.nextLogout
    pub(super) fn handle_logout(&mut self, msg: &mut Message) -> Result<(), InboundMsgError> {
        self.verify_msg(msg)?;
        // Deliberately NOT the check → act → advance_target shape of the other handlers:
        //  - No check_seq. A too-low Logout is not fatal and reaches the app like any
        //    other; check_seq + `?` would answer the counterparty's goodbye with our own
        //    Logout "MsgSeqNum too low" and never confirm theirs. All we need is "is it
        //    the expected seq", compared directly. (A MISSING 34 still `?`s to a
        //    Reject 373=1: a message without MsgSeqNum is malformed, Logout or not.)
        //  - No OrigSendingTime(122) check (check_orig_sending_time) either: a Logout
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
        let expected = self.msg_store.next_target();
        let is_expected_seq = incoming_seq_num == expected;
        if !is_expected_seq {
            warn!("{} Logout seq num {} (expected {})", self.id, incoming_seq_num, expected);
        }
        self.app.on_admin_msg_received(&self.id, msg)?;
        info!("{} event: Logout received", self.id);
        if !self.state.logout_sent {
            self.send_logout(None)?;
        }
        if is_expected_seq {
            self.msg_store.incr_next_target()?;
        }
        self.disconnect();
        // Reset after the Logout reply went out (it was stamped with the pre-reset
        // sender seq) and after the advance above.
        if self.reset_on_logout {
            // Already disconnected: nobody to tell and nothing left to tear down, so
            // log only. Propagating would send handle_inbound_error into a Logout on a
            // session with no responder.
            if let Err(e) = self.reset_session(Instant::now()) {
                warn!("{} reset after logout failed: {}", self.id, e);
            }
        }
        Ok(())
    }

    // Validates BeginString, logon state, and CompID match.
    // Does not check sequence numbers or dispatch to Application callbacks.
    pub(super) fn verify_msg(&mut self, msg: &Message) -> Result<(), InboundMsgError> {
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
        if !self.state.accepts(msg_type.as_str()) {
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
    // fatal before anything else), the OrigSendingTime check SECOND and on every seq
    // (D8c applies at the expected seq too). The returned SeqCheck is the only input
    // to the handler's discard / advance decision; check_orig_sending_time only
    // passes or fails.
    pub(super) fn verify_seq_and_poss_dup(
        &self,
        msg: &Message,
    ) -> Result<SeqCheck, InboundMsgError> {
        let incoming_seq_num = msg
            .get_header_field::<u32>(34)
            .map_err(|_| SessionRejectError::RequiredTagMissing { tag: 34 })?;
        let poss_dup = is_poss_dup(msg);
        let seq_check = check_seq(incoming_seq_num, self.msg_store.next_target(), poss_dup)?;
        if poss_dup {
            check_orig_sending_time(msg, incoming_seq_num)?;
        }
        Ok(seq_check)
    }

    // The last step of every inbound handler: check → act → ADVANCE (D2b,
    // at-least-once). Called only after every fallible step of handling the message
    // (app callback, reply sent), so a failure or crash part-way leaves the message
    // unconsumed and it is resent after reconnect (PossDupFlag=Y). A store error
    // propagates as InboundMsgError::Store → disconnect, no Logout.
    pub(super) fn advance_target(&mut self, seq_check: SeqCheck) -> Result<(), StoreError> {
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

    // Routes a verified inbound message to the appropriate Application callback.
    // Admin messages (MsgType 0-5, A) → on_admin_msg_received; all others → on_app_msg_received.
    //
    // The app-message callback RETURNS the responses it wants sent. Because the
    // returned Vec is owned, the borrow of `self.app` ends the moment the call
    // returns — which frees `self` for the `send_app_message` loop below. This
    // is the whole trick: the app never reaches back into the session, so there
    // is no cycle and no borrow conflict, even though the app lives inside self.
    pub(super) fn deliver_to_app(
        &mut self,
        msg_type: &str,
        msg: Message,
    ) -> Result<(), InboundMsgError> {
        if is_admin_msg_type(msg_type) {
            // A RejectLogon from the admin callback (app vetoed the logon) is
            // session-fatal, so it still propagates via `?` — receive_message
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

    // Inbound-side handler for a well-formed-but-invalid message: send a Reject
    // and advance the *target* sequence number, since the offending message was
    // received (and consumed) even though it was rejected. Advances ONLY if it was
    // the expected seq (as QFJ): a too-low message is already behind the target, and
    // a too-high one must not skip the gap before it. The target-seq bump
    // lives here — inbound bookkeeping, like the handlers' advance_target — rather
    // than in send_reject, which stays a pure outbound builder like its siblings.
    // It comes AFTER the Reject is sent (answered → consumed), as everywhere in D2b.
    pub(crate) fn reject_received(
        &mut self,
        seq_num: u32,
        reason: SessionRejectError,
    ) -> Result<(), SendError> {
        self.send_reject(seq_num, reason)?;
        // An INBOUND store failure, carried as SendError::Store: the caller
        // (reject_or_disconnect) reacts to both the same way — disconnect, no Logout.
        if seq_num == self.msg_store.next_target() {
            self.msg_store.incr_next_target()?;
        }
        Ok(())
    }

    // reject_received + the failure policy, for callers that only need a read-loop
    // signal: Reject sent → Continue (the connection stays up); the Reject could not
    // be persisted/sent → disconnect and Break. Used by handle_inbound_error and by the
    // transport's parse-failure path, so the transport never decides what a failed
    // Reject means.
    pub(crate) fn reject_or_disconnect(
        &mut self,
        seq_num: u32,
        reason: SessionRejectError,
    ) -> ControlFlow<()> {
        match self.reject_received(seq_num, reason) {
            Ok(_) => ControlFlow::Continue(()),
            Err(e) => {
                self.disconnect_on_send_failure(&e);
                ControlFlow::Break(())
            }
        }
    }
}
