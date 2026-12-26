// Gap recovery: answering the counterparty's ResendRequest (9.6). Later: our own
// ResendRequest + the inbound queue (9.7) and SequenceReset (9.8).

use super::{SeqCheck, Session, is_admin_msg_type, is_app_msg_type, is_poss_dup};
use crate::core::dictionary::DataDictionary;
use crate::core::message::Message;
use crate::errors::{InboundMsgError, SendError, SessionRejectError};
use log::{error, info, warn};

// The range to resend for a ResendRequest, clamped leniently as QFJ (D7e), or None
// when there is nothing to resend. `next_sender` = our next sender seq N, so the
// highest seq we have sent is N − 1. BeginSeqNo 0 → from 1 (nothing is stored at
// 0); EndSeqNo 0 ("infinity") or beyond N − 1 → N − 1. None when the request asks
// only for seqs we haven't sent (begin ≥ N) or is backwards (begin > end).
pub(super) fn resend_range(
    begin_seq_no: u32,
    end_seq_no: u32,
    next_sender: u32,
) -> Option<(u32, u32)> {
    let begin = begin_seq_no.max(1);
    let last_sent = next_sender - 1;
    let end = if end_seq_no == 0 || end_seq_no > last_sent {
        last_sent
    } else {
        end_seq_no
    };
    if begin > last_sent || begin > end {
        return None;
    }
    Some((begin, end))
}

// Turns one stored outbound message into the message to resend (D7a/b), or
// Ok(None) for an admin message other than Reject — those are never resent, a
// GapFill covers them (spec Vol 2). Err = it no longer parses (D7d). The resend
// differs from the stored one only in its header — 43=Y, 122 = the original 52,
// 52 = now; 34 and the body go out as stored. The app veto (D7c) is the caller's:
// it needs the app.
pub(super) fn prepare_resend(
    wire: &str,
    dd: &DataDictionary,
) -> Result<Option<Message>, SessionRejectError> {
    let mut resend = Message::from_str(wire, dd)?;
    let msg_type = resend.get_msg_type().expect("from_str rejects a message without 35");
    if is_admin_msg_type(&msg_type) && msg_type != "3" {
        return Ok(None);
    }
    let orig_sending_time = resend
        .get_header_field::<String>(52)
        .expect("from_str rejects a message without SendingTime(52), a required header field");
    resend.set_header_field(43, "Y");
    resend.set_header_field(122, &orig_sending_time);
    resend.set_sending_time();
    Ok(Some(resend))
}

impl Session {
    // Handles inbound ResendRequest (MsgType=2): we are the resender (D7). Same
    // check → act → advance shape as the other handlers. The act walks our stored
    // range: app messages and Rejects are resent (D7a/b), everything else — other
    // admin, a seq missing from the store, a stored message that won't re-parse
    // (D7d), an app veto (D7c) — is skipped, and each run of skipped seqs becomes ONE
    // GapFill sent just before the next resent message (plus a trailing one if the
    // range ends in a run). A too-high ResendRequest is answered too (D10c: waiting
    // for our own gap first could deadlock both sides, QFJ-673); advance_target then
    // leaves it unconsumed (TODO(9.7): queue it).
    // QFJ: Session.nextResendRequest
    pub(super) fn handle_resend_request(
        &mut self,
        resend_req: &Message,
    ) -> Result<(), InboundMsgError> {
        self.verify_msg(resend_req)?;
        let seq_check = self.verify_seq_and_poss_dup(resend_req)?;
        // Discard AFTER check_orig_sending_time: a too-low dup with a bad 122 still gets Reject + Logout (D8c).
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

        // Present-but-out-of-u32 values (e.g. -1) pass the parser's i64 SEQNUM check,
        // hence the 373=6 mapping.
        let begin_seq_no = resend_req
            .get_body_field::<u32>(7)
            .map_err(|_| SessionRejectError::IncorrectDataFormatForValue { tag: 7 })?;
        let end_seq_no = resend_req
            .get_body_field::<u32>(16)
            .map_err(|_| SessionRejectError::IncorrectDataFormatForValue { tag: 16 })?;
        let next_sender = self.msg_store.next_sender();
        let Some((begin, end)) = resend_range(begin_seq_no, end_seq_no, next_sender) else {
            // Asks only for unsent seqs, or a backwards range: nothing to resend, no
            // Reject (D7e). Still answered, so still consumed.
            warn!(
                "{} ResendRequest for {}..{} (next sender {}): nothing to resend",
                self.id, begin_seq_no, end_seq_no, next_sender
            );
            self.advance_target(seq_check)?;
            return Ok(());
        };

        // TODO(9.10): persist_messages = false → answer the whole range with one
        // GapFill(begin → end + 1) instead of walking the store (D11a).
        // gap_start = the first seq not yet sent or covered by a GapFill. A resendable
        // message beyond it means the seqs in between were skipped → GapFill them.
        let mut gap_start = begin;
        for (seq, wire) in self.msg_store.get(begin, end)? {
            let mut resend = match prepare_resend(&wire, &self.data_dict) {
                Ok(Some(msg)) => msg,
                // Admin other than Reject: not resent, the GapFill covers it.
                Ok(None) => continue,
                Err(e) => {
                    // Our own outbound is never validated (3.9e), so the first parse
                    // of it is here. D7d: log, and let the GapFill cover it.
                    error!("{} stored seq {} failed to re-parse, gap-filling: {e}", self.id, seq);
                    continue;
                }
            };
            let msg_type = resend.get_msg_type().expect("from_str rejects a message without 35");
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
            if seq > gap_start && !self.send_gap_fill(gap_start, seq)? {
                return Ok(());
            }
            if !self.transmit_unstored(&mut resend)? {
                return Ok(());
            }
            gap_start = seq + 1;
        }
        if gap_start <= end && !self.send_gap_fill(gap_start, end + 1)? {
            return Ok(());
        }
        self.advance_target(seq_check)?;
        Ok(())
    }

    // Builds and sends a SequenceReset-GapFill (35=4, 123=Y) covering [start_seq,
    // new_seq) in a resend (D7b): 34 = the first skipped seq (what the counterparty
    // expects next), 36 NewSeqNo = the seq after the run. 43=Y because it answers a
    // ResendRequest (spec Vol 2 "Resend Request": GapFill with PossDupFlag=Y) — which
    // also lets the counterparty discard a duplicate GapFill quietly; 122 = 52 because
    // a new message has no original send time (spec: "set to same value as
    // SendingTime"). Not stored, no seq consumed → transmit_unstored. Returns whether it
    // was written.
    pub(super) fn send_gap_fill(
        &mut self,
        start_seq: u32,
        new_seq: u32,
    ) -> Result<bool, SendError> {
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
        self.transmit_unstored(&mut msg)
    }
}
