// handle_heartbeat and handle_test_request.

use super::*;

// --- handle_heartbeat tests ---

#[test]
fn test_handle_heartbeat_increments_target_seq_num() {
    let (mut session, _) = make_logged_on_session();
    assert_eq!(session.msg_store.next_target(), 1);

    let mut msg = make_msg("0", "TARGET", "SENDER", 1);
    session.handle_heartbeat(&mut msg).unwrap();
    assert_eq!(session.msg_store.next_target(), 2);
}

#[test]
fn test_handle_heartbeat_calls_from_admin() {
    let (mut session, _, app) = make_logged_on_session_spy();

    let mut msg = make_msg("0", "TARGET", "SENDER", 1);
    session.handle_heartbeat(&mut msg).unwrap();

    let calls = app.calls();
    assert_eq!(calls, vec!["from_admin"]);
}

#[test]
fn test_handle_heartbeat_does_not_send_response() {
    let (mut session, mock_state) = make_logged_on_session();

    let mut msg = make_msg("0", "TARGET", "SENDER", 1);
    session.handle_heartbeat(&mut msg).unwrap();

    assert!(mock_state.sent().is_empty());
}

// --- handle_test_request tests ---

#[test]
fn test_handle_test_request_sends_heartbeat_with_echoed_test_req_id() {
    let (mut session, mock_state) = make_logged_on_session();

    let mut msg = make_msg("1", "TARGET", "SENDER", 1);
    msg.set_body_field(112, "TEST123");
    session.handle_test_request(&mut msg).unwrap();

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "0"));
    assert!(sent_message_contains(&sent[0], 112, "TEST123"));
}

#[test]
fn test_handle_test_request_without_test_req_id() {
    let (mut session, mock_state) = make_logged_on_session();

    let mut msg = make_msg("1", "TARGET", "SENDER", 1);
    session.handle_test_request(&mut msg).unwrap();

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "0"));
    assert!(!sent[0].contains("112="));
}

#[test]
fn test_handle_test_request_increments_target_seq_num() {
    let (mut session, _) = make_logged_on_session();

    let mut msg = make_msg("1", "TARGET", "SENDER", 1);
    session.handle_test_request(&mut msg).unwrap();
    assert_eq!(session.msg_store.next_target(), 2);
}
