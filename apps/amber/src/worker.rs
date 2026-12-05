//! The interpreter's thread.
//!
//! Amber runs on its own thread (with a deep stack: k recurses), so a long
//! computation never freezes the UI. The UI hands it lines through a channel;
//! it runs them one at a time, in order. What Amber prints collects in a
//! shared buffer the UI drains when pinged ([`AppOp::Output`], at most a few
//! times a second); each finished job is reported with [`AppOp::Done`].

use std::collections::VecDeque;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use amber_engine::Status;
use num_traits::ToPrimitive;

use crate::AppOp;
use crate::programs;

/// A job for the interpreter.
pub enum Job {
    /// one line typed at the prompt
    Eval(String),
}

/// How a job (or start-up) ended.
pub enum Finished {
    /// The standard library is loaded: how long it took, and Amber's heap after.
    Started { status: Status, elapsed: Duration, heap: usize },
    /// A line has run.
    Ran { status: Status, elapsed: Duration },
}

/// Most output one line may print. A big vector prints a lot of text (`!100000`
/// is ~600 KB), more than is worth keeping on a small device; the rest is dropped.
const OUTPUT_LIMIT: usize = 64 * 1024;
/// Wake the UI for new output at most this often.
const OUTPUT_EVERY: Duration = Duration::from_millis(300);
/// The interpreter's stack: deep enough for Amber's 1024 levels of (non-tail)
/// recursion. Xous maps a stack's pages as they're first touched.
const STACK: usize = 2 * 1024 * 1024;

/// What the interpreter thread shares with the UI.
#[derive(Default)]
pub struct Shared {
    /// output not yet taken by the UI (may end inside a UTF-8 sequence)
    pub output: Vec<u8>,
    /// bytes printed by the current job, to enforce [`OUTPUT_LIMIT`]
    printed: usize,
    /// output of the current job was cut short
    pub truncated: bool,
    /// finished jobs the UI hasn't collected yet
    pub finished: VecDeque<Finished>,
}

pub struct Worker {
    jobs: Sender<Job>,
    pub shared: Arc<Mutex<Shared>>,
}

fn ping(cid: xous::CID, op: AppOp) {
    xous::send_message(cid, xous::Message::new_scalar(op.to_usize().unwrap(), 0, 0, 0, 0)).ok();
}

impl Worker {
    /// Start the interpreter thread; it loads the standard library first.
    /// `cid` is a connection to the UI's server, for the pings.
    pub fn start(cid: xous::CID, cols: u16, rows: u16) -> Worker {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (jobs, rx) = channel::<Job>();
        let sh = Arc::clone(&shared);
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                let last_ping = Arc::new(Mutex::new(Instant::now()));
                {
                    let sh = Arc::clone(&sh);
                    let last_ping = Arc::clone(&last_ping);
                    amber_engine::set_output(move |bytes| {
                        let mut s = sh.lock().unwrap();
                        if s.printed >= OUTPUT_LIMIT {
                            s.truncated = true;
                            return;
                        }
                        let keep = bytes.len().min(OUTPUT_LIMIT - s.printed);
                        s.output.extend_from_slice(&bytes[..keep]);
                        s.printed += keep;
                        s.truncated |= keep < bytes.len();
                        drop(s);
                        let mut lp = last_ping.lock().unwrap();
                        if lp.elapsed() >= OUTPUT_EVERY {
                            *lp = Instant::now();
                            ping(cid, AppOp::Output);
                        }
                    });
                }
                // `\l name` and file reads: edlin's saved files, when Amber's store lacks the name
                amber_engine::set_fetcher(|name| programs::find(name).map(String::into_bytes));
                // one-line q-style errors: the multi-line diagnostics don't fit the screen
                amber_engine::set_env("AMBER_DIAG", "0");
                amber_engine::set_winsize(cols, rows);

                let t = Instant::now();
                let status = amber_engine::init();
                let heap = amber_engine::mem_stats().0;
                finish(&sh, cid, Finished::Started { status, elapsed: t.elapsed(), heap });

                while let Ok(job) = rx.recv() {
                    match job {
                        Job::Eval(line) => {
                            refresh_program(&line);
                            let t = Instant::now();
                            let status = amber_engine::eval(&line);
                            finish(&sh, cid, Finished::Ran { status, elapsed: t.elapsed() });
                        }
                    }
                }
            })
            .expect("couldn't start the Amber thread");
        Worker { jobs, shared }
    }

    pub fn submit(&self, job: Job) { self.jobs.send(job).ok(); }
}

fn finish(sh: &Arc<Mutex<Shared>>, cid: xous::CID, f: Finished) {
    let mut s = sh.lock().unwrap();
    s.finished.push_back(f);
    s.printed = 0;
    drop(s);
    ping(cid, AppOp::Done);
}

/// Amber keeps a file it has read, so a program edited in edlin since it was
/// last loaded would run as it was. Before a `\l name`, read it afresh.
fn refresh_program(line: &str) {
    let Some(rest) = line.trim_start().strip_prefix("\\l ") else { return };
    let name = rest.trim();
    if let Some(text) = programs::find(name) {
        amber_engine::add_file(name, text.as_bytes());
    }
}
