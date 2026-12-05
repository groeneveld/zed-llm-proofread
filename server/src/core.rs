//! Editor-independent logic: finding sections, calling `claude -p` or an OpenAI-compatible API, locating quotes.
//! All offsets are byte offsets into UTF-8 text; conversion to LSP positions happens in main.rs.

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::thread;

/// Replaces Claude Code's default system prompt, which is about coding and costs thousands of tokens.
const SYSTEM_PROMPT: &str = "You are a careful proofreader. Answer only with the requested structured output.";

const PROMPT: &str ="You are proofreading one section of a book written in {MARKUP}.
Check the prose for grammar, spelling, punctuation, awkward or unclear phrasing,
and word repetition. Do not comment on content, argument, or citations. Be picky, but don't flag things that could go either way.

Work through the section paragraph by paragraph, in order, and check every sentence. Don't stop
after the first few problems: report every real problem you find, up to the last sentence.

For each problem, return:
- quote: an exact, verbatim substring of the section (5-12 words) that contains the problematic
  words themselves, not just the text before or after them. It must appear exactly once in the
  section. Copy it character for character.
- note: one sentence that states only the problem and a suggested fix. Don't mention words or
  phrases you checked and found fine.
- replacement: the quote rewritten with your fix applied, so it can replace the quote directly.
  It covers exactly the same span as the quote: no words or punctuation from before or after
  it. If the fix needs more of the sentence, make the quote longer instead.
  Use an empty string if there is no single mechanical fix.
- keep: true if this is a real problem. If while writing the note you conclude it is fine,
  set keep to false (such items are discarded).

Only report real problems; an empty list is fine. Do not include items you conclude are fine.
";

/// `ignored`: (quote, note) pairs the author has rejected before, so the model doesn't raise them again.
pub fn build_prompt(section_text: &str, format: Format, ignored: &[(String, String)]) -> String {
    let mut p = PROMPT.replace("{MARKUP}", format.markup());
    if !ignored.is_empty() {
        p.push_str(
            "\nThe author has already reviewed and rejected the points below. Do not raise them again,\n\
             not even reworded or with a different quote around the same words:\n",
        );
        for (quote, note) in ignored {
            p.push_str(&format!("- \"{quote}\": {note}\n"));
        }
    }
    p + "\nHere is the section:\n\n" + section_text
}

/// Also valid for OpenAI strict mode: every property required, no additional properties.
fn schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "notes": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "quote": { "type": "string" },
                        "note": { "type": "string" },
                        "replacement": { "type": "string" },
                        "keep": { "type": "boolean" },
                    },
                    "required": ["quote", "note", "replacement", "keep"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["notes"],
        "additionalProperties": false,
    })
}

/// The markup language of a document, which decides how sections are found and what the prompt says.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
    Typst,
    Markdown,
    Latex,
    AsciiDoc,
}

impl Format {
    /// Picks the format from the file extension. Anything unknown is treated as Typst.
    pub fn from_uri(uri: &str) -> Format {
        let name = uri.rsplit('/').next().unwrap_or(uri);
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
        match ext.as_str() {
            // Quarto and R Markdown use Markdown headings; their code chunks are ordinary fences.
            "md" | "markdown" | "mdx" | "mkd" | "mdown" | "qmd" | "rmd" => Format::Markdown,
            "tex" | "ltx" | "latex" => Format::Latex,
            "adoc" | "asciidoc" | "ad" | "asc" => Format::AsciiDoc,
            _ => Format::Typst,
        }
    }

    fn markup(self) -> &'static str {
        match self {
            Format::Typst => "Typst markup",
            Format::Markdown => "Markdown",
            Format::Latex => "LaTeX",
            Format::AsciiDoc => "AsciiDoc",
        }
    }
}

