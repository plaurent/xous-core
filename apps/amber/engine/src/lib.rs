//! The Amber interpreter, built from its C sources (csrc/, GNU AGPLv3 -- see
//! LICENSE and NOTICE) as Amber's own wasm32 configuration plus a thin Xous
//! layer, and driven from Rust.
//!
//! The C side asks its host for a handful of things -- the same imports the
//! browser build gets from JavaScript -- and they are implemented here:
//!
//! | import      | what it does here                                         |
//! |-------------|-----------------------------------------------------------|
//! | `js_out`    | everything Amber prints (stdout and stderr) -> [`set_output`] sink |
//! | `js_log`    | debug messages -> `log::info!`                            |
//! | `js_alloc`  | memory for Amber's heap regions and its malloc (zeroed)   |
//! | `js_free`   | gives a region back                                       |
//! | `js_time`   | wall-clock time (`SystemTime`, which Xous takes from its RTC) |
//! | `amb_host_fetch` | a file Amber opened that its store doesn't have -> [`set_fetcher`] |
//!
//! Amber is one global interpreter with no locking of its own, so every call
//! into it goes through one lock ([`ENGINE`]); output and fetch callbacks run
//! on the calling thread, inside that lock, and must not call back in.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::{CStr, c_char};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

extern "C" {
    fn amb_xous_init() -> i32;
    fn amb_xous_eval(s: *const u8, n: usize) -> i32;
    fn amb_xous_load(s: *const u8, n: usize) -> i32;
    fn amb_xous_addfile(name: *const c_char, a: *mut u8, n: usize) -> i32;
    fn amb_xous_setenv(k: *const c_char, v: *const c_char) -> i32;
    fn amber_version() -> *const c_char;
    fn amb_xous_interrupt(on: i32);
}

/// Longest file name Amber's file store holds (csrc/0.c's VFSNM, less the NUL).
pub const MAX_NAME: usize = 63;

/// How a call into the interpreter ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// It ran to completion (errors in the Amber code are printed, not returned).
    Done,
    /// Amber called `exit(code)`: `\\`, an out-of-memory, or a fatal internal
    /// error. The interpreter may be left inconsistent; restart it to be sure.
    Exited(i32),
}

impl Status {
    fn from_c(r: i32) -> Self { if r < 0 { Status::Done } else { Status::Exited(r) } }
}

type OutputSink = Box<dyn FnMut(&[u8]) + Send>;
type Fetcher = Box<dyn FnMut(&str) -> Option<Vec<u8>> + Send>;

static ENGINE: Mutex<()> = Mutex::new(());
static STARTED: AtomicBool = AtomicBool::new(false);
static OUTPUT: Mutex<Option<OutputSink>> = Mutex::new(None);
static FETCHER: Mutex<Option<Fetcher>> = Mutex::new(None);
static WINSIZE: AtomicUsize = AtomicUsize::new(0);
static MEM_IN_USE: AtomicUsize = AtomicUsize::new(0);
static MEM_PEAK: AtomicUsize = AtomicUsize::new(0);

/// Where Amber's output goes: called with each chunk it writes.
pub fn set_output(f: impl FnMut(&[u8]) + Send + 'static) { *OUTPUT.lock().unwrap() = Some(Box::new(f)); }

/// Where files come from that aren't in Amber's file store yet (the standard
/// library is built in): called with the name Amber opened. A file it returns
/// is kept in the store under that name.
pub fn set_fetcher(f: impl FnMut(&str) -> Option<Vec<u8>> + Send + 'static) {
    *FETCHER.lock().unwrap() = Some(Box::new(f));
}

/// Amber's version, e.g. "2.9.1".
pub fn version() -> &'static str {
    // a string literal in the C (a.h's AMBER_VERSION)
    unsafe { CStr::from_ptr(amber_version()) }.to_str().unwrap_or("?")
}

/// Set one of Amber's environment variables (it has no process environment
/// here), e.g. `AMBER_DIAG=0` for one-line q-style errors. Most are read once,
/// so set them before [`init`]. False if the name or value is over 23 bytes or
/// eight are already set.
pub fn set_env(k: &str, v: &str) -> bool {
    let (Ok(k), Ok(v)) = (std::ffi::CString::new(k), std::ffi::CString::new(v)) else { return false };
    let _g = ENGINE.lock().unwrap();
    unsafe { amb_xous_setenv(k.as_ptr(), v.as_ptr()) == 0 }
}

/// Start the interpreter and load the standard library (amber.k, fin.k, std.k,
/// qsql.k, temporal.k, sys.k, hdb.k, ipc.k). Once per process: Amber can't be
/// torn down and started again, so a later call does nothing.
pub fn init() -> Status {
    let _g = ENGINE.lock().unwrap();
    if STARTED.swap(true, Ordering::SeqCst) {
        return Status::Done;
    }
    Status::from_c(unsafe { amb_xous_init() })
}

/// Evaluate one REPL line, as Amber's REPL does: bare qSQL is rewritten,
/// tables print as boxes, and the value of the line is printed.
pub fn eval(line: &str) -> Status {
    let _g = ENGINE.lock().unwrap();
    Status::from_c(unsafe { amb_xous_eval(line.as_ptr(), line.len()) })
}

