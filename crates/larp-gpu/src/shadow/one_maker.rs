//! GIMZZY: let concurrent requests reuse the copy being made for a buffer.

use std::collections::HashMap;
use std::sync::{Condvar, LazyLock, Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::Duration;

type Key = (u64, u64, usize, bool);

static MAKERS: LazyLock<Mutex<HashMap<Key, ThreadId>>> = LazyLock::new(Mutex::default);
static FINISHED: Condvar = Condvar::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Report,
    Live,
}

pub(super) enum Turn {
    Make(Option<Maker>),
    Retry,
}

pub(super) struct Maker(Key);

impl Drop for Maker {
    fn drop(&mut self) {
        MAKERS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
        FINISHED.notify_all();
    }
}

pub(super) fn turn(key: Key) -> Turn {
    static MODE: OnceLock<Mode> = OnceLock::new();
    let mode = *MODE.get_or_init(|| match std::env::var("LARP_ONE_MAKER").ok().as_deref().map(str::trim) {
        Some("report") => Mode::Report,
        Some("1" | "on") => Mode::Live,
        _ => Mode::Off,
    });
    if mode == Mode::Off {
        return Turn::Make(None);
    }

    let current = thread::current().id();
    let mut makers = MAKERS.lock().unwrap_or_else(|e| e.into_inner());
    match makers.get(&key) {
        None => {
            makers.insert(key, current);
            Turn::Make(Some(Maker(key)))
        }
        Some(owner) if *owner == current => Turn::Make(None),
        Some(_) if mode == Mode::Report => {
            tracing::debug!("one maker: a buffer copy is already being made");
            Turn::Make(None)
        }
        Some(_) => {
            // An allocation waiting on a different resource must not block
            // its dependent requests indefinitely. The old path can race
            // safely and checks the buffer map again before publishing.
            let (makers, _) = FINISHED
                .wait_timeout_while(makers, Duration::from_millis(200), |makers| makers.contains_key(&key))
                .unwrap_or_else(|e| e.into_inner());
            if makers.contains_key(&key) { Turn::Make(None) } else { Turn::Retry }
        }
    }
}