static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(=+) (.*?)\s*(<[^>]*>)?\s*$").unwrap());
// Function-call form: `#heading(level: 2, numbering: none)[Title] <label>`. Level defaults to 1.
static HEADING_CALL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#heading(?:\((.*?)\))?\[(.*)\]\s*(<[^>]*>)?\s*$").unwrap());
static LEVEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\blevel:\s*(\d+)").unwrap());
// Markdown ATX heading (`## Title ##`) and setext underline (`===` / `---`), matched per line.
static MD_ATX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ {0,3}(#{1,6})(?:[ \t]+(.*?))?(?:[ \t]+#+)?[ \t]*$").unwrap());
// AsciiDoc section title, `=` to `===` (or the Markdown-style `#` to `###`).
static ADOC_HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(={1,3}|#{1,3})[ \t]+(\S.*?)[ \t]*$").unwrap());
static MD_SETEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ {0,3}(=+|-+)[ \t]*$").unwrap());
// LaTeX sectioning command up to its opening brace: `\section*[short]{`. KOMA's \add* variants count too.
static TEX_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*\\(part|addpart|chapter|addchap|section|addsec|subsection)\*?[ \t]*(?:\[[^\]]*\])?\s*\{")
        .unwrap()
});

/// A level-1/2 section. `index` counts earlier sections with the same title, to tell duplicates apart.
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub title: String,
    pub index: usize,
    pub start: usize,
    pub end: usize,
}

/// Level-1/2 sections. For LaTeX that is \chapter and \section if the document has chapters,
/// otherwise \section and \subsection; \part always starts a new section. For AsciiDoc it is
/// `==` and `===`, and the level-0 `=` (document title, or a part in a book) also starts one.
pub fn sections(text: &str, format: Format) -> Vec<Section> {
    let mut starts = match format {
        Format::Typst => typst_starts(text),
        Format::Markdown => markdown_starts(text),
        Format::Latex => latex_starts(text),
        Format::AsciiDoc => asciidoc_starts(text),
    };
    starts.sort_by_key(|s| s.1);
    let mut seen: HashMap<&str, usize> = HashMap::new();
    starts
        .iter()
        .enumerate()
        .map(|(i, (title, start))| {
            let index = *seen.entry(title).and_modify(|n| *n += 1).or_insert(0);
            Section {
                title: title.clone(),
                index,
                start: *start,
                end: starts.get(i + 1).map_or(text.len(), |next| next.1),
            }
        })
        .collect()
}

fn typst_starts(text: &str) -> Vec<(String, usize)> {
    let mut starts = Vec::new();
    for c in HEADING.captures_iter(text) {
        if c[1].len() <= 2 {
            starts.push((c[2].to_string(), c.get(0).unwrap().start()));
        }
    }
    for c in HEADING_CALL.captures_iter(text) {
        let level =
            c.get(1).and_then(|args| LEVEL.captures(args.as_str())).and_then(|l| l[1].parse::<u32>().ok()).unwrap_or(1);
        if level <= 2 {
            starts.push((c[2].to_string(), c.get(0).unwrap().start()));
        }
    }
    starts
}

