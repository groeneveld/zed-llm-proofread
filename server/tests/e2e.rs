//! Drives the real server binary over stdio, with fake `claude` and `curl` scripts standing in for the real ones.
#![cfg(unix)] // the fake claude and curl are shell scripts

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{fs, thread};

struct Client {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next_id: u64,
}

impl Client {
    fn start(dir: &Path) -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_llm-proofread-lsp"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("FAKE_PROMPT", dir.join("prompt.txt"))
            .env("FAKE_OUTPUT", dir.join("output.json"))
            .env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default()))
            .env("TEST_API_KEY", "sk-test")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || loop {
            let mut len = 0;
            loop {
                let mut line = String::new();
                if stdout.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some(v) = line.strip_prefix("Content-Length: ") {
                    len = v.parse().unwrap();
                }
            }
            let mut buf = vec![0; len];
            stdout.read_exact(&mut buf).unwrap();
            if tx.send(serde_json::from_slice(&buf).unwrap()).is_err() {
                return;
            }
        });
        Client { child, stdin, rx, next_id: 1 }
    }

    fn send(&mut self, v: Value) {
        let body = v.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
        self.stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.until(|m| m["id"] == id && m.get("method").is_none())["result"].clone()
    }

    /// Waits for a server message matching `f`, answering server requests along the way.
    fn until(&mut self, f: impl Fn(&Value) -> bool) -> Value {
        loop {
            let m = self.rx.recv_timeout(Duration::from_secs(10)).expect("timed out waiting for server");
            if m.get("method").is_some() && m.get("id").is_some() {
                self.send(json!({ "jsonrpc": "2.0", "id": m["id"], "result": null }));
            }
            if f(&m) {
                return m;
            }
        }
    }

    fn diagnostics(&mut self) -> Vec<Value> {
        let m = self.until(|m| m["method"] == "textDocument/publishDiagnostics");
        m["params"]["diagnostics"].as_array().unwrap().clone()
    }
}

const URI: &str = "file:///book/ch1.typ";

fn pos(line: u32, character: u32) -> Value {
    json!({ "line": line, "character": character })
}

fn titles(actions: &Value) -> Vec<String> {
    actions.as_array().unwrap().iter().map(|a| a["title"].as_str().unwrap().to_string()).collect()
}

fn action<'a>(actions: &'a Value, prefix: &str) -> &'a Value {
    actions.as_array().unwrap().iter().find(|a| a["title"].as_str().unwrap().starts_with(prefix)).unwrap()
}

