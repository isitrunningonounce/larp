//! Live experiments for subtitle separation in Streamline.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

pub(super) const EARLY: u8 = 1;
const ALL: u8 = EARLY;
static ACTIVE: AtomicU8 = AtomicU8::new(0);
static HELD: AtomicU8 = AtomicU8::new(0);
static USED: AtomicBool = AtomicBool::new(false);
static TOUCHED: [AtomicU64; 1] = [const { AtomicU64::new(0) }; 1];

pub(super) fn init() {
    let value = std::env::var("LARP_FG_SUBS").ok();
    select(match value.as_deref().map(str::trim) {
        Some("all") => ALL,
        Some("1") => EARLY,
        _ => 0,
    });
}

pub(super) fn active() -> u8 {
    ACTIVE.load(Relaxed)
}

pub(super) fn touched(candidate: u8) {
    TOUCHED[candidate.trailing_zeros() as usize].fetch_add(1, Relaxed);
}

pub(super) fn summary() -> Option<(&'static str, [u64; 1])> {
    USED.load(Relaxed).then(|| (name(active()), TOUCHED.each_ref().map(|n| n.load(Relaxed))))
}

fn name(active: u8) -> &'static str {
    match active {
        EARLY => "1 Early HUD-less",
        _ => "Off",
    }
}

fn select(active: u8) {
    ACTIVE.store(active, Relaxed);
    USED.fetch_or(active != 0, Relaxed);
    tracing::info!(active = name(active), "Streamline subtitle candidates");
}

/// Poll only while the title owns the foreground window. The transition
/// bit catches short taps that finish between two polls.
pub(super) fn poll_keys() {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: queries of virtual key state. F3 / comma and F4 / period.
    let values = [0x72, 0xbc, 0x73, 0xbe].map(|key| unsafe { GetAsyncKeyState(key) } as u16);
    let mut held = 0;
    let mut tapped = 0;
    for (i, state) in values.into_iter().enumerate() {
        held |= (u8::from(state & 0x8000 != 0)) << i;
        tapped |= (u8::from(state & 1 != 0)) << i;
    }
    let previous = HELD.swap(held, Relaxed);
    let pressed = (held | tapped) & !previous;
    if pressed & 0b0011 != 0 {
        select(if active() == ALL { 0 } else { ALL });
    }
    if pressed & 0b1100 != 0 {
        select(if active() == 0 { EARLY } else { 0 });
    }
}
