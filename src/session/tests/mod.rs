// Shared fixtures for the session tests; each sibling file covers one area
// and starts with `use super::*;`.

mod errors;
mod heartbeat;
mod inbound;
mod lifecycle;
mod logon;
mod logout;
mod outbound;
mod recovery;
mod seq;

use super::state::SessionState;
use super::*;
use crate::application::Application;
use crate::errors::{
    BusinessMsgReject, DonotSend, InboundMsgError, RejectLogon, SendError, SessionRejectError,
    StoreError,
};
use chrono::Utc;
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

// Every test session gets a fresh in-memory store (both seqs at 1). Tests set
// and read seq numbers through `session.msg_store` — the store owns them (D2a).
fn mem_store() -> Box<dyn MessageStore> {
    Box::new(crate::MemoryStore::new(Utc::now()))
}

// Shared state survives after Session drops the responder on disconnect,
// so tests can still inspect sent messages and disconnect status.
#[derive(Clone)]
struct MockState {
    sent_messages: Arc<Mutex<VecDeque<String>>>,
    disconnected: Arc<Mutex<bool>>,
}

impl MockState {
    fn new() -> Self {
        Self {
            sent_messages: Arc::new(Mutex::new(VecDeque::new())),
            disconnected: Arc::new(Mutex::new(false)),
        }
    }

    fn sent(&self) -> VecDeque<String> {
        self.sent_messages.lock().unwrap().clone()
    }

    fn is_disconnected(&self) -> bool {
        *self.disconnected.lock().unwrap()
    }
}

struct MockResponder {
    state: MockState,
}

impl MockResponder {
    fn new(state: MockState) -> Self {
        Self { state }
    }
}

impl Responder for MockResponder {
    fn send(&self, msg: &str) -> bool {
        self.state.sent_messages.lock().unwrap().push_back(msg.to_string());
        true
    }

    fn disconnect(&self) {
        *self.state.disconnected.lock().unwrap() = true;
    }
}

// Shared, thread-safe record of which callbacks fired. Since the app now
// moves INTO the session, the test keeps a clone of this handle to inspect
// calls afterward — the same shared-handle pattern MockState uses for the
// responder. This is the one real ergonomic cost of app-in-session, and it
// is small.
#[derive(Clone)]
struct AppSpy {
    calls: Arc<Mutex<Vec<String>>>,
}

impl AppSpy {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, name: &str) {
        self.calls.lock().unwrap().push(name.to_string());
    }
}

struct TestApplication {
    spy: AppSpy,
}

impl TestApplication {
    fn new(spy: AppSpy) -> Self {
        Self { spy }
    }
}

impl Application for TestApplication {
    fn on_create(&mut self, _session_id: &SessionId) {
        self.spy.record("on_create");
    }
    fn on_logon(&mut self, _session_id: &SessionId) {
        self.spy.record("on_logon");
    }
    fn on_logout(&mut self, _session_id: &SessionId) {
        self.spy.record("on_logout");
    }
    fn on_admin_msg_sending(&mut self, _session_id: &SessionId, _message: &mut Message) {
        self.spy.record("to_admin");
    }
    fn on_admin_msg_received(
        &mut self,
        _session_id: &SessionId,
        _message: &Message,
    ) -> Result<(), RejectLogon> {
        self.spy.record("from_admin");
        Ok(())
    }
    fn on_app_msg_sending(
        &mut self,
        _session_id: &SessionId,
        _message: &mut Message,
    ) -> Result<(), DonotSend> {
        self.spy.record("to_app");
        Ok(())
    }
    fn on_app_msg_received(
        &mut self,
        _session_id: &SessionId,
        _message: Message,
    ) -> Result<Vec<Message>, BusinessMsgReject> {
        self.spy.record("from_app");
        Ok(vec![])
    }
}

// Default helper: session with a no-op app inside. Used by tests that don't
// inspect callbacks (they check sent wire messages or session state).
fn make_session() -> (Session, MockState) {
    let (session, mock_state, _spy) = make_session_spy();
    (session, mock_state)
}

