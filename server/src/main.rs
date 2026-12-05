//! Language server that shows LLM proofreading notes as diagnostics with quick fixes.
//! Each note is anchored by its quote text, not by position, so it follows edits and
//! disappears once the quoted text is changed.
//!
//! One main thread owns all state and does all stdout writes. A reader thread feeds it
//! incoming messages, and each `claude` call runs on a worker thread that reports back
//! through the same channel.

mod core;
mod lsp;

use crate::core::{AskError, AskOptions, Cancel, Format, Provider, RawNote};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io, thread};

const SOURCE: &str = "LLM proofread";
const COMMANDS: &[&str] = &[
    "llmProofread.section",
    "llmProofread.selection",
    "llmProofread.clear",
    "llmProofread.clearIgnored",
    "llmProofread.dismiss",
    "llmProofread.ignore",
    "llmProofread.cancel",
];

// --- Persistent state -------------------------------------------------------

/// `title` is `None` for a selection outside any section.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct SectionRef {
    title: Option<String>,
    index: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Note {
    #[serde(skip)]
    id: u64,
    quote: String,
    note: String,
    replacement: String,
    /// `None`: the quote wasn't found uniquely; shown on the section heading until it's re-run.
    offset: Option<usize>,
    section: SectionRef,
}

/// A note the user rejected: sent to Claude as "don't raise again" and filtered out of
/// new results. Anchored like notes, so editing the quoted text drops it.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Ignored {
    quote: String,
    note: String,
    offset: usize,
}

#[derive(Serialize, Deserialize, Default)]
struct DocState {
    notes: Vec<Note>,
    ignored: Vec<Ignored>,
}

/// Saved per workspace, like VS Code's workspaceState.
#[derive(Serialize, Deserialize, Default)]
struct Store {
    docs: BTreeMap<String, DocState>,
}

fn state_dir() -> Option<PathBuf> {
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var("HOME").ok()?).join(".local/state"),
    };
    Some(base.join("llm-proofread"))
}

fn store_path(root: &str) -> Option<PathBuf> {
    Some(state_dir()?.join(format!("{}.json", &core::hash(root, "workspace")[..16])))
}

// --- Settings ---------------------------------------------------------------

struct Config {
    provider: Provider,
    model: String,
    claude_path: String,
    base_url: String,
    api_key_env: String,
    /// LSP DiagnosticSeverity for placed notes.
    severity: u8,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            provider: Provider::Claude,
            model: String::new(),
            claude_path: String::new(),
            base_url: "http://localhost:11434/v1".into(),
            api_key_env: String::new(),
            severity: 2,
        }
    }
}

impl Config {
    fn update(&mut self, v: &Value) {
        let v = v.get("llmProofread").or_else(|| v.get("llm-proofread")).unwrap_or(v);
        let str = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim);
        if let Some(p) = str("provider") {
            self.provider = match p.to_ascii_lowercase().as_str() {
                "openai" | "openai-compatible" => Provider::OpenAi,
                "claude" | "" => Provider::Claude,
                other => {
                    eprintln!("llm-proofread-lsp: unknown provider {other:?}, using claude");
                    Provider::Claude
                }
            };
        }
        if let Some(m) = str("model") {
            self.model = m.into();
        }
        if let Some(p) = str("claudePath") {
            self.claude_path = p.into();
        }
        if let Some(u) = str("baseUrl").filter(|u| !u.is_empty()) {
            self.base_url = u.into();
        }
        if let Some(k) = str("apiKeyEnv") {
            self.api_key_env = k.into();
        }
        if let Some(s) = str("severity") {
            self.severity = match s.to_ascii_lowercase().as_str() {
                "error" => 1,
                "information" | "info" => 3,
                "hint" => 4,
                _ => 2,
            };
        }
    }

    fn ask_options(&self) -> AskOptions {
        AskOptions {
            provider: self.provider,
            model: self.model.clone(),
            claude_path: self.claude_path.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
        }
    }
}

// --- Positions --------------------------------------------------------------

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect()
}

