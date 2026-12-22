//! Vibe Router — single-binary LLM router.
#![forbid(unsafe_code)]
//
// Deliberately thin: argument parsing, tracing setup and dispatch live in
// `vibe-router-cli` so the binary is a library with a CLI skin and the whole stack can
// be driven in-process from integration tests.

fn main() {
    if let Err(err) = vibe_router_cli::run() {
        // `{err:#}` prints the full anyhow cause chain: without it every
        // config failure collapsed to "Configuration invalid in <file>"
        // and the actual reason (syntax, unknown key, semantic) was lost.
        // Sanitized at this boundary (wave 86 batch C): the chain
        // carries config-supplied names/paths, whose terminal
        // escapes reached stderr raw. Newlines/tabs survive.
        eprintln!(
            "error: {}",
            vibe_router_cli::sanitize_terminal_multiline(&format!("{err:#}"))
        );
        std::process::exit(1);
    }
}
