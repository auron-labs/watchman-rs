// Daemon processes, CLI invocations and sockets driven by the parity scenarios.

/// Permission-denied behavior is unobservable to root, so those scenarios fail
/// loudly instead of silently comparing readable files.
fn assert_not_root(what: &str) {
    assert_ne!(
        nix::unistd::geteuid().as_raw(),
        0,
        "PARITY_SKIP: {what} requires a non-root user"
    );
}

fn signal_daemon(daemon: &ChildGuard, signal: Signal) {
    let pid = nix::unistd::Pid::from_raw(daemon.child.id().try_into().expect("pid should fit"));
    nix::sys::signal::kill(pid, signal).unwrap_or_else(|err| {
        panic!(
            "cannot send {signal} to {} daemon: {err}",
            daemon.implementation
        )
    });
}

const POLL_INTERVAL: Duration = Duration::from_millis(25);

struct ScenarioPaths {
    base: PathBuf,
    root: PathBuf,
    sock: PathBuf,
    log: PathBuf,
    state: PathBuf,
    pid: PathBuf,
    /// Removes the scenario directory when the paths are dropped.
    _dir: tempfile::TempDir,
}

fn scenario_paths(name: &str) -> ScenarioPaths {
    let slug: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    // The listener path under this directory must fit in sockaddr_un.
    let dir = tempfile::Builder::new()
        .prefix(&format!("wm-{slug}-"))
        .tempdir()
        .expect("scenario directory should be creatable");
    // Canonicalize to avoid macOS /var vs /private/var aliasing reaching the C++ daemon.
    let base = dir.path().canonicalize().expect("base dir should exist");
    fs::create_dir_all(base.join("root")).unwrap();

    ScenarioPaths {
        root: base.join("root"),
        sock: base.join("runtime").join("s"),
        log: base.join("log"),
        state: base.join("st"),
        pid: base.join("pid"),
        base,
        _dir: dir,
    }
}

struct ChildGuard {
    implementation: &'static str,
    log: PathBuf,
    child: Child,
}

impl ChildGuard {
    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().expect("try_wait should succeed")
    }

    fn wait(&mut self, timeout: Duration) {
        let exited = poll_until(timeout, POLL_INTERVAL, || self.try_wait());
        assert!(
            exited.is_some(),
            "{} process did not exit within {timeout:?}; log {}: {}",
            self.implementation,
            self.log.display(),
            fs::read_to_string(&self.log).unwrap_or_default()
        );
    }

    fn wait_for_shutdown(&mut self) {
        self.wait(parity_shutdown_timeout());
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.try_wait().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Polls `check` until it returns a value or `timeout` elapses.
fn poll_until<T>(
    timeout: Duration,
    interval: Duration,
    mut check: impl FnMut() -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(value) = check() {
            return Some(value);
        }
        std::thread::sleep(interval);
    }
    None
}

fn spawn_daemon(implementation: &Implementation, paths: &ScenarioPaths) -> ChildGuard {
    spawn_daemon_with(
        implementation,
        paths,
        implementation.daemon_args(paths),
        &[],
    )
}

fn spawn_daemon_with(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    args: Vec<String>,
    envs: &[(&str, &Path)],
) -> ChildGuard {
    begin_parity_trace(implementation, paths);
    prepare_socket_parent(paths);
    let child = Command::new(implementation.bin())
        .args(args)
        .envs(envs.iter().map(|(key, value)| (*key, value.as_os_str())))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| {
            panic!(
                "failed to spawn {} watchman at {}: {err}",
                implementation.name(),
                implementation.bin().display()
            )
        });

    ChildGuard {
        implementation: implementation.name(),
        log: paths.log.clone(),
        child,
    }
}

/// Spawns the daemon and waits until its socket accepts connections.
fn start_daemon(implementation: &Implementation, paths: &ScenarioPaths) -> ChildGuard {
    let mut daemon = spawn_daemon(implementation, paths);
    wait_for_socket(&mut daemon, &paths.sock);
    daemon
}

async fn connect_client(
    implementation: &Implementation,
    paths: &ScenarioPaths,
) -> watchman::Client {
    connect_named_client(implementation, paths, "client").await
}

async fn connect_named_client(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    role: &str,
) -> watchman::Client {
    Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} {role} connect failed: {err}", implementation.name()))
}

