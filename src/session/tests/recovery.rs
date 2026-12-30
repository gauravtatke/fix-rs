// Answering a ResendRequest (9.6): resend_range, prepare_resend, the walk.

use super::*;
use crate::session::recovery::{prepare_resend, resend_range};

// --- 9.6: answering a ResendRequest (D7, D10c) ---
//
// We are the resender. Setup sends real outbound messages through the engine (so
// the store holds genuine wire strings at seqs 1..), then feeds a ResendRequest.
// Input axes and classes:
//   A. store contents × position: app only / admin only / admin at start, middle,
//      end / Reject (the one admin that is resent) / unparseable stored message
//      (D7d) / a seq missing from the store → each run of skipped seqs = ONE
//      GapFill before the next resent message, plus a trailing one.
//   B. what goes out: a resent message keeps 34 + body, gains 43=Y / 122 = original
//      52 / new 52, and re-parses (9/10 recomputed); a GapFill is 35=4, 34 = run
//      start, 36 = run end + 1, 123=Y, 43=Y, 122 = 52. Invariant (D5a): a resend
//      stores nothing and consumes no seq.
//   C. range clamping (D7e): EndSeqNo 0 / beyond our last sent / a sub-range;
//      BeginSeqNo 0 / ≥ next sender; backwards range; nothing sent yet;
//      out-of-u32 BeginSeqNo (passes the parser's i64 check) → Reject 373=6.
//   D. app veto (D7c): vetoed seq joins the run — no overlapping GapFills even
//      when the veto follows an admin run; the app sees 43=Y + 122 but its edits
//      never reach the wire; callbacks: one on_app_msg_sending per app resend,
//      none for a resent Reject, on_admin_msg_sending only for GapFills.
//   E. the ResendRequest's own seq/flags: expected → consumed; too high → still
//      answered, not consumed (D10c); 43=Y → no resend, consumed (D7f); too low +
//      43=Y → discarded (9.5).
//   F. state: after our Logout is sent, a ResendRequest is still answered.
//   G. a socket write fails mid-resend → stop (as QFJ), ResendRequest unconsumed.
// Not covered: persist_messages = false (TODO 9.10); a store `get` error (no
// FailingStore mode for it — it takes the generic Store → disconnect path).

#[derive(Clone, Copy)]
enum Out {
    App,     // a BusinessMessageReject (35=j): an app message that re-parses
    AppVeto, // same, but ResendVetoApp vetoes its RESEND (Text 58 = "VETO")
    AppBad,  // a bare 35=D: sent fine (outbound isn't validated), won't re-parse
    Hb,      // Heartbeat
    Rej,     // session Reject (35=3)
    Hole,    // a seq consumed with nothing stored
}

fn biz_reject(text: &str) -> Message {
    let mut m = Message::new();
    m.set_header_field(35, "j");
    m.set_body_field(372, "D");
    m.set_body_field(380, "0");
    m.set_body_field(58, text);
    m
}

fn send_outbound(session: &mut Session, outbound: &[Out]) {
    for out in outbound {
        match out {
            Out::App => session.send_app_message(biz_reject("ok")).unwrap(),
            Out::AppVeto => session.send_app_message(biz_reject("VETO")).unwrap(),
            Out::AppBad => session.send_app_message(app_msg("D")).unwrap(),
            Out::Hb => session.send_heartbeat(None).unwrap(),
            Out::Rej => {
                session.send_reject(1, SessionRejectError::UndefinedTag { tag: 9999 }).unwrap()
            }
            Out::Hole => {
                let next = session.msg_store.next_sender();
                session.msg_store.set_next_sender(next + 1).unwrap();
            }
        }
    }
}

fn resend_request(seq: u32, begin: &str, end: &str) -> Message {
    let mut m = make_msg("2", "TARGET", "SENDER", seq);
    m.set_body_field(7, begin);
    m.set_body_field(16, end);
    m
}

fn field_value(wire: &str, tag: u32) -> Option<String> {
    let prefix = format!("{}=", tag);
    wire.split('\x01')
        .find(|seg| seg.starts_with(&prefix))
        .map(|seg| seg[prefix.len()..].to_string())
}

