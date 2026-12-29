#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

//! Amber, the q/k-family array language (https://github.com/BonucciAndrea/amber),
//! as a Precursor app: a REPL with scrollback and adjustable font size that
//! also runs programs written in the edlin app.

mod grid;
mod help;
mod history;
mod predictor;
mod programs;
mod ui;
mod worker;

use num_traits::FromPrimitive;
use ui::AmberApp;
use xous_ipc::Buffer;

/// Private name-server registration for this app's main server. Distinct from the
/// GAM app name (`gam::APP_NAME_AMBER`, generated from apps/manifest.json).
const AMBER_SERVER_NAME: &str = "User app 'amber'";

/// Opcodes for the application main loop (all below 1000: GAM reserves the rest).
#[derive(Debug, num_derive::FromPrimitive, num_derive::ToPrimitive)]
pub(crate) enum AppOp {
    /// redraw our screen
    Redraw,
    /// a completed input line committed from the IME text-entry area
    Line,
    /// raw key input (arrows / function keys), delivered alongside the IME
    Rawkeys,
    /// focus change
    FocusChange,
    /// the interpreter has printed more
    Output,
    /// the interpreter has finished a line (or loading its standard library)
    Done,
    /// once a second while a line runs, to update the status line
    Tick,
    /// exit the application
    Quit,
}

fn main() -> ! {
    let stack_size = 256 * 1024;
    std::thread::Builder::new().stack_size(stack_size).spawn(wrapped_main).unwrap().join().unwrap()
}

fn wrapped_main() -> ! {
    log_server::init_wait().unwrap();
    log::set_max_level(log::LevelFilter::Info);
    log::info!("amber PID is {}", xous::process::id());

    // Amber's heap grows 1 MiB at a time (its standard library alone takes the
    // first), and vectors are 8 bytes an element: give it room.
    const HEAP_LARGER_LIMIT: usize = 8 * 1024 * 1024;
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
    let sid = xns.register_name(AMBER_SERVER_NAME, None).expect("can't register server");

    let mut app = AmberApp::new(sid);

    loop {
        let msg = xous::receive_message(sid).unwrap();
        match FromPrimitive::from_usize(msg.body.id()) {
            Some(AppOp::Redraw) => app.redraw(),
            Some(AppOp::Line) => {
                let buffer = unsafe { Buffer::from_memory_message(msg.body.memory_message().unwrap()) };
                let s = buffer.to_original::<String, _>().unwrap();
                app.submit_line(&s);
            }
            Some(AppOp::Rawkeys) => xous::msg_scalar_unpack!(msg, k1, k2, k3, k4, {
                for k in [k1, k2, k3, k4] {
                    let k = core::char::from_u32(k as u32).unwrap_or('\u{0000}');
                    if k != '\u{0000}' {
                        app.key(k);
                    }
                }
            }),
            Some(AppOp::FocusChange) => xous::msg_scalar_unpack!(msg, new_state_code, _, _, _, {
                let new_state = gam::FocusState::convert_focus_change(new_state_code);
                app.on_focus(matches!(new_state, gam::FocusState::Foreground));
            }),
            Some(AppOp::Output) => app.on_output(),
            Some(AppOp::Done) => app.on_done(),
            Some(AppOp::Tick) => app.on_tick(),
            Some(AppOp::Quit) => {
                log::info!("amber quitting");
                break;
            }
            _ => log::error!("amber: unknown opcode {:?}", msg),
        }
    }

    xns.unregister_server(sid).unwrap();
    xous::destroy_server(sid).unwrap();
    xous::terminate_process(0)
}
