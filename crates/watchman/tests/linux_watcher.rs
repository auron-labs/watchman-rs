/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};
use watchman::watcher::{FileChange, FileChangeKind, WatcherKind, WatcherOutcome};

fn shared_translations() -> Vec<(&'static str, Event, WatcherOutcome)> {
    let apply = |changes: Vec<(&str, FileChangeKind)>| {
        WatcherOutcome::ApplyEvents(
            changes
                .into_iter()
                .map(|(path, kind)| FileChange {
                    path: PathBuf::from(path),
                    kind,
                })
                .collect(),
        )
    };
    let event = |kind, paths: &[&str]| Event {
        kind,
        paths: paths.iter().map(PathBuf::from).collect(),
        attrs: notify::event::EventAttributes::default(),
    };
    vec![
        (
            "delete",
            event(EventKind::Remove(RemoveKind::File), &["/tmp/root/file.txt"]),
            apply(vec![("/tmp/root/file.txt", FileChangeKind::Delete)]),
        ),
        (
            "paired rename",
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &["/tmp/root/from.txt", "/tmp/root/to.txt"],
            ),
            apply(vec![
                ("/tmp/root/from.txt", FileChangeKind::Delete),
                ("/tmp/root/to.txt", FileChangeKind::Create),
            ]),
        ),
        (
            "rename source only",
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                &["/tmp/root/from-only.txt"],
            ),
            apply(vec![("/tmp/root/from-only.txt", FileChangeKind::Delete)]),
        ),
        (
            "rename destination only",
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::To)),
                &["/tmp/root/to-only.txt"],
            ),
            apply(vec![("/tmp/root/to-only.txt", FileChangeKind::Create)]),
        ),
    ]
}

#[test]
fn both_backends_translate_shared_events_identically() {
    for backend in [WatcherKind::Inotify, WatcherKind::Fsevents] {
        for (case, event, expected) in shared_translations() {
            assert_eq!(
                backend.translate(Path::new("/tmp/root"), event),
                expected,
                "{}: {case}",
                backend.name()
            );
        }
    }
}

#[test]
fn both_backends_report_the_creation_of_an_existing_path() {
    let root_dir = test_support::tempdir();
    let path = root_dir.path().join("file.txt");
    std::fs::write(&path, b"created").unwrap();
    for backend in [WatcherKind::Inotify, WatcherKind::Fsevents] {
        let event = Event {
            kind: EventKind::Create(CreateKind::File),
            paths: vec![path.clone()],
            attrs: notify::event::EventAttributes::default(),
        };
        assert_eq!(
            backend.translate(root_dir.path(), event),
            WatcherOutcome::ApplyEvents(vec![FileChange {
                path: path.clone(),
                kind: FileChangeKind::Create,
            }]),
            "{}",
            backend.name()
        );
    }
}

#[test]
fn queue_overflow_maps_to_a_desynced_recrawl_naming_the_backend_signal() {
    let mut attrs = notify::event::EventAttributes::new();
    attrs.set_flag(notify::event::Flag::Rescan);
    let overflow = || Event {
        kind: EventKind::Other,
        paths: vec![],
        attrs: attrs.clone(),
    };
    let recrawl = |reason: &str| WatcherOutcome::DesyncedRecrawl {
        reason: reason.to_string(),
    };

    assert_eq!(
        WatcherKind::Inotify.translate(Path::new("/tmp/root"), overflow()),
        recrawl("IN_Q_OVERFLOW")
    );
    assert_eq!(
        WatcherKind::Fsevents.translate(Path::new("/tmp/root"), overflow()),
        recrawl("FSEvents dropped stream")
    );
}

#[test]
fn inotify_content_modification_maps_to_modify() {
    let modify = Event {
        kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
        paths: vec![PathBuf::from("/tmp/root/file.txt")],
        attrs: notify::event::EventAttributes::default(),
    };

    assert_eq!(
        WatcherKind::Inotify.translate(Path::new("/tmp/root"), modify),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/file.txt"),
            kind: FileChangeKind::Modify,
        }])
    );
}

#[cfg(target_os = "linux")]
mod native {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use serde_json::{Value, json};
    use watchman::protocol::ProtocolState;

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn request(state: &mut ProtocolState, request: &Value) -> Value {
        state.handle_request(request.as_array().unwrap()).remove(0)
    }