// Session with an inspectable TestApplication inside; returns the spy handle
// so the test can assert on which callbacks fired.
fn make_session_spy() -> (Session, MockState, AppSpy) {
    let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
    let state = SessionState::new(30, false, Instant::now());
    let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
    let mock_state = MockState::new();
    let responder = MockResponder::new(mock_state.clone());
    let dd = DataDictionary::default();
    let spy = AppSpy::new();
    let app = Box::new(TestApplication::new(spy.clone()));
    let session =
        Session::new(id, state, schedule, Some(Box::new(responder)), dd, app, None, mem_store());
    (session, mock_state, spy)
}

// A Logon (35=A) also gets the body fields a real one always carries —
// EncryptMethod(98) and HeartBtInt(108), both dictionary-required, so the parser
// never hands the session a Logon without them. 108=30, the session default, so
// tests that don't care about the interval see no change from adopting it.
fn make_msg(msg_type: &str, sender: &str, target: &str, seq_num: u32) -> Message {
    let mut msg = Message::new();
    msg.set_header_field(8, "FIX.4.3");
    msg.set_header_field(35, msg_type);
    msg.set_header_field(49, sender);
    msg.set_header_field(56, target);
    msg.set_header_field(34, seq_num.to_string());
    if msg_type == "A" {
        msg.set_body_field(98, "0");
        msg.set_body_field(108, "30");
    }
    msg
}
fn sent_message_contains(wire: &str, tag: u32, expected_value: &str) -> bool {
    let prefix = format!("{}=", tag);
    wire.split('\x01')
        .find(|seg| seg.starts_with(&prefix))
        .map(|seg| &seg[prefix.len()..] == expected_value)
        .unwrap_or(false)
}
fn make_logged_on_session() -> (Session, MockState) {
    let (mut session, mock_state) = make_session();
    session.is_active = true;
    session.state.logon_received = true;
    (session, mock_state)
}

fn make_logged_on_session_spy() -> (Session, MockState, AppSpy) {
    let (mut session, mock_state, spy) = make_session_spy();
    session.is_active = true;
    session.state.logon_received = true;
    (session, mock_state, spy)
}

