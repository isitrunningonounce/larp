//! GIMZZY: extend the title watchdog heartbeat during a known layer wait.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const AFTER: Duration = Duration::from_secs(10);
const MAX_FEEDS: u32 = 300;

pub(super) struct Watcher {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The returned guard must be dropped before the image that owns the heartbeat.
pub(super) fn start(heartbeat: Option<usize>) -> Option<Watcher> {
    let act = match std::env::var("LARP_FEED_ON_STALL").ok().as_deref().map(str::trim) {
        Some("report") => false,
        Some("1" | "on") => true,
        _ => return None,
    };
    let heartbeat = heartbeat?;
    let (stop, stopped) = mpsc::channel();
    let thread = thread::Builder::new().name("larp-stall-feed".into()).spawn(move || {
        let mut frame = larp_gpu::frame::current();
        let mut since = Instant::now();
        let mut feeds = 0;
        while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(Duration::from_secs(1)) {
            let current = larp_gpu::frame::current();
            if frame != current {
                if feeds > 0 {
                    tracing::info!(feeds, elapsed = ?since.elapsed(), "stall feed: frames resumed");
                }
                frame = current;
                since = Instant::now();
                feeds = 0;
            }
            if since.elapsed() < AFTER || feeds >= MAX_FEEDS || !larp_gpu::our_wait_open() {
                continue;
            }
            if feeds == 0 {
                tracing::warn!(act, "stall feed: no new frame and a layer wait is open");
            }
            if act {
                // SAFETY: the loader found the known build's aligned atomic
                // heartbeat. The watcher is joined before the image is dropped.
                unsafe { (*(heartbeat as *const AtomicU64)).fetch_add(1, Ordering::Relaxed) };
            }
            feeds += 1;
            if feeds == MAX_FEEDS {
                tracing::warn!(act, "stall feed: reached the per-stall limit");
            }
        }
    }).inspect_err(|error| tracing::warn!(%error, "stall feed: could not start watcher")).ok()?;
    Some(Watcher { stop, thread: Some(thread) })
}
