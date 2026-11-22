/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};

use watchman::expr::{Expr, NameTerm};
use watchman::fields::NameOnly;
use watchman::pdu::QueryRequestCommon;
use watchman::protocol::ProtocolState;
use watchman::{CanonicalPath, Connector};

mod common;

#[tokio::test]
async fn typed_client_observes_live_watcher_backed_watch_flow() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = dir.path().join("sock");
    let _server = common::spawn_state_server(&sock, ProtocolState::default());

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
        .await
        .unwrap();
    assert_eq!(resolved.watcher(), common::PLATFORM_WATCHER);

    fs::write(root.join("typed-live.txt"), b"first").unwrap();
    wait_for_query_name(&client, &resolved, "typed-live.txt").await;

    let watch_list = client.watch_list().await.unwrap();
    assert!(watch_list.roots.contains(&root));
}

async fn wait_for_query_name(
    client: &watchman::Client,
    resolved: &watchman::ResolvedRoot,
    name: &str,
) {
    common::wait_until_async(&format!("file {name} in query output"), || async {
        let query = client
            .query::<NameOnly>(
                resolved,
                QueryRequestCommon {
                    fields: vec!["name"],
                    expression: Some(Expr::Name(NameTerm {
                        paths: vec![PathBuf::from(name)],
                        wholename: false,
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        query
            .files
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|entry| entry.name.as_path() == Path::new(name))
    })
    .await;
}