/// `#`/`##` and setext headings, skipping YAML front matter and fenced code blocks
/// (where `# comment` lines are common).
fn markdown_starts(text: &str) -> Vec<(String, usize)> {
    let mut starts = Vec::new();
    let mut front_matter = text.starts_with("---\n") || text.starts_with("---\r\n");
    let mut fence: Option<(char, usize)> = None;
    // A one-line paragraph that a setext underline on the next line would turn into a heading.
    let mut candidate: Option<(usize, &str)> = None;
    // Whether the next line could start a paragraph (after a blank line, heading or fence).
    let mut para_start = true;
    let mut pos = 0;
    for raw in text.split_inclusive('\n') {
        let start = pos;
        pos += raw.len();
        let line = raw.trim_end_matches(['\n', '\r']);
        if front_matter {
            if start > 0 && (line == "---" || line == "...") {
                front_matter = false;
            }
            continue;
        }
        let trimmed = line.trim_start_matches(' ');
        let indented = line.len() - trimmed.len() > 3;
        if !indented {
            if let Some(ch @ ('`' | '~')) = trimmed.chars().next() {
                let n = trimmed.len() - trimmed.trim_start_matches(ch).len();
                if n >= 3 {
                    match fence {
                        None => fence = Some((ch, n)),
                        Some((c, m)) if c == ch && n >= m && trimmed[n..].trim().is_empty() => fence = None,
                        Some(_) => {}
                    }
                    (candidate, para_start) = (None, true);
                    continue;
                }
            }
        }
        if fence.is_some() {
            continue;
        }
        if line.trim().is_empty() {
            (candidate, para_start) = (None, true);
            continue;
        }
        if !indented {
            if let Some(c) = MD_ATX.captures(line) {
                let title = c.get(2).map_or("", |t| t.as_str().trim());
                if c[1].len() <= 2 && !title.is_empty() {
                    starts.push((title.to_string(), start));
                }
                (candidate, para_start) = (None, true);
                continue;
            }
            // Setext headings are only ever level 1 or 2, so every one counts.
            if let Some((s, title)) = candidate.filter(|_| MD_SETEXT.is_match(line)) {
                starts.push((title.trim().to_string(), s));
                (candidate, para_start) = (None, true);
                continue;
            }
        }
        let list_or_quote = ["- ", "* ", "+ ", ">", "|"].iter().any(|p| trimmed.starts_with(p));
        candidate = (para_start && !indented && !list_or_quote).then_some((start, trimmed));
        para_start = false;
    }
    starts
}

