//! Persistent IRC settings, backed by the PDDB.
//!
//! Layout (all in the default basis):
//!   * dict `irc.config` — one key per setting (see the `*_KEY` constants).
//!
//! Everything is stored as a short UTF-8 string. Missing/unparseable values fall
//! back to the defaults below, so a fresh install still starts in a sane state
//! (the user is asked for a nickname on first connect — see [`Config::is_ready`]).

use std::io::{Read, Write};

use pddb::Pddb;

const CONFIG_DICT: &str = "irc.config";
const HOST_KEY: &str = "host";
const PORT_KEY: &str = "port";
const TLS_KEY: &str = "tls";
const SERVER_PASS_KEY: &str = "server_pass";
const NICK_KEY: &str = "nick";
const USER_KEY: &str = "user";
const REALNAME_KEY: &str = "realname";
const ACCOUNT_KEY: &str = "account";
const PASSWORD_KEY: &str = "password";
const LOGIN_KEY: &str = "login";
const CHANNELS_KEY: &str = "channels";
const LARGE_FONT_KEY: &str = "large_font";
const TIMESTAMPS_KEY: &str = "timestamps";
const SHOW_JOINS_KEY: &str = "show_joins";

pub const DEFAULT_HOST: &str = "irc.libera.chat";
/// The standard IRC-over-TLS port. Plain-text IRC is 6667.
pub const DEFAULT_TLS_PORT: u16 = 6697;
pub const DEFAULT_PLAIN_PORT: u16 = 6667;
pub const DEFAULT_REALNAME: &str = "Precursor IRC";

/// How to log in to the network's nickname services.
#[derive(Clone, Copy, PartialEq)]
pub enum Login {
    /// Don't log in.
    None,
    /// After connecting, `PRIVMSG NickServ :IDENTIFY <account> <password>`.
    NickServ,
    /// SASL PLAIN during registration (IRCv3) — logs in before any channel is
    /// joined, which some channels require.
    Sasl,
}

impl Login {
    pub fn label(self) -> &'static str {
        match self {
            Login::None => "none",
            Login::NickServ => "NickServ",
            Login::Sasl => "SASL",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Login::None => "none",
            Login::NickServ => "nickserv",
            Login::Sasl => "sasl",
        }
    }

    fn from_key(s: &str) -> Self {
        match s {
            "none" => Login::None,
            "sasl" => Login::Sasl,
            _ => Login::NickServ,
        }
    }
}

/// The current settings, held in memory and mirrored to the PDDB.
#[derive(Clone)]
pub struct Config {
    /// Hostname of the IRC server, e.g. `irc.libera.chat`.
    pub host: String,
    pub port: u16,
    /// Connect over TLS (the default, port 6697).
    pub use_tls: bool,
    /// Optional server password (`PASS`), e.g. for a bouncer. Usually empty.
    pub server_pass: String,
    /// Preferred nickname. Empty until set.
    pub nick: String,
    /// The ident/username sent in `USER`. Defaults to the nick.
    pub user: String,
    pub realname: String,
    /// Services account name. Defaults to the nick.
    pub account: String,
    /// Services (NickServ) password. Empty means don't log in.
    pub password: String,
    pub login: Login,
    /// Channels to join after connecting, e.g. `#precursor, #xous`.
    pub channels: String,
    pub large_font: bool,
    pub timestamps: bool,
    pub show_joins: bool,
}

