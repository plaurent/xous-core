//! The IRC UI: one scrollable window per channel / private chat (plus a server
//! window), above GAM's standard predictive text-entry line.
//!
//! The screen layout and input model follow apps/ollama-client: we register a
//! `UxType::Chat` context, so GAM/IMEF own the input line at the bottom and hand
//! us the content canvas above it. A finished line arrives as one `String` via
//! the `Line` opcode; arrows and function keys arrive via `rawkeys` in parallel
//! with the IME, and the arrows only scroll in **scroll mode** (F3) — in edit
//! mode the IME uses them to move the input cursor.
//!
//! Every window keeps its own message history ([`Window::msgs`], capped at
//! [`MAX_MSGS`]); only the *active* window is word-wrapped into display
//! [`IrcClient::lines`], so a font change or window switch re-wraps one window,
//! not all of them. Messages that arrive in a window you aren't looking at (or
//! while the app is in the background) are counted as unread; the footer's
//! activity line shows those counts for every window (`!` = you were mentioned,
//! or a private message), and switching to the window shows a "new messages"
//! rule where you left off.
//!
//! The socket lives on its own thread (see `conn.rs`); its events are drained
//! here on `AppOp::Net`.

use core::fmt::Write as _;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use gam::*;
use num_traits::ToPrimitive;

use crate::AppOp;
use crate::config::{Config, DEFAULT_PLAIN_PORT, DEFAULT_TLS_PORT, Login};
use crate::conn::{Connection, Event};
use crate::irc::{self, Message};

/// Layout metrics, in pixels. Regular glyphs are ~15 px tall. The chrome (title,
/// status, footer) is always Regular; only the transcript changes with the font
/// toggle (see the `font_*` helpers).
const LINE_H: isize = 16;
/// Top of the transcript, below the one-line title bar.
const TRANSCRIPT_TOP: isize = 20;
/// Footer inside our content canvas: a status line + an activity/hint line.
/// (The input & prediction area below this is drawn by GAM, not us.)
const FOOTER_H: isize = 2 * LINE_H + 4;
/// Transcript text starts here; the gap to its left holds the mention bar.
const TEXT_X: isize = 6;

/// Messages kept per window. Older ones are dropped [`TRIM_BATCH`] at a time, so
/// the active window is re-wrapped only occasionally rather than per message.
const MAX_MSGS: usize = 400;
const TRIM_BATCH: usize = 50;
/// Waits between automatic reconnects after a dropped connection.
const RECONNECT_DELAYS: [u64; 5] = [5, 15, 30, 60, 120];
/// After a NickServ IDENTIFY, join channels once the login is confirmed — or
/// after this long, if it never is.
const LOGIN_WAIT: Duration = Duration::from_secs(10);
const QUIT_MESSAGE: &str = "Precursor IRC";
const VERSION_REPLY: &str = "Precursor IRC client (Xous)";
/// Bytes of message text per PRIVMSG, leaving room under the 512-byte line limit
/// for the command, target and the `:nick!user@host` prefix the server adds.
const MAX_TEXT_BYTES: usize = 400;

const HELP: &str = "Commands:\n\
/join #chan · /part [msg] · /close\n\
/msg nick text · /query nick · /me action\n\
/notice nick text · /nick new · /topic [text]\n\
/names · /whois nick · /away [msg]\n\
/ns cmd (NickServ) · /cs cmd (ChanServ)\n\
/identify · /register pass email · /verify code\n\
/w N (or /N) window N · /n next active\n\
/connect · /disconnect · /quote raw line\n\
/clear · /help. Start with // to send a line beginning with /.";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Server,
    Channel,
    Query,
}

#[derive(Clone, Copy, PartialEq)]
enum MsgKind {
    /// someone talking (counts as unread)
    Chat,
    /// someone talking to/about us (unread, highlighted)
    Mention,
    /// our own message
    Own,
    /// join / part / quit / nick / mode (hideable)
    Event,
    Info,
    Error,
}

impl MsgKind {
    fn counts(self) -> bool { matches!(self, MsgKind::Chat | MsgKind::Mention) }
}

struct Msg {
    /// local minute of the day it arrived, if the clock is set
    time: Option<u16>,
    kind: MsgKind,
    /// fully formatted, e.g. `<nick> hello`
    text: String,
}

/// One window: the server, a channel, or a private chat.
struct Window {
    name: String,
    kind: Kind,
    msgs: VecDeque<Msg>,
    /// messages that arrived while not being looked at
    unread: usize,
    /// one of those mentions us (or it's a private chat)
    highlight: bool,
    /// index in `msgs` of the first message not yet seen, for the "new" rule
    marker: Option<usize>,
    topic: String,
    /// NAMES list, with membership prefixes (`@op`, `+voice`)
    users: Vec<String>,
    /// NAMES entries arriving (353) until the end-of-list (366)
    names_acc: Vec<String>,
    /// the user asked for the list (show it when it arrives)
    names_requested: bool,
    /// we are currently in this channel
    joined: bool,
}

impl Window {
    fn new(name: &str, kind: Kind) -> Self {
        Window {
            name: name.to_string(),
            kind,
            msgs: VecDeque::new(),
            unread: 0,
            highlight: false,
            marker: None,
            topic: String::new(),
            users: Vec::new(),
            names_acc: Vec::new(),
            names_requested: false,
            joined: false,
        }
    }

    fn remove_user(&mut self, nick: &str) -> bool {
        let before = self.users.len();
        self.users.retain(|u| !irc::eq_nick(irc::bare_nick(u), nick));
        self.users.len() != before
    }
}

/// One display row of the active window.
struct DLine {
    text: String,
    /// draw the mention bar in the left margin
    mark: bool,
    /// the "new messages" rule
    rule: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Offline,
    /// TLS check / DNS / TCP connect in progress
    Connecting,
    /// socket up; NICK/USER sent, waiting for the welcome (001)
    Registering,
    Online,
}

/// Glyph metrics used to size the layout. Heights come from blitstr2
/// (Regular = 15 px, Large = 24 px). `font_char_w` is a rough Regular-font
/// estimate, used only to truncate the chrome lines; the transcript is wrapped
/// by real glyph widths (see [`glyph_advance`]).
fn font_char_w(large: bool) -> isize { if large { 13 } else { 8 } }
fn font_row_h(large: bool) -> isize { if large { 26 } else { 16 } }
fn font_style(large: bool) -> GlyphStyle { if large { GlyphStyle::Large } else { GlyphStyle::Regular } }

pub(crate) struct IrcClient {
    gam: gam::Gam,
    _token: [u32; 4],
    gid: Gid,
    screensize: Point,
    modals: modals::Modals,

    config: Config,

    conn: Option<Connection>,
    state: State,
    /// our current nick (may differ from the configured one, e.g. `nick_`)
    nick: String,
    /// the connection reached `Online`, so a drop should auto-reconnect
    was_online: bool,
    /// the user asked to disconnect; don't reconnect
    user_quit: bool,
    reconnect_at: Option<Instant>,
    reconnect_attempt: usize,
    /// channels we were in when the connection dropped, to rejoin
    rejoin: Vec<String>,
    /// waiting for a NickServ login before auto-joining; join at this deadline
    login_deadline: Option<Instant>,
    /// SASL negotiation in progress (holding registration with CAP)
    sasl_pending: bool,
    /// SASL wasn't available; fall back to NickServ IDENTIFY after welcome
    sasl_fallback: bool,
    /// switch to this channel's window when our JOIN is confirmed
    pending_switch: Option<String>,

    windows: Vec<Window>,
    active: usize,

    /// Word-wrapped display lines of the active window (what we render).
    lines: Vec<DLine>,
    /// Index of the first visible transcript line.
    scroll: usize,
    /// How many transcript lines fit on screen.
    visible_rows: usize,
    /// Pixel width a transcript line may fill before wrapping.
    max_px: isize,
    /// When true, ↑/↓/←/→ scroll the transcript; when false they edit the input
    /// line (via the IME). Toggled with F3.
    scroll_mode: bool,
    status: String,

    /// time server, for message timestamps
    time_conn: xous::CID,
    time_init: bool,
    /// local minute of the day, refreshed once per batch of events
    now_min: Option<u16>,

    /// Connection back to our own server, for the connection thread to wake us.
    self_conn: xous::CID,

    /// Only paint when we hold focus (GAM may poke redraw while backgrounded).
    allow_redraw: bool,
    /// Bumped whenever the visible transcript changes.
    view_gen: u64,
    /// Signature of the last painted screen, to skip redundant redraws.
    last_paint_sig: u64,
}