// "GF 3->5" for a GapFill (34 → NewSeqNo), "j 2" / "3 2" for a resent message
// (MsgType + its seq): the resend answer reads as one comparable list.
fn summarize(wire: &str) -> String {
    let f = |tag| field_value(wire, tag).unwrap_or_default();
    if f(35) == "4" {
        format!("GF {}->{}", f(34), f(36))
    } else {
        format!("{} {}", f(35), f(34))
    }
}

// resend_range is pure, so the clamping boundaries are a table (class C above,
// at the function's own level; the end-to-end tests below cover the wiring).
// next_sender 6 = we have sent 1..=5.
#[test]
fn test_resend_range_table() {
    let cases = [
        // (BeginSeqNo, EndSeqNo, next_sender) → range
        ((1, 0, 6), Some((1, 5))), // EndSeqNo 0 = infinity → last sent
        ((0, 0, 6), Some((1, 5))), // BeginSeqNo 0 → 1
        ((0, 3, 6), Some((1, 3))),
        ((2, 3, 6), Some((2, 3))), // sub-range kept as asked
        ((2, 5, 6), Some((2, 5))), // end = last sent: kept
        ((2, 6, 6), Some((2, 5))), // end = next sender (unsent) → last sent
        ((2, 99, 6), Some((2, 5))),
        ((5, 5, 6), Some((5, 5))), // single seq, the last one sent
        ((5, 0, 6), Some((5, 5))),
        ((6, 0, 6), None), // begin = next sender: only unsent seqs
        ((7, 9, 6), None), // beyond what we sent
        ((4, 2, 6), None), // backwards
        ((1, 0, 1), None), // nothing sent yet
        ((0, 0, 1), None),
        ((u32::MAX, 0, 6), None),
    ];
    for ((begin, end, next), expected) in cases {
        assert_eq!(
            resend_range(begin, end, next),
            expected,
            "resend_range({begin}, {end}, {next})"
        );
    }
}

// prepare_resend per stored-message class (A/B above, at the function's own
// level): app → resent with the header edits, body and 34 as stored; Reject →
// resent too; other admin → None; won't re-parse → Err. The fixture only
// produces genuine stored wire strings.
#[test]
fn test_prepare_resend_per_stored_class() {
    let fx = ResendFixture::new(&[Out::App, Out::Hb, Out::Rej, Out::AppBad]);
    let stored = fx.session.msg_store.get(1, 4).unwrap();
    let wire = |seq: u32| &stored.iter().find(|(s, _)| *s == seq).unwrap().1;

    let app = prepare_resend(wire(1), &HARNESS_DD).unwrap().expect("app is resent");
    assert_eq!(app.get_header_field::<String>(34).unwrap(), "1");
    assert_eq!(app.get_header_field::<String>(43).unwrap(), "Y");
    assert_eq!(
        app.get_header_field::<String>(122).unwrap(),
        field_value(wire(1), 52).unwrap(),
        "122 = the stored 52"
    );
    assert_eq!(app.get_body_field::<String>(58).unwrap(), "ok", "body as stored");

    assert!(prepare_resend(wire(2), &HARNESS_DD).unwrap().is_none(), "Heartbeat");
    let rej = prepare_resend(wire(3), &HARNESS_DD).unwrap().expect("Reject is resent");
    assert_eq!(rej.get_msg_type().unwrap(), "3");
    assert_eq!(rej.get_header_field::<String>(43).unwrap(), "Y");
    assert!(prepare_resend(wire(4), &HARNESS_DD).is_err(), "bare 35=D won't re-parse");
}

// A logged-on session that has already sent `outbound`; sent()/calls() only show
// what happened after setup.
struct ResendFixture {
    session: Session,
    mock: MockState,
    spy: Option<AppSpy>,
    sent_base: usize,
    calls_base: usize,
}

impl ResendFixture {
    fn new(outbound: &[Out]) -> Self {
        let (session, mock, spy) = make_logged_on_session_spy();
        Self::setup(session, mock, Some(spy), outbound)
    }

    fn with_app(app: Box<dyn Application>, outbound: &[Out]) -> Self {
        let (session, mock) = make_logged_on_session_with_app(app);
        Self::setup(session, mock, None, outbound)
    }