impl Config {
    /// Load settings from the PDDB, falling back to defaults for anything unset.
    /// Blocks until the PDDB is mounted (i.e. the user has unlocked it).
    pub fn load() -> Self {
        let pddb = Pddb::new();
        pddb.is_mounted_blocking();
        let use_tls = read_key(&pddb, TLS_KEY).map(|s| s != "false").unwrap_or(true);
        let default_port = if use_tls { DEFAULT_TLS_PORT } else { DEFAULT_PLAIN_PORT };
        Config {
            host: read_key(&pddb, HOST_KEY).unwrap_or_else(|| DEFAULT_HOST.to_string()),
            port: read_key(&pddb, PORT_KEY).and_then(|s| s.parse().ok()).unwrap_or(default_port),
            use_tls,
            server_pass: read_key(&pddb, SERVER_PASS_KEY).unwrap_or_default(),
            nick: read_key(&pddb, NICK_KEY).unwrap_or_default(),
            user: read_key(&pddb, USER_KEY).unwrap_or_default(),
            realname: read_key(&pddb, REALNAME_KEY).unwrap_or_else(|| DEFAULT_REALNAME.to_string()),
            account: read_key(&pddb, ACCOUNT_KEY).unwrap_or_default(),
            password: read_key(&pddb, PASSWORD_KEY).unwrap_or_default(),
            login: read_key(&pddb, LOGIN_KEY).map(|s| Login::from_key(&s)).unwrap_or(Login::NickServ),
            channels: read_key(&pddb, CHANNELS_KEY).unwrap_or_default(),
            large_font: read_key(&pddb, LARGE_FONT_KEY).map(|s| s == "true").unwrap_or(false),
            timestamps: read_key(&pddb, TIMESTAMPS_KEY).map(|s| s == "true").unwrap_or(false),
            show_joins: read_key(&pddb, SHOW_JOINS_KEY).map(|s| s != "false").unwrap_or(true),
        }
    }

    /// Persist the current settings to the PDDB.
    pub fn save(&self) {
        let pddb = Pddb::new();
        let b = |v: bool| if v { "true" } else { "false" };
        write_key(&pddb, HOST_KEY, &self.host);
        write_key(&pddb, PORT_KEY, &self.port.to_string());
        write_key(&pddb, TLS_KEY, b(self.use_tls));
        write_key(&pddb, SERVER_PASS_KEY, &self.server_pass);
        write_key(&pddb, NICK_KEY, &self.nick);
        write_key(&pddb, USER_KEY, &self.user);
        write_key(&pddb, REALNAME_KEY, &self.realname);
        write_key(&pddb, ACCOUNT_KEY, &self.account);
        write_key(&pddb, PASSWORD_KEY, &self.password);
        write_key(&pddb, LOGIN_KEY, self.login.key());
        write_key(&pddb, CHANNELS_KEY, &self.channels);
        write_key(&pddb, LARGE_FONT_KEY, b(self.large_font));
        write_key(&pddb, TIMESTAMPS_KEY, b(self.timestamps));
        write_key(&pddb, SHOW_JOINS_KEY, b(self.show_joins));
        pddb.sync().ok();
    }

    /// True once a server and nickname are configured; connecting is blocked
    /// until then.
    pub fn is_ready(&self) -> bool { !self.host.trim().is_empty() && !self.nick.trim().is_empty() }

    /// The username for `USER`: the configured one, or the nick.
    pub fn username(&self) -> String {
        let u = self.user.trim();
        let u = if u.is_empty() { self.nick.trim() } else { u };
        // ident may not contain spaces; keep it short and plain
        u.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(10).collect()
    }

    /// The services account: the configured one, or the nick.
    pub fn account_name(&self) -> String {
        let a = self.account.trim();
        if a.is_empty() { self.nick.trim().to_string() } else { a.to_string() }
    }

    /// True when a login should be attempted on connect.
    pub fn wants_login(&self) -> bool { self.login != Login::None && !self.password.is_empty() }

    /// The auto-join list, split on commas/spaces.
    pub fn autojoin(&self) -> Vec<String> {
        self.channels
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| if crate::irc::is_channel(s) { s.to_string() } else { format!("#{}", s) })
            .collect()
    }
}

fn read_key(pddb: &Pddb, key: &str) -> Option<String> {
    let mut k = pddb.get(CONFIG_DICT, key, None, false, false, None, None::<fn()>).ok()?;
    let mut buf = Vec::new();
    k.read_to_end(&mut buf).ok()?;
    let s = String::from_utf8_lossy(&buf).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn write_key(pddb: &Pddb, key: &str, val: &str) {
    // delete-then-create so a shorter new value can't leave stale trailing bytes.
    pddb.delete_key(CONFIG_DICT, key, None).ok();
    if val.is_empty() {
        return; // an absent key reads back as the default/empty
    }
    if let Ok(mut k) = pddb.get(CONFIG_DICT, key, None, true, true, None, None::<fn()>) {
        k.write_all(val.as_bytes()).ok();
    }
}
