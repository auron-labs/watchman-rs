/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use anyhow::Result;
use clap::Args;

use crate::audit::ConnectorArgs;

/// Legacy diagnostic command. The reporter it fed is internal to Facebook and
/// not part of this build, so it only points at `watchman diag`. The flags are
/// still accepted so existing invocations keep working.
#[derive(Args, Debug)]
pub struct RageCmd {
    #[command(flatten)]
    _connector_args: ConnectorArgs,
}

impl RageCmd {
    #[expect(clippy::print_stdout, reason = "command output")]
    pub fn run(&self) -> Result<()> {
        println!(
            "watchman rage is unavailable in this build; use `watchman diag` for shareable diagnostics."
        );
        Ok(())
    }
}
