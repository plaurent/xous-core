//! The engine on the build machine: `cargo test -p amber-engine`.
//! One test, as the interpreter is one per process.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use amber_engine::{Status, eval};

fn run(out: &Arc<Mutex<Vec<u8>>>, line: &str) -> (Status, String) {
    out.lock().unwrap().clear();
    let st = eval(line);
    (st, String::from_utf8_lossy(&out.lock().unwrap()).into_owned())
}

#[test]
fn engine() {
    let out = Arc::new(Mutex::new(Vec::new()));
    let o = Arc::clone(&out);
    amber_engine::set_output(move |b| o.lock().unwrap().extend_from_slice(b));
    amber_engine::set_fetcher(|name| match name {
        "prog" => Some(b"sq:{x*x}\nans:sq 12\n".to_vec()),
        _ => None,
    });
    amber_engine::set_env("AMBER_DIAG", "0");
    amber_engine::set_winsize(41, 24);
    assert_eq!(amber_engine::init(), Status::Done);
    assert!(amber_engine::mem_stats().0 < 2 * 1024 * 1024, "stdlib should load in under 2 MB");

    assert_eq!(run(&out, "1+2"), (Status::Done, "3\n".into()));
    assert_eq!(run(&out, "+/!100").1, "4950\n");
    // bare qSQL is rewritten; tables print as ASCII, no ANSI colour
    run(&out, "t:([]s:`a`b`a;v:1 2 3)");
    let (_, tab) = run(&out, "select sum v by s from t");
    assert!(tab.contains("s|") && tab.contains("a| 4") && !tab.contains('\u{1b}'), "{}", tab);
    // errors are one line plus the caret, and only for the user's line
    let (st, err) = run(&out, "1+`a");
    assert_eq!(st, Status::Done);
    assert!(err.starts_with("'type") && !err.contains("qrw"), "{}", err);
    // programs come from the fetcher
    assert_eq!(run(&out, "\\l prog").0, Status::Done);
    assert_eq!(run(&out, "ans").1, "144\n");
    let (_, e) = run(&out, "\\l nosuch");
    assert!(e.starts_with("'nosuch: no such program"), "{:?}", e);
    // `\\` returns to us instead of ending the process, and the REPL carries on
    assert_eq!(run(&out, "\\\\").0, Status::Exited(0));
    assert_eq!(run(&out, "2*21").1, "42\n");
    // runaway recursion (that isn't a tail call, which loops) is an error, not a crash
    let (_, e) = run(&out, "g:{1+g x};g 1");
    assert!(e.starts_with("'stack"), "{}", e);
    // \cmd runs a shell command: there's none, and it must say so rather than hang
    for line in ["\\ls", "\\`k", "`x(,,\"/bin/sh\"),,\"ls\""] {
        let t = Instant::now();
        let (st, e) = run(&out, line);
        assert_eq!(st, Status::Done, "{}", line);
        assert!(e.starts_with("'shell"), "{}: {:?}", line, e);
        assert!(t.elapsed() < Duration::from_secs(2), "{} took {:?}", line, t.elapsed());
    }
        // peach walks the environment, which must end
    assert_eq!(run(&out, "peach[{x*2};1 2 3]").1, "2 4 6\n");

    // an endless loop, and an endless chain of calls, stop when interrupted
    for line in ["i:0;while[1;i+:1]", "f:{f x};f 1", "{x+1}/[{1b};0]", "{x+1}\\[{1b};0]"] {
        let t = Instant::now();
        let h = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            amber_engine::interrupt();
        });
        let st = eval(line);
        h.join().unwrap();
        assert_eq!(st, Status::Done, "{}", line);
        assert!(t.elapsed() < Duration::from_secs(5), "{} wasn't interrupted", line);
    }
    // and the next line runs normally
    assert_eq!(run(&out, "1+1").1, "2\n");
}
