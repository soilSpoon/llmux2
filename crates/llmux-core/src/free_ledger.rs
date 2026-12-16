//! The free-limit ledger (G6): each known free capacity's cap, reset period
//! and expiry are registered as data; usage is charged against the cap; a
//! leg parks with `quota_90` at 90% of the cap and recovers at the ledger's
//! reset, or after one re-check interval when the ledger has no reset. A 402 without a subscription marker parks with `balance_402` and
//! is re-checked on a timer; a subscription-only 402 is never revived by it.
//!
//! Everything here is a table decision: [`LedgerReset::next_reset`] says when
//! a ledger fills up, [`at_park_threshold`] says when a leg parks, and
//! [`ParkReason::recovery_signal`] says which signal revives which park.
//! Config `disabled = true` is not a park and is never touched.

use llmux_types::{cap_reached, LedgerReset, LedgerUnit, ParkReason};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime},
};

/// What a charged amount means to a ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    /// The amount is in the ledger's unit and was added to `used`.
    Charged,
    /// The ledger does not meter this unit: nothing changed.
    DifferentUnit,
    /// The ledger has no cap to enforce (not published): nothing is counted.
    NoCap,
}

/// One free capacity in force: the registered cap plus what has been used
/// of it in the current window.
#[derive(Debug)]
pub struct Ledger {
    /// Credential id or `[[shared_quotas]]` family this ledger meters.
    pub scope: String,
    pub cap: u64,
    pub unit: LedgerUnit,
    pub reset: LedgerReset,
    /// When the offer stops being free; the ledger does not park on it
    /// (`expired` is the discovery loop's park) but the doctor shows it.
    pub free_until: Option<SystemTime>,
    /// What the account must have for the offer to apply, and whether it
    /// does. An account-level fact on the account's row: never a model
    /// fact. With a requirement and no confirmation the cap is not
    /// enforced (`cap` reads 0, fail closed like an unpublished cap).
    pub account_requirement: Option<String>,
    pub account_eligible: Option<bool>,
    /// Whether the account must check in every day for that day's
    /// allowance; the field on the ledger spec, kept so the state is
    /// recomputed rather than stored.
    daily_checkin_required: bool,
    /// The start of the day (window) the last confirmed check-in belongs
    /// to, as epoch seconds. `None` means not checked in for the current
    /// window. Compared with `window_start` on every read.
    checked_in_window: Mutex<Option<u64>>,
    /// Units consumed in the current window, seeded from the state file's
    /// `used` so a restart does not forget the day's spend.
    used: AtomicU64,
    /// Start of the window `used` belongs to, as epoch seconds. A tick
    /// before which the window's reset falls starts a new window.
    window_start: Mutex<u64>,
    /// How long a leg stays parked when the ledger has no reset to wait
    /// for (`server.ledger_recheck_secs`, 6h by default).
    recheck: Duration,
    /// Whether the file said when the window started. Without it a restart
    /// cannot tell a window that is still open from one that is over.
    window_start_known: bool,
    /// The park slots of the legs this ledger meters, with their ids, as
    /// `(slot, id)`. The slot is the binding's own `budget_parked_until`, so
    /// a park from here is the same park routing, `deployment_available` and
    /// the budget guard all read. Filled once by the executor's build.
    covered: Mutex<Vec<(ParkSlot, String)>>,
    /// The ledger park reason in force for each covered leg, by index into
    /// `covered`: the slot alone says "parked", this says why.
    reasons: Mutex<Vec<Option<ParkReason>>>,
    /// The start of the window in which each covered leg's park was set, as
    /// epoch seconds, by index into `covered`. Only this module reads it;
    /// the state file does not carry it.
    parked_window: Mutex<Vec<Option<u64>>>,
    /// The park end this ledger last set on each covered leg's slot, by
    /// index into `covered`. A reset clears a slot only while it still
    /// holds that value: a longer park another cause set since is not the
    /// ledger's to end.
    parked_until: Mutex<Vec<Option<u64>>>,
    /// Usage of the current clock hour, in the ledger's unit. Not kept in
    /// the state file: an hour of use lost to a restart lets one hour run
    /// over its ceiling, and no more.
    hour_used: AtomicU64,
    /// Start of the clock hour `hour_used` belongs to, as epoch seconds.
    hour_start: Mutex<u64>,
    /// The hourly ceiling in force (`effective_hourly_cap`); `0` turns it
    /// off, as a ledger with no cap does.
    hourly_cap: u64,
}

/// A leg's park slot: epoch nanos of the park's end, 0 for none.
pub type ParkSlot = Arc<AtomicU64>;

/// Whether the account checked in for the ledger's current day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckinState {
    /// The account must check in and has not for this day.
    Required,
    /// The account checked in for this day.
    Confirmed,
}

impl Ledger {
    pub fn new(
        scope: impl Into<String>,
        ledger: &llmux_types::FreeQuotaLedger,
        used: u64,
        recheck: Duration,
    ) -> Self {
        Self::at(scope, ledger, used, recheck, None, None, SystemTime::now())
    }

