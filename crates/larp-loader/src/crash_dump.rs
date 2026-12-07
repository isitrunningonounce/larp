//! A memory dump of the process when an exception nobody handles is about
//! to end it, next to the crash log, so a crash can be studied in a
//! debugger (WinDbg, Visual Studio) and not from its registers alone.
//!
//! `LARP_CRASH_DUMP`:
//! - `1` or `small`: threads and their stacks, the memory
//!   their registers and stacks point at, the modules' data sections (the
//!   title's globals among them) and the address space's layout. About
//!   250 MB on 1.0.2.1 in the world.
//! - `full`: all of the process's memory, as large as the process (often
//!   over 10 GB).
//! - unset or `0`: none.
//!
//! The dump is written by a thread of its own, `larp-crash-dump`, made when
//! the crash log is set up ([`prepare`]) and parked until a crash wakes it:
//! at crash time no thread is started, so no `DllMain` runs under the
//! loader lock and the faulting thread allocates nothing, and the dump gets
//! a fresh stack (the faulting thread may have none left). The faulting
//! thread waits for it a bounded time ([`Kind::wait_ms`]) and then goes on to
//! the title's filter either way, so a crash that left a lock held ends the
//! process, perhaps without a dump, rather than hanging it. That thread is
//! in the dump too, as one more thread, in `MiniDumpWriteDump`; the
//! exception's thread is the one that faulted. It is written as `….dmp.part` and named `….dmp` only once it is whole,
//! so a process ended while writing (the title's watchdog, during a long
//! `full` dump) leaves no cut-off file that looks like a dump. The newest
//! [`KEEP`] dumps are kept; older ones, and leftover parts, are deleted.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};

use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, EXCEPTION_POINTERS, EXCEPTION_RECORD, MINIDUMP_EXCEPTION_INFORMATION, MINIDUMP_TYPE, MiniDumpWithDataSegs,
    MiniDumpWithFullMemory, MiniDumpWithFullMemoryInfo, MiniDumpWithHandleData,
    MiniDumpWithIndirectlyReferencedMemory, MiniDumpWithThreadInfo, MiniDumpWithUnloadedModules,
    MiniDumpWriteDump,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, INFINITE, SetEvent,
    WaitForSingleObject,
};

/// Dumps kept in the folder; the oldest beyond these are deleted.
const KEEP: usize = 3;
/// The file names' start, to find our dumps among other files.
const PREFIX: &str = "crash-";
/// A dump being written, until it is whole.
const PART: &str = ".part";
/// The dump thread's stack.
const STACK: usize = 1 << 20;

/// What `LARP_CRASH_DUMP` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Off,
    Small,
    Full,
}

impl Kind {
    /// Unknown values leave the dump disabled.
    pub(crate) fn parse(value: Option<&str>) -> Kind {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("full") => Kind::Full,
            Some("1" | "small") => Kind::Small,
            _ => Kind::Off,
        }
    }

    /// How long the faulting thread waits for the dump: a `small` one took
    /// seconds on a real crash, a `full` one of a large process minutes; a
    /// lock the crash left held is never freed, so neither waits forever.
    fn wait_ms(self) -> u32 {
        match self {
            Kind::Full => 20 * 60 * 1000,
            _ => 2 * 60 * 1000,
        }
    }

    fn from_env() -> Kind {
        Kind::parse(std::env::var("LARP_CRASH_DUMP").ok().as_deref())
    }

    fn flags(self) -> MINIDUMP_TYPE {
        let common = MiniDumpWithThreadInfo
            | MiniDumpWithUnloadedModules
            | MiniDumpWithHandleData
            | MiniDumpWithFullMemoryInfo;
        match self {
            Kind::Full => common | MiniDumpWithFullMemory,
            _ => common | MiniDumpWithDataSegs | MiniDumpWithIndirectlyReferencedMemory,
        }
    }
}