    fn setup(mut session: Session, mock: MockState, spy: Option<AppSpy>, outbound: &[Out]) -> Self {
        // The real FIX43 dictionary: a resend re-parses stored messages with full
        // validation — the empty default dictionary would reject every one.
        session.data_dict = Arc::new(HARNESS_DD.clone());
        send_outbound(&mut session, outbound);
        let sent_base = mock.sent().len();
        let calls_base = spy.as_ref().map_or(0, |s| s.calls().len());
        Self {
            session,
            mock,
            spy,
            sent_base,
            calls_base,
        }
    }

    fn request(&mut self, seq: u32, begin: &str, end: &str) -> ControlFlow<()> {
        self.session.receive_message(resend_request(seq, begin, end))
    }

    fn sent(&self) -> Vec<String> {
        self.mock.sent().into_iter().skip(self.sent_base).collect()
    }

    fn summary(&self) -> Vec<String> {
        self.sent().iter().map(|w| summarize(w)).collect()
    }

    fn calls(&self) -> Vec<String> {
        let spy = self.spy.as_ref().expect("fixture built with the spy app");
        spy.calls().into_iter().skip(self.calls_base).collect()
    }

    fn count_calls(&self, name: &str) -> usize {
        self.calls().iter().filter(|c| *c == name).count()
    }
}

// A: only app messages → each resent, no GapFill. The ResendRequest reaches the
// admin callback and is consumed (expected seq).
#[test]
fn test_resend_app_messages_only() {
    let mut fx = ResendFixture::new(&[Out::App, Out::App, Out::App]);

    let flow = fx.request(1, "1", "3");

    assert_eq!(flow, ControlFlow::Continue(()));
    assert_eq!(fx.summary(), ["j 1", "j 2", "j 3"]);
    assert_eq!(fx.count_calls("from_admin"), 1, "the ResendRequest itself");
    assert_eq!(fx.count_calls("to_app"), 3, "one veto check per app resend");
    assert_eq!(fx.session.msg_store.next_target(), 2, "consumed");
}

// A: admin runs at the start, in the middle and at the end → one GapFill per run,
// each just before the next resent message, plus a trailing one.
#[test]
fn test_resend_admin_runs_become_one_gap_fill_each() {
    let mut fx = ResendFixture::new(&[Out::Hb, Out::App, Out::Hb, Out::Hb, Out::App, Out::Hb]);

    assert_eq!(fx.request(1, "1", "6"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["GF 1->2", "j 2", "GF 3->5", "j 5", "GF 6->7"]);
    assert_eq!(fx.count_calls("to_admin"), 3, "on_admin_msg_sending once per GapFill");
}

// A: nothing resendable at all → a single GapFill over the whole range.
#[test]
fn test_resend_admin_only_is_one_gap_fill() {
    let mut fx = ResendFixture::new(&[Out::Hb, Out::Hb, Out::Hb]);

    assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["GF 1->4"]);
}

// A: Reject is the one admin message that is resent (spec Vol 2, D7a) — and with
// no callback: neither a veto check nor on_admin_msg_sending (it may not change).
#[test]
fn test_resend_reject_is_resent_without_callbacks() {
    let mut fx = ResendFixture::new(&[Out::Hb, Out::Rej, Out::App]);

    assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["GF 1->2", "3 2", "j 3"]);
    assert_eq!(fx.count_calls("to_admin"), 1, "only the GapFill");
    assert_eq!(fx.count_calls("to_app"), 1, "only the app message");
}

// A (D7d): our outbound is never validated, so a stored message can fail to
// re-parse — it is gap-filled, not a panic, and the walk goes on.
#[test]
fn test_resend_unparseable_stored_message_is_gap_filled() {
    let mut fx = ResendFixture::new(&[Out::App, Out::AppBad, Out::App]);

    let flow = fx.request(1, "1", "3");

    assert_eq!(flow, ControlFlow::Continue(()));
    assert_eq!(fx.summary(), ["j 1", "GF 2->3", "j 3"]);
}

// A: a seq missing from the store (consumed, never stored) is covered by the
// GapFill like a skipped admin message.
#[test]
fn test_resend_seq_missing_from_store_is_gap_filled() {
    let mut fx = ResendFixture::new(&[Out::App, Out::Hole, Out::App]);

    assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["j 1", "GF 2->3", "j 3"]);
}

