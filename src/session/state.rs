use std::time::{Duration, Instant};

const LOGON_TIMEOUT_THRESHOLD: Duration = Duration::from_secs(10);
const LOGOUT_TIMEOUT_THRESHOLD: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub(crate) struct SessionState {
    pub(crate) logon_sent: bool,
    pub(crate) logon_received: bool,
    pub(crate) logout_sent: bool,
    pub(crate) logout_received: bool,
    pub(crate) reset_sent: bool,
    pub(crate) reset_received: bool,
    pub(crate) is_initiator: bool,
    pub(crate) heartbeat_interval: u32,
    pub(crate) last_sent_time: Instant,
    pub(crate) last_received_time: Instant,
    pub(crate) test_request_counter: u32,
}

impl SessionState {
    pub(crate) fn new(heartbeat_int: u32, is_initiator: bool, instant_now: Instant) -> Self {
        Self {
            logon_sent: false,
            logon_received: false,
            logout_sent: false,
            logout_received: false,
            reset_sent: false,
            reset_received: false,
            is_initiator,
            heartbeat_interval: heartbeat_int,
            last_sent_time: instant_now,
            last_received_time: instant_now,
            test_request_counter: 0,
        }
    }

    // True when we haven't sent anything for >= heartbeat_interval seconds.
    pub(crate) fn is_heartbeat_needed(&self, instant_now: Instant) -> bool {
        instant_now.duration_since(self.last_sent_time)
            >= Duration::from_secs(self.heartbeat_interval as u64)
    }

    // True when we haven't received anything for > 1.5x heartbeat_interval.
    // Triggers sending a TestRequest to probe the counterparty.
    pub(crate) fn is_test_request_needed(&self, instant_now: Instant) -> bool {
        let threshold = (self.heartbeat_interval * 3) / 2;
        instant_now.duration_since(self.last_received_time) > Duration::from_secs(threshold as u64)
    }

    // True when no response for > 2x heartbeat_interval AND we've already
    // sent at least 2 test requests. Signals the counterparty is dead.
    pub(crate) fn is_timed_out(&self, instant_now: Instant) -> bool {
        instant_now.duration_since(self.last_received_time)
            > Duration::from_secs(self.heartbeat_interval as u64 * 2)
            && self.test_request_counter > 1
    }

    // True when we sent a logon but haven't received a response within the threshold.
    // Safe to call at any time — returns false once logon_received is set.
    pub(crate) fn is_logon_timed_out(&self, instant_now: Instant) -> bool {
        self.logon_sent
            && !self.logon_received
            && instant_now.duration_since(self.last_sent_time) > LOGON_TIMEOUT_THRESHOLD
    }

    // True when we sent a logout but the counterparty hasn't acknowledged it.
    // Returns false once logout_received is set.
    pub(crate) fn is_logout_timed_out(&self, instant_now: Instant) -> bool {
        self.logout_sent
            && !self.logout_received
            && instant_now.duration_since(self.last_sent_time) > LOGOUT_TIMEOUT_THRESHOLD
    }

    // Whether an inbound message of this MsgType is allowed in the current state.
    // Before logon, only Logon messages are valid. During logout (sent but
    // not received), only Logout, SequenceReset and ResendRequest are accepted.
    pub(crate) fn accepts(&self, msg_type: &str) -> bool {
        if !self.logon_received {
            return matches!(msg_type, "A");
        }
        if self.logout_sent && !self.logout_received {
            // ResendRequest (2): the counterparty may find a gap in OUR messages before
            // confirming our Logout, and we must answer it (spec Vol 2: "This allows the
            // Logout initiator to respond to any ResendRequest message"; "the logout
            // initiator should not send any messages unless requested to do so by the
            // logout acceptor via a ResendRequest"). Rejecting it would log out without
            // ever filling the counterparty's gap.
            return matches!(msg_type, "5" | "4" | "2");
        }
        true
    }

    // Clears connection state: logon/logout/reset flags, the TestRequest counter,
    // and the send/receive timers. Sequence numbers are NOT here — they live in the
    // MessageStore (D2a); Session::reset_session resets both together.
    // Preserves config fields (heartbeat_interval, is_initiator).
    pub(crate) fn reset(&mut self, instant_now: Instant) {
        self.logon_sent = false;
        self.logon_received = false;
        self.logout_sent = false;
        self.logout_received = false;
        self.reset_sent = false;
        self.reset_received = false;
        self.test_request_counter = 0;
        self.last_sent_time = instant_now;
        self.last_received_time = instant_now;
    }
}

