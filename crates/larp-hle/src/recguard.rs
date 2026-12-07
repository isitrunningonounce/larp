//! `LARP_RECSET_GUARD=report|1` (off by default; read at start): a guard on
//! the title's own 16-bit record-set overflow. Ported from the earlier
//! layer's `recguard.rs` (it passed a 2,000 s proof flight there at 0.05 ms
//! a frame [measured, that layer]).
//!
//! **The bug [exe].** A record set (container of 0x30 bytes: +8 base, +0x18
//! type mask, +0x20 id mask, +0x24 count, +0x26 used, +0x28 cap, +0x2a flags,
//! u16 each) grows in reserve/grow 0x144da2e30: the new capacity is computed
//! in 32 bits but stored with `mov [r14+0x28],di` (0x144da2eb0), so a set
//! whose live records pass 0xffe0 bytes gets cap 0x00e0 and the next pushes
//! write about 64 KiB below its buffer. Type-0x1a records (48 bytes, pushed
//! only by 0x144e4e010) are never dropped by the compaction's dedup pass
//! (0x144e4e59e `cmp bl,0x1a; je keep`), so such a set holds every event
//! pushed since its last clear: 1,365 of them reach 0xfff0.
//!
//! **The guard** (entry hook at the type-0x1a pusher 0x144e4e010; every
//! byte relied on compared with the image first, nothing placed on a
//! difference, and only for the build the base's own hook tables know).
//! The pusher has no "not added" result, so a push cannot be refused.
//! Instead, when a push would take a set past what the 16-bit field holds
//! (used + 0x30 > 0xff00 and the LIVE records + 0x30 > 0xff00), mode `1`
//! does what the title's own dedup does to records it drops: the oldest
//! live records are killed with the title's 0x144e4e790 until the live bytes
//! are <= 0x8000, then the title's compact 0x145296600 runs on the set. The
//! push then proceeds into a consistent set of ~680 records. Each
//! intervention counts `recset_guard_refused`.
//!
//! `report` changes nothing: per set it keeps the most used, logs growth
//! past each 256 records, resets seen, the first approach as
//! `recset_guard_would` (what `1` would have done), and a line every 5 s.
//!
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering::{AcqRel, Relaxed}};
use std::time::{Duration, Instant};

use larp_loader::callhook::{self, Regs};

const PREFERRED: u64 = 0x1_4000_0000;

/// The type-0x1a pusher.
const PUSHER: usize = 0x04e4_e010;
/// Its prologue: push r14; push rsi; push rdi; push rbx; sub rsp,0x28.
const PUSHER_PROLOGUE: [u8; 9] = [0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28];
/// The title's record kill.
const KILL: usize = 0x04e4_e790;
/// The title's compaction.
const COMPACT: usize = 0x0529_6600;
/// The pusher's only call site returns here (in 0x144e4df30).
const WRAP_RET: usize = 0x04e4_df4e;

/// (RVA, bytes, what): every byte relied on.
pub(crate) const CHECKS: &[(usize, &[u8], &str)] = &[
    // push r14; push rsi; push rdi; push rbx; sub rsp,0x28; mov r14,r9; mov rbx,r8; mov r8b,0x1a; mov r9b,0x20; mov rsi,rcx; call push
    (
        PUSHER,
        &[
            0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28, 0x4d, 0x89, 0xce, 0x4c, 0x89, 0xc3, 0x41, 0xb0, 0x1a, 0x41, 0xb1, 0x20, 0x48, 0x89, 0xce,
            0xe8, 0x63, 0x4d, 0xf5, 0xff,
        ],
        "type-0x1a pusher 0x144e4e010",
    ),
    // push rsi; sub rsp,0x20; movzx eax,word [rcx+0xc]; test eax,0x1000; jne release; and eax,0xefff; mov dword [rcx+8],0; mov byte [rcx+0xf],0; mov [rcx+0xc],ax
    (
        KILL,
        &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x0f, 0xb7, 0x41, 0x0c, 0xa9, 0x00, 0x10, 0x00, 0x00, 0x75, 0x1a, 0x25, 0xff, 0xef, 0x00, 0x00, 0xc7, 0x41, 0x08, 0x00,
            0x00, 0x00, 0x00, 0xc6, 0x41, 0x0f, 0x00, 0x66, 0x89, 0x41, 0x0c,
        ],
        "record kill 0x144e4e790",
    ),
    // its release branch: mov rsi,rcx; call 0x144dd1ca0
    (0x04e4_e7ba, &[0x48, 0x89, 0xce, 0xe8, 0xde, 0x34, 0xf8, 0xff], "record kill's release call"),
    (COMPACT, &[0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x18], "compact 0x145296600"),
    // the premise: grow stores the new cap with a 16-bit move (mov [r14+8],rbx; mov [r14+0x28],di)
    (0x04da_2eac, &[0x49, 0x89, 0x5e, 0x08, 0x66, 0x41, 0x89, 0x7e, 0x28], "grow's 16-bit cap store 0x144da2eb0"),
    // the premise: dedup keeps duplicate type-0x1a records (cmp bl,0x1a; je)
    (0x04e4_e59e, &[0x80, 0xfb, 0x1a, 0x74, 0xb8], "dedup's type-0x1a exemption 0x144e4e59e"),
    // the only call site: call 0x144e4e010 (returns to 0x144e4df4e)
    (0x04e4_df49, &[0xe8, 0xc2, 0x00, 0x00, 0x00], "the pusher's call site 0x144e4df49"),
];