// B (D7b): only the header changes — 43=Y, 122 = the ORIGINAL 52, a new 52; 34
// and the body are as stored; 9/10 are recomputed (the resend re-parses).
#[test]
fn test_resent_message_changes_only_the_header() {
    let mut fx = ResendFixture::new(&[Out::App]);
    let original = stored(&fx.session)[0].1.clone();

    assert_eq!(fx.request(1, "1", "1"), ControlFlow::Continue(()));

    let sent = fx.sent();
    assert_eq!(sent.len(), 1);
    let resent = &sent[0];
    assert_eq!(field_value(resent, 43).as_deref(), Some("Y"));
    assert_eq!(field_value(resent, 122), field_value(&original, 52), "122 = original 52");
    assert!(field_value(resent, 52).is_some());
    for tag in [34, 35, 49, 56, 372, 380, 58] {
        assert_eq!(field_value(resent, tag), field_value(&original, tag), "tag {} kept", tag);
    }
    assert!(
        Message::from_str(resent, fx.session.data_dict().as_ref()).is_ok(),
        "BodyLength/CheckSum recomputed"
    );
}

// B: the GapFill's fields, and it re-parses (a valid 35=4).
#[test]
fn test_gap_fill_fields() {
    let mut fx = ResendFixture::new(&[Out::Hb, Out::Hb, Out::App]);

    assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

    let gf = &fx.sent()[0];
    assert_eq!(field_value(gf, 35).as_deref(), Some("4"));
    assert_eq!(field_value(gf, 34).as_deref(), Some("1"), "the first skipped seq");
    assert_eq!(field_value(gf, 36).as_deref(), Some("3"), "NewSeqNo = the next resent seq");
    assert_eq!(field_value(gf, 123).as_deref(), Some("Y"), "GapFill, not Reset");
    assert_eq!(field_value(gf, 43).as_deref(), Some("Y"));
    assert_eq!(field_value(gf, 122), field_value(gf, 52), "122 = 52 for a new message");
    assert!(Message::from_str(gf, fx.session.data_dict().as_ref()).is_ok());
}

// B, the D5a invariant: resent messages and GapFills reuse old seqs — nothing is
// stored and the sender seq doesn't move. (Through transmit, each would be stored
// again and burn a new seq.)
#[test]
fn test_resend_stores_nothing_and_consumes_no_seq() {
    let mut fx = ResendFixture::new(&[Out::Hb, Out::App, Out::Hb]);
    let stored_before = stored(&fx.session);
    let next_sender_before = fx.session.msg_store.next_sender();

    assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

    assert_eq!(fx.sent().len(), 3, "GF, resend, GF went out");
    assert_eq!(stored(&fx.session), stored_before);
    assert_eq!(fx.session.msg_store.next_sender(), next_sender_before);
}

