//! Programs written in the edlin app, read straight out of its PDDB dictionary.
//!
//! edlin saves a file `name` one line per key, in the dict `edlin`:
//! `name_line0`, `name_line1`, ... up to the first missing number (see
//! apps/edlin/src/cmds.rs `save`/`load`/`ls`). We read them the way edlin
//! does, through `std::fs`, which Xous maps onto the PDDB: a path's first
//! component is the dict, the rest the key.

use std::io::Read;
use std::path::PathBuf;

const EDLIN_DICT: &str = "edlin";
const LINE0: &str = "_line0";

/// The names of all saved edlin files, sorted.
pub fn list() -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(dir) = std::fs::read_dir(PathBuf::from(EDLIN_DICT)) {
        for entry in dir.flatten() {
            let path = entry.path();
            let Some(path) = path.to_str() else { continue };
            // the separator after the dict comes back as ':' or '/' depending on the std version
            let key = path.strip_prefix("edlin:").or_else(|| path.strip_prefix("edlin/")).unwrap_or(path);
            if let Some(name) = key.strip_suffix(LINE0) {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names
}

/// The text of edlin file `name`, its lines joined with '\n', or None if
/// there's no such file.
pub fn read(name: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    loop {
        let mut path = PathBuf::from(EDLIN_DICT);
        path.push(format!("{}_line{}", name, lines.len()));
        let Ok(mut f) = std::fs::File::open(path) else { break };
        let mut line = String::new();
        if f.read_to_string(&mut line).is_err() {
            break;
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return None;
    }
    let mut text = lines.join("\n");
    text.push('\n');
    Some(text)
}

/// The program a name Amber asks for refers to: the edlin file of that name,
/// or, for `name.k` / `name.q`, the edlin file `name` (so `\l prog.k` finds
/// a file edlin saved as `prog`). A leading `:` (q's file handle) is ignored.
pub fn find(name: &str) -> Option<String> {
    // q writes file handles with a colon: `:prog
    let name = name.strip_prefix(':').unwrap_or(name);
    if name.is_empty() || name.contains('/') || name.contains(':') {
        return None;
    }
    read(name).or_else(|| {
        let stem = name.strip_suffix(".k").or_else(|| name.strip_suffix(".q"))?;
        read(stem)
    })
}
