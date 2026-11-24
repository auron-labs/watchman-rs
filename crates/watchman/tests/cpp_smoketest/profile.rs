use super::*;
use sha2::{Digest, Sha256};
use std::io::Read;

pub(crate) const COMPATIBILITY_PROFILE: &str =
    include_str!("../../../../docs/compatibility-profile.json");

// Parsed strictly: an unreviewed key in the profile fails the gate. The
// modern-oracle section is validated by scripts/modern-watchman-oracle.py.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompatibilityProfile {
    schema_version: u64,
    profile: String,
    primary_target: String,
    modern_oracle: serde_json::Value,
    claim: String,
    oracle: OracleProfile,
    macos_oracle: MacosOracleProfile,
    supported_hosts: Vec<CompatibilityHost>,
    evidence_hosts: Vec<CompatibilityEvidenceHost>,
    rust_revision: RustRevision,
    independent_consumers: Vec<IndependentConsumerProfile>,
    relevant_defaults: RelevantDefaults,
    configuration: ConfigurationProfile,
    discovery: DiscoveryProfile,
    protocol: ProtocolProfile,
    test_configuration: TestConfiguration,
    explicit_exclusions: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OracleProfile {
    project: String,
    version: String,
    source_revision: String,
    buildinfo: String,
    build_features: Vec<String>,
    distribution: String,
    package_sha256: String,
    executable_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MacosOracleProfile {
    repository: String,
    source_revision: String,
    version: String,
    installer: String,
    build_command: String,
    receipt: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompatibilityHost {
    os: String,
    architecture: String,
    watcher: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompatibilityEvidenceHost {
    os: String,
    architecture: String,
    runner: String,
    oracle: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RustRevision {
    source_revision: String,
    toolchain: String,
    build_features: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IndependentConsumerProfile {
    language: String,
    package: String,
    version: String,
    entry_point: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelevantDefaults {
    root_files: Vec<String>,
    default_socket: String,
    statefile: String,
    query_lock_timeout_ms: u64,
    sync_timeout_ms: u64,
    settle_ms: u64,
    max_request_frame_bytes: u64,
    pending_unilateral_events: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfigurationProfile {
    supported_sources: Vec<String>,
    unsupported_sources: Vec<String>,
    root_admission: RootAdmissionProfile,
    root_local: RootLocalConfigurationProfile,
    global_reload: String,
    malformed_file_behavior: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RootAdmissionProfile {
    keys: Vec<String>,
    default_root_files: Vec<String>,
    default_enforce_root_files: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RootLocalConfigurationProfile {
    ignore_dirs_default: Vec<String>,
    ignore_vcs_default: Vec<String>,
    settle_default_ms: u64,
    reload: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiscoveryProfile {
    unix_request_precedence: Vec<String>,
    published_file: String,
    published_file_format: String,
    auto_spawn: String,
    inherited_listener: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProtocolProfile {
    encodings: Vec<String>,
    supported_commands: Vec<String>,
    advertised_capabilities: Vec<String>,
    platform_native_watcher_capabilities: Vec<NativeWatcherCapability>,
    omitted_optional_capabilities: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeWatcherCapability {
    os: String,
    capability: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TestConfiguration {
    harness: String,
    gate_test: String,
    oracle_environment: String,
    command: String,
    cargo_command: String,
    semantic_attempts: u64,
    readiness_timeout_seconds: u64,
    socket_response_timeout_seconds: u64,
    shutdown_timeout_seconds: u64,
    required_scenarios: Vec<String>,
    approved_skips: Vec<String>,
    first_failure_trace: String,
}

pub(crate) fn required_cpp_bin() -> PathBuf {
    let value = std::env::var_os("WATCHMAN_CPP_BIN")
        .expect("WATCHMAN_CPP_BIN must name the pinned upstream executable");
    let path = PathBuf::from(value);
    assert!(
        path.is_absolute(),
        "WATCHMAN_CPP_BIN must be an absolute path: {}",
        path.display()
    );
    assert!(
        path.is_file(),
        "WATCHMAN_CPP_BIN is not an executable file: {}",
        path.display()
    );
    assert!(
        fs::metadata(&path)
            .expect("WATCHMAN_CPP_BIN metadata should be readable")
            .permissions()
            .mode()
            & 0o111
            != 0,
        "WATCHMAN_CPP_BIN is not executable: {}",
        path.display()
    );
    path
}

pub(crate) fn validate_parity_binaries(
    oracle: &Path,
    rust_bin: &Path,
    expected_digest: &str,
) -> Result<(), String> {
    if !oracle.is_absolute() {
        return Err("oracle path must be absolute".to_string());
    }
    if !oracle.is_file() {
        return Err(format!("oracle path is not a file: {}", oracle.display()));
    }
    if !rust_bin.is_file() {
        return Err(format!(
            "Rust executable under test is not a file: {}",
            rust_bin.display()
        ));
    }
    if fs::metadata(rust_bin)
        .map_err(|error| format!("cannot inspect Rust executable: {error}"))?
        .permissions()
        .mode()
        & 0o111
        == 0
    {
        return Err(format!(
            "Rust executable under test is not executable: {}",
            rust_bin.display()
        ));
    }

    let oracle_canonical =
        fs::canonicalize(oracle).map_err(|error| format!("cannot canonicalize oracle: {error}"))?;
    let rust_canonical = fs::canonicalize(rust_bin)
        .map_err(|error| format!("cannot canonicalize Rust executable: {error}"))?;
    if oracle_canonical == rust_canonical {
        return Err("oracle is the Rust executable under test".to_string());
    }

    let actual_digest = executable_sha256(oracle)?;
    if actual_digest != expected_digest {
        return Err(format!(
            "oracle digest mismatch: expected {expected_digest}, got {actual_digest}"
        ));
    }
    if executable_sha256(rust_bin)? == actual_digest {
        return Err("Rust executable under test has the oracle digest".to_string());
    }
    Ok(())
}

fn oracle_script(args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/modern-watchman-oracle.py"))
        .args(args)
        .output()
}

/// Runs the oracle script, which validates `WATCHMAN_CPP_BIN` against its
/// source/build receipt, and returns the digest it prints.
fn oracle_receipt_digest(args: &[&str]) -> Result<String, String> {
    let output =
        oracle_script(args).map_err(|error| format!("cannot validate the oracle: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(crate) fn executable_sha256(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let read = file
            .read(&mut chunk)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Capabilities the pinned oracle advertises that this daemon deliberately
/// omits; every other advertised capability must match between the two.
pub(crate) fn omitted_optional_capabilities() -> Vec<String> {
    compatibility_profile()
        .protocol
        .omitted_optional_capabilities
}

pub(crate) fn compatibility_profile() -> CompatibilityProfile {
    serde_json::from_str(COMPATIBILITY_PROFILE)
        .expect("compatibility profile should be valid machine-readable JSON")
}

pub(crate) fn validate_compatibility_profile(profile: &CompatibilityProfile) {
    assert_eq!(
        profile.schema_version, 1,
        "unsupported compatibility profile schema"
    );
    let modern_profile =
        oracle_script(&["profile"]).expect("python3 must validate the modern oracle profile");
    assert!(
        modern_profile.status.success(),
        "modern oracle profile is invalid: {}",
        String::from_utf8_lossy(&modern_profile.stderr)
    );

    assert_sha256("oracle.package_sha256", &profile.oracle.package_sha256);
    assert_sha256(
        "oracle.executable_sha256",
        &profile.oracle.executable_sha256,
    );
    assert_eq!(
        profile.macos_oracle.source_revision,
        profile.oracle.source_revision
    );
    assert_eq!(profile.macos_oracle.version, profile.oracle.version);

    validate_profile_shape(profile);
    validate_hosts(profile);
    validate_independent_consumers(&profile.independent_consumers);
    assert_eq!(
        profile.relevant_defaults.root_files,
        profile.configuration.root_admission.default_root_files,
        "relevant_defaults.root_files and root_admission.default_root_files must agree"
    );
    assert_eq!(
        profile.relevant_defaults.settle_ms, profile.configuration.root_local.settle_default_ms,
        "relevant_defaults.settle_ms and root_local.settle_default_ms must agree"
    );
    validate_protocol(&profile.protocol);
    validate_test_configuration(&profile.test_configuration);
}

/// Destructures every profile section exhaustively, so a key added to the
/// profile (rejected by `deny_unknown_fields`) or to these structs is reviewed
/// here, and requires each declared value to be filled in. Host platforms,
/// native watcher capabilities and the command/capability lists are
/// cross-checked by `validate_hosts` and `validate_protocol`.
pub(crate) fn validate_profile_shape(profile: &CompatibilityProfile) {
    let CompatibilityProfile {
        schema_version: _,
        profile: name,
        primary_target,
        modern_oracle,
        claim,
        oracle,
        macos_oracle,
        supported_hosts: _,
        evidence_hosts,
        rust_revision,
        independent_consumers: _,
        relevant_defaults,
        configuration,
        discovery,
        protocol,
        test_configuration,
        explicit_exclusions,
    } = profile;
    require_filled("profile", &[name, primary_target, claim]);
    assert!(modern_oracle.is_object(), "modern_oracle must be an object");
    require_entries("explicit_exclusions", explicit_exclusions, true);

    let OracleProfile {
        project,
        version,
        source_revision,
        buildinfo,
        build_features,
        distribution,
        package_sha256: _,
        executable_sha256: _,
    } = oracle;
    require_filled(
        "oracle",
        &[project, version, source_revision, buildinfo, distribution],
    );
    require_entries("oracle.build_features", build_features, true);

    let MacosOracleProfile {
        repository,
        source_revision: _,
        version: _,
        installer,
        build_command,
        receipt,
    } = macos_oracle;
    require_filled(
        "macos_oracle",
        &[repository, installer, build_command, receipt],
    );

    for CompatibilityEvidenceHost {
        os: _,
        architecture: _,
        runner,
        oracle,
    } in evidence_hosts
    {
        require_filled("evidence_hosts", &[runner, oracle]);
    }

    let RustRevision {
        source_revision,
        toolchain,
        build_features,
    } = rust_revision;
    require_filled("rust_revision", &[source_revision, toolchain]);
    require_entries("rust_revision.build_features", build_features, false);

    let RelevantDefaults {
        root_files,
        default_socket,
        statefile,
        query_lock_timeout_ms,
        sync_timeout_ms,
        settle_ms: _,
        max_request_frame_bytes,
        pending_unilateral_events,
    } = relevant_defaults;
    require_entries("relevant_defaults.root_files", root_files, true);
    require_filled("relevant_defaults", &[default_socket, statefile]);
    assert_eq!(
        *sync_timeout_ms,
        watchman::pdu::DEFAULT_SYNC_TIMEOUT_MS,
        "relevant_defaults.sync_timeout_ms must equal the client's default sync timeout"
    );
    assert_eq!(
        *max_request_frame_bytes,
        serde_bser::frame::MAX_FRAME_BYTES as u64,
        "relevant_defaults.max_request_frame_bytes must equal the BSER frame limit"
    );
    // The daemon owns these two defaults privately, so only their presence is
    // checkable from an integration test.
    for (field, value) in [
        ("query_lock_timeout_ms", query_lock_timeout_ms),
        ("pending_unilateral_events", pending_unilateral_events),
    ] {
        assert!(*value > 0, "relevant_defaults.{field} must be positive");
    }

    let ConfigurationProfile {
        supported_sources,
        unsupported_sources,
        root_admission,
        root_local,
        global_reload,
        malformed_file_behavior,
    } = configuration;
    require_entries("configuration.supported_sources", supported_sources, true);
    require_entries(
        "configuration.unsupported_sources",
        unsupported_sources,
        true,
    );
    require_filled("configuration", &[global_reload, malformed_file_behavior]);
    let RootAdmissionProfile {
        keys,
        default_root_files: _,
        default_enforce_root_files,
    } = root_admission;
    assert!(
        !default_enforce_root_files,
        "root files are not enforced by default"
    );
    require_entries("root_admission.keys", keys, true);
    let RootLocalConfigurationProfile {
        ignore_dirs_default,
        ignore_vcs_default,
        settle_default_ms: _,
        reload,
    } = root_local;
    require_entries("root_local.ignore_dirs_default", ignore_dirs_default, false);
    require_entries("root_local.ignore_vcs_default", ignore_vcs_default, true);
    require_filled("root_local", &[reload]);

    let DiscoveryProfile {
        unix_request_precedence,
        published_file,
        published_file_format,
        auto_spawn,
        inherited_listener,
    } = discovery;
    require_entries(
        "discovery.unix_request_precedence",
        unix_request_precedence,
        true,
    );
    require_filled(
        "discovery",
        &[
            published_file,
            published_file_format,
            auto_spawn,
            inherited_listener,
        ],
    );

    let ProtocolProfile {
        encodings,
        supported_commands,
        advertised_capabilities,
        platform_native_watcher_capabilities: _,
        omitted_optional_capabilities,
    } = protocol;
    require_entries("protocol.encodings", encodings, true);
    require_entries("protocol.supported_commands", supported_commands, false);
    require_entries(
        "protocol.advertised_capabilities",
        advertised_capabilities,
        false,
    );
    require_entries(
        "protocol.omitted_optional_capabilities",
        omitted_optional_capabilities,
        true,
    );

    let TestConfiguration {
        harness,
        gate_test,
        oracle_environment,
        command,
        cargo_command,
        semantic_attempts: _,
        readiness_timeout_seconds: _,
        socket_response_timeout_seconds: _,
        shutdown_timeout_seconds: _,
        required_scenarios: _,
        approved_skips: _,
        first_failure_trace,
    } = test_configuration;
    require_filled(
        "test_configuration",
        &[
            harness,
            gate_test,
            oracle_environment,
            command,
            cargo_command,
            first_failure_trace,
        ],
    );
}

pub(crate) fn require_filled(context: &str, values: &[&String]) {
    for value in values {
        assert!(!value.is_empty(), "{context} has an empty value");
    }
}

pub(crate) fn require_entries(context: &str, values: &[String], non_empty_list: bool) {
    assert!(
        !non_empty_list || !values.is_empty(),
        "{context} must not be empty"
    );
    assert!(
        values.iter().all(|value| !value.is_empty()),
        "{context} has an empty entry"
    );
}

pub(crate) fn validate_hosts(profile: &CompatibilityProfile) {
    assert!(
        !profile.supported_hosts.is_empty() && !profile.evidence_hosts.is_empty(),
        "the profile must declare supported hosts and evidence hosts"
    );
    for host in &profile.evidence_hosts {
        assert!(
            profile.supported_hosts.iter().any(|supported| {
                supported.os == host.os && supported.architecture == host.architecture
            }),
            "evidence host {} {} is not a declared supported host",
            host.os,
            host.architecture
        );
    }
    for host in &profile.supported_hosts {
        let capability = format!("watcher-{}", host.watcher);
        assert!(
            profile
                .protocol
                .platform_native_watcher_capabilities
                .iter()
                .any(|native| native.os == host.os && native.capability == capability),
            "supported host {} {} lacks the {capability} native watcher capability",
            host.os,
            host.architecture
        );
    }
}

pub(crate) fn validate_independent_consumers(consumers: &[IndependentConsumerProfile]) {
    const PYTHON_REQUIREMENTS: &str =
        include_str!("../../../../tests/compatibility-consumers/requirements.txt");
    const NODE_PACKAGE: &str =
        include_str!("../../../../tests/compatibility-consumers/node/package.json");
    const RUST_MANIFEST: &str =
        include_str!("../../../../tests/compatibility-consumers/rust/Cargo.toml");

    assert!(!consumers.is_empty(), "no independent consumers declared");
    for consumer in consumers {
        let IndependentConsumerProfile {
            language,
            package,
            version,
            entry_point,
        } = consumer;
        assert!(
            !entry_point.is_empty(),
            "{language} consumer declares no entry point"
        );
        let (manifest, pin) = match language.as_str() {
            "python" => (PYTHON_REQUIREMENTS, format!("{package}=={version}")),
            "node" => (NODE_PACKAGE, format!("\"{package}\": \"{version}\"")),
            "rust" => (RUST_MANIFEST, format!("{package} = \"={version}\"")),
            other => panic!("unknown independent consumer language: {other}"),
        };
        assert!(
            manifest.contains(&pin),
            "{language} consumer manifest does not pin {pin}"
        );
    }
}

pub(crate) fn validate_protocol(protocol: &ProtocolProfile) {
    for command in &protocol.supported_commands {
        assert!(
            protocol
                .advertised_capabilities
                .contains(&format!("cmd-{command}")),
            "protocol.supported_commands entry {command} is not advertised as a capability"
        );
    }
    for capability in &protocol.advertised_capabilities {
        if let Some(command) = capability.strip_prefix("cmd-") {
            assert!(
                protocol
                    .supported_commands
                    .iter()
                    .any(|entry| entry == command),
                "advertised command capability {capability} is not in protocol.supported_commands"
            );
        }
    }
    for capability in &protocol.omitted_optional_capabilities {
        assert!(
            !protocol.advertised_capabilities.contains(capability),
            "omitted optional capability is advertised: {capability}"
        );
    }
}

pub(crate) fn validate_test_configuration(configuration: &TestConfiguration) {
    assert!(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(&configuration.harness)
            .is_file(),
        "test_configuration.harness names no file: {}",
        configuration.harness
    );
    assert_eq!(
        configuration.gate_test, GATE_TEST,
        "scripts/check-parity-results.py requires this test's result, so the profile must name it"
    );
    assert_eq!(
        configuration.semantic_attempts, 1,
        "the harness runs each scenario once"
    );
    assert!(
        configuration.approved_skips.is_empty(),
        "the harness cannot honor approved skips"
    );
    assert_eq!(
        Duration::from_secs(configuration.readiness_timeout_seconds),
        WAIT_TIMEOUT
    );
    assert_eq!(
        Duration::from_secs(configuration.socket_response_timeout_seconds),
        SOCKET_RESPONSE_TIMEOUT
    );
    assert_eq!(
        Duration::from_secs(configuration.shutdown_timeout_seconds),
        SHUTDOWN_TIMEOUT
    );

    let declared: HashSet<&str> = configuration
        .required_scenarios
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        declared.len(),
        configuration.required_scenarios.len(),
        "required scenarios must be unique"
    );
    let defined: HashSet<&str> = PARITY_TEST_NAMES.iter().copied().collect();
    let without_test: Vec<_> = declared.difference(&defined).collect();
    let without_declaration: Vec<_> = defined.difference(&declared).collect();
    assert!(
        without_test.is_empty() && without_declaration.is_empty(),
        "required_scenarios must name exactly the tests declared by parity_tests!; \
         declared without a test: {without_test:?}; tests not declared: {without_declaration:?}"
    );
}

pub(crate) fn assert_sha256(field: &str, value: &str) {
    assert!(
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{field} must be a 64-character hexadecimal SHA-256 digest"
    );
}
pub(crate) async fn cpp_parity_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    validate_configured_parity_binaries();
    install_parity_trace_hook();
    LOCK.lock().await
}

pub(crate) fn validate_configured_parity_binaries() {
    static VALIDATION: OnceLock<Result<(), String>> = OnceLock::new();
    let result = VALIDATION.get_or_init(|| {
        let oracle = required_cpp_bin();
        let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
            .map(PathBuf::from)
            .ok_or_else(|| {
                "cargo should provide CARGO_BIN_EXE_watchman for integration tests".to_string()
            })?;
        let profile = compatibility_profile();
        validate_compatibility_profile(&profile);

        let target = std::env::var("WATCHMAN_PARITY_TARGET")
            .unwrap_or_else(|_| profile.primary_target.clone());
        let expected_digest = match (target.as_str(), cfg!(target_os = "macos")) {
            ("modern", _) => oracle_receipt_digest(&["check"])?,
            ("legacy", true) => oracle_receipt_digest(&["check", "--target", "legacy"])?,
            ("legacy", false) => profile.oracle.executable_sha256.clone(),
            _ => return Err(format!("unknown WATCHMAN_PARITY_TARGET: {target}")),
        };
        validate_parity_binaries(&oracle, &rust_bin, &expected_digest)
    });
    if let Err(error) = result {
        panic!("compatibility profile gate failed: {error}");
    }
}

/// The profile's `test_configuration` timeouts must equal these defaults.
pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const SOCKET_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn parity_timeout_env(name: &str, default: Duration) -> Duration {
    match std::env::var(name) {
        Ok(value) => Duration::from_secs(
            value
                .parse()
                .unwrap_or_else(|err| panic!("{name} must be a whole number of seconds: {err}")),
        ),
        Err(std::env::VarError::NotPresent) => default,
        Err(err) => panic!("{name} is not readable: {err}"),
    }
}

pub(crate) fn parity_wait_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_WAIT_TIMEOUT_SECS", WAIT_TIMEOUT))
}

pub(crate) fn parity_socket_response_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| {
        parity_timeout_env(
            "WATCHMAN_PARITY_SOCKET_TIMEOUT_SECS",
            SOCKET_RESPONSE_TIMEOUT,
        )
    })
}

pub(crate) fn parity_shutdown_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| {
        parity_timeout_env("WATCHMAN_PARITY_SHUTDOWN_TIMEOUT_SECS", SHUTDOWN_TIMEOUT)
    })
}