// C: EndSeqNo 0 means "everything" → clamped to our last sent seq.
#[test]
fn test_resend_end_zero_means_through_last_sent() {
    let mut fx = ResendFixture::new(&[Out::App, Out::App]);

    assert_eq!(fx.request(1, "1", "0"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["j 1", "j 2"]);
}

// C: EndSeqNo beyond our last sent seq → clamped (no GapFill up to 99).
#[test]
fn test_resend_end_beyond_last_sent_is_clamped() {
    let mut fx = ResendFixture::new(&[Out::App, Out::Hb]);

    assert_eq!(fx.request(1, "1", "99"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["j 1", "GF 2->3"]);
}

// C: BeginSeqNo 0 → from 1 (lenient, D7e) — never a GapFill with 34=0.
#[test]
fn test_resend_begin_zero_starts_at_one() {
    let mut fx = ResendFixture::new(&[Out::Hb, Out::App]);

    assert_eq!(fx.request(1, "0", "0"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["GF 1->2", "j 2"]);
}

// C: a sub-range — starts mid-store, and ends on an admin message: the trailing
// GapFill's NewSeqNo is EndSeqNo + 1, not our next sender seq.
#[test]
fn test_resend_sub_range_bounds() {
    let mut fx = ResendFixture::new(&[Out::App, Out::Hb, Out::App, Out::Hb, Out::App]);

    assert_eq!(fx.request(1, "2", "4"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["GF 2->3", "j 3", "GF 4->5"]);
}

// C: nothing to resend — asks only for unsent seqs, a backwards range, or we've
// sent nothing yet. No Reject (D7e), no GapFill, and still consumed.
#[test]
fn test_resend_nothing_to_resend_is_still_consumed() {
    let cases: [(&[Out], &str, &str); 3] = [
        (&[Out::App, Out::App], "3", "0"), // begin ≥ next sender (3)
        (&[Out::App, Out::App, Out::App], "3", "2"), // backwards
        (&[], "1", "0"),                   // nothing sent yet (next sender 1)
    ];
    for (outbound, begin, end) in cases {
        let mut fx = ResendFixture::new(outbound);

        let flow = fx.request(1, begin, end);

        assert_eq!(flow, ControlFlow::Continue(()), "{}..{}", begin, end);
        assert!(fx.sent().is_empty(), "{}..{}: nothing sent", begin, end);
        assert_eq!(fx.session.msg_store.next_target(), 2, "{}..{}: consumed", begin, end);
    }
}

// C: a BeginSeqNo that's a valid i64 but not a seq (-1) gets past the parser's
// SEQNUM check → Reject 373=6 on tag 7, no resend.
#[test]
fn test_resend_out_of_range_begin_is_rejected() {
    let mut fx = ResendFixture::new(&[Out::App]);

    let flow = fx.request(1, "-1", "0");

    assert_eq!(flow, ControlFlow::Continue(()));
    let sent = fx.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(field_value(&sent[0], 35).as_deref(), Some("3"));
    assert_eq!(field_value(&sent[0], 373).as_deref(), Some("6"));
    assert_eq!(field_value(&sent[0], 371).as_deref(), Some("7"));
}

// Vetoes the RESEND of any app message whose Text(58) is "VETO" (first sends pass:
// no 43=Y). Records what it saw, and edits every resend it's shown — those edits
// must never reach the wire.
struct ResendVetoApp {
    seen: Arc<Mutex<Vec<String>>>,
}

impl Application for ResendVetoApp {
    fn on_create(&mut self, _s: &SessionId) {}
    fn on_logon(&mut self, _s: &SessionId) {}
    fn on_logout(&mut self, _s: &SessionId) {}
    fn on_admin_msg_sending(&mut self, _s: &SessionId, _m: &mut Message) {}
    fn on_admin_msg_received(&mut self, _s: &SessionId, _m: &Message) -> Result<(), RejectLogon> {
        Ok(())
    }
    fn on_app_msg_sending(&mut self, _s: &SessionId, m: &mut Message) -> Result<(), DonotSend> {
        if !matches!(m.get_header_field::<String>(43).as_deref(), Ok("Y")) {
            return Ok(());
        }
        self.seen.lock().unwrap().push(format!(
            "seq {} 43=Y 122={}",
            m.get_header_field::<String>(34).unwrap(),
            m.has_header_field(122)
        ));
        let veto = matches!(m.get_body_field::<String>(58).as_deref(), Ok("VETO"));
        m.set_body_field(58, "EDITED");
        if veto { Err(DonotSend) } else { Ok(()) }
    }
    fn on_app_msg_received(
        &mut self,
        _s: &SessionId,
        _m: Message,
    ) -> Result<Vec<Message>, BusinessMsgReject> {
        Ok(vec![])
    }
}

fn veto_fixture(outbound: &[Out]) -> (ResendFixture, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = Box::new(ResendVetoApp { seen: seen.clone() });
    (ResendFixture::with_app(app, outbound), seen)
}

// D (D7c): a vetoed app message is gap-filled like a skipped admin message.
#[test]
fn test_resend_vetoed_app_message_is_gap_filled() {
    let (mut fx, _) = veto_fixture(&[Out::App, Out::AppVeto, Out::App]);

    assert_eq!(fx.request(1, "1", "3"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["j 1", "GF 2->3", "j 3"]);
}

// D: the veto is decided BEFORE any GapFill goes out. A veto right after an admin
// run must extend that run — one GapFill 1->4 — not send GF 1->2 and then an
// overlapping GF 1->4 (the counterparty would discard the second as a too-low
// duplicate and end up re-requesting).
#[test]
fn test_resend_veto_after_admin_run_does_not_overlap_gap_fills() {
    let (mut fx, _) = veto_fixture(&[Out::Hb, Out::AppVeto, Out::Hb, Out::App]);

    assert_eq!(fx.request(1, "1", "4"), ControlFlow::Continue(()));

    assert_eq!(fx.summary(), ["GF 1->4", "j 4"]);
}

// D: the app is shown the final resend header (43=Y, 122) — that's how it spots a
// resend and judges its age — but works on a clone: its edit never goes out.
#[test]
fn test_resend_app_sees_resend_header_but_cannot_modify() {
    let (mut fx, seen) = veto_fixture(&[Out::App]);

    assert_eq!(fx.request(1, "1", "1"), ControlFlow::Continue(()));

    assert_eq!(*seen.lock().unwrap(), ["seq 1 43=Y 122=true"]);
    assert_eq!(field_value(&fx.sent()[0], 58).as_deref(), Some("ok"), "edit discarded");
}

// E (D10c): a too-high ResendRequest is still answered at once — waiting for our
// own gap first could deadlock both sides — but not consumed (9.7 queues it).
#[test]
fn test_too_high_resend_request_is_answered_not_consumed() {
    let mut fx = ResendFixture::new(&[Out::App]);

    let flow = fx.request(5, "1", "0");

    assert_eq!(flow, ControlFlow::Continue(()));
    assert_eq!(fx.summary(), ["j 1"]);
    assert_eq!(fx.session.msg_store.next_target(), 1);
}

// E (D7f): a PossDup ResendRequest is a replay of one already answered — no
// resend, but it still reaches the app and is consumed.
#[test]
fn test_poss_dup_resend_request_does_not_resend() {
    let mut fx = ResendFixture::new(&[Out::App]);
    let mut req = resend_request(1, "1", "0");
    req.set_header_field(43, true);

    let flow = fx.session.receive_message(req);

    assert_eq!(flow, ControlFlow::Continue(()));
    assert!(fx.sent().is_empty());
    assert_eq!(fx.count_calls("from_admin"), 1);
    assert_eq!(fx.session.msg_store.next_target(), 2);
}

// E (9.5): a too-low PossDup ResendRequest is discarded like any duplicate.
#[test]
fn test_too_low_poss_dup_resend_request_is_discarded() {
    let mut fx = ResendFixture::new(&[Out::App]);
    fx.session.msg_store.set_next_target(5).unwrap();
    let mut req = resend_request(3, "1", "0");
    req.set_header_field(43, true);

    let flow = fx.session.receive_message(req);

    assert_eq!(flow, ControlFlow::Continue(()));
    assert!(fx.sent().is_empty());
    assert_eq!(fx.count_calls("from_admin"), 0);
    assert_eq!(fx.session.msg_store.next_target(), 5);
}

// F: after we've sent our Logout, the counterparty may ask for a resend before
// confirming — it's answered, not treated as a wrong-state message (spec Vol 2).
#[test]
fn test_resend_request_answered_after_our_logout() {
    let mut fx = ResendFixture::new(&[Out::App]);
    fx.session.state.logout_sent = true;

    let flow = fx.request(1, "1", "0");

    assert_eq!(flow, ControlFlow::Continue(()));
    assert_eq!(fx.summary(), ["j 1"]);
    assert!(!fx.mock.is_disconnected());
}

// Accepts the first `ok_writes` writes, fails every one after; logs all attempts.
struct FailAfterResponder {
    ok_writes: usize,
    attempts: Arc<Mutex<Vec<String>>>,
}

impl Responder for FailAfterResponder {
    fn send(&self, msg: &str) -> bool {
        let mut attempts = self.attempts.lock().unwrap();
        attempts.push(msg.to_string());
        attempts.len() <= self.ok_writes
    }

    fn disconnect(&self) {}
}

// G: a failed socket write ends the resend (as QFJ) — nothing more is written
// into a dead connection — and the ResendRequest stays unconsumed (its answer is
// incomplete, D2b), so it's asked again after the reconnect.
#[test]
fn test_resend_stops_at_first_failed_write() {
    let mut fx = ResendFixture::new(&[Out::App, Out::App, Out::App]);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    fx.session.responder = Some(Box::new(FailAfterResponder {
        ok_writes: 1,
        attempts: attempts.clone(),
    }));

    let flow = fx.request(1, "1", "3");

    assert_eq!(flow, ControlFlow::Continue(()));
    let attempted: Vec<String> = attempts.lock().unwrap().iter().map(|w| summarize(w)).collect();
    assert_eq!(attempted, ["j 1", "j 2"], "stops after the failed write of seq 2");
    assert_eq!(fx.session.msg_store.next_target(), 1, "not consumed");
}
