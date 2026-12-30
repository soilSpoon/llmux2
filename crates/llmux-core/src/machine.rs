//! Explicit state machine for one request's attempt loop.
//!
//! `State::step` is pure: it maps (state, event) to the next state plus the
//! effect the driver in `Executor::execute` must perform. The TLA+ model in
//! `tla/RequestPath.tla` mirrors these transitions.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Choosing the next deployment candidate.
    Select,
    /// Waiting for a permit on the selected deployment.
    Admit,
    /// Building the upstream request.
    Build,
    /// Rechecking the permit after the build (credentials may have changed cooldown).
    Gate,
    /// Sending upstream.
    Send,
    /// Waiting for a credential refresh.
    Refresh,
    /// A response was committed; no further attempt may start.
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Built {
    Unsupported,
    /// The build failed because the credential has no usable material; one
    /// refresh may recover it before the candidate is given up. `initializing`
    /// says the source has not signed in yet, so the refresh only starts it
    /// and does not spend that one re-read: a credential held until its first
    /// request still owes its rotation to an upstream refusal.
    Auth {
        initializing: bool,
    },
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Success,
    Refreshable {
        can_refresh: bool,
    },
    /// The upstream refused the client version (HTTP 426): the leg's tracker
    /// is re-read once, then the request is sent again with the new value.
    /// No tracker, a failed re-read or a second refusal parks the leg.
    StaleClientVersion,
    AuthFatal,
    Limited {
        fallback: bool,
    },
    QuotaExhausted {
        fallback: bool,
    },
    /// The credential works but the provider does not provision this
    /// deployment: park it until reload and try the next candidate.
    NotProvisioned,
    ModelNotFound,
    Transient,
    Fatal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Ineligible,
    Cooling,
    DeadlinePassed,
    Eligible,
    Admit { permit: bool },
    Built(Built),
    Gate { permit: bool },
    Result(Outcome),
    Refreshed(bool),
}

/// What the driver must do next. One variant per driver step: the driver
/// never has to ask which phase it is in to run an effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    /// Take or check the permit before the request is built.
    Admit,
    Build,
    /// Re-check the permit after the build: a park or cooldown that landed
    /// meanwhile recalls the earlier one.
    Gate,
    Send,
    Refresh,
    Skip {
        unavailable: bool,
    },
    Incompatible,
    StopGroups,
    FailTimeout,
    Apply {
        outcome: Outcome,
        stop_groups: bool,
    },
    Respond,
    Abort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub phase: Phase,
    pub attempts: u32,
    pub max_attempts: u32,
    /// One credential refresh per candidate: a dead key is re-read once.
    pub credential_refreshed: bool,
    /// One version-tracker refresh per candidate: a refused lane value is
    /// re-read once. The two are budgeted separately so a credential refresh
    /// already spent on the build cannot silence a later version refusal, nor
    /// the reverse.
    pub version_refreshed: bool,
    /// The refresh came from a build-time auth failure: a successful refresh
    /// rebuilds before re-admission so a credential that stays dead is never
    /// charged a second admission.
    pub refresh_for_build: bool,
    /// The refresh came from a client-version refusal: it re-reads the
    /// version tracker instead of the credential, and a failed re-read parks
    /// the leg rather than disabling the credential.
    pub refresh_for_version: bool,
}

impl State {
    pub fn new(max_attempts: u32) -> Self {
        Self {
            phase: Phase::Select,
            attempts: 0,
            max_attempts,
            credential_refreshed: false,
            version_refreshed: false,
            refresh_for_build: false,
            refresh_for_version: false,
        }
    }

    /// Starts a new deployment candidate.
    pub fn select(&mut self) {
        self.phase = Phase::Select;
        self.credential_refreshed = false;
        self.version_refreshed = false;
        self.refresh_for_build = false;
        self.refresh_for_version = false;
    }

    fn exhausted(&self) -> bool {
        self.attempts >= self.max_attempts
    }

