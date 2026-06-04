/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::io::Write;

use anyhow::Result;
use anyhow::anyhow;

// The internal reporter is not part of the open-source build. Keep the module
// present so feature-gated tooling such as rustfmt can still resolve it.
pub struct FbReporter {}

impl FbReporter {
    pub fn new(_hostname: Option<String>) -> Result<Self> {
        Err(anyhow!("fb reporter is unavailable in this build"))
    }

    pub fn wait(self) {}
}

impl Write for FbReporter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
