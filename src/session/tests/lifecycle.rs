// tick (pre-logon, session end, heartbeat escalation), disconnect, reset flags.

use super::*;

// --- tick helpers ---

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
    let session =
        Session::new(id, state, schedule, Some(Box::new(responder)), dd, app, None, mem_store());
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

// --- tick tests: no responder / inactive ---

#[test]
fn test_tick_no_responder_is_noop() {
    let (mut session, _) = make_session();
    session.responder = None;
    session.is_active = true;
    session.tick();
    // no panic, no messages sent
}

#[test]
fn test_tick_inactive_is_noop() {
    let (mut session, mock_state) = make_session();
    session.is_active = false;
    session.tick();
    assert!(mock_state.sent().is_empty());
}

// --- tick tests: pre-logon, initiator ---

#[test]
fn test_tick_initiator_sends_logon_in_session_time() {
    let (mut session, mock_state) = make_initiator_session();
    session.is_active = true;

    session.tick();

    assert!(session.state.logon_sent);
    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "A"));
}

#[test]
fn test_tick_initiator_does_not_resend_logon() {
    let (mut session, mock_state) = make_initiator_session();
    session.is_active = true;
    session.state.logon_sent = true;

    session.tick();

    assert!(mock_state.sent().is_empty());
}

#[test]
fn test_tick_initiator_disconnects_on_logon_timeout() {
    let (mut session, mock_state) = make_initiator_session();
    session.is_active = true;
    session.state.logon_sent = true;
    // Push last_sent_time far enough back to trigger logon timeout (>10s)
    session.state.last_sent_time = Instant::now() - Duration::from_secs(15);

    session.tick();

    assert!(mock_state.is_disconnected());
}

#[test]
fn test_tick_initiator_no_logon_outside_session_time() {
    let schedule = expired_schedule();
    let (mut session, mock_state) = make_session_with_schedule(true, schedule);
    session.is_active = true;

    session.tick();

    assert!(!session.state.logon_sent);
    assert!(mock_state.sent().is_empty());
}

// --- tick tests: pre-logon, acceptor ---

#[test]
fn test_tick_acceptor_pre_logon_is_noop() {
    let (mut session, mock_state) = make_session();
    session.is_active = true;

    session.tick();

    assert!(mock_state.sent().is_empty());
    assert!(!mock_state.is_disconnected());
}

// --- tick tests: logged on, outside session time ---

#[test]
fn test_tick_logged_on_outside_schedule_sends_logout() {
    let schedule = expired_schedule();
    let (mut session, mock_state) = make_session_with_schedule(false, schedule);
    session.is_active = true;
    session.state.logon_received = true;

    session.tick();

    assert!(session.state.logout_sent);
    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "5"));
}

#[test]
fn test_tick_logged_on_outside_schedule_does_not_resend_logout() {
    let schedule = expired_schedule();
    let (mut session, mock_state) = make_session_with_schedule(false, schedule);
    session.is_active = true;
    session.state.logon_received = true;
    session.state.logout_sent = true;

    session.tick();

    assert!(mock_state.sent().is_empty());
}

#[test]
fn test_tick_logout_timeout_disconnects() {
    let schedule = expired_schedule();
    let (mut session, mock_state) = make_session_with_schedule(false, schedule);
    session.is_active = true;
    session.state.logon_received = true;
    session.state.logout_sent = true;
    // Push last_sent_time back to trigger logout timeout (>2s)
    session.state.last_sent_time = Instant::now() - Duration::from_secs(5);

    session.tick();

    assert!(mock_state.is_disconnected());
}

// --- tick tests: logged on, in session time, heartbeat escalation ---

#[test]
fn test_tick_sends_heartbeat_when_needed() {
    let (mut session, mock_state) = make_logged_on_session();
    // Push last_sent_time back past heartbeat interval (30s)
    session.state.last_sent_time = Instant::now() - Duration::from_secs(31);
    // Keep last_received_time recent so test request doesn't trigger
    session.state.last_received_time = Instant::now();

    session.tick();

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "0"));
}

#[test]
fn test_tick_sends_test_request_over_heartbeat() {
    let (mut session, mock_state) = make_logged_on_session();
    // No receive for > 1.5x interval (>45s) triggers test request
    session.state.last_received_time = Instant::now() - Duration::from_secs(46);
    session.state.last_sent_time = Instant::now();

    session.tick();

    assert_eq!(session.state.test_request_counter, 1);
    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "1"));
}

