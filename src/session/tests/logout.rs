// handle_logout.

use super::*;

// --- handle_logout tests ---

#[test]
fn test_handle_logout_resets_flags_after_disconnect() {
    let (mut session, _) = make_logged_on_session();

    let mut msg = make_msg("5", "TARGET", "SENDER", 1);
    session.handle_logout(&mut msg).unwrap();
    // disconnect() resets all logon/logout flags — session is back to pre-logon state
    assert!(!session.state.logout_received);
    assert!(!session.state.logon_received);
    assert!(!session.state.logout_sent);
    assert!(!session.state.logon_sent);
}

#[test]
fn test_handle_logout_sends_response_when_not_initiated() {
    let (mut session, mock_state) = make_logged_on_session();

    let mut msg = make_msg("5", "TARGET", "SENDER", 1);
    session.handle_logout(&mut msg).unwrap();

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "5"));
}

#[test]
fn test_handle_logout_no_response_when_we_initiated() {
    let (mut session, mock_state) = make_logged_on_session();
    session.state.logout_sent = true;

    let mut msg = make_msg("5", "TARGET", "SENDER", 1);
    session.handle_logout(&mut msg).unwrap();

    assert!(mock_state.sent().is_empty());
}

#[test]
fn test_handle_logout_disconnects() {
    let (mut session, mock_state) = make_logged_on_session();

    let mut msg = make_msg("5", "TARGET", "SENDER", 1);
    session.handle_logout(&mut msg).unwrap();

    assert!(mock_state.is_disconnected());
}

#[test]
fn test_handle_logout_calls_on_logout() {
    let (mut session, _, app) = make_logged_on_session_spy();

    let mut msg = make_msg("5", "TARGET", "SENDER", 1);
    session.handle_logout(&mut msg).unwrap();

    let calls = app.calls();
    assert!(calls.contains(&"on_logout".to_string()));
}
