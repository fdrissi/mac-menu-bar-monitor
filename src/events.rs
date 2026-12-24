//! Asks macOS (FSEvents) which folders changed since a point in time. Reads the existing
//! system log once per question; nothing keeps running in between.

use std::ffi::{c_char, c_void, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSString};

#[derive(Default, Debug)]
pub struct Changes {
    /// Something directly inside these folders changed.
    pub shallow: Vec<PathBuf>,
    /// Anything below these may have changed.
    pub deep: Vec<PathBuf>,
}

type Stream = *mut c_void;
type Callback = extern "C" fn(Stream, *mut c_void, usize, *const *const c_char, *const u32, *const u64);

#[repr(C)]
struct Context {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    describe: *const c_void,
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventsGetCurrentEventId() -> u64;
    fn FSEventStreamCreate(
        alloc: *const c_void, callback: Callback, context: *const Context, paths: *const c_void, since: u64,
        latency: f64, flags: u32,
    ) -> Stream;
    fn FSEventStreamSetDispatchQueue(s: Stream, queue: *const c_void);
    fn FSEventStreamStart(s: Stream) -> u8;
    fn FSEventStreamStop(s: Stream);
    fn FSEventStreamInvalidate(s: Stream);
    fn FSEventStreamRelease(s: Stream);
}

const NO_DEFER: u32 = 0x2;
const MUST_SCAN_SUBDIRS: u32 = 0x1;
const IDS_WRAPPED: u32 = 0x8;
const HISTORY_DONE: u32 = 0x10;

/// Beyond this a full scan is the better use of time.
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_EVENTS: usize = 200_000;

pub fn now() -> u64 {
    unsafe { FSEventsGetCurrentEventId() }
}

enum Message {
    Changed(PathBuf, u32),
    Done,
}

extern "C" fn callback(
    _s: Stream, info: *mut c_void, n: usize, paths: *const *const c_char, flags: *const u32, _ids: *const u64,
) {
    // SAFETY: `info` is the sender owned by `since`, which outlives the stream; the arrays have
    // `n` elements for the duration of the call.
    let tx = unsafe { &*(info as *const Sender<Message>) };
    for i in 0..n {
        let (path, flag) = unsafe { (CStr::from_ptr(*paths.add(i)), *flags.add(i)) };
        let _ = tx.send(if flag & HISTORY_DONE != 0 {
            Message::Done
        } else {
            let p = path.to_bytes();
            let p = if p.len() > 1 { p.strip_suffix(b"/").unwrap_or(p) } else { p };
            Message::Changed(PathBuf::from(OsStr::from_bytes(p)), flag)
        });
    }
}

/// `None` if the log cannot give a complete answer.
pub fn since(event: u64) -> Option<Changes> {
    let (tx, rx) = channel::<Message>();
    let tx = Box::new(tx);
    let context = Context {
        version: 0,
        info: &*tx as *const _ as *mut c_void,
        retain: std::ptr::null(),
        release: std::ptr::null(),
        describe: std::ptr::null(),
    };
    let paths: Retained<NSArray<NSString>> = NSArray::from_retained_slice(&[NSString::from_str("/")]);
    let queue: DispatchRetained<DispatchQueue> = DispatchQueue::new("mac-monitor.events", None);
    let mut out = Changes::default();
    let complete = unsafe {
        let s = FSEventStreamCreate(
            std::ptr::null(), callback, &context, Retained::as_ptr(&paths).cast(), event, 0.0, NO_DEFER,
        );
        if s.is_null() {
            return None;
        }
        FSEventStreamSetDispatchQueue(s, DispatchRetained::as_ptr(&queue).as_ptr() as *const c_void);
        let started = FSEventStreamStart(s) != 0;
        let complete = started && collect(&rx, &mut out);
        if started {
            FSEventStreamStop(s);
        }
        FSEventStreamInvalidate(s);
        FSEventStreamRelease(s);
        complete
    };
    // Wait for a callback that may still be running before the sender goes away.
    queue.exec_sync(|| {});
    drop(tx);
    complete.then_some(out)
}

fn collect(rx: &std::sync::mpsc::Receiver<Message>, out: &mut Changes) -> bool {
    let end = Instant::now() + TIMEOUT;
    let mut n = 0;
    loop {
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(Message::Done) => return true,
            Ok(Message::Changed(p, flags)) => {
                n += 1;
                // At "/" the log is telling us it lost track altogether.
                let lost = flags & MUST_SCAN_SUBDIRS != 0 && p.as_os_str() == "/";
                if flags & IDS_WRAPPED != 0 || lost || n > MAX_EVENTS {
                    return false;
                }
                if flags & MUST_SCAN_SUBDIRS != 0 { out.deep.push(p) } else { out.shallow.push(p) }
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return false,
        }
    }
}
