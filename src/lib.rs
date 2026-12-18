//! Go language-server library. The server binary is a thin stdio entry point;
//! the reusable Go syntax frontend and gopls-compatible fuzzy matchers are
//! exposed as [`syntax`] and [`fuzzy`] for centralized integration tests and
//! external probes.

mod analysis;
mod bloom;
mod buildconstraint;
mod error;
mod features;
pub mod fuzzy;
mod fxhash;
mod gomod;
mod index;
mod server;
pub mod syntax;
mod text;
mod workspace;

/// Run the language server (standalone stdio, `-remote=...` forwarder,
/// `serve -listen=...` shared daemon, or `remote shutdown`) until exit.
pub fn run() -> std::io::Result<()> {
    let mode = match server::parse_cli(std::env::args_os().skip(1)) {
        Ok(mode) => mode,
        Err(error) => {
            eprintln!("goquery: {error}");
            std::process::exit(2);
        }
    };
    let code = match mode {
        server::CliMode::Stdio => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(2)
                .enable_time()
                .build()?;
            runtime.block_on(server::serve(tokio::io::stdin(), tokio::io::stdout()))
        }
        server::CliMode::Forward {
            target,
            timeout,
            logfile,
        } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(2)
                .enable_io()
                .enable_time()
                .build()?;
            runtime.block_on(server::run_forward(target, timeout, logfile))
        }
        server::CliMode::Daemon { address, timeout } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(4)
                .enable_io()
                .enable_time()
                .build()?;
            runtime.block_on(server::run_daemon(address, timeout))
        }
        server::CliMode::Shutdown { target } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(2)
                .enable_io()
                .enable_time()
                .build()?;
            runtime.block_on(server::run_shutdown(target))
        }
    };
    // Tokio's stdin can have a pending blocking read after the LSP exit. The
    // server has drained/flushed its output; do not wait for stdin to close.
    std::process::exit(code);
}