/// A push is "near" when it would take `used` past this.
const NEAR: u32 = 0xff00;
/// Mode `1` kills the oldest live records down to this many live bytes.
const KEEP: u32 = 0x8000;
/// Sets are tracked from this many records.
const TRACK_FROM: u16 = 256;
const SLOTS: usize = 256;
const TOLD_MOST: u64 = 16;
const GROWTH_LINES_MOST: u64 = 256;
const RESET_LINES_MOST: u64 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Report,
    Act,
}

pub(crate) fn parse(v: Option<&str>) -> Option<Mode> {
    match v.map(str::trim).unwrap_or("") {
        "report" => Some(Mode::Report),
        "1" | "on" => Some(Mode::Act),
        _ => None,
    }
}

static PLACED: AtomicBool = AtomicBool::new(false);
static ACT: AtomicBool = AtomicBool::new(false);
static BASE: AtomicU64 = AtomicU64::new(0);
static SIZE: AtomicU64 = AtomicU64::new(0);
static TSC_PER_US: AtomicU64 = AtomicU64::new(3000);
static T0: Mutex<Option<Instant>> = Mutex::new(None);

static PUSHES: AtomicU64 = AtomicU64::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);
static NEAR_SEEN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static WOULD: AtomicU64 = AtomicU64::new(0);
static BROKEN: AtomicU64 = AtomicU64::new(0);
static AFTER_BAD: AtomicU64 = AtomicU64::new(0);
static GROWTH_LINES: AtomicU64 = AtomicU64::new(0);
static RESETS: AtomicU64 = AtomicU64::new(0);
static FULL_TABLE: AtomicU64 = AtomicU64::new(0);
/// The most `used` any set reached, and the most records.
static MAX_USED: AtomicU32 = AtomicU32::new(0);
static MAX_COUNT: AtomicU32 = AtomicU32::new(0);
/// The first approach: frame and milliseconds since start (0 = none).
static FIRST_NEAR_FRAME: AtomicU64 = AtomicU64::new(0);
static FIRST_NEAR_MS: AtomicU64 = AtomicU64::new(0);

/// Frames begun (`larp_gpu::frame`).
fn frames_begun() -> u64 {
    larp_gpu::frame::current()
}

#[inline]
fn tsc() -> u64 {
    // SAFETY: no requirements.
    unsafe { core::arch::x86_64::_rdtsc() }
}

fn secs() -> f64 {
    T0.lock().ok().and_then(|t| *t).map_or(0.0, |t| t.elapsed().as_secs_f64())
}

fn ex(a: u64) -> String {
    let (base, size) = (BASE.load(Relaxed), SIZE.load(Relaxed));
    if a >= base && a < base + size { format!("{:#x}", a - base + PREFERRED) } else { format!("{a:#x}") }
}

// ---- the set's header ----

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Head {
    pub base: u64,
    pub count: u16,
    pub used: u16,
    pub cap: u16,
    pub flags: u16,
}

