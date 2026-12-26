// Session lifecycle: the timer-driven tick (logon, logout at session end,
// heartbeat escalation), disconnect and the two fatal teardowns, and the
// single reset point.

use super::Session;
use crate::errors::{SendError, StoreError};
use chrono::Utc;
use log::{info, warn};
use std::time::Instant;

impl Session {
    // Timer-driven session lifecycle, called periodically by the event loop.
    // Three phases:
    //   1. Pre-logon: initiator sends Logon if in session time, disconnects on timeout
    //   2. Post-logon, outside schedule: initiates graceful Logout
    //   3. Post-logon, in schedule: heartbeat escalation (heartbeat → test request → disconnect)
    // Same split as receive_message / route_inbound: tick_inner does the work and only
    // `?`-propagates; this wrapper is the one place a failure is handled. Every error
    // out of tick_inner is our own send or store failing → disconnect, no Logout.
    pub(crate) fn tick(&mut self) {
        if let Err(e) = self.tick_inner() {
            self.disconnect_on_send_failure(&e);
        }
    }

    // The tick body. Each state flag (logon_sent, logout_sent, test_request_counter,
    // last_sent_time) is updated on the line AFTER its send's `?`, so a failed send
    // never records a message as sent.
    pub(super) fn tick_inner(&mut self) -> Result<(), SendError> {
        let now = Instant::now();
        if self.responder.is_none() || !self.is_active {
            return Ok(());
        }

        // not logged on — initiator tries to connect, acceptor waits
        if !self.state.logon_received {
            if self.schedule.is_session_time() && self.state.is_initiator && !self.state.logon_sent
            {
                // reset_on_logon for an INITIATOR must happen here, before the Logon
                // goes out at seq 1 — resetting on the inbound response instead would
                // rewind the sender seq we just used. reset_sent then tells
                // send_logon to stamp ResetSeqNumFlag(141=Y) so the peer resets too.
                if self.reset_on_logon {
                    self.reset_session(now)?;
                    self.state.reset_sent = true;
                }
                self.send_logon()?;
                self.state.logon_sent = true;
            } else if self.state.is_logon_timed_out(now) {
                self.disconnect();
            }
            return Ok(());
        }

        // logged on but session time ended — initiate graceful logout
        if !self.schedule.is_session_time() {
            if !self.state.logout_sent {
                self.send_logout(None)?;
                self.state.logout_sent = true;
            } else if self.state.is_logout_timed_out(now) {
                self.disconnect();
            }
            return Ok(());
        }

        // logged on, in session time — heartbeat management
        // HeartBtInt 0 = no heartbeats (as QFJ): skip heartbeat / test request / timeout.
        if self.state.heartbeat_interval == 0 {
            return Ok(());
        }
        if self.state.is_timed_out(now) {
            self.disconnect();
        } else if self.state.is_test_request_needed(now) {
            self.send_test_request("test")?;
            self.state.test_request_counter += 1;
        } else if self.state.is_heartbeat_needed(now) {
            self.send_heartbeat(None)?;
            self.state.last_sent_time = now;
        }
        Ok(())
    }

    /*****************************************************/
    /******** ALL OUTBOUND MESSAGE PROCESSING METHODS *****/
    /*****************************************************/
    // Tears down the connection and resets session to pre-logon state: drops the
    // responder, clears the logon/logout flags, notifies the app (on_logout), and
    // optionally resets sequence numbers. IDEMPOTENT — the whole teardown is gated
    // on the responder still being present, so calling it again on an
    // already-disconnected session is a no-op (on_logout fires exactly once). This
    // matters because several paths can converge on it: the acceptor on EOF/error
    // or a fatal message, tick on a timeout, and handle_logout on graceful logout.
    pub fn disconnect(&mut self) {
        if let Some(ref responder) = self.responder {
            responder.disconnect();
            self.state.logon_sent = false;
            self.state.logon_received = false;
            self.state.logout_sent = false;
            self.state.logout_received = false;
            info!("{} event: Disconnected", self.id);
            // Disjoint-field borrow: &mut self.app alongside &self.id is fine — the
            // compiler sees they don't overlap. No app parameter needed.
            self.app.on_logout(&self.id);
            // Reset goes last — flags and on_logout must fire regardless.
            if self.reset_on_disconnect {
                // Log only: disconnect is the end of every teardown path, so there is
                // no caller left to act on the error.
                if let Err(e) = self.reset_session(Instant::now()) {
                    warn!("{} store reset on disconnect failed: {}", self.id, e);
                }
            }
        }
        self.responder = None;
    }

    // The two session-fatal teardowns. Which one applies depends on whether our
    // outbound side still works:
    //
    // logout_and_disconnect — a PROTOCOL error (bad CompID, seq too low, app vetoed
    // the logon, ...). The store and connection are fine, so tell the counterparty
    // why in a Logout(Text 58), then drop the connection.
    pub(super) fn logout_and_disconnect(&mut self, err_str: &str) {
        warn!("{} fatal session error, logging out: {}", self.id, err_str);
        let _ = self.send_logout(Some(err_str));
        self.disconnect();
    }

    // disconnect_on_send_failure — OUR side failed: the store (persist-then-send, or
    // a seq-number write) or the send path itself. No Logout: it would go through the
    // same failing store (transmit persists before sending), and if it did get out it
    // would hand the counterparty our internal error as Text(58). Just log and drop.
    pub(super) fn disconnect_on_send_failure(&mut self, err: &impl std::fmt::Display) {
        warn!("{} outbound/store failure, disconnecting: {}", self.id, err);
        self.disconnect();
    }

    // The single reset point (the reset_on_* call sites and ResetSeqNumFlag all come
    // here): clears connection state (SessionState) and the store — seq numbers back
    // to 1, sent messages dropped, creation time = now. Two clocks on purpose:
    // `now` (monotonic Instant) drives the heartbeat timers; the store's creation
    // time is wall-clock UTC because 9.11 compares it against the session schedule.
    pub(super) fn reset_session(&mut self, now: Instant) -> Result<(), StoreError> {
        self.state.reset(now);
        self.msg_store.reset(Utc::now())
    }
}
