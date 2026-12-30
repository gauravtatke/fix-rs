// Inbound seq bookkeeping: advance after processing (9.4) and PossDupFlag (9.5).

use super::*;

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

    let flow = session.receive_message(make_msg("A", "TARGET", "SENDER", 1));

    assert_eq!(flow, ControlFlow::Break(()));
    assert_eq!(session.msg_store.next_target(), 1);
}

// A: the Heartbeat answering a TestRequest can't be persisted → not consumed.
#[test]
fn test_test_request_reply_failure_leaves_it_unconsumed() {
    let (mut session, _) = make_logged_on_session();
    session.msg_store = FailingStore::failing_set();

    let flow = session.receive_message(make_msg("1", "TARGET", "SENDER", 1));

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

    let flow = session.receive_message(make_msg("V", "TARGET", "SENDER", 1));

    assert_eq!(flow, ControlFlow::Break(()));
    assert_eq!(session.msg_store.next_target(), 1);
}

// A, contrast: the app refusing a message with a BusinessMessageReject is a
// COMPLETED answer — the message is consumed and the session carries on.
#[test]
fn test_business_reject_consumes_the_message() {
    let (mut session, mock_state) = make_logged_on_session_with_app(Box::new(FailingApp));

    let flow = session.receive_message(make_msg("D", "TARGET", "SENDER", 1));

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

    let flow = session.receive_message(msg);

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

    let flow = session.receive_message(make_msg("D", "TARGET", "SENDER", 5));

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

    let flow = session.receive_message(make_msg("A", "TARGET", "SENDER", 5));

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

    let flow = session.receive_message(make_msg("5", "TARGET", "SENDER", 3));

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

    let flow = session.receive_message(make_msg("5", "TARGET", "SENDER", 9));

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

    let flow = session.receive_message(make_msg("5", "TARGET", "SENDER", 1));

    assert_eq!(flow, ControlFlow::Continue(()));

    assert_eq!(session.msg_store.next_target(), 1);
}

// E, regression: same ordering for a rejected Logon. Advanced after disconnect, the
// fresh store (target 1) would match seq 1 and be bumped to 2.
#[test]
fn test_rejected_logon_advance_precedes_reset_on_disconnect() {
    let (mut session, _) = make_pre_logon_session_with_app(Box::new(RejectingApp));
    session.reset_on_disconnect = true;

    let flow = session.receive_message(make_msg("A", "TARGET", "SENDER", 1));

    assert_eq!(flow, ControlFlow::Break(()));
    assert_eq!(session.msg_store.next_target(), 1);
}

// E: the consume is guarded by "was it the expected seq" (QFJ). A rejected too-high
// Logon must not move the expected seq.
#[test]
fn test_rejected_too_high_logon_is_not_consumed() {
    let (mut session, mock_state) = make_pre_logon_session_with_app(Box::new(RejectingApp));

    let flow = session.receive_message(make_msg("A", "TARGET", "SENDER", 5));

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

    let flow = session.receive_message(make_msg("A", "TARGET", "SENDER", 1));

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
    msg.set_header_field(43, true);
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

    let flow = session.receive_message(poss_dup_msg("D", 3, Some(ORIG_EARLIER)));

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

    let flow = session.receive_message(poss_dup_msg("1", 3, Some(ORIG_EARLIER)));

    assert_eq!(flow, ControlFlow::Continue(()));
    assert!(mock_state.sent().is_empty());
    assert!(!spy.calls().contains(&"from_admin".to_string()));
    assert_eq!(session.msg_store.next_target(), 5);
}

// A: same for a Heartbeat — not even the admin callback.
#[test]
fn test_poss_dup_too_low_heartbeat_is_discarded() {
    let (mut session, mock_state, spy) = session_expecting_5();

    let flow = session.receive_message(poss_dup_msg("0", 3, Some(ORIG_EARLIER)));

    assert_eq!(flow, ControlFlow::Continue(()));
    assert!(mock_state.sent().is_empty());
    assert!(!spy.calls().contains(&"from_admin".to_string()));
    assert_eq!(session.msg_store.next_target(), 5);
}