/// A Win32 event, auto-reset; never closed (it lives for the process).
#[derive(Clone, Copy)]
struct Event(HANDLE);
// SAFETY: an event handle may be used from any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Event {
    fn new() -> Result<Event, String> {
        // SAFETY: no name, no security attributes: a fresh unnamed event.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(format!("CreateEventW: {}", std::io::Error::last_os_error()));
        }
        Ok(Event(handle))
    }

    fn set(self) {
        // SAFETY: our own live event.
        unsafe { SetEvent(self.0) };
    }

    /// Whether it was set within `ms`.
    fn wait(self, ms: u32) -> bool {
        // SAFETY: as above.
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

/// DbgHelp requires the Windows x64 context to be aligned to 16 bytes.
#[repr(align(16))]
struct AlignedContext(CONTEXT);

struct Fault {
    thread: u32,
    exception: Option<(EXCEPTION_RECORD, AlignedContext)>,
}

// SAFETY: only the scalar address in EXCEPTION_RECORD is retained for the
// dump. The linked exception record pointer is cleared before publication.
unsafe impl Send for Fault {}

/// The parked dump thread and what passes between it and the faulting one.
struct Worker {
    kind: Kind,
    /// Set by the faulting thread: write the dump.
    ask: Event,
    /// Set by the dump thread: written, or not.
    done: Event,
    /// The faulting thread, and its `EXCEPTION_POINTERS`.
    fault: Mutex<Option<Fault>>,
    result: Mutex<Option<Result<(PathBuf, u64), String>>>,
}

impl Worker {
    /// Makes the dump thread for `folder`, parked until [`Worker::dump`].
    /// Never freed: it lives for the process.
    fn start(folder: PathBuf, kind: Kind) -> Result<&'static Worker, String> {
        let worker: &'static Worker = Box::leak(Box::new(Worker {
            kind,
            ask: Event::new()?,
            done: Event::new()?,
            fault: Mutex::new(None),
            result: Mutex::new(None),
        }));
        std::thread::Builder::new()
            .name("larp-crash-dump".into())
            .stack_size(STACK)
            .spawn(move || {
                loop {
                    worker.ask.wait(INFINITE);
                    let Some(mut fault) = worker.fault.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                        continue;
                    };
                    let pointers = fault.exception.as_mut().map(|(record, context)| EXCEPTION_POINTERS {
                        ExceptionRecord: record,
                        ContextRecord: &mut context.0,
                    });
                    let info = pointers.as_ref().map_or(std::ptr::null(), |p| p);
                    // SAFETY: the worker owns the snapshot throughout the call.
                    let result = unsafe { write_to(&folder, worker.kind, fault.thread, info) };
                    *worker.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                    worker.done.set();
                }
            })
            .map_err(|e| format!("no thread for the dump: {e}"))?;
        Ok(worker)
    }

    /// Has the dump thread write the dump of exception `info` on thread
    /// `thread`, and waits for it at most `wait_ms`.
    ///
    /// # Safety
    /// `info` is null or valid until this returns.
    unsafe fn dump(&self, thread: u32, info: *const EXCEPTION_POINTERS, wait_ms: u32) -> Result<(PathBuf, u64), String> {
        // SAFETY: the caller holds the OS exception details live here.
        // Keep a snapshot so the dump worker can finish after a timeout.
        let exception = unsafe { info.as_ref() }.and_then(|pointers| unsafe {
            let mut record = *pointers.ExceptionRecord.as_ref()?;
            record.ExceptionRecord = std::ptr::null_mut();
            let context = AlignedContext(*pointers.ContextRecord.as_ref()?);
            Some((record, context))
        });
        *self.fault.lock().unwrap_or_else(|e| e.into_inner()) = Some(Fault { thread, exception });
        self.ask.set();
        if !self.done.wait(wait_ms) {
            return Err(format!(
                "the dump was not written within {} s (a lock the crash left held?); left to finish if it can",
                wait_ms / 1000
            ));
        }
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| Err("the dump's thread gave no result".into()))
    }
}

/// The dump thread, or why there is none.
static WORKER: OnceLock<Result<&'static Worker, String>> = OnceLock::new();

/// Makes the dump thread, parked, for dumps into `folder`, as
/// `LARP_CRASH_DUMP` says; call once, before title code runs.
pub(crate) fn prepare(folder: &Path) {
    let kind = Kind::from_env();
    if kind != Kind::Off {
        WORKER.get_or_init(|| Worker::start(folder.to_path_buf(), kind));
    }
}

pub(crate) fn requested() -> bool {
    WORKER.get().is_some()
}

/// Writes a dump for the exception `info` on the thread [`prepare`] made,
/// once per process (a second fault while dumping, or the title's filter
/// after ours, writes none). Returns the file and its size, or why there is
/// none.
///
/// # Safety
/// `info` is null or comes from the system, for an exception being
/// dispatched on this thread.
pub(crate) unsafe fn write(info: *const EXCEPTION_POINTERS) -> Result<(PathBuf, u64), String> {
    static DONE: AtomicBool = AtomicBool::new(false);
    let worker = match WORKER.get() {
        Some(Ok(worker)) => *worker,
        Some(Err(why)) => return Err(why.clone()),
        None => return Err("no crash log set up".into()),
    };
    if DONE.swap(true, Ordering::AcqRel) {
        return Err("one already written by this process".into());
    }
    // The dump names the faulting thread: this one.
    // SAFETY: no arguments.
    let thread = unsafe { GetCurrentThreadId() };
    // SAFETY: forwarded from the caller; the exception is being dispatched
    // on this thread, which waits in `dump`.
    unsafe { worker.dump(thread, info, worker.kind.wait_ms()) }
}

