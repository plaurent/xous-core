//! The REPL screen: a scrollable transcript above GAM's standard text-entry
//! line, laid out like apps/ollama-client (and its F3 scroll mode, F4 font
//! size), but drawn on a character grid (see grid.rs) so Amber's vectors,
//! tables and plots line up.
//!
//! A typed line arrives through the IME as a `Line` message and goes to the
//! interpreter thread (worker.rs); its output streams back into the
//! transcript. Lines typed while one is running wait their turn, and are
//! echoed when it comes, so the transcript stays in order.

use core::fmt::Write as _;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use amber_engine::Status;
use gam::*;
use num_traits::ToPrimitive;

use crate::grid::{self, Piece, Size};
use crate::help;
use crate::history::{Key, Recall};
use crate::worker::{Finished, Job, Worker};
use crate::{AppOp, programs};

/// Chrome metrics (always the Regular style, ~15 px glyphs).
const LINE_H: isize = 16;
/// Top of the transcript, below the one-line title bar.
const TRANSCRIPT_TOP: isize = 20;
/// Footer inside our content canvas: a status line + a key-hint line.
/// (The input & prediction area below it is drawn by GAM.)
const FOOTER_H: isize = 2 * LINE_H + 4;
/// Left edge of the transcript.
const X0: isize = 4;
/// Echoed input starts with this.
const PROMPT: &str = "» ";
/// The interpreter's line buffer (csrc/amber_wasm.c INBUF_SZ in the xous build).
const MAX_LINE: usize = 8192;
/// Scrollback: once the transcript holds more text than this, the oldest
/// entries go.
const SCROLLBACK_BYTES: usize = 96 * 1024;

