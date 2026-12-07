//! Jobs of ours on the title's main thread at a frame boundary (ported from
//! the old layer's `titlecalls.rs`, 6 Dec), so the title's own entity
//! matrix setter can be called where and when the title calls it, and its
//! globals written between two of its updates. Only installed with
//! `LARP_DRIVE_BENCH=1` (the moving benchmark, [`super`]).
//!
//! The boundary: the one call of the per-frame update `Frame_State3Update`
//! (`0x140812620`) at `0x1453ec03b`, in the frame state machine
//! `0x1453ebfe0` (state 3, phase 1), is redirected through
//! [`larp_loader::callhook::redirect_call`]: our routine runs first, then the
//! update, with the registers, flags and stack the title had. Our routine
//! runs the per-frame routine (the fly) and at most [`MOST_PER_FRAME`]
//! queued jobs, on the thread that runs the update, before any of that
//! frame's update work.
//!
//! The 5 bytes at the call site are checked to be `call 0x140812620` first;
//! another build changes nothing, and the jobs are refused. There is no guard
//! around a call of title code: a fault in it is the title's crash. Every job
//! is logged before it runs.

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use larp_loader::callhook::{self, Regs};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

const PREFERRED: usize = 0x1_4000_0000;
/// `call 0x140812620` (`Frame_State3Update`) in `0x1453ebfe0`.
const STATE3_CALL_SITE: usize = 0x053e_c03b;
const STATE3_UPDATE: usize = 0x0081_2620;
/// The most jobs run at one boundary.
const MOST_PER_FRAME: usize = 4;
/// How long a job that started is waited for after the caller's time-out.
const FINISH_MOST: Duration = Duration::from_secs(10);

/// A job's state: queued, taken by the main thread, or given up by its caller.
const WAITING: u8 = 0;
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

struct Job {
    what: &'static str,
    run: Box<dyn FnOnce() + Send>,
}

static QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
/// Jobs queued and not yet taken (looked at before the lock, every frame).
static QUEUED: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);
/// The thread the boundary first ran on (0: not yet); jobs run there only.
static THREAD: AtomicU32 = AtomicU32::new(0);
/// Boundaries passed on that thread.
static FRAMES: AtomicU64 = AtomicU64::new(0);
/// Boundaries passed on any other thread (none expected; no job runs there).
static ELSEWHERE: AtomicU64 = AtomicU64::new(0);
static RAN: AtomicU64 = AtomicU64::new(0);
static PANICKED: AtomicU64 = AtomicU64::new(0);

/// Whether the boundary is installed.
pub(super) fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// Boundaries passed so far (on the main thread).
pub(super) fn frames() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// Refuses unless the boundary is installed.
pub(super) fn ready() -> Result<(), String> {
    if !installed() {
        return Err("refused: the frame boundary is not installed (the bytes at 0x1453ec03b are not `call 0x140812620`: see the log); nothing written or called".into());
    }
    Ok(())
}

/// Installs the frame boundary.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub(super) unsafe fn install(base: usize) {
    // SAFETY: the caller's promise; `redirect_call` checks the 5 bytes are
    // `call 0x140812620` and changes nothing otherwise.
    match unsafe { callhook::redirect_call(base + STATE3_CALL_SITE, base + STATE3_UPDATE, boundary) } {
        Ok(()) => {
            INSTALLED.store(true, Ordering::Release);
            tracing::info!(
                site = format_args!("{:#x}", PREFERRED + STATE3_CALL_SITE),
                target = format_args!("{:#x}", PREFERRED + STATE3_UPDATE),
                "drive bench (LARP_DRIVE_BENCH): the frame boundary is installed (jobs run before each per-frame update, on its thread, {MOST_PER_FRAME} at the most)"
            );
        }
        Err(e) => tracing::warn!(
            error = %e,
            "drive bench (LARP_DRIVE_BENCH): the frame boundary is not installed: the call at 0x1453ec03b differs (another build?); nothing changed, the benchmark will stop"
        ),
    }
}

