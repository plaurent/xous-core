#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

mod config;
mod conn;
mod irc;
mod predictor;
mod ui;

use num_traits::{FromPrimitive, ToPrimitive};
use ui::IrcClient;
use xous_ipc::Buffer;

/// Private name-server registration for this app's main server. Distinct from the
/// GAM app name (`gam::APP_NAME_IRC_CLIENT`, generated from apps/manifest.json).
const IRC_SERVER_NAME: &str = "User app 'irc-client'";

/// Opcodes for the application main loop.
///
/// NOTE: `gotinput`/`redraw`/etc. callback discriminants must stay below 1000
/// (GAM reserves the rest for internal callbacks) — trivially true here.
#[derive(Debug, num_derive::FromPrimitive, num_derive::ToPrimitive)]
pub(crate) enum AppOp {
    /// redraw our screen
    Redraw,
    /// a completed input line committed from the IME text-entry area
    Line,
    /// handle raw key input (arrows / function keys), delivered alongside the IME
    Rawkeys,
    /// handle focus change
    FocusChange,
    /// the connection thread has queued events (lines, status, close)
    Net,
    /// once a second: reconnect / auto-join timers, timestamps
    Tick,
    /// exit the application
    Quit,
}

fn main() -> ! {
    // Run on a generous stack; rustls's handshake is stack-hungry.
    let stack_size = 1024 * 1024;
    std::thread::Builder::new().stack_size(stack_size).spawn(wrapped_main).unwrap().join().unwrap()
}

fn wrapped_main() -> ! {
    log_server::init_wait().unwrap();
    log::set_max_level(log::LevelFilter::Info);
    log::info!("irc-client PID is {}", xous::process::id());

    // Bump the heap ceiling — several busy channels' scrollback adds up.
    const HEAP_LARGER_LIMIT: usize = 2048 * 1024;
    let result = xous::rsyscall(xous::SysCall::AdjustProcessLimit(
        xous::Limits::HeapMaximum as usize,
        0,
        HEAP_LARGER_LIMIT,
    ));
    if let Ok(xous::Result::Scalar2(1, current_limit)) = result {
        xous::rsyscall(xous::SysCall::AdjustProcessLimit(
            xous::Limits::HeapMaximum as usize,
            current_limit,
            HEAP_LARGER_LIMIT,
        ))
        .unwrap();
        log::info!("Heap limit increased to: {}", HEAP_LARGER_LIMIT);
    }

    let xns = xous_names::XousNames::new().unwrap();
    let sid = xns.register_name(IRC_SERVER_NAME, None).expect("can't register server");

    // A once-a-second tick drives the reconnect back-off, the auto-join fallback
    // after a NickServ login, and keeps message timestamps current.
    {
        let cid = xous::connect(sid).unwrap();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                xous::send_message(
                    cid,
                    xous::Message::new_scalar(AppOp::Tick.to_usize().unwrap(), 0, 0, 0, 0),
                )
                .ok();
            }
        });
    }

    let mut app = IrcClient::new(sid);

    loop {
        let msg = xous::receive_message(sid).unwrap();
        match FromPrimitive::from_usize(msg.body.id()) {
            Some(AppOp::Redraw) => {
                app.redraw();
            }
            Some(AppOp::Line) => {
                let buffer = unsafe { Buffer::from_memory_message(msg.body.memory_message().unwrap()) };
                let s = buffer.to_original::<String, _>().unwrap();
                app.submit_line(&s);
            }
            Some(AppOp::Rawkeys) => xous::msg_scalar_unpack!(msg, k1, k2, k3, k4, {
                let keys = [
                    core::char::from_u32(k1 as u32).unwrap_or('\u{0000}'),
                    core::char::from_u32(k2 as u32).unwrap_or('\u{0000}'),
                    core::char::from_u32(k3 as u32).unwrap_or('\u{0000}'),
                    core::char::from_u32(k4 as u32).unwrap_or('\u{0000}'),
                ];
                for k in keys.iter() {
                    if *k != '\u{0000}' {
                        app.key(*k);
                    }
                }
            }),
            Some(AppOp::FocusChange) => xous::msg_scalar_unpack!(msg, new_state_code, _, _, _, {
                let new_state = gam::FocusState::convert_focus_change(new_state_code);
                app.on_focus(matches!(new_state, gam::FocusState::Foreground));
            }),
            Some(AppOp::Net) => {
                app.on_net();
            }
            Some(AppOp::Tick) => {
                app.on_tick();
            }
            Some(AppOp::Quit) => {
                log::info!("irc-client quitting");
                break;
            }
            _ => log::error!("irc-client: unknown opcode {:?}", msg),
        }
    }

    app.shutdown();
    xns.unregister_server(sid).unwrap();
    xous::destroy_server(sid).unwrap();
    xous::terminate_process(0)
}
