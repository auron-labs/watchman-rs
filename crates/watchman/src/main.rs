/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use clap::error::ErrorKind;
use watchman::cli::args::{Command, Invocation, ParseError, parse_invocation};
use watchman::cli::audit::AuditOutcome;
use watchman::cli::diag::RageCmd;
use watchman::cli::request;
use watchman::daemon::run_foreground;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _error_reporting = error_reporting::init(env!("CARGO_PKG_NAME"), watchman::PACKAGE_VERSION);
    match parse_invocation(std::env::args_os()) {
        Ok(invocation) => dispatch(invocation).await,
        Err(err) => exit_with(err),
    }
}

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::exit,
    reason = "the CLI entry point reports the version and usage errors"
)]
fn exit_with(err: ParseError) -> anyhow::Result<()> {
    match err {
        // Upstream prints the bare version.
        ParseError::Clap(err) if err.kind() == ErrorKind::DisplayVersion => {
            println!("{}", watchman::PACKAGE_VERSION);
            Ok(())
        }
        ParseError::Clap(err) => err.exit(),
        ParseError::Usage(err) => {
            eprintln!("{err}");
            // EX_USAGE from sysexits.h.
            std::process::exit(64)
        }
    }
}

#[expect(
    clippy::exit,
    reason = "audit and request mode report their outcome through the exit status"
)]
async fn dispatch(invocation: Invocation) -> anyhow::Result<()> {
    match invocation {
        Invocation::Command(Command::Audit(cmd)) => match cmd.run().await? {
            AuditOutcome::Clean => Ok(()),
            outcome => std::process::exit(outcome.exit_code()),
        },
        Invocation::Command(Command::Diag(cmd)) => cmd.run().await,
        Invocation::Command(Command::Rage(_)) => {
            RageCmd::run();
            Ok(())
        }
        Invocation::Request(request) => match request::run(request).await? {
            request::RequestOutcome::Done => Ok(()),
            outcome @ request::RequestOutcome::Invalid => std::process::exit(outcome.exit_code()),
        },
        Invocation::Daemon(args) => {
            run_foreground(args).inspect_err(|err| error_reporting::capture(err.as_ref()))
        }
    }
}
