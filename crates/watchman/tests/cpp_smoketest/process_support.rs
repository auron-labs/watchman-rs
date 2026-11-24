use super::*;

/// Permission-denied behavior is unobservable to root, so those scenarios fail
/// loudly instead of silently comparing readable files.
pub(crate) fn assert_not_root(what: &str) {
    require_prerequisite(
        nix::unistd::geteuid().as_raw() != 0,
        &format!("{what} requires a non-root user"),
    );
}

/// The `PARITY_SKIP` marker makes the parity result check reject a run whose
/// prerequisite is missing.
pub(crate) fn require_prerequisite(met: bool, what: &str) {
    assert!(met, "PARITY_SKIP: {what}");
}

pub(crate) fn signal_daemon(daemon: &ChildGuard, signal: Signal) {
    let pid = nix::unistd::Pid::from_raw(daemon.child.id().try_into().expect("pid should fit"));
    nix::sys::signal::kill(pid, signal).unwrap_or_else(|err| {
        panic!(
            "cannot send {signal} to {} daemon: {err}",
            daemon.implementation
        )
    });
}

pub(crate) struct ScenarioPaths {
    pub(crate) base: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) sock: PathBuf,
    pub(crate) log: PathBuf,
    pub(crate) state: PathBuf,
    pub(crate) pid: PathBuf,
    _dir: tempfile::TempDir,
}

/// A fresh scenario directory with a watchman-managed runtime directory for the
/// listener socket.
pub(crate) fn scenario_paths() -> ScenarioPaths {
    let (dir, base) = common::temp_root();
    fs::create_dir_all(base.join("root")).unwrap();
    ScenarioPaths {
        root: base.join("root"),
        sock: common::runtime_dir(&base).join("s"),
        log: base.join("log"),
        state: base.join("st"),
        pid: base.join("pid"),
        base,
        _dir: dir,
    }
}

pub(crate) struct ChildGuard {
    pub(crate) implementation: &'static str,
    pub(crate) log: PathBuf,
    pub(crate) child: Child,
}

