# LLM Proofread for Zed

Proofreads level-1/2 sections of Typst (`.typ`), Markdown (`.md`, `.mdx`, `.qmd`, `.Rmd`), LaTeX (`.tex`) and
AsciiDoc (`.adoc`) documents with `claude -p` (or any OpenAI-compatible API) and shows the
results as diagnostics with quick fixes. It's a port of a VS Code extension, Claude Proofread.
No Node needed.

- `server/` is the language server (`llm-proofread-lsp`), a native Rust binary. All the logic lives here.
- `extension/` is the Zed extension (Rust → WASM). Its only job is to start the server for these file types.

## Requirements

- [Rust](https://rustup.rs) (to build the server, and for Zed to build the extension).
- Either [Claude Code](https://claude.com/claude-code) (`claude` on your `PATH`, logged in), or `curl`
  and an OpenAI-compatible API (see [Providers](#providers)).

## Install

The extension isn't in Zed's extension registry, so it's installed as a dev extension.

1. Clone this repository, then build and install the server somewhere on your shell `PATH`:

   ```sh
   git clone https://github.com/groeneveld/zed-llm-proofread
   cd zed-llm-proofread
   cargo install --path server --root ~/.local     # → ~/.local/bin/llm-proofread-lsp
   ```

2. In Zed, run `zed: install dev extension` and pick the `extension/` folder.
   Zed needs Rust installed via rustup (it adds the `wasm32-wasip2` target itself).

3. Open one of those files. MDX, Quarto, R Markdown, LaTeX and AsciiDoc need the Zed extension
   that provides the language (`mdx`, `quarto`, `r`, a LaTeX extension, `asciidoc`).
   The server runs next to the usual language server (tinymist, texlab, …). Check `zed: open log` if it doesn't start.

## Use

Everything is in the code-actions menu (`cmd-.`, or the lightbulb):

| Action | Where |
|---|---|
| Proofread section "…" | Cursor anywhere in a level-1/2 section, except on a note |
| Proofread selection | With text selected |
| Cancel proofreading | While a run is going (the progress item in the status bar can also be cancelled) |
| Replace with "…" / Dismiss / Ignore (don't flag again) | On a note |
| Clear proofreading notes / Forget ignored notes in this file | On a note or a section heading line, when there are any |

What counts as a section:

- **Typst:** `=` and `==` headings, and `#heading[…]` with level 1 or 2.
- **Markdown:** `#` and `##` headings, and setext (`===`/`---` underlined) headings. Fenced code
  blocks (including Quarto/R Markdown code chunks) and YAML front matter are skipped.
- **LaTeX:** `\chapter` and `\section` if the file has chapters, otherwise `\section` and
  `\subsection`. `\part` always starts a section, and KOMA's `\addchap`/`\addsec` count too.
  Only commands at the start of a line count, so commented-out ones are ignored.
- **AsciiDoc:** `==` and `===` (or `##`/`###`) section titles. The `=` document title, or a part
  in a book, also starts a section, so the preamble can be proofread. Listing, literal, comment
  and passthrough blocks are skipped, and so are `[discrete]` headings.

Notes are anchored by their quoted text. They follow your edits and disappear when you change
the flagged words. A note whose quote couldn't be found in the section is shown as a red error
on the section heading. It stays there until that section is proofread again.

## Settings

In Zed's `settings.json`:

```json
"lsp": {
  "llm-proofread": {
    "settings": {
      "provider": "claude",       // claude | openai (any OpenAI-compatible API)
      "model": "",                // claude: passed to --model, default sonnet; openai: required
      "claudePath": "",           // empty: ~/.local/bin, /opt/homebrew/bin, /usr/local/bin, then PATH
      "baseUrl": "http://localhost:11434/v1",  // openai only; the default is Ollama
      "apiKeyEnv": "",            // openai only: the NAME of the env var holding the API key
      "severity": "Warning"       // placed notes: Warning | Information | Hint | Error
    },
    "binary": { "path": "/custom/path/llm-proofread-lsp" }   // optional
  }
}
```

### Providers

**`claude`** (the default) runs `claude -p` in safe mode with a minimal system prompt, so your
CLAUDE.md files, hooks, plugins and MCP servers are not loaded and don't cost tokens. It uses
whatever login Claude Code has. For an API key, Bedrock, Vertex or a gateway, set Claude Code's
usual variables (`ANTHROPIC_API_KEY`, `CLAUDE_CODE_USE_BEDROCK`, `ANTHROPIC_BASE_URL`, …) in your
shell, in `~/.claude/settings.json`, or in `binary.env` (see below).

**`openai`** sends the prompt to `<baseUrl>/chat/completions` with `curl` and asks for JSON
matching a schema (`response_format: json_schema`). This works with local servers and hosted APIs:

| Server | `baseUrl` | `apiKeyEnv` |
|---|---|---|
| Ollama | `http://localhost:11434/v1` | |
| LM Studio | `http://localhost:1234/v1` | |
| llama.cpp `llama-server` | `http://localhost:8080/v1` | |
| OpenRouter | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| OpenAI | `https://api.openai.com/v1` | `OPENAI_API_KEY` |

The API key is read from the environment variable named by `apiKeyEnv`, so it never has to be
in `settings.json`. The server gets your login shell's environment, and you can add variables
with `"binary": { "env": { "OPENROUTER_API_KEY": "…" } }`. The key is passed to `curl` on stdin,
not on the command line. Small local models follow the instructions less well than Claude. Expect
more notes whose quote can't be found, which are shown on the section heading.

To turn it off for one language without uninstalling it, use for example
`"languages": { "Markdown": { "language_servers": ["!llm-proofread", "..."] } }`.

## Privacy

Proofreading sends the text of the section (or selection) to the configured provider: Anthropic,
or whichever provider Claude Code is set up to use, or the `baseUrl` server. Nothing is sent until
you pick a proofread action.

Settings can also come from a project's `.zed/settings.json`. Only open projects you trust: a
project could point `claudePath` at another program, or `baseUrl` and `apiKeyEnv` at another
server and key.

## State

Notes and ignored notes are saved per workspace in
`~/.local/state/llm-proofread/<hash>.json` (or `$XDG_STATE_HOME`). State from the VS Code
extension is not migrated.

## Develop

```sh
cd server && cargo test     # unit tests + an end-to-end LSP test using a fake claude script
```

After changing the server, re-run the `cargo install` above and restart the server in Zed
(`editor: restart language server`). After changing the extension, reinstall it as a dev extension.
CI runs `cargo fmt --check`, `cargo clippy -- -D warnings` and the tests for both crates.

## License

[MIT](LICENSE)