fn line_of(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|&s| s <= offset).saturating_sub(1)
}

/// End of a line's content, before its "\n" or "\r\n".
fn line_end(text: &str, starts: &[usize], line: usize) -> usize {
    let end = starts.get(line + 1).copied().unwrap_or(text.len());
    let content = &text[starts[line]..end];
    starts[line] + content.trim_end_matches('\n').trim_end_matches('\r').len()
}

fn to_offset(utf8: bool, text: &str, starts: &[usize], pos: &Value) -> usize {
    let line = pos["line"].as_u64().unwrap_or(0) as usize;
    let ch = pos["character"].as_u64().unwrap_or(0) as usize;
    let Some(&start) = starts.get(line) else { return text.len() };
    let end = line_end(text, starts, line);
    if utf8 {
        let mut o = (start + ch).min(end);
        while !text.is_char_boundary(o) {
            o -= 1;
        }
        return o;
    }
    let mut units = 0;
    for (i, c) in text[start..end].char_indices() {
        if units >= ch {
            return start + i;
        }
        units += c.len_utf16();
    }
    end
}

fn to_position(utf8: bool, text: &str, starts: &[usize], offset: usize) -> Value {
    let offset = offset.min(text.len());
    let line = line_of(starts, offset);
    let prefix = &text[starts[line]..offset];
    let ch = if utf8 { prefix.len() } else { prefix.encode_utf16().count() };
    json!({ "line": line, "character": ch })
}

// --- Anchoring --------------------------------------------------------------

/// Put an anchor back on its quote, nearest to where it was; false if the quote is gone.
fn relocate(text: &str, quote: &str, offset: &mut usize) -> bool {
    if text.get(*offset..).is_some_and(|t| t.starts_with(quote)) {
        return true;
    }
    match core::locate_nearest(text, quote, *offset) {
        Some(o) => {
            *offset = o;
            true
        }
        None => false,
    }
}

fn relocate_note(text: &str, n: &mut Note) -> bool {
    let Note { quote, offset, .. } = n;
    match offset {
        None => true, // unplaced notes stay until the section is re-run
        Some(o) => relocate(text, quote, o),
    }
}

fn ignored_in(doc: Option<&DocState>, start: usize, end: usize) -> Vec<Ignored> {
    doc.map_or(vec![], |d| d.ignored.iter().filter(|r| r.offset >= start && r.offset < end).cloned().collect())
}

/// Whether a new note repeats an ignored one: its quote overlaps an ignored quote in the
/// text, or (unplaced) the quote texts contain each other.
fn is_ignored(ignored: &[Ignored], quote: &str, offset: Option<usize>) -> bool {
    ignored.iter().any(|r| match offset {
        Some(o) => o < r.offset + r.quote.len() && r.offset < o + quote.len(),
        None => quote.contains(&r.quote) || r.quote.contains(quote),
    })
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        s.chars().take(max - 1).chain(['…']).collect()
    } else {
        s.to_string()
    }
}

// --- Jobs -------------------------------------------------------------------

enum Event {
    Message(Value),
    Done { job: u64, result: Result<Vec<RawNote>, AskError> },
    Closed,
}

#[derive(Clone)]
struct Target {
    title: String,
    index: usize,
}

enum JobKind {
    Section(Target),
    Selection { selected: String, hint: usize },
}

struct Job {
    id: u64,
    uri: String,
    kind: JobKind,
    cancel: Arc<Cancel>,
    token: Option<String>,
}

fn spawn_ask(
    tx: Sender<Event>,
    job: u64,
    text: String,
    format: Format,
    opts: AskOptions,
    ignored: Vec<Ignored>,
    cancel: Arc<Cancel>,
) {
    thread::spawn(move || {
        let ignored: Vec<_> = ignored.into_iter().map(|r| (r.quote, r.note)).collect();
        let result = core::ask(&text, format, &opts, &ignored, &cancel);
        let _ = tx.send(Event::Done { job, result });
    });
}

