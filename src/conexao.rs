//! Pure diagnostic and retry state for direct WebRTC connections.
//!
//! No clock, threads, sockets or UI live here: the caller supplies the
//! observed event and the `Instant` it happened, then asks `poll` (automatic
//! schedule) or `manual_retry` (user action) what to start next. ICE failures
//! after authenticated SDP are initial before the first delivered frame and
//! reconnection after it. Waiting without a transmitter and errors before
//! authenticated SDP never become ICE failures. The first delivered frame
//! establishes the session and resets the backoff.

use std::time::{Duration, Instant};

/// Backoff after failed attempt `attempt` (1-based).
///
/// Same shape as `viewer::internet_reconnect_delay`: 2/4/8/16/30 s, then 30 s.
pub(crate) fn retry_delay(attempt: u64) -> Duration {
    let exp = attempt.saturating_sub(1).min(4);
    Duration::from_secs((2u64 << exp).min(30))
}

/// Whether the ICE failure happened before or after the first delivered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// ICE failed after authenticated SDP and before the first delivered frame.
    Initial,
    /// ICE failed after the first delivered frame.
    Reconnection,
}

/// Stable ICE diagnostic code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IceCode {
    /// ICE did not establish a usable candidate pair before timing out/failing.
    Timeout,
}

impl IceCode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "ICE-TIMEOUT",
        }
    }
}

/// Diagnostic consumed by the connection error surface (3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    pub(crate) kind: FailureKind,
    pub(crate) code: IceCode,
    /// User-facing pt-BR reason for the network limitation.
    pub(crate) reason: &'static str,
    /// Failed attempt in this streak (1-based, saturating).
    pub(crate) attempt: u64,
}

/// Outcome observed by the connection state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// No transmitter available: keep waiting, without an error.
    NoTransmitter,
    /// Transient error before authenticated SDP (not an ICE failure).
    BeforeSdp,
    /// ICE failed after authenticated SDP; flags describe IPv6 availability.
    IceFailed { local_v6: bool, remote_v6: bool },
    /// First frame reached the viewer slot: establishes the session, resets backoff.
    FirstFrame,
}

/// ICE failure plus its scheduled automatic retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScheduledRetry {
    pub(crate) diagnostic: Diagnostic,
    pub(crate) delay: Duration,
    pub(crate) next_at: Instant,
}

/// Observable state consumed by the connection loop and UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    /// Waiting without a transmitter; no error and no retry scheduled.
    NoTransmitter,
    /// Signaling error before authenticated SDP; not an ICE failure.
    BeforeSdp,
    /// One attempt is in progress; no parallel attempt may start.
    Trying { attempt: u64 },
    /// ICE failure diagnostic with an automatic retry scheduled.
    Retrying(ScheduledRetry),
    /// First frame delivered; session established, backoff reset.
    Established,
}

/// What the caller should do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryAction {
    None,
    Start { attempt: u64 },
}

/// Pure state machine for direct-connection diagnostics and retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Connection {
    state: State,
    established: bool,
    /// Failed attempts in the current streak; reset by `FirstFrame`.
    failures: u64,
    /// Last ICE failure diagnostic, preserved while the next attempt is
    /// `Trying` until a first frame, absence of transmitter or pre-SDP
    /// transition clears it.
    last_diagnostic: Option<Diagnostic>,
}

impl Default for Connection {
    fn default() -> Self {
        Self::new()
    }
}

impl Connection {
    /// Starts attempt 1 in progress.
    pub(crate) fn new() -> Self {
        Self {
            state: State::Trying { attempt: 1 },
            established: false,
            failures: 0,
            last_diagnostic: None,
        }
    }

    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    /// Last ICE failure diagnostic. While `Retrying` it belongs to the
    /// scheduled retry; while `Trying` it is the failed attempt that started
    /// this active attempt, kept visible until `FirstFrame` (session reset),
    /// `NoTransmitter` (absence clears the error) or a pre-SDP transition.
    pub(crate) fn diagnostic(&self) -> Option<&Diagnostic> {
        match &self.state {
            State::Retrying(retry) => Some(&retry.diagnostic),
            _ => self.last_diagnostic.as_ref(),
        }
    }

