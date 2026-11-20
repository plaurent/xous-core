//! IRC protocol helpers: parsing server lines (RFC 1459 / 2812 framing, with
//! IRCv3 message tags skipped), nickname comparison, stripping mIRC formatting
//! codes, and the small bits of encoding the client needs.

/// One parsed protocol line: `[@tags] [:prefix] COMMAND param… [:trailing]`.
pub struct Message {
    /// `nick!user@host` or a server name, without the leading `:`.
    pub prefix: Option<String>,
    /// The command, upper-cased (`PRIVMSG`, `JOIN`, or a numeric like `001`).
    pub command: String,
    /// All parameters, with the trailing one (if any) last.
    pub params: Vec<String>,
}

impl Message {
    pub fn parse(line: &str) -> Option<Message> {
        let mut rest = line.trim_end_matches(['\r', '\n']);
        // IRCv3 tags: we don't request any, but skip them if a server sends some.
        if rest.starts_with('@') {
            rest = rest.split_once(' ').map(|(_, r)| r).unwrap_or("");
        }
        rest = rest.trim_start_matches(' ');
        let prefix = if let Some(p) = rest.strip_prefix(':') {
            let (pfx, r) = p.split_once(' ')?;
            rest = r;
            Some(pfx.to_string())
        } else {
            None
        };
        rest = rest.trim_start_matches(' ');
        let (command, mut rest) = match rest.split_once(' ') {
            Some((c, r)) => (c, r),
            None => (rest, ""),
        };
        if command.is_empty() {
            return None;
        }
        let mut params = Vec::new();
        loop {
            rest = rest.trim_start_matches(' ');
            if rest.is_empty() {
                break;
            }
            if let Some(trailing) = rest.strip_prefix(':') {
                params.push(trailing.to_string());
                break;
            }
            match rest.split_once(' ') {
                Some((p, r)) => {
                    params.push(p.to_string());
                    rest = r;
                }
                None => {
                    params.push(rest.to_string());
                    break;
                }
            }
        }
        Some(Message { prefix, command: command.to_ascii_uppercase(), params })
    }

    /// The nick part of the prefix (`nick!user@host` → `nick`), or the server name.
    pub fn nick(&self) -> &str {
        match &self.prefix {
            Some(p) => p.split('!').next().unwrap_or(p),
            None => "",
        }
    }

    /// True when the prefix is a user (`nick!user@host`) rather than a server.
    pub fn from_user(&self) -> bool { self.prefix.as_deref().map(|p| p.contains('!')).unwrap_or(false) }

    /// Parameter `i`, or "" if absent.
    pub fn param(&self, i: usize) -> &str { self.params.get(i).map(|s| s.as_str()).unwrap_or("") }

    /// The last parameter (usually the human-readable text), or "".
    pub fn trailing(&self) -> &str { self.params.last().map(|s| s.as_str()).unwrap_or("") }

    /// Parameters from `from` on, joined with spaces (for showing a numeric reply).
    pub fn params_from(&self, from: usize) -> String {
        self.params.iter().skip(from).map(|s| s.as_str()).collect::<Vec<_>>().join(" ")
    }
}

/// Channel names start with one of these (RFC 2811).
pub fn is_channel(name: &str) -> bool { name.starts_with(['#', '&', '+', '!']) }

/// RFC 1459 case-folding: ASCII lowercase, plus `[]\~` ≡ `{}|^`.
pub fn fold(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '[' => '{',
            ']' => '}',
            '\\' => '|',
            '~' => '^',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

pub fn eq_nick(a: &str, b: &str) -> bool { fold(a) == fold(b) }

/// Does `text` mention `nick` as a whole word (case-insensitively)?
pub fn mentions(text: &str, nick: &str) -> bool {
    if nick.is_empty() {
        return false;
    }
    let hay = fold(text);
    let needle = fold(nick);
    let is_word = |c: char| c.is_alphanumeric() || "_-[]{}\\|^`".contains(c);
    let mut start = 0;
    while let Some(pos) = hay[start..].find(&needle) {
        let at = start + pos;
        let end = at + needle.len();
        let before_ok = hay[..at].chars().next_back().map(|c| !is_word(c)).unwrap_or(true);
        let after_ok = hay[end..].chars().next().map(|c| !is_word(c)).unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        start = at + needle.len().max(1);
        // `fold` keeps byte lengths, so `start` stays on a char boundary
        if start >= hay.len() {
            break;
        }
    }
    false
}

/// Remove mIRC formatting: bold, italics, underline, reverse, strike, monospace,
/// reset, and colour codes (`^C` followed by up to `fg[,bg]` digits).
pub fn strip_formatting(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x02' | '\x1d' | '\x1f' | '\x16' | '\x1e' | '\x11' | '\x0f' => {}
            '\x03' => {
                // up to two digits of foreground, optionally ",bg" with up to two digits
                for _ in 0..2 {
                    if chars.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                        chars.next();
                    }
                }
                if chars.peek() == Some(&',') {
                    let mut look = chars.clone();
                    look.next();
                    if look.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                        chars.next(); // the comma
                        for _ in 0..2 {
                            if chars.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                                chars.next();
                            }
                        }
                    }
                }
            }
            '\x04' => {
                // hex colour: six hex digits, optionally ",RRGGBB"
                for _ in 0..6 {
                    if chars.peek().map(|c| c.is_ascii_hexdigit()).unwrap_or(false) {
                        chars.next();
                    }
                }
            }
            c if (c as u32) < 0x20 && c != '\t' => {}
            '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// If `text` is a CTCP request (`\x01VERB args\x01`), return `(VERB, args)`.
pub fn ctcp(text: &str) -> Option<(String, String)> {
    let inner = text.strip_prefix('\x01')?;
    let inner = inner.strip_suffix('\x01').unwrap_or(inner);
    let (verb, args) = match inner.split_once(' ') {
        Some((v, a)) => (v, a),
        None => (inner, ""),
    };
    Some((verb.to_ascii_uppercase(), args.to_string()))
}

/// Split `text` into pieces of at most `max` bytes, on char boundaries and
/// preferably at a space, so long messages fit the 512-byte line limit.
pub fn split_message(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        // back up to a space in the last quarter of the piece, if there is one
        if let Some(sp) = rest[..cut].rfind(' ') {
            if sp > cut * 3 / 4 {
                cut = sp;
            }
        }
        out.push(rest[..cut].to_string());
        rest = rest[cut..].trim_start_matches(' ');
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

/// Standard base64 (with padding), for SASL PLAIN.
pub fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Strip a channel-membership prefix (`@`, `+`, `%`, `~`, `&`) from a NAMES entry.
pub fn bare_nick(name: &str) -> &str { name.trim_start_matches(['@', '+', '%', '~', '&']) }

/// Rank a NAMES entry for sorting: operators first, then voiced, then everyone.
pub fn rank(name: &str) -> u8 {
    match name.chars().next() {
        Some('~') => 0,
        Some('&') => 1,
        Some('@') => 2,
        Some('%') => 3,
        Some('+') => 4,
        _ => 5,
    }
}