// App whose on_app_msg_received always fails — exercises the AppError path.
struct FailingApp;
impl Application for FailingApp {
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
        _m: Message,
    ) -> Result<Vec<Message>, BusinessMsgReject> {
        Err(BusinessMsgReject::UnknownMessageTye {
            msg_type: "D".to_string(),
        })
    }
}
// An otherwise-well-formed header message of `msg_type` with one header tag omitted.
fn make_msg_missing(msg_type: &str, missing_tag: u32) -> Message {
    let mut msg = Message::new();
    for (tag, val) in [
        (8u32, "FIX.4.3"),
        (35, msg_type),
        (49, "TARGET"),
        (56, "SENDER"),
    ] {
        if tag != missing_tag {
            msg.set_header_field(tag, val);
        }
    }
    msg.set_header_field(34, "1");
    msg
}
// App that vetoes every logon in on_admin_msg_received — exercises the
// LogonRejected path (the only source of SessionError::LogonRejected).
struct RejectingApp;
impl Application for RejectingApp {
    fn on_create(&mut self, _s: &SessionId) {}
    fn on_logon(&mut self, _s: &SessionId) {}
    fn on_logout(&mut self, _s: &SessionId) {}
    fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
    fn on_admin_msg_received(&mut self, _s: &SessionId, _m: &Message) -> Result<(), RejectLogon> {
        Err(RejectLogon::new("logon vetoed by application"))
    }
    fn on_app_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) -> Result<(), DonotSend> {
        Ok(())
    }
    fn on_app_msg_received(
        &mut self,
        _s: &SessionId,
        _m: Message,
    ) -> Result<Vec<Message>, BusinessMsgReject> {
        Ok(vec![])
    }
}
// Like make_logged_on_session_with_app, but leaves the session in the
// pre-logon state (logon_received == false) so the inbound Logon actually
// runs through handle_logon.
fn make_pre_logon_session_with_app(app: Box<dyn Application>) -> (Session, MockState) {
    let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
    let state = SessionState::new(30, false, Instant::now());
    let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
    let mock_state = MockState::new();
    let responder = MockResponder::new(mock_state.clone());
    let dd = DataDictionary::default();
    let mut session =
        Session::new(id, state, schedule, Some(Box::new(responder)), dd, app, None, mem_store());
    session.is_active = true; // logon_received stays false — pre-logon
    (session, mock_state)
}
// `|` is used as a readable stand-in for SOH in the fixtures above.
fn soh(s: &str) -> String {
    // A real wire message is always SOH-terminated (every field, including CheckSum, ends in
    // SOH), and the tokenizer now requires it — so normalize fixtures to end in one.
    let mut out = s.replace('|', "\x01");
    if !out.ends_with('\x01') {
        out.push('\x01');
    }
    out
}
// Parse the real FIX43 dictionary once for the whole harness — from_xml is slow,
// and each session just needs an owned clone (DataDictionary derives Clone).
lazy_static::lazy_static! {
    static ref HARNESS_DD: DataDictionary = DataDictionary::from_xml("resources/FIX43.xml");
}
// A session with the REAL FIX43 dictionary (so from_str runs full field
// validation) plus a recording responder. Pre-logon and active; SenderCompID/
// TargetCompID mirror the FIXIMULATOR/BANZAI wire fixtures' reverse identity.
fn make_harness_session() -> (Session, MockState) {
    let id = SessionId::new("FIX.4.3", "FIXIMULATOR", "BANZAI");
    let state = SessionState::new(30, false, Instant::now());
    let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
    let mock_state = MockState::new();
    let responder = MockResponder::new(mock_state.clone());
    let dd = HARNESS_DD.clone();
    let app = Box::new(TestApplication::new(AppSpy::new()));
    let mut session =
        Session::new(id, state, schedule, Some(Box::new(responder)), dd, app, None, mem_store());
    session.is_active = true; // logon_received stays false
    (session, mock_state)
}
fn make_initiator_session() -> (Session, MockState) {
    let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
    let state = SessionState::new(30, true, Instant::now());
    let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
    let mock_state = MockState::new();
    let responder = MockResponder::new(mock_state.clone());
    let dd = DataDictionary::default();
    let app = Box::new(TestApplication::new(AppSpy::new()));
    let session =
        Session::new(id, state, schedule, Some(Box::new(responder)), dd, app, None, mem_store());
    (session, mock_state)
}

