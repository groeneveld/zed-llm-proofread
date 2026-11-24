# CLAUDE.md

A Zed port of the VS Code "Claude Proofread" extension (`../vscode-llm-proofread`, if it is checked out next to this repo). It proofreads level-1/2
sections of Typst, Markdown (and MDX, Quarto, R Markdown), LaTeX and AsciiDoc documents by shelling out to `claude -p` (or `curl` to an OpenAI-compatible API, with `provider: "openai"`) and shows the results as LSP diagnostics with code actions.

## Layout

- `server/` is the `llm-proofread-lsp` binary. All the logic lives here. Dependencies: `regex`, `serde`, `serde_json`, `sha1_smol`.
  - `core.rs` is editor-independent: section detection (per `Format`, picked from the file extension; unknown means Typst), the prompt and JSON schema, running `claude` or `curl` (`ask` dispatches on `Provider`; both go through `run`, so `Cancel` kills either), hashing, and quote location. It mirrors `core.js`.
  - `lsp.rs` is the Content-Length framed JSON-RPC over stdio, hand-rolled with no LSP crate.
  - `main.rs` holds the server state, document sync, diagnostics, code actions, commands, jobs, and persistence. It mirrors `extension.js`.
- `extension/` is the Zed extension (`zed_extension_api` 0.7, `wasm32-wasip2`). It finds the binary through `lsp.llm-proofread.binary.path` or `PATH`, and passes `lsp.llm-proofread.settings` as both the initialization options and the workspace configuration.

## Testing

`cd server && cargo test`. Code is formatted with `cargo fmt` (120 columns, see `rustfmt.toml`) and must pass `cargo clippy --all-targets -- -D warnings`; CI (`.github/workflows/ci.yml`) checks both crates. `tests/e2e.rs` runs the real binary over stdio with fake `claude` and `curl` shell scripts (the test dir is first on `PATH`), which record stdin in `$FAKE_PROMPT`, their arguments in `$FAKE_PROMPT.args`, and print `$FAKE_OUTPUT`.

If present, a local Stop hook (`.claude/hooks/rebuild.sh`, set up in the gitignored `.claude/settings.local.json`) builds the release binary and installs it to `~/.local/bin` at the end of every turn, so don't install it by hand. The user only needs to restart the language server in Zed.

To debug the protocol, `touch ~/.local/state/llm-proofread/trace.log` and restart the server: every message in (`<-`) and out (`->`) is appended to it. Delete the file to turn tracing off.

## Design points

- **Offsets are UTF-8 byte offsets** internally. LSP positions are converted at the boundary. UTF-8 position encoding is negotiated if the client offers it, otherwise UTF-16 is used.
- **Threading:** one main thread owns all state and does every stdout write. A reader thread and the `claude` worker threads send `Event`s to it over a channel. Only one job runs at a time. `Cancel` kills the child process.
- **Anchoring:** notes and ignored notes are anchored by quote text the same way as in the VS Code version. On each change, anchors after the edit are shifted, then `relocate` re-finds the quote nearest the old offset. Unplaced notes have `offset: None`.
- **No command palette:** an LSP has no commands of its own in Zed, so every action is a code action. The actions that start a run, clear notes or cancel are `workspace/executeCommand` commands (`llmProofread.*`).
- **State:** saved per workspace root to `$XDG_STATE_HOME` (or `~/.local/state`) as `llm-proofread/<hash>.json`. Saves are debounced and written when the server has been idle for 500 ms, and on shutdown.
- **Claude call isolation:** `claude -p` gets `--safe-mode` and a short `--system-prompt`, which cuts input from ~5.5k to ~1.1k tokens. Don't use `--bare` (it ignores OAuth logins) or `--setting-sources ""` (it drops the `env` block in the user's settings, where Bedrock and gateway config lives).
- **OpenAI-compatible calls** go through `curl --config -`: URL, headers and body are written as a curl config on stdin, so the API key never appears in argv and older curls work. The key comes from the env var named by `apiKeyEnv`.