/// Runs before each call of the per-frame update, on its thread.
unsafe extern "C" fn boundary(_regs: *mut Regs) {
    // SAFETY: no preconditions.
    let me = unsafe { GetCurrentThreadId() };
    match THREAD.compare_exchange(0, me, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            tracing::info!(thread = me, "drive bench: the frame boundary first ran on this thread (the per-frame update's); jobs run on it only");
        }
        Err(first) if first != me => {
            if ELSEWHERE.fetch_add(1, Ordering::Relaxed) == 0 {
                tracing::warn!(thread = me, first, "drive bench: the frame boundary ran on another thread too; no job runs there");
            }
            return;
        }
        Err(_) => {}
    }
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    if TICKING.load(Ordering::Acquire) {
        tick(frame);
    }
    if QUEUED.load(Ordering::Acquire) == 0 {
        return;
    }
    for _ in 0..MOST_PER_FRAME {
        let job = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(job) = job else { break };
        QUEUED.fetch_sub(1, Ordering::AcqRel);
        let what = job.what;
        tracing::info!("drive bench: {what} runs on the main thread (frame {frame})");
        let started = Instant::now();
        match std::panic::catch_unwind(AssertUnwindSafe(job.run)) {
            Ok(()) => {
                RAN.fetch_add(1, Ordering::Relaxed);
                tracing::info!("drive bench: {what} done in {:.3} ms", started.elapsed().as_secs_f64() * 1000.0);
            }
            Err(_) => {
                PANICKED.fetch_add(1, Ordering::Relaxed);
                tracing::warn!("drive bench: {what} panicked (ours, not the title's); the frame goes on");
            }
        }
    }
}