fn prepare_socket_parent(paths: &ScenarioPaths) {
    let parent = paths
        .sock
        .parent()
        .expect("socket path should have a parent");
    fs::create_dir_all(parent).expect("socket parent should be creatable");
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
        .expect("socket parent permissions should be settable");

    // Rust only mutates an existing explicit socket parent when it carries
    // its owner-only runtime marker. The marker is inert to the C++ oracle,
    // so both implementations still receive the same listener location.
    write_file_with_mode(&parent.join(".watchman-runtime"), b"", 0o600);
}

fn write_file_with_mode(path: &Path, contents: impl AsRef<[u8]>, mode: u32) {
    fs::write(path, contents)
        .unwrap_or_else(|err| panic!("cannot write {}: {err}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .unwrap_or_else(|err| panic!("cannot set mode on {}: {err}", path.display()));
}

struct CliInvocation<'a> {
    /// Names the trace entries and failure messages for this invocation.
    op: &'a str,
    bin: &'a Path,
    args: &'a [&'a str],
    stdin: Option<&'a [u8]>,
    cwd: Option<&'a Path>,
}

fn cli_launch_failure(op: &str, args: &[&str], err: &std::io::Error) -> ! {
    panic!("CLI {op} {args:?} failed to launch: {err}")
}

impl CliInvocation<'_> {
    /// Runs the CLI, records its wire output, and asserts the expected exit outcome.
    fn run(&self, trace_request: serde_json::Value, expect_success: bool) -> std::process::Output {
        let Self {
            op,
            bin,
            args,
            stdin,
            cwd,
        } = self;
        let mut command = Command::new(bin);
        command.args(*args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let output = match stdin {
            None => command
                .output()
                .unwrap_or_else(|err| cli_launch_failure(op, args, &err)),
            Some(stdin) => {
                let mut child = command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap_or_else(|err| cli_launch_failure(op, args, &err));
                child
                    .stdin
                    .take()
                    .expect("stdin pipe should exist")
                    .write_all(stdin)
                    .expect("CLI stdin write should succeed");
                child
                    .wait_with_output()
                    .expect("CLI wait_with_output should succeed")
            }
        };
        record_parity_trace(
            &format!("{op}.wire"),
            trace_request,
            json!({
                "status": output.status.code(),
                "stdout": trace_bytes(&output.stdout),
                "stderr": trace_bytes(&output.stderr),
            }),
        );
        assert_eq!(
            output.status.success(),
            expect_success,
            "CLI {op} {args:?} {} unexpectedly: stdout={:?} stderr={:?}",
            if expect_success {
                "failed"
            } else {
                "succeeded"
            },
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }
}

fn run_cli_json_request(bin: &Path, args: &[&str]) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.json_request",
        bin,
        args,
        stdin: None,
        cwd: None,
    };
    let output = call.run(json!({"args": args}), true);
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("CLI JSON decode failed for {args:?}: {err}"));
    record_parity_trace("cli.json_request", json!({"args": args}), value.clone());
    value
}

fn run_cli_json_request_in_dir(bin: &Path, args: &[&str], cwd: &Path) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.json_request_in_dir",
        bin,
        args,
        stdin: None,
        cwd: Some(cwd),
    };
    let request = json!({"args": args, "cwd": cwd.display().to_string()});
    let output = call.run(request.clone(), true);
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "CLI JSON decode failed for {args:?} in {}: {err}",
            cwd.display()
        )
    });
    record_parity_trace("cli.json_request_in_dir", request, value.clone());
    value
}

fn run_cli_raw_request(bin: &Path, args: &[&str]) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.raw_request",
        bin,
        args,
        stdin: None,
        cwd: None,
    };
    let output = call.run(json!({"args": args}), true);
    let stdout = String::from_utf8(output.stdout).expect("CLI raw output should be UTF-8");
    let value = json!({
        "compact": !stdout.contains("\n  "),
        "decoded": serde_json::from_str::<serde_json::Value>(stdout.trim())
            .expect("CLI raw JSON decode should succeed"),
    });
    record_parity_trace("cli.raw_request", json!({"args": args}), value.clone());
    value
}

fn run_cli_json_command(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.json_command",
        bin,
        args,
        stdin: Some(stdin),
        cwd: None,
    };
    let output = call.run(json!({"args": args, "stdin": trace_bytes(stdin)}), true);
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("CLI json-command decode failed for {args:?}: {err}"));
    record_parity_trace(
        "cli.json_command",
        json!({"args": args, "stdin": String::from_utf8_lossy(stdin)}),
        value.clone(),
    );
    value
}

