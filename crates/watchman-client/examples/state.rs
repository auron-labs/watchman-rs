/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */
#![expect(clippy::print_stdout, reason = "examples report to the terminal")]

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use watchman_client::prelude::*;

const PAUSE: Duration = Duration::from_secs(10);

/// Exercise the state-enter and state-leave commands
#[derive(Debug, Parser)]
struct Cli {
    #[arg(default_value = ".")]
    path: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let opt = Cli::parse();
    let client = Connector::new().connect().await?;
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(opt.path)?)
        .await?;

    println!("resolved watch to {resolved:?}");

    let asserted_states = client.get_asserted_states(&resolved).await?;
    println!("Asserted states: {asserted_states:?}");
    client
        .state_enter(&resolved, "woot", SyncTimeout::Default, None)
        .await?;
    println!("asserted woot state");
    tokio::time::sleep(PAUSE).await;
    let asserted_states = client.get_asserted_states(&resolved).await?;
    println!("Asserted states: {asserted_states:?}");
    tokio::time::sleep(PAUSE).await;
    client
        .state_leave(&resolved, "woot", SyncTimeout::Default, None)
        .await?;
    println!("vacated woot state");
    tokio::time::sleep(PAUSE).await;
    let asserted_states = client.get_asserted_states(&resolved).await?;
    println!("Asserted states: {asserted_states:?}");
    Ok(())
}
