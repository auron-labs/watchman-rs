/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#![cfg(unix)]

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use common::{FakeCli, spawn_fake_daemon, tempdir, watchman_command};

struct DiagFixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    sock: PathBuf,
    cli: FakeCli,
    server: std::thread::JoinHandle<()>,
}

impl DiagFixture {
    fn new() -> Self {
        let dir = tempdir();
        let root = common::marked_dir(&dir.path().join("root"));
        fs::write(root.join("hello.txt"), b"hello\n").unwrap();
        fs::write(root.join("missing.txt"), b"missing\n").unwrap();

        let sock = dir.path().join("diag.sock");
        let server = spawn_fake_daemon(&sock, &root, common::PLATFORM_WATCHER, 10);
        let cli = FakeCli::replying(
            &dir.path().join("watchman"),
            &serde_json::json!({"version": "<version>", "sockname": sock}),
        );
        Self {
            _dir: dir,
            root,
            sock,
            cli,
            server,
        }
    }

    /// Runs `watchman diag` without an inherited socket, after `configure`,
    /// and returns its stdout and stderr once the fake daemon has served every
    /// probe.
    fn run_diag(self, configure: impl FnOnce(&mut Command, &Self)) -> DiagRun {
        let mut command = watchman_command();
        command.arg("diag").env_remove("WATCHMAN_SOCK");
        configure(&mut command, &self);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let Self {
            _dir: dir,
            root,
            sock,
            cli,
            server,
        } = self;
        server.join().unwrap();
        DiagRun {
            _dir: dir,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            root,
            sock,
            cli,
        }
    }
}

struct DiagRun {
    _dir: tempfile::TempDir,
    stdout: String,
    stderr: String,
    root: PathBuf,
    sock: PathBuf,
    cli: FakeCli,
}

impl DiagRun {
    fn assert_paths_are_withheld(&self) {
        let stdout = &self.stdout;
        assert!(
            stdout.contains("endpoint: unix socket (path withheld)"),
            "{stdout}"
        );
        for path in [&self.sock, &self.root, &self.cli.path().to_path_buf()] {
            let path = path.display().to_string();
            assert!(!stdout.contains(&path), "{stdout}");
            assert!(!self.stderr.contains(&path), "{}", self.stderr);
        }
    }
}

#[test]
fn diag_binary_uses_explicit_socket_override_and_reports_probe_sections() {
    let run = DiagFixture::new().run_diag(|command, fixture| {
        command
            .arg("--socket")
            .arg(&fixture.sock)
            .arg("--watchman-cli-path")
            .arg(fixture.cli.path())
            .env("WATCHMAN_AUTH_TOKEN", "diag-env-secret");
    });
    let (stdout, stderr) = (&run.stdout, &run.stderr);

    run.assert_paths_are_withheld();
    assert!(stdout.contains("watchman diag report"), "{stdout}");
    assert!(stdout.contains("## discovery"), "{stdout}");
    assert!(stdout.contains("## system"), "{stdout}");
    assert!(stdout.contains("platform: "), "{stdout}");
    assert!(
        stdout.contains(&format!("package version: {}", env!("CARGO_PKG_VERSION"))),
        "{stdout}"
    );
    assert!(stdout.contains("## watch-list"), "{stdout}");
    assert!(
        stdout.contains("## debug-status\nstatus: ok\nconnections: 3\nthreads: 7\nroots: 1"),
        "{stdout}"
    );
    assert!(stdout.contains("## watch 1"), "{stdout}");
    assert!(stdout.contains("subscriptions: ok"), "{stdout}");
    assert!(stdout.contains("subscriptions count: 1"), "{stdout}");
    assert!(stdout.contains("asserted states: ok"), "{stdout}");
    assert!(stdout.contains("asserted states count: 1"), "{stdout}");
    assert!(stdout.contains("content-hash cache stats: ok"), "{stdout}");
    assert!(
        stdout.contains("symlink-target cache stats: ok"),
        "{stdout}"
    );
    assert!(
        stdout.contains("mismatch summary: missing=1 phantom=0 mismatched=0"),
        "{stdout}"
    );
    assert!(stderr.contains("[watchman diag] discovery"), "{stderr}");
    assert!(stderr.contains("[watchman diag] system"), "{stderr}");
    assert!(stderr.contains("[watchman diag] watch-list"), "{stderr}");
    assert!(
        stdout.contains("WATCHMAN_AUTH_TOKEN (value withheld)"),
        "{stdout}"
    );
    assert!(!stdout.contains("diag-env-secret"), "{stdout}");
    assert!(
        run.cli.invocations().is_empty(),
        "an explicit socket needs no discovery through the CLI"
    );
}

#[test]
fn diag_binary_discovers_socket_via_watchman_cli_fallback() {
    let run = DiagFixture::new().run_diag(|command, fixture| {
        command.arg("--watchman-cli-path").arg(fixture.cli.path());
    });

    run.assert_paths_are_withheld();
    assert!(run.stdout.contains("## version"), "{}", run.stdout);
    assert!(run.stdout.contains("version: 0.1.0"), "{}", run.stdout);
    assert!(
        run.stdout.contains("## debug-status\nstatus: ok"),
        "{}",
        run.stdout
    );
    assert!(
        run.stderr.contains("[watchman diag] version"),
        "{}",
        run.stderr
    );
    assert_eq!(
        run.cli.invocations(),
        ["--output-encoding bser-v2 get-sockname"]
    );
}

#[test]
fn rage_redirects_to_diag_without_collecting_local_data() {
    let identifying_path = "/home/identifying-user/private-watchman-state";
    let output = watchman_command()
        .args([
            "rage",
            "--socket",
            identifying_path,
            "--watchman-cli-path",
            "/srv/private/watchman",
        ])
        .env("WATCHMAN_SOCK", identifying_path)
        .env("WATCHMAN_SECRET", "rage-secret")
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let rendered = format!("{stdout}{stderr}");
    assert!(rendered.contains("watchman diag"), "{rendered}");
    assert!(!rendered.contains(identifying_path), "{rendered}");
    assert!(!rendered.contains("/srv/private/watchman"), "{rendered}");
    assert!(!rendered.contains("rage-secret"), "{rendered}");
    assert!(!rendered.contains("State information"), "{rendered}");
    assert!(!rendered.contains("Log samples"), "{rendered}");
}

#[test]
fn audit_binary_reports_an_unreachable_watchman_with_its_own_exit_status() {
    let dir = tempdir();

    let output = watchman_command()
        .arg("audit")
        .arg(dir.path())
        .arg("--socket")
        .arg(dir.path().join("absent.sock"))
        .env_remove("WATCHMAN_SOCK")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2), "{output:?}");
}
