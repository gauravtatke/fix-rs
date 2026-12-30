// handle_logon: HeartBtInt adoption, reset-on-logon timing (8.7), send_logon.

use super::*;

#[test]
fn test_handle_logon_sets_logon_received() {
    let (mut session, _) = make_session();
    session.is_active = true;
    let mut msg = make_msg("A", "TARGET", "SENDER", 1);
    session.handle_logon(&mut msg).unwrap();
    assert!(session.state.logon_received);
}

#[test]
fn test_handle_logon_acceptor_sends_logon_response() {
    let (mut session, mock_state) = make_session();
    session.is_active = true;
    let mut msg = make_msg("A", "TARGET", "SENDER", 1);
    session.handle_logon(&mut msg).unwrap();

    assert!(session.state.logon_sent);
    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "A"));
}

#[test]
fn test_handle_logon_initiator_does_not_send_logon_response() {
    let (mut session, mock_state) = make_initiator_session();
    session.is_active = true;

    let mut msg = make_msg("A", "TARGET", "SENDER", 1);
    session.handle_logon(&mut msg).unwrap();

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

    let flow = session.receive_message(logon_with_heart_bt_int("60"));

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
    assert_eq!(session.receive_message(logon_with_heart_bt_int("60")), ControlFlow::Continue(()));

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

    assert_eq!(session.receive_message(logon_with_heart_bt_int("0")), ControlFlow::Continue(()));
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

        let flow = session.receive_message(logon_with_heart_bt_int(hb));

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

    session.handle_logon(&mut logon_with_heart_bt_int("60")).unwrap();

    assert_eq!(session.state.heartbeat_interval, 5);
}

#[test]
fn test_handle_logon_calls_from_admin_and_on_logon() {
    let (mut session, _, app) = make_session_spy();
    session.is_active = true;

    let mut msg = make_msg("A", "TARGET", "SENDER", 1);
    session.handle_logon(&mut msg).unwrap();

    let calls = app.calls();
    assert!(calls.contains(&"from_admin".to_string()));
    assert!(calls.contains(&"on_logon".to_string()));
}

#[test]
fn test_handle_logon_rejects_inactive_session() {
    let (mut session, _) = make_session();
    session.is_active = false;
    let mut msg = make_msg("A", "TARGET", "SENDER", 1);
    assert!(session.handle_logon(&mut msg).is_err());
    assert!(!session.state.logon_received);
}

#[test]
fn test_handle_logon_resets_seq_nums_on_reset_flag() {
    let (mut session, _) = make_session();
    session.is_active = true;
    session.msg_store.set_next_target(10).unwrap();
    session.msg_store.set_next_sender(15).unwrap();

    let mut msg = make_msg("A", "TARGET", "SENDER", 1);
    msg.set_body_field(141, true);
    session.handle_logon(&mut msg).unwrap();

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
    session.tick();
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
    response.set_body_field(141, true);
    session.handle_logon(&mut response).unwrap();

    assert!(session.state.logon_received);
    assert_eq!(session.msg_store.next_sender(), 2, "sender seq must not rewind");
    assert_eq!(session.msg_store.next_target(), 2);
}

// send_logon stamps 141=Y only during a reset handshake — absent otherwise.
#[test]
fn test_send_logon_omits_reset_flag_without_handshake() {
    let (mut session, mock_state) = make_session(); // acceptor, no reset
    session.send_logon().unwrap();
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
    session.handle_logon(&mut msg).unwrap();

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
    msg.set_body_field(141, true);
    session.handle_logon(&mut msg).unwrap();

    assert!(session.state.logon_received);
    let sent = mock_state.sent();
    assert!(sent_message_contains(&sent[0], 141, "Y"), "acceptor should echo 141=Y");
}

#[test]
fn test_send_logon_sends_correct_message() {
    let (mut session, mock_state) = make_session();
    session.send_logon().unwrap();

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
fn test_send_logon_calls_to_admin() {
    let (mut session, _, app) = make_session_spy();
    session.send_logon().unwrap();

    let calls = app.calls();
    assert_eq!(calls, vec!["to_admin"]);
}

#[test]
fn test_send_logon_increments_seq_num() {
    let (mut session, _) = make_session();
    assert_eq!(session.msg_store.next_sender(), 1);
    session.send_logon().unwrap();
    assert_eq!(session.msg_store.next_sender(), 2);
}