    /// Applies an observed event at `now`.
    pub(crate) fn observe(&mut self, event: Event, now: Instant) {
        match event {
            Event::NoTransmitter => {
                self.state = State::NoTransmitter;
                self.last_diagnostic = None;
            }
            Event::BeforeSdp => {
                self.state = State::BeforeSdp;
                self.last_diagnostic = None;
            }
            Event::FirstFrame => {
                self.established = true;
                self.failures = 0;
                self.state = State::Established;
                self.last_diagnostic = None;
            }
            Event::IceFailed {
                local_v6,
                remote_v6,
            } => {
                self.failures = self.failures.saturating_add(1);
                let diagnostic = Diagnostic {
                    kind: if self.established {
                        FailureKind::Reconnection
                    } else {
                        FailureKind::Initial
                    },
                    code: IceCode::Timeout,
                    reason: ice_reason(local_v6, remote_v6),
                    attempt: self.failures,
                };
                let delay = retry_delay(self.failures);
                self.last_diagnostic = Some(diagnostic.clone());
                self.state = State::Retrying(ScheduledRetry {
                    diagnostic,
                    delay,
                    next_at: now + delay,
                });
            }
        }
    }

    /// Marks a new attempt as in progress after a non-ICE wait (waiting for a
    /// transmitter or a signaling error before authenticated SDP). Never
    /// consumes an ICE failure and is a no-op while an attempt is already
    /// active or a scheduled retry owns the next start.
    pub(crate) fn begin_attempt(&mut self) -> RetryAction {
        match self.state {
            State::Trying { .. } | State::Retrying(_) => RetryAction::None,
            State::NoTransmitter | State::BeforeSdp | State::Established => {
                let attempt = self.failures.saturating_add(1);
                self.state = State::Trying { attempt };
                RetryAction::Start { attempt }
            }
        }
    }

    /// Automatic schedule: starts the retry once `now` reaches its deadline.
    pub(crate) fn poll(&mut self, now: Instant) -> RetryAction {
        let due = matches!(
            &self.state,
            State::Retrying(retry) if now >= retry.next_at
        );
        if due {
            self.start_retry()
        } else {
            RetryAction::None
        }
    }

    /// Manual action: advances the pending retry immediately, once.
    ///
    /// Idempotent while an attempt is active: repeated calls return `None`
    /// until another ICE failure schedules a new retry.
    pub(crate) fn manual_retry(&mut self) -> RetryAction {
        if matches!(&self.state, State::Retrying(_)) {
            self.start_retry()
        } else {
            RetryAction::None
        }
    }

    fn start_retry(&mut self) -> RetryAction {
        let State::Retrying(retry) = &self.state else {
            return RetryAction::None;
        };
        let attempt = retry.diagnostic.attempt.saturating_add(1);
        self.state = State::Trying { attempt };
        RetryAction::Start { attempt }
    }
}