const HELP: &str = "\
Amber is a q/k array language. Try:
  !10            1 2 3*4 5 6
  +/!100         avg 3 1 4 1 5
  f:{x*x}        f 1 2 3
  t:([]s:`a`b`a;v:1 2 3)
  select sum v by s from t
  plot sin 0.1*!60
Commands:
  \\         Amber's help topics
             (\\+ verbs, \\q functions ...)
  \\l name   run an edlin program
  \\l tour.k  Amber's guided tour
  \\v        your variables
  \\t expr   time an expression
Enter on an empty line recalls the
last line; Up/Down step through
earlier ones, Left/Right edit,
Enter runs it.
Keys: F1 programs  F2 help
F3 scroll/edit  F4 interrupt, font
size, clear
Programs are saved in the edlin app
(\"w name\"); F1 lists them.";

/// What the app does itself with one of the terminal REPL's commands.
enum Local {
    /// show this text (a help page, ...)
    Show(String),
    /// clear the screen
    Clear,
    /// run this line instead
    Eval(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// an echoed input line
    Input,
    /// what Amber printed
    Output,
    /// a message from the app itself
    Note,
    /// app text whose columns matter (help, a program's source)
    Listing,
}

impl Kind {
    /// Drawn on the character grid (else as flowing text)?
    fn on_grid(self) -> bool { matches!(self, Kind::Output | Kind::Listing) }
}

/// A wrapped line of the transcript.
struct Row {
    grid: bool,
    text: String,
}

struct Entry {
    kind: Kind,
    text: String,
}

pub(crate) struct AmberApp {
    gam: gam::Gam,
    _token: [u32; 4],
    gid: Gid,
    screensize: Point,
    modals: modals::Modals,
    worker: Worker,
    self_conn: xous::CID,

    /// the transcript; `lines` is it wrapped for the current font
    entries: Vec<Entry>,
    lines: Vec<Row>,
    /// where the last entry's lines start in `lines`, to re-wrap it alone as output streams in
    last_entry_line: usize,
    /// the entry the running line's output goes to, once it has printed something
    out_entry: Option<usize>,
    /// output bytes that end inside a UTF-8 sequence, waiting for the rest
    pending: Vec<u8>,

    /// first visible transcript line
    scroll: usize,
    visible_rows: usize,
    cols: usize,
    size: Size,
    /// ↑↓←→ scroll the transcript (else they move the input cursor). F3 toggles.
    scroll_mode: bool,
    /// line history, and browsing it in the input line (Enter on an empty line)
    recall: Recall,

    /// the standard library has loaded
    ready: bool,
    /// a line is running; it started then, and its echo is this line in `lines`
    running: Option<(Instant, usize)>,
    /// lines typed while another ran, in order
    waiting: VecDeque<String>,
    /// keeps the once-a-second tick going while a line runs
    ticking: Arc<AtomicBool>,
    status: String,

    allow_redraw: bool,
    last_paint_sig: u64,
}

fn ping(cid: xous::CID, op: AppOp) {
    xous::send_message(cid, xous::Message::new_scalar(op.to_usize().unwrap(), 0, 0, 0, 0)).ok();
}

impl AmberApp {
    pub(crate) fn new(sid: xous::SID) -> Self {
        let xns = xous_names::XousNames::new().expect("couldn't connect to Xous Namespace Server");
        let gam = gam::Gam::new(&xns).expect("can't connect to Graphical Abstraction Manager");

        // our no-op predictor must be up before GAM connects to it
        crate::predictor::start();

        let token = gam
            .register_ux(UxRegistration {
                app_name: String::from(gam::APP_NAME_AMBER),
                ux_type: gam::UxType::Chat,
                predictor: Some(String::from(crate::predictor::SERVER_NAME_AMBER_PREDICTOR)),
                listener: sid.to_array(),
                redraw_id: AppOp::Redraw.to_u32().unwrap(),
                gotinput_id: Some(AppOp::Line.to_u32().unwrap()),
                audioframe_id: None,
                focuschange_id: Some(AppOp::FocusChange.to_u32().unwrap()),
                rawkeys_id: Some(AppOp::Rawkeys.to_u32().unwrap()),
            })
            .expect("couldn't register Ux context for amber")
            .unwrap();

        let gid = gam.request_content_canvas(token).expect("couldn't get content canvas");
        let screensize = gam.get_canvas_bounds(gid).expect("couldn't get dimensions of content canvas");
        let modals = modals::Modals::new(&xns).expect("couldn't connect to Modals");
        let self_conn = xous::connect(sid).unwrap();

        // edlin's files are in the PDDB, which has to be unlocked first
        pddb::Pddb::new().is_mounted_blocking();

        let size = Size::Normal;
        let (cols, visible_rows) = grid_dims(screensize, size);
        let worker = Worker::start(self_conn, cols as u16, visible_rows as u16);

        let mut app = AmberApp {
            gam,
            _token: token,
            gid,
            screensize,
            modals,
            worker,
            self_conn,
            entries: Vec::new(),
            lines: Vec::new(),
            last_entry_line: 0,
            out_entry: None,
            pending: Vec::new(),
            scroll: 0,
            visible_rows,
            cols,
            size,
            scroll_mode: false,
            recall: Recall::new(),
            ready: false,
            running: None,
            waiting: VecDeque::new(),
            ticking: Arc::new(AtomicBool::new(false)),
            status: String::new(),
            allow_redraw: false,
            last_paint_sig: 0,
        };
        app.add(Kind::Note, &format!("Amber {} for Precursor. F2 for help.", amber_engine::version()));
        app.set_status("Loading Amber's standard library…");
        app.start_ticking();
        app
    }

    // ---- transcript ----------------------------------------------------------

    fn add(&mut self, kind: Kind, text: &str) {
        self.entries.push(Entry { kind, text: text.to_string() });
        self.push_lines(self.entries.len() - 1);
    }

    fn push_lines(&mut self, i: usize) {
        self.last_entry_line = self.lines.len();
        let e = &self.entries[i];
        let text = e.text.strip_suffix('\n').unwrap_or(&e.text);
        if e.kind == Kind::Output && text.is_empty() {
            return;
        }
        let grid = e.kind.on_grid();
        let wrapped = if grid {
            grid::wrap(text, self.cols)
        } else {
            grid::wrap_px(text, self.screensize.x - 2 * X0, self.size)
        };
        self.lines.extend(wrapped.into_iter().map(|text| Row { grid, text }));
    }

    fn rewrap(&mut self) {
        self.lines.clear();
        for i in 0..self.entries.len() {
            self.push_lines(i);
        }
    }

    fn rewrap_last(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.lines.truncate(self.last_entry_line);
        self.push_lines(self.entries.len() - 1);
    }

    /// Drop the oldest entries once the transcript outgrows [`SCROLLBACK_BYTES`].
    fn trim_scrollback(&mut self) {
        let mut total: usize = self.entries.iter().map(|e| e.text.len()).sum();
        let mut drop = 0;
        while total > SCROLLBACK_BYTES && drop + 1 < self.entries.len() {
            total -= self.entries[drop].text.len();
            drop += 1;
        }
        if drop > 0 {
            self.entries.drain(..drop);
            self.out_entry = self.out_entry.and_then(|i| i.checked_sub(drop));
            let before = self.lines.len();
            self.rewrap();
            let gone = before.saturating_sub(self.lines.len());
            self.scroll = self.scroll.saturating_sub(gone).min(self.max_scroll());
            if let Some((t, echo)) = self.running {
                self.running = Some((t, echo.saturating_sub(gone)));
            }
        }
    }

    fn max_scroll(&self) -> usize { self.lines.len().saturating_sub(self.visible_rows) }

    fn follow(&mut self) {
        if !self.scroll_mode {
            self.scroll = self.max_scroll();
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        let target = (self.scroll as isize + delta).max(0) as usize;
        self.scroll = target.min(self.max_scroll());
        self.force_redraw();
    }

    fn set_size(&mut self, size: Size) {
        self.size = size;
        let (cols, rows) = grid_dims(self.screensize, size);
        self.cols = cols;
        self.visible_rows = rows;
        amber_engine::set_winsize(cols as u16, rows as u16);
        let at_bottom = self.scroll >= self.max_scroll();
        self.rewrap();
        self.scroll = if at_bottom { self.max_scroll() } else { self.scroll.min(self.max_scroll()) };
        self.set_status(&format!("{} font: {} columns.", size.name(), cols));
        self.force_redraw();
    }

    // ---- input -----------------------------------------------------------------

    /// Raw arrow / function keys, delivered alongside the IME (which handles
    /// typing and Enter itself).
    pub(crate) fn key(&mut self, k: char) {
        // the IME has this key too: follow what it does to the input line, and
        // pass over keys we typed into it ourselves
        if self.recall.key(k) == Key::Echo {
            return;
        }
        match k {
            '\u{11}' => self.programs_menu(),
            '\u{12}' => self.help(),
            '\u{13}' => self.toggle_scroll_mode(),
            '\u{14}' => self.display_menu(),
            '↑' if self.scroll_mode => self.scroll_by(-1),
            '↓' if self.scroll_mode => self.scroll_by(1),
            '↑' if self.recall.browsing().is_some() => {
                let keys = self.recall.older();
                self.type_keys(keys);
            }
            '↓' if self.recall.browsing().is_some() => {
                let keys = self.recall.newer();
                self.type_keys(keys);
            }
            '←' if self.scroll_mode => self.scroll_by(-(self.visible_rows as isize - 1).max(1)),
            '→' if self.scroll_mode => self.scroll_by((self.visible_rows as isize - 1).max(1)),
            _ => {}
        }
    }

    /// Type `keys` into the input line (see history.rs), and say where in the
    /// history we are.
    fn type_keys(&mut self, keys: Option<String>) {
        if let Some(keys) = keys {
            self.gam.type_chars(&keys).ok();
        }
        match self.recall.browsing() {
            Some((i, n)) => self.set_status(&format!("History {}/{}: ↑ older, ↓ newer.", i, n)),
            None => self.set_status("Edit mode."),
        }
        self.force_redraw();
    }

    fn toggle_scroll_mode(&mut self) {
        self.scroll_mode = !self.scroll_mode;
        // the arrows scroll now, so they can't browse; the recalled line stays to edit
        self.recall.leave();
        if !self.scroll_mode {
            self.scroll = self.max_scroll();
        }
        self.set_status(if self.scroll_mode {
            "Scroll mode. ↑↓ line, ←→ page."
        } else {
            "Edit mode."
        });
        self.force_redraw();
    }

    /// A line committed from the IME (Enter).
    pub(crate) fn submit_line(&mut self, text: &str) {
        let line = text.trim_end();
        if line.trim().is_empty() {
            // Enter on an empty line: browse the history in the input line
            self.scroll_mode = false;
            match self.recall.start() {
                Some(keys) => self.type_keys(Some(keys)),
                None => {
                    self.set_status("No lines yet to recall.");
                    self.force_redraw();
                }
            }
            return;
        }
        self.recall.record(line);
        if line.len() >= MAX_LINE {
            self.add(
                Kind::Note,
                &format!("That line is too long ({} bytes; the most is {}).", line.len(), MAX_LINE - 1),
            );
            self.follow();
            self.force_redraw();
            return;
        }
        self.waiting.push_back(line.to_string());
        if self.ready && self.running.is_none() {
            self.run_next();
        } else {
            let n = self.waiting.len();
            self.set_status(&format!("{} line{} waiting…", n, if n == 1 { "" } else { "s" }));
            self.force_redraw();
        }
    }

    /// Echo the next waiting line and hand it to the interpreter.
    fn run_next(&mut self) {
        while let Some(line) = self.waiting.pop_front() {
            self.scroll_mode = false;
            self.add(Kind::Input, &format!("{}{}", PROMPT, line));
            let echo = self.last_entry_line;
            // the terminal REPL's own commands, which the interpreter doesn't know
            let line = match self.repl_command(&line) {
                None => line,
                Some(Local::Eval(l)) => l,
                Some(Local::Show(text)) => {
                    self.add(Kind::Listing, &text);
                    self.show_from(echo);
                    continue;
                }
                Some(Local::Clear) => {
                    self.clear();
                    continue;
                }
            };
            self.running = Some((Instant::now(), echo));
            self.out_entry = None;
            self.worker.submit(Job::Eval(line));
            self.set_status("Running…");
            self.start_ticking();
            self.follow();
            self.force_redraw();
            return;
        }
        // nothing went to the interpreter
        self.ticking.store(false, Ordering::SeqCst);
        self.force_redraw();
    }

    /// What to do with a line that's one of the commands of Amber's terminal
    /// REPL (repl.k), not the interpreter's: None for an ordinary line.
    fn repl_command(&self, line: &str) -> Option<Local> {
        let line = line.trim();
        if let Some(page) = help::for_line(line, self.cols) {
            return Some(Local::Show(page));
        }
        let (cmd, arg) = line.split_once(' ').map_or((line, ""), |(c, a)| (c, a.trim()));
        match cmd {
            "\\clear" => Some(Local::Clear),
            "\\grid" => Some(match arg {
                "clean" | "rounded" | "sharp" | "heavy" => Local::Eval(format!("GRID:`{}", arg)),
                _ => Local::Show("\\grid clean|rounded|sharp|heavy: how tables are drawn".into()),
            }),
            "\\a" => Some(Local::Show(format!(
                "{}\nThe licence: the GNU AGPLv3, https://www.gnu.org/licenses/agpl-3.0.html",
                include_str!("../engine/NOTICE").trim_end()
            ))),
            "\\sb" => {
                Some(Local::Show("No status bar here: the title and status lines show the same.".into()))
            }
            _ => None,
        }
    }

    /// Show what was added since line `from`: from its start, in scroll mode,
    /// if it's longer than the screen (as for a long result), else the bottom.
    fn show_from(&mut self, from: usize) {
        if self.lines.len().saturating_sub(from) > self.visible_rows {
            self.scroll = from.min(self.max_scroll());
            self.scroll_mode = true;
            self.set_status("Scroll mode: Up/Down a line, Left/Right a page. F3 to type.");
        } else {
            self.scroll_mode = false;
            self.scroll = self.max_scroll();
        }
    }

    fn start_ticking(&mut self) {
        if self.ticking.swap(true, Ordering::SeqCst) {
            return;
        }
        let ticking = Arc::clone(&self.ticking);
        let cid = self.self_conn;
        std::thread::spawn(move || {
            while ticking.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(1));
                if ticking.load(Ordering::SeqCst) {
                    ping(cid, AppOp::Tick);
                }
            }
        });
    }

    // ---- the interpreter's side ------------------------------------------------

    /// Move what the interpreter has printed into the transcript. True if anything came.
    fn take_output(&mut self) -> bool {
        let bytes = std::mem::take(&mut self.worker.shared.lock().unwrap().output);
        if bytes.is_empty() {
            return false;
        }
        self.pending.extend_from_slice(&bytes);
        let text = take_utf8(&mut self.pending);
        if text.is_empty() {
            return false;
        }
        match self.out_entry {
            Some(i) if i + 1 == self.entries.len() => {
                self.entries[i].text.push_str(&text);
                self.rewrap_last();
            }
            _ => {
                self.add(Kind::Output, &text);
                self.out_entry = Some(self.entries.len() - 1);
            }
        }
        true
    }

    pub(crate) fn on_output(&mut self) {
        if self.take_output() {
            self.follow();
            self.force_redraw();
        }
    }

    pub(crate) fn on_tick(&mut self) {
        if !self.ready {
            self.redraw();
            return;
        }
        if let Some((t, _)) = self.running {
            self.set_status(&format!("Running… {}s", t.elapsed().as_secs()));
            self.redraw();
        }
    }

    /// The interpreter has finished a line (or its start-up).
    pub(crate) fn on_done(&mut self) {
        self.take_output();
        loop {
            let (f, truncated) = {
                let mut s = self.worker.shared.lock().unwrap();
                let f = s.finished.pop_front();
                let t = f.is_some() && std::mem::take(&mut s.truncated);
                (f, t)
            };
            let Some(f) = f else { break };
            match f {
                Finished::Started { status, elapsed, heap } => {
                    self.ready = true;
                    match status {
                        Status::Done => self.set_status(&format!(
                            "Ready. Started in {:.1}s, heap {}.",
                            elapsed.as_secs_f32(),
                            kb(heap)
                        )),
                        Status::Exited(c) => {
                            self.add(Kind::Note, &format!("Amber stopped while starting (exit {}).", c));
                            self.set_status("Amber failed to start.");
                        }
                    }
                }
                Finished::Ran { status, elapsed } => {
                    if truncated {
                        self.add(Kind::Note, "… (output cut at 64 KB)");
                    }
                    match status {
                        Status::Done => {}
                        // `\\`, which leaves Amber's own REPL
                        Status::Exited(0) => {
                            self.add(Kind::Note, "(\\\\ quits Amber's terminal REPL. Here Amber carries on; switch apps to leave.)")
                        }
                        Status::Exited(c) => self.add(
                            Kind::Note,
                            &format!(
                                "Amber stopped (exit {}). It carries on, but if things look wrong, close and \
                                 reopen the app.",
                                c
                            ),
                        ),
                    }
                    // trim first: it moves the running line's echo up with everything else
                    self.trim_scrollback();
                    let echo = self.running.take().map(|(_, l)| l).unwrap_or(0);
                    self.out_entry = None;
                    // A long result: show it from its start, in scroll mode, as
                    // ollama-client does with a long reply. Otherwise follow the bottom.
                    if self.lines.len().saturating_sub(echo) > self.visible_rows && self.waiting.is_empty() {
                        self.scroll = echo.min(self.max_scroll());
                        self.scroll_mode = true;
                    } else {
                        self.scroll_mode = false;
                        self.scroll = self.max_scroll();
                    }
                    let (heap, _) = amber_engine::mem_stats();
                    self.set_status(&format!("{} · heap {}", ms(elapsed), kb(heap)));
                }
            }
        }
        if self.running.is_none() {
            if self.waiting.is_empty() {
                self.ticking.store(false, Ordering::SeqCst);
            } else if self.ready {
                self.run_next();
                return;
            }
        }
        self.force_redraw();
    }

    // ---- menus -----------------------------------------------------------------

    /// F1: the programs saved in edlin, to run or read.
    fn programs_menu(&mut self) {
        let names = programs::list();
        if names.is_empty() {
            self.modals
                .show_notification(
                    "No programs yet.\n\nWrite one in the edlin app and save it with \"w name\"; then \
                     run it here with F1, or type \\l name.",
                    None,
                )
                .ok();
            self.force_redraw();
            return;
        }
        for n in &names {
            self.modals.add_list_item(n).ok();
        }
        self.modals.add_list_item("Cancel").ok();
        let name = match self.modals.get_radiobutton("edlin programs:") {
            Ok(c) if c != "Cancel" => c,
            _ => {
                self.force_redraw();
                return;
            }
        };
        let run = format!("Run it (\\l {})", name);
        self.modals.add_list_item(&run).ok();
        self.modals.add_list_item("Show its source").ok();
        self.modals.add_list_item("Cancel").ok();
        match self.modals.get_radiobutton(&name) {
            Ok(c) if c == run => self.submit_line(&format!("\\l {}", name)),
            Ok(c) if c == "Show its source" => self.show_source(&name),
            _ => self.force_redraw(),
        }
    }

    fn show_source(&mut self, name: &str) {
        match programs::read(name) {
            Some(text) => {
                let mut listing = format!("-- {} --\n", name);
                for (i, l) in text.lines().enumerate() {
                    writeln!(listing, "{:>3} {}", i + 1, l).ok();
                }
                self.add(Kind::Listing, &listing);
            }
            None => self.add(Kind::Note, &format!("Can't read \"{}\".", name)),
        }
        self.scroll_mode = false;
        self.follow();
        self.force_redraw();
    }

    fn help(&mut self) {
        self.add(Kind::Listing, HELP);
        self.scroll_mode = false;
        self.follow();
        self.force_redraw();
    }

    /// F4: interrupt the running line, font size, clear the screen.
    fn display_menu(&mut self) {
        const STOP: &str = "Interrupt the running line";
        if self.running.is_some() {
            self.modals.add_list_item(STOP).ok();
        }
        let items: Vec<(String, Option<Size>)> = Size::ALL
            .iter()
            .map(|&s| {
                let mark = if s == self.size { " (now)" } else { "" };
                (format!("Font: {}{}", s.name(), mark), Some(s))
            })
            .collect();
        for (label, _) in &items {
            self.modals.add_list_item(label).ok();
        }
        self.modals.add_list_item("Clear screen").ok();
        self.modals.add_list_item("Cancel").ok();
        match self.modals.get_radiobutton("Amber:") {
            Ok(c) if c == STOP => {
                amber_engine::interrupt();
                self.set_status("Interrupting…");
                self.force_redraw();
            }
            Ok(c) if c == "Clear screen" => self.clear(),
            Ok(c) => match items.iter().find(|(l, _)| *l == c) {
                Some((_, Some(s))) => self.set_size(*s),
                _ => self.force_redraw(),
            },
            Err(_) => self.force_redraw(),
        }
    }

    fn clear(&mut self) {
        // the running line's output, if any, starts a fresh entry
        self.entries.clear();
        self.lines.clear();
        self.last_entry_line = 0;
        self.out_entry = None;
        if let Some((t, _)) = self.running {
            self.running = Some((t, 0));
        }
        self.scroll = 0;
        self.scroll_mode = false;
        self.set_status("Cleared. Your variables are still defined (\\v).");
        self.force_redraw();
    }

    fn set_status(&mut self, s: &str) {
        self.status.clear();
        self.status.push_str(s);
    }

    // ---- drawing ---------------------------------------------------------------

    pub(crate) fn on_focus(&mut self, foreground: bool) {
        self.allow_redraw = foreground;
        if foreground {
            self.force_redraw();
        }
    }

    pub(crate) fn redraw(&mut self) {
        if self.allow_redraw && self.paint_sig() != self.last_paint_sig {
            self.force_redraw();
        }
    }

    fn paint_sig(&self) -> u64 {
        let mut h: u64 = 1469598103934665603; // FNV-1a
        let mut mix = |b: &[u8]| {
            for &x in b {
                h ^= x as u64;
                h = h.wrapping_mul(1099511628211);
            }
        };
        mix(&(self.scroll as u64).to_le_bytes());
        mix(&(self.lines.len() as u64).to_le_bytes());
        mix(self.lines.last().map(|l| l.text.as_bytes()).unwrap_or(&[]));
        mix(&[self.scroll_mode as u8, self.size as u8, self.running.is_some() as u8]);
        mix(&self.recall.browsing().map_or(0, |(i, _)| i as u64 + 1).to_le_bytes());
        mix(self.status.as_bytes());
        h
    }

    fn chrome_chars(&self) -> usize { ((self.screensize.x - 8) / 8).max(8) as usize }

    pub(crate) fn force_redraw(&mut self) {
        if !self.allow_redraw {
            return;
        }
        self.last_paint_sig = self.paint_sig();

        self.gam
            .draw_rectangle(
                self.gid,
                Rectangle::new_coords_with_style(
                    0,
                    0,
                    self.screensize.x,
                    self.screensize.y,
                    DrawStyle::new(PixelColor::Light, PixelColor::Light, 0),
                ),
            )
            .expect("couldn't clear screen");

        // title: state + mode, and the scroll position on the right
        let state = if !self.ready {
            "loading"
        } else if self.running.is_some() {
            "running"
        } else {
            "ready"
        };
        let mode = if self.scroll_mode {
            "SCROLL"
        } else if self.recall.browsing().is_some() {
            "HISTORY"
        } else {
            "EDIT"
        };
        let title = format!("Amber · {} · {}", state, mode);
        self.text(4, 2, &truncate(&title, self.chrome_chars().saturating_sub(10)), GlyphStyle::Regular);
        if self.lines.len() > self.visible_rows {
            let last = (self.scroll + self.visible_rows).min(self.lines.len());
            let pos = format!("{}-{}/{}", self.scroll + 1, last, self.lines.len());
            let x = self.screensize.x - (pos.chars().count() as isize * 8) - 4;
            self.text(x.max(0), 2, &pos, GlyphStyle::Regular);
        }
        // a rule under the title
        self.gam
            .draw_line(
                self.gid,
                Line::new_with_style(
                    Point::new(0, TRANSCRIPT_TOP - 2),
                    Point::new(self.screensize.x, TRANSCRIPT_TOP - 2),
                    DrawStyle::new(PixelColor::Dark, PixelColor::Dark, 1),
                ),
            )
            .ok();

        // the transcript, on the character grid
        let row_h = self.size.row_h();
        let cell = self.size.cell_w();
        let style = self.size.style();
        let mut batch = Batch::new(&self.gam, self.gid);
        for i in 0..self.visible_rows {
            let Some(line) = self.lines.get(self.scroll + i) else { break };
            let y = TRANSCRIPT_TOP + i as isize * row_h;
            if !line.grid {
                self.text(X0, y, &line.text, style);
                continue;
            }
            for piece in grid::layout(&line.text, self.size) {
                match piece {
                    Piece::Text { x, text } => self.text(X0 + x, y, &text, style),
                    Piece::Braille { col, dots } => {
                        let (x, cw, rh) = (X0 + col as isize * cell, cell, row_h);
                        let d = (cw / 4).max(2);
                        for bit in 0..8 {
                            if dots & (1 << bit) != 0 {
                                let (c, r) = grid::braille_dot(bit);
                                let px = x + c * cw / 2 + (cw / 2 - d) / 2;
                                let py = y + r * rh / 4 + (rh / 4 - d) / 2;
                                batch.rect(px, py, px + d - 1, py + d - 1);
                            }
                        }
                    }
                    Piece::Box { col, arms, heavy } => {
                        let x = X0 + col as isize * cell;
                        let (cx, cy) = (x + cell / 2, y + row_h / 2);
                        let w = if heavy { 1 } else { 0 };
                        if arms & grid::LEFT != 0 {
                            batch.rect(x, cy, cx, cy + w);
                        }
                        if arms & grid::RIGHT != 0 {
                            batch.rect(cx, cy, x + cell - 1, cy + w);
                        }
                        if arms & grid::UP != 0 {
                            batch.rect(cx, y, cx + w, cy);
                        }
                        if arms & grid::DOWN != 0 {
                            batch.rect(cx, cy, cx + w, y + row_h - 1);
                        }
                    }
                }
            }
        }
        batch.flush();

        // footer: status + key hints (the input line itself is GAM's)
        let fy = self.screensize.y - FOOTER_H;
        self.text(4, fy, &truncate(&self.status, self.chrome_chars()), GlyphStyle::Regular);
        let hint = if self.scroll_mode {
            "↑↓ line  ←→ page  F3 edit  F4 more"
        } else if self.recall.browsing().is_some() {
            "↑↓ history  ←→ edit  Enter runs it"
        } else {
            "F1 programs F2 help F3 scroll F4 more"
        };
        self.text(4, fy + LINE_H, &truncate(hint, self.chrome_chars()), GlyphStyle::Regular);

        self.gam.redraw().unwrap();
    }

    fn text(&self, x: isize, y: isize, s: &str, style: GlyphStyle) {
        let mut tv = TextView::new(
            self.gid,
            TextBounds::GrowableFromTl(Point::new(x, y), (self.screensize.x - x).max(1) as u16),
        );
        tv.draw_border = false;
        tv.clear_area = false;
        tv.margin = Point::new(0, 0);
        tv.style = style;
        write!(tv.text, "{}", s).ok();
        self.gam.post_textview(&mut { tv }).ok();
    }
}