    /// The transition table: one block per phase, one row per event the
    /// phase accepts. Every other event of that phase is listed in its last
    /// row as invalid, so adding an `Event` variant without deciding where
    /// it belongs fails to compile instead of panicking at runtime.
    pub fn step(&mut self, event: Event) -> Effect {
        use Event as E;
        use Phase as P;
        match self.phase {
            P::Select => match event {
                _ if self.exhausted() => Effect::StopGroups,
                E::Ineligible => Effect::Skip { unavailable: false },
                E::Cooling => Effect::Skip { unavailable: true },
                E::DeadlinePassed => Effect::FailTimeout,
                E::Eligible => self.go(P::Admit, Effect::Admit),
                E::Admit { .. } | E::Built(_) | E::Gate { .. } | E::Result(_) | E::Refreshed(_) => {
                    invalid(P::Select, event)
                }
            },
            P::Admit => match event {
                _ if self.exhausted() => Effect::StopGroups,
                E::Admit { permit: false } => Effect::Skip { unavailable: true },
                E::Admit { permit: true } => self.go(P::Build, Effect::Build),
                E::Ineligible
                | E::Cooling
                | E::DeadlinePassed
                | E::Eligible
                | E::Built(_)
                | E::Gate { .. }
                | E::Result(_)
                | E::Refreshed(_) => invalid(P::Admit, event),
            },
            P::Build => match event {
                E::Built(Built::Unsupported) => Effect::Incompatible,
                // No usable credential material: one refresh may recover it
                // before the candidate is given up. A source that has not
                // signed in yet spends no allowance here: starting it is not
                // a re-read, so an upstream refusal still buys one rotation.
                E::Built(Built::Auth { initializing }) if !self.credential_refreshed => {
                    self.credential_refreshed = !initializing;
                    self.refresh_for_build = true;
                    self.refresh_for_version = false;
                    self.go(P::Refresh, Effect::Refresh)
                }
                E::Built(Built::Auth { .. }) => Effect::Apply {
                    outcome: Outcome::AuthFatal,
                    stop_groups: false,
                },
                E::Built(Built::Other) => self.go(P::Gate, Effect::Gate),
                E::Ineligible
                | E::Cooling
                | E::DeadlinePassed
                | E::Eligible
                | E::Admit { .. }
                | E::Gate { .. }
                | E::Result(_)
                | E::Refreshed(_) => invalid(P::Build, event),
            },
            P::Gate => match event {
                E::Gate { permit: false } => Effect::Skip { unavailable: true },
                E::Gate { permit: true } => {
                    self.attempts += 1;
                    self.go(P::Send, Effect::Send)
                }
                E::Ineligible
                | E::Cooling
                | E::DeadlinePassed
                | E::Eligible
                | E::Admit { .. }
                | E::Built(_)
                | E::Result(_)
                | E::Refreshed(_) => invalid(P::Gate, event),
            },
            P::Send => match event {
                E::Result(Outcome::Success) => self.go(P::Done, Effect::Respond),
                E::Result(Outcome::StaleClientVersion) if !self.version_refreshed => {
                    self.version_refreshed = true;
                    self.refresh_for_build = false;
                    self.refresh_for_version = true;
                    self.go(P::Refresh, Effect::Refresh)
                }
                E::Result(Outcome::StaleClientVersion) => Effect::Apply {
                    outcome: Outcome::NotProvisioned,
                    stop_groups: false,
                },
                E::Result(Outcome::Refreshable { can_refresh: true })
                    if !self.credential_refreshed =>
                {
                    self.credential_refreshed = true;
                    self.refresh_for_build = false;
                    self.refresh_for_version = false;
                    self.go(P::Refresh, Effect::Refresh)
                }
                E::Result(Outcome::Refreshable { .. }) => Effect::Apply {
                    outcome: Outcome::AuthFatal,
                    stop_groups: false,
                },
                E::Result(Outcome::Fatal) => Effect::Abort,
                E::Result(
                    outcome @ (Outcome::Limited { fallback: false }
                    | Outcome::QuotaExhausted { fallback: false }),
                ) => Effect::Apply {
                    outcome,
                    stop_groups: true,
                },
                E::Result(outcome) => Effect::Apply {
                    outcome,
                    stop_groups: false,
                },
                E::Ineligible
                | E::Cooling
                | E::DeadlinePassed
                | E::Eligible
                | E::Admit { .. }
                | E::Built(_)
                | E::Gate { .. }
                | E::Refreshed(_) => invalid(P::Send, event),
            },
            P::Refresh => match event {
                // The attempts cap binds here as it does at `Select` and
                // `Admit`: a refresh that used the last attempt to get
                // here must not start another build, admission or send.
                E::Refreshed(true) if self.exhausted() => Effect::StopGroups,
                // A build-time refresh rebuilds first: the gate re-admits the
                // deployment against the current quota report only once the
                // refreshed credential can actually build a request. A
                // version refresh rebuilds for the same reason and one more:
                // the tracked value is stamped into the request at build, so
                // a retry without a rebuild sends the refused header again.
                E::Refreshed(true) if self.refresh_for_build || self.refresh_for_version => {
                    self.go(P::Build, Effect::Build)
                }
                E::Refreshed(true) => self.go(P::Admit, Effect::Admit),
                E::Refreshed(false) => Effect::Apply {
                    // A version tracker that cannot be re-read says nothing about
                    // the credential: the leg parks, the key stays enabled.
                    outcome: if self.refresh_for_version {
                        Outcome::NotProvisioned
                    } else {
                        Outcome::AuthFatal
                    },
                    stop_groups: false,
                },
                E::Ineligible
                | E::Cooling
                | E::DeadlinePassed
                | E::Eligible
                | E::Admit { .. }
                | E::Built(_)
                | E::Gate { .. }
                | E::Result(_) => invalid(P::Refresh, event),
            },
            P::Done => invalid(P::Done, event),
        }
    }