#[test]
fn proofread_edit_ignore_and_persist() {
    let dir = std::env::temp_dir().join(format!("llm-proofread-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("claude");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$FAKE_PROMPT.args\"\ncat > \"$FAKE_PROMPT\"\ncat \"$FAKE_OUTPUT\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        dir.join("output.json"),
        json!({ "structured_output": { "notes": [
            { "quote": "Thé cats is", "note": "Agreement.", "replacement": "Thé cats are", "keep": true },
            { "quote": "nowhere to be found", "note": "Unplaced.", "replacement": "", "keep": true },
        ]}})
        .to_string(),
    )
    .unwrap();

    let mut c = Client::start(&dir);
    let init = c.request(
        "initialize",
        json!({
            "capabilities": { "window": { "workDoneProgress": true } },
            "rootUri": "file:///book",
            "initializationOptions": { "claudePath": fake.to_str().unwrap(), "severity": "Warning" },
        }),
    );
    assert_eq!(init["capabilities"]["positionEncoding"], "utf-16");
    c.notify("initialized", json!({}));
    let text = "= Intro\n😀 Thé cats is here.\n== Next\nMore.\n";
    c.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": URI, "languageId": "typst", "version": 1, "text": text } }),
    );

    // Code actions offer proofreading for the section under the cursor.
    let actions = c.request("textDocument/codeAction", json!({
        "textDocument": { "uri": URI }, "range": { "start": pos(1, 3), "end": pos(1, 3) }, "context": { "diagnostics": [] },
    }));
    assert!(titles(&actions).contains(&"Proofread section \"Intro\"".to_string()), "{actions}");
    let run = action(&actions, "Proofread section")["command"].clone();
    c.request("workspace/executeCommand", run.clone());
    let diags = c.diagnostics();
    assert_eq!(diags.len(), 2, "{diags:?}");
    // The emoji is two UTF-16 units, so the quote starts at character 3.
    assert_eq!(diags[0]["range"], json!({ "start": pos(1, 3), "end": pos(1, 14) }));
    assert_eq!(diags[0]["severity"], 2);
    assert_eq!(diags[1]["severity"], 1);
    assert_eq!(diags[1]["range"]["start"], pos(0, 0));
    assert!(diags[1]["message"].as_str().unwrap().starts_with("NO QUOTE MATCH"));
    c.until(|m| m["method"] == "$/progress" && m["params"]["value"]["kind"] == "end");

    // Typing before the note shifts it.
    c.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 2 },
            "contentChanges": [{ "range": { "start": pos(1, 0), "end": pos(1, 0) }, "text": "Oh. " }],
        }),
    );
    let diags = c.diagnostics();
    assert_eq!(diags[0]["range"]["start"], pos(1, 7));

    // The quick fix replaces the quote.
    let actions = c.request("textDocument/codeAction", json!({
        "textDocument": { "uri": URI }, "range": { "start": pos(1, 8), "end": pos(1, 8) }, "context": { "diagnostics": [] },
    }));
    let fix = action(&actions, "Replace with");
    assert_eq!(fix["edit"]["changes"][URI][0]["newText"], "Thé cats are");
    assert_eq!(fix["edit"]["changes"][URI][0]["range"], diags[0]["range"]);

    // Ignoring removes it, and the next run tells Claude and filters it out.
    c.request("workspace/executeCommand", action(&actions, "Ignore")["command"].clone());
    assert_eq!(c.diagnostics().len(), 1);
    c.request("workspace/executeCommand", run.clone());
    let diags = c.diagnostics();
    assert_eq!(diags.len(), 1, "ignored note came back: {diags:?}");
    let prompt = fs::read_to_string(dir.join("prompt.txt")).unwrap();
    assert!(prompt.contains("- \"Thé cats is\": Agreement."), "{prompt}");
    let args = fs::read_to_string(dir.join("prompt.txt.args")).unwrap();
    assert!(
        args.lines().any(|a| a == "--safe-mode") && args.contains("--system-prompt\nYou are a careful proofreader."),
        "{args}"
    );
    c.until(|m| m["method"] == "$/progress" && m["params"]["value"]["kind"] == "end");

    // Only the section under the cursor is sent. Whole-document runs aren't offered.
    let actions = c.request("textDocument/codeAction", json!({
        "textDocument": { "uri": URI }, "range": { "start": pos(3, 0), "end": pos(3, 0) }, "context": { "diagnostics": [] },
    }));
    assert!(!titles(&actions).iter().any(|t| t.contains("all sections")), "{actions}");
    c.request("workspace/executeCommand", action(&actions, "Proofread section \"Next\"")["command"].clone());
    // Progress is held until the client answers the create request, then sent in order.
    let progress =
        |kind: &'static str| move |m: &Value| m["method"] == "$/progress" && m["params"]["value"]["kind"] == kind;
    c.until(|m| m["method"] == "window/workDoneProgress/create");
    assert_eq!(c.until(progress("begin"))["params"]["value"]["title"], "Proofreading \"Next\"");
    c.until(progress("end"));
    let prompt = fs::read_to_string(dir.join("prompt.txt")).unwrap();
    assert!(prompt.contains("== Next") && !prompt.contains("= Intro"), "{prompt}");

    // Editing the quoted text forgets the ignored note.
    c.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": URI, "version": 3 },
            "contentChanges": [{ "range": { "start": pos(1, 11), "end": pos(1, 15) }, "text": "dogs" }],
        }),
    );
    c.diagnostics();
    c.request("workspace/executeCommand", run);
    c.until(|m| m["method"] == "$/progress" && m["params"]["value"]["kind"] == "end");
    let prompt = fs::read_to_string(dir.join("prompt.txt")).unwrap();
    assert!(!prompt.contains("already reviewed"), "{prompt}");

    c.request("shutdown", Value::Null);
    c.notify("exit", Value::Null);
    assert!(c.child.wait().unwrap().success());
    let saved = fs::read_dir(dir.join("state/llm-proofread")).unwrap().next().unwrap().unwrap().path();
    let saved: Value = serde_json::from_str(&fs::read_to_string(saved).unwrap()).unwrap();
    assert!(saved.get("checked").is_none());
    assert!(saved["docs"][URI]["notes"].as_array().is_some());

    // A restarted server restores the notes on open.
    let mut c = Client::start(&dir);
    c.request("initialize", json!({ "capabilities": {}, "rootUri": "file:///book" }));
    c.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": URI, "languageId": "typst", "version": 1,
        "text": "= Intro\nOh. 😀 Thé dogs is here.\n== Next\nMore.\n" } }),
    );
    assert!(!c.diagnostics().is_empty());
    let _ = c.child.kill();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn markdown_sections_and_prompt() {
    let dir = std::env::temp_dir().join(format!("llm-proofread-e2e-md-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("claude");
    fs::write(&fake, "#!/bin/sh\ncat > \"$FAKE_PROMPT\"\ncat \"$FAKE_OUTPUT\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        dir.join("output.json"),
        json!({ "structured_output": { "notes": [
            { "quote": "cats is here", "note": "Agreement.", "replacement": "cats are here", "keep": true },
        ] } })
        .to_string(),
    )
    .unwrap();

    let mut c = Client::start(&dir);
    c.request(
        "initialize",
        json!({
            "capabilities": {}, "rootUri": "file:///book",
            "initializationOptions": { "claudePath": fake.to_str().unwrap() },
        }),
    );
    let uri = "file:///book/README.md";
    let text = "# Intro\n\n```sh\n# not a heading\n```\nThe cats is here.\n## Next\nMore.\n";
    c.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri, "languageId": "markdown", "version": 1, "text": text } }),
    );
    let actions = c.request("textDocument/codeAction", json!({
        "textDocument": { "uri": uri }, "range": { "start": pos(5, 2), "end": pos(5, 2) }, "context": { "diagnostics": [] },
    }));
    assert!(titles(&actions).contains(&"Proofread section \"Intro\"".to_string()), "{actions}");
    c.request("workspace/executeCommand", action(&actions, "Proofread section")["command"].clone());
    let diags = c.diagnostics();
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0]["range"], json!({ "start": pos(5, 4), "end": pos(5, 16) }));
    let prompt = fs::read_to_string(dir.join("prompt.txt")).unwrap();
    assert!(prompt.contains("written in Markdown."), "{prompt}");
    assert!(prompt.ends_with("The cats is here.\n"), "{prompt}");
    let _ = c.child.kill();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn openai_compatible_provider() {
    let dir = std::env::temp_dir().join(format!("llm-proofread-e2e-openai-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("curl");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$FAKE_PROMPT.args\"\ncat > \"$FAKE_PROMPT\"\ncat \"$FAKE_OUTPUT\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let content = json!({ "notes": [
        { "quote": "cats is here", "note": "Agreement.", "replacement": "cats are here", "keep": true },
    ] });
    fs::write(
        dir.join("output.json"),
        json!({ "choices": [{ "message": { "role": "assistant", "content": content.to_string() }, "finish_reason": "stop" }] })
            .to_string(),
    )
    .unwrap();

    let mut c = Client::start(&dir);
    c.request("initialize", json!({
        "capabilities": {}, "rootUri": "file:///book",
        "initializationOptions": {
            "provider": "openai", "model": "llama3", "baseUrl": "http://localhost:1234/v1/", "apiKeyEnv": "TEST_API_KEY",
        },
    }));
    let uri = "file:///book/a.md";
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri, "languageId": "markdown", "version": 1, "text": "# A\nThe cats is here.\n" } }));
    let actions = c.request("textDocument/codeAction", json!({
        "textDocument": { "uri": uri }, "range": { "start": pos(1, 0), "end": pos(1, 0) }, "context": { "diagnostics": [] },
    }));
    c.request("workspace/executeCommand", action(&actions, "Proofread section")["command"].clone());
    let diags = c.diagnostics();
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0]["range"], json!({ "start": pos(1, 4), "end": pos(1, 16) }));

    // The key travels in the config on stdin, never in the arguments.
    let args = fs::read_to_string(dir.join("prompt.txt.args")).unwrap();
    assert!(!args.contains("sk-test") && args.contains("--config\n-"), "{args}");
    let config = fs::read_to_string(dir.join("prompt.txt")).unwrap();
    assert!(config.contains("url = \"http://localhost:1234/v1/chat/completions\"\n"), "{config}");
    assert!(config.contains("header = \"Authorization: Bearer sk-test\"\n"), "{config}");
    assert!(config.contains(r#"\"model\":\"llama3\""#) && config.contains("json_schema"), "{config}");
    let _ = c.child.kill();
    let _ = fs::remove_dir_all(&dir);
}