pub(crate) fn head_from(b: &[u8; 0x30]) -> Head {
    Head {
        base: u64::from_le_bytes(b[8..16].try_into().unwrap_or([0; 8])),
        count: u16::from_le_bytes([b[0x24], b[0x25]]),
        used: u16::from_le_bytes([b[0x26], b[0x27]]),
        cap: u16::from_le_bytes([b[0x28], b[0x29]]),
        flags: u16::from_le_bytes([b[0x2a], b[0x2b]]),
    }
}

/// # Safety
/// `c` is a set the title is pushing into on this thread (mapped).
unsafe fn head(c: u64) -> Head {
    // SAFETY: the caller's promise.
    head_from(&unsafe { std::ptr::read_volatile(c as *const [u8; 0x30]) })
}

fn head_text(h: &Head) -> String {
    format!("count {} used {:#x} ({}) cap {:#x} flags {:#x} base {:#x}", h.count, h.used, h.used, h.cap, h.flags, h.base)
}

/// The records of `h` from the newest (base + cap - used) to the oldest:
/// (address, size, type); `None` when the walk breaks (a size < 0x10, a type
/// > 0x24, a record past base + cap, or sizes not summing to `used`).
pub(crate) fn records(h: &Head, rd: impl Fn(u64) -> [u8; 16]) -> Option<Vec<(u64, u8, u8)>> {
    if h.cap == 0 || h.used > h.cap || h.base < 1 << 16 || h.base >= 1 << 47 || u32::from(h.count) * 0x10 > u32::from(h.used) {
        return None;
    }
    let end = h.base + u64::from(h.cap);
    let mut pos = end - u64::from(h.used);
    let mut v = Vec::with_capacity(usize::from(h.count));
    for _ in 0..h.count {
        if pos + 0x10 > end {
            return None;
        }
        let r = rd(pos);
        let (size, ty) = (r[0xe], r[0xf]);
        if size < 0x10 || ty > 0x24 || pos + u64::from(size) > end {
            return None;
        }
        v.push((pos, size, ty));
        pos += u64::from(size);
    }
    (pos == end).then_some(v)
}

/// Which records to kill (oldest live first) so that the live bytes are at
/// most `keep`: their addresses, and the live bytes left.
pub(crate) fn oldest_to_kill(recs: &[(u64, u8, u8)], keep: u32) -> (Vec<u64>, u32) {
    let mut live: u32 = recs.iter().filter(|r| r.2 != 0).map(|r| u32::from(r.1)).sum();
    let mut kill = Vec::new();
    for &(at, size, ty) in recs.iter().rev() {
        if live <= keep {
            break;
        }
        if ty != 0 {
            kill.push(at);
            live -= u32::from(size);
        }
    }
    (kill, live)
}

// ---- tracked sets ----

struct Slot {
    c: AtomicU64,
    last_count: AtomicU16,
    marks: AtomicU16,
    /// Pushes since the last reset seen (or since tracked).
    since_reset: AtomicU64,
    reset_ms: AtomicU64,
    reset_frame: AtomicU64,
}

static TABLE: [Slot; SLOTS] = [const {
    Slot {
        c: AtomicU64::new(0),
        last_count: AtomicU16::new(0),
        marks: AtomicU16::new(0),
        since_reset: AtomicU64::new(0),
        reset_ms: AtomicU64::new(0),
        reset_frame: AtomicU64::new(0),
    }
}; SLOTS];

fn slot(c: u64, claim: bool) -> Option<&'static Slot> {
    let h = ((c >> 3).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize;
    for k in 0..16 {
        let s = &TABLE[(h + k) % SLOTS];
        let v = s.c.load(Relaxed);
        if v == c {
            return Some(s);
        }
        if v == 0 && claim && s.c.compare_exchange(0, c, AcqRel, Relaxed).is_ok() {
            s.reset_ms.store((secs() * 1e3) as u64, Relaxed);
            s.reset_frame.store(frames_begun(), Relaxed);
            return Some(s);
        }
    }
    if claim {
        FULL_TABLE.fetch_add(1, Relaxed);
    }
    None
}