/// Skips verbatim delimited blocks (listing, literal, comment, passthrough, fenced) and
/// headings marked `[discrete]`/`[float]`, which don't start sections.
fn asciidoc_starts(text: &str) -> Vec<(String, usize)> {
    let mut starts = Vec::new();
    let mut block: Option<&str> = None;
    let mut discrete = false;
    let mut pos = 0;
    for raw in text.split_inclusive('\n') {
        let start = pos;
        pos += raw.len();
        let line = raw.trim_end_matches(['\n', '\r']).trim_end();
        if let Some(delim) = block {
            if line == delim {
                block = None;
            }
            continue;
        }
        let verbatim = ['-', '.', '/', '+'].iter().any(|&c| line.len() >= 4 && line.chars().all(|x| x == c));
        if verbatim || line.starts_with("```") {
            block = Some(if verbatim { line } else { "```" });
            discrete = false;
            continue;
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if let Some(c) = ADOC_HEADING.captures(line) {
            if !discrete {
                starts.push((c[2].to_string(), start));
            }
        }
        discrete = line.starts_with("[discrete") || line.starts_with("[float");
    }
    starts
}

fn latex_starts(text: &str) -> Vec<(String, usize)> {
    let found: Vec<(&str, usize, String)> = TEX_HEADING
        .captures_iter(text)
        .map(|c| {
            let m = c.get(0).unwrap();
            let kind = c.get(1).unwrap().as_str();
            let kind = match kind {
                "addpart" => "part",
                "addchap" => "chapter",
                "addsec" => "section",
                k => k,
            };
            (kind, m.start() + (m.as_str().len() - m.as_str().trim_start().len()), braced(&text[m.end()..]))
        })
        .collect();
    let levels: &[&str] = if found.iter().any(|f| f.0 == "chapter") {
        &["part", "chapter", "section"]
    } else {
        &["part", "section", "subsection"]
    };
    found.into_iter().filter(|f| levels.contains(&f.0)).map(|(_, start, title)| (title, start)).collect()
}

/// The text up to the brace that closes an already opened `{`, with whitespace collapsed.
fn braced(rest: &str) -> String {
    let mut depth = 1;
    let mut escaped = false;
    let mut end = rest.len();
    for (i, ch) in rest.char_indices() {
        match ch {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
    }
    rest[..end].split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn section_at(text: &str, format: Format, offset: usize) -> Option<Section> {
    sections(text, format).into_iter().rev().find(|s| s.start <= offset)
}

pub fn hash(text: &str, salt: &str) -> String {
    let mut h = sha1_smol::Sha1::new();
    h.update(salt.as_bytes());
    h.update(b"\0");
    h.update(text.as_bytes());
    h.digest().to_string()
}

/// GUI-launched editors may not inherit the shell PATH, so look in the usual places.
pub fn resolve_claude(configured: &str) -> String {
    if !configured.is_empty() {
        return configured.to_string();
    }
    let home = std::env::var("HOME").unwrap_or_default();
    for p in [format!("{home}/.local/bin/claude"), "/opt/homebrew/bin/claude".into(), "/usr/local/bin/claude".into()] {
        if Path::new(&p).exists() {
            return p;
        }
    }
    "claude".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawNote {
    pub quote: String,
    pub note: String,
    #[serde(default)]
    pub replacement: String,
    #[serde(default = "yes")]
    pub keep: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Output {
    notes: Vec<RawNote>,
}

#[derive(Debug)]
pub struct AskError {
    pub message: String,
}

impl AskError {
    fn new(message: String) -> Self {
        AskError { message }
    }
}

/// Which backend answers the prompt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Provider {
    /// `claude -p`, using whatever login or provider the user's Claude Code is set up with.
    Claude,
    /// Any OpenAI-compatible `/chat/completions` endpoint (Ollama, LM Studio, OpenRouter, OpenAI, ...), via `curl`.
    OpenAi,
}

#[derive(Clone)]
pub struct AskOptions {
    pub provider: Provider,
    /// Empty means the provider's default: `sonnet` for Claude. OpenAI-compatible endpoints need one.
    pub model: String,
    pub claude_path: String,
    /// The OpenAI-compatible API root, such as `http://localhost:11434/v1`.
    pub base_url: String,
    /// The name of the environment variable that holds the API key. Empty sends no key.
    pub api_key_env: String,
}

/// Lets another thread kill the running `claude` process.
#[derive(Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Proofreads one section and returns its notes. Blocks; call it from a worker thread.
pub fn ask(
    section_text: &str,
    format: Format,
    opts: &AskOptions,
    ignored: &[(String, String)],
    cancel: &Cancel,
) -> Result<Vec<RawNote>, AskError> {
    let prompt = build_prompt(section_text, format, ignored);
    match opts.provider {
        Provider::Claude => ask_claude(prompt, opts, cancel),
        Provider::OpenAi => ask_openai(prompt, opts, cancel),
    }
}

fn ask_claude(prompt: String, opts: &AskOptions, cancel: &Cancel) -> Result<Vec<RawNote>, AskError> {
    let program = resolve_claude(&opts.claude_path);
    let model = if opts.model.is_empty() { "sonnet" } else { &opts.model };
    let mut cmd = Command::new(&program);
    cmd.args(["-p", "--model", model, "--output-format", "json", "--json-schema", &schema().to_string()])
        .args(["--tools", "", "--no-session-persistence"])
        // Keep the call cheap and unaffected by the user's Claude Code setup: --safe-mode drops CLAUDE.md,
        // skills, plugins, hooks and MCP servers (but keeps settings, so auth and provider env still work),
        // and a short system prompt replaces the default coding-agent one. ~5.5k → ~1.1k input tokens.
        .args(["--safe-mode", "--system-prompt", SYSTEM_PROMPT]);
    let out = run(cmd, &program, prompt, cancel)?;
    parse_output(&out).map_err(|e| AskError::new(format!("Could not parse claude output: {e}")))
}

fn ask_openai(prompt: String, opts: &AskOptions, cancel: &Cancel) -> Result<Vec<RawNote>, AskError> {
    if opts.model.is_empty() {
        return Err(AskError::new(
            "Set \"model\" in the llm-proofread settings to use an OpenAI-compatible provider.".into(),
        ));
    }
    let key = match opts.api_key_env.as_str() {
        "" => None,
        var => Some(std::env::var(var).ok().filter(|k| !k.trim().is_empty()).ok_or_else(|| {
            AskError::new(format!("The environment variable {var} (apiKeyEnv) is not set for the language server."))
        })?),
    };
    let url = format!("{}/chat/completions", opts.base_url.trim_end_matches('/'));
    let config = curl_config(&url, key.as_deref(), &chat_request(&prompt, &opts.model));
    let mut cmd = Command::new("curl");
    cmd.args(["--silent", "--show-error", "--connect-timeout", "10", "--config", "-"]);
    let out = run(cmd, "curl", config, cancel)?;
    parse_chat_response(&out).map_err(|e| AskError::new(format!("{url}: {e}")))
}

fn chat_request(prompt: &str, model: &str) -> Value {
    serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": SYSTEM_PROMPT },
            { "role": "user", "content": prompt },
        ],
        "response_format": {
            "type": "json_schema",
            "json_schema": { "name": "proofreading_notes", "strict": true, "schema": schema() },
        },
        "stream": false,
    })
}

/// The whole request as a curl config file, passed on stdin so the API key never shows up in
/// the process list.
fn curl_config(url: &str, key: Option<&str>, body: &Value) -> String {
    fn quote(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r"))
    }
    let mut c = format!("url = {}\nheader = \"Content-Type: application/json\"\n", quote(url));
    if let Some(key) = key {
        c += &format!("header = {}\n", quote(&format!("Authorization: Bearer {}", key.trim())));
    }
    c + &format!("data-binary = {}\n", quote(&body.to_string()))
}

/// Runs `cmd` with `input` on stdin and returns its stdout. `cancel` can kill it meanwhile.
fn run(mut cmd: Command, name: &str, input: String, cancel: &Cancel) -> Result<String, AskError> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AskError::new(format!("could not run {name}: {e}")))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    {
        let mut slot = cancel.child.lock().unwrap();
        if cancel.is_cancelled() {
            let _ = child.kill();
        }
        *slot = Some(child);
    }

    let writer = thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    let mut out = Vec::new();
    let _ = stdout.read_to_end(&mut out);
    let _ = writer.join();
    let err = err_reader.join().unwrap_or_default();
    let child = cancel.child.lock().unwrap().take();
    let status = child.map(|mut c| c.wait());
    if cancel.is_cancelled() {
        return Err(AskError::new("cancelled".into()));
    }

    let out = String::from_utf8_lossy(&out).into_owned();
    match status {
        Some(Ok(s)) if s.success() => Ok(out),
        Some(Ok(s)) => {
            let code = s.code().map_or("a signal".to_string(), |c| c.to_string());
            let detail = if err.trim().is_empty() { out.trim() } else { err.trim() };
            Err(AskError::new(format!("{name} exited with {code}: {detail}")))
        }
        Some(Err(e)) => Err(AskError::new(format!("waiting for {name} failed: {e}"))),
        None => Err(AskError::new(format!("{name} process went missing"))),
    }
}

