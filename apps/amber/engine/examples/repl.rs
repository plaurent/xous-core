//! A terminal REPL over the engine, for trying it on the build machine:
//! `cargo run -p amber-engine --example repl` (stdin lines in, output out).
use std::io::{BufRead, Write};

fn main() {
    amber_engine::set_output(|b| {
        std::io::stdout().write_all(b).ok();
        std::io::stdout().flush().ok();
    });
    amber_engine::set_fetcher(|name| std::fs::read(name).ok());
    if std::env::var("AMBER_DIAG").as_deref() == Ok("0") {
        amber_engine::set_env("AMBER_DIAG", "0");
    }
    let t = std::time::Instant::now();
    let st = amber_engine::init();
    let (cur, peak) = amber_engine::mem_stats();
    eprintln!("init {:?} in {:?}; heap {} KB (peak {} KB)", st, t.elapsed(), cur / 1024, peak / 1024);
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let st = amber_engine::eval(&line);
        if st != amber_engine::Status::Done {
            eprintln!("[{:?}]", st);
        }
    }
    let (cur, peak) = amber_engine::mem_stats();
    eprintln!("heap {} KB (peak {} KB)", cur / 1024, peak / 1024);
}