/// A routine run at every boundary until it answers `false` (the fly).
type Tick = Box<dyn FnMut(u64) -> bool + Send>;
static TICK: Mutex<Option<(&'static str, Tick)>> = Mutex::new(None);
/// Whether [`TICK`] holds a routine (looked at before the lock, every frame).
static TICKING: AtomicBool = AtomicBool::new(false);

/// Runs the per-frame routine once; drops it when it is done or panicked.
fn tick(frame: u64) {
    let mut held = TICK.lock().unwrap_or_else(|e| e.into_inner());
    let Some((what, routine)) = held.as_mut() else {
        TICKING.store(false, Ordering::Release);
        return;
    };
    let what = *what;
    let more = match std::panic::catch_unwind(AssertUnwindSafe(|| routine(frame))) {
        Ok(more) => more,
        Err(_) => {
            PANICKED.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("drive bench: the per-frame {what} panicked (ours, not the title's); it is dropped and the frame goes on");
            false
        }
    };
    if !more {
        *held = None;
        TICKING.store(false, Ordering::Release);
        tracing::info!("drive bench: the per-frame {what} ended (frame {frame})");
    }
}

/// Installs `routine` to run at every boundary on the main thread, before the
/// queued jobs, until it answers `false` or [`end_per_frame`]. Refuses while
/// another one runs.
pub(super) fn run_per_frame(what: &'static str, routine: impl FnMut(u64) -> bool + Send + 'static) -> Result<(), String> {
    ready()?;
    let mut held = TICK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((other, _)) = held.as_ref() {
        return Err(format!("refused: the per-frame {other} still runs; nothing changed"));
    }
    *held = Some((what, Box::new(routine)));
    TICKING.store(true, Ordering::Release);
    tracing::info!("drive bench: the per-frame {what} runs from the next boundary on (frame {})", frames() + 1);
    Ok(())
}

/// Drops the per-frame routine, if any (it never runs again once this returns).
pub(super) fn end_per_frame() -> bool {
    let mut held = TICK.lock().unwrap_or_else(|e| e.into_inner());
    TICKING.store(false, Ordering::Release);
    held.take().is_some()
}

/// What a job returned, the boundary it ran at, and how long the caller waited.
pub(super) struct Ran<T> {
    pub(super) value: T,
    pub(super) frame: u64,
    pub(super) waited: Duration,
}

/// Queues `job` for the title's main thread and waits up to `timeout` for
/// it. A job not taken by then is cancelled and never runs; one already
/// running is waited for up to [`FINISH_MOST`] more.
pub(super) fn run_on_main<T: Send + 'static>(
    what: &'static str,
    timeout: Duration,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<Ran<T>, String> {
    ready()?;
    let state = Arc::new(AtomicU8::new(WAITING));
    let (tx, rx) = std::sync::mpsc::channel::<(T, u64)>();
    let mine = Arc::clone(&state);
    let run: Box<dyn FnOnce() + Send> = Box::new(move || {
        // Not when the caller gave it up.
        if mine.compare_exchange(WAITING, STARTED, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        let value = job();
        let _ = tx.send((value, FRAMES.load(Ordering::Relaxed)));
    });
    // Counted first, so the count is never below the queue's length.
    QUEUED.fetch_add(1, Ordering::AcqRel);
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(Job { what, run });
    let asked = Instant::now();
    let got = match rx.recv_timeout(timeout) {
        Err(RecvTimeoutError::Timeout) => {
            if state.compare_exchange(WAITING, CANCELLED, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return Err(format!(
                    "{what}: not taken by the main thread within {} ms (no per-frame update meanwhile: a menu, a load, a pause?; {} boundaries so far); cancelled, so it never runs",
                    timeout.as_millis(),
                    frames()
                ));
            }
            rx.recv_timeout(FINISH_MOST)
        }
        other => other,
    };
    match got {
        Ok((value, frame)) => Ok(Ran { value, frame, waited: asked.elapsed() }),
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "{what}: started on the main thread but not finished {} s later (the title may be stuck in the call)",
            (timeout + FINISH_MOST).as_secs()
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err(format!("{what}: ended on the main thread without a result (a panic of ours: see the log)"))
        }
    }
}

/// The boundary's state and how often it ran in the last second (sleeps 1 s).
pub(super) fn status() -> (String, u64) {
    let before = frames();
    std::thread::sleep(Duration::from_secs(1));
    let after = frames();
    let thread = THREAD.load(Ordering::Acquire);
    (
        format!(
            "calls: boundary {}; thread {}; {after} boundaries so far, {} in the last second; {} on other threads (no job runs there); {} jobs run, {} panicked, {} queued now",
            if installed() { "installed at 0x1453ec03b (call of 0x140812620)" } else { "not installed" },
            if thread == 0 { "none yet".to_string() } else { thread.to_string() },
            after - before,
            ELSEWHERE.load(Ordering::Relaxed),
            RAN.load(Ordering::Relaxed),
            PANICKED.load(Ordering::Relaxed),
            QUEUED.load(Ordering::Relaxed),
        ),
        after - before,
    )
}

/// A title function of up to five integer arguments (Microsoft x64
/// convention: rcx, rdx, r8, r9, the fifth at [rsp+0x20]; the compiler
/// builds all of it). A `bool` argument is read from the low byte.
pub(super) type TitleFn5 = unsafe extern "system" fn(u64, u64, u64, u64, u64) -> u64;

/// Calls the title function at `at` with `args`.
///
/// # Safety
/// `at` is the entry of a title function taking at most five integer
/// arguments, `args` are valid ones for it, and it may be called on this
/// thread now (no guard: a fault in it ends the process).
pub(super) unsafe fn call5(at: usize, args: [u64; 5]) -> u64 {
    // SAFETY: the caller's promise that `at` is such a function.
    let f = unsafe { std::mem::transmute::<usize, TitleFn5>(at) };
    let [a, b, c, d, e] = args;
    // SAFETY: the caller's promise.
    unsafe { f(a, b, c, d, e) }
}
