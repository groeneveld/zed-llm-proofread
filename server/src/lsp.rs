//! Minimal LSP transport: Content-Length framed JSON-RPC over stdio.

use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static TRACE: OnceLock<Option<Mutex<File>>> = OnceLock::new();

/// Turns on protocol tracing if `path` already exists: every message is appended to it.
/// Create the file (`touch`) to enable tracing and delete it to disable.
pub fn init_trace(path: &Path) {
    let file = path.exists().then(|| OpenOptions::new().append(true).open(path).ok()).flatten();
    let _ = TRACE.set(file.map(Mutex::new));
}

fn trace(dir: &str, v: &Value) {
    if let Some(Some(f)) = TRACE.get() {
        if let Ok(mut f) = f.lock() {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            let _ = writeln!(f, "{}.{:03} {dir} {v}", t.as_secs(), t.subsec_millis());
        }
    }
}

/// Reads the next message, or `None` at end of input.
pub fn read(r: &mut impl BufRead) -> Option<Value> {
    loop {
        let mut len = None;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    len = value.trim().parse::<usize>().ok();
                }
            }
        }
        let Some(len) = len else { continue };
        let mut buf = vec![0; len];
        r.read_exact(&mut buf).ok()?;
        match serde_json::from_slice(&buf) {
            Ok(v) => {
                trace("<-", &v);
                return Some(v);
            }
            Err(e) => eprintln!("llm-proofread-lsp: bad message: {e}"),
        }
    }
}

pub fn write(v: &Value) {
    trace("->", v);
    let body = v.to_string();
    let mut out = io::stdout().lock();
    let _ = write!(out, "Content-Length: {}\r\n\r\n{}", body.len(), body);
    let _ = out.flush();
}
