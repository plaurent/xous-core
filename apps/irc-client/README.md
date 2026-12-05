# irc-client

An IRC chat client for the Xous / Precursor device. Join several channels, chat
privately, log in to (or register) your nickname with NickServ, and see at a
glance how many new messages are waiting in each window. The screen layout and
input model are those of `apps/ollama-client`: a scrollable transcript above
GAM's standard text-entry line, an edit/scroll mode toggle on F3, and a
Regular/Large font option.

## Getting started

1. Make sure the Precursor is on Wi-Fi (and, for TLS, that the clock is set —
   an unset clock makes valid certificates look "not valid yet").
2. Launch **IRC Chat** from the app menu.
3. On first launch, press **F1** and pick **Nickname** — or just type a line,
   which starts a short setup: nickname, whether it's registered (and the
   NickServ password if so), and channels to join automatically.
4. The default server is `irc.libera.chat:6697` over TLS; change it under
   **F1 → Server**. The first TLS connection to a server shows the certificate
   chain and asks you to trust it (saved in the PDDB, as in the mail and ollama
   apps).
5. Once set up, the app connects automatically each time it starts.

## Screen

```
#precursor (42) · mynick · EDIT          12-28/80   ← window · users · nick · mode · position
<alice> anyone tried the new kernel?
<bob> mynick: yes, works fine          ▌ ← mention bar: you were named
→ carol joined
─────────────── 3 new ───────────────    ← where you left off
<alice> nice
...
─────────────────────────────────────
Online as mynick.                         ← status
New: 3:#xous 5  4:dave 2!                 ← unread counts in other windows
[ input line, drawn by GAM ]
```

The bottom footer line shows **activity**: for every other window with unread
messages, `number:name count`, with `!` when you were mentioned or it's a
private message (those are listed first). When nothing is waiting it shows the
key hints instead. Switching to a window draws a **"N new"** rule at the first
message you haven't seen and, if the new messages run past the screen, opens it
there in scroll mode so you read them from the start. Messages that arrive in
the current window while the app is in the background are counted the same way.

## Keys

| Key        | Action                                                          |
|------------|-----------------------------------------------------------------|
| type / ⌫   | edit the input line (always)                                    |
| Enter (⏎)  | send the line (returns to edit mode, at the bottom)             |
| F1         | menu: connect/disconnect, server, nickname, login, auto-join, register/verify/identify |
| F2         | windows: switch (with unread counts), "Next new", join a channel, private chat, close |
| F3         | toggle **edit** ⇄ **scroll** mode                               |
| ↑ / ↓      | *(scroll mode)* scroll one line                                 |
| ← / →      | *(scroll mode)* scroll one page                                 |
| ↑ ↓ ← →    | *(edit mode)* move the cursor in the input line                 |
| F4         | display: font size, timestamps, join/part messages, user list, clear window |

Display choices (font, timestamps, join/part visibility) are saved.

## Commands

Type them in the input line (`/help` lists them in the app):

| Command                     | Does                                                |
|-----------------------------|-----------------------------------------------------|
| `/join #chan [key]`         | join a channel and switch to it                     |
| `/part [#chan] [msg]`       | leave a channel (the window stays, marked parted)   |
| `/close`                    | close the window (leaving the channel)              |
| `/msg nick text`            | private message (opens a window for the chat)       |
| `/query nick [text]`        | open a private-chat window                          |
| `/me action`                | action (`* nick waves`)                             |
| `/notice nick text`         | send a notice                                       |
| `/nick newnick`             | change nickname                                     |
| `/topic [text]`             | show or set the channel topic                       |
| `/names`                    | list the channel's users                            |
| `/whois nick`, `/away [msg]`| the usual                                           |
| `/ns …`, `/cs …`            | talk to NickServ / ChanServ                          |
| `/identify [password]`      | identify to NickServ (saving the password if given) |
| `/register password email`  | register the current nickname                       |
| `/verify code`              | confirm a registration with the emailed code        |
| `/w N` or `/N`              | switch to window N; `/n` = next window with news    |
| `/connect [host [port]]`, `/disconnect` | connect / leave the server              |
| `/quote line`               | send a raw protocol line                            |
| `/clear`                    | clear the current window                            |

Start a line with `//` to send a message that begins with `/`.

## Accounts: NickServ login and registration

- **Logging in.** Under **F1 → Login** choose how to log in and enter the
  account (blank = your nickname) and password:
  - **NickServ IDENTIFY** (default): after connecting, the app sends
    `IDENTIFY account password` to NickServ, and joins your channels once
    NickServ confirms (or after 10 seconds, if it doesn't).
  - **SASL**: logs in during connection, before any channel is joined — needed
    for channels that only admit identified users. If the server doesn't offer
    SASL, the app falls back to NickServ IDENTIFY.
- **Registering.** Connect with the nickname you want, then **F1 → Register
  nick with NickServ** (or `/register password email`). The password is saved
  as your login. If the network emails you a confirmation code, use
  **F1 → Verify registration code** (or `/verify CODE`). NickServ's replies show
  in the current window and on the status line.

Passwords are stored in the PDDB (dict `irc.config`) like the rest of the
settings. Note that the Xous text-entry modals don't mask what you type, so the
password is visible while you enter it.

## Connection behaviour

- If the connection drops after being established, the app reconnects
  automatically (after 5 s, 15 s, 30 s, 60 s, then every 2 minutes) and rejoins
  the channels you were in. **F1 → Disconnect** stops it.
- A failed first connection is reported in the server window (window 1) and is
  not retried automatically.
- Server `PING`s are answered by the connection thread itself, so the link stays
  up while you're in a menu. Whenever the link has been quiet for 25 seconds the
  app pings the server. This is required, not just a health check: the Xous
  network stack closes a socket that receives nothing for 60 seconds (the
  connect timeout), which an idle channel would otherwise trigger. A server
  that stops answering is treated as gone.

## How it works

- `config.rs` — server, identity, login and display settings, persisted in the
  PDDB dict `irc.config`.
- `conn.rs` — the connection thread. It owns the socket (a rustls stream from
  `libs/tls` for TLS, built on the user's trusted certificates), reads with a
  short timeout and flushes queued outgoing lines in between, answers `PING`s,
  and hands received lines to the UI in batches (`AppOp::Net`, one wake-up per
  batch). The socket's connect timeout doubles as a dead-link detector: the
  Xous net service passes it to smoltcp, which drops the connection when data
  we send goes unanswered that long.
- `irc.rs` — protocol line parsing, RFC 1459 nick case-folding, mention
  detection, mIRC formatting removal, CTCP, message splitting, and base64 for
  SASL.
- `ui.rs` — the windows (server, channels, private chats) with their message
  history (400 messages each), unread counts and new-message markers; commands;
  the F1/F2/F4 menus; and drawing. Only the active window is word-wrapped (by
  real glyph widths, as in ollama-client), so switching windows or fonts re-wraps
  one window.
- `predictor.rs` — the no-op IME predictor, so the input line works without an
  autocomplete bar (as in ollama-client).
- `main.rs` — server registration, a once-a-second tick (reconnect and auto-join
  timers), and the message loop.

## Limitations / ideas

- No IRCv3 extras beyond SASL (no server-time, echo-message, chat history).
- Scrollback is in RAM only; it isn't saved across restarts.
- One server at a time.
- Nick colours and formatting aren't shown (the display is 1-bit; formatting
  codes are stripped).