impl IrcClient {
    pub(crate) fn new(sid: xous::SID) -> Self {
        let xns = xous_names::XousNames::new().expect("couldn't connect to Xous Namespace Server");
        let gam = gam::Gam::new(&xns).expect("can't connect to Graphical Abstraction Manager");

        // Bring up our no-op predictor before registering, so GAM can connect to it
        // when the input line is first focused.
        crate::predictor::start();

        let token = gam
            .register_ux(UxRegistration {
                app_name: String::from(gam::APP_NAME_IRC_CLIENT),
                // Chat gives us the standard predictive text-entry line; GAM shrinks
                // our content canvas to sit above it.
                ux_type: gam::UxType::Chat,
                // A predictor is required for the input line to function; ours offers
                // no suggestions (empty prediction bar).
                predictor: Some(String::from(crate::predictor::SERVER_NAME_IRC_PREDICTOR)),
                listener: sid.to_array(),
                redraw_id: AppOp::Redraw.to_u32().unwrap(),
                // completed input lines (Enter) arrive here as a String
                gotinput_id: Some(AppOp::Line.to_u32().unwrap()),
                audioframe_id: None,
                focuschange_id: Some(AppOp::FocusChange.to_u32().unwrap()),
                // arrows / F-keys still reach us here, in parallel with the IME
                rawkeys_id: Some(AppOp::Rawkeys.to_u32().unwrap()),
            })
            .expect("couldn't register Ux context for irc-client")
            .unwrap();

        let gid = gam.request_content_canvas(token).expect("couldn't get content canvas");
        // Bounds already exclude the input/prediction area GAM manages for us.
        let screensize = gam.get_canvas_bounds(gid).expect("couldn't get dimensions of content canvas");

        let modals = modals::Modals::new(&xns).expect("couldn't connect to Modals");
        let self_conn = xous::connect(sid).unwrap();
        let time_conn = xous::connect(xous::SID::from_bytes(b"timeserverpublic").unwrap()).unwrap();

        // Config::load() blocks until the PDDB is mounted.
        let config = Config::load();
        let large = config.large_font;

        let mut app = IrcClient {
            gam,
            _token: token,
            gid,
            screensize,
            modals,
            nick: config.nick.trim().to_string(),
            config,
            conn: None,
            state: State::Offline,
            was_online: false,
            user_quit: false,
            reconnect_at: None,
            reconnect_attempt: 0,
            rejoin: Vec::new(),
            login_deadline: None,
            sasl_pending: false,
            sasl_fallback: false,
            pending_switch: None,
            windows: vec![Window::new("", Kind::Server)],
            active: 0,
            lines: Vec::new(),
            scroll: 0,
            visible_rows: ((screensize.y - TRANSCRIPT_TOP - FOOTER_H) / font_row_h(large)).max(1) as usize,
            max_px: transcript_width(screensize, large),
            scroll_mode: false,
            status: String::new(),
            time_conn,
            time_init: false,
            now_min: None,
            self_conn,
            allow_redraw: false,
            view_gen: 0,
            last_paint_sig: 0,
        };
        app.windows[0].name = app.config.host.clone();
        app.refresh_clock();

        app.info(
            0,
            "IRC chat for Precursor. F1 menu · F2 windows · F3 scroll · F4 display. /help for commands.",
        );
        if app.config.is_ready() {
            app.connect();
        } else {
            app.info(
                0,
                "Not set up yet. Press F1 to choose a server and a nickname (and, optionally, your \
                 NickServ password and channels to join).",
            );
            app.set_status("Press F1 to set up.");
        }
        app
    }

    // ---- windows & messages ----------------------------------------------

    fn find_window(&self, name: &str) -> Option<usize> {
        self.windows.iter().position(|w| w.kind != Kind::Server && irc::eq_nick(&w.name, name))
    }

    /// The window for `name`, created (at the end of the list) if needed.
    fn ensure_window(&mut self, name: &str, kind: Kind) -> usize {
        match self.find_window(name) {
            Some(i) => i,
            None => {
                self.windows.push(Window::new(name, kind));
                self.windows.len() - 1
            }
        }
    }

    fn info(&mut self, w: usize, text: &str) { self.add_msg(w, MsgKind::Info, text.to_string()); }

    fn error(&mut self, w: usize, text: &str) { self.add_msg(w, MsgKind::Error, format!("! {}", text)); }

    /// Append a message to window `w`, updating its unread count and, if it is
    /// the active window, the display.
    fn add_msg(&mut self, w: usize, kind: MsgKind, text: String) {
        let viewing = w == self.active && self.allow_redraw;
        let time = self.now_min;
        let win = &mut self.windows[w];
        if kind.counts() && !viewing {
            if win.marker.is_none() {
                win.marker = Some(win.msgs.len());
            }
            win.unread += 1;
            if kind == MsgKind::Mention || win.kind == Kind::Query {
                win.highlight = true;
            }
        }
        win.msgs.push_back(Msg { time, kind, text });
        let mut trimmed = false;
        if win.msgs.len() > MAX_MSGS + TRIM_BATCH {
            win.msgs.drain(..TRIM_BATCH);
            win.marker = win.marker.map(|m| m.saturating_sub(TRIM_BATCH));
            trimmed = true;
        }
        if w != self.active {
            return;
        }
        let at_bottom = self.scroll >= self.max_scroll();
        if trimmed {
            let before = self.lines.len();
            self.rewrap();
            self.scroll = self.scroll.saturating_sub(before.saturating_sub(self.lines.len()));
        } else {
            let i = self.windows[w].msgs.len() - 1;
            self.push_lines(i);
        }
        // follow new text, unless the user has scrolled up to read
        if !self.scroll_mode || at_bottom {
            self.scroll = self.max_scroll();
        }
        self.view_gen += 1;
    }

    /// Append the display lines for message `i` of the active window.
    fn push_lines(&mut self, i: usize) {
        let win = &self.windows[self.active];
        let m = &win.msgs[i];
        if m.kind == MsgKind::Event && !self.config.show_joins {
            return;
        }
        if win.marker == Some(i) {
            let new = win.msgs.iter().skip(i).filter(|m| m.kind.counts()).count();
            let label = if new == 1 { String::from(" 1 new ") } else { format!(" {} new ", new.max(1)) };
            self.lines.push(DLine { text: label, mark: false, rule: true });
        }
        let mut text = String::new();
        if self.config.timestamps {
            if let Some(t) = m.time {
                write!(text, "{:02}:{:02} ", t / 60, t % 60).ok();
            }
        }
        text.push_str(&m.text);
        let mark = m.kind == MsgKind::Mention;
        for line in wrap(&text, self.max_px, self.config.large_font, "  ") {
            self.lines.push(DLine { text: line, mark, rule: false });
        }
    }

    /// Rebuild `lines` from the active window at the current wrap width.
    fn rewrap(&mut self) {
        self.lines.clear();
        for i in 0..self.windows[self.active].msgs.len() {
            self.push_lines(i);
        }
        self.view_gen += 1;
    }

    /// Recompute wrap width + visible-row count for the current font, then
    /// re-wrap and clamp the scroll position.
    fn recompute_layout(&mut self) {
        let large = self.config.large_font;
        self.max_px = transcript_width(self.screensize, large);
        self.visible_rows =
            ((self.screensize.y - TRANSCRIPT_TOP - FOOTER_H) / font_row_h(large)).max(1) as usize;
        let at_bottom = self.scroll >= self.max_scroll();
        self.rewrap();
        self.scroll = if at_bottom { self.max_scroll() } else { self.scroll.min(self.max_scroll()) };
    }

    /// Make window `i` the active one: mark it read, and show it from the "new
    /// messages" rule if there is one, otherwise from the bottom.
    fn switch_to(&mut self, i: usize) {
        if i >= self.windows.len() {
            return;
        }
        if i != self.active {
            // leaving: everything there has now been seen
            self.windows[self.active].marker = None;
            self.active = i;
        }
        self.show_active();
        let w = &self.windows[i];
        let desc = match w.kind {
            Kind::Server => format!("Server window ({}).", self.config.host),
            Kind::Channel if !w.joined => format!("{} (not joined).", w.name),
            Kind::Channel if !w.topic.is_empty() => format!("{}: {}", w.name, w.topic),
            Kind::Channel => format!("{} · {} users.", w.name, w.users.len()),
            Kind::Query => format!("Private chat with {}.", w.name),
        };
        self.set_status(&desc);
        self.force_redraw();
    }

    /// Re-wrap the active window, mark it read and position the view.
    fn show_active(&mut self) {
        let had_unread = {
            let w = &mut self.windows[self.active];
            let n = w.unread;
            w.unread = 0;
            w.highlight = false;
            n > 0
        };
        self.rewrap();
        let rule = self.lines.iter().position(|l| l.rule);
        match rule {
            Some(r) if had_unread => {
                // show the rule near the top so the new messages read from the start
                self.scroll = r.saturating_sub(1).min(self.max_scroll());
                self.scroll_mode = self.scroll < self.max_scroll();
            }
            _ => {
                self.scroll = self.max_scroll();
                self.scroll_mode = false;
            }
        }
    }

    /// The next window with unread messages (highlighted ones first).
    fn next_active_window(&self) -> Option<usize> {
        let n = self.windows.len();
        let order = (1..n).map(|k| (self.active + k) % n);
        order
            .clone()
            .find(|&i| self.windows[i].highlight)
            .or_else(|| order.into_iter().find(|&i| self.windows[i].unread > 0))
    }

    fn max_scroll(&self) -> usize { self.lines.len().saturating_sub(self.visible_rows) }

    fn overflowing(&self) -> bool { self.lines.len() > self.visible_rows }

    fn scroll_by(&mut self, delta: isize) {
        let target = (self.scroll as isize + delta).max(0) as usize;
        self.scroll = target.min(self.max_scroll());
        self.force_redraw();
    }

    /// Character budget for the chrome (title/status/footer), which is always
    /// drawn in the Regular font, whatever the transcript font is.
    fn chrome_chars(&self) -> usize { ((self.screensize.x - 8) / font_char_w(false)).max(8) as usize }

    fn set_status(&mut self, s: &str) {
        self.status.clear();
        self.status.push_str(s);
    }

    /// Read the local time from the time server (once per batch of events).
    fn refresh_clock(&mut self) {
        let scalar = |op: usize| match xous::send_message(
            self.time_conn,
            xous::Message::new_blocking_scalar(op, 0, 0, 0, 0),
        ) {
            Ok(xous::Result::Scalar2(hi, lo)) => Some(((hi as u64) << 32 | lo as u64) as i64),
            Ok(xous::Result::Scalar1(v)) => Some(v as i64),
            _ => None,
        };
        if !self.time_init {
            // WallClockTimeInit (6): true once the RTC and time zone have been set
            self.time_init = scalar(6).unwrap_or(0) != 0;
            if !self.time_init {
                self.now_min = None;
                return;
            }
        }
        // GetLocalTimeMs (4) answers high half first
        self.now_min = scalar(4).map(|ms| (ms.div_euclid(60_000)).rem_euclid(24 * 60) as u16);
    }

    // ---- connection --------------------------------------------------------

    fn send(&self, line: &str) {
        if let Some(c) = &self.conn {
            c.send(line);
        }
    }

    fn online(&self) -> bool { self.state == State::Online }