    /// `window_start` is when the window that `used` belongs to started;
    /// `None` means it is not known and `now` is taken. `checked_in_window`
    /// is the window the account's last confirmed check-in belongs to;
    /// `None` when it has not checked in for the open window.
    pub fn at(
        scope: impl Into<String>,
        ledger: &llmux_types::FreeQuotaLedger,
        used: u64,
        recheck: Duration,
        window_start: Option<u64>,
        checked_in_window: Option<u64>,
        now: SystemTime,
    ) -> Self {
        let window_start_known = window_start.is_some();
        let secs = window_start.unwrap_or_else(|| {
            now.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs())
        });
        // An offer the account is not confirmed to qualify for is not
        // enforced: the requirement is the account's to confirm, and an
        // unconfirmed one is treated like an unpublished cap.
        let qualifies = Self::qualifies(&ledger.account_requirement, ledger.account_eligible);
        Self {
            scope: scope.into(),
            cap: if qualifies { ledger.cap } else { 0 },
            unit: ledger.unit,
            reset: ledger.reset.clone(),
            free_until: ledger.free_until,
            account_requirement: ledger.account_requirement.clone(),
            account_eligible: ledger.account_eligible,
            daily_checkin_required: ledger.daily_checkin_required,
            checked_in_window: Mutex::new(checked_in_window),
            used: AtomicU64::new(used),
            window_start: Mutex::new(secs),
            recheck,
            window_start_known,
            covered: Mutex::new(Vec::new()),
            reasons: Mutex::new(Vec::new()),
            parked_window: Mutex::new(Vec::new()),
            parked_until: Mutex::new(Vec::new()),
            hour_used: AtomicU64::new(0),
            hour_start: Mutex::new(hour_of(now)),
            hourly_cap: if qualifies {
                ledger.effective_hourly_cap()
            } else {
                0
            },
        }
    }

    /// Whether the account is confirmed to qualify for the offer this
    /// ledger meters: no requirement was stated, or the account meets it.
    /// A requirement without a confirmation, or with a refusal, leaves the
    /// account without the offer.
    pub fn account_qualifies(&self) -> bool {
        Self::qualifies(&self.account_requirement, self.account_eligible)
    }

    fn qualifies(requirement: &Option<String>, eligible: Option<bool>) -> bool {
        match (requirement, eligible) {
            (None, _) => true,
            (Some(_), Some(true)) => true,
            (Some(_), _) => false,
        }
    }

    /// The start of the window an instant belongs to, as epoch seconds:
    /// the newest reset at or before it, or the ledger's window start when
    /// there is none (a ledger without a reset has one endless window).
    fn window_of(&self, now: SystemTime, window_started: u64) -> u64 {
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(window_started);
        let mut begin = started;
        while let Some(next) = self.reset.next_reset(begin) {
            if next > now {
                break;
            }
            begin = next;
        }
        window_secs(begin)
    }

    /// Whether the account must still check in for the current window:
    /// the ledger requires a daily check-in, the account qualifies, and no
    /// check-in was confirmed for the window that is open now.
    pub fn needs_checkin(&self) -> bool {
        if !self.daily_checkin_required || self.cap == 0 {
            return false;
        }
        let start = *self
            .window_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        self.checked_in_window
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_none_or(|checked| checked != start)
    }

    /// Confirm the account's check-in for the current window and release
    /// every covered leg parked for the check-in.
    pub fn confirm_checkin(&self) {
        let start = *self
            .window_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *self
            .checked_in_window
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(start);
        self.release_reason(ParkReason::CheckinRequired);
    }

    /// Clear the check-in park of every covered leg, whatever its end.
    fn release_reason(&self, reason: ParkReason) {
        let covered = self.covered.lock().unwrap_or_else(|err| err.into_inner());
        let mut reasons = self.reasons.lock().unwrap_or_else(|err| err.into_inner());
        for ((slot, _), stored) in covered.iter().zip(reasons.iter_mut()) {
            if *stored == Some(reason) {
                slot.store(0, Ordering::Relaxed);
                *stored = None;
            }
        }
    }

    /// Register `slot` as the park slot of leg `id`, metered by this ledger.
    pub fn cover(&self, slot: ParkSlot, id: &str) {
        self.covered
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push((slot, id.to_owned()));
        self.reasons
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(None);
        self.parked_window
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(None);
        self.parked_until
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(None);
    }

    /// The legs this ledger meters, with the ledger park reason in force on
    /// each (after its park has lapsed the reason reads `None`).
    pub fn covered(&self, now: SystemTime) -> Vec<(String, Option<ParkReason>)> {
        let covered = self.covered.lock().unwrap_or_else(|err| err.into_inner());
        let reasons = self.reasons.lock().unwrap_or_else(|err| err.into_inner());
        let now = epoch_nanos(now);
        covered
            .iter()
            .zip(reasons.iter())
            .map(|((slot, id), reason)| {
                let in_force = slot.load(Ordering::Relaxed) > now;
                (id.clone(), reason.filter(|_| in_force))
            })
            .collect()
    }

    /// The ledger park reason in force on leg `id`, if this ledger meters it.
    pub fn reason_on(&self, id: &str, now: SystemTime) -> Option<ParkReason> {
        self.covered(now)
            .into_iter()
            .find(|(other, _)| *other == id)
            .and_then(|(_, reason)| reason)
    }

    /// Park every covered leg until `until` (or until a recovery signal when
    /// `None`) with `reason`, for the window that starts at `window_started`
    /// (epoch seconds). A park already set for longer is kept, with its own
    /// reason and its own window: a shorter park arriving later changes
    /// nothing. Callers that hold the window lock pass the value they read;
    /// this method does not take it.
    pub fn park_all(
        &self,
        reason: ParkReason,
        until: Option<SystemTime>,
        window_started: u64,
    ) -> usize {
        let until = epoch_nanos(llmux_types::park_until(until));
        let covered = self.covered.lock().unwrap_or_else(|err| err.into_inner());
        let mut reasons = self.reasons.lock().unwrap_or_else(|err| err.into_inner());
        let mut parked_window = self
            .parked_window
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let mut parked_until = self
            .parked_until
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        for ((((slot, _), stored), set_in), self_until) in covered
            .iter()
            .zip(reasons.iter_mut())
            .zip(parked_window.iter_mut())
            .zip(parked_until.iter_mut())
        {
            // `fetch_max` returns the previous value; equal means it was
            // already parked until then (or longer, which it keeps).
            if slot.fetch_max(until, Ordering::Relaxed) <= until {
                *stored = Some(reason);
                *set_in = Some(window_started);
            }
            // Whether or not this park landed, it is the ledger's latest
            // word on the leg: the reset compares the slot against it.
            *self_until = Some(until);
        }
        covered.len()
    }

    /// Record `reason` as the park in force on the metered leg `id`, set
    /// at `now` through the leg's own slot (a 402 park), in the window `now`
    /// belongs to. No-op for a leg this ledger does not meter.
    pub fn set_reason(&self, id: &str, reason: ParkReason, now: SystemTime) {
        let window_started = *self
            .window_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let covered = self.covered.lock().unwrap_or_else(|err| err.into_inner());
        let mut reasons = self.reasons.lock().unwrap_or_else(|err| err.into_inner());
        let mut parked_window = self
            .parked_window
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(position) = covered.iter().position(|(_, other)| other == id) {
            reasons[position] = Some(reason);
            parked_window[position] = Some(self.window_of(now, window_started));
        }
    }

    /// Charge `amount` of the ledger's unit and park the covered legs when
    /// that takes usage to 90% of the cap. Returns true when the legs were
    /// parked (by this charge or already). This is the one call a completed
    /// request makes, from the executor or from a stream wrapper holding an
    /// `Arc` to this ledger.
    pub fn charge_and_park(&self, amount: u64, now: SystemTime) -> bool {
        // Taken under the same lock as `tick`, so a reset's "usage starts
        // over" and a charge that reaches the line are ordered. A charge
        // that completes after a reset but before the periodic tick must
        // count in the new window: otherwise a running server carries
        // yesterday's usage into today and parks a request today's usage
        // does not justify. The window moves here, under the same lock, as
        // the tick would move it; a park this charge sets then belongs to
        // the new window, so the first tick leaves it alone.
        let mut window = self
            .window_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let current = self.window_of(now, *window);
        if current != *window {
            self.used.store(0, Ordering::Relaxed);
            *window = current;
        }
        if !matches!(self.charge(self.unit, amount), Charge::Charged) {
            return false;
        }
        // Both ceilings are checked on every charge: one charge can cross
        // both. When both cross, park with the later end's reason.
        let hourly = self.charge_hour(amount, now);
        let quota = self.at_park();
        if !hourly && !quota {
            return false;
        }
        let set_in = self.window_of(now, *window);
        if hourly && quota {
            let hour_until = next_hour(now).or_else(|| now.checked_add(self.recheck));
            let quota_until = self
                .reset
                .next_reset(now)
                .or_else(|| now.checked_add(self.recheck));
            if quota_until > hour_until {
                self.park_all(ParkReason::Quota90, quota_until, set_in);
            } else {
                self.park_all(ParkReason::HourlyCap, hour_until, set_in);
            }
            return true;
        }
        if hourly {
            let until = next_hour(now).or_else(|| now.checked_add(self.recheck));
            self.park_all(ParkReason::HourlyCap, until, set_in);
            return true;
        }
        // With a reset the park lasts until it. A ledger without one has
        // no instant to wait for, so the park lasts one re-check interval,
        // like a balance 402: the legs are let out for an attempt and parked
        // again by the next charge while usage is still at or past 90%.
        let until = self
            .reset
            .next_reset(now)
            .or_else(|| now.checked_add(self.recheck));
        // The window this charge belongs to. Before the first tick after a
        // reset the ledger still points at the window that is over, while a
        // request completing now belongs to the new one: its park is that
        // window's and outlives the tick.
        let set_in = self.window_of(now, *window);
        self.park_all(ParkReason::Quota90, until, set_in);
        true
    }

    /// Re-seed the 90% park after a restart, for a ledger whose `used` is
    /// past the line, for one of three durations.
    ///
    /// - The file says when the window started (`window_start`) and the
    ///   reset that ends it is still ahead: until that reset.
    /// - `window_start` is present and that reset has passed: the window is
    ///   over, so the park lasts one re-check interval and the first tick
    ///   releases it with the usage it zeroes.
    /// - No `window_start` (the usual hand-written row): the window is taken
    ///   as still open, the side that keeps the cap. A ledger with a reset
    ///   parks until the next reset; one without parks for one re-check
    ///   interval.
    pub fn reseed_park(&self, now: SystemTime) {
        let window = self
            .window_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        // The park is recorded in the window the file's usage belongs to:
        // the start that window points at, or the start of the window `now`
        // belongs to when the file has none. The park's end (`until`) is
        // not what classifies it: that is the end of a wait, and the
        // re-check park for an over window exists because of that window's
        // usage.
        let window_started = if self.window_start_known {
            // The window the file's usage belongs to, over or not.
            *window
        } else {
            // No window in the file: the window `now` is in.
            self.window_of(now, *window)
        };
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(window_started);
        let Some(reset) = self.reset.next_reset(if self.window_start_known {
            started
        } else {
            now
        }) else {
            // No reset to wait for: one re-check interval.
            self.park_all(
                ParkReason::Quota90,
                now.checked_add(self.recheck),
                window_started,
            );
            return;
        };
        // When that window is over the park lasts one re-check interval,
        // and the first tick, finding the window's reset passed, releases
        // it because it is recorded in that window.
        let until = if !self.window_start_known {
            // A window that may still be open: hold the cap until the reset.
            Some(reset)
        } else if reset > now {
            // The reset that ends the window is still ahead.
            Some(reset)
        } else {
            // A window that is known to be over cannot be waited for.
            now.checked_add(self.recheck)
        };
        self.park_all(ParkReason::Quota90, until, window_started);
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// Usage of the current clock hour, in the ledger's unit.
    pub fn hour_used(&self) -> u64 {
        self.hour_used.load(Ordering::Relaxed)
    }

    /// The hourly ceiling in force; `0` when none is.
    pub fn hourly_cap(&self) -> u64 {
        self.hourly_cap
    }

    /// Add `amount` to the hour's usage, starting a new hour when the
    /// clock has moved past the one counted. Returns true when the hour's
    /// ceiling is reached, so the covered legs park until the next hour.
    fn charge_hour(&self, amount: u64, now: SystemTime) -> bool {
        if self.hourly_cap == 0 {
            return false;
        }
        let mut start = self
            .hour_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let hour = hour_of(now);
        if hour != *start {
            self.hour_used.store(0, Ordering::Relaxed);
            *start = hour;
        }
        self.hour_used.fetch_add(amount, Ordering::Relaxed);
        cap_reached(self.hourly_cap, self.hour_used())
    }

    /// Start a new hour when the clock has moved, and release every
    /// `hourly_cap` park set in an hour that is over. Returns true when a
    /// park was released.
    fn tick_hour(&self, now: SystemTime) -> bool {
        let hour = hour_of(now);
        let mut start = self
            .hour_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if hour == *start {
            return false;
        }
        self.hour_used.store(0, Ordering::Relaxed);
        *start = hour;
        let covered = self.covered.lock().unwrap_or_else(|err| err.into_inner());
        let mut reasons = self.reasons.lock().unwrap_or_else(|err| err.into_inner());
        let mut parked_window = self
            .parked_window
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let mut parked_until = self
            .parked_until
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let mut released = false;
        for ((((slot, _), stored), set_in), self_until) in covered
            .iter()
            .zip(reasons.iter_mut())
            .zip(parked_window.iter_mut())
            .zip(parked_until.iter_mut())
        {
            if *stored != Some(ParkReason::HourlyCap) {
                continue;
            }
            // Another cause has parked the leg for longer since: not the
            // hour's park any more, and not the hour's to end. The ledger
            // forgets its own word on the leg, as a reset does.
            let until = slot.load(Ordering::Relaxed);
            if self_until.is_some_and(|own| own != until) {
                *stored = None;
                *set_in = None;
                *self_until = None;
                // The ledger's word on the leg ended with the hour all the
                // same: the leg is no longer parked for the hour's reason.
                released = true;
                continue;
            }
            slot.store(0, Ordering::Relaxed);
            *stored = None;
            *set_in = None;
            *self_until = None;
            released = true;
        }
        released
    }

    pub fn reset(&self) -> &LedgerReset {
        &self.reset
    }

    /// The scope this ledger meters (credential id or shared-quota family).
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// The start of the open window, as epoch seconds.
    pub fn window_start(&self) -> u64 {
        *self
            .window_start
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// Advance the ledger to `now`. When a reset instant has passed since
    /// the window started, usage starts over, the new window begins at
    /// that reset, and every covered leg whose park ended at a reset that
    /// has passed is released (a 402 park set for later stays); returns
    /// true when that happened. Several missed resets collapse into one
    /// new window (usage is not replayed).
    pub fn tick(&self, now: SystemTime) -> bool {
        // An hour park ends with its hour, whatever the ledger's reset.
        let hour_moved = self.tick_hour(now);
        let mut start = self
            .window_start
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(*start);
        let Some(reset) = self.reset.next_reset(started) else {
            return hour_moved;
        };
        if reset > now {
            return hour_moved;
        }
        // Parks set for the window that starts at `started` are parks of
        // the window that is over once this tick moves the start.
        let was_started = *start;
        // The newest reset at or before `now` is the window's start.
        let mut begin = reset;
        while let Some(next) = self.reset.next_reset(begin) {
            if next > now {
                break;
            }
            begin = next;
        }
        self.used.store(0, Ordering::Relaxed);
        *start = window_secs(begin);
        self.release_parks_passed(begin, was_started);
        true
    }

    /// Clear the park of every covered leg that was set for a window
    /// that is over. `reset` is the instant the new window begins at and
    /// `window_started` the start, as epoch seconds, of the window the tick
    /// ends. For each park:
    ///
    /// 1. Its end is at or before `reset`: it is released, whatever its
    ///    reason.
    /// 2. Its end is after `reset` and its reason is `quota_90`: it is
    ///    released when it was set for the window that is over (the
    ///    restart re-seed for a window whose reset has passed, which parks
    ///    for one re-check interval); a `quota_90` park set for the new
    ///    window, by a request that completed after the reset and before
    ///    this tick, is kept.
    /// 3. Any other park that ends after `reset` is kept, with its reason.
    ///
    /// The window a park was set in is `parked_window`; it is compared
    /// with the start of the window the tick ends, so a park set in that
    /// window or earlier is a park of a window that is over.
    fn release_parks_passed(&self, reset: SystemTime, window_started: u64) {
        let line = epoch_nanos(reset);
        let covered = self.covered.lock().unwrap_or_else(|err| err.into_inner());
        let mut reasons = self.reasons.lock().unwrap_or_else(|err| err.into_inner());
        let mut parked_window = self
            .parked_window
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let mut parked_until = self
            .parked_until
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        for ((((slot, _), stored), set_in), self_until) in covered
            .iter()
            .zip(reasons.iter_mut())
            .zip(parked_window.iter_mut())
            .zip(parked_until.iter_mut())
        {
            let until = slot.load(Ordering::Relaxed);
            if until == 0 {
                continue;
            }
            // Another cause has parked the leg for longer since: not the
            // ledger's park any more, and not the ledger's to end.
            if self_until.is_some_and(|own| own != until) {
                *stored = None;
                *set_in = None;
                *self_until = None;
                continue;
            }
            // 1. Ended at or before the reset. 2. A 90% park of a window
            // that is over, even when its end is later. 3. Everything else
            // is kept.
            let past_window = set_in.is_none_or(|start| start <= window_started);
            if until <= line || (*stored == Some(ParkReason::Quota90) && past_window) {
                slot.store(0, Ordering::Relaxed);
                *stored = None;
                *self_until = None;
            }
        }
    }

    /// The share of the cap used, in whole percent; 0 for an unknown cap.
    pub fn percent(&self) -> u64 {
        if self.cap == 0 {
            return 0;
        }
        (self.used().saturating_mul(100) / self.cap).min(100)
    }

    /// Whether a leg on this ledger must park now.
    pub fn at_park(&self) -> bool {
        cap_reached(self.cap, self.used())
    }

    /// Add `amount` of `unit` to the ledger's usage. A ledger with no cap
    /// meters nothing (fail closed: an unpublished cap is never guessed).
    pub fn charge(&self, unit: LedgerUnit, amount: u64) -> Charge {
        if self.cap == 0 {
            return Charge::NoCap;
        }
        if unit != self.unit {
            return Charge::DifferentUnit;
        }
        self.used.fetch_add(amount, Ordering::Relaxed);
        Charge::Charged
    }

    /// Start a new window by hand: usage counted so far is gone. The clock
    /// tick ([`Ledger::tick`]) does this on its own at each reset.
    pub fn reset_used(&self) {
        self.used.store(0, Ordering::Relaxed);
    }
}

/// The clock hour `at` belongs to, as epoch seconds (the hour's start).
fn hour_of(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / 3600 * 3600)
}

