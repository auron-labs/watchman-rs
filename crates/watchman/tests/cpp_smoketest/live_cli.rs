use super::*;

pub(crate) fn spawn_live_cli(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    encoding: &str,
    persistent: bool,
) -> (ChildGuard, std::process::ChildStdin, JsonSession) {
    let (output, stdout) = StdUnixStream::pair().unwrap();
    output
        .set_read_timeout(Some(if encoding == "json" {
            Duration::from_millis(100)
        } else {
            parity_wait_timeout()
        }))
        .unwrap();
    let log = paths.base.join(format!("cli-{encoding}-{persistent}.log"));
    let mut command = Command::new(implementation.bin());
    command
        .args(["-j", "--no-spawn", "--no-pretty", "--sockname"])
        .arg(&paths.sock)
        .args(["--server-encoding", encoding, "--output-encoding", encoding]);
    if persistent {
        command.arg("--persistent");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(stdout)))
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    (
        ChildGuard {
            implementation: implementation.name(),
            log,
            child,
        },
        stdin,
        JsonSession::from_stream(output),
    )
}

pub(crate) fn write_live_cli_request(
    stdin: &mut std::process::ChildStdin,
    encoding: &str,
    request: &serde_json::Value,
) {
    let bytes = match encoding {
        "json" => format!("{request}\n").into_bytes(),
        "bser" => serde_bser::serialize_v1(Vec::new(), request).unwrap(),
        "bser-v2" => serde_bser::serialize(Vec::new(), request).unwrap(),
        _ => unreachable!(),
    };
    record_parity_trace(
        "cli.live_request",
        json!({"encoding": encoding}),
        trace_bytes(&bytes),
    );
    stdin.write_all(&bytes).unwrap();
    stdin.flush().unwrap();
}

pub(crate) fn read_live_cli_response(
    output: &mut JsonSession,
    encoding: &str,
) -> serde_json::Value {
    let response = if encoding == "json" {
        output.read_matching(|_| true)
    } else {
        let frame = output
            .read_bser_frame()
            .expect("CLI must emit a BSER response while stdin remains open");
        assert_eq!(frame[1], if encoding == "bser" { 1 } else { 2 });
        decode_parity_response(
            serde_bser::from_slice(&frame).expect("CLI stdout must contain only BSER PDUs"),
        )
    };
    record_parity_trace(
        "cli.live_response",
        json!({"encoding": encoding}),
        response.clone(),
    );
    response
}

pub(crate) async fn run_live_cli_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("initial.txt"), b"initial\n").unwrap();
    let mut daemon = start_daemon(&implementation, &paths);
    let mut control = JsonSession::connect(&paths.sock);
    let watch = control.request_json(&json!(["watch-project", paths.root]));
    assert_eq!(
        watch["watch"],
        json!(fs::canonicalize(&paths.root).unwrap())
    );
    let mut observations = serde_json::Map::new();
    for encoding in ["json", "bser", "bser-v2"] {
        let (mut cli, mut stdin, mut output) =
            spawn_live_cli(&implementation, &paths, encoding, false);
        write_live_cli_request(&mut stdin, encoding, &json!(["get-sockname"]));
        let one_shot = read_live_cli_response(&mut output, encoding);
        assert_eq!(one_shot["sockname"], json!(paths.sock));
        cli.wait_for_shutdown();
        assert!(cli.try_wait().unwrap().success());
        drop(stdin);

        let (mut cli, mut stdin, mut output) =
            spawn_live_cli(&implementation, &paths, encoding, true);
        write_live_cli_request(
            &mut stdin,
            encoding,
            &json!([
                "subscribe", paths.root, "live", {"fields": ["name"], "expression": ["suffix", "txt"]}
            ]),
        );
        let ack = read_live_cli_response(&mut output, encoding);
        assert_eq!(ack["subscribe"], "live");
        let initial = read_live_cli_response(&mut output, encoding);
        assert_eq!(initial["files"], json!(["initial.txt"]));
        assert_eq!(initial["is_fresh_instance"], true);
        assert_eq!(initial["unilateral"], true);
        assert_eq!(initial["subscription"], "live");
        fs::write(paths.root.join("after.txt"), b"after acknowledgement\n").unwrap();
        let changed = read_live_cli_response(&mut output, encoding);
        assert_eq!(changed["files"], json!(["after.txt"]));
        assert_eq!(changed["is_fresh_instance"], false);
        assert_eq!(changed["unilateral"], true);
        assert_eq!(changed["subscription"], "live");
        assert!(
            cli.try_wait().is_none(),
            "persistent CLI must remain attached"
        );
        observations.insert(
            encoding.to_string(),
            json!({
                "one_shot": one_shot, "ack": ack,
                "initial": normalize_subscription_warning_event(initial),
                "changed": normalize_subscription_warning_event(changed),
            }),
        );
        cli.child.kill().unwrap();
        cli.wait_for_shutdown();
        drop(stdin);
        fs::remove_file(paths.root.join("after.txt")).unwrap();
        // Complete deletion before the next subscription's initial snapshot.
        let response = control.request_json(&json!(["query", paths.root, {"fields": ["name"], "expression": ["name", "after.txt"]}]));
        assert_eq!(response["files"], json!([]));
    }
    control.request(br#"["shutdown-server"]"#);
    daemon.wait_for_shutdown();
    normalize_snapshot(json!(observations), &paths)
}

#[test]
pub(crate) fn process_timeout_cannot_be_reported_as_a_successful_shutdown() {
    let paths = scenario_paths();
    let mut child = ChildGuard {
        implementation: "negative control",
        log: paths.log.clone(),
        child: Command::new("sleep").arg("30").spawn().unwrap(),
    };
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        child.wait(Duration::from_millis(10));
    }));
    assert!(failure.is_err());
}
