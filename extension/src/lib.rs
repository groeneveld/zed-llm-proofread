// Zed glue: starts the `llm-proofread-lsp` binary for Typst, Markdown (incl. MDX, Quarto, R Markdown),
// LaTeX and AsciiDoc files and passes it
// the user's `lsp.llm-proofread.settings`. All proofreading logic lives in the server.

use zed_extension_api::{self as zed, serde_json, settings::LspSettings, LanguageServerId, Result};

const SERVER: &str = "llm-proofread";
const BINARY: &str = "llm-proofread-lsp";

struct LlmProofread;

impl zed::Extension for LlmProofread {
    fn new() -> Self {
        LlmProofread
    }

    fn language_server_command(&mut self, _id: &LanguageServerId, worktree: &zed::Worktree) -> Result<zed::Command> {
        let binary = LspSettings::for_worktree(SERVER, worktree).ok().and_then(|s| s.binary);
        let command =
            binary.as_ref().and_then(|b| b.path.clone()).or_else(|| worktree.which(BINARY)).ok_or_else(|| {
                format!(
                    "{BINARY} not found on PATH. Install it with `cargo install --path server --root ~/.local`, \
                         or set lsp.{SERVER}.binary.path in your Zed settings."
                )
            })?;
        let mut env = worktree.shell_env();
        if let Some(extra) = binary.as_ref().and_then(|b| b.env.clone()) {
            env.extend(extra);
        }
        Ok(zed::Command { command, args: binary.and_then(|b| b.arguments).unwrap_or_default(), env })
    }

    fn language_server_initialization_options(
        &mut self,
        _id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        Ok(LspSettings::for_worktree(SERVER, worktree).ok().and_then(|s| s.settings))
    }

    fn language_server_workspace_configuration(
        &mut self,
        _id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        Ok(LspSettings::for_worktree(SERVER, worktree).ok().and_then(|s| s.settings))
    }
}

zed::register_extension!(LlmProofread);