/// The title function that called the pusher's only caller (two calls up),
/// read from the stack above the return slot; 0 if the slot is not the known one.
fn push_site(ret: u64, ret_slot: u64) -> u64 {
    let base = BASE.load(Relaxed);
    if ret != base + WRAP_RET as u64 {
        return 0;
    }
    // 0x144e4df30: push rsi; sub rsp,0x30; call -> its own return is 0x40 above.
    // SAFETY: this thread's stack, inside the caller's frame (checked return above).
    unsafe { ((ret_slot + 0x40) as *const u64).read_unaligned() }
}

fn observe(c: u64, h: &Head, site: u64) {
    MAX_USED.fetch_max(u32::from(h.used), Relaxed);
    MAX_COUNT.fetch_max(u32::from(h.count), Relaxed);
    let Some(s) = slot(c, h.count >= TRACK_FROM) else {
        return;
    };
    let last = s.last_count.swap(h.count, Relaxed);
    let frame = frames_begun();
    let ms = (secs() * 1e3) as u64;
    if h.count < last {
        // The set was cleared (or compacted, or the address reused) since the last push seen.
        let since = s.since_reset.swap(0, Relaxed);
        let was_ms = s.reset_ms.swap(ms, Relaxed);
        let was_frame = s.reset_frame.swap(frame, Relaxed);
        s.marks.store(0, Relaxed);
        if last >= TRACK_FROM && RESETS.fetch_add(1, Relaxed) < RESET_LINES_MOST {
            tracing::info!(
                "recset guard: reset seen: set {c:#x} count {last} -> {} at frame {frame} ({:.1} s); {since} pushes seen over {:.1} s / {} frames since the previous reset or tracking; {}",
                h.count,
                ms as f64 / 1e3,
                ms.saturating_sub(was_ms) as f64 / 1e3,
                frame.saturating_sub(was_frame),
                head_text(h)
            );
        }
    }
    s.since_reset.fetch_add(1, Relaxed);
    let mark = h.count / TRACK_FROM;
    if mark > 0 && mark > s.marks.load(Relaxed) {
        s.marks.store(mark, Relaxed);
        if GROWTH_LINES.fetch_add(1, Relaxed) < GROWTH_LINES_MOST {
            let since = s.since_reset.load(Relaxed);
            let dt = ms.saturating_sub(s.reset_ms.load(Relaxed)) as f64 / 1e3;
            tracing::info!(
                "recset guard: growth: set {c:#x} at {} records ({}) frame {frame} ({:.1} s); push site {}; {since} pushes in {dt:.1} s since the last reset or tracking ({:.2} a s, {:.3} a frame)",
                h.count,
                head_text(h),
                ms as f64 / 1e3,
                if site == 0 { "unknown".into() } else { ex(site) },
                since as f64 / dt.max(1e-3),
                since as f64 / (frame.saturating_sub(s.reset_frame.load(Relaxed)).max(1)) as f64,
            );
        }
    }
}

// ---- the routine ----

thread_local! {
    static BUSY: Cell<bool> = const { Cell::new(false) };
}

type TitleFn = unsafe extern "C" fn(u64);

/// What a near push asks of the title (mode `1`): the records to kill, the
/// header before, and the frame / time / site for the line.
struct Plan {
    kill: Vec<u64>,
    before: Head,
    frame: u64,
    ms: u64,
    site: u64,
}