/// Run a script from the file store (fetching it if need be), as `\l name`.
pub fn load(name: &str) -> Status {
    let _g = ENGINE.lock().unwrap();
    Status::from_c(unsafe { amb_xous_load(name.as_ptr(), name.len()) })
}

/// Stop the line that's running, from any thread: the next lambda call fails
/// with `'interrupt` and loops stop going round. Code that calls nothing and
/// doesn't loop (one big vector operation) finishes first. Each new [`eval`]
/// or [`load`] starts uninterrupted.
pub fn interrupt() {
    // no ENGINE lock: the running line holds it. The flag is a volatile int
    // the interpreter polls.
    unsafe { amb_xous_interrupt(1) }
}

/// Put a file in Amber's store, replacing one of the same name. False when the
/// name is empty or too long, or the store is full.
pub fn add_file(name: &str, data: &[u8]) -> bool {
    if name.is_empty() || name.len() > MAX_NAME || name.contains('\0') {
        return false;
    }
    let _g = ENGINE.lock().unwrap();
    add_file_locked(name, data)
}

fn add_file_locked(name: &str, data: &[u8]) -> bool {
    let mut cname = name.as_bytes().to_vec();
    cname.push(0);
    // The store keeps the pointer, so the bytes live in Amber's own memory. (A
    // replaced file's old bytes aren't freed: the store doesn't track whose
    // they were. Files are small.)
    let a = js_alloc(data.len().max(1));
    if a.is_null() {
        return false;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), a, data.len());
        amb_xous_addfile(cname.as_ptr() as *const c_char, a, data.len()) == 0
    }
}

/// The screen's size in characters, which Amber sizes its plots to (0 cols: unknown).
pub fn set_winsize(cols: u16, rows: u16) {
    WINSIZE.store((cols as usize) << 16 | rows as usize, Ordering::Relaxed);
}

/// Bytes of memory Amber holds right now, and the most it has held at once.
pub fn mem_stats() -> (usize, usize) {
    (MEM_IN_USE.load(Ordering::Relaxed), MEM_PEAK.load(Ordering::Relaxed))
}

// ---- the C side's imports --------------------------------------------------

#[no_mangle]
extern "C" fn js_out(p: *const u8, n: usize) {
    if p.is_null() || n == 0 {
        return;
    }
    let bytes = unsafe { core::slice::from_raw_parts(p, n) };
    if let Some(f) = OUTPUT.lock().unwrap().as_mut() {
        f(bytes);
    }
}

#[no_mangle]
extern "C" fn js_log(s: *const c_char) {
    if !s.is_null() {
        log::info!("amber: {}", unsafe { CStr::from_ptr(s) }.to_string_lossy());
    }
}

/// Regions (Amber's heap grows a page-aligned region at a time, and relies on
/// it being zeroed as an anonymous mmap is) and malloc blocks. `js_free` gets
/// the same size back, so the layout can be recomputed rather than stored.
fn layout(n: usize) -> Option<Layout> {
    Layout::from_size_align(n.max(1), if n >= 4096 { 4096 } else { 16 }).ok()
}

#[no_mangle]
extern "C" fn js_alloc(n: usize) -> *mut u8 {
    let Some(l) = layout(n) else { return core::ptr::null_mut() };
    let p = unsafe { alloc_zeroed(l) };
    if !p.is_null() {
        let now = MEM_IN_USE.fetch_add(l.size(), Ordering::Relaxed) + l.size();
        MEM_PEAK.fetch_max(now, Ordering::Relaxed);
    } else {
        log::warn!("amber: out of memory allocating {} bytes", n);
    }
    p
}

#[no_mangle]
extern "C" fn js_free(p: *mut u8, n: usize) {
    if p.is_null() {
        return;
    }
    if let Some(l) = layout(n) {
        MEM_IN_USE.fetch_sub(l.size(), Ordering::Relaxed);
        unsafe { dealloc(p, l) };
    }
}

#[no_mangle]
extern "C" fn js_time(sec: *mut i32, usec: *mut i32) {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    unsafe {
        if !sec.is_null() {
            *sec = d.as_secs() as i32;
        }
        if !usec.is_null() {
            *usec = d.subsec_micros() as i32;
        }
    }
}

#[no_mangle]
extern "C" fn amb_host_winsize(cols: *mut u16, rows: *mut u16) {
    let w = WINSIZE.load(Ordering::Relaxed);
    unsafe {
        *cols = (w >> 16) as u16;
        *rows = (w & 0xffff) as u16;
    }
}

/// A file Amber opened for reading that its store doesn't have. 0 and the bytes
/// (allocated with js_alloc, which the store then owns) when the fetcher has it.
#[no_mangle]
extern "C" fn amb_host_fetch(name: *const c_char, a: *mut *mut u8, n: *mut usize) -> i32 {
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
    let data = match FETCHER.lock().unwrap().as_mut() {
        Some(f) => f(&name),
        None => None,
    };
    let Some(data) = data else { return -1 };
    let p = js_alloc(data.len().max(1));
    if p.is_null() {
        return -1;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        *a = p;
        *n = data.len();
    }
    0
}

/// `exit()` with no call into the engine running -- can't happen through the
/// API above, which wraps every call.
#[no_mangle]
extern "C" fn amb_host_fatal(code: i32) {
    panic!("amber: exit({}) outside the interpreter", code);
}