/// Sends one JSON request on stdin to the CLI's `-j` mode against the scenario daemon.
fn run_json_command(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    stdin: impl AsRef<[u8]>,
) -> serde_json::Value {
    run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        stdin.as_ref(),
    )
}

fn run_json_request(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    request: &serde_json::Value,
) -> serde_json::Value {
    run_json_command(
        implementation,
        paths,
        serde_json::to_vec(request).expect("request should serialize"),
    )
}

fn run_cli_bser_stdin_command(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.bser_stdin",
        bin,
        args,
        stdin: Some(stdin),
        cwd: None,
    };
    let output = call.run(json!({"args": args, "stdin": trace_bytes(stdin)}), true);
    let value = json!({
        "uses_v1_framing": output.stdout.starts_with(&[0, 1]),
        "uses_v2_framing": output.stdout.starts_with(&[0, 2]),
        "decoded": if output.stdout.starts_with(&[0, 1]) {
            decode_bser_v1_response(&output.stdout)
        } else {
            decode_bser_response(&output.stdout).expect("BSER stdin response should decode")
        },
    });
    record_parity_trace("cli.bser_stdin", json!({"args": args}), value.clone());
    value
}

fn run_cli_json_command_failure(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.json_command_failure",
        bin,
        args,
        stdin: Some(stdin),
        cwd: None,
    };
    let output = call.run(json!({"args": args, "stdin": trace_bytes(stdin)}), false);
    summarize_encoding_failure(&output)
}

fn run_cli_bser_request(bin: &Path, args: &[&str], v1: bool) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.bser_request",
        bin,
        args,
        stdin: None,
        cwd: None,
    };
    let output = call.run(json!({"args": args, "v1": v1}), true);
    let value = if v1 {
        decode_bser_v1_response(&output.stdout)
    } else {
        decode_bser_response(&output.stdout)
            .unwrap_or_else(|err| panic!("CLI BSER decode failed for {args:?}: {err}"))
    };
    record_parity_trace("cli.bser_request", json!({"args": args}), value.clone());
    value
}

fn run_cli_request_failure(bin: &Path, args: &[&str]) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.failure_request",
        bin,
        args,
        stdin: None,
        cwd: None,
    };
    let output = call.run(json!({"args": args}), false);
    summarize_encoding_failure(&output)
}

fn summarize_encoding_failure(output: &std::process::Output) -> serde_json::Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    json!({
        "status": output.status.code(),
        "contains_invalid_encoding": stderr.contains("Invalid encoding 'bser-v1'"),
        "contains_supported_encodings": stderr.contains("json, bser or bser-v2"),
    })
}

/// Asks the daemon to exit through the CLI and returns its response.
fn shutdown_via_cli(implementation: &Implementation, paths: &ScenarioPaths) -> serde_json::Value {
    run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    )
}

fn run_socket_bser_command(sock: &Path, request: &[u8], v1: bool) -> serde_json::Value {
    let mut stream =
        StdUnixStream::connect(sock).unwrap_or_else(|err| panic!("socket connect failed: {err}"));
    set_socket_timeouts(&stream, Duration::from_secs(2));
    stream
        .write_all(request)
        .unwrap_or_else(|err| panic!("socket BSER write failed: {err}"));

    if let Some(response) = read_bser_frame(&mut stream) {
        let value = json!({
            "closed_without_response": false,
            "uses_v1_framing": response.starts_with(&[0, 1]),
            "uses_v2_framing": response.starts_with(&[0, 2]),
            "decoded": if v1 {
                decode_bser_v1_response(&response)
            } else {
                decode_bser_response(&response).expect("BSER response should decode")
            },
        });
        record_parity_trace(
            "socket.bser_request",
            trace_bytes(request),
            json!({"wire_response": trace_bytes(&response), "decoded": value.clone()}),
        );
        value
    } else {
        let value = json!({"closed_without_response": true});
        record_parity_trace("socket.bser_request", trace_bytes(request), value.clone());
        value
    }
}

fn daemon_log(daemon: &ChildGuard) -> String {
    fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into())
}

/// Best effort: callers already handle a peer that closed the socket, so a
/// failure to set the timeouts on one is not an error.
fn set_socket_timeouts(stream: &StdUnixStream, timeout: Duration) {
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
}

fn socket_connectable(sock: &Path) -> bool {
    StdUnixStream::connect(sock).is_ok()
}

