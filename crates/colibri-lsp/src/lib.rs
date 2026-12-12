//! The Colibri language server (`colibri lsp`): a minimal LSP over stdio (DESIGN §16,
//! ARCHITECTURE §14).
//!
//! It checks the package of every open document after the document changes (once the edits
//! pause for [`DEBOUNCE`], or at once when a request needs the result), with the unsaved
//! buffers laid over the files on disk, and publishes the diagnostics of every file of that
//! package. It also answers formatting, hover, go to definition, completion, signature help,
//! references, rename, code actions, the document outline and workspace symbols, and answers a
//! request the client cancelled before it started with `RequestCancelled`.
//!
//! The analysis behind hover, completion and diagnostics is also a library, [`Analysis`], for a
//! host that shows Colibri code of its own (a notes app, a console) and has no editor to speak
//! the protocol to it. It takes the host's `.cbi` interfaces, byte offsets into the source text,
//! and returns plain types. The server calls the same functions and only converts positions and
//! URIs.
#![forbid(unsafe_code)]

mod actions;
mod analysis;
mod completion;
mod convert;
mod library;
mod query;
mod rename;
mod resolve;
mod server;
mod signature;
mod symbols;

pub use library::{
    Analysis, Completion, CompletionKind, Diagnostic, Hover, InsertFormat, Interface, Options,
    Related, Severity, offset_at, position_of,
};
pub use server::{Config, DEBOUNCE, EXIT_WAIT, run_stdio, serve};