/// A work-done progress token. Its notifications are queued until the client answers the
/// `window/workDoneProgress/create` request, since Zed ignores progress for tokens it hasn't registered yet.
struct Progress {
    token: String,
    request: String,
    ready: bool,
    queue: Vec<Value>,
}

// --- Server -----------------------------------------------------------------

struct Server {
    tx: Sender<Event>,
    texts: HashMap<String, String>,
    store: Store,
    store_path: Option<PathBuf>,
    dirty: bool,
    config: Config,
    utf8: bool,
    progress_supported: bool,
    progress: Vec<Progress>,
    next_id: u64,
    next_request: u64,
    next_job: u64,
    job: Option<Job>,
    shutdown: bool,
}

impl Server {
    fn new(tx: Sender<Event>) -> Self {
        Server {
            tx,
            texts: HashMap::new(),
            store: Store::default(),
            store_path: None,
            dirty: false,
            config: Config::default(),
            utf8: false,
            progress_supported: false,
            progress: vec![],
            next_id: 1,
            next_request: 1,
            next_job: 1,
            job: None,
            shutdown: false,
        }
    }

    fn notify(&self, method: &str, params: Value) {
        lsp::write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn respond(&self, id: Value, result: Value) {
        lsp::write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// `kind`: 1 error, 2 warning, 3 info.
    fn show(&self, kind: u8, message: &str) {
        self.notify("window/showMessage", json!({ "type": kind, "message": message }));
    }

    fn handle(&mut self, m: Value) {
        let Some(method) = m.get("method").and_then(Value::as_str).map(str::to_owned) else {
            return self.on_response(&m); // a response to one of our requests
        };
        let id = m.get("id").cloned();
        let params = m.get("params").cloned().unwrap_or(Value::Null);
        match (method.as_str(), id) {
            ("initialize", Some(id)) => {
                let result = self.initialize(&params);
                self.respond(id, result);
            }
            ("shutdown", Some(id)) => {
                self.flush();
                self.shutdown = true;
                self.respond(id, Value::Null);
            }
            ("exit", _) => self.exit(),
            ("textDocument/codeAction", Some(id)) => {
                let result = self.code_actions(&params);
                self.respond(id, result);
            }
            ("workspace/executeCommand", Some(id)) => {
                self.respond(id, Value::Null);
                self.execute(&params);
            }
            ("textDocument/didOpen", None) => {
                let doc = &params["textDocument"];
                let uri = doc["uri"].as_str().unwrap_or_default().to_string();
                self.texts.insert(uri.clone(), doc["text"].as_str().unwrap_or_default().into());
                self.restore(&uri);
            }
            ("textDocument/didChange", None) => self.did_change(&params),
            ("textDocument/didClose", None) => {
                self.texts.remove(params["textDocument"]["uri"].as_str().unwrap_or_default());
            }
            ("workspace/didChangeConfiguration", None) => {
                self.config.update(&params["settings"]);
                let uris: Vec<String> = self.texts.keys().cloned().collect();
                uris.iter().for_each(|u| self.render(u));
            }
            ("window/workDoneProgress/cancel", None) => {
                if let Some(job) = &self.job {
                    if job.token.as_deref() == params["token"].as_str() {
                        job.cancel.cancel();
                    }
                }
            }
            (_, Some(id)) => lsp::write(&json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("unhandled method {method}") },
            })),
            _ => {}
        }
    }

    fn initialize(&mut self, params: &Value) -> Value {
        let caps = &params["capabilities"];
        self.utf8 = caps["general"]["positionEncodings"].as_array().is_some_and(|a| a.iter().any(|e| e == "utf-8"));
        self.progress_supported = caps["window"]["workDoneProgress"].as_bool().unwrap_or(false);
        self.config.update(&params["initializationOptions"]);
        let root = params["workspaceFolders"][0]["uri"]
            .as_str()
            .or_else(|| params["rootUri"].as_str())
            .unwrap_or("no-root")
            .to_string();
        self.store_path = store_path(&root);
        if let Some(stored) = self.store_path.as_ref().and_then(|p| fs::read(p).ok()) {
            match serde_json::from_slice(&stored) {
                Ok(store) => self.store = store,
                Err(e) => eprintln!("llm-proofread-lsp: ignoring unreadable state file: {e}"),
            }
        }
        json!({
            "capabilities": {
                "positionEncoding": if self.utf8 { "utf-8" } else { "utf-16" },
                "textDocumentSync": { "openClose": true, "change": 2 },
                "codeActionProvider": true,
                "executeCommandProvider": { "commands": COMMANDS },
            },
            "serverInfo": { "name": "llm-proofread-lsp", "version": env!("CARGO_PKG_VERSION") },
        })
    }

    fn exit(&mut self) -> ! {
        self.flush();
        if let Some(job) = &self.job {
            job.cancel.cancel();
        }
        std::process::exit(if self.shutdown { 0 } else { 1 });
    }

    fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        self.store.docs.retain(|_, d| !d.notes.is_empty() || !d.ignored.is_empty());
        let Some(path) = &self.store_path else { return };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        let written = serde_json::to_vec(&self.store)
            .map_err(io::Error::other)
            .and_then(|bytes| fs::write(&tmp, bytes))
            .and_then(|_| fs::rename(&tmp, path));
        if let Err(e) = written {
            eprintln!("llm-proofread-lsp: could not save {}: {e}", path.display());
        }
    }

    // --- Documents ------------------------------------------------------

    /// On open, the file may have changed on disk since its notes were last placed.
    fn restore(&mut self, uri: &str) {
        let (Some(text), Some(doc)) = (self.texts.get(uri), self.store.docs.get_mut(uri)) else { return };
        doc.notes.retain_mut(|n| relocate_note(text, n));
        for n in &mut doc.notes {
            n.id = self.next_id;
            self.next_id += 1;
        }
        doc.ignored.retain_mut(|r| relocate(text, &r.quote, &mut r.offset));
        self.dirty = true;
        self.render(uri);
    }

    fn did_change(&mut self, params: &Value) {
        let uri = params["textDocument"]["uri"].as_str().unwrap_or_default().to_string();
        let Some(text) = self.texts.get_mut(&uri) else { return };
        let mut doc = self.store.docs.get_mut(&uri).filter(|d| !d.notes.is_empty() || !d.ignored.is_empty());
        for change in params["contentChanges"].as_array().into_iter().flatten() {
            let new = change["text"].as_str().unwrap_or_default();
            let Some(range) = change.get("range").filter(|r| r.is_object()) else {
                *text = new.to_string();
                continue;
            };
            let starts = line_starts(text);
            let start = to_offset(self.utf8, text, &starts, &range["start"]);
            let end = to_offset(self.utf8, text, &starts, &range["end"]).max(start);
            if let Some(doc) = doc.as_mut() {
                // Shift anchors after the edit; ones inside it get relocated below.
                let offsets = doc.notes.iter_mut().filter_map(|n| n.offset.as_mut());
                for o in offsets.chain(doc.ignored.iter_mut().map(|r| &mut r.offset)) {
                    if end <= *o {
                        *o = *o - (end - start) + new.len();
                    }
                }
            }
            text.replace_range(start..end, new);
        }
        let Some(doc) = doc else { return };
        doc.notes.retain_mut(|n| relocate_note(text, n));
        doc.ignored.retain_mut(|r| relocate(text, &r.quote, &mut r.offset));
        self.dirty = true;
        self.render(&uri);
    }

    // --- Diagnostics and code actions -------------------------------------

    /// Line of the heading an unplaced note is pinned to.
    fn unplaced_line(starts: &[usize], secs: &[core::Section], n: &Note) -> usize {
        secs.iter()
            .find(|s| n.section.title.as_deref() == Some(s.title.as_str()) && s.index == n.section.index)
            .map_or(0, |s| line_of(starts, s.start))
    }

    fn diagnostic(&self, text: &str, starts: &[usize], secs: &[core::Section], n: &Note) -> Value {
        let pos = |o| to_position(self.utf8, text, starts, o);
        let (range, severity, message) = match n.offset {
            Some(o) => {
                (json!({ "start": pos(o), "end": pos(o + n.quote.len()) }), self.config.severity, n.note.clone())
            }
            None => {
                // Unplaced: pin to the section heading as an error so it isn't missed.
                let line = Self::unplaced_line(starts, secs, n);
                (
                    json!({ "start": pos(starts[line]), "end": pos(line_end(text, starts, line)) }),
                    1,
                    format!("NO QUOTE MATCH: \"{}\": {}", n.quote, n.note),
                )
            }
        };
        json!({ "range": range, "severity": severity, "source": SOURCE, "code": n.id.to_string(), "message": message })
    }

    fn render(&self, uri: &str) {
        let Some(text) = self.texts.get(uri) else { return };
        let notes = self.store.docs.get(uri).map_or(&[][..], |d| &d.notes[..]);
        let starts = line_starts(text);
        let secs =
            if notes.iter().any(|n| n.offset.is_none()) { core::sections(text, Format::from_uri(uri)) } else { vec![] };
        let diagnostics: Vec<Value> = notes.iter().map(|n| self.diagnostic(text, &starts, &secs, n)).collect();
        self.notify("textDocument/publishDiagnostics", json!({ "uri": uri, "diagnostics": diagnostics }));
    }

    fn code_actions(&self, p: &Value) -> Value {
        let uri = p["textDocument"]["uri"].as_str().unwrap_or_default();
        let Some(text) = self.texts.get(uri) else { return json!([]) };
        let starts = line_starts(text);
        let rs = to_offset(self.utf8, text, &starts, &p["range"]["start"]);
        let re = to_offset(self.utf8, text, &starts, &p["range"]["end"]).max(rs);
        let lines = line_of(&starts, rs)..=line_of(&starts, re);
        let command = |title: &str, kind: &str, command: &str, args: Value, diag: Option<&Value>| {
            let mut a = json!({ "title": title, "kind": kind, "command": { "title": title, "command": command, "arguments": args } });
            if let Some(d) = diag {
                a["diagnostics"] = json!([d]);
            }
            a
        };
        let mut actions = Vec::new();
        let doc = self.store.docs.get(uri);
        let format = Format::from_uri(uri);
        let section = core::section_at(text, format, rs);
        // The file-wide actions are rarely needed, so they are only offered on a note or a
        // heading line to keep the menu short.
        let on_heading = section.as_ref().is_some_and(|s| lines.contains(&line_of(&starts, s.start)));
        let mut on_note = false;

        if let Some(doc) = doc {
            let secs = if doc.notes.iter().any(|n| n.offset.is_none()) {
                core::sections(text, Format::from_uri(uri))
            } else {
                vec![]
            };
            for n in &doc.notes {
                let hit = match n.offset {
                    Some(o) => o <= re && rs <= o + n.quote.len(),
                    None => lines.contains(&Self::unplaced_line(&starts, &secs, n)),
                };
                if !hit {
                    continue;
                }
                on_note = true;
                let diag = self.diagnostic(text, &starts, &secs, n);
                if n.offset.is_some() && !n.replacement.is_empty() && n.replacement != n.quote {
                    let mut changes = Map::new();
                    changes.insert(uri.to_string(), json!([{ "range": diag["range"], "newText": n.replacement }]));
                    actions.push(json!({
                        "title": format!("Replace with \"{}\"", truncate(&n.replacement, 60)),
                        "kind": "quickfix",
                        "diagnostics": [diag],
                        "isPreferred": true,
                        "edit": { "changes": changes },
                    }));
                }
                actions.push(command(
                    "Dismiss proofreading note",
                    "quickfix",
                    "llmProofread.dismiss",
                    json!([uri, n.id]),
                    Some(&diag),
                ));
                if n.offset.is_some() {
                    actions.push(command(
                        "Ignore proofreading note (don't flag again)",
                        "quickfix",
                        "llmProofread.ignore",
                        json!([uri, n.id]),
                        Some(&diag),
                    ));
                }
            }
        }

        if self.job.is_some() {
            actions.push(command("Cancel proofreading", "refactor", "llmProofread.cancel", json!([]), None));
        } else {
            if re > rs {
                actions.push(command(
                    "Proofread selection",
                    "refactor",
                    "llmProofread.selection",
                    json!([uri, &text[rs..re], rs]),
                    None,
                ));
            }
            if let Some(s) = section.as_ref().filter(|_| !on_note) {
                let title = format!("Proofread section \"{}\"", truncate(&s.title, 40));
                actions.push(command(&title, "refactor", "llmProofread.section", json!([uri, s.title, s.index]), None));
            }
        }
        if (on_note || on_heading) && doc.is_some_and(|d| !d.notes.is_empty()) {
            actions.push(command(
                "Clear proofreading notes in this file",
                "source",
                "llmProofread.clear",
                json!([uri]),
                None,
            ));
        }
        if (on_note || on_heading) && doc.is_some_and(|d| !d.ignored.is_empty()) {
            actions.push(command(
                "Forget ignored proofreading notes in this file",
                "source",
                "llmProofread.clearIgnored",
                json!([uri]),
                None,
            ));
        }

        if let Some(only) = p["context"]["only"].as_array() {
            let only: Vec<&str> = only.iter().filter_map(Value::as_str).collect();
            actions.retain(|a| {
                let kind = a["kind"].as_str().unwrap_or_default();
                only.iter().any(|k| kind == *k || kind.starts_with(&format!("{k}.")))
            });
        }
        Value::Array(actions)
    }

    fn execute(&mut self, p: &Value) {
        let args = p["arguments"].as_array().cloned().unwrap_or_default();
        let s = |i: usize| args.get(i).and_then(Value::as_str).unwrap_or_default().to_string();
        let n = |i: usize| args.get(i).and_then(Value::as_u64).unwrap_or(0);
        let uri = s(0);
        match p["command"].as_str().unwrap_or_default() {
            "llmProofread.section" => {
                self.start(uri, JobKind::Section(Target { title: s(1), index: n(2) as usize }));
            }
            "llmProofread.selection" => {
                self.start(uri, JobKind::Selection { selected: s(1), hint: n(2) as usize });
            }
            "llmProofread.clear" => self.edit_doc(&uri, |d| d.notes.clear()),
            "llmProofread.clearIgnored" => self.edit_doc(&uri, |d| d.ignored.clear()),
            "llmProofread.dismiss" => self.edit_doc(&uri, |d| d.notes.retain(|x| x.id != n(1))),
            "llmProofread.ignore" => self.edit_doc(&uri, |d| {
                // Dismiss the note and remember it, so later runs don't raise it again.
                if let Some(i) = d.notes.iter().position(|x| x.id == n(1) && x.offset.is_some()) {
                    let x = d.notes.remove(i);
                    d.ignored.push(Ignored { quote: x.quote, note: x.note, offset: x.offset.unwrap() });
                }
            }),
            "llmProofread.cancel" => {
                if let Some(job) = &self.job {
                    job.cancel.cancel();
                }
            }
            other => self.show(2, &format!("Unknown command {other}")),
        }
    }

    fn edit_doc(&mut self, uri: &str, f: impl FnOnce(&mut DocState)) {
        if let Some(doc) = self.store.docs.get_mut(uri) {
            f(doc);
            self.dirty = true;
            self.render(uri);
        }
    }

    // --- Running claude -------------------------------------------------

    fn start(&mut self, uri: String, kind: JobKind) {
        if self.job.is_some() {
            return self.show(2, "Proofreading is already running.");
        }
        let Some(text) = self.texts.get(&uri) else { return };
        let (title, to_check, start, end) = match &kind {
            JobKind::Selection { selected, hint } => {
                ("Proofreading selection".to_string(), selected.clone(), *hint, hint + selected.len())
            }
            JobKind::Section(target) => {
                let Some(s) = core::sections(text, Format::from_uri(&uri))
                    .into_iter()
                    .find(|s| s.title == target.title && s.index == target.index)
                else {
                    return self.show(2, &format!("Section \"{}\" not found.", target.title));
                };
                (
                    format!("Proofreading \"{}\"", truncate(&s.title, 40)),
                    text[s.start..s.end].to_string(),
                    s.start,
                    s.end,
                )
            }
        };
        let ignored = ignored_in(self.store.docs.get(&uri), start, end);
        let id = self.next_job;
        self.next_job += 1;
        let token = self.progress_supported.then(|| format!("llm-proofread-{id}"));
        if let Some(token) = &token {
            let request = format!("llm-proofread-req-{}", self.next_request);
            self.next_request += 1;
            lsp::write(&json!({
                "jsonrpc": "2.0", "id": request,
                "method": "window/workDoneProgress/create", "params": { "token": token },
            }));
            self.progress.push(Progress { token: token.clone(), request, ready: false, queue: vec![] });
            self.send_progress(token, json!({ "kind": "begin", "title": title, "cancellable": true }));
        }
        let cancel = Arc::new(Cancel::default());
        let opts = self.config.ask_options();
        spawn_ask(self.tx.clone(), id, to_check, Format::from_uri(&uri), opts, ignored, cancel.clone());
        self.job = Some(Job { id, uri, kind, cancel, token });
    }

    /// Sends a progress notification, or queues it until the client has created the token.
    fn send_progress(&mut self, token: &str, value: Value) {
        let Some(i) = self.progress.iter().position(|p| p.token == token) else { return };
        let end = value["kind"] == "end";
        let p = &mut self.progress[i];
        if p.ready {
            self.notify("$/progress", json!({ "token": token, "value": value }));
        } else {
            p.queue.push(value);
            return;
        }
        if end {
            self.progress.remove(i);
        }
    }

    fn on_response(&mut self, m: &Value) {
        let Some(i) = self.progress.iter().position(|p| m["id"] == p.request.as_str()) else { return };
        if m.get("error").is_some() {
            self.progress.remove(i); // the client refused the token; report nothing
            return;
        }
        self.progress[i].ready = true;
        let token = self.progress[i].token.clone();
        for value in std::mem::take(&mut self.progress[i].queue) {
            self.send_progress(&token, value);
        }
    }

    fn on_done(&mut self, job_id: u64, result: Result<Vec<RawNote>, AskError>) {
        if self.job.as_ref().is_none_or(|j| j.id != job_id) {
            return;
        }
        let job = self.job.take().unwrap();
        let cancelled = job.cancel.is_cancelled();
        // Publish the notes before ending the progress.
        match (result, job.kind) {
            (_, _) if cancelled => {}
            (Ok(notes), JobKind::Section(target)) => self.add_notes(&job.uri, &target, notes),
            (Ok(notes), JobKind::Selection { selected, hint }) => {
                self.place_selection(&job.uri, &selected, hint, notes)
            }
            (Err(e), JobKind::Section(target)) => {
                self.show(1, &format!("Proofreading failed for {}: {}", target.title, e.message))
            }
            (Err(e), JobKind::Selection { .. }) => {
                self.show(1, &format!("Proofreading failed for selection: {}", e.message))
            }
        }
        if let Some(token) = &job.token {
            self.send_progress(token, json!({ "kind": "end" }));
        }
    }

    fn place_selection(&mut self, uri: &str, selected: &str, hint: usize, notes: Vec<RawNote>) {
        let Some(text) = self.texts.get(uri) else { return };
        // Find the selected text again, since the document may have changed meanwhile.
        let Some(start) = core::locate_nearest(text, selected, hint) else {
            return self.show(2, "The selected text changed while proofreading; notes discarded.");
        };
        let s = core::section_at(text, Format::from_uri(uri), start);
        let section = SectionRef { title: s.as_ref().map(|s| s.title.clone()), index: s.map_or(0, |s| s.index) };
        self.place_notes(uri, start, start + selected.len(), section, notes, None);
    }

    /// Replace a section's old notes with new ones, placed by quote.
    fn add_notes(&mut self, uri: &str, target: &Target, notes: Vec<RawNote>) {
        let Some(text) = self.texts.get(uri) else { return };
        let Some(s) = core::sections(text, Format::from_uri(uri))
            .into_iter()
            .find(|s| s.title == target.title && s.index == target.index)
        else {
            return;
        };
        let section = SectionRef { title: Some(s.title), index: s.index };
        self.place_notes(uri, s.start, s.end, section.clone(), notes, Some(section));
    }

    /// Replace the notes placed in text[start, end), and unplaced ones from section
    /// `drop_unplaced`, with new ones placed by quote within that range.
    fn place_notes(
        &mut self,
        uri: &str,
        start: usize,
        end: usize,
        section: SectionRef,
        new: Vec<RawNote>,
        drop_unplaced: Option<SectionRef>,
    ) {
        let Some(text) = self.texts.get(uri) else { return };
        let doc = self.store.docs.entry(uri.to_string()).or_default();
        doc.notes.retain(|n| match n.offset {
            Some(o) => o < start || o >= end,
            None => drop_unplaced.as_ref() != Some(&n.section),
        });
        let ignored = ignored_in(Some(doc), start, end);
        for n in new {
            let mut quote = n.quote.trim().to_string();
            let replacement = n.replacement.trim().to_string();
            let mut offset = core::locate_unique(text, &quote, start, end);
            if let Some(o) = offset.filter(|_| !replacement.is_empty()) {
                let (a, b) = core::widen(text, o, o + quote.len(), &replacement, start, end);
                quote = text[a..b].to_string();
                offset = Some(a);
            }
            if is_ignored(&ignored, &quote, offset) {
                continue;
            }
            doc.notes.push(Note {
                id: self.next_id,
                quote,
                note: n.note,
                replacement,
                offset,
                section: section.clone(),
            });
            self.next_id += 1;
        }
        self.dirty = true;
        self.render(uri);
    }
}