    fn files(state: &mut ProtocolState, root: &Path) -> Vec<String> {
        let response = request(
            state,
            &json!(["query", root, {"fields": ["name"], "expression": ["type", "f"]}]),
        );
        let mut names: Vec<String> = response["files"]
            .as_array()
            .unwrap_or_else(|| panic!("{response}"))
            .iter()
            .map(|name| name.as_str().unwrap().to_string())
            .filter(|name| name != ".watchmanconfig")
            .collect();
        names.sort();
        names
    }

    #[test]
    fn unreadable_directories_are_skipped_and_new_directories_are_watched() {
        let (_dir, root) = test_support::temp_root();
        fs::write(
            root.join(".watchmanconfig"),
            br#"{"ignore_dirs":["ignored"]}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("ignored/deep")).unwrap();
        let locked = root.join("locked");
        fs::create_dir(&locked).unwrap();
        set_mode(&locked, 0o000);

        let mut state = ProtocolState::default();
        let watched = request(&mut state, &json!(["watch", root]));
        assert_eq!(watched.get("error"), None, "{watched}");

        fs::create_dir_all(root.join("new/deeper")).unwrap();
        assert_eq!(files(&mut state, &root), Vec::<String>::new());
        fs::write(root.join("new/deeper/first"), "").unwrap();
        fs::write(root.join("ignored/deep/skipped"), "").unwrap();
        assert_eq!(files(&mut state, &root), ["new/deeper/first"]);

        fs::rename(root.join("new"), root.join("moved")).unwrap();
        assert_eq!(files(&mut state, &root), ["moved/deeper/first"]);
        fs::write(root.join("moved/deeper/second"), "").unwrap();
        assert_eq!(
            files(&mut state, &root),
            ["moved/deeper/first", "moved/deeper/second"]
        );

        // A rename away and back before the daemon looks leaves it present.
        fs::rename(root.join("moved"), root.join("away")).unwrap();
        fs::rename(root.join("away"), root.join("moved")).unwrap();
        fs::write(root.join("moved/deeper/third"), "").unwrap();
        assert_eq!(
            files(&mut state, &root),
            [
                "moved/deeper/first",
                "moved/deeper/second",
                "moved/deeper/third"
            ]
        );
        set_mode(&locked, 0o755);
    }

    #[test]
    fn ignore_globs_skip_existing_and_new_matching_directories() {
        let (_dir, root) = test_support::temp_root();
        fs::write(
            root.join(".watchmanconfig"),
            br#"{"ignore_globs":["**/node_modules"]}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("a/node_modules/pkg")).unwrap();

        let mut state = ProtocolState::default();
        let watched = request(&mut state, &json!(["watch", root]));
        assert_eq!(watched.get("error"), None, "{watched}");

        fs::create_dir_all(root.join("b/node_modules/pkg")).unwrap();
        assert_eq!(files(&mut state, &root), Vec::<String>::new());
        fs::write(root.join("a/node_modules/pkg/old.js"), "").unwrap();
        fs::write(root.join("b/node_modules/pkg/new.js"), "").unwrap();
        fs::write(root.join("b/kept.js"), "").unwrap();
        assert_eq!(files(&mut state, &root), ["b/kept.js"]);
    }

    #[test]
    fn a_root_that_fails_to_attach_is_not_watched() {
        let (_dir, root) = test_support::temp_root();
        fs::write(root.join(".watchmanconfig"), b"{}").unwrap();
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        fs::write(child.join(".watchmanconfig"), b"{}").unwrap();
        // Searchable but not readable, which inotify refuses to watch.
        set_mode(&root, 0o300);
        if fs::read_dir(&root).is_ok() {
            set_mode(&root, 0o755);
            eprintln!("skipped: directory modes are not enforced for this user (superuser)");
            return;
        }

        let mut state = ProtocolState::default();
        let first = request(&mut state, &json!(["watch", root]));
        let second = request(&mut state, &json!(["watch", root]));
        let roots = request(&mut state, &json!(["watch-list"]));
        let nested = request(&mut state, &json!(["watch-project", child]));
        set_mode(&root, 0o755);

        let error = first["error"].as_str().unwrap_or_else(|| panic!("{first}"));
        assert!(
            error.starts_with("failed to attach watcher backend"),
            "{error}"
        );
        assert_eq!(second["error"], first["error"]);
        assert_eq!(roots["roots"], json!([]));
        assert_eq!(nested["watch"], json!(child), "{nested}");
    }
}