/// Waits for the daemon's socket to accept connections, failing if the process exits first.
fn wait_for_socket(daemon: &mut ChildGuard, sock: &Path) {
    let ready = poll_until(parity_wait_timeout(), POLL_INTERVAL, || {
        if let Some(status) = daemon.try_wait() {
            panic!(
                "{} daemon exited before becoming connectable with status {status}. log {}:\n{}",
                daemon.implementation,
                daemon.log.display(),
                daemon_log(daemon)
            );
        }
        socket_connectable(sock).then_some(())
    });
    assert!(
        ready.is_some(),
        "{} daemon did not become connectable on {} within timeout. log {}:\n{}",
        daemon.implementation,
        sock.display(),
        daemon.log.display(),
        daemon_log(daemon)
    );
}

/// Waits for a socket owned by a daemon this test did not spawn directly.
fn wait_for_daemon_ready_for_path(sock: &Path) {
    let ready = poll_until(parity_wait_timeout(), POLL_INTERVAL, || {
        socket_connectable(sock).then_some(())
    });
    assert!(
        ready.is_some(),
        "timed out waiting for {} to become connectable",
        sock.display()
    );
}

fn wait_for_file(path: &Path) {
    let found = poll_until(parity_wait_timeout(), POLL_INTERVAL, || {
        path.exists().then_some(())
    });
    assert!(found.is_some(), "timed out waiting for {}", path.display());
}

fn wait_for_file_contains(path: &Path, wanted: &str) {
    let mut last = String::new();
    let found = poll_until(parity_wait_timeout(), POLL_INTERVAL, || {
        let contents = fs::read_to_string(path).ok()?;
        if contents.contains(wanted) {
            return Some(());
        }
        last = contents;
        None
    });
    assert!(
        found.is_some(),
        "timed out waiting for {wanted} in {}. last contents:\n{last}",
        path.display()
    );
}