/// Epoch seconds that name a window start, rounded up. A window that
/// begins at a fractional second (an `At` reset may carry one) is named by
/// the first whole second not before it, so a new window never carries the
/// same name as the one it follows: with truncation, a charge just after
/// such a reset was recorded in the window the next tick ended, and that
/// tick cleared the park the charge had set.
fn window_secs(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            since.as_secs() + u64::from(since.subsec_nanos() > 0)
        })
}

/// The start of the clock hour after `at`.
fn next_hour(at: SystemTime) -> Option<SystemTime> {
    at.checked_add(Duration::from_secs(
        3600 - (at.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs() % 3600),
    ))
}

/// How much of `unit` one completed request consumed, in ledger units. A
/// request-based ledger charges one per request whatever its token count.
pub fn charge_amount(unit: LedgerUnit, tokens: u64) -> u64 {
    match unit {
        LedgerUnit::Requests => 1,
        LedgerUnit::Tokens | LedgerUnit::UsdMicros => tokens,
    }
}

fn epoch_nanos(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

/// One ledger as the doctor prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerRow {
    pub scope: String,
    pub unit: LedgerUnit,
    pub cap: u64,
    pub used: u64,
    /// Percent of the cap used; 0 for an unpublished cap.
    pub percent: u64,
    /// The next reset from `now`, when there is one.
    pub next_reset: Option<SystemTime>,
    pub free_until: Option<SystemTime>,
    /// What the account must have for the offer to apply, when it must.
    pub account_requirement: Option<String>,
    /// Whether the account meets it; `None` when not confirmed, in which
    /// case the cap is not enforced.
    pub account_eligible: Option<bool>,
    /// Whether the account still owes today's check-in (`Some(Required)`)
    /// or made it (`Some(Confirmed)`); `None` when the ledger does not
    /// require one.
    pub checkin_state: Option<CheckinState>,
    /// Whether the legs on this ledger must be parked now.
    pub past_threshold: bool,
    /// The hour's usage and its ceiling, as `(used, cap)`; `cap` is `0`
    /// when no hourly ceiling applies.
    pub hour: (u64, u64),
}

