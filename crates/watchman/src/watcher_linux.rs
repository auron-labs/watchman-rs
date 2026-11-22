/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::Path;

use crate::watcher::{FileChange, FileChangeKind, PathRole, WatcherOutcome, translate_event};

pub fn translate_notify_event(
    root_path: &Path,
    event: notify::Event,
) -> io::Result<WatcherOutcome> {
    Ok(translate_event(
        root_path,
        event,
        "IN_Q_OVERFLOW",
        |role, path, changes| {
            let kind = match role {
                PathRole::Created | PathRole::RenamedTo => FileChangeKind::Create,
                PathRole::Removed | PathRole::RenamedFrom => FileChangeKind::Delete,
                PathRole::Modified => FileChangeKind::Modify,
                // notify's inotify backend only reports From, To and Both renames.
                PathRole::RenamedUnknown => return,
            };
            changes.push(FileChange { path, kind });
        },
    ))
}
