// Outbound: the admin builders, send_reject / reject_received, the app send
// path, and persist-then-send (9.3).

use super::*;

// --- send_reject / reject_received ---

#[test]
fn test_send_reject_sends_correct_message() {
    let (mut session, mock_state) = make_session();
    // A field-level reason carries a tag → RefTagID(371) should appear;
    // ValueOutOfRange's tag-373 code is 5.
    session.send_reject(7, SessionRejectError::ValueOutOfRange { tag: 55 }).unwrap();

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
fn test_send_reject_for_reason_with_text_sets_58_no_371() {
    let (mut session, mock_state) = make_session();
    // `Other` carries a message (→ Text 58) and no tag (→ no RefTagID 371).
    session
        .send_reject(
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
fn test_send_reject_increments_only_sender_seq() {
    // send_reject is a pure outbound builder: transmit bumps the sender
    // seq, but it must NOT touch the target seq (that's reject_received's job).
    let (mut session, _) = make_session();
    assert_eq!(session.msg_store.next_sender(), 1);
    assert_eq!(session.msg_store.next_target(), 1);

    session.send_reject(1, SessionRejectError::InvalidMessageType).unwrap();

    assert_eq!(session.msg_store.next_sender(), 2);
    assert_eq!(session.msg_store.next_target(), 1); // unchanged
}

#[test]
fn test_reject_received_sends_reject_and_advances_target_seq() {
    // reject_received = send_reject + advance the target seq (the message
    // was received and consumed even though rejected).
    let (mut session, mock_state) = make_session();
    assert_eq!(session.msg_store.next_target(), 1);

    session.reject_received(1, SessionRejectError::UndefinedTag { tag: 9999 }).unwrap();

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "3"));
    assert!(sent_message_contains(&sent[0], 373, "3")); // UndefinedTag → 3
    assert!(sent_message_contains(&sent[0], 371, "9999")); // RefTagID
    assert_eq!(session.msg_store.next_target(), 2); // advanced
}

#[test]
fn test_send_logout_with_reason() {
    let (mut session, mock_state) = make_session();
    session.send_logout(Some("Session ended")).unwrap();

    let sent = mock_state.sent();
    let wire = &sent[0];
    assert!(sent_message_contains(wire, 35, "5"));
    assert!(sent_message_contains(wire, 58, "Session ended"));
}

#[test]
fn test_send_logout_without_reason() {
    let (mut session, mock_state) = make_session();
    session.send_logout(None).unwrap();

    let sent = mock_state.sent();
    let wire = &sent[0];
    assert!(sent_message_contains(wire, 35, "5"));
    assert!(!sent_message_contains(wire, 58, ""));
}

#[test]
fn test_send_heartbeat_without_test_req_id() {
    let (mut session, mock_state) = make_session();
    session.send_heartbeat(None).unwrap();

    let sent = mock_state.sent();
    let wire = &sent[0];
    assert!(sent_message_contains(wire, 35, "0"));
    assert!(!wire.contains("112="));
}

#[test]
fn test_send_heartbeat_with_test_req_id() {
    let (mut session, mock_state) = make_session();
    session.send_heartbeat(Some("TEST123")).unwrap();

    let sent = mock_state.sent();
    let wire = &sent[0];
    assert!(sent_message_contains(wire, 35, "0"));
    assert!(sent_message_contains(wire, 112, "TEST123"));
}

#[test]
fn test_send_test_request() {
    let (mut session, mock_state) = make_session();
    session.send_test_request("REQ456").unwrap();

    let sent = mock_state.sent();
    let wire = &sent[0];
    assert!(sent_message_contains(wire, 35, "1"));
    assert!(sent_message_contains(wire, 112, "REQ456"));
}

#[test]
fn test_multiple_sends_increment_seq_nums() {
    let (mut session, mock_state) = make_session();
    assert_eq!(session.msg_store.next_sender(), 1);

    session.send_logon().unwrap();
    session.send_heartbeat(None).unwrap();
    session.send_test_request("T1").unwrap();
    session.send_logout(None).unwrap();

    assert_eq!(session.msg_store.next_sender(), 5);

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 4);
    assert!(sent_message_contains(&sent[0], 34, "1"));
    assert!(sent_message_contains(&sent[1], 34, "2"));
    assert!(sent_message_contains(&sent[2], 34, "3"));
    assert!(sent_message_contains(&sent[3], 34, "4"));
}

