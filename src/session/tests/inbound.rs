// Inbound: deliver_to_app, verify_msg, check_seq, the app-message branch of
// receive_message, and the app owning the inbound message (3.10b).

use super::*;
use crate::session::inbound::check_seq;

#[test]
fn test_deliver_to_app_dispatches_admin_to_from_admin() {
    let (mut session, _, app) = make_session_spy();
    let msg = Message::new();

    for msg_type in &["0", "1", "2", "3", "4", "5", "A"] {
        session.deliver_to_app(msg_type, msg.clone()).unwrap();
    }

    let calls = app.calls();
    assert_eq!(calls.len(), 7);
    assert!(calls.iter().all(|c| c == "from_admin"));
}

#[test]
fn test_deliver_to_app_dispatches_app_to_from_app() {
    let (mut session, _, app) = make_session_spy();
    let msg = Message::new();

    for msg_type in &["D", "8", "G", "AE"] {
        session.deliver_to_app(msg_type, msg.clone()).unwrap();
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

// check_seq is pure: (incoming, expected, poss_dup) in, SeqCheck or a fatal error
// out. It has no store to advance, so D2b ("check only") holds by its signature.

// Too low without PossDupFlag=Y: fatal (spec Vol 2 test 2c).
#[test]
fn test_check_seq_too_low_is_fatal() {
    assert!(matches!(
        check_seq(3, 5, false),
        Err(InboundMsgError::SeqNumTooLow {
            received: 3,
            expected: 5
        })
    ));
}

// Too low WITH PossDupFlag=Y: a resend we already processed — Ok, not fatal,
// carrying both numbers (Logon turns it back into SeqNumTooLow with them).
#[test]
fn test_check_seq_too_low_poss_dup_is_duplicate() {
    assert_eq!(
        check_seq(3, 5, true).unwrap(),
        SeqCheck::PossDupDuplicate {
            expected: 5,
            received: 3
        }
    );
}

// PossDupFlag only changes the too-low outcome: at the expected seq and too high
// it's the same answer as without it.
#[test]
fn test_check_seq_poss_dup_ignored_unless_too_low() {
    assert_eq!(check_seq(5, 5, true).unwrap(), SeqCheck::Expected);
    assert_eq!(
        check_seq(9, 5, true).unwrap(),
        SeqCheck::TooHigh {
            expected: 5,
            received: 9
        }
    );
}

// Too high is not an error: it comes back in Ok, with both numbers for 9.7.
// Boundaries: one either side of expected.
#[test]
fn test_check_seq_boundaries() {
    assert_eq!(check_seq(1, 1, false).unwrap(), SeqCheck::Expected);
    assert_eq!(
        check_seq(6, 5, false).unwrap(),
        SeqCheck::TooHigh {
            expected: 5,
            received: 6
        }
    );
    assert!(matches!(check_seq(4, 5, false), Err(InboundMsgError::SeqNumTooLow { .. })));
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

// --- receive_message default branch (app messages) ---

#[test]
fn test_receive_message_app_msg_calls_from_app() {
    let (mut session, _, app) = make_logged_on_session_spy();

    let msg = make_msg("D", "TARGET", "SENDER", 1);
    assert_eq!(session.receive_message(msg), ControlFlow::Continue(()));

    let calls = app.calls();
    assert_eq!(calls, vec!["from_app"]);
}

#[test]
fn test_receive_message_app_msg_increments_target_seq_num() {
    let (mut session, _) = make_logged_on_session();

    let msg = make_msg("D", "TARGET", "SENDER", 1);
    assert_eq!(session.receive_message(msg), ControlFlow::Continue(()));
    assert_eq!(session.msg_store.next_target(), 2);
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
    fn on_admin_msg_received(&mut self, _s: &SessionId, _m: &Message) -> Result<(), RejectLogon> {
        Ok(())
    }
    fn on_app_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) -> Result<(), DonotSend> {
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

    assert_eq!(session.receive_message(msg), ControlFlow::Continue(()));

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

    assert_eq!(session.receive_message(msg), ControlFlow::Continue(()));

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "j"));
    assert!(sent_message_contains(&sent[0], 45, "5"));
    assert!(sent_message_contains(&sent[0], 372, "D"));
}

// receive_message reads MsgSeqNum before routing consumes the message; a session
// Reject raised during routing still carries it as RefSeqNum (45).
#[test]
fn test_reject_references_seq_read_before_routing() {
    let (mut session, mock_state) = make_logged_on_session();
    session.msg_store.set_next_target(5).unwrap();
    let mut msg = make_msg_missing("D", 49); // SenderCompID missing → Reject
    msg.set_header_field(34, "5");

    assert_eq!(session.receive_message(msg), ControlFlow::Continue(()));

    let sent = mock_state.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent_message_contains(&sent[0], 35, "3"));
    assert!(sent_message_contains(&sent[0], 45, "5"));
}
