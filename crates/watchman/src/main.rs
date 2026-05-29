/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use watchman::args::Cli;
use watchman::args::Command;
use watchman::args::Invocation;
use watchman::daemon::{run_foreground, spawn_background};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::from_iter_safe(std::env::args_os()).unwrap_or_else(|err| err.exit());

    match cli.into_invocation()? {
        Invocation::Command(Command::Audit(cmd)) => cmd.run().await,
        Invocation::Command(Command::Rage(cmd)) => cmd.run().await,
        Invocation::Daemon(args) => {
            if args.foreground {
                run_foreground(args)
            } else {
                spawn_background(args)
            }
        }
    }
}