/// Entry of the type-0x1a pusher (rcx = the set).
unsafe extern "C" fn e_pusher(regs: *mut Regs) {
    if BUSY.try_with(Cell::get).unwrap_or(true) {
        return;
    }
    let t0 = tsc();
    // SAFETY: the thunk's registers.
    let (c, ret, ret_slot) = unsafe { ((*regs).rcx, (*regs).ret, (&raw const (*regs).ret) as u64) };
    // Our part: observe, and decide (nothing of the title's runs in here).
    let plan = crate::hookguard::guard("recset guard: pusher entry", || {
        PUSHES.fetch_add(1, Relaxed);
        if c == 0 || c & 7 != 0 || c >= 1 << 47 {
            return None;
        }
        // SAFETY: the set the title is pushing into on this thread.
        let h = unsafe { head(c) };
        let site = if h.count >= TRACK_FROM { push_site(ret, ret_slot) } else { 0 };
        observe(c, &h, site);
        if u32::from(h.used) + 0x30 > NEAR {
            // SAFETY: as above; this thread's own push.
            unsafe { near(c, &h, site) }
        } else {
            None
        }
    });
    if let Some(plan) = plan {
        // The title's own kill and compact, outside the catch.
        let _ = BUSY.try_with(|b| b.set(true));
        let base = BASE.load(Relaxed) as usize;
        // SAFETY: the title's own functions (bytes checked at install), on
        // the pushing thread, on records of this set (walked in `near`).
        let (kill_fn, compact_fn): (TitleFn, TitleFn) = unsafe { (std::mem::transmute(base + KILL), std::mem::transmute(base + COMPACT)) };
        for &at in &plan.kill {
            // SAFETY: a live record of this set (see above).
            unsafe { kill_fn(at) };
        }
        // SAFETY: as above.
        unsafe { compact_fn(c) };
        let _ = BUSY.try_with(|b| b.set(false));
        crate::hookguard::guard("recset guard: after compact", || {
            // SAFETY: as above.
            unsafe { acted(c, &plan) }
        });
    }
    TICKS.fetch_add(tsc().wrapping_sub(t0), Relaxed);
}

/// A push that would take the set past 0xff00 bytes: logs, and in mode
/// `1` returns what the title is to do.
///
/// # Safety
/// `c` is the set this thread is pushing into, inside the pusher's entry.
unsafe fn near(c: u64, h: &Head, site: u64) -> Option<Plan> {
    NEAR_SEEN.fetch_add(1, Relaxed);
    let frame = frames_begun();
    let ms = (secs() * 1e3) as u64;
    if FIRST_NEAR_FRAME.compare_exchange(0, frame.max(1), Relaxed, Relaxed).is_ok() {
        FIRST_NEAR_MS.store(ms, Relaxed);
    }
    // SAFETY: reads inside [base, base + cap) of the set's own buffer (checked in `records`).
    let Some(recs) = records(h, |at| unsafe { std::ptr::read_volatile(at as *const [u8; 16]) }) else {
        if BROKEN.fetch_add(1, Relaxed) < TOLD_MOST {
            tracing::warn!("recset guard: set {c:#x} near the 16-bit limit but its walk is broken already (nothing done): {} frame {frame}", head_text(h));
        }
        return None;
    };
    let live: u32 = recs.iter().filter(|r| r.2 != 0).map(|r| u32::from(r.1)).sum();
    if live + 0x30 <= NEAR {
        // Dead records the title's own compaction will reclaim at the next full reserve.
        return None;
    }
    let (kill, left) = oldest_to_kill(&recs, KEEP);
    if !ACT.load(Relaxed) {
        let n = WOULD.fetch_add(1, Relaxed) + 1;
        if n <= TOLD_MOST {
            let text = format!(
                "recset guard: WOULD REFUSE {n} (report): set {c:#x} frame {frame} ({:.1} s): {}; live {live:#x}; `1` would drop the oldest {} records (live left {left:#x}) and compact; push site {}",
                ms as f64 / 1e3,
                head_text(h),
                kill.len(),
                if site == 0 { "unknown".into() } else { ex(site) }
            );
            eprintln!("{text}");
            tracing::warn!("{text}");
        }
        return None;
    }
    Some(Plan { kill, before: *h, frame, ms, site })
}

/// After the title's kill and compact ran on `c` (mode `1`): the check and
/// the line.
///
/// # Safety
/// As [`near`].
unsafe fn acted(c: u64, plan: &Plan) {
    // SAFETY: the caller's promise.
    let after = unsafe { head(c) };
    // SAFETY: as above.
    let ok = records(&after, |at| unsafe { std::ptr::read_volatile(at as *const [u8; 16]) }).is_some() && u32::from(after.used) + 0x30 <= NEAR;
    if !ok {
        AFTER_BAD.fetch_add(1, Relaxed);
    }
    let n = REFUSED.fetch_add(1, Relaxed) + 1;
    DROPPED.fetch_add(plan.kill.len() as u64, Relaxed);
    if n <= TOLD_MOST || !ok {
        let text = format!(
            "recset guard: recset_guard_refused {n}: set {c:#x} frame {} ({:.1} s): before {}; dropped the oldest {} records (title kill 0x144e4e790) and compacted (0x145296600): after {}{}; push site {}",
            plan.frame,
            plan.ms as f64 / 1e3,
            head_text(&plan.before),
            plan.kill.len(),
            head_text(&after),
            if ok { "" } else { " (AFTER CHECK FAILED)" },
            if plan.site == 0 { "unknown".into() } else { ex(plan.site) }
        );
        eprintln!("{text}");
        tracing::warn!("{text}");
    }
}