fn main() {
    if let Some(dir) = state_dir() {
        lsp::init_trace(&dir.join("trace.log"));
    }
    let (tx, rx) = mpsc::channel();
    let reader_tx = tx.clone();
    thread::spawn(move || {
        let mut stdin = io::BufReader::new(io::stdin().lock());
        while let Some(m) = lsp::read(&mut stdin) {
            if reader_tx.send(Event::Message(m)).is_err() {
                return;
            }
        }
        let _ = reader_tx.send(Event::Closed);
    });

    let mut server = Server::new(tx);
    loop {
        // Save at most every half second while idle, rather than on every keystroke.
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Event::Message(m)) => server.handle(m),
            Ok(Event::Done { job, result }) => server.on_done(job, result),
            Ok(Event::Closed) | Err(RecvTimeoutError::Disconnected) => server.exit(),
            Err(RecvTimeoutError::Timeout) => server.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_round_trip() {
        let text = "a€b\r\n😀x\nlast";
        let starts = line_starts(text);
        for utf8 in [true, false] {
            for (off, _) in text.char_indices() {
                let line = line_of(&starts, off);
                if off > line_end(text, &starts, line) {
                    continue; // inside a "\r\n"
                }
                let pos = to_position(utf8, text, &starts, off);
                assert_eq!(to_offset(utf8, text, &starts, &pos), off, "utf8={utf8} off={off}");
            }
        }
        let x = text.find('x').unwrap();
        assert_eq!(to_position(false, text, &starts, x), json!({ "line": 1, "character": 2 }));
        assert_eq!(to_position(true, text, &starts, x), json!({ "line": 1, "character": 4 }));
    }

    #[test]
    fn relocates_and_ignores() {
        let mut o = 0;
        assert!(relocate("xx quote", "quote", &mut o));
        assert_eq!(o, 3);
        assert!(!relocate("gone", "quote", &mut o));
        let ign = [Ignored { quote: "bad word".into(), note: String::new(), offset: 10 }];
        assert!(is_ignored(&ign, "a bad", Some(8)));
        assert!(!is_ignored(&ign, "later", Some(18)));
        assert!(is_ignored(&ign, "the bad word here", None));
    }
}