// A configurable business app. It can answer an inbound app message with a
// canned response (request/response), veto its own outbound sends
// (DonotSend), and stream messages from an internal queue when polled — the
// market-data-feed shape: one request in, many messages out over time. It
// holds NO reference to the session; it only returns messages.
struct ScriptedApp {
    feed: VecDeque<Message>,
    respond: bool,
    veto: bool,
}
impl ScriptedApp {
    fn new(feed: VecDeque<Message>, respond: bool, veto: bool) -> Self {
        Self {
            feed,
            respond,
            veto,
        }
    }
}
fn app_msg(msg_type: &str) -> Message {
    let mut m = Message::new();
    m.set_header_field(35, msg_type);
    m
}
impl Application for ScriptedApp {
    fn on_create(&mut self, _s: &SessionId) {}
    fn on_logon(&mut self, _s: &SessionId) {}
    fn on_logout(&mut self, _s: &SessionId) {}
    fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
    fn on_admin_msg_received(&mut self, _s: &SessionId, _m: &Message) -> Result<(), RejectLogon> {
        Ok(())
    }
    fn on_app_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) -> Result<(), DonotSend> {
        if self.veto { Err(DonotSend) } else { Ok(()) }
    }
    fn on_app_msg_received(
        &mut self,
        _s: &SessionId,
        _m: Message,
    ) -> Result<Vec<Message>, BusinessMsgReject> {
        if self.respond {
            // MarketDataSnapshotFullRefresh-ish reply to the request.
            Ok(vec![app_msg("W")])
        } else {
            Ok(vec![])
        }
    }
    fn poll_outbound(&mut self, _s: &SessionId) -> Vec<Message> {
        // Everything the feed produced since the last poll.
        self.feed.drain(..).collect()
    }
}
fn make_logged_on_session_with_app(app: Box<dyn Application>) -> (Session, MockState) {
    let id = SessionId::new("FIX.4.3", "SENDER", "TARGET");
    let state = SessionState::new(30, false, Instant::now());
    let schedule = SessionSchedule::new(None, None, None, None, chrono_tz::UTC);
    let mock_state = MockState::new();
    let responder = MockResponder::new(mock_state.clone());
    let dd = DataDictionary::default();
    let mut session =
        Session::new(id, state, schedule, Some(Box::new(responder)), dd, app, None, mem_store());
    session.is_active = true;
    session.state.logon_received = true;
    (session, mock_state)
}
// A store whose writes fail on demand, wrapping a real MemoryStore for everything
// else. `fail_set` breaks the outbound record write (so set_and_incr_next_sender
// fails before anything is sent); `fail_reset` breaks reset only;
// `fail_incr_target` breaks only the inbound advance (9.4).
struct FailingStore {
    inner: crate::MemoryStore,
    fail_set: bool,
    fail_reset: bool,
    fail_incr_target: bool,
}
impl FailingStore {
    fn failing_set() -> Box<dyn MessageStore> {
        Box::new(Self {
            inner: crate::MemoryStore::new(Utc::now()),
            fail_set: true,
            fail_reset: false,
            fail_incr_target: false,
        })
    }

    fn failing_reset() -> Box<dyn MessageStore> {
        Box::new(Self {
            inner: crate::MemoryStore::new(Utc::now()),
            fail_set: false,
            fail_reset: true,
            fail_incr_target: false,
        })
    }

    // 9.4: only the inbound advance fails — replies still persist and go out.
    fn failing_incr_target() -> Box<dyn MessageStore> {
        Box::new(Self {
            inner: crate::MemoryStore::new(Utc::now()),
            fail_set: false,
            fail_reset: false,
            fail_incr_target: true,
        })
    }

    fn disk_full() -> StoreError {
        StoreError::Io(std::io::Error::other("disk full"))
    }
}
impl MessageStore for FailingStore {
    fn set(&mut self, seq: u32, msg: &str) -> Result<(), StoreError> {
        if self.fail_set {
            return Err(Self::disk_full());
        }
        self.inner.set(seq, msg)
    }
    fn get(&self, begin: u32, end: u32) -> Result<Vec<(u32, String)>, StoreError> {
        self.inner.get(begin, end)
    }
    fn next_sender(&self) -> u32 {
        self.inner.next_sender()
    }
    fn next_target(&self) -> u32 {
        self.inner.next_target()
    }
    fn set_next_sender(&mut self, seq: u32) -> Result<(), StoreError> {
        self.inner.set_next_sender(seq)
    }
    fn set_next_target(&mut self, seq: u32) -> Result<(), StoreError> {
        self.inner.set_next_target(seq)
    }
    fn incr_next_sender(&mut self) -> Result<(), StoreError> {
        self.inner.incr_next_sender()
    }
    fn incr_next_target(&mut self) -> Result<(), StoreError> {
        if self.fail_incr_target {
            return Err(Self::disk_full());
        }
        self.inner.incr_next_target()
    }
    fn creation_time(&self) -> chrono::DateTime<Utc> {
        self.inner.creation_time()
    }
    fn reset(&mut self, now: chrono::DateTime<Utc>) -> Result<(), StoreError> {
        if self.fail_reset {
            return Err(Self::disk_full());
        }
        self.inner.reset(now)
    }
}
fn stored(session: &Session) -> Vec<(u32, String)> {
    session.msg_store.get(1, u32::MAX).unwrap()
}