    /// Open a connection to the configured server (closing any current one).
    fn connect(&mut self) {
        if !self.config.is_ready() {
            self.setup_wizard();
            if !self.config.is_ready() {
                return;
            }
        }
        if let Some(c) = self.conn.take() {
            c.close();
        }
        self.windows[0].name = self.config.host.clone();
        self.nick = self.config.nick.trim().to_string();
        self.state = State::Connecting;
        self.was_online = false;
        self.user_quit = false;
        self.reconnect_at = None;
        self.login_deadline = None;
        self.sasl_pending = false;
        self.sasl_fallback = false;
        let msg = format!(
            "Connecting to {}:{}{} as {}…",
            self.config.host,
            self.config.port,
            if self.config.use_tls { " (TLS)" } else { "" },
            self.nick
        );
        self.info(0, &msg);
        self.set_status(&msg);
        self.conn = Some(Connection::start(&self.config, self.self_conn));
        self.force_redraw();
    }

    /// Leave the server (no automatic reconnect).
    fn disconnect(&mut self) {
        self.user_quit = true;
        self.reconnect_at = None;
        match &self.conn {
            Some(c) => {
                if self.state == State::Online || self.state == State::Registering {
                    c.send(&format!("QUIT :{}", QUIT_MESSAGE));
                }
                c.close();
                self.set_status("Disconnecting…");
            }
            None => {
                self.info(0, "Automatic reconnect cancelled.");
                self.set_status("Offline. F1 → Connect.");
            }
        }
        self.force_redraw();
    }