/// Writes the dump of exception `info` on thread `thread` into `folder`.
///
/// # Safety
/// See [`write`]; `info`, if not null, stays valid while this runs.
unsafe fn write_to(
    folder: &Path,
    kind: Kind,
    thread: u32,
    info: *const EXCEPTION_POINTERS,
) -> Result<(PathBuf, u64), String> {
    use std::os::windows::io::AsRawHandle;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // SAFETY: no arguments.
    let pid = unsafe { GetCurrentProcessId() };
    let path = folder.join(format!("{PREFIX}{now}-{pid}.dmp"));
    let part = folder.join(format!("{PREFIX}{now}-{pid}.dmp{PART}"));
    let file = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    let exception = MINIDUMP_EXCEPTION_INFORMATION {
        ThreadId: thread,
        ExceptionPointers: info.cast_mut(),
        ClientPointers: 0,
    };
    // SAFETY: our own process and an open file; the exception's pointers
    // are in this process (ClientPointers 0) and live while this runs.
    let ok = {
        // DbgHelp is single-threaded. This also serializes direct calls in tests.
        static DBGHELP: Mutex<()> = Mutex::new(());
        let _dump = DBGHELP.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { MiniDumpWriteDump(
            GetCurrentProcess(),
            pid,
            file.as_raw_handle(),
            kind.flags(),
            if info.is_null() { std::ptr::null() } else { &exception },
            std::ptr::null(),
            std::ptr::null(),
        ) }
    } != 0;
    if !ok {
        let error = std::io::Error::last_os_error();
        drop(file);
        let _ = std::fs::remove_file(&part);
        return Err(format!("MiniDumpWriteDump: {error}"));
    }
    let size = file.metadata().map_or(0, |m| m.len());
    drop(file);
    std::fs::rename(&part, &path).map_err(|e| format!("{} to {}: {e}", part.display(), path.display()))?;
    prune(folder, KEEP);
    Ok((path, size))
}

/// Deletes all but the newest `keep` of our dumps in `folder` (by name,
/// which starts with the time), and the parts of dumps never finished.
fn prune(folder: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let mut dumps: Vec<(u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.starts_with(PREFIX) && name.ends_with(PART) {
                let _ = std::fs::remove_file(e.path());
                return None;
            }
            let time = name.strip_prefix(PREFIX)?.strip_suffix(".dmp")?.split('-').next()?.parse().ok()?;
            Some((time, e.path()))
        })
        .collect();
    dumps.sort();
    let excess = dumps.len().saturating_sub(keep);
    for (_, path) in dumps.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(Kind::parse(None), Kind::Off);
        assert_eq!(Kind::parse(Some("1")), Kind::Small);
        assert_eq!(Kind::parse(Some("small")), Kind::Small);
        assert_eq!(Kind::parse(Some(" FULL ")), Kind::Full);
        assert_eq!(Kind::parse(Some("0")), Kind::Off);
        assert_eq!(Kind::parse(Some("off")), Kind::Off);
        assert_eq!(Kind::parse(Some("what")), Kind::Off);
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-dump-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A small dump of this test process, with no exception: a real
    /// minidump file ("MDMP").
    #[test]
    fn writes_a_minidump() {
        let dir = folder("write");
        // SAFETY: no exception pointers.
        let (path, size) = unsafe { write_to(&dir, Kind::Small, GetCurrentThreadId(), std::ptr::null()) }.unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"MDMP");
        assert_eq!(size, bytes.len() as u64);
        assert_eq!(path.extension().unwrap(), "dmp");
        // Named whole: no part left.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// On the parked thread, naming this one, as often as asked.
    #[test]
    fn writes_on_its_own_thread() {
        let dir = folder("thread");
        let worker = Worker::start(dir.clone(), Kind::Small).unwrap();
        for _ in 0..2 {
            // SAFETY: no exception pointers.
            let (path, _) = unsafe { worker.dump(GetCurrentThreadId(), std::ptr::null(), 60_000) }.unwrap();
            assert_eq!(&std::fs::read(&path).unwrap()[..4], b"MDMP");
            std::fs::remove_file(path).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dump not done in time: the faulting thread goes on, and the dump
    /// thread still finishes and names its file.
    #[test]
    fn waits_a_bounded_time() {
        let dir = folder("bounded");
        let worker = Worker::start(dir.clone(), Kind::Small).unwrap();
        // SAFETY: no exception pointers.
        let waited = unsafe { worker.dump(GetCurrentThreadId(), std::ptr::null(), 0) };
        assert!(waited.unwrap_err().contains("not written within 0 s"));
        assert!(worker.done.wait(60_000));
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.len() == 1 && names[0].ends_with(".dmp"), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_the_newest() {
        let dir = folder("prune");
        for t in [10, 30, 20, 40] {
            std::fs::write(dir.join(format!("{PREFIX}{t}-1.dmp")), b"x").unwrap();
        }
        std::fs::write(dir.join("other.dmp"), b"x").unwrap();
        std::fs::write(dir.join(format!("{PREFIX}50-1.dmp{PART}")), b"x").unwrap();
        prune(&dir, 2);
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["crash-30-1.dmp", "crash-40-1.dmp", "other.dmp"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