/// Filled rectangles for the plot glyphs, sent to the GAM 32 to a message.
struct Batch<'a> {
    gam: &'a Gam,
    gid: Gid,
    list: GamObjectList,
    count: usize,
}

impl<'a> Batch<'a> {
    fn new(gam: &'a Gam, gid: Gid) -> Self { Batch { gam, gid, list: GamObjectList::new(gid), count: 0 } }

    fn rect(&mut self, x0: isize, y0: isize, x1: isize, y1: isize) {
        let r = GamObjectType::Rect(Rectangle::new_coords_with_style(
            x0,
            y0,
            x1,
            y1,
            DrawStyle::new(PixelColor::Dark, PixelColor::Dark, 0),
        ));
        if let Err(r) = self.list.push(r) {
            self.flush();
            self.list.push(r).ok();
        }
        self.count += 1;
    }

    fn flush(&mut self) {
        if self.count > 0 {
            self.gam.draw_list(self.list).ok();
        }
        self.list = GamObjectList::new(self.gid);
        self.count = 0;
    }
}

/// Columns and rows of the transcript grid at `size`.
fn grid_dims(screensize: Point, size: Size) -> (usize, usize) {
    let cols = ((screensize.x - 2 * X0) / size.cell_w()).max(8) as usize;
    let rows = ((screensize.y - TRANSCRIPT_TOP - FOOTER_H) / size.row_h()).max(1) as usize;
    (cols, rows)
}

/// The decodable prefix of `buf` as text, leaving an incomplete UTF-8
/// sequence at its end for next time (invalid bytes become U+FFFD).
fn take_utf8(buf: &mut Vec<u8>) -> String {
    match std::str::from_utf8(buf) {
        Ok(s) => {
            let s = s.to_string();
            buf.clear();
            s
        }
        Err(e) if e.error_len().is_none() => {
            let n = e.valid_up_to();
            let s = String::from_utf8_lossy(&buf[..n]).into_owned();
            buf.drain(..n);
            s
        }
        Err(_) => {
            let s = String::from_utf8_lossy(buf).into_owned();
            buf.clear();
            s
        }
    }
}

fn kb(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f32 / (1024.0 * 1024.0))
    } else {
        format!("{} KB", bytes / 1024)
    }
}

fn ms(d: Duration) -> String {
    if d.as_millis() < 1000 { format!("{} ms", d.as_millis()) } else { format!("{:.1} s", d.as_secs_f32()) }
}

/// Truncate to at most `max` chars, appending '…' if anything was cut.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