#[test]
fn test_tick_disconnects_on_timeout() {
    let (mut session, mock_state) = make_logged_on_session();
    // No receive for > 2x interval (>60s) with counter > 1
    session.state.last_received_time = Instant::now() - Duration::from_secs(61);
    session.state.test_request_counter = 2;

    session.tick();

    assert!(mock_state.is_disconnected());
    assert!(mock_state.sent().is_empty());
}

#[test]
fn test_tick_no_action_when_all_timers_fresh() {
    let (mut session, mock_state) = make_logged_on_session();
    // Both timestamps are recent — nothing should fire
    session.state.last_sent_time = Instant::now();
    session.state.last_received_time = Instant::now();

    session.tick();

    assert!(mock_state.sent().is_empty());
    assert!(!mock_state.is_disconnected());
}

// --- tick tests: HeartBtInt 0 (no heartbeats) ---

// Interval 0 turns heartbeat management off. Everything is as stale as it gets —
// an hour since anything was sent or received, two TestRequests already out —
// which with any other interval would disconnect; with 0 nothing happens at all.
#[test]
fn test_tick_zero_interval_skips_heartbeat_management() {
    let (mut session, mock_state) = make_logged_on_session();
    session.state.heartbeat_interval = 0;
    session.state.last_sent_time = Instant::now() - Duration::from_secs(3600);
    session.state.last_received_time = Instant::now() - Duration::from_secs(3600);
    session.state.test_request_counter = 2;

    session.tick();

    assert!(mock_state.sent().is_empty(), "no Heartbeat / TestRequest");
    assert!(!mock_state.is_disconnected(), "no heartbeat timeout");
}

// Interval 0 only switches off heartbeats: the end-of-session Logout still goes out.
#[test]
fn test_tick_zero_interval_still_logs_out_at_session_end() {
    let (mut session, mock_state) = make_session_with_schedule(false, expired_schedule());
    session.is_active = true;
    session.state.logon_received = true;
    session.state.heartbeat_interval = 0;

    session.tick();

    assert!(session.state.logout_sent);
    assert!(sent_message_contains(&mock_state.sent()[0], 35, "5"));
}

// ...and an initiator still gives up on a Logon that was never answered.
#[test]
fn test_tick_zero_interval_still_times_out_logon() {
    let (mut session, mock_state) = make_initiator_session();
    session.is_active = true;
    session.state.heartbeat_interval = 0;
    session.state.logon_sent = true;
    session.state.last_sent_time = Instant::now() - Duration::from_secs(15);

    session.tick();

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
    session.handle_logon(&mut msg).unwrap();

    assert!(session.state.logon_received);
}

#[test]
fn test_no_reset_on_logon_rejects_low_seq_num() {
    let (mut session, _) = make_session();
    session.is_active = true;
    session.msg_store.set_next_target(10).unwrap();

    let mut msg = make_msg("A", "TARGET", "SENDER", 1);
    assert!(session.handle_logon(&mut msg).is_err());
    assert!(!session.state.logon_received);
}

#[test]
fn test_reset_on_logout_resets_seq_nums() {
    let (mut session, _) = make_logged_on_session();
    session.reset_on_logout = true;
    session.msg_store.set_next_sender(10).unwrap();
    session.msg_store.set_next_target(8).unwrap();

    let mut msg = make_msg("5", "TARGET", "SENDER", 8);
    session.handle_logout(&mut msg).unwrap();

    assert_eq!(session.msg_store.next_sender(), 1);
    assert_eq!(session.msg_store.next_target(), 1);
}

#[test]
fn test_no_reset_on_logout_preserves_seq_nums() {
    let (mut session, _) = make_logged_on_session();
    session.msg_store.set_next_sender(10).unwrap();
    session.msg_store.set_next_target(8).unwrap();

    let mut msg = make_msg("5", "TARGET", "SENDER", 8);
    session.handle_logout(&mut msg).unwrap();

    // disconnect clears flags but not seq nums; logout response uses seq 10. The
    // Logout itself was the expected seq (8), so it is consumed (QFJ-750) → 9.
    assert_eq!(session.msg_store.next_sender(), 11);
    assert_eq!(session.msg_store.next_target(), 9);
}

#[test]
fn test_tick_noop_after_disconnect() {
    let (mut session, mock_state) = make_logged_on_session();
    session.disconnect();

    session.tick();

    // No messages sent after disconnect — responder is gone
    assert!(mock_state.sent().is_empty());
}
