//! Zed extension for Colibri: starts the language server (`colibri lsp`) and passes the
//! user's settings to it. Highlighting and the outline come from the tree-sitter grammar and
//! the queries in `languages/colibri`.

use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Result};

/// The name of the language server in `extension.toml`, and the key in Zed's `lsp` settings.
const SERVER_NAME: &str = "colibri";

/// What a missing `colibri` binary looks like to the user.
const NOT_FOUND: &str = "the `colibri` command was not found on your PATH. Install Colibri \
(https://github.com/jalatodeguerra/Colibri/blob/main/guide/install.md), or set \
`lsp.colibri.binary.path` in your Zed settings to the full path of the `colibri` binary.";

struct ColibriExtension;

impl ColibriExtension {
    /// The settings under `lsp.colibri`; missing or unreadable settings count as empty.
    fn settings(worktree: &zed::Worktree) -> LspSettings {
        LspSettings::for_worktree(SERVER_NAME, worktree).unwrap_or_default()
    }
}

impl zed::Extension for ColibriExtension {
    fn new() -> Self {
        ColibriExtension
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let binary = Self::settings(worktree).binary;

        let command = match binary.as_ref().and_then(|b| b.path.clone()) {
            Some(path) => path,
            None => worktree
                .which("colibri")
                .ok_or_else(|| NOT_FOUND.to_string())?,
        };
        let args = binary
            .as_ref()
            .and_then(|b| b.arguments.clone())
            .unwrap_or_else(|| vec!["lsp".to_string()]);
        // The environment of the project, plus the variables from the settings.
        let mut env = worktree.shell_env();
        if let Some(extra) = binary.and_then(|b| b.env) {
            env.extend(extra);
        }

        Ok(zed::Command { command, args, env })
    }

    fn language_server_initialization_options(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<zed::serde_json::Value>> {
        Ok(Self::settings(worktree).initialization_options)
    }
}

zed::register_extension!(ColibriExtension);