/// pt-BR reason matching the IPv6 candidate availability flags (same wording as viewer).
///
/// IPv6 candidates are only an indication: ICE does not distinguish CGNAT, a
/// firewall or a restrictive NAT, so all three remain possible causes whenever
/// the direct route fails.
pub(crate) fn ice_reason(local_v6: bool, remote_v6: bool) -> &'static str {
    match (local_v6, remote_v6) {
        (true, true) => {
            "A conexão direta entre as duas redes foi bloqueada (firewall do Windows, antivírus, firewall IPv6 do roteador, CGNAT ou NAT restritivo, mesmo com candidatos IPv6 nos dois lados). Confira o firewall nos dois PCs."
        }
        (false, true) => {
            "Seu PC/roteador está sem IPv6 (quem transmite tem), e a conexão direta por IPv4 foi bloqueada (CGNAT, firewall ou NAT restritivo da operadora). Ative o IPv6 no seu roteador."
        }
        (true, false) => {
            "Quem transmite está sem IPv6 (seu PC tem), e a conexão direta por IPv4 foi bloqueada (CGNAT, firewall ou NAT restritivo da rede de quem transmite). Quem transmite precisa ativar o IPv6 no roteador."
        }
        (false, false) => {
            "Nenhum dos dois lados tem IPv6, e a conexão direta por IPv4 foi bloqueada (CGNAT, firewall ou NAT restritivo). Os dois lados precisam ativar o IPv6 no roteador."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn retrying(connection: &Connection) -> &ScheduledRetry {
        match connection.state() {
            State::Retrying(retry) => retry,
            other => panic!("expected Retrying, got {other:?}"),
        }
    }

    #[test]
    fn initial_state_is_attempt_one_in_progress() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        assert_eq!(connection.state(), &State::Trying { attempt: 1 });
        assert_eq!(connection.diagnostic(), None);
        assert_eq!(connection.poll(t0 + secs(60)), RetryAction::None);
        assert_eq!(connection.manual_retry(), RetryAction::None);
    }

    #[test]
    fn backoff_steps_follow_2_4_8_16_30_and_saturate() {
        assert_eq!(retry_delay(0), secs(2));
        assert_eq!(retry_delay(1), secs(2));
        assert_eq!(retry_delay(2), secs(4));
        assert_eq!(retry_delay(3), secs(8));
        assert_eq!(retry_delay(4), secs(16));
        assert_eq!(retry_delay(5), secs(30));
        assert_eq!(retry_delay(6), secs(30));
        assert_eq!(retry_delay(1_024), secs(30));
        assert_eq!(retry_delay(u64::MAX), secs(30));
    }

    #[test]
    fn initial_ice_failure_before_frame_has_diagnostic_and_schedules_2s() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        connection.observe(
            Event::IceFailed {
                local_v6: false,
                remote_v6: false,
            },
            t0,
        );
        let retry = retrying(&connection);
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert_eq!(retry.diagnostic.code, IceCode::Timeout);
        assert_eq!(retry.diagnostic.code.as_str(), "ICE-TIMEOUT");
        assert_eq!(retry.diagnostic.attempt, 1);
        assert!(
            retry
                .diagnostic
                .reason
                .contains("Nenhum dos dois lados tem IPv6")
        );
        assert!(retry.diagnostic.reason.contains("CGNAT"));
        assert_eq!(retry.delay, secs(2));
        assert_eq!(retry.next_at, t0 + secs(2));
        assert_eq!(connection.diagnostic(), Some(&retry.diagnostic));
        assert_eq!(
            connection.poll(t0 + Duration::from_millis(1_999)),
            RetryAction::None
        );
    }

    #[test]
    fn automatic_retry_starts_once_at_deadline_without_parallel_attempt() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        let failed = Event::IceFailed {
            local_v6: false,
            remote_v6: false,
        };
        connection.observe(failed, t0);
        assert_eq!(
            connection.poll(t0 + secs(2)),
            RetryAction::Start { attempt: 2 }
        );
        assert_eq!(connection.state(), &State::Trying { attempt: 2 });
        for at in [secs(2), secs(3), secs(100)] {
            assert_eq!(connection.poll(t0 + at), RetryAction::None);
            assert_eq!(connection.manual_retry(), RetryAction::None);
        }
        assert_eq!(connection.state(), &State::Trying { attempt: 2 });

        connection.observe(failed, t0 + secs(100));
        let retry = retrying(&connection);
        assert_eq!(retry.diagnostic.attempt, 2);
        assert_eq!(retry.delay, secs(4));
        assert_eq!(retry.next_at, t0 + secs(104));
    }

    #[test]
    fn manual_retry_advances_once_and_is_idempotent_while_active() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        let failed = Event::IceFailed {
            local_v6: true,
            remote_v6: true,
        };
        connection.observe(failed, t0);
        assert_eq!(retrying(&connection).next_at, t0 + secs(2));

        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });
        assert_eq!(connection.state(), &State::Trying { attempt: 2 });
        assert_eq!(connection.manual_retry(), RetryAction::None);
        assert_eq!(connection.poll(t0 + secs(10)), RetryAction::None);
        assert_eq!(connection.state(), &State::Trying { attempt: 2 });

        connection.observe(failed, t0 + secs(10));
        let retry = retrying(&connection);
        assert_eq!(retry.diagnostic.attempt, 2);
        assert_eq!(retry.delay, secs(4));
        assert_eq!(retry.next_at, t0 + secs(14));
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 3 });
        assert_eq!(connection.manual_retry(), RetryAction::None);
        assert_eq!(connection.state(), &State::Trying { attempt: 3 });
    }

    #[test]
    fn manual_retry_is_noop_outside_pending_retry() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        assert_eq!(connection.manual_retry(), RetryAction::None);
        connection.observe(Event::NoTransmitter, t0);
        assert_eq!(connection.manual_retry(), RetryAction::None);
        connection.observe(Event::BeforeSdp, t0);
        assert_eq!(connection.manual_retry(), RetryAction::None);
        connection.observe(Event::FirstFrame, t0);
        assert_eq!(connection.manual_retry(), RetryAction::None);
    }

    #[test]
    fn attempts_and_delays_grow_until_30s_cap() {
        let t0 = Instant::now();
        let mut now = t0;
        let mut connection = Connection::new();
        let expected = [
            (1u64, 2u64),
            (2, 4),
            (3, 8),
            (4, 16),
            (5, 30),
            (6, 30),
            (7, 30),
        ];
        for (attempt, delay_s) in expected {
            connection.observe(
                Event::IceFailed {
                    local_v6: false,
                    remote_v6: false,
                },
                now,
            );
            let retry = retrying(&connection);
            assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
            assert_eq!(retry.diagnostic.code.as_str(), "ICE-TIMEOUT");
            assert_eq!(retry.diagnostic.attempt, attempt);
            assert_eq!(retry.delay, secs(delay_s));
            assert_eq!(retry.next_at, now + secs(delay_s));
            if attempt < 7 {
                assert_eq!(
                    connection.manual_retry(),
                    RetryAction::Start {
                        attempt: attempt + 1
                    }
                );
            }
            now += secs(100);
        }
    }

    #[test]
    fn first_frame_establishes_session_and_resets_backoff_after_cap() {
        let t0 = Instant::now();
        let mut now = t0;
        let mut connection = Connection::new();
        let failed = Event::IceFailed {
            local_v6: false,
            remote_v6: false,
        };
        for _ in 0..5 {
            connection.observe(failed, now);
            assert!(matches!(
                connection.manual_retry(),
                RetryAction::Start { .. }
            ));
            now += secs(1);
        }
        connection.observe(failed, now);
        assert_eq!(retrying(&connection).diagnostic.attempt, 6);
        assert_eq!(retrying(&connection).delay, secs(30));

        let frame_at = now + secs(1);
        connection.observe(Event::FirstFrame, frame_at);
        assert_eq!(connection.state(), &State::Established);
        assert_eq!(connection.diagnostic(), None);
        assert_eq!(connection.poll(frame_at + secs(60)), RetryAction::None);
        assert_eq!(connection.manual_retry(), RetryAction::None);

        let later = frame_at + secs(60);
        connection.observe(failed, later);
        let retry = retrying(&connection);
        assert_eq!(retry.diagnostic.kind, FailureKind::Reconnection);
        assert_eq!(retry.diagnostic.attempt, 1);
        assert_eq!(retry.delay, secs(2));
        assert_eq!(retry.next_at, later + secs(2));

        connection.observe(Event::FirstFrame, later + secs(1));
        assert_eq!(connection.state(), &State::Established);
    }

    #[test]
    fn waiting_without_transmitter_has_no_error_or_attempt_consumption() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        connection.observe(Event::NoTransmitter, t0);
        assert_eq!(connection.state(), &State::NoTransmitter);
        assert_eq!(connection.diagnostic(), None);
        assert_eq!(connection.poll(t0 + secs(30)), RetryAction::None);
        assert_eq!(connection.manual_retry(), RetryAction::None);

        let failed = Event::IceFailed {
            local_v6: false,
            remote_v6: false,
        };
        connection.observe(failed, t0 + secs(30));
        assert_eq!(retrying(&connection).diagnostic.kind, FailureKind::Initial);
        assert_eq!(retrying(&connection).diagnostic.attempt, 1);
        assert_eq!(retrying(&connection).delay, secs(2));

        // Waiting after a failure mid-retry clears the error without consuming a new attempt.
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });
        connection.observe(Event::NoTransmitter, t0 + secs(31));
        assert_eq!(connection.state(), &State::NoTransmitter);
        assert_eq!(connection.diagnostic(), None);
        assert_eq!(connection.poll(t0 + secs(100)), RetryAction::None);
        connection.observe(failed, t0 + secs(100));
        assert_eq!(retrying(&connection).diagnostic.attempt, 2);
        assert_eq!(retrying(&connection).delay, secs(4));
    }

    #[test]
    fn errors_before_authenticated_sdp_are_not_ice_failures() {
        let t0 = Instant::now();
        let mut connection = Connection::new();
        connection.observe(Event::BeforeSdp, t0);
        assert_eq!(connection.state(), &State::BeforeSdp);
        assert_eq!(connection.diagnostic(), None);
        assert_eq!(connection.poll(t0 + secs(60)), RetryAction::None);
        assert_eq!(connection.manual_retry(), RetryAction::None);

        let failed = Event::IceFailed {
            local_v6: true,
            remote_v6: false,
        };
        connection.observe(failed, t0 + secs(1));
        let retry = retrying(&connection);
        assert_eq!(retry.diagnostic.kind, FailureKind::Initial);
        assert_eq!(retry.diagnostic.attempt, 1);
        assert!(
            retry
                .diagnostic
                .reason
                .contains("Quem transmite está sem IPv6")
        );

        // A pre-SDP error between retries also does not consume an attempt.
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });
        connection.observe(Event::BeforeSdp, t0 + secs(2));
        assert_eq!(connection.state(), &State::BeforeSdp);
        assert_eq!(connection.diagnostic(), None);
        connection.observe(failed, t0 + secs(3));
        assert_eq!(retrying(&connection).diagnostic.attempt, 2);

        // After the first frame, a pre-SDP error is still not ICE; next ICE failure is reconnection.
        connection.observe(Event::FirstFrame, t0 + secs(4));
        connection.observe(Event::BeforeSdp, t0 + secs(5));
        assert_eq!(connection.state(), &State::BeforeSdp);
        assert_eq!(connection.diagnostic(), None);
        connection.observe(failed, t0 + secs(6));
        let retry = retrying(&connection);
        assert_eq!(retry.diagnostic.kind, FailureKind::Reconnection);
        assert_eq!(retry.diagnostic.attempt, 1);
    }

    #[test]
    fn ice_code_is_stable_and_reason_covers_ipv6_combinations() {
        let t0 = Instant::now();
        let cases = [
            (true, true, "IPv6 nos dois lados"),
            (false, true, "Seu PC/roteador está sem IPv6"),
            (true, false, "Quem transmite está sem IPv6"),
            (false, false, "Nenhum dos dois lados tem IPv6"),
        ];
        for (local_v6, remote_v6, needle) in cases {
            let mut connection = Connection::new();
            connection.observe(
                Event::IceFailed {
                    local_v6,
                    remote_v6,
                },
                t0,
            );
            let retry = retrying(&connection);
            assert_eq!(retry.diagnostic.code, IceCode::Timeout);
            assert_eq!(retry.diagnostic.code.as_str(), "ICE-TIMEOUT");
            assert!(
                retry.diagnostic.reason.contains(needle),
                "reason {:?} missing {needle:?}",
                retry.diagnostic.reason
            );
            for cause in ["CGNAT", "firewall", "NAT restritivo"] {
                assert!(
                    retry.diagnostic.reason.contains(cause),
                    "reason {:?} missing possible cause {cause:?}",
                    retry.diagnostic.reason
                );
            }
        }
        assert!(ice_reason(true, true).contains("candidatos IPv6 nos dois lados"));
    }

    #[test]
    fn diagnostic_persists_while_next_attempt_is_trying_until_frame_or_absence() {
        let t0 = Instant::now();
        let failed = Event::IceFailed {
            local_v6: false,
            remote_v6: false,
        };
        let mut connection = Connection::new();
        connection.observe(failed, t0);
        assert_eq!(retrying(&connection).diagnostic.attempt, 1);
        // Automatic retry: the failed diagnostic and its attempt stay
        // visible during the new active attempt, with no manual retry.
        assert_eq!(
            connection.poll(t0 + secs(2)),
            RetryAction::Start { attempt: 2 }
        );
        assert_eq!(connection.state(), &State::Trying { attempt: 2 });
        let diag = connection.diagnostic().expect("diagnostic during Trying");
        assert_eq!(diag.kind, FailureKind::Initial);
        assert_eq!(diag.code, IceCode::Timeout);
        assert_eq!(diag.attempt, 1);
        assert!(diag.reason.contains("CGNAT"));
        assert_eq!(connection.manual_retry(), RetryAction::None);
        assert_eq!(connection.poll(t0 + secs(100)), RetryAction::None);
        assert_eq!(connection.begin_attempt(), RetryAction::None);
        assert_eq!(connection.state(), &State::Trying { attempt: 2 });
        assert_eq!(connection.diagnostic().map(|d| d.attempt), Some(1));

        // A second failure replaces the diagnostic and schedules 4s; manual
        // retry brings the state to Trying 3 while keeping the failed attempt 2.
        connection.observe(failed, t0 + secs(100));
        assert_eq!(retrying(&connection).diagnostic.attempt, 2);
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 3 });
        assert_eq!(connection.state(), &State::Trying { attempt: 3 });
        assert_eq!(connection.diagnostic().map(|d| d.attempt), Some(2));
        assert_eq!(connection.manual_retry(), RetryAction::None);

        // First frame resets the diagnostics and the backoff streak.
        connection.observe(Event::FirstFrame, t0 + secs(101));
        assert_eq!(connection.state(), &State::Established);
        assert_eq!(connection.diagnostic(), None);

        // After a reconnection failure, absence of transmitter clears the
        // preserved diagnostic instead of keeping a stale ICE error.
        connection.observe(failed, t0 + secs(200));
        assert_eq!(
            retrying(&connection).diagnostic.kind,
            FailureKind::Reconnection
        );
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });
        assert_eq!(
            connection.diagnostic().map(|d| d.kind),
            Some(FailureKind::Reconnection)
        );
        connection.observe(Event::NoTransmitter, t0 + secs(201));
        assert_eq!(connection.state(), &State::NoTransmitter);
        assert_eq!(connection.diagnostic(), None);
    }

    #[test]
    fn begin_attempt_resumes_waiting_without_consuming_ice_failures() {
        let t0 = Instant::now();
        let failed = Event::IceFailed {
            local_v6: false,
            remote_v6: false,
        };
        let mut connection = Connection::new();
        // Active attempt: repeated begin_attempt is a no-op (no parallelism).
        assert_eq!(connection.begin_attempt(), RetryAction::None);
        assert_eq!(connection.state(), &State::Trying { attempt: 1 });

        connection.observe(Event::NoTransmitter, t0);
        assert_eq!(
            connection.begin_attempt(),
            RetryAction::Start { attempt: 1 }
        );
        assert_eq!(connection.state(), &State::Trying { attempt: 1 });

        // A pending scheduled retry owns its own start: begin_attempt never
        // bypasses the 2/4/8/16/30 schedule or creates a parallel attempt.
        connection.observe(failed, t0);
        assert_eq!(connection.begin_attempt(), RetryAction::None);
        assert!(matches!(connection.state(), State::Retrying(_)));
        assert_eq!(connection.manual_retry(), RetryAction::Start { attempt: 2 });

        // Waiting mid-streak keeps the failure count for the next ICE failure.
        connection.observe(Event::NoTransmitter, t0 + secs(1));
        assert_eq!(
            connection.begin_attempt(),
            RetryAction::Start { attempt: 2 }
        );
        connection.observe(failed, t0 + secs(2));
        let retry = retrying(&connection);
        assert_eq!(retry.diagnostic.attempt, 2);
        assert_eq!(retry.delay, secs(4));
    }
}