// ---- install and lines ----

/// Compares every byte relied on (`checks`) in the image at `base` of
/// `size` bytes; the differences, as text.
pub(crate) fn differences(base: usize, size: usize, checks: &[(usize, &[u8], &str)]) -> Vec<String> {
    let mut bad = Vec::new();
    for &(rva, want, what) in checks {
        if rva + want.len() > size {
            bad.push(format!("{:#x} ({what}): outside the image", rva as u64 + PREFERRED));
            continue;
        }
        // SAFETY: inside the mapped image (size checked).
        let got = unsafe { std::slice::from_raw_parts((base + rva) as *const u8, want.len()) };
        if got != want {
            bad.push(format!("{:#x} ({what}): {got:02x?}, wanted {want:02x?}", rva as u64 + PREFERRED));
        }
    }
    bad
}

/// Places the hook if `LARP_RECSET_GUARD` is set; nothing otherwise. Only
/// for the build the base's hook tables know (`known_build`), and only if
/// every byte relied on is as expected. Install it after every other hook
/// of the title's code so its byte checks see what they leave.
///
/// # Safety
/// `base` is the mapped title image of `size` bytes and no title thread runs yet.
pub unsafe fn install(base: usize, size: usize, known_build: bool) {
    let Some(mode) = parse(std::env::var("LARP_RECSET_GUARD").ok().as_deref()) else {
        return;
    };
    if !known_build {
        tracing::warn!("recset guard (LARP_RECSET_GUARD): not a build the hook tables know; nothing placed");
        return;
    }
    if size < COMPACT + 0x200 {
        tracing::warn!("recset guard (LARP_RECSET_GUARD): the image is too small for its places; nothing placed");
        return;
    }
    let bad = differences(base, size, CHECKS);
    if !bad.is_empty() {
        let text = format!("recset guard (LARP_RECSET_GUARD): the image's bytes differ from the known build's; nothing placed: {}", bad.join("; "));
        eprintln!("{text}");
        tracing::error!("{text}");
        return;
    }
    let (t0, i0) = (tsc(), Instant::now());
    std::thread::sleep(Duration::from_millis(20));
    TSC_PER_US.store((tsc().wrapping_sub(t0) / (i0.elapsed().as_micros() as u64).max(1)).max(1), Relaxed);
    BASE.store(base as u64, Relaxed);
    SIZE.store(size as u64, Relaxed);
    ACT.store(mode == Mode::Act, Relaxed);
    if let Ok(mut t) = T0.lock() {
        *t = Some(Instant::now());
    }
    // SAFETY: the caller's promise; the prologue is compared again there.
    if let Err(e) = unsafe { callhook::hook_entry(base + PUSHER, &PUSHER_PROLOGUE, e_pusher) } {
        tracing::warn!(error = %e, "recset guard (LARP_RECSET_GUARD): the pusher hook was not placed; nothing placed");
        return;
    }
    PLACED.store(true, Relaxed);
    tracing::info!(
        "recset guard (LARP_RECSET_GUARD={}): image bytes as expected ({} places); entry hook at the type-0x1a pusher 0x144e4e010; {}; a `recset guard:` line every 5 s",
        if mode == Mode::Act { "1" } else { "report" },
        CHECKS.len(),
        if mode == Mode::Act {
            "a push past 0xff00 live bytes drops the set's oldest records (title kill 0x144e4e790) down to 0x8000 and compacts it (title 0x145296600) first"
        } else {
            "report only: nothing changed"
        }
    );
    let _ = std::thread::Builder::new().name("larp-recguard".into()).spawn(line_loop);
}

fn biggest() -> String {
    let mut v: Vec<(u16, u64)> = TABLE
        .iter()
        .filter_map(|s| {
            let c = s.c.load(Relaxed);
            (c != 0).then(|| (s.last_count.load(Relaxed), c))
        })
        .collect();
    v.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let t: Vec<String> = v.iter().take(4).map(|(n, c)| format!("{c:#x} {n}")).collect();
    if t.is_empty() { "-".into() } else { t.join(", ") }
}