fn wait_for_socket_json_response(path: &Path, request: &[u8]) -> serde_json::Value {
    let deadline = Instant::now() + parity_socket_response_timeout();
    while Instant::now() < deadline {
        if let Ok(mut stream) = StdUnixStream::connect(path) {
            set_socket_timeouts(&stream, Duration::from_millis(250));
            if stream.write_all(request).is_ok() && stream.write_all(b"\n").is_ok() {
                let mut read_buffer = Vec::new();
                while Instant::now() < deadline {
                    match try_read_next_non_unilateral_json(&mut stream, &mut read_buffer) {
                        Ok(Some(value)) => return value,
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    panic!(
        "timed out waiting for socket response on {}",
        path.display()
    );
}

fn connect_json_socket(path: &Path) -> StdUnixStream {
    let mut last_err = None;
    let stream = poll_until(
        parity_wait_timeout(),
        POLL_INTERVAL,
        || match StdUnixStream::connect(path) {
            Ok(stream) => Some(stream),
            Err(err) => {
                last_err = Some(err);
                None
            }
        },
    );
    let Some(stream) = stream else {
        panic!(
            "timed out connecting persistent socket {}: {}",
            path.display(),
            last_err.map_or_else(|| "unknown error".to_string(), |err| err.to_string())
        );
    };
    set_socket_timeouts(&stream, Duration::from_millis(250));
    stream
}

fn socket_json_request(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
    request: &[u8],
) -> serde_json::Value {
    stream
        .write_all(request)
        .expect("socket request write should succeed");
    stream
        .write_all(b"\n")
        .expect("socket request newline write should succeed");
    let response = read_next_non_unilateral_json(stream, read_buffer);
    record_parity_trace(
        "socket.json_request",
        json!({
            "raw_request": String::from_utf8_lossy(request),
            "wire_request": trace_bytes(request),
        }),
        response.clone(),
    );
    response
}

fn socket_json_request_collect_packets(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
    request: &[u8],
) -> (serde_json::Value, Vec<serde_json::Value>) {
    stream
        .write_all(request)
        .expect("socket request write should succeed");
    stream
        .write_all(b"\n")
        .expect("socket request newline write should succeed");

    let mut packets = Vec::new();
    let response = loop {
        let value = read_next_json_matching(stream, read_buffer, |_| true);
        if !is_unilateral(&value) {
            break value;
        }
        packets.push(value);
    };
    while let Some(value) =
        try_wait_for_json_matching(stream, read_buffer, |_| true, Duration::from_millis(250))
    {
        packets.push(value);
    }
    record_parity_trace(
        "socket.json_request_collect_packets",
        json!({
            "raw_request": String::from_utf8_lossy(request),
            "wire_request": trace_bytes(request),
        }),
        json!({"response": response.clone(), "packets": packets.clone()}),
    );
    (response, packets)
}

fn is_unilateral(value: &serde_json::Value) -> bool {
    value
        .get("unilateral")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn wait_for_watch_list(
    bin: &Path,
    sock: &Path,
    predicate: impl Fn(&[serde_json::Value]) -> bool,
    description: &str,
) -> serde_json::Value {
    let mut last = serde_json::Value::Null;
    let matched = poll_until(parity_wait_timeout(), Duration::from_millis(100), || {
        let value = normalize_watch_list_response(run_cli_json_request(
            bin,
            &["--sockname", sock.to_str().unwrap(), "watch-list"],
        ));
        let roots = value
            .get("roots")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        if predicate(&roots) {
            return Some(value);
        }
        last = value;
        None
    });
    matched.unwrap_or_else(|| {
        panic!(
            "timed out waiting for {description}; last watch-list: {}",
            serde_json::to_string_pretty(&last).unwrap()
        )
    })
}

fn read_next_non_unilateral_json(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
) -> serde_json::Value {
    read_next_json_matching(stream, read_buffer, |value| !is_unilateral(value))
}

fn read_next_json_matching(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + parity_wait_timeout();
    loop {
        match try_read_next_json_matching(stream, read_buffer, &predicate) {
            Ok(Some(value)) => return value,
            Ok(None) => {}
            Err(err) => panic!("{err}"),
        }

        assert!(
            Instant::now() < deadline,
            "timed out waiting for persistent socket JSON response"
        );
    }
}

fn try_read_next_non_unilateral_json(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
) -> Result<Option<serde_json::Value>, String> {
    try_read_next_json_matching(stream, read_buffer, |value| !is_unilateral(value))
}

fn try_wait_for_json_matching(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
    predicate: impl Fn(&serde_json::Value) -> bool,
    timeout: Duration,
) -> Option<serde_json::Value> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match try_read_next_json_matching(stream, read_buffer, &predicate) {
            Ok(Some(value)) => return Some(value),
            Ok(None) => {}
            Err(_) => return None,
        }
    }
    None
}

fn try_read_next_json_matching(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> Result<Option<serde_json::Value>, String> {
    loop {
        while let Some(newline) = read_buffer.iter().position(|byte| *byte == b'\n') {
            let line = read_buffer.drain(..=newline).collect::<Vec<_>>();
            let trimmed = line
                .split_last().map_or_else(|| line.as_slice(), |(_, rest)| rest);
            if trimmed.is_empty() {
                continue;
            }
            let value: serde_json::Value = serde_json::from_slice(trimmed)
                .map_err(|err| format!("socket JSON decode failed: {err}; bytes={trimmed:?}"))?;
            if !predicate(&value) {
                continue;
            }
            return Ok(Some(value));
        }

        let mut chunk = [0; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return Err("persistent socket closed while waiting for response".into()),
            Ok(n) => read_buffer.extend_from_slice(&chunk[..n]),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(None);
            }
            Err(err) => return Err(format!("persistent socket read failed: {err}")),
        }
    }
}

fn write_watchmanconfig(root: &Path, contents: &[u8]) {
    fs::write(root.join(".watchmanconfig"), contents)
        .unwrap_or_else(|err| panic!("cannot write .watchmanconfig in {}: {err}", root.display()));
}

/// Extracts the watched root from a `watch` or `watch-project` response.
fn watch_path(response: &serde_json::Value) -> PathBuf {
    PathBuf::from(
        response["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    )
}

async fn query(
    client: &watchman::Client,
    root: &Path,
    spec: serde_json::Value,
) -> serde_json::Value {
    request_json(client, vec![json!("query"), json!(root), spec]).await
}

/// Collects the responses a scenario compares, keyed by label.
#[derive(Default)]
struct Observations(serde_json::Map<String, serde_json::Value>);

impl Observations {
    /// Stores `value` under `label` and hands it back for further use.
    fn record<T: serde::Serialize>(&mut self, label: &str, value: T) -> T {
        let encoded = serde_json::to_value(&value).expect("observation should serialize");
        let previous = self.0.insert(label.to_string(), encoded);
        assert!(previous.is_none(), "observation {label} was recorded twice");
        value
    }

    fn into_snapshot(self) -> serde_json::Value {
        serde_json::Value::Object(self.0)
    }
}
