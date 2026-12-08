//! Archive X front door.
//!
//! Serves the built web app itself and forwards every other request to the Python backend, so route groups can
//! move to Rust one at a time (see docs/rust-migration-plan.md); `ax-server tool <name>` runs one-shot work for the Python backend (`tool.rs`).

use ax_server::{config, server};
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = ax_server::tool::run_from_args(&args) {
        std::process::exit(code);
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime").block_on(serve(args));
}

async fn serve(args: Vec<String>) {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).init();
    let cfg = match config::Config::from_env_and_args(args.into_iter()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ax-server: {e}\n\n{}", config::USAGE);
            std::process::exit(2);
        }
    };
    if let Err(e) = server::run(Arc::new(cfg)).await {
        eprintln!("ax-server: {e}");
        std::process::exit(1);
    }
}