fn text(pushes_per_s: f64, ms_per_frame: f64) -> String {
    let first = match FIRST_NEAR_FRAME.load(Relaxed) {
        0 => "none".into(),
        f => format!("frame {f} ({:.1} s)", FIRST_NEAR_MS.load(Relaxed) as f64 / 1e3),
    };
    format!(
        "recset_guard_refused {} (records dropped {}; MUST BE 0: after-check failed {}), recset_guard_would {} | 0x1a pushes/s {pushes_per_s:.0}, near pushes {}, broken sets {}, first approach {first}, most used {:#x}, most records {}, resets seen {}, sets tracked (biggest: {}), table full {} | cost {ms_per_frame:.4} ms a frame (hook, measured)",
        REFUSED.load(Relaxed),
        DROPPED.load(Relaxed),
        AFTER_BAD.load(Relaxed),
        WOULD.load(Relaxed),
        NEAR_SEEN.load(Relaxed),
        BROKEN.load(Relaxed),
        MAX_USED.load(Relaxed),
        MAX_COUNT.load(Relaxed),
        RESETS.load(Relaxed),
        biggest(),
        FULL_TABLE.load(Relaxed),
    )
}

fn line_loop() {
    let (mut p0, mut k0, mut f0, mut t) = (PUSHES.load(Relaxed), TICKS.load(Relaxed), frames_begun(), Instant::now());
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let (p1, k1, f1) = (PUSHES.load(Relaxed), TICKS.load(Relaxed), frames_begun());
        let s = t.elapsed().as_secs_f64().max(1e-3);
        t = Instant::now();
        let frames = f1.saturating_sub(f0).max(1) as f64;
        let ms = k1.wrapping_sub(k0) as f64 / TSC_PER_US.load(Relaxed).max(1) as f64 / 1e3 / frames;
        let pushes = p1.wrapping_sub(p0) as f64 / s;
        (p0, k0, f0) = (p1, k1, f1);
        tracing::info!("recset guard: {s:.1} s: {}", text(pushes, ms));
    }
}

/// The end-of-run summary.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some("0")), None);
        assert_eq!(parse(Some("report")), Some(Mode::Report));
        assert_eq!(parse(Some(" 1 ")), Some(Mode::Act));
    }

    /// A set of `n` type-0x1a records (newest first) in a fake buffer.
    fn set(n: usize, cap: u16) -> (Vec<u8>, Head) {
        let mut buf = vec![0u8; usize::from(cap)];
        let used = n * 0x30;
        let start = usize::from(cap) - used;
        for i in 0..n {
            let at = start + i * 0x30;
            buf[at + 0xe] = 0x30;
            buf[at + 0xf] = 0x1a;
        }
        let base = 0x10_0000u64;
        (buf, Head { base, count: n as u16, used: used as u16, cap, flags: 0x5000 })
    }

    fn rd(buf: &[u8], base: u64) -> impl Fn(u64) -> [u8; 16] + '_ {
        move |at| {
            let o = (at - base) as usize;
            buf[o..o + 16].try_into().unwrap()
        }
    }

    #[test]
    fn walk_and_oldest_half() {
        let (buf, h) = set(1364, 0xffe0);
        let recs = records(&h, rd(&buf, h.base)).unwrap();
        assert_eq!(recs.len(), 1364);
        let (kill, left) = oldest_to_kill(&recs, KEEP);
        assert!(left <= KEEP && left + 0x30 > KEEP);
        assert_eq!(kill[0], recs.last().unwrap().0);
        assert_eq!(kill.len() + (left / 0x30) as usize, 1364);
    }

    #[test]
    fn broken_walk_is_refused() {
        let (mut buf, h) = set(10, 0x200);
        let start = 0x200 - 10 * 0x30;
        buf[start + 0x30 + 0xe] = 0x08;
        assert!(records(&h, rd(&buf, h.base)).is_none());
        let (buf, mut h) = set(10, 0x200);
        h.count = 11;
        assert!(records(&h, rd(&buf, h.base)).is_none());
    }
}