/// Reads `structured_output` (falling back to parsing `result`), dropping retracted items
/// and "fixes" that change nothing.
pub fn parse_output(out: &str) -> Result<Vec<RawNote>, String> {
    let v: Value = serde_json::from_str(out).map_err(|e| e.to_string())?;
    let data: Output = match v.get("structured_output") {
        Some(s) if !s.is_null() => serde_json::from_value(s.clone()).map_err(|e| e.to_string())?,
        _ => parse_notes(v.get("result").and_then(Value::as_str).ok_or("no structured_output or result")?)?,
    };
    Ok(real_notes(data))
}

/// Reads an OpenAI-style chat completion, or the error an OpenAI-compatible server sent instead.
pub fn parse_chat_response(out: &str) -> Result<Vec<RawNote>, String> {
    let v: Value = serde_json::from_str(out).map_err(|_| {
        let start: String = out.trim().chars().take(200).collect();
        format!("unexpected response: {start}")
    })?;
    if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
        return Err(e.get("message").and_then(Value::as_str).map_or_else(|| e.to_string(), String::from));
    }
    let choice = &v["choices"][0];
    let message = &choice["message"];
    if let Some(r) = message["refusal"].as_str() {
        return Err(format!("the model refused: {r}"));
    }
    let content = message["content"].as_str().ok_or("the response has no message content")?;
    match parse_notes(content) {
        Ok(data) => Ok(real_notes(data)),
        Err(_) if choice["finish_reason"] == "length" => Err("the answer was cut off (finish_reason: length)".into()),
        Err(e) => Err(format!("could not parse the model's answer ({e})")),
    }
}