// A + D8d: no OrigSendingTime is lenient — still just a duplicate, discarded.
#[test]
fn test_poss_dup_too_low_without_orig_sending_time_is_discarded() {
    let (mut session, mock_state, spy) = session_expecting_5();

    let flow = session.receive_message(poss_dup_msg("D", 3, None));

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
    msg.set_header_field(43, false);

    let flow = session.receive_message(msg);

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

    let flow = session.receive_message(poss_dup_msg("D", 5, Some(ORIG_EARLIER)));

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

    let flow = session.receive_message(poss_dup_msg("D", 5, Some(SENDING_TIME)));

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

    let flow = session.receive_message(poss_dup_msg("D", 5, None));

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

    let flow = session.receive_message(poss_dup_msg("D", 9, Some(ORIG_EARLIER)));

    assert_eq!(flow, ControlFlow::Continue(()));
    assert!(spy.calls().contains(&"from_app".to_string()));
    assert_eq!(session.msg_store.next_target(), 5);
}

// C: 122 later than 52 at the expected seq → Reject 373=10 (371=122), consumed,
// then Logout + disconnect. The app never sees it.
#[test]
fn test_poss_dup_orig_sending_time_later_rejects_then_logs_out() {
    let (mut session, mock_state, spy) = session_expecting_5();

    let flow = session.receive_message(poss_dup_msg("D", 5, Some(ORIG_LATER)));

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

    let flow = session.receive_message(poss_dup_msg("D", 3, Some(ORIG_LATER)));

    assert_eq!(flow, ControlFlow::Break(()));
    assert_sending_time_reject_then_logout(&mock_state.sent(), "3");
    assert_eq!(session.msg_store.next_target(), 5, "too low → no advance");
}

// C: too high with a bad 122 — same reaction, and no advance past the gap.
#[test]
fn test_poss_dup_too_high_with_bad_orig_sending_time_does_not_advance() {
    let (mut session, mock_state, _) = session_expecting_5();

    let flow = session.receive_message(poss_dup_msg("D", 9, Some(ORIG_LATER)));

    assert_eq!(flow, ControlFlow::Break(()));
    assert_sending_time_reject_then_logout(&mock_state.sent(), "9");
    assert_eq!(session.msg_store.next_target(), 5, "too high → no advance");
}

// C on an admin handler: a TestRequest with a bad 122 is not answered with a
// Heartbeat — only the Reject and the Logout go out.
#[test]
fn test_poss_dup_test_request_with_bad_orig_sending_time_gets_no_heartbeat() {
    let (mut session, mock_state, spy) = session_expecting_5();

    let flow = session.receive_message(poss_dup_msg("1", 5, Some(ORIG_LATER)));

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

    let flow = session.receive_message(poss_dup_msg("D", 5, Some(ORIG_LATER)));

    assert_eq!(flow, ControlFlow::Break(()));
    assert!(mock_state.sent().is_empty());
    assert!(mock_state.is_disconnected());
}

// D: a present but malformed 122 is not "omitted" — Reject 373=6 on 371=122, keep
// the connection, consume it (expected seq), app doesn't see it.
#[test]
fn test_poss_dup_malformed_orig_sending_time_is_rejected() {
    let (mut session, mock_state, spy) = session_expecting_5();

    let flow = session.receive_message(poss_dup_msg("D", 5, Some("not-a-time")));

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
// Reject does NOT advance the target (reject_received advances only on expected).
#[test]
fn test_poss_dup_too_low_malformed_orig_sending_time_rejects_without_advance() {
    let (mut session, mock_state, _) = session_expecting_5();

    let flow = session.receive_message(poss_dup_msg("D", 3, Some("not-a-time")));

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

    let flow = session.receive_message(msg);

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
    msg.set_header_field(43, true);
    msg.set_header_field(122, ORIG_EARLIER);

    let flow = session.receive_message(msg);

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

        let flow = session.receive_message(msg);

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

    let flow = session.receive_message(poss_dup_msg("A", 3, Some(ORIG_EARLIER)));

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

    let flow = session.receive_message(poss_dup_msg("5", 3, Some(ORIG_LATER)));

    assert_eq!(flow, ControlFlow::Continue(()));
    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "5"), "our Logout, no Reject");
    assert!(mock_state.is_disconnected());
    assert_eq!(session.msg_store.next_target(), 5, "too low → not consumed");
}

// reject_received consumes the rejected message only if it was the expected seq
// (as QFJ) — a too-low one is already behind the target, a too-high one must not
// skip the gap. (The expected case is test_reject_received_sends_reject_and_advances…)
#[test]
fn test_reject_received_advances_only_at_expected_seq() {
    for seq in [3, 9] {
        let (mut session, mock_state, _) = session_expecting_5();

        session.reject_received(seq, SessionRejectError::UndefinedTag { tag: 9999 }).unwrap();

        assert_eq!(mock_state.sent().len(), 1, "seq {}: the Reject still goes out", seq);
        assert_eq!(session.msg_store.next_target(), 5, "seq {}: no advance", seq);
    }
}