    /// On app exit: say goodbye to the server, best effort.
    pub(crate) fn shutdown(&mut self) {
        if let Some(c) = &self.conn {
            c.send(&format!("QUIT :{}", QUIT_MESSAGE));
            c.close();
            // give the connection thread a moment to flush the QUIT
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// The connection thread has queued events.
    pub(crate) fn on_net(&mut self) {
        let events = match &self.conn {
            Some(c) => c.drain(),
            None => return,
        };
        if events.is_empty() {
            return;
        }
        self.refresh_clock();
        for ev in events {
            match ev {
                Event::Status(s) => self.set_status(&s),
                Event::Connected => self.on_connected(),
                Event::Line(line) => {
                    if let Some(m) = Message::parse(&line) {
                        self.handle(&m);
                    }
                }
                Event::Closed(reason) => {
                    self.on_closed(reason);
                    break; // nothing more can arrive on this connection
                }
            }
        }
        self.redraw();
    }

    /// Socket up: register (`CAP`/`PASS`/`NICK`/`USER`).
    fn on_connected(&mut self) {
        self.state = State::Registering;
        self.set_status("Connected. Registering…");
        if !self.config.server_pass.is_empty() {
            self.send(&format!("PASS {}", self.config.server_pass));
        }
        if self.config.login == Login::Sasl && self.config.wants_login() {
            // hold registration open until the SASL exchange is done (CAP END)
            self.sasl_pending = true;
            self.send("CAP REQ :sasl");
        }
        self.send(&format!("NICK {}", self.nick));
        let realname = if self.config.realname.trim().is_empty() {
            crate::config::DEFAULT_REALNAME.to_string()
        } else {
            self.config.realname.trim().to_string()
        };
        self.send(&format!("USER {} 0 * :{}", self.config.username(), realname));
    }

    fn on_closed(&mut self, reason: Option<String>) {
        self.conn = None;
        self.state = State::Offline;
        self.login_deadline = None;
        self.sasl_pending = false;
        // remember which channels to rejoin
        let mut rejoin = Vec::new();
        for w in self.windows.iter_mut() {
            if w.kind == Kind::Channel && w.joined {
                rejoin.push(w.name.clone());
                w.joined = false;
            }
        }
        if !rejoin.is_empty() {
            self.rejoin = rejoin;
        }
        let text = match &reason {
            Some(r) => format!("Disconnected: {}", r),
            None => String::from("Disconnected."),
        };
        for i in 0..self.windows.len() {
            if i == 0 || self.windows[i].kind == Kind::Channel {
                self.add_msg(i, MsgKind::Error, format!("! {}", text));
            }
        }
        if reason.is_some() && !self.user_quit && self.was_online {
            let delay = RECONNECT_DELAYS[self.reconnect_attempt.min(RECONNECT_DELAYS.len() - 1)];
            self.reconnect_attempt += 1;
            self.reconnect_at = Some(Instant::now() + Duration::from_secs(delay));
            self.set_status(&format!("Disconnected. Reconnecting in {}s (F1 to stop).", delay));
        } else if reason.is_some() {
            if self.active != 0 {
                // the reason is spelled out in the server window
                self.switch_to(0);
            }
            self.set_status("Couldn't connect — see above. F1 → Connect to retry.");
        } else {
            self.set_status("Disconnected. F1 → Connect.");
        }
        self.was_online = false;
        self.force_redraw();
    }

    /// Once a second: reconnect and auto-join timers.
    pub(crate) fn on_tick(&mut self) {
        let now = Instant::now();
        if let Some(at) = self.reconnect_at {
            if now >= at {
                self.reconnect_at = None;
                self.connect();
            } else {
                let secs = at.duration_since(now).as_secs() + 1;
                self.set_status(&format!("Disconnected. Reconnecting in {}s (F1 to stop).", secs));
                self.redraw();
            }
        }
        if let Some(at) = self.login_deadline {
            if now >= at {
                self.info(0, "No login confirmation from NickServ; joining channels anyway.");
                self.join_initial();
                self.redraw();
            }
        }
    }

    /// Join the auto-join channels — or, after a reconnect, the channels we were in.
    fn join_initial(&mut self) {
        self.login_deadline = None;
        let mut chans = self.config.autojoin();
        for c in std::mem::take(&mut self.rejoin) {
            if !chans.iter().any(|a| irc::eq_nick(a, &c)) {
                chans.push(c);
            }
        }
        if chans.is_empty() {
            self.set_status(&format!("Online as {}. /join #channel, or F2 → Join.", self.nick));
            return;
        }
        // batch into as few JOIN lines as fit
        let mut line = String::new();
        for c in &chans {
            if !line.is_empty() && line.len() + c.len() + 1 > MAX_TEXT_BYTES {
                self.send(&format!("JOIN {}", line));
                line.clear();
            }
            if !line.is_empty() {
                line.push(',');
            }
            line.push_str(c);
        }
        if !line.is_empty() {
            self.send(&format!("JOIN {}", line));
        }
        self.set_status(&format!("Online as {}. Joining {}…", self.nick, chans.join(" ")));
    }

    fn identify(&mut self) {
        let acct = self.config.account_name();
        self.send(&format!("PRIVMSG NickServ :IDENTIFY {} {}", acct, self.config.password));
        self.info(0, &format!("Identifying to NickServ as {}…", acct));
        self.set_status("Identifying with NickServ…");
    }

    // ---- server messages ----------------------------------------------------

    fn handle(&mut self, m: &Message) {
        let me = self.nick.clone();
        let from = m.nick().to_string();
        let is_me = irc::eq_nick(&from, &me);
        match m.command.as_str() {
            "001" => {
                self.nick = m.param(0).to_string();
                self.state = State::Online;
                self.was_online = true;
                self.reconnect_attempt = 0;
                self.info(0, &irc::strip_formatting(m.trailing()));
                self.set_status(&format!("Online as {}.", self.nick));
                // SASL still pending here means the server ignored our CAP
                // request (no IRCv3 support): fall back to NickServ too
                let identify = self.config.wants_login()
                    && (self.config.login == Login::NickServ || self.sasl_fallback || self.sasl_pending);
                self.sasl_pending = false;
                if identify {
                    self.identify();
                    self.login_deadline = Some(Instant::now() + LOGIN_WAIT);
                } else {
                    self.join_initial();
                }
            }
            "433" | "432" | "436" if self.state == State::Registering => {
                // nick taken (or invalid) during registration: try an alternative
                let base = if m.command == "433" { self.nick.clone() } else { String::from("precursor") };
                let alt = format!("{}_", base.chars().take(14).collect::<String>());
                self.info(0, &format!("Nickname {} unavailable; trying {}.", m.param(1), alt));
                self.nick = alt;
                self.send(&format!("NICK {}", self.nick));
            }
            "CAP" => {
                let sub = m.param(1).to_ascii_uppercase();
                let caps = m.trailing().to_ascii_lowercase();
                if sub == "ACK" && caps.split_whitespace().any(|c| c == "sasl") {
                    self.send("AUTHENTICATE PLAIN");
                } else if sub == "NAK" && self.sasl_pending {
                    self.info(0, "The server doesn't offer SASL; using NickServ IDENTIFY instead.");
                    self.sasl_pending = false;
                    self.sasl_fallback = true;
                    self.send("CAP END");
                }
            }
            "AUTHENTICATE" if m.param(0) == "+" => {
                let acct = self.config.account_name();
                let payload = format!("{}\0{}\0{}", acct, acct, self.config.password);
                self.send(&format!("AUTHENTICATE {}", irc::base64(payload.as_bytes())));
            }
            "900" => {
                self.info(0, &irc::strip_formatting(m.trailing()));
                if self.login_deadline.is_some() {
                    self.join_initial();
                }
            }
            "903" => {
                self.info(0, "SASL login succeeded.");
                self.sasl_pending = false;
                self.send("CAP END");
            }
            "902" | "904" | "905" | "906" | "907" | "908" => {
                if self.sasl_pending {
                    self.sasl_pending = false;
                    self.error(0, &format!("SASL login failed: {}", m.trailing()));
                    self.send("CAP END");
                }
            }
            "JOIN" => {
                let chan = m.param(0).to_string();
                if is_me {
                    let w = self.ensure_window(&chan, Kind::Channel);
                    self.windows[w].joined = true;
                    self.windows[w].users.clear();
                    self.windows[w].names_acc.clear();
                    self.info(w, &format!("You joined {}.", chan));
                    let switch =
                        self.pending_switch.as_deref().map(|p| irc::eq_nick(p, &chan)).unwrap_or(false);
                    if switch {
                        self.pending_switch = None;
                        self.switch_to(w);
                    }
                } else if let Some(w) = self.find_window(&chan) {
                    self.windows[w].users.push(from.clone());
                    self.add_msg(w, MsgKind::Event, format!("→ {} joined", from));
                }
            }
            "PART" => {
                let chan = m.param(0).to_string();
                if let Some(w) = self.find_window(&chan) {
                    let reason = if m.params.len() > 1 {
                        format!(" ({})", irc::strip_formatting(m.trailing()))
                    } else {
                        String::new()
                    };
                    if is_me {
                        self.windows[w].joined = false;
                        self.windows[w].users.clear();
                        self.info(w, &format!("You left {}.", chan));
                    } else {
                        self.windows[w].remove_user(&from);
                        self.add_msg(w, MsgKind::Event, format!("← {} left{}", from, reason));
                    }
                }
            }
            "KICK" => {
                let chan = m.param(0).to_string();
                let victim = m.param(1).to_string();
                let reason = irc::strip_formatting(m.trailing());
                if let Some(w) = self.find_window(&chan) {
                    if irc::eq_nick(&victim, &me) {
                        self.windows[w].joined = false;
                        self.windows[w].users.clear();
                        self.add_msg(
                            w,
                            MsgKind::Mention,
                            format!("! {} kicked you from {} ({})", from, chan, reason),
                        );
                    } else {
                        self.windows[w].remove_user(&victim);
                        self.add_msg(
                            w,
                            MsgKind::Event,
                            format!("← {} was kicked by {} ({})", victim, from, reason),
                        );
                    }
                }
            }
            "QUIT" => {
                let reason = irc::strip_formatting(m.trailing());
                for w in 0..self.windows.len() {
                    let here = match self.windows[w].kind {
                        Kind::Channel => self.windows[w].remove_user(&from),
                        Kind::Query => irc::eq_nick(&self.windows[w].name, &from),
                        Kind::Server => false,
                    };
                    if here {
                        self.add_msg(w, MsgKind::Event, format!("← {} quit ({})", from, reason));
                    }
                }
            }
            "NICK" => {
                let new = m.param(0).to_string();
                if is_me {
                    self.nick = new.clone();
                    self.info(0, &format!("You are now known as {}.", new));
                    self.set_status(&format!("You are now {}.", new));
                }
                for w in 0..self.windows.len() {
                    let here = match self.windows[w].kind {
                        Kind::Channel => {
                            let win = &mut self.windows[w];
                            let mut found = false;
                            for u in win.users.iter_mut() {
                                if irc::eq_nick(irc::bare_nick(u), &from) {
                                    let pfx_len = u.len() - irc::bare_nick(u).len();
                                    *u = format!("{}{}", &u[..pfx_len], new);
                                    found = true;
                                }
                            }
                            found
                        }
                        Kind::Query if irc::eq_nick(&self.windows[w].name, &from) => {
                            self.windows[w].name = new.clone();
                            true
                        }
                        _ => false,
                    };
                    if here {
                        self.add_msg(w, MsgKind::Event, format!("~ {} is now {}", from, new));
                    }
                }
            }
            "PRIVMSG" | "NOTICE" => self.handle_privmsg(m),
            "TOPIC" => {
                let chan = m.param(0).to_string();
                if let Some(w) = self.find_window(&chan) {
                    let topic = irc::strip_formatting(m.trailing());
                    self.windows[w].topic = topic.clone();
                    self.add_msg(w, MsgKind::Info, format!("{} set the topic: {}", from, topic));
                }
            }
            "332" => {
                let chan = m.param(1).to_string();
                let w = self.ensure_window(&chan, Kind::Channel);
                let topic = irc::strip_formatting(m.trailing());
                self.windows[w].topic = topic.clone();
                self.info(w, &format!("Topic: {}", topic));
            }
            "331" => {
                if let Some(w) = self.find_window(m.param(1)) {
                    self.windows[w].topic.clear();
                    self.info(w, "No topic is set.");
                }
            }
            "353" => {
                // RPL_NAMREPLY: <me> <type> <channel> :names…
                if let Some(w) = self.find_window(m.param(2)) {
                    let names: Vec<String> = m.trailing().split_whitespace().map(String::from).collect();
                    self.windows[w].names_acc.extend(names);
                }
            }
            "366" => {
                if let Some(w) = self.find_window(m.param(1)) {
                    let win = &mut self.windows[w];
                    let mut names = std::mem::take(&mut win.names_acc);
                    names.sort_by(|a, b| {
                        irc::rank(a)
                            .cmp(&irc::rank(b))
                            .then_with(|| irc::fold(irc::bare_nick(a)).cmp(&irc::fold(irc::bare_nick(b))))
                    });
                    win.users = names;
                    let n = win.users.len();
                    if std::mem::replace(&mut win.names_requested, false) {
                        let list = win.users.join(" ");
                        self.info(w, &format!("Users ({}): {}", n, list));
                    } else {
                        self.info(w, &format!("{} user{} here.", n, if n == 1 { "" } else { "s" }));
                    }
                    if w == self.active {
                        let name = self.windows[w].name.clone();
                        self.set_status(&format!("{} · {} users.", name, n));
                    }
                }
            }
            "MODE" => {
                let target = m.param(0).to_string();
                if irc::is_channel(&target) {
                    if let Some(w) = self.find_window(&target) {
                        let modes = m.params_from(1);
                        // keep the op/voice prefixes in the NAMES list roughly current
                        apply_member_modes(&mut self.windows[w], &m.params[1..]);
                        self.add_msg(w, MsgKind::Event, format!("~ {} sets mode {}", from, modes));
                    }
                } else {
                    self.info(0, &format!("Mode {} {}", target, m.params_from(1)));
                }
            }
            "INVITE" => {
                let chan = m.param(1).to_string();
                let a = self.active;
                self.add_msg(
                    a,
                    MsgKind::Mention,
                    format!("{} invites you to {} — /join {}", from, chan, chan),
                );
            }
            // WHOIS & away replies: show where the user is looking
            "311" => {
                let a = self.active;
                self.info(a, &format!("{} is {}@{} ({})", m.param(1), m.param(2), m.param(3), m.trailing()));
            }
            "301" | "312" | "313" | "317" | "319" | "330" | "338" | "378" | "671" => {
                let a = self.active;
                self.info(a, &format!("{} {}", m.param(1), irc::strip_formatting(&m.params_from(2))));
            }
            // end-of-list markers, and numerics that are just noise on a small screen
            // (server capabilities, topic author/time, channel creation time)
            "318" | "315" | "369" | "004" | "005" | "333" | "329" => {}
            "305" | "306" => {
                let a = self.active;
                self.info(a, m.trailing());
            }
            // errors the user should see right where they typed
            "401" | "402" | "403" | "404" | "405" | "406" | "421" | "432" | "433" | "436" | "437" | "442"
            | "443" | "461" | "471" | "473" | "474" | "475" | "476" | "477" | "478" | "482" | "489" => {
                let a = self.active;
                let what = m.param(1);
                let text = if what.is_empty() || m.params.len() <= 2 {
                    m.trailing().to_string()
                } else {
                    format!("{}: {}", what, m.trailing())
                };
                self.error(a, &text);
                self.set_status(&text);
            }
            "ERROR" => {
                let t = irc::strip_formatting(m.trailing());
                self.error(0, &t);
            }
            "PONG" => {}
            cmd if cmd.len() == 3 && cmd.chars().all(|c| c.is_ascii_digit()) => {
                // any other numeric (welcome, MOTD, stats…) goes to the server window
                let text = if m.params.len() > 1 { m.params_from(1) } else { m.trailing().to_string() };
                self.info(0, &irc::strip_formatting(&text));
            }
            _ => {}
        }
    }

    fn handle_privmsg(&mut self, m: &Message) {
        let notice = m.command == "NOTICE";
        let from = m.nick().to_string();
        let target = m.param(0);
        let raw = m.trailing();

        // server notices ("*** Looking up your hostname…")
        if !m.from_user() {
            self.info(
                0,
                &format!(
                    "-{}- {}",
                    if from.is_empty() { "server" } else { &from },
                    irc::strip_formatting(raw)
                ),
            );
            return;
        }

        // statusmsg targets like "@#chan" go to the channel
        let chan_target = target.trim_start_matches(['@', '+', '%', '~', '&']);
        let to_channel = irc::is_channel(chan_target);

        let mut action = false;
        let mut text = irc::strip_formatting(raw);
        if let Some((verb, args)) = irc::ctcp(raw) {
            if verb == "ACTION" {
                action = true;
                text = irc::strip_formatting(&args);
            } else {
                if !notice {
                    let reply = match verb.as_str() {
                        "VERSION" => Some(String::from(VERSION_REPLY)),
                        "PING" => Some(args.clone()),
                        "CLIENTINFO" => Some(String::from("ACTION CLIENTINFO PING VERSION")),
                        _ => None,
                    };
                    if let Some(r) = reply {
                        self.send(&format!("NOTICE {} :\x01{} {}\x01", from, verb, r));
                    }
                    self.info(0, &format!("CTCP {} from {}", verb, from));
                } else {
                    let a = self.active;
                    self.info(
                        a,
                        &format!("CTCP {} reply from {}: {}", verb, from, irc::strip_formatting(&args)),
                    );
                }
                return;
            }
        }

        let w = if to_channel {
            self.ensure_window(chan_target, Kind::Channel)
        } else if notice {
            // notices from services etc. show in a matching private chat, or
            // wherever the user is looking (and on the status line)
            self.find_window(&from).unwrap_or(self.active)
        } else {
            self.ensure_window(&from, Kind::Query)
        };

        let kind =
            if to_channel && irc::mentions(&text, &self.nick) { MsgKind::Mention } else { MsgKind::Chat };
        let line = if action {
            format!("* {} {}", from, text)
        } else if notice {
            format!("-{}- {}", from, text)
        } else {
            format!("<{}> {}", from, text)
        };
        self.add_msg(w, kind, line);

        if notice && !to_channel {
            self.set_status(&format!("-{}- {}", from, text));
            // NickServ confirming a login lets the auto-join go ahead
            if self.login_deadline.is_some() && irc::eq_nick(&from, "NickServ") {
                let t = text.to_ascii_lowercase();
                if t.contains("you are now identified") || t.contains("you are now logged in") {
                    self.join_initial();
                } else if t.contains("invalid password") || t.contains("not registered") {
                    self.error(w, "NickServ login failed — check the password under F1 → Login.");
                    self.join_initial();
                }
            }
        }
    }

    // ---- input / actions --------------------------------------------------

    /// Raw arrow / function keys, delivered in parallel with the IME. Printable
    /// keys, backspace and Enter are handled by the IME (Enter → `submit_line`),
    /// so we deliberately ignore them here.
    pub(crate) fn key(&mut self, k: char) {
        match k {
            // F1 main menu; F2 windows; F3 toggle scroll/edit; F4 display menu.
            '\u{11}' => self.main_menu(),
            '\u{12}' => self.window_menu(),
            '\u{13}' => self.toggle_scroll_mode(),
            '\u{14}' => self.display_menu(),
            // Arrows only act in scroll mode; in edit mode the IME uses them to
            // move the input cursor, so we leave them alone.
            '↑' if self.scroll_mode => self.scroll_by(-1),
            '↓' if self.scroll_mode => self.scroll_by(1),
            '←' if self.scroll_mode => self.scroll_by(-(self.visible_rows as isize - 1).max(1)),
            '→' if self.scroll_mode => self.scroll_by((self.visible_rows as isize - 1).max(1)),
            _ => {}
        }
    }

    fn toggle_scroll_mode(&mut self) {
        self.scroll_mode = !self.scroll_mode;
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

    /// A finished input line committed from the IME (user pressed Enter).
    pub(crate) fn submit_line(&mut self, text: &str) {
        let line = text.trim_end();
        if line.trim().is_empty() {
            return;
        }
        if !self.config.is_ready() {
            // first use: typing anything starts the setup (then connects)
            self.connect();
            return;
        }
        // Sending means we're composing again — return to edit mode at the bottom.
        self.scroll_mode = false;
        if let Some(rest) = line.strip_prefix("//") {
            let rest = format!("/{}", rest);
            self.say(&rest, false);
        } else if let Some(cmd) = line.strip_prefix('/') {
            let (cmd, args) = match cmd.split_once(' ') {
                Some((c, a)) => (c, a.trim()),
                None => (cmd, ""),
            };
            self.command(&cmd.to_ascii_lowercase(), args);
        } else {
            self.say(line, false);
        }
        self.scroll = self.max_scroll();
        self.force_redraw();
    }

    /// Send `text` to the active channel or private chat.
    fn say(&mut self, text: &str, action: bool) {
        let w = self.active;
        if self.windows[w].kind == Kind::Server {
            self.set_status("This is the server window — /join #channel or /msg nick text.");
            return;
        }
        let target = self.windows[w].name.clone();
        self.say_to(&target, text, action);
    }

    /// Send a message to `target`, echoing it in its window.
    fn say_to(&mut self, target: &str, text: &str, action: bool) {
        if !self.online() {
            self.set_status("Not connected — F1 → Connect.");
            return;
        }
        let w = if irc::is_channel(target) {
            self.find_window(target)
        } else {
            Some(self.ensure_window(target, Kind::Query))
        };
        if let Some(w) = w {
            // reading back what you wrote: the "new" rule has served its purpose
            if w == self.active && self.windows[w].marker.take().is_some() {
                self.rewrap();
            }
        }
        for piece in irc::split_message(text, MAX_TEXT_BYTES.saturating_sub(target.len())) {
            if action {
                self.send(&format!("PRIVMSG {} :\x01ACTION {}\x01", target, piece));
            } else {
                self.send(&format!("PRIVMSG {} :{}", target, piece));
            }
            let echo = if action {
                format!("* {} {}", self.nick, piece)
            } else {
                format!("<{}> {}", self.nick, piece)
            };
            match w {
                Some(w) => self.add_msg(w, MsgKind::Own, echo),
                None => {
                    let a = self.active;
                    self.add_msg(a, MsgKind::Own, format!("→{} {}", target, echo));
                }
            }
        }
    }

    fn command(&mut self, cmd: &str, args: &str) {
        let a = self.active;
        let need_online = !matches!(
            cmd,
            "help"
                | "clear"
                | "w"
                | "win"
                | "window"
                | "n"
                | "next"
                | "connect"
                | "server"
                | "disconnect"
                | "quit"
                | "close"
                | "query"
        ) && !cmd.chars().all(|c| c.is_ascii_digit());
        if need_online && !self.online() {
            self.set_status("Not connected — F1 → Connect.");
            return;
        }
        let (first, rest) = match args.split_once(' ') {
            Some((f, r)) => (f, r.trim()),
            None => (args, ""),
        };
        match cmd {
            "help" | "h" | "?" => self.info(a, HELP),
            "join" | "j" => {
                if first.is_empty() {
                    self.set_status("Usage: /join #channel [key]");
                    return;
                }
                let chan = if irc::is_channel(first) { first.to_string() } else { format!("#{}", first) };
                self.join(&chan, rest);
            }
            "part" | "leave" => {
                let (chan, msg) = if irc::is_channel(first) {
                    (first.to_string(), rest.to_string())
                } else if self.windows[a].kind == Kind::Channel {
                    (self.windows[a].name.clone(), args.to_string())
                } else {
                    self.set_status("Usage: /part [#channel] [message]");
                    return;
                };
                if msg.is_empty() {
                    self.send(&format!("PART {}", chan));
                } else {
                    self.send(&format!("PART {} :{}", chan, msg));
                }
            }
            "close" | "wc" => self.close_window(a),
            "msg" | "m" | "privmsg" => {
                if first.is_empty() || rest.is_empty() {
                    self.set_status("Usage: /msg nick text");
                    return;
                }
                let t = first.to_string();
                self.say_to(&t, rest, false);
            }
            "query" | "q" => {
                if first.is_empty() || irc::is_channel(first) {
                    self.set_status("Usage: /query nick [text]");
                    return;
                }
                let w = self.ensure_window(first, Kind::Query);
                self.switch_to(w);
                if !rest.is_empty() {
                    let t = first.to_string();
                    self.say_to(&t, rest, false);
                }
            }
            "me" | "action" => {
                if args.is_empty() {
                    self.set_status("Usage: /me does something");
                } else {
                    self.say(args, true);
                }
            }
            "notice" => {
                if first.is_empty() || rest.is_empty() {
                    self.set_status("Usage: /notice nick text");
                    return;
                }
                self.send(&format!("NOTICE {} :{}", first, rest));
                self.info(a, &format!("-> -{}- {}", first, rest));
            }
            "nick" => {
                if first.is_empty() {
                    self.set_status("Usage: /nick newnick");
                } else {
                    self.send(&format!("NICK {}", first));
                }
            }
            "topic" | "t" => {
                if self.windows[a].kind != Kind::Channel {
                    self.set_status("/topic works in a channel window.");
                    return;
                }
                let chan = self.windows[a].name.clone();
                if args.is_empty() {
                    self.send(&format!("TOPIC {}", chan));
                } else {
                    self.send(&format!("TOPIC {} :{}", chan, args));
                }
            }
            "names" | "who" => self.show_names(),
            "whois" | "wi" => {
                if first.is_empty() {
                    self.set_status("Usage: /whois nick");
                } else {
                    self.send(&format!("WHOIS {}", first));
                }
            }
            "away" => {
                if args.is_empty() {
                    self.send("AWAY");
                } else {
                    self.send(&format!("AWAY :{}", args));
                }
            }
            "ns" | "nickserv" => {
                if args.is_empty() {
                    self.set_status("Usage: /ns command (e.g. /ns help)");
                } else {
                    self.send(&format!("PRIVMSG NickServ :{}", args));
                    self.info(a, &format!("-> NickServ: {}", redact_ns(args)));
                }
            }
            "cs" | "chanserv" => {
                if args.is_empty() {
                    self.set_status("Usage: /cs command (e.g. /cs help)");
                } else {
                    self.send(&format!("PRIVMSG ChanServ :{}", args));
                    self.info(a, &format!("-> ChanServ: {}", args));
                }
            }
            "identify" | "id" => {
                if !args.is_empty() {
                    self.config.password = args.to_string();
                    if self.config.login == Login::None {
                        self.config.login = Login::NickServ;
                    }
                    self.config.save();
                }
                if self.config.password.is_empty() {
                    self.set_status("Usage: /identify password (or set it under F1 → Login).");
                } else {
                    self.identify();
                }
            }
            "register" => {
                if first.is_empty() || rest.is_empty() {
                    self.register_dialog();
                } else {
                    self.register(first, rest);
                }
            }
            "verify" => {
                if first.is_empty() {
                    self.verify_dialog();
                } else {
                    self.verify(first);
                }
            }
            "quote" | "raw" => {
                if !args.is_empty() {
                    self.send(args);
                    self.info(a, &format!("-> {}", args));
                }
            }
            "connect" | "server" => {
                if !first.is_empty() {
                    self.config.host = first.to_string();
                    if let Ok(p) = rest.parse::<u16>() {
                        self.config.port = p;
                    }
                    self.config.save();
                }
                self.connect();
            }
            "disconnect" | "quit" => self.disconnect(),
            "clear" => self.clear_window(),
            "w" | "win" | "window" => match first.parse::<usize>() {
                Ok(n) if n >= 1 && n <= self.windows.len() => self.switch_to(n - 1),
                _ => self.set_status(&format!("Usage: /w N (1–{})", self.windows.len())),
            },
            "n" | "next" => match self.next_active_window() {
                Some(i) => self.switch_to(i),
                None => self.set_status("No new messages in other windows."),
            },
            "" => self.set_status("Type /help for the list of commands."),
            n if n.chars().all(|c| c.is_ascii_digit()) => match n.parse::<usize>() {
                Ok(n) if n >= 1 && n <= self.windows.len() => self.switch_to(n - 1),
                _ => self.set_status(&format!("No window {} (1–{}).", n, self.windows.len())),
            },
            _ => self.set_status(&format!("Unknown command /{} — /help lists them.", cmd)),
        }
    }

    fn join(&mut self, chan: &str, key: &str) {
        if !self.online() {
            self.set_status("Not connected — F1 → Connect.");
            return;
        }
        if let Some(w) = self.find_window(chan) {
            if self.windows[w].joined {
                self.switch_to(w);
                return;
            }
        }
        self.pending_switch = Some(chan.to_string());
        if key.is_empty() {
            self.send(&format!("JOIN {}", chan));
        } else {
            self.send(&format!("JOIN {} {}", chan, key));
        }
        self.set_status(&format!("Joining {}…", chan));
    }

    /// Close window `w` (leaving the channel, if it is one).
    fn close_window(&mut self, w: usize) {
        if self.windows[w].kind == Kind::Server {
            self.set_status("The server window can't be closed (F1 → Disconnect to leave).");
            return;
        }
        if self.windows[w].kind == Kind::Channel && self.windows[w].joined {
            let name = self.windows[w].name.clone();
            self.send(&format!("PART {}", name));
        }
        self.windows.remove(w);
        if self.active >= w {
            self.active = self.active.saturating_sub(1);
        }
        let a = self.active;
        self.switch_to(a);
    }

    fn clear_window(&mut self) {
        let w = &mut self.windows[self.active];
        w.msgs.clear();
        w.marker = None;
        self.rewrap();
        self.scroll = 0;
        self.scroll_mode = false;
        self.set_status("Window cleared.");
        self.force_redraw();
    }

    /// List the active channel's users (fresh from the server when online).
    fn show_names(&mut self) {
        let a = self.active;
        if self.windows[a].kind != Kind::Channel {
            self.set_status("The user list is for channel windows.");
            return;
        }
        if self.online() && self.windows[a].joined {
            self.windows[a].names_requested = true;
            let name = self.windows[a].name.clone();
            self.send(&format!("NAMES {}", name));
            self.set_status("Fetching the user list…");
        } else {
            let list = self.windows[a].users.join(" ");
            let n = self.windows[a].users.len();
            self.info(a, &format!("Users ({}): {}", n, list));
        }
    }

    fn register(&mut self, password: &str, email: &str) {
        if !self.online() {
            self.modals.show_notification("Connect first (F1 → Connect), then register.", None).ok();
            return;
        }
        self.send(&format!("PRIVMSG NickServ :REGISTER {} {}", password, email));
        // remember the password so future connections log in automatically
        self.config.password = password.to_string();
        self.config.account = self.nick.clone();
        if self.config.login == Login::None {
            self.config.login = Login::NickServ;
        }
        self.config.save();
        let a = self.active;
        self.info(
            a,
            &format!(
                "Asked NickServ to register {} (email {}). Its reply appears here. If it emails you a \
                 code, enter it with F1 → Verify registration (or /verify CODE). The password is saved \
                 for logging in next time.",
                self.nick, email
            ),
        );
    }

    fn verify(&mut self, code: &str) {
        if !self.online() {
            self.set_status("Not connected — F1 → Connect.");
            return;
        }
        let acct = self.config.account_name();
        self.send(&format!("PRIVMSG NickServ :VERIFY REGISTER {} {}", acct, code));
        let a = self.active;
        self.info(a, &format!("Sent verification code for {} to NickServ.", acct));
    }

    // ---- menus & dialogs ----------------------------------------------------

    /// F1: connection, account and setup.
    fn main_menu(&mut self) {
        let connected = self.conn.is_some() || self.reconnect_at.is_some();
        let conn_item = if connected { "Disconnect" } else { "Connect" };
        let server_item = format!(
            "Server: {}:{}{}",
            self.config.host,
            self.config.port,
            if self.config.use_tls { " TLS" } else { "" }
        );
        let nick_item = format!(
            "Nickname: {}",
            if self.config.nick.is_empty() { "(not set)" } else { self.config.nick.as_str() }
        );
        let login_item =
            format!("Login: {}", if self.config.wants_login() { self.config.login.label() } else { "none" });
        let chans_item = format!(
            "Auto-join: {}",
            if self.config.channels.trim().is_empty() { "(none)" } else { self.config.channels.trim() }
        );
        const REGISTER: &str = "Register nick with NickServ";
        const VERIFY: &str = "Verify registration code";
        const IDENTIFY: &str = "Identify with NickServ now";
        let mut items: Vec<&str> = vec![conn_item, &server_item, &nick_item, &login_item, &chans_item];
        items.push(REGISTER);
        items.push(VERIFY);
        if self.online() && !self.config.password.is_empty() {
            items.push(IDENTIFY);
        }
        items.push("Cancel");
        for it in &items {
            self.modals.add_list_item(&truncate(it, 34)).ok();
        }
        // pick by index: long entries are shown truncated
        let choice = match pick_index(&self.modals, "IRC:") {
            Some(i) if i < items.len() => items[i].to_string(),
            _ => String::new(),
        };
        match choice.as_str() {
            "Connect" => self.connect(),
            "Disconnect" => self.disconnect(),
            c if c == server_item => self.edit_server(),
            c if c == nick_item => self.edit_identity(),
            c if c == login_item => self.edit_login(),
            c if c == chans_item => self.edit_autojoin(),
            REGISTER => self.register_dialog(),
            VERIFY => self.verify_dialog(),
            IDENTIFY => self.identify(),
            _ => {}
        }
        self.force_redraw();
    }

    /// First-run setup: server, then nickname.
    fn setup_wizard(&mut self) {
        self.edit_identity();
        if self.config.nick.trim().is_empty() {
            return;
        }
        if self.config.password.is_empty() {
            if let Ok(choice) = {
                self.modals.add_list_item("Yes — enter my NickServ password").ok();
                self.modals.add_list_item("No (or register later)").ok();
                self.modals.get_radiobutton("Is this nickname registered?")
            } {
                if choice.starts_with("Yes") {
                    self.edit_login();
                }
            }
        }
        if self.config.channels.trim().is_empty() {
            self.edit_autojoin();
        }
    }

    fn edit_server(&mut self) {
        let payloads = {
            let mut builder = self.modals.alert_builder("Server, port, server password (usually blank)");
            let builder = builder.field_placeholder_persist(Some(self.config.host.clone()), None);
            let builder = builder.field_placeholder_persist(Some(self.config.port.to_string()), None);
            let builder = if self.config.server_pass.is_empty() {
                builder.field(Some(String::from("(no server password)")), None)
            } else {
                builder.field_placeholder_persist(Some(self.config.server_pass.clone()), None)
            };
            match builder.build() {
                Ok(p) => p,
                Err(_) => return, // dismissed — keep existing settings
            }
        };
        let content = payloads.content();
        let host = content[0].content.as_str().trim().to_string();
        let port = content[1].content.as_str().trim().parse::<u16>().ok();
        let pass = content[2].content.as_str().trim().to_string();
        if !host.is_empty() {
            self.config.host = host;
        }
        if let Some(p) = port {
            self.config.port = p;
        }
        self.config.server_pass = pass;

        const TLS: &str = "Use TLS (encrypted)";
        self.modals.add_stateful_list_item(self.config.use_tls, TLS).ok();
        if let Ok(checked) = self.modals.get_checkbox("Connection security") {
            let tls = checked.iter().any(|s| s == TLS);
            // switching TLS on/off with the standard port: switch the port too
            if tls != self.config.use_tls {
                if tls && self.config.port == DEFAULT_PLAIN_PORT {
                    self.config.port = DEFAULT_TLS_PORT;
                } else if !tls && self.config.port == DEFAULT_TLS_PORT {
                    self.config.port = DEFAULT_PLAIN_PORT;
                }
            }
            self.config.use_tls = tls;
        }
        self.config.save();
        let msg = format!(
            "Server set to {}:{}{}.",
            self.config.host,
            self.config.port,
            if self.config.use_tls { " (TLS)" } else { " (no TLS)" }
        );
        self.info(0, &msg);
        self.set_status(if self.conn.is_some() {
            "Saved. Reconnect (F1) to use the new server."
        } else {
            "Saved."
        });
    }

    fn edit_identity(&mut self) {
        let payloads = {
            let mut builder = self.modals.alert_builder("Nickname, username, real name");
            let builder = if self.config.nick.is_empty() {
                builder.field(Some(String::from("nickname")), None)
            } else {
                builder.field_placeholder_persist(Some(self.config.nick.clone()), None)
            };
            let builder = if self.config.user.is_empty() {
                builder.field(Some(String::from("(same as nickname)")), None)
            } else {
                builder.field_placeholder_persist(Some(self.config.user.clone()), None)
            };
            let builder = builder.field_placeholder_persist(Some(self.config.realname.clone()), None);
            match builder.build() {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let content = payloads.content();
        let nick: String = content[0].content.as_str().split_whitespace().next().unwrap_or("").to_string();
        let user = content[1].content.as_str().trim().to_string();
        let realname = content[2].content.as_str().trim().to_string();
        if nick.is_empty() {
            self.set_status("A nickname is required.");
            return;
        }
        let changed = nick != self.config.nick;
        self.config.nick = nick.clone();
        self.config.user = user;
        if !realname.is_empty() {
            self.config.realname = realname;
        }
        self.config.save();
        if changed && self.online() {
            self.send(&format!("NICK {}", nick));
        }
        self.info(0, &format!("Nickname set to {}.", nick));
        self.set_status("Saved.");
    }

    fn edit_login(&mut self) {
        const NICKSERV: &str = "NickServ IDENTIFY";
        const SASL: &str = "SASL (logs in before joining)";
        const NONE: &str = "Don't log in";
        self.modals.add_list_item(NICKSERV).ok();
        self.modals.add_list_item(SASL).ok();
        self.modals.add_list_item(NONE).ok();
        let login = match self.modals.get_radiobutton("How to log in to your account:") {
            Ok(c) if c == SASL => Login::Sasl,
            Ok(c) if c == NONE => Login::None,
            Ok(_) => Login::NickServ,
            Err(_) => return,
        };
        self.config.login = login;
        if login != Login::None {
            let payloads = {
                let mut builder = self.modals.alert_builder("Account (blank = nickname), password");
                let builder = if self.config.account.is_empty() {
                    builder.field(Some(String::from("(same as nickname)")), None)
                } else {
                    builder.field_placeholder_persist(Some(self.config.account.clone()), None)
                };
                let builder = if self.config.password.is_empty() {
                    builder.field(Some(String::from("password")), None)
                } else {
                    builder.field_placeholder_persist(Some(self.config.password.clone()), None)
                };
                builder.build().ok()
            };
            if let Some(p) = payloads {
                let content = p.content();
                self.config.account = content[0].content.as_str().trim().to_string();
                self.config.password = content[1].content.as_str().trim().to_string();
            }
        }
        self.config.save();
        let msg = if self.config.wants_login() {
            format!("Login set: {} as {}.", self.config.login.label(), self.config.account_name())
        } else {
            String::from("Login off.")
        };
        self.info(0, &msg);
        self.set_status(&msg);
    }

    fn edit_autojoin(&mut self) {
        let payloads = {
            let mut builder = self.modals.alert_builder("Channels to join on connect (comma separated)");
            let builder = if self.config.channels.trim().is_empty() {
                builder.field(Some(String::from("#precursor, #xous")), None)
            } else {
                builder.field_placeholder_persist(Some(self.config.channels.clone()), None)
            };
            match builder.build() {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let content = payloads.content();
        self.config.channels = content[0].content.as_str().trim().to_string();
        self.config.save();
        let list = self.config.autojoin();
        let msg = if list.is_empty() {
            String::from("No channels to auto-join.")
        } else {
            format!("Auto-join: {}", list.join(" "))
        };
        self.info(0, &msg);
        self.set_status(&msg);
        if self.online() && !list.is_empty() {
            // join any that aren't open yet
            let missing: Vec<String> = list
                .into_iter()
                .filter(|c| self.find_window(c).map(|w| !self.windows[w].joined).unwrap_or(true))
                .collect();
            if !missing.is_empty() {
                self.send(&format!("JOIN {}", missing.join(",")));
            }
        }
    }

    fn register_dialog(&mut self) {
        if !self.online() {
            self.modals
                .show_notification("Connect first (F1 → Connect), then register your nickname.", None)
                .ok();
            return;
        }
        let title = format!("Register {}: password, email", self.nick);
        let payloads = {
            let mut builder = self.modals.alert_builder(&title);
            let builder = if self.config.password.is_empty() {
                builder.field(Some(String::from("password")), None)
            } else {
                builder.field_placeholder_persist(Some(self.config.password.clone()), None)
            };
            let builder = builder.field(Some(String::from("email address")), None);
            match builder.build() {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let content = payloads.content();
        let pass = content[0].content.as_str().trim().to_string();
        let email = content[1].content.as_str().trim().to_string();
        if pass.is_empty() || email.is_empty() || pass.contains(' ') {
            self.modals
                .show_notification("A password (no spaces) and an email address are both needed.", None)
                .ok();
            return;
        }
        self.register(&pass, &email);
    }

    fn verify_dialog(&mut self) {
        if !self.online() {
            self.modals.show_notification("Connect first (F1 → Connect).", None).ok();
            return;
        }
        let payloads = {
            let mut builder = self.modals.alert_builder("Verification code from the email");
            let builder = builder.field(Some(String::from("code")), None);
            match builder.build() {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let code = payloads.content()[0].content.as_str().trim().to_string();
        if !code.is_empty() {
            self.verify(&code);
        }
    }

    /// F2: switch windows (with their unread counts), join, or close.
    fn window_menu(&mut self) {
        const JOIN: &str = "Join a channel…";
        const QUERY: &str = "Private chat with…";
        const CLOSE: &str = "Close this window";
        let mut items: Vec<String> = Vec::new();
        let next = self.next_active_window();
        if let Some(n) = next {
            items.push(format!("Next new: {}", self.window_label(n)));
        }
        // the picker reports its choice as a 32-bit mask, so keep the list short
        let shown = self.windows.len().min(24);
        for i in 0..shown {
            let w = &self.windows[i];
            let mut s =
                format!("{}{} {}", if i == self.active { ">" } else { " " }, i + 1, self.window_label(i));
            if w.unread > 0 {
                write!(s, " — {} new{}", w.unread, if w.highlight { "!" } else { "" }).ok();
            } else if w.kind == Kind::Channel && !w.joined {
                s.push_str(" (not joined)");
            }
            items.push(s);
        }
        items.push(String::from(JOIN));
        items.push(String::from(QUERY));
        if self.active != 0 {
            items.push(String::from(CLOSE));
        }
        items.push(String::from("Cancel"));
        for it in &items {
            self.modals.add_list_item(&truncate(it, 34)).ok();
        }
        let idx = match pick_index(&self.modals, "Windows:") {
            Some(i) if i < items.len() => i,
            _ => {
                self.force_redraw();
                return;
            }
        };
        let offset = if next.is_some() { 1 } else { 0 };
        if let (0, Some(n)) = (idx, next) {
            self.switch_to(n);
        } else if idx >= offset && idx < offset + shown {
            self.switch_to(idx - offset);
        } else {
            match items[idx].as_str() {
                JOIN => self.join_dialog(),
                QUERY => self.query_dialog(),
                CLOSE => {
                    let a = self.active;
                    self.close_window(a);
                }
                _ => {}
            }
        }
        self.force_redraw();
    }

    fn window_label(&self, i: usize) -> String {
        let w = &self.windows[i];
        match w.kind {
            Kind::Server => format!("[{}]", w.name),
            _ => w.name.clone(),
        }
    }

    fn join_dialog(&mut self) {
        if !self.online() {
            self.modals.show_notification("Not connected — F1 → Connect first.", None).ok();
            return;
        }
        let payloads = {
            let mut builder = self.modals.alert_builder("Join channel");
            let builder = builder.field(Some(String::from("#channel")), None);
            match builder.build() {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let text = payloads.content()[0].content.as_str().trim().to_string();
        let mut parts = text.split_whitespace();
        if let Some(c) = parts.next() {
            let chan = if irc::is_channel(c) { c.to_string() } else { format!("#{}", c) };
            let key = parts.next().unwrap_or("").to_string();
            self.join(&chan, &key);
        }
    }

    fn query_dialog(&mut self) {
        let payloads = {
            let mut builder = self.modals.alert_builder("Private chat with (nickname)");
            let builder = builder.field(Some(String::from("nick")), None);
            match builder.build() {
                Ok(p) => p,
                Err(_) => return,
            }
        };
        let nick = payloads.content()[0].content.as_str().trim().to_string();
        if !nick.is_empty() && !irc::is_channel(&nick) {
            let w = self.ensure_window(&nick, Kind::Query);
            self.switch_to(w);
        }
    }

    /// F4: display options.
    fn display_menu(&mut self) {
        let font_item = if self.config.large_font {
            "Font size: switch to Regular"
        } else {
            "Font size: switch to Large"
        };
        let ts_item = if self.config.timestamps { "Timestamps: hide" } else { "Timestamps: show" };
        let joins_item =
            if self.config.show_joins { "Join/part messages: hide" } else { "Join/part messages: show" };
        const USERS: &str = "Users in this channel";
        const CLEAR: &str = "Clear this window";
        let mut items = vec![font_item, ts_item, joins_item];
        if self.windows[self.active].kind == Kind::Channel {
            items.push(USERS);
        }
        items.push(CLEAR);
        items.push("Cancel");
        for it in &items {
            self.modals.add_list_item(it).ok();
        }
        match self.modals.get_radiobutton("Display:") {
            Ok(c) if c == font_item => {
                self.config.large_font = !self.config.large_font;
                self.config.save();
                self.recompute_layout();
                self.set_status(if self.config.large_font { "Large font." } else { "Regular font." });
            }
            Ok(c) if c == ts_item => {
                self.config.timestamps = !self.config.timestamps;
                self.config.save();
                self.recompute_layout();
                if self.config.timestamps && !self.time_init {
                    self.set_status("Timestamps on (the clock isn't set yet, so none are shown).");
                } else {
                    self.set_status(if self.config.timestamps {
                        "Timestamps on."
                    } else {
                        "Timestamps off."
                    });
                }
            }
            Ok(c) if c == joins_item => {
                self.config.show_joins = !self.config.show_joins;
                self.config.save();
                self.recompute_layout();
                self.set_status(if self.config.show_joins {
                    "Showing joins/parts."
                } else {
                    "Hiding joins/parts."
                });
            }
            Ok(c) if c == USERS => self.show_names(),
            Ok(c) if c == CLEAR => self.clear_window(),
            _ => {}
        }
        self.force_redraw();
    }

    // ---- drawing ----------------------------------------------------------

    pub(crate) fn on_focus(&mut self, foreground: bool) {
        self.allow_redraw = foreground;
        if foreground {
            if self.windows[self.active].unread > 0 {
                // messages arrived while we were away: show them from the start
                self.show_active();
            }
            self.force_redraw();
        } else if self.windows[self.active].marker.take().is_some() {
            // everything here has been seen; a fresh rule marks what arrives next
            self.rewrap();
        }
    }

    /// GAM-requested repaint: skip it if backgrounded or nothing visible changed.
    pub(crate) fn redraw(&mut self) {
        if self.allow_redraw && self.paint_sig() != self.last_paint_sig {
            self.force_redraw();
        }
    }

    /// Unread counts of the other windows, e.g. `2:#rust 5  4:bob 2!`, with
    /// highlighted windows first.
    fn activity(&self) -> String {
        let mut idx: Vec<usize> =
            (0..self.windows.len()).filter(|&i| i != self.active && self.windows[i].unread > 0).collect();
        idx.sort_by_key(|&i| (!self.windows[i].highlight, i));
        let mut s = String::new();
        for i in idx {
            let w = &self.windows[i];
            if !s.is_empty() {
                s.push_str("  ");
            }
            let name = if w.kind == Kind::Server { "server" } else { w.name.as_str() };
            write!(s, "{}:{} {}{}", i + 1, name, w.unread, if w.highlight { "!" } else { "" }).ok();
        }
        s
    }

    fn title(&self) -> String {
        let w = &self.windows[self.active];
        let mode = if self.scroll_mode { "SCROLL" } else { "EDIT" };
        let who = match self.state {
            State::Online => self.nick.clone(),
            State::Offline => String::from("offline"),
            _ => String::from("connecting"),
        };
        match w.kind {
            Kind::Server => format!("{} · {} · {}", w.name, who, mode),
            Kind::Channel if w.joined => format!("{} ({}) · {} · {}", w.name, w.users.len(), who, mode),
            Kind::Channel => format!("{} (parted) · {} · {}", w.name, who, mode),
            Kind::Query => format!("@{} · {} · {}", w.name, who, mode),
        }
    }

    /// A cheap signature of everything drawn on screen, to skip redundant redraws.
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
        mix(&self.view_gen.to_le_bytes());
        mix(&[self.scroll_mode as u8, self.config.large_font as u8]);
        mix(self.status.as_bytes());
        mix(self.activity().as_bytes());
        mix(self.title().as_bytes());
        h
    }

    /// Unconditional repaint of our content canvas.
    pub(crate) fn force_redraw(&mut self) {
        if !self.allow_redraw {
            return;
        }
        self.last_paint_sig = self.paint_sig();

        // clear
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

        // title bar: window · nick · mode, and a scroll position indicator on the right
        let mut pos = String::new();
        if self.overflowing() {
            let last = (self.scroll + self.visible_rows).min(self.lines.len());
            write!(pos, "{}-{}/{}", self.scroll + 1, last, self.lines.len()).ok();
        }
        let title_room =
            self.chrome_chars().saturating_sub(if pos.is_empty() { 0 } else { pos.chars().count() + 1 });
        self.text(4, 2, &truncate(&self.title(), title_room));
        if !pos.is_empty() {
            let x = self.screensize.x - (pos.chars().count() as isize * 8) - 4;
            self.text(x.max(0), 2, &pos);
        }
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

        // transcript window (drawn in the selected font; chrome stays Regular)
        let row_h = font_row_h(self.config.large_font);
        let style = font_style(self.config.large_font);
        for i in 0..self.visible_rows {
            let idx = self.scroll + i;
            if idx >= self.lines.len() {
                break;
            }
            let y = TRANSCRIPT_TOP + (i as isize) * row_h;
            let line = &self.lines[idx];
            if line.rule {
                let mid = y + row_h / 2;
                self.gam
                    .draw_line(
                        self.gid,
                        Line::new_with_style(
                            Point::new(TEXT_X, mid),
                            Point::new(self.screensize.x - 6, mid),
                            DrawStyle::new(PixelColor::Dark, PixelColor::Dark, 1),
                        ),
                    )
                    .ok();
                // label over the rule, on a cleared background
                let label_x = self.screensize.x / 2 - 30;
                self.label(label_x, y, &line.text, style);
                continue;
            }
            if line.mark {
                self.gam
                    .draw_rectangle(
                        self.gid,
                        Rectangle::new_coords_with_style(
                            0,
                            y + 1,
                            3,
                            y + row_h - 1,
                            DrawStyle::new(PixelColor::Dark, PixelColor::Dark, 1),
                        ),
                    )
                    .ok();
            }
            // already wrapped to `max_px`, so no truncation needed
            self.text_styled(TEXT_X, y, &line.text, style);
        }

        // footer: status line + activity (or key hints when nothing is waiting).
        // The input line itself is drawn by GAM below this.
        let fy = self.screensize.y - FOOTER_H;
        self.gam
            .draw_line(
                self.gid,
                Line::new_with_style(
                    Point::new(0, fy - 1),
                    Point::new(self.screensize.x, fy - 1),
                    DrawStyle::new(PixelColor::Dark, PixelColor::Dark, 1),
                ),
            )
            .ok();
        self.text(4, fy, &truncate(&self.status, self.chrome_chars()));
        let act = self.activity();
        let second = if !act.is_empty() {
            format!("New: {}", act)
        } else if self.scroll_mode {
            String::from("↑↓ line  ←→ page  F2win F3edit")
        } else {
            String::from("F1menu F2win F3scroll F4disp /help")
        };
        self.text(4, fy + LINE_H, &truncate(&second, self.chrome_chars()));

        self.gam.redraw().unwrap();
    }

    /// Draw chrome (title/status/footer) in the Regular glyph style.
    fn text(&self, x: isize, y: isize, s: &str) { self.text_styled(x, y, s, GlyphStyle::Regular); }

    fn text_styled(&self, x: isize, y: isize, s: &str, style: GlyphStyle) {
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

    /// Text on a cleared background (the "new" label over its rule).
    fn label(&self, x: isize, y: isize, s: &str, style: GlyphStyle) {
        let mut tv = TextView::new(
            self.gid,
            TextBounds::GrowableFromTl(Point::new(x, y), (self.screensize.x - x).max(1) as u16),
        );
        tv.draw_border = false;
        tv.clear_area = true;
        tv.margin = Point::new(0, 0);
        tv.style = style;
        write!(tv.text, "{}", s).ok();
        self.gam.post_textview(&mut { tv }).ok();
    }
}

/// Show the radio list built with `add_list_item` and return the chosen index.
fn pick_index(modals: &modals::Modals, prompt: &str) -> Option<usize> {
    modals.get_radiobutton(prompt).ok()?;
    modals.get_radio_index().ok()
}

/// Track `+o`/`+v` (and friends) in a channel's NAMES list, so the user list
/// stays roughly right without re-requesting it.
fn apply_member_modes(win: &mut Window, params: &[String]) {
    let modes = match params.first() {
        Some(m) => m,
        None => return,
    };
    let mut args = params.iter().skip(1);
    let mut adding = true;
    for c in modes.chars() {
        match c {
            '+' => adding = true,
            '-' => adding = false,
            'o' | 'v' | 'h' | 'q' | 'a' => {
                let nick = match args.next() {
                    Some(n) => n,
                    None => return,
                };
                let sym = match c {
                    'q' => '~',
                    'a' => '&',
                    'o' => '@',
                    'h' => '%',
                    _ => '+',
                };
                for u in win.users.iter_mut() {
                    if irc::eq_nick(irc::bare_nick(u), nick) {
                        let bare = irc::bare_nick(u).to_string();
                        // one prefix shown: the highest rank held
                        *u = if adding {
                            let cur = u.chars().next().filter(|ch| "~&@%+".contains(*ch));
                            let keep = match cur {
                                Some(ch) if irc::rank(&ch.to_string()) < irc::rank(&sym.to_string()) => ch,
                                _ => sym,
                            };
                            format!("{}{}", keep, bare)
                        } else if u.starts_with(sym) {
                            bare
                        } else {
                            u.clone()
                        };
                    }
                }
            }
            // modes that take an argument we don't track
            'b' | 'e' | 'I' | 'k' => {
                args.next();
            }
            'l' if adding => {
                args.next();
            }
            _ => {}
        }
    }
}

/// Hide the password in an echoed NickServ command (`IDENTIFY`, `REGISTER`…).
fn redact_ns(cmd: &str) -> String {
    let mut words = cmd.split_whitespace();
    let verb = words.next().unwrap_or("").to_string();
    match verb.to_ascii_uppercase().as_str() {
        "IDENTIFY" | "ID" | "REGISTER" | "SET" | "GHOST" | "RECOVER" | "REGAIN" => format!("{} …", verb),
        _ => cmd.to_string(),
    }
}

/// Transcript lines start at [`TEXT_X`]. Leave a gap on the right so the TextView
/// never needs to wrap a line itself; Large glyphs are drawn doubled and can
/// spill a few pixels past their measured width, so they get a wider gap.
fn transcript_width(screensize: Point, large: bool) -> isize {
    let right_gap = if large { 22 } else { 8 };
    (screensize.x - TEXT_X - right_gap).max(40)
}

/// Horizontal advance of one glyph in pixels, as the GAM typesetter lays it
/// out: glyph width plus kerning, with spaces unkerned. Large is the Small font
/// drawn at double size. Characters outside the Latin fonts (emoji, CJK) are
/// given a full-square width.
fn glyph_advance(ch: char, large: bool) -> isize {
    let glyph = if large { blitstr2::large_glyph(ch) } else { blitstr2::regular_glyph(ch) };
    match glyph {
        Ok(g) if ch == ' ' => g.wide as isize,
        Ok(g) => (g.wide + g.kern) as isize,
        Err(_) => {
            if large {
                32
            } else {
                16
            }
        }
    }
}

fn text_px(s: &str, large: bool) -> isize { s.chars().map(|c| glyph_advance(c, large)).sum() }

/// Word-wrap `text` to `width` pixels in the Regular or Large font, indenting
/// continuation lines with `indent`. Preserves paragraph breaks (`\n`) and
/// hard-splits any single word wider than a line.
fn wrap(text: &str, width: isize, large: bool, indent: &str) -> Vec<String> {
    let space = glyph_advance(' ', large);
    let indent_px = text_px(indent, large);
    let mut out: Vec<String> = Vec::new();
    // the first output line gets the full width; the rest lose the indent
    let limit = |out: &Vec<String>| if out.is_empty() { width } else { (width - indent_px).max(space * 4) };
    for para in text.split('\n') {
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_px = 0isize;
        for word in words {
            let wpx = text_px(word, large);
            if wpx > limit(&out) {
                // flush the current line, then emit the long word in line-sized chunks
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                let mut chunk = String::new();
                let mut cpx = 0;
                for ch in word.chars() {
                    let adv = glyph_advance(ch, large);
                    if cpx + adv > limit(&out) && !chunk.is_empty() {
                        out.push(std::mem::take(&mut chunk));
                        cpx = 0;
                    }
                    chunk.push(ch);
                    cpx += adv;
                }
                cur = chunk;
                cur_px = cpx;
            } else if cur.is_empty() {
                cur.push_str(word);
                cur_px = wpx;
            } else if cur_px + space + wpx <= limit(&out) {
                cur.push(' ');
                cur.push_str(word);
                cur_px += space + wpx;
            } else {
                out.push(std::mem::take(&mut cur));
                cur.push_str(word);
                cur_px = wpx;
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    for line in out.iter_mut().skip(1) {
        if !line.is_empty() {
            line.insert_str(0, indent);
        }
    }
    out
}

/// Truncate to at most `max` chars, appending '…' if anything was cut.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let keep = max.saturating_sub(1);
        let mut out: String = s.chars().take(keep).collect();
        out.push('…');
        out
    }
}