/// Parses `{"notes": [...]}` from model text, tolerating code fences or prose around it, which
/// models without real structured output tend to add.
fn parse_notes(text: &str) -> Result<Output, String> {
    let json = match (text.find('{'), text.rfind('}')) {
        (Some(a), Some(b)) if a < b => &text[a..=b],
        _ => text,
    };
    serde_json::from_str(json).map_err(|e| e.to_string())
}

fn real_notes(data: Output) -> Vec<RawNote> {
    data.notes.into_iter().filter(|n| n.keep && n.replacement.trim() != n.quote.trim()).collect()
}

/// Start offsets of every (possibly overlapping) occurrence of `needle` in `hay`.
fn occurrences<'a>(hay: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    let step = needle.chars().next().map_or(1, char::len_utf8);
    let mut pos = 0;
    std::iter::from_fn(move || {
        if needle.is_empty() || pos > hay.len() {
            return None;
        }
        let i = pos + hay[pos..].find(needle)?;
        pos = i + step;
        Some(i)
    })
}

/// Offset of `quote` in text[start, end) if it occurs exactly once there.
pub fn locate_unique(text: &str, quote: &str, start: usize, end: usize) -> Option<usize> {
    let region = text.get(start..end)?;
    let mut found = occurrences(region, quote);
    let i = found.next()?;
    if found.next().is_some() {
        return None;
    }
    Some(start + i)
}

/// Offset of the occurrence of `quote` nearest to `hint` (the earlier one on ties).
pub fn locate_nearest(text: &str, quote: &str, hint: usize) -> Option<usize> {
    occurrences(text, quote).min_by_key(|i| i.abs_diff(hint))
}

