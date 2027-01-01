//! `prro-licenses` — the licensing server and its commands ([`prro_license_server::cli`]).

use std::sync::Arc;

use clap::Parser;
use prro_license_contract::licence_roots;
use prro_license_server::cli::{run, Cli, Env};
use prro_license_server::state::SystemClock;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let env = Env {
        clock: Arc::new(SystemClock),
        roots: licence_roots(),
    };
    run(Cli::parse(), &env, &mut std::io::stdout()).await
}