// --- outbound app-message path (the point of app-in-session) ---
//
// ScriptedApp (tests/mod.rs) drives these: request/response, a polled feed,
// DonotSend, and an external-thread push through SessionMap.

// Request/response: inbound app message → app RETURNS a response → the engine
// sends it. No back-reference into the session, no channels.
#[test]
fn test_request_response_send_via_return_value() {
    let app = Box::new(ScriptedApp::new(VecDeque::new(), true, false));
    let (mut session, mock_state) = make_logged_on_session_with_app(app);

    let req = make_msg("V", "TARGET", "SENDER", 1); // MarketDataRequest
    assert_eq!(session.receive_message(req), ControlFlow::Continue(()));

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
    assert_eq!(session.receive_message(req), ControlFlow::Continue(()));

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
// transmit stores every outbound message (stamp seq → finalize → store → send) and
// a store failure is session-fatal without a Logout. Axes covered:
//   A. what gets stored: admin, Reject and app messages, byte-identical to the
//      wire, under the seq on the wire (cardinality: many, in order).
//   B. not sent → not stored, seq not consumed: app veto (DonotSend), NotLoggedOn,
//      no responder.
//   C. store fails: in transmit itself (set fails / set ok but incr fails), then
//      from every caller that owns the failure policy — tick (logged on and
//      initiator pre-logon), an inbound admin reply, an app response, a Reject from
//      handle_inbound_error, a Reject from the transport's parse-failure path, a
//      Logon's ResetSeqNumFlag reset, and resets after a disconnect (log only).
//   D. pre-logon silent errors consume no seq (the 9.3 reason they must stay silent).

// A: every kind of outbound message — admin (Logon, Heartbeat, TestRequest), a
// session Reject, and an app message — is stored under the seq it carries on the
// wire, and the stored string is byte-identical to what the responder received.
// This is what 9.6 will resend from, so "close enough" isn't enough.
#[test]
fn test_every_outbound_message_is_stored_byte_identical_under_its_seq() {
    let (mut session, mock_state) = make_logged_on_session();

    session.send_logon().unwrap();
    session.send_heartbeat(None).unwrap();
    session.send_test_request("probe").unwrap();
    session.send_reject(7, SessionRejectError::RequiredTagMissing { tag: 49 }).unwrap();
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

// B: an app veto (DonotSend) happens before transmit — nothing stored, seq kept.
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

// B: transmit's own guard. With no responder (e.g. after disconnect) an admin send
// returns NotLoggedOn — it used to panic on responder.unwrap() — and the guard runs
// BEFORE the store write, so no record and no consumed seq.
#[test]
fn test_send_without_responder_errors_and_stores_nothing() {
    let (mut session, mock_state) = make_logged_on_session();
    session.responder = None;

    let result = session.send_heartbeat(None);

    assert!(matches!(result, Err(SendError::NotLoggedOn)));
    assert!(mock_state.sent().is_empty());
    assert!(stored(&session).is_empty(), "guard precedes the store write");
    assert_eq!(session.msg_store.next_sender(), 1);
}

// C: the store write fails → persist-then-send means nothing reaches the wire and
// the seq isn't consumed. transmit only reports (SendError::Store); tearing down is
// the caller's job, so the connection is still up here.
#[test]
fn test_transmit_store_failure_sends_nothing_and_reports() {
    let (mut session, mock_state) = make_logged_on_session();
    session.msg_store = FailingStore::failing_set();

    let result = session.send_heartbeat(None);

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
fn test_transmit_seq_exhausted_after_set_sends_nothing() {
    let (mut session, mock_state) = make_logged_on_session();
    session.msg_store.set_next_sender(u32::MAX).unwrap();

    let result = session.send_heartbeat(None);

    assert!(matches!(result, Err(SendError::Store(StoreError::SeqNumExhausted))));
    assert!(mock_state.sent().is_empty(), "incr failed → not sent");
    assert_eq!(session.msg_store.next_sender(), u32::MAX, "no wrap, number unchanged");
    assert_eq!(session.msg_store.get(u32::MAX, u32::MAX).unwrap().len(), 1);
}

// C via tick, logged on: the heartbeat can't be persisted → disconnect, and no
// Logout attempt (it would hit the same store).
#[test]
fn test_tick_heartbeat_store_failure_disconnects_without_logout() {
    let (mut session, mock_state) = make_logged_on_session();
    session.msg_store = FailingStore::failing_set();
    session.state.last_sent_time = Instant::now() - Duration::from_secs(31);
    session.state.last_received_time = Instant::now();

    session.tick();

    assert!(mock_state.sent().is_empty());
    assert!(mock_state.is_disconnected());
}

// C via tick, initiator pre-logon (different state class): the Logon can't be
// persisted → disconnect, and logon_sent is never set for a Logon that didn't go out.
#[test]
fn test_tick_initiator_logon_store_failure_disconnects() {
    let (mut session, mock_state) = make_initiator_session();
    session.is_active = true;
    session.msg_store = FailingStore::failing_set();

    session.tick();

    assert!(mock_state.sent().is_empty());
    assert!(mock_state.is_disconnected());
    assert!(!session.state.logon_sent);
}

// C via an inbound admin handler: the Heartbeat answering a TestRequest can't be
// persisted → SendErr → handle_inbound_error → Break + disconnect, no Logout.
#[test]
fn test_test_request_reply_store_failure_disconnects_without_logout() {
    let (mut session, mock_state) = make_logged_on_session();
    session.msg_store = FailingStore::failing_set();
    let mut msg = make_msg("1", "TARGET", "SENDER", 1);
    msg.set_body_field(112, "TEST123");

    let flow = session.receive_message(msg);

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

    let flow = session.receive_message(make_msg("V", "TARGET", "SENDER", 1));

    assert_eq!(flow, ControlFlow::Break(()));
    assert!(mock_state.sent().is_empty());
    assert!(mock_state.is_disconnected());
}

// C via handle_inbound_error's Reject arm: a missing header field is normally
// recoverable (Reject + Continue), but a Reject that can't be persisted turns it
// fatal — Break + disconnect, no Logout. The target seq isn't advanced either:
// send_reject fails before reject_received's incr_next_target.
#[test]
fn test_reject_store_failure_turns_recoverable_error_fatal() {
    let (mut session, mock_state) = make_logged_on_session();
    session.msg_store = FailingStore::failing_set();

    let flow = session.receive_message(make_msg_missing("D", 49));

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

    let flow = crate::transport::sync::connection::process_inbound_msg(&mut session, &soh(wire));

    assert_eq!(flow, ControlFlow::Break(()));
    assert!(mock_state.sent().is_empty());
    assert!(mock_state.is_disconnected());
}

// C, classification: InboundMsgError::Store is fatal without a Logout, same as
// SendErr (see test_handle_inbound_error_send_err_is_fatal_without_logout).
#[test]
fn test_handle_inbound_error_store_is_fatal_without_logout() {
    let (mut session, mock_state) = make_logged_on_session();

    let flow = session.handle_inbound_error(1, InboundMsgError::Store(FailingStore::disk_full()));

    assert_eq!(flow, ControlFlow::Break(()));
    assert!(mock_state.is_disconnected());
    assert!(mock_state.sent().is_empty());
}

// C via handle_logon: a Logon with ResetSeqNumFlag=Y whose store reset fails. It is
// still pre-logon, so the gate applies — silent disconnect, no Logon reply — and the
// session never logs on. (reset_session used to panic here.)
#[test]
fn test_logon_reset_store_failure_disconnects_silently() {
    let (mut session, mock_state) = make_session();
    session.is_active = true;
    session.msg_store = FailingStore::failing_reset();
    let mut logon = make_msg("A", "TARGET", "SENDER", 1);
    logon.set_body_field(141, true);

    let flow = session.receive_message(logon);

    assert_eq!(flow, ControlFlow::Break(()));
    assert!(mock_state.sent().is_empty());
    assert!(mock_state.is_disconnected());
    assert!(!session.state.logon_received);
}

// C after a disconnect: reset_on_logout's reset runs after handle_logout has
// disconnected. Its failure is only logged — propagating would send
// handle_inbound_error into a Logout with no responder. The Logout reply still went
// out, exactly once, and nothing panics.
#[test]
fn test_reset_on_logout_store_failure_is_logged_not_propagated() {
    let (mut session, mock_state) = make_logged_on_session();
    session.reset_on_logout = true;
    session.msg_store = FailingStore::failing_reset();

    let flow = session.receive_message(make_msg("5", "TARGET", "SENDER", 1));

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

    let flow = session.receive_message(make_msg("A", "WRONG", "SENDER", 1));

    assert_eq!(flow, ControlFlow::Break(()));
    assert!(mock_state.sent().is_empty());
    assert!(stored(&session).is_empty());
    assert_eq!(session.msg_store.next_sender(), 1);
}