/// Widen the quote at text[start, end) when `replacement` spills past it, so replacing the
/// range doesn't duplicate words. The model sometimes quotes part of a sentence but rewrites
/// more of it: quote "it were going", replacement "it were going to rain." with " to rain."
/// after the quote. The range grows by the longest run of text right after (and before) the
/// quote that the replacement ends (starts) with, without crossing `lo`/`hi`, a blank line,
/// or the middle of a word.
pub fn widen(text: &str, start: usize, end: usize, replacement: &str, lo: usize, hi: usize) -> (usize, usize) {
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let hi = text[end..hi].find("\n\n").map_or(hi, |i| end + i);
    let after = &text[end..hi];
    let new_end = after
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take_while(|&k| k <= replacement.len())
        .filter(|&k| replacement.ends_with(&after[..k]))
        .filter(|&k| !(word(after[..k].chars().next_back()) && word(after[k..].chars().next())))
        .last()
        .map_or(end, |k| end + k);
    let lo = text[lo..start].rfind("\n\n").map_or(lo, |i| lo + i + 2);
    let before = &text[lo..start];
    let new_start = before
        .char_indices()
        .map(|(i, _)| i)
        .filter(|&i| before.len() - i <= replacement.len())
        .filter(|&i| replacement.starts_with(&before[i..]))
        .find(|&i| !(word(before[i..].chars().next()) && word(before[..i].chars().next_back())))
        .map_or(start, |i| lo + i);
    (new_start, new_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sections() {
        let text = "= A\ntext\n== B <lbl>\nmore\n=== C\n#heading(level: 2)[A]\nx\n#heading[D]\n= A\n";
        let s: Vec<_> = sections(text, Format::Typst).into_iter().map(|s| (s.title, s.index, s.start)).collect();
        assert_eq!(
            s,
            vec![("A".into(), 0, 0), ("B".into(), 0, 9), ("A".into(), 1, 31), ("D".into(), 0, 55), ("A".into(), 2, 67),]
        );
        assert_eq!(sections(text, Format::Typst).last().unwrap().end, text.len());
        assert!(sections("#heading(level: 3)[X]\n", Format::Typst).is_empty());
        assert_eq!(section_at(text, Format::Typst, 12).unwrap().title, "B");
        assert_eq!(section_at("intro\n= A\n", Format::Typst, 2), None);
    }

    fn titles(text: &str, format: Format) -> Vec<(String, usize)> {
        sections(text, format).into_iter().map(|s| (s.title, s.start)).collect()
    }

    #[test]
    fn markdown_sections() {
        let text = "---\ntitle: x\n# not a heading\n---\n# A #\ntext\n### C\n```sh\n# comment\n```\n## B\n\
                    Setext\n===\npara\nline two\n---\n- item\n---\n    # code\n#tag\n";
        let t = titles(text, Format::Markdown);
        let at = |s: &str| text.find(s).unwrap();
        assert_eq!(t, vec![("A".into(), at("# A")), ("B".into(), at("## B")), ("Setext".into(), at("Setext"))]);
        assert_eq!(titles("Title\r\n---\r\nx\r\n", Format::Markdown), vec![("Title".into(), 0)]);
    }

    #[test]
    fn latex_sections() {
        let text = "\\documentclass{article}\n\\section{Intro}\nx\n  \\subsection*[s]{The {\\em big}\n  one}\n\
                    % \\section{Commented}\n\\subsubsection{Deep}\n\\section{A \\{b\\}}\n";
        let t = titles(text, Format::Latex);
        let at = |s: &str| text.find(s).unwrap();
        assert_eq!(
            t,
            vec![
                ("Intro".into(), at("\\section{Intro}")),
                ("The {\\em big} one".into(), at("\\subsection")),
                ("A \\{b\\}".into(), at("\\section{A")),
            ]
        );
        // With chapters, chapters and sections are the levels and subsections don't split.
        let book = "\\part{P}\n\\chapter{C}\n\\section{S}\n\\subsection{T}\n\\addsec{K}\n";
        let names: Vec<_> = titles(book, Format::Latex).into_iter().map(|t| t.0).collect();
        assert_eq!(names, ["P", "C", "S", "K"]);
    }

    #[test]
    fn asciidoc_sections() {
        let text = "= Book\n:toc:\npreamble\n== One\nx\n----\n== not a heading\n----\n=== Two\n==== Deep\n\
                    [discrete]\n== Floating\n////\n== commented\n////\n## Three\n==Nospace\n";
        let t = titles(text, Format::AsciiDoc);
        let at = |s: &str| text.find(s).unwrap();
        assert_eq!(
            t,
            vec![
                ("Book".into(), 0),
                ("One".into(), at("== One")),
                ("Two".into(), at("=== Two")),
                ("Three".into(), at("## Three")),
            ]
        );
    }

    #[test]
    fn formats_from_uri() {
        assert_eq!(Format::from_uri("file:///a/b.Rmd"), Format::Markdown);
        assert_eq!(Format::from_uri("file:///a/b.qmd"), Format::Markdown);
        assert_eq!(Format::from_uri("file:///a/b.adoc"), Format::AsciiDoc);
        assert_eq!(Format::from_uri("file:///a/b.md"), Format::Markdown);
        assert_eq!(Format::from_uri("file:///a/b.TEX"), Format::Latex);
        assert_eq!(Format::from_uri("file:///a/b.typ"), Format::Typst);
        assert_eq!(Format::from_uri("file:///a.md/b"), Format::Typst);
        assert!(build_prompt("x", Format::Latex, &[]).contains("written in LaTeX."));
    }

    #[test]
    fn crlf_headings() {
        let s = sections("= A\r\ntext\r\n== B\r\n", Format::Typst);
        assert_eq!(s.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["A", "B"]);
    }

    #[test]
    fn locates_quotes() {
        let text = "café one, café two";
        assert_eq!(locate_unique(text, "one", 0, text.len()), Some(6));
        assert_eq!(locate_unique(text, "café", 0, text.len()), None);
        assert_eq!(locate_unique(text, "café", 6, text.len()), Some(11));
        assert_eq!(locate_unique("aaa", "aa", 0, 3), None); // overlapping counts twice
        assert_eq!(locate_unique(text, "", 0, text.len()), None);
        assert_eq!(locate_nearest(text, "café", 9), Some(11));
        assert_eq!(locate_nearest(text, "café", 2), Some(0));
        assert_eq!(locate_nearest(text, "nope", 2), None);
    }

    #[test]
    fn widens_quotes() {
        let w = |text: &str, quote: &str, repl: &str| {
            let s = text.find(quote).unwrap();
            let (a, b) = widen(text, s, s + quote.len(), repl, 0, text.len());
            text[a..b].to_string()
        };
        let t = "Yesterday it were going to rain. Then it didn't.";
        assert_eq!(w(t, "it were going", "it was going to rain."), "it were going to rain.");
        assert_eq!(w(t, "were going", "Yesterday it was going"), "Yesterday it were going");
        assert_eq!(w(t, "were going", "was going"), "were going");
        assert_eq!(w("the end. Next", "the end", "the end."), "the end.");
        assert_eq!(w("the cat sat on", "the cat sa", "the cat sat"), "the cat sat");
        // Not into the middle of a word, nor across a blank line.
        assert_eq!(w("teh other", "teh", "the o"), "teh");
        assert_eq!(w("a b\n\nc", "a b", "a b\n\nc"), "a b");
    }

    #[test]
    fn parses_output() {
        let out = r#"{"structured_output":{"notes":[
            {"quote":"a b","note":"n","replacement":"a c","keep":true},
            {"quote":"x","note":"n","replacement":"x","keep":true},
            {"quote":"y","note":"n","replacement":"z","keep":false}]}}"#;
        let notes = parse_output(out).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].replacement, "a c");
        let fallback =
            r#"{"result":"{\"notes\":[{\"quote\":\"q\",\"note\":\"n\",\"replacement\":\"\",\"keep\":true}]}"}"#;
        assert_eq!(parse_output(fallback).unwrap().len(), 1);
    }

    #[test]
    fn parses_chat_responses() {
        let chat = |content: &str, finish: &str| {
            serde_json::json!({ "choices": [{ "message": { "content": content }, "finish_reason": finish }] })
                .to_string()
        };
        let fenced = "Here you go:\n```json\n{\"notes\":[{\"quote\":\"a b\",\"note\":\"n\",\"replacement\":\"a c\",\"keep\":true}]}\n```";
        assert_eq!(parse_chat_response(&chat(fenced, "stop")).unwrap()[0].replacement, "a c");
        assert_eq!(parse_chat_response(&chat("{\"notes\":[]}", "stop")).unwrap().len(), 0);
        assert!(parse_chat_response(&chat("{\"notes\":[{\"quo", "length")).unwrap_err().contains("cut off"));
        let err = r#"{"error":{"message":"model \"x\" not found","type":"api_error"}}"#;
        assert_eq!(parse_chat_response(err).unwrap_err(), "model \"x\" not found");
        assert!(parse_chat_response("<html>502</html>").unwrap_err().contains("<html>502"));
    }

    #[test]
    fn curl_config_escapes() {
        let body = chat_request("say \"hi\"\\ now\n", "m");
        let c = curl_config("http://h/v1/chat/completions", Some("sk-1\n"), &body);
        let lines: Vec<_> = c.lines().collect();
        assert_eq!(lines.len(), 4, "{c}");
        assert_eq!(lines[2], "header = \"Authorization: Bearer sk-1\"");
        // Undoing curl's escaping gives back the JSON body exactly.
        let data = lines[3].strip_prefix("data-binary = \"").unwrap().strip_suffix('"').unwrap();
        let unescaped = data.replace("\\\\", "\u{0}").replace("\\\"", "\"").replace('\u{0}', "\\");
        assert_eq!(serde_json::from_str::<Value>(&unescaped).unwrap(), body);
    }

    #[test]
    fn prompt_lists_ignored() {
        let p = build_prompt("body", Format::Typst, &[("q".into(), "n".into())]);
        assert!(p.contains("- \"q\": n\n\nHere is the section:\n\nbody"));
    }
}