impl Ledger {
    /// The doctor's view of this ledger at `now`.
    pub fn row(&self, now: SystemTime) -> LedgerRow {
        LedgerRow {
            scope: self.scope.clone(),
            unit: self.unit,
            cap: self.cap,
            used: self.used(),
            percent: self.percent(),
            next_reset: self.reset.next_reset(now),
            free_until: self.free_until,
            account_requirement: self.account_requirement.clone(),
            account_eligible: self.account_eligible,
            checkin_state: self.daily_checkin_required.then(|| {
                if self.needs_checkin() {
                    CheckinState::Required
                } else {
                    CheckinState::Confirmed
                }
            }),
            past_threshold: self.at_park(),
            hour: (self.hour_used(), self.hourly_cap()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger(cap: u64, unit: LedgerUnit, reset: LedgerReset) -> Ledger {
        Ledger::new(
            "test",
            &llmux_types::FreeQuotaLedger {
                cap,
                unit,
                reset,
                free_until: None,
                account_requirement: None,
                account_eligible: None,
                daily_checkin_required: false,
                hourly_cap: None,
            },
            0,
            RECHECK,
        )
    }

    #[test]
    fn a_ledger_parks_at_ninety_percent_of_a_documented_cap() {
        let tokens = ledger(1_000, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        assert_eq!(tokens.charge(LedgerUnit::Tokens, 899), Charge::Charged);
        assert!(!tokens.at_park(), "89.9% is below the park line");
        assert_eq!(tokens.charge(LedgerUnit::Tokens, 1), Charge::Charged);
        assert!(tokens.at_park(), "90% parks");
        assert_eq!(tokens.percent(), 90);
    }

    #[test]
    fn a_ledger_meters_only_its_own_unit() {
        let requests = ledger(50, LedgerUnit::Requests, LedgerReset::DailyUtc);
        // A token count does not move a request ledger, and vice versa.
        assert_eq!(
            requests.charge(LedgerUnit::Tokens, 10_000),
            Charge::DifferentUnit
        );
        assert_eq!(requests.used(), 0);
        assert_eq!(requests.charge(LedgerUnit::Requests, 1), Charge::Charged);
        assert_eq!(requests.used(), 1);
        assert_eq!(charge_amount(LedgerUnit::Requests, 9_999), 1);
        assert_eq!(charge_amount(LedgerUnit::Tokens, 9_999), 9_999);
        assert_eq!(charge_amount(LedgerUnit::UsdMicros, 9_999), 9_999);
        // `charge_and_park` adds to `used` and reports whether that crossed
        // the line: under it, false; an unpublished cap counts nothing.
        assert!(!requests.charge_and_park(4, dec(10)));
        assert_eq!(requests.used(), 5);
        assert!(requests.charge_and_park(40, dec(10)));
        assert_eq!(requests.used(), 45);
        let unknown = ledger(0, LedgerUnit::Requests, LedgerReset::DailyUtc);
        assert!(!unknown.charge_and_park(1, dec(10)));
        assert_eq!(unknown.used(), 0);
    }

    #[test]
    fn a_row_reports_the_window_and_the_line() {
        let tokens = ledger(1_000, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        tokens.charge(LedgerUnit::Tokens, 899);
        let row = tokens.row(dec(10));
        assert_eq!((row.cap, row.used, row.percent), (1_000, 899, 89));
        assert!(!row.past_threshold);
        assert_eq!(row.next_reset, Some(dec(24)));
        assert_eq!(row.free_until, None);
        // One more token is 90%: the row says so.
        tokens.charge(LedgerUnit::Tokens, 1);
        assert!(tokens.row(dec(10)).past_threshold);
        let once = Ledger::at(
            "once",
            &spec(
                1_000,
                LedgerUnit::UsdMicros,
                LedgerReset::At(dec(24) + Duration::from_secs(3600)),
            ),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let row = once.row(dec(10));
        assert_eq!(row.next_reset, Some(dec(25)));
        assert_eq!(row.percent, 0);
    }

    #[test]
    fn a_busy_hour_parks_until_the_next_hour_and_keeps_the_day() {
        // Day cap 800, hourly ceiling one eighth of it (100) by default.
        // Like the day cap, the hour stops at 90% of its ceiling: the
        // request that crosses a provider's limit is the billed one.
        let tokens = ledger(800, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        assert_eq!(tokens.hourly_cap(), 100);
        let slot: ParkSlot = Arc::new(AtomicU64::new(0));
        tokens.cover(slot.clone(), "dep");
        // 10:00 to 10:59: 89 tokens fit, the 90th is the park line.
        assert!(!tokens.charge_and_park(89, dec(10)));
        assert!(tokens.charge_and_park(1, dec(10) + Duration::from_secs(60)));
        assert_eq!(tokens.hour_used(), 90);
        assert_ne!(
            slot.load(Ordering::Relaxed),
            0,
            "the leg parks for the hour"
        );
        assert_eq!(
            tokens.reason_on("dep", dec(10) + Duration::from_secs(60)),
            Some(ParkReason::HourlyCap)
        );
        // The day's usage is kept: 90 of 800 is far from the 90% line.
        assert_eq!(tokens.used(), 90);
        assert!(!tokens.at_park());
        // 11:00: a new hour. The tick releases the hour park and the
        // ceiling counts from zero, with the day's 90 still charged.
        assert!(tokens.tick(dec(11)));
        assert_eq!(slot.load(Ordering::Relaxed), 0, "the hour park is released");
        assert!(!tokens.tick(dec(11) + Duration::from_secs(1)));
        assert_eq!(tokens.hour_used(), 0);
        assert_eq!(tokens.used(), 90);
        assert!(!tokens.charge_and_park(89, dec(11) + Duration::from_secs(1)));
        // The stated ceiling wins over the eighth.
        let stated = Ledger::at(
            "stated",
            &spec_with_hourly(800, Some(40)),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        assert_eq!(stated.hourly_cap(), 40);
        assert!(!stated.charge_and_park(35, dec(10)));
        assert!(stated.charge_and_park(1, dec(10)));
        // `Some(0)` turns the hourly ceiling off.
        let off = Ledger::at(
            "off",
            &spec_with_hourly(800, Some(0)),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        assert_eq!(off.hourly_cap(), 0);
        assert!(!off.charge_and_park(700, dec(10)));
    }

    #[test]
    fn an_hour_park_is_released_on_the_covered_leg_and_names_its_reason() {
        let tokens = ledger(800, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        let slot: ParkSlot = Arc::new(AtomicU64::new(0));
        tokens.cover(slot.clone(), "dep");
        assert!(tokens.charge_and_park(100, dec(10) + Duration::from_secs(30 * 60)));
        assert_eq!(
            tokens.reason_on("dep", dec(10) + Duration::from_secs(30 * 60)),
            Some(ParkReason::HourlyCap)
        );
        assert_ne!(slot.load(Ordering::Relaxed), 0, "the leg is parked");
        // Still parked at 10:59.
        assert!(!tokens.tick(dec(10) + Duration::from_secs(59 * 60)));
        assert_eq!(
            tokens.reason_on("dep", dec(10) + Duration::from_secs(59 * 60)),
            Some(ParkReason::HourlyCap)
        );
        // Released at 11:00.
        assert!(tokens.tick(dec(11)));
        assert_eq!(slot.load(Ordering::Relaxed), 0);
        assert_eq!(tokens.reason_on("dep", dec(11)), None);
        assert_eq!(
            ParkReason::HourlyCap.recovery_signal(),
            llmux_types::RecoverySignal::LedgerReset
        );
    }

    /// The end of an hour releases the hour's own park, not a longer park
    /// another cause set on the same leg since: an operator park for two
    /// days must survive the next clock hour exactly as it survives a
    /// ledger reset.
    #[test]
    fn an_hour_that_ends_keeps_a_longer_park_from_another_cause() {
        let tokens = Ledger::at(
            "t",
            &spec_with_hourly(100, Some(12)),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let a = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&a), "dep0");
        let now = dec(10);
        assert!(tokens.charge_and_park(100, now));
        // This charge crosses both ceilings (100 of 100 daily, 100 over the
        // 12/hour cap): checked together, the later-ending quota park
        // (until the reset) stands over the hour's.
        assert_eq!(tokens.reason_on("dep0", now), Some(ParkReason::Quota90));
        // Another cause parks the leg for two days, past this hour.
        let two_days = epoch_nanos(dec(58));
        a.store(two_days, Ordering::Relaxed);
        // The clock passes into the next hour. The standing park is the
        // quota park, so the hour's end releases nothing of the ledger's.
        tokens.tick(dec(11) + Duration::from_secs(1));
        assert_eq!(
            a.load(Ordering::Relaxed),
            two_days,
            "the hour's end must clear only the hour's park"
        );
    }

    /// One charge crosses the hour ceiling and the day's 90% line at
    /// once: the day park (until the reset) survives the hour's end.
    #[test]
    fn a_charge_crossing_both_ceilings_parks_until_the_reset() {
        let tokens = Ledger::at(
            "t",
            &spec_with_hourly(800, Some(40)),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let slot: ParkSlot = Arc::new(AtomicU64::new(0));
        tokens.cover(slot.clone(), "dep");
        assert!(tokens.charge_and_park(720, dec(10)));
        assert_eq!(
            tokens.reason_on("dep", dec(10)),
            Some(ParkReason::Quota90),
            "both crossed: the later end's reason stands"
        );
        assert!(!tokens.tick(dec(11)), "the hour's end releases no day park");
        assert_ne!(
            slot.load(Ordering::Relaxed),
            0,
            "the hour's end keeps the day park"
        );
        assert_eq!(tokens.reason_on("dep", dec(11)), Some(ParkReason::Quota90));
        assert!(tokens.tick(dec(10) + Duration::from_secs(14 * 3600)));
        assert_eq!(slot.load(Ordering::Relaxed), 0, "the reset releases it");
    }

    /// An `At` reset may carry a fraction of a second (an RFC 3339
    /// instant with fractional seconds). The window is named in whole
    /// seconds, so the new window must not fall back onto the second the
    /// old window ended at: that put the fresh park in the window the tick
    /// was ending, and every tick cleared it, reopening a leg whose usage
    /// was still over the line.
    #[test]
    fn a_fractional_one_time_reset_does_not_reopen_the_park_it_set() {
        let reset_at = dec(10) + Duration::from_millis(500);
        let tokens = Ledger::at(
            "fractional",
            &spec_without_hourly(100, LedgerUnit::Tokens, LedgerReset::At(reset_at)),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let slot: ParkSlot = Arc::new(AtomicU64::new(0));
        tokens.cover(slot.clone(), "dep");
        // The first charge after the reset belongs to the new window and
        // reaches the park line.
        let after = reset_at + Duration::from_millis(100);
        assert!(tokens.charge_and_park(95, after));
        assert_eq!(tokens.reason_on("dep", after), Some(ParkReason::Quota90));
        // The tick after it must find the window open, keep the park and
        // keep the usage it counted.
        assert!(!tokens.tick(after + Duration::from_millis(100)));
        assert_ne!(slot.load(Ordering::Relaxed), 0, "the park stands");
        assert_eq!(tokens.used(), 95, "the window is not reset twice");
        assert!(tokens.at_park());
    }

    /// A spec whose hour ceiling is off, for the tests about the day's
    /// park alone: with the default eighth, a small cap parks on the hour
    /// first and the day's reason never shows.
    fn spec_without_hourly(
        cap: u64,
        unit: LedgerUnit,
        reset: LedgerReset,
    ) -> llmux_types::FreeQuotaLedger {
        let mut ledger = spec(cap, unit, reset);
        ledger.hourly_cap = Some(0);
        ledger
    }

    fn spec_with_hourly(cap: u64, hourly: Option<u64>) -> llmux_types::FreeQuotaLedger {
        let mut ledger = spec(cap, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        ledger.hourly_cap = hourly;
        ledger
    }

    #[test]
    fn an_unpublished_cap_meters_nothing() {
        // Google Free Tier: RPM/RPD not public. Nothing is counted, so
        // nothing parks on an invented number.
        let unknown = ledger(0, LedgerUnit::Requests, LedgerReset::DailyUtc);
        assert_eq!(unknown.charge(LedgerUnit::Requests, 1), Charge::NoCap);
        assert_eq!(unknown.used(), 0);
        assert!(!unknown.at_park());
        assert_eq!(unknown.percent(), 0);
    }

    #[test]
    fn a_reset_starts_a_new_window() {
        let tokens = ledger(100, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        tokens.charge(LedgerUnit::Tokens, 95);
        assert!(tokens.at_park());
        tokens.reset_used();
        assert_eq!(tokens.used(), 0);
        assert!(!tokens.at_park());
    }

    #[test]
    fn a_request_ledger_counts_requests_not_tokens() {
        // CanTrust: 10,000 requests a day. A huge request and a tiny one
        // both cost one.
        let requests = ledger(10_000, LedgerUnit::Requests, LedgerReset::DailyUtc);
        for tokens in [10, 900_000] {
            requests.charge(
                LedgerUnit::Requests,
                charge_amount(LedgerUnit::Requests, tokens),
            );
        }
        assert_eq!(requests.used(), 2);
    }

    /// 2026-12-04T00:00:00Z plus `hours`: a fixed anchor so window tests
    /// do not read the wall clock.
    const RECHECK: Duration = Duration::from_secs(6 * 3600);

    fn dec(hours: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1796342400 + hours * 3600)
    }

    fn epoch_secs(at: SystemTime) -> u64 {
        at.duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    }

    fn spec(cap: u64, unit: LedgerUnit, reset: LedgerReset) -> llmux_types::FreeQuotaLedger {
        llmux_types::FreeQuotaLedger {
            cap,
            unit,
            reset,
            free_until: None,
            account_requirement: None,
            account_eligible: None,
            daily_checkin_required: false,
            hourly_cap: None,
        }
    }

    /// Apinex: the free daily tokens open only for accounts with $7 or
    /// more in top-ups. That is the account's fact, on the account's ledger
    /// row. Until the account is confirmed eligible the cap is not enforced
    /// and nothing is counted (fail closed, like an unpublished cap); a
    /// confirmed account is metered as usual; a confirmed-ineligible one is
    /// not.
    #[test]
    fn an_unconfirmed_account_requirement_enforces_no_cap() {
        let mut apinex = spec(25_000_000, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        apinex.account_requirement = Some("Apinex: $7 or more in top-ups".into());
        apinex.account_eligible = None;
        let unconfirmed = Ledger::at("apinex", &apinex, 0, RECHECK, None, None, dec(0));
        assert_eq!(unconfirmed.cap, 0);
        assert_eq!(
            unconfirmed.charge(LedgerUnit::Tokens, 1_000_000),
            Charge::NoCap
        );
        assert_eq!(unconfirmed.used(), 0);
        let row = unconfirmed.row(dec(1));
        assert_eq!(row.account_eligible, None);
        assert_eq!(
            row.account_requirement.as_deref(),
            Some("Apinex: $7 or more in top-ups")
        );
        // Confirmed eligible: the cap applies and 90% parks.
        apinex.account_eligible = Some(true);
        let eligible = Ledger::at("apinex", &apinex, 0, RECHECK, None, None, dec(0));
        assert_eq!(eligible.cap, 25_000_000);
        assert!(eligible.charge_and_park(23_000_000, dec(1)));
        assert_eq!(eligible.row(dec(1)).account_eligible, Some(true));
        // Confirmed not eligible: no free offer for this account.
        apinex.account_eligible = Some(false);
        let ineligible = Ledger::at("apinex", &apinex, 0, RECHECK, None, None, dec(0));
        assert_eq!(ineligible.cap, 0);
    }

    /// A ledger row without a requirement is unaffected.
    #[test]
    fn a_ledger_without_an_account_requirement_keeps_its_cap() {
        let plain = Ledger::at(
            "100milionseek",
            &spec_without_hourly(100_000_000, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            0,
            RECHECK,
            None,
            None,
            dec(0),
        );
        assert_eq!(plain.cap, 100_000_000);
        assert_eq!(plain.row(dec(1)).account_requirement, None);
        // 100milionseek: 100M tokens a day, park at 90%.
        assert!(!plain.charge_and_park(89_000_000, dec(1)));
        assert!(plain.charge_and_park(1_000_000, dec(1)));
    }

    #[test]
    fn a_tick_before_the_reset_keeps_usage_and_one_after_starts_over() {
        let tokens = Ledger::at(
            "t",
            &spec(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        tokens.charge(LedgerUnit::Tokens, 95);
        // 23:00 same day: the window is still open, nothing changes.
        assert!(!tokens.tick(dec(23)));
        assert_eq!(tokens.used(), 95);
        // 00:30 next day: the reset at 00:00 passed, usage starts over.
        assert!(tokens.tick(dec(24) + Duration::from_secs(1800)));
        assert_eq!(tokens.used(), 0);
        assert!(!tokens.at_park());
        // A second tick in the same window is not another reset.
        assert!(!tokens.tick(dec(25)));
    }

    #[test]
    fn a_tick_inside_the_window_leaves_a_park_set_for_the_reset_in_place() {
        // Runtime: the charge that reaches 90% parks until the next reset.
        // Ticks before that reset must not touch the park; the tick that
        // passes it zeroes the usage and releases the park with it.
        let tokens = Ledger::at(
            "t",
            &spec_without_hourly(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let a = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&a), "dep0");
        assert!(tokens.charge_and_park(95, dec(12)));
        let until = epoch_nanos(dec(24));
        assert_eq!(a.load(Ordering::Relaxed), until);
        // Same window: no reset passed, nothing is released.
        assert!(!tokens.tick(dec(23)));
        assert!(!tokens.tick(dec(24) - Duration::from_secs(1)));
        assert_eq!(a.load(Ordering::Relaxed), until);
        assert_eq!(tokens.reason_on("dep0", dec(23)), Some(ParkReason::Quota90));
        // Just after the reset: the usage starts over and the park goes.
        assert!(tokens.tick(dec(24) + Duration::from_secs(60)));
        assert_eq!(tokens.used(), 0);
        assert_eq!(a.load(Ordering::Relaxed), 0);
        assert_eq!(
            tokens.reason_on("dep0", dec(24) + Duration::from_secs(60)),
            None
        );
    }

    #[test]
    fn a_charge_after_the_reset_counts_in_the_new_window() {
        // A long-running server: yesterday's usage is still on the ledger
        // when the reset passes, and the periodic tick has not run yet. A
        // request completes before it; its one unit belongs to the new
        // window, so it must not park the legs on yesterday's 95.
        let started = dec(0) - Duration::from_secs(3600);
        let now = dec(1);
        let tokens = Ledger::at(
            "t",
            &spec_without_hourly(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            95,
            RECHECK,
            Some(
                started
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs()),
            ),
            None,
            now,
        );
        let slot = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&slot), "dep0");
        assert!(!tokens.charge_and_park(1, now));
        assert_eq!(tokens.used(), 1);
        assert_eq!(tokens.window_start(), epoch_secs(dec(0)));
        assert_eq!(slot.load(Ordering::Relaxed), 0);
        assert_eq!(tokens.reason_on("dep0", now), None);
        // The tick in the same new window is not another reset.
        assert!(!tokens.tick(now + Duration::from_secs(60)));
        assert_eq!(tokens.used(), 1);
        assert_eq!(tokens.window_start(), epoch_secs(dec(0)));
    }

    #[test]
    fn a_park_set_by_new_window_usage_before_the_first_tick_survives_it() {
        // Yesterday's usage is past the line, but it is stale: the charge
        // that reaches the line is one of today's. The park it sets belongs
        // to the new window and must outlive the first tick.
        let started = dec(0) - Duration::from_secs(3600);
        let now = dec(1);
        let tokens = Ledger::at(
            "t",
            &spec_without_hourly(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            95,
            RECHECK,
            Some(
                started
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs()),
            ),
            None,
            now,
        );
        let slot = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&slot), "dep0");
        // The first charge starts today's count; only today's usage parks.
        assert!(!tokens.charge_and_park(45, now));
        assert_eq!(tokens.used(), 45);
        assert_eq!(slot.load(Ordering::Relaxed), 0);
        assert!(tokens.charge_and_park(45, now));
        assert_eq!(tokens.used(), 90);
        let until = epoch_nanos(dec(24));
        assert_eq!(slot.load(Ordering::Relaxed), until);
        // The first tick in this window must not clear a stop that today's
        // usage justifies.
        assert!(!tokens.tick(now + Duration::from_secs(60)));
        assert_eq!(tokens.used(), 90);
        assert_eq!(slot.load(Ordering::Relaxed), until);
        assert_eq!(tokens.reason_on("dep0", dec(2)), Some(ParkReason::Quota90));
    }

    #[test]
    fn a_park_set_after_a_tick_survives_the_next_tick_in_the_same_window() {
        // After the first tick the window is new and empty. A charge that
        // reaches the line in it parks until tomorrow's reset; a later tick
        // in the same window must leave that park, its reason and the usage
        // it stands on alone.
        let started = dec(0) - Duration::from_secs(3600);
        let tokens = Ledger::at(
            "t",
            &spec_without_hourly(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            95,
            RECHECK,
            Some(
                started
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs()),
            ),
            None,
            dec(1),
        );
        let slot = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&slot), "dep0");
        tokens.reseed_park(dec(1));
        assert!(tokens.tick(dec(24) + Duration::from_secs(3600)));
        assert_eq!(tokens.used(), 0);
        assert_eq!(slot.load(Ordering::Relaxed), 0);
        // In the new window, a charge takes usage past the line.
        assert!(tokens.charge_and_park(95, dec(25)));
        let until = epoch_nanos(dec(48));
        assert_eq!(slot.load(Ordering::Relaxed), until);
        // A tick in the same window changes nothing.
        assert!(!tokens.tick(dec(30)));
        assert!(!tokens.tick(dec(47)));
        assert_eq!(slot.load(Ordering::Relaxed), until);
        assert_eq!(tokens.reason_on("dep0", dec(30)), Some(ParkReason::Quota90));
        assert_eq!(tokens.used(), 95);
    }

    #[test]
    fn a_new_window_park_survives_a_restart_and_the_first_tick() {
        // The file's usage is past the line and its window is the current
        // one. The re-seeded park is recorded in that window, so a tick in
        // the same window leaves it, its reason and the usage alone.
        let now = dec(1);
        let tokens = Ledger::at(
            "t",
            &spec(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            95,
            RECHECK,
            Some(epoch_secs(dec(0))),
            None,
            now,
        );
        let slot = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&slot), "dep0");
        tokens.reseed_park(now);
        assert_eq!(slot.load(Ordering::Relaxed), epoch_nanos(dec(24)));
        assert!(!tokens.tick(now + Duration::from_secs(60)));
        assert_eq!(slot.load(Ordering::Relaxed), epoch_nanos(dec(24)));
        assert_eq!(
            tokens.reason_on("dep0", now + Duration::from_secs(60)),
            Some(ParkReason::Quota90)
        );
        assert_eq!(tokens.used(), 95);
    }

    #[test]
    fn a_reseed_without_a_window_start_is_recorded_in_the_window_of_now() {
        // No window start in the file: the re-seeded park belongs to the
        // window `now` is in, and a tick in that window leaves it alone.
        let now = dec(30);
        let tokens = Ledger::at(
            "t",
            &spec(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            95,
            RECHECK,
            None,
            None,
            now,
        );
        let slot = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&slot), "dep0");
        tokens.reseed_park(now);
        let until = slot.load(Ordering::Relaxed);
        assert!(until > epoch_nanos(now));
        assert!(!tokens.tick(now + Duration::from_secs(60)));
        assert_eq!(slot.load(Ordering::Relaxed), until);
        assert_eq!(
            tokens.reason_on("dep0", now + Duration::from_secs(60)),
            Some(ParkReason::Quota90)
        );
    }

    #[test]
    fn a_reseeded_park_for_an_over_window_is_recorded_in_that_window() {
        // The file's window is over: the re-seeded park lasts one re-check
        // interval, and it is recorded against the window the file names,
        // so the first tick (which moves the start to the reset that passed)
        // releases it.
        let started = dec(0) - Duration::from_secs(25 * 3600);
        let now = dec(25);
        let tokens = Ledger::at(
            "t",
            &spec(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            95,
            RECHECK,
            Some(
                started
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs()),
            ),
            None,
            now,
        );
        let slot = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&slot), "dep0");
        tokens.reseed_park(now);
        // Parked for a re-check interval, past the reset that has passed.
        let recheck = epoch_nanos(now + RECHECK);
        assert_eq!(slot.load(Ordering::Relaxed), recheck);
        // Before any tick the legs read as parked: the instant is ahead.
        assert_eq!(tokens.reason_on("dep0", now), Some(ParkReason::Quota90));
        assert!(tokens.tick(now + Duration::from_secs(60)));
        assert_eq!(tokens.used(), 0);
        assert_eq!(slot.load(Ordering::Relaxed), 0);
        assert_eq!(
            tokens.reason_on("dep0", now + Duration::from_secs(60)),
            None
        );
    }

    #[test]
    fn several_missed_resets_collapse_into_one_new_window() {
        let tokens = Ledger::at(
            "t",
            &spec(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        tokens.charge(LedgerUnit::Tokens, 95);
        // Three days later: one new window, counted from the last reset.
        assert!(tokens.tick(dec(24 * 3 + 10)));
        assert_eq!(tokens.used(), 0);
        // The next reset is the midnight after the last one, not three
        // days of catch-up ticks.
        assert!(!tokens.tick(dec(24 * 3 + 23)));
        assert!(tokens.tick(dec(24 * 4 + 1)));
    }

    #[test]
    fn a_park_lands_in_the_covered_legs_slots_with_its_reason() {
        let tokens = Ledger::at(
            "t",
            &spec_without_hourly(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let a = Arc::new(AtomicU64::new(0));
        let b = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&a), "dep0");
        tokens.cover(Arc::clone(&b), "dep1");
        let now = dec(10);
        assert!(!tokens.charge_and_park(89, now));
        assert_eq!(a.load(Ordering::Relaxed), 0, "89% does not park");
        // The charge that reaches 90% parks both legs until the next reset.
        assert!(tokens.charge_and_park(1, now));
        let until = epoch_nanos(dec(24));
        assert_eq!(a.load(Ordering::Relaxed), until);
        assert_eq!(b.load(Ordering::Relaxed), until);
        assert_eq!(tokens.reason_on("dep0", now), Some(ParkReason::Quota90));
        assert_eq!(tokens.reason_on("dep1", now), Some(ParkReason::Quota90));
        assert_eq!(tokens.reason_on("dep9", now), None);
        // After the reset the slot has lapsed and no reason is in force.
        assert_eq!(tokens.reason_on("dep0", dec(25)), None);
        // A later 402 park that would end sooner never shortens the park
        // already set, and does not relabel it.
        tokens.park_all(ParkReason::Balance402, Some(dec(20)), 0);
        assert_eq!(a.load(Ordering::Relaxed), until);
        assert_eq!(tokens.reason_on("dep0", now), Some(ParkReason::Quota90));
        // A park that ends later replaces it, with its reason.
        let far = dec(30);
        tokens.park_all(ParkReason::Balance402, Some(far), 0);
        assert_eq!(a.load(Ordering::Relaxed), epoch_nanos(far));
        assert_eq!(tokens.reason_on("dep0", now), Some(ParkReason::Balance402));
    }

    /// A ledger reset clears the ledger's own park, not a longer park
    /// another cause set on the same leg in the meantime. The hour's
    /// ceiling is off here: this test is about the day's park alone (with
    /// the default hour ceiling the charge below parks for the hour).
    #[test]
    fn a_reset_keeps_a_longer_park_from_another_cause() {
        let tokens = Ledger::at(
            "t",
            &spec_without_hourly(100, LedgerUnit::Tokens, LedgerReset::DailyUtc),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let a = Arc::new(AtomicU64::new(0));
        tokens.cover(Arc::clone(&a), "dep0");
        let now = dec(10);
        assert!(tokens.charge_and_park(100, now));
        assert_eq!(a.load(Ordering::Relaxed), epoch_nanos(dec(24)));
        // The state file parks the leg for two days, past the reset.
        a.store(epoch_nanos(dec(48)), Ordering::Relaxed);
        // The ledger's own window: a tick after the reset starts a new one.
        let after = dec(24) + Duration::from_secs(1800);
        assert!(!tokens.tick(dec(23)));
        assert!(tokens.tick(after));
        assert_eq!(
            a.load(Ordering::Relaxed),
            epoch_nanos(dec(48)),
            "the reset must clear only the ledger's park"
        );
    }

    #[test]
    fn a_ledger_without_a_reset_parks_for_a_recheck_not_for_good() {
        // No reset means "until the next reset" cannot apply. The 90% park
        // then lasts one re-check interval, like a balance 402: the leg is
        // let out for one attempt and parked again if the ledger is still
        // at or past 90%.
        // The hour's ceiling is off here: this test is about the day's park
        // alone (an hour ceiling of 12 would park first, until the next hour).
        let fixed = Ledger::at(
            "fixed",
            &spec_without_hourly(100, LedgerUnit::Requests, LedgerReset::None),
            0,
            RECHECK,
            None,
            None,
            dec(10),
        );
        let a = Arc::new(AtomicU64::new(0));
        fixed.cover(Arc::clone(&a), "dep0");
        let now = dec(10);
        assert!(fixed.charge_and_park(90, now));
        let recheck = dec(10) + RECHECK;
        let parked = a.load(Ordering::Relaxed);
        assert!(
            parked.abs_diff(epoch_nanos(recheck))
                <= epoch_nanos(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            "parked until {parked}, expected the re-check at {}",
            epoch_nanos(recheck)
        );
        assert_eq!(fixed.reason_on("dep0", now), Some(ParkReason::Quota90));
        // One second past the re-check the park has lapsed: no reason is in
        // force on the leg, so routing may select it again.
        assert_eq!(
            fixed.reason_on("dep0", dec(10) + RECHECK + Duration::from_secs(1)),
            None
        );
        // The usage did not go away (no reset), so the next charge parks again.
        assert!(fixed.at_park());
        assert!(fixed.charge_and_park(1, dec(10) + RECHECK + Duration::from_secs(1)));
        assert_eq!(
            fixed.reason_on("dep0", dec(10) + RECHECK + Duration::from_secs(1)),
            Some(ParkReason::Quota90)
        );
    }

    #[test]
    fn a_ledger_that_never_resets_never_ticks() {
        let now = dec(10);
        let fixed = Ledger::at(
            "t",
            &spec(100, LedgerUnit::Requests, LedgerReset::None),
            0,
            RECHECK,
            None,
            None,
            now,
        );
        fixed.charge(LedgerUnit::Requests, 100);
        assert!(!fixed.tick(dec(24 * 30)));
        assert_eq!(fixed.used(), 100);
    }

    /// Apinex: an account without a subscription must check in each day
    /// for that day's free allowance to be active (reset 00:00 UTC). The
    /// check-in is an account fact on the account's ledger row. A ledger
    /// that requires it parks its legs until the check-in is confirmed:
    /// not eligible means no free offer at all, eligible without today's
    /// check-in means parked, eligible and checked in means free.
    #[test]
    fn a_ledger_that_needs_a_daily_check_in_parks_until_it_is_confirmed() {
        let mut apinex = spec(25_000_000, LedgerUnit::Tokens, LedgerReset::DailyUtc);
        apinex.account_requirement = Some("Apinex: $7 or more in top-ups".into());
        apinex.daily_checkin_required = true;
        // No account eligibility: no free offer, nothing to check in to.
        apinex.account_eligible = Some(false);
        let ineligible = Ledger::at("apinex", &apinex, 0, RECHECK, None, None, dec(0));
        assert_eq!(ineligible.cap, 0);
        assert!(!ineligible.needs_checkin());
        // Eligible, not checked in today: parked, cap known but held.
        apinex.account_eligible = Some(true);
        let unconfirmed = Ledger::at("apinex", &apinex, 0, RECHECK, None, None, dec(0));
        assert_eq!(unconfirmed.cap, 25_000_000);
        assert!(unconfirmed.needs_checkin());
        assert_eq!(
            unconfirmed.row(dec(1)).checkin_state,
            Some(CheckinState::Required)
        );
        // Eligible and checked in: free.
        unconfirmed.confirm_checkin();
        assert!(!unconfirmed.needs_checkin());
        assert_eq!(
            unconfirmed.row(dec(1)).checkin_state,
            Some(CheckinState::Confirmed)
        );
        // A new UTC day needs a new check-in.
        assert!(unconfirmed.tick(dec(24)));
        assert!(
            unconfirmed.needs_checkin(),
            "a new day needs a new check-in"
        );
    }
}
