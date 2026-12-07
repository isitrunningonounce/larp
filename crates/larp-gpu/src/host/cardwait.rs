//! `LARP_CARD_WAIT` (off by default): the release build's unbounded waits for
//! the card (a synchronous submission's wait, [`super::wait_card`]).
//!
//! - off (unset): one wait with no end, as without the switch.
//! - `report`: the same wait, timed; a line once a minute (when there were
//!   any) counts the waits over 100 ms, 1 s and 5 s and names the longest.
//! - `1`: timed as `report`, and waited in 1 s slices: after each, a removed
//!   device ends the wait (the caller's removal path, or [`super::fail`]);
//!   past `LARP_CARD_WAIT_BOUND_S` seconds (30 by default, the title's
//!   watchdog time; 0: no bound) the wait is said with what it waited for and
//!   the run ends through [`super::fail`].
//!
//! Off, nothing is timed: the mode is read once and kept.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};

/// The switch's value: 0 off, 1 `report`, 2 `1`.
pub(super) fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let v = std::env::var("LARP_CARD_WAIT").unwrap_or_default();
        let m = match v.trim() {
            "" | "0" => 0,
            "report" => 1,
            "1" => 2,
            other => {
                tracing::warn!(value = other, "LARP_CARD_WAIT: report or 1; anything else is off");
                0
            }
        };
        if m != 0 {
            tracing::info!(
                mode = v.trim(),
                bound_s = bound().map_or(0, |b| b.as_secs()),
                "card waits: timed{}",
                if m == 2 { ", in 1 s slices with a removed-device check and a bound" } else { " (report only)" }
            );
        }
        m
    })
}

/// `LARP_CARD_WAIT_BOUND_S`: the longest a wait may take under `1`.
fn bound() -> Option<Duration> {
    static BOUND: OnceLock<u64> = OnceLock::new();
    let s = *BOUND.get_or_init(|| std::env::var("LARP_CARD_WAIT_BOUND_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(30));
    (s > 0).then(|| Duration::from_secs(s))
}

/// Waits over 100 ms, over 1 s, over 5 s; the longest (us) since the last
/// line; the last line's time (ms since [`epoch`]).
static OVER: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static LINE_MS: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static AT: OnceLock<Instant> = OnceLock::new();
    *AT.get_or_init(Instant::now)
}

/// How a wait ended.
#[derive(PartialEq, Eq)]
pub(super) enum Ended {
    /// The event was set.
    Set,
    /// The host device was removed while waiting (under `1` only).
    Removed,
}

/// Waits for `event` (set by the card at a fence value) as the switch says;
/// `what` names the wait in lines. Only called with the switch on.
pub(super) fn wait(event: HANDLE, what: &str) -> Ended {
    let started = Instant::now();
    let ended = if mode() == 2 { sliced(event, what, started) } else {
        // SAFETY: an event of ours.
        unsafe { WaitForSingleObject(event, INFINITE) };
        Ended::Set
    };
    count(what, started.elapsed());
    ended
}

/// The wait in 1 s slices, with the removed-device check and the bound.
fn sliced(event: HANDLE, what: &str, started: Instant) -> Ended {
    loop {
        // SAFETY: an event of ours.
        match unsafe { WaitForSingleObject(event, 1000) } {
            windows::Win32::Foundation::WAIT_OBJECT_0 => return Ended::Set,
            WAIT_TIMEOUT => {}
            result => super::fail(format_args!("card wait: {what}: unexpected wait result {result:?}")),
        }
        // SAFETY: a plain query.
        if let Some(host) = super::host()
            && unsafe { host.device.GetDeviceRemovedReason() }.is_err()
        {
            tracing::error!(what, ms = started.elapsed().as_millis() as u64, "card wait: the host device was removed while waiting");
            return Ended::Removed;
        }
        if let Some(b) = bound()
            && started.elapsed() >= b
        {
            // Who waits for whom, and every thread's stack, before the end.
            crate::stall::say("card wait reached its bound");
            super::fail(format_args!(
                "card wait: {what} not ended after {} s (LARP_CARD_WAIT_BOUND_S); host submissions started {}, finished {}",
                started.elapsed().as_secs(),
                super::STARTED.load(Relaxed),
                super::FINISHED.load(Relaxed),
            ));
        }
    }
}

/// Counts a wait of `took`, and says the minute's line when it is due.
fn count(what: &str, took: Duration) {
    let us = took.as_micros().min(u128::from(u64::MAX)) as u64;
    if us > 100_000 {
        OVER[0].fetch_add(1, Relaxed);
        if us > 1_000_000 {
            OVER[1].fetch_add(1, Relaxed);
            tracing::warn!(what, ms = us / 1000, "card wait: over 1 s");
        }
        if us > 5_000_000 {
            OVER[2].fetch_add(1, Relaxed);
        }
    }
    LONGEST_US.fetch_max(us, Relaxed);
    let now = epoch().elapsed().as_millis() as u64;
    let last = LINE_MS.load(Relaxed);
    if now.saturating_sub(last) >= 60_000 && LINE_MS.compare_exchange(last, now, Relaxed, Relaxed).is_ok() {
        let over = OVER.each_ref().map(|c| c.swap(0, Relaxed));
        let longest = LONGEST_US.swap(0, Relaxed);
        tracing::info!(
            "card waits (LARP_CARD_WAIT) over the last minute: {} over 100 ms, {} over 1 s, {} over 5 s; the longest {:.1} ms",
            over[0],
            over[1],
            over[2],
            longest as f64 / 1e3
        );
    }
}