#[cfg(test)]
mod session_state_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn make_state(heartbeat_secs: u32) -> (SessionState, Instant) {
        let now = Instant::now();
        let state = SessionState::new(heartbeat_secs, false, now);
        (state, now)
    }

    #[test]
    fn test_new_initial_values() {
        let (state, _) = make_state(30);
        assert!(!state.logon_sent);
        assert!(!state.logon_received);
        assert!(!state.logout_sent);
        assert!(!state.logout_received);
        assert!(!state.reset_sent);
        assert!(!state.reset_received);
        assert!(!state.is_initiator);
        assert_eq!(state.heartbeat_interval, 30);
        assert_eq!(state.test_request_counter, 0);
    }

    #[test]
    fn test_heartbeat_needed_at_interval() {
        let (state, now) = make_state(30);
        assert!(!state.is_heartbeat_needed(now));
        assert!(!state.is_heartbeat_needed(now + Duration::from_secs(29)));
        assert!(state.is_heartbeat_needed(now + Duration::from_secs(30)));
        assert!(state.is_heartbeat_needed(now + Duration::from_secs(31)));
    }

    #[test]
    fn test_test_request_needed_at_1_5x() {
        let (state, now) = make_state(30);
        assert!(!state.is_test_request_needed(now + Duration::from_secs(44)));
        assert!(!state.is_test_request_needed(now + Duration::from_secs(45)));
        assert!(state.is_test_request_needed(now + Duration::from_secs(46)));
    }

    #[test]
    fn test_timed_out_requires_counter_above_1() {
        let (mut state, now) = make_state(30);
        let past_timeout = now + Duration::from_secs(61);

        state.test_request_counter = 0;
        assert!(!state.is_timed_out(past_timeout));

        state.test_request_counter = 1;
        assert!(!state.is_timed_out(past_timeout));

        state.test_request_counter = 2;
        assert!(state.is_timed_out(past_timeout));
    }

    #[test]
    fn test_timed_out_requires_2x_interval() {
        let (mut state, now) = make_state(30);
        state.test_request_counter = 2;

        assert!(!state.is_timed_out(now + Duration::from_secs(59)));
        assert!(!state.is_timed_out(now + Duration::from_secs(60)));
        assert!(state.is_timed_out(now + Duration::from_secs(61)));
    }

    #[test]
    fn test_logon_timed_out() {
        let (mut state, now) = make_state(30);

        // not timed out if logon not sent
        assert!(!state.is_logon_timed_out(now + Duration::from_secs(11)));

        state.logon_sent = true;
        assert!(!state.is_logon_timed_out(now + Duration::from_secs(9)));
        assert!(!state.is_logon_timed_out(now + Duration::from_secs(10)));
        assert!(state.is_logon_timed_out(now + Duration::from_secs(11)));

        // not timed out once logon received
        state.logon_received = true;
        assert!(!state.is_logon_timed_out(now + Duration::from_secs(11)));
    }

    #[test]
    fn test_logout_timed_out() {
        let (mut state, now) = make_state(30);

        assert!(!state.is_logout_timed_out(now + Duration::from_secs(3)));

        state.logout_sent = true;
        assert!(!state.is_logout_timed_out(now + Duration::from_secs(1)));
        assert!(!state.is_logout_timed_out(now + Duration::from_secs(2)));
        assert!(state.is_logout_timed_out(now + Duration::from_secs(3)));

        state.logout_received = true;
        assert!(!state.is_logout_timed_out(now + Duration::from_secs(3)));
    }

    #[test]
    fn test_accepts_before_logon() {
        let (state, _) = make_state(30);
        assert!(state.accepts("A"));
        assert!(!state.accepts("0"));
        assert!(!state.accepts("D"));
    }

    #[test]
    fn test_accepts_after_logon() {
        let (mut state, _) = make_state(30);
        state.logon_received = true;
        assert!(state.accepts("A"));
        assert!(state.accepts("0"));
        assert!(state.accepts("D"));
        assert!(state.accepts("5"));
    }

    #[test]
    fn test_accepts_during_logout() {
        let (mut state, _) = make_state(30);
        state.logon_received = true;
        state.logout_sent = true;
        assert!(state.accepts("5"));
        assert!(state.accepts("4"));
        // 9.6: the logout initiator must still answer a ResendRequest (spec Vol 2).
        assert!(state.accepts("2"));
        assert!(!state.accepts("0"));
        assert!(!state.accepts("D"));
    }

    #[test]
    fn test_reset_clears_state_but_preserves_config() {
        let (mut state, now) = make_state(30);

        // dirty up the state
        state.logon_sent = true;
        state.logon_received = true;
        state.logout_sent = true;
        state.logout_received = true;
        state.reset_sent = true;
        state.reset_received = true;
        state.test_request_counter = 5;

        let reset_time = now + Duration::from_secs(100);
        state.reset(reset_time);

        assert!(!state.logon_sent);
        assert!(!state.logon_received);
        assert!(!state.logout_sent);
        assert!(!state.logout_received);
        assert!(!state.reset_sent);
        assert!(!state.reset_received);
        assert_eq!(state.test_request_counter, 0);
        assert_eq!(state.last_sent_time, reset_time);
        assert_eq!(state.last_received_time, reset_time);

        // config fields preserved
        assert_eq!(state.heartbeat_interval, 30);
        assert!(!state.is_initiator);
    }

    #[test]
    fn test_reset_preserves_initiator_flag() {
        let now = Instant::now();
        let mut state = SessionState::new(30, true, now);
        assert!(state.is_initiator);

        state.reset(now + Duration::from_secs(10));
        assert!(state.is_initiator);
    }
}