impl ChildGuard {
    pub(crate) fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().expect("try_wait should succeed")
    }

    pub(crate) fn wait(&mut self, timeout: Duration) {
        let exited = common::poll_until(timeout, || self.try_wait().is_some());
        assert!(
            exited,
            "{} process did not exit within {timeout:?}; log {}: {}",
            self.implementation,
            self.log.display(),
            self.log_contents()
        );
    }

    pub(crate) fn wait_for_shutdown(&mut self) {
        self.wait(parity_shutdown_timeout());
    }

    fn log_contents(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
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

pub(crate) fn spawn_daemon(implementation: &Implementation, paths: &ScenarioPaths) -> ChildGuard {
    spawn_daemon_with(implementation, paths, daemon_args(paths), &[])
}

pub(crate) fn spawn_daemon_with(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    args: Vec<String>,
    envs: &[(&str, &Path)],
) -> ChildGuard {
    begin_parity_trace(implementation, paths);
    // Rust only mutates an existing explicit socket parent when it carries its
    // runtime marker, which the C++ oracle ignores.
    common::runtime_dir(&paths.base);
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

pub(crate) fn start_daemon(implementation: &Implementation, paths: &ScenarioPaths) -> ChildGuard {
    let mut daemon = spawn_daemon(implementation, paths);
    wait_for_socket(&mut daemon, &paths.sock);
    daemon
}

pub(crate) async fn connect_client(
    implementation: &Implementation,
    paths: &ScenarioPaths,
) -> watchman::Client {
    connect_named_client(implementation, paths, "client").await
}

pub(crate) async fn connect_named_client(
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

pub(crate) struct CliInvocation<'a> {
    op: &'a str,
    bin: &'a Path,
    args: &'a [&'a str],
    stdin: Option<&'a [u8]>,
    cwd: Option<&'a Path>,
}

pub(crate) fn cli_launch_failure(op: &str, args: &[&str], err: &std::io::Error) -> ! {
    panic!("CLI {op} {args:?} failed to launch: {err}")
}

impl CliInvocation<'_> {
    pub(crate) fn run(
        &self,
        trace_request: serde_json::Value,
        expect_success: bool,
    ) -> std::process::Output {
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

pub(crate) fn run_cli_json_request(bin: &Path, args: &[&str]) -> serde_json::Value {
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

pub(crate) fn run_cli_json_request_in_dir(
    bin: &Path,
    args: &[&str],
    cwd: &Path,
) -> serde_json::Value {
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

pub(crate) fn run_cli_raw_request(bin: &Path, args: &[&str]) -> serde_json::Value {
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

pub(crate) fn run_cli_json_command(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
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

pub(crate) fn run_json_command(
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

pub(crate) fn run_json_request(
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

pub(crate) fn run_cli_bser_stdin_command(
    bin: &Path,
    args: &[&str],
    stdin: &[u8],
) -> serde_json::Value {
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
        "decoded": decode_bser_response(&output.stdout).expect("BSER stdin response should decode"),
    });
    record_parity_trace("cli.bser_stdin", json!({"args": args}), value.clone());
    value
}

pub(crate) fn run_cli_json_command_failure(
    bin: &Path,
    args: &[&str],
    stdin: &[u8],
) -> serde_json::Value {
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

pub(crate) fn run_cli_bser_request(bin: &Path, args: &[&str]) -> serde_json::Value {
    let call = CliInvocation {
        op: "cli.bser_request",
        bin,
        args,
        stdin: None,
        cwd: None,
    };
    let output = call.run(json!({"args": args}), true);
    let value = decode_bser_response(&output.stdout)
        .unwrap_or_else(|err| panic!("CLI BSER decode failed for {args:?}: {err}"));
    record_parity_trace("cli.bser_request", json!({"args": args}), value.clone());
    value
}

pub(crate) fn run_cli_request_failure(bin: &Path, args: &[&str]) -> serde_json::Value {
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

pub(crate) fn summarize_encoding_failure(output: &std::process::Output) -> serde_json::Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    json!({
        "status": output.status.code(),
        "contains_invalid_encoding": stderr.contains("Invalid encoding 'bser-v1'"),
        "contains_supported_encodings": stderr.contains("json, bser or bser-v2"),
    })
}

pub(crate) fn shutdown_via_cli(
    implementation: &Implementation,
    paths: &ScenarioPaths,
) -> serde_json::Value {
    run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    )
}

pub(crate) fn run_socket_bser_command(sock: &Path, request: &[u8]) -> serde_json::Value {
    let mut stream = common::connect_unix_stream(sock);
    set_read_timeout(&stream, Duration::from_secs(2));
    stream
        .write_all(request)
        .unwrap_or_else(|err| panic!("socket BSER write failed: {err}"));

    if let Some(response) = common::read_bser_frame(&mut stream, parity_socket_response_timeout()) {
        let value = json!({
            "closed_without_response": false,
            "uses_v1_framing": response.starts_with(&[0, 1]),
            "uses_v2_framing": response.starts_with(&[0, 2]),
            "decoded": decode_bser_response(&response).expect("BSER response should decode"),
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

pub(crate) fn set_read_timeout(stream: &StdUnixStream, timeout: Duration) {
    stream
        .set_read_timeout(Some(timeout))
        .expect("socket read timeout should be settable");
}

/// Waits for the daemon's socket to accept connections, failing if the process
/// exits first.
pub(crate) fn wait_for_socket(daemon: &mut ChildGuard, sock: &Path) {
    let ready = common::poll_until(parity_wait_timeout(), || {
        if let Some(status) = daemon.try_wait() {
            panic!(
                "{} daemon exited before becoming connectable with status {status}. log {}:\n{}",
                daemon.implementation,
                daemon.log.display(),
                daemon.log_contents()
            );
        }
        StdUnixStream::connect(sock).is_ok()
    });
    assert!(
        ready,
        "{} daemon did not become connectable on {} within timeout. log {}:\n{}",
        daemon.implementation,
        sock.display(),
        daemon.log.display(),
        daemon.log_contents()
    );
}

pub(crate) fn wait_for_file(path: &Path) {
    common::wait_until_for(
        &format!("{} to exist", path.display()),
        parity_wait_timeout(),
        || path.exists(),
    );
}

pub(crate) fn wait_for_file_contains(path: &Path, wanted: &str) {
    let mut last = String::new();
    let found = common::poll_until(parity_wait_timeout(), || {
        last = fs::read_to_string(path).unwrap_or_default();
        last.contains(wanted)
    });
    assert!(
        found,
        "timed out waiting for {wanted} in {}. last contents:\n{last}",
        path.display()
    );
}

pub(crate) fn is_unilateral(value: &serde_json::Value) -> bool {
    value
        .get("unilateral")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// A newline-delimited JSON connection to the daemon. Unterminated bytes stay
/// buffered across read timeouts, so a response is never split or lost.
pub(crate) struct JsonSession {
    reader: std::io::BufReader<StdUnixStream>,
    pending: Vec<u8>,
}

impl JsonSession {
    pub(crate) fn connect(path: &Path) -> Self {
        let stream = common::connect_unix_stream(path);
        set_read_timeout(&stream, Duration::from_millis(250));
        Self::from_stream(stream)
    }

    pub(crate) fn from_stream(stream: StdUnixStream) -> Self {
        Self {
            reader: std::io::BufReader::new(stream),
            pending: Vec::new(),
        }
    }

    pub(crate) fn read_bser_frame(&mut self) -> Option<Vec<u8>> {
        common::read_bser_frame(&mut self.reader, parity_wait_timeout())
    }

    /// Sends one request and returns the first response that is not a
    /// unilateral notification.
    pub(crate) fn request(&mut self, request: impl AsRef<[u8]>) -> serde_json::Value {
        let request = request.as_ref();
        self.send(request);
        let response = self.read_matching(|value| !is_unilateral(value));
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

    pub(crate) fn request_json(&mut self, request: &serde_json::Value) -> serde_json::Value {
        self.request(serde_json::to_vec(request).expect("request should serialize"))
    }

    /// Like [`Self::request`], also returning the unilateral packets that
    /// arrived before the response and during the quiet period after it.
    pub(crate) fn request_collect_packets(
        &mut self,
        request: &serde_json::Value,
    ) -> (serde_json::Value, Vec<serde_json::Value>) {
        let request = serde_json::to_vec(request).expect("request should serialize");
        self.send(&request);
        let mut packets = Vec::new();
        let response = loop {
            let value = self.read_matching(|_| true);
            if !is_unilateral(&value) {
                break value;
            }
            packets.push(value);
        };
        while let Some(value) = self.try_read_matching(|_| true, Duration::from_millis(250)) {
            packets.push(value);
        }
        record_parity_trace(
            "socket.json_request_collect_packets",
            json!({
                "raw_request": String::from_utf8_lossy(&request),
                "wire_request": trace_bytes(&request),
            }),
            json!({"response": response.clone(), "packets": packets.clone()}),
        );
        (response, packets)
    }

    /// Waits for the next unilateral notification.
    pub(crate) fn read_unilateral(&mut self) -> serde_json::Value {
        self.read_matching(is_unilateral)
    }

    pub(crate) fn read_matching(
        &mut self,
        predicate: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        self.try_read_matching(&predicate, parity_wait_timeout())
            .unwrap_or_else(|| panic!("timed out waiting for persistent socket JSON response"))
    }

    /// The next message accepted by `predicate`, or `None` if none arrives
    /// within `timeout`. A closed or undecodable stream panics: it is not an
    /// absence of messages.
    pub(crate) fn try_read_matching(
        &mut self,
        predicate: impl Fn(&serde_json::Value) -> bool,
        timeout: Duration,
    ) -> Option<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let read = self.reader.read_until(b'\n', &mut self.pending);
            match read {
                Ok(0) => panic!("persistent socket closed while waiting for response"),
                Ok(_) if self.pending.last() != Some(&b'\n') => {
                    panic!("persistent socket closed mid-message: {:?}", self.pending)
                }
                Ok(_) => {
                    let line = std::mem::take(&mut self.pending);
                    let line = line.trim_ascii();
                    if line.is_empty() {
                        continue;
                    }
                    let value: serde_json::Value =
                        serde_json::from_slice(line).unwrap_or_else(|err| {
                            panic!("socket JSON decode failed: {err}; bytes={line:?}")
                        });
                    if predicate(&value) {
                        return Some(value);
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(err) => panic!("persistent socket read failed: {err}"),
            }
        }
        None
    }

    fn send(&mut self, request: &[u8]) {
        let stream = self.reader.get_mut();
        stream
            .write_all(request)
            .and_then(|()| stream.write_all(b"\n"))
            .expect("socket request write should succeed");
    }
}

/// Connects to the socket (retrying until it accepts), sends one request once,
/// and returns its response.
pub(crate) fn wait_for_socket_json_response(
    path: &Path,
    request: &serde_json::Value,
) -> serde_json::Value {
    let mut session = JsonSession::connect(path);
    session.send(&serde_json::to_vec(request).expect("request should serialize"));
    session
        .try_read_matching(
            |value| !is_unilateral(value),
            parity_socket_response_timeout(),
        )
        .unwrap_or_else(|| {
            panic!(
                "timed out waiting for socket response on {}",
                path.display()
            )
        })
}

pub(crate) fn wait_for_watch_list(
    bin: &Path,
    sock: &Path,
    predicate: impl Fn(&[serde_json::Value]) -> bool,
    description: &str,
) -> serde_json::Value {
    let mut last = serde_json::Value::Null;
    let matched = common::poll_until(parity_wait_timeout(), || {
        last = normalize_watch_list_response(run_cli_json_request(
            bin,
            &["--sockname", sock.to_str().unwrap(), "watch-list"],
        ));
        let roots = last
            .get("roots")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        predicate(&roots)
    });
    assert!(
        matched,
        "timed out waiting for {description}; last watch-list: {}",
        serde_json::to_string_pretty(&last).unwrap()
    );
    last
}

pub(crate) fn write_watchmanconfig(root: &Path, contents: &[u8]) {
    fs::write(root.join(".watchmanconfig"), contents)
        .unwrap_or_else(|err| panic!("cannot write .watchmanconfig in {}: {err}", root.display()));
}

pub(crate) fn watch_path(response: &serde_json::Value) -> PathBuf {
    PathBuf::from(
        response["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    )
}

pub(crate) async fn query(
    client: &watchman::Client,
    root: &Path,
    spec: serde_json::Value,
) -> serde_json::Value {
    request_json(client, vec![json!("query"), json!(root), spec]).await
}

#[derive(Default)]
pub(crate) struct Observations(serde_json::Map<String, serde_json::Value>);

impl Observations {
    pub(crate) fn record<T: serde::Serialize>(&mut self, label: &str, value: T) -> T {
        let encoded = serde_json::to_value(&value).expect("observation should serialize");
        let previous = self.0.insert(label.to_string(), encoded);
        assert!(previous.is_none(), "observation {label} was recorded twice");
        value
    }

    pub(crate) fn into_snapshot(self) -> serde_json::Value {
        serde_json::Value::Object(self.0)
    }
}