    fn go(&mut self, phase: Phase, effect: Effect) -> Effect {
        self.phase = phase;
        effect
    }
}

fn invalid(phase: Phase, event: Event) -> ! {
    unreachable!("invalid transition {phase:?} on {event:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use Effect as F;
    use Event as E;
    use Phase as P;

    fn at(phase: Phase, attempts: u32, refreshed: bool) -> State {
        State {
            phase,
            attempts,
            max_attempts: 3,
            credential_refreshed: refreshed,
            version_refreshed: refreshed,
            refresh_for_build: false,
            refresh_for_version: false,
        }
    }

    #[test]
    fn transition_table_covers_every_documented_edge() {
        let lim = |fallback| Outcome::Limited { fallback };
        let table: Vec<(State, Event, Effect, Phase, u32)> = vec![
            (
                at(P::Select, 3, false),
                E::Eligible,
                F::StopGroups,
                P::Select,
                3,
            ),
            (
                at(P::Select, 0, false),
                E::Ineligible,
                F::Skip { unavailable: false },
                P::Select,
                0,
            ),
            (
                at(P::Select, 0, false),
                E::Cooling,
                F::Skip { unavailable: true },
                P::Select,
                0,
            ),
            (
                at(P::Select, 0, false),
                E::DeadlinePassed,
                F::FailTimeout,
                P::Select,
                0,
            ),
            (at(P::Select, 2, false), E::Eligible, F::Admit, P::Admit, 2),
            (
                at(P::Admit, 3, true),
                E::Admit { permit: true },
                F::StopGroups,
                P::Admit,
                3,
            ),
            (
                at(P::Admit, 0, false),
                E::Admit { permit: false },
                F::Skip { unavailable: true },
                P::Admit,
                0,
            ),
            (
                at(P::Admit, 0, false),
                E::Admit { permit: true },
                F::Build,
                P::Build,
                0,
            ),
            (
                at(P::Build, 0, false),
                E::Built(Built::Unsupported),
                F::Incompatible,
                P::Build,
                0,
            ),
            (
                at(P::Build, 0, false),
                E::Built(Built::Auth {
                    initializing: false,
                }),
                F::Refresh,
                P::Refresh,
                0,
            ),
            (
                at(P::Build, 0, true),
                E::Built(Built::Auth {
                    initializing: false,
                }),
                F::Apply {
                    outcome: Outcome::AuthFatal,
                    stop_groups: false,
                },
                P::Build,
                0,
            ),
            (
                at(P::Build, 0, false),
                E::Built(Built::Auth { initializing: true }),
                F::Refresh,
                P::Refresh,
                0,
            ),
            (
                at(P::Build, 0, false),
                E::Built(Built::Other),
                F::Gate,
                P::Gate,
                0,
            ),
            (
                at(P::Gate, 0, false),
                E::Gate { permit: false },
                F::Skip { unavailable: true },
                P::Gate,
                0,
            ),
            (
                at(P::Gate, 2, false),
                E::Gate { permit: true },
                F::Send,
                P::Send,
                3,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::Success),
                F::Respond,
                P::Done,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::Refreshable { can_refresh: true }),
                F::Refresh,
                P::Refresh,
                1,
            ),
            (
                at(P::Send, 2, true),
                E::Result(Outcome::Refreshable { can_refresh: true }),
                F::Apply {
                    outcome: Outcome::AuthFatal,
                    stop_groups: false,
                },
                P::Send,
                2,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::Refreshable { can_refresh: false }),
                F::Apply {
                    outcome: Outcome::AuthFatal,
                    stop_groups: false,
                },
                P::Send,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::Fatal),
                F::Abort,
                P::Send,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(lim(false)),
                F::Apply {
                    outcome: lim(false),
                    stop_groups: true,
                },
                P::Send,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(lim(true)),
                F::Apply {
                    outcome: lim(true),
                    stop_groups: false,
                },
                P::Send,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::QuotaExhausted { fallback: false }),
                F::Apply {
                    outcome: Outcome::QuotaExhausted { fallback: false },
                    stop_groups: true,
                },
                P::Send,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::NotProvisioned),
                F::Apply {
                    outcome: Outcome::NotProvisioned,
                    stop_groups: false,
                },
                P::Send,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::ModelNotFound),
                F::Apply {
                    outcome: Outcome::ModelNotFound,
                    stop_groups: false,
                },
                P::Send,
                1,
            ),
            (
                at(P::Send, 1, false),
                E::Result(Outcome::Transient),
                F::Apply {
                    outcome: Outcome::Transient,
                    stop_groups: false,
                },
                P::Send,
                1,
            ),
            (
                at(P::Refresh, 1, true),
                E::Refreshed(true),
                F::Admit,
                P::Admit,
                1,
            ),
            (
                State {
                    refresh_for_build: true,
                    ..at(P::Refresh, 1, true)
                },
                E::Refreshed(true),
                F::Build,
                P::Build,
                1,
            ),
            // The attempts cap also binds a refresh: with the budget spent, a
            // successful refresh must not start another build, admission or
            // send.
            (
                State {
                    max_attempts: 1,
                    refresh_for_version: true,
                    ..at(P::Refresh, 1, false)
                },
                E::Refreshed(true),
                F::StopGroups,
                P::Refresh,
                1,
            ),
            (
                State {
                    max_attempts: 1,
                    refresh_for_build: true,
                    ..at(P::Refresh, 1, false)
                },
                E::Refreshed(true),
                F::StopGroups,
                P::Refresh,
                1,
            ),
            (
                State {
                    max_attempts: 1,
                    ..at(P::Refresh, 1, true)
                },
                E::Refreshed(true),
                F::StopGroups,
                P::Refresh,
                1,
            ),
            // A refresh that still has an attempt left goes on as before.
            (
                State {
                    refresh_for_version: true,
                    ..at(P::Refresh, 1, false)
                },
                E::Refreshed(true),
                F::Build,
                P::Build,
                1,
            ),
            (
                at(P::Refresh, 1, true),
                E::Refreshed(false),
                F::Apply {
                    outcome: Outcome::AuthFatal,
                    stop_groups: false,
                },
                P::Refresh,
                1,
            ),
            // The two refresh budgets are separate: a credential refresh
            // already spent does not silence a later version refusal ...
            (
                State {
                    credential_refreshed: true,
                    ..at(P::Send, 1, false)
                },
                E::Result(Outcome::StaleClientVersion),
                F::Refresh,
                P::Refresh,
                1,
            ),
            // ... and a version refresh already spent does not silence a
            // later refreshable credential error.
            (
                State {
                    version_refreshed: true,
                    ..at(P::Send, 1, false)
                },
                E::Result(Outcome::Refreshable { can_refresh: true }),
                F::Refresh,
                P::Refresh,
                1,
            ),
            // A refreshed version value reaches upstream only through a
            // rebuilt request.
            (
                State {
                    refresh_for_version: true,
                    ..at(P::Refresh, 1, false)
                },
                E::Refreshed(true),
                F::Build,
                P::Build,
                1,
            ),
            (
                State {
                    refresh_for_version: true,
                    ..at(P::Refresh, 1, false)
                },
                E::Refreshed(false),
                F::Apply {
                    outcome: Outcome::NotProvisioned,
                    stop_groups: false,
                },
                P::Refresh,
                1,
            ),
        ];
        for (mut state, event, effect, phase, attempts) in table {
            let before = state;
            assert_eq!(state.step(event), effect, "{before:?} on {event:?}");
            assert_eq!(
                (state.phase, state.attempts),
                (phase, attempts),
                "{before:?} on {event:?}"
            );
        }
    }

    /// A credential the config held back has no material when its first
    /// request builds. The refresh that follows only starts it, so it must
    /// not spend the candidate's one re-read: the upstream's refusal of the
    /// loaded key still buys one rotation.
    #[test]
    fn a_lazy_start_does_not_spend_the_one_rotation() {
        let mut state = State::new(3);
        state.step(E::Eligible);
        state.step(E::Admit { permit: true });
        assert_eq!(
            state.step(E::Built(Built::Auth { initializing: true })),
            F::Refresh
        );
        assert!(
            !state.credential_refreshed,
            "starting the source is not a re-read"
        );
        assert!(state.refresh_for_build);
        // The start landed. The request builds on the saved key and the
        // upstream refuses it as refreshable.
        assert_eq!(state.step(E::Refreshed(true)), F::Build);
        assert!(!state.credential_refreshed);
        state.step(E::Built(Built::Other));
        assert_eq!(state.step(E::Gate { permit: true }), F::Send);
        assert_eq!(
            state.step(E::Result(Outcome::Refreshable { can_refresh: true })),
            F::Refresh
        );
        assert!(
            state.credential_refreshed,
            "the refusal now spends the one re-read"
        );
    }

    #[test]
    fn attempts_never_exceed_the_cap_and_none_starts_after_done() {
        let mut state = State::new(2);
        for _ in 0..5 {
            state.select();
            if state.step(E::Eligible) == F::StopGroups {
                break;
            }
            state.step(E::Admit { permit: true });
            state.step(E::Built(Built::Other));
            assert_eq!(state.step(E::Gate { permit: true }), F::Send);
            state.step(E::Result(Outcome::Transient));
        }
        assert_eq!(state.attempts, 2);
    }

    /// With one attempt allowed, a client-version refusal on the only send
    /// spends the budget. The refresh that follows may succeed, but it must
    /// not start a second send: the machine stops the group loop as it does
    /// at `Select` and `Admit` when the budget is already spent.
    #[test]
    fn a_spent_attempt_budget_stops_a_version_refresh_instead_of_resending() {
        let mut state = State::new(1);
        assert_eq!(state.step(E::Eligible), F::Admit);
        state.step(E::Admit { permit: true });
        state.step(E::Built(Built::Other));
        assert_eq!(state.step(E::Gate { permit: true }), F::Send);
        assert_eq!(
            state.step(E::Result(Outcome::StaleClientVersion)),
            F::Refresh
        );
        assert_eq!(
            state.step(E::Refreshed(true)),
            F::StopGroups,
            "a successful refresh must not lead to a second upstream send"
        );
        assert_eq!((state.phase, state.attempts), (P::Refresh, 1));
    }

    #[test]
    #[should_panic(expected = "invalid transition")]
    fn done_accepts_no_further_events() {
        at(P::Done, 1, false).step(E::Eligible);
    }
}
