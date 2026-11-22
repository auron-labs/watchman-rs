/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#![cfg(unix)]
#![recursion_limit = "256"]
#![expect(
    clippy::needless_pass_by_value,
    reason = "response normalizers share one owned `Value -> Value` shape so they compose"
)]

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::FutureExt;
use nix::sys::signal::Signal;
use serde::Deserialize;
use serde_json::json;
use watchman::CanonicalPath;
use watchman::Connector;
use watchman::SubscriptionData;
use watchman::Value as BserValue;
use watchman::fields::NameOnly;
use watchman::fs_detect::detect_watchman_filesystem_type;
use watchman::pdu::SubscribeRequest;

mod common;

use common::write_executable;

const SMOKE_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "cmd-clock",
    "cmd-get-config",
    "cmd-get-pid",
    "cmd-get-sockname",
    "cmd-list-capabilities",
    "cmd-query",
    "cmd-shutdown-server",
    "cmd-trigger",
    "cmd-trigger-del",
    "cmd-trigger-list",
    "cmd-version",
    "cmd-watch-list",
    "cmd-watch-project",
];

const COMPATIBILITY_PROFILE: &str = include_str!("../../../docs/compatibility-profile.json");

// Parsed strictly: an unreviewed key in the profile fails the gate. The
// modern-oracle section is validated by scripts/modern-watchman-oracle.py.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityProfile {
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
struct OracleProfile {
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
struct MacosOracleProfile {
    repository: String,
    source_revision: String,
    version: String,
    installer: String,
    build_command: String,
    receipt: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityHost {
    os: String,
    architecture: String,
    watcher: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityEvidenceHost {
    os: String,
    architecture: String,
    runner: String,
    oracle: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RustRevision {
    source_revision: String,
    toolchain: String,
    build_features: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndependentConsumerProfile {
    language: String,
    package: String,
    version: String,
    entry_point: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RelevantDefaults {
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
struct ConfigurationProfile {
    supported_sources: Vec<String>,
    unsupported_sources: Vec<String>,
    root_admission: RootAdmissionProfile,
    root_local: RootLocalConfigurationProfile,
    global_reload: String,
    malformed_file_behavior: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RootAdmissionProfile {
    keys: Vec<String>,
    default_root_files: Vec<String>,
    default_enforce_root_files: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RootLocalConfigurationProfile {
    ignore_dirs_default: Vec<String>,
    ignore_vcs_default: Vec<String>,
    settle_default_ms: u64,
    reload: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryProfile {
    unix_request_precedence: Vec<String>,
    published_file: String,
    published_file_format: String,
    auto_spawn: String,
    inherited_listener: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtocolProfile {
    encodings: Vec<String>,
    supported_commands: Vec<String>,
    advertised_capabilities: Vec<String>,
    platform_native_watcher_capabilities: Vec<NativeWatcherCapability>,
    omitted_optional_capabilities: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeWatcherCapability {
    os: String,
    capability: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TestConfiguration {
    harness: String,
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

#[test]
#[ignore = "requires the pinned upstream Watchman executable"]
fn compatibility_profile_gate() {
    validate_configured_parity_binaries();
}

fn required_cpp_bin() -> PathBuf {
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

fn validate_parity_binaries(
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

fn executable_sha256(path: &Path) -> Result<String, String> {
    let (tool, args) = if cfg!(target_os = "macos") {
        ("shasum", vec!["-a", "256"])
    } else {
        ("sha256sum", Vec::new())
    };
    let output = Command::new(tool)
        .args(args)
        .arg(path)
        .output()
        .map_err(|error| format!("failed to run {tool}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{tool} failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| format!("{tool} returned no digest for {}", path.display()))
}

#[test]
fn compatibility_profile_is_complete() {
    let profile = compatibility_profile();
    validate_compatibility_profile(&profile);

    println!(
        "COMPATIBILITY_ORACLE_SHA256: {}",
        profile.oracle.executable_sha256
    );
    println!("COMPATIBILITY_RUST_BIN: {}", env!("CARGO_BIN_EXE_watchman"));
    for scenario in &profile.test_configuration.required_scenarios {
        println!("COMPATIBILITY_REQUIRED_SCENARIO: {scenario}");
    }
}

fn compatibility_profile() -> CompatibilityProfile {
    serde_json::from_str(COMPATIBILITY_PROFILE)
        .expect("compatibility profile should be valid machine-readable JSON")
}

/// Checks the profile against the harness, the pinned consumer manifests, and
/// itself: facts that live elsewhere must agree, and the declared scenarios must
/// be exactly the tests defined by `parity_tests!`.
fn validate_compatibility_profile(profile: &CompatibilityProfile) {
    assert_eq!(
        profile.schema_version, 1,
        "unsupported compatibility profile schema"
    );
    let modern_profile = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/modern-watchman-oracle.py"))
        .arg("profile")
        .output()
        .expect("python3 must validate the modern oracle profile");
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
fn validate_profile_shape(profile: &CompatibilityProfile) {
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
    for (field, value) in [
        ("query_lock_timeout_ms", query_lock_timeout_ms),
        ("sync_timeout_ms", sync_timeout_ms),
        ("max_request_frame_bytes", max_request_frame_bytes),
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
            oracle_environment,
            command,
            cargo_command,
            first_failure_trace,
        ],
    );
}

fn require_filled(context: &str, values: &[&String]) {
    for value in values {
        assert!(!value.is_empty(), "{context} has an empty value");
    }
}

fn require_entries(context: &str, values: &[String], non_empty_list: bool) {
    assert!(
        !non_empty_list || !values.is_empty(),
        "{context} must not be empty"
    );
    assert!(
        values.iter().all(|value| !value.is_empty()),
        "{context} has an empty entry"
    );
}

fn validate_hosts(profile: &CompatibilityProfile) {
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

/// Each consumer version the profile claims must be the one the consumer
/// project installs.
fn validate_independent_consumers(consumers: &[IndependentConsumerProfile]) {
    const PYTHON_REQUIREMENTS: &str =
        include_str!("../../../tests/compatibility-consumers/requirements.txt");
    const NODE_PACKAGE: &str =
        include_str!("../../../tests/compatibility-consumers/node/package.json");
    const RUST_MANIFEST: &str =
        include_str!("../../../tests/compatibility-consumers/rust/Cargo.toml");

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

fn validate_protocol(protocol: &ProtocolProfile) {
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

fn validate_test_configuration(configuration: &TestConfiguration) {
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

fn assert_sha256(field: &str, value: &str) {
    assert!(
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{field} must be a 64-character hexadecimal SHA-256 digest"
    );
}

#[test]
fn parity_gate_rejects_same_and_mismatched_oracle_binaries() {
    let rust_bin = std::env::current_exe().expect("test executable should be available");
    let same = validate_parity_binaries(&rust_bin, &rust_bin, "unused").unwrap_err();
    assert!(same.contains("Rust executable under test"));

    let paths = scenario_paths("oracle-mismatch");
    let oracle = paths.base.join("oracle");
    fs::copy(&rust_bin, &oracle).expect("test executable should be copyable");
    let mismatch = validate_parity_binaries(&oracle, &rust_bin, "0".repeat(64).as_str())
        .expect_err("a copied test executable must not match the pinned oracle digest");
    assert!(mismatch.contains("digest mismatch"));
}

async fn cpp_parity_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    validate_configured_parity_binaries();
    install_parity_trace_hook();
    LOCK.lock().await
}

fn validate_configured_parity_binaries() {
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
        if target == "modern" {
            let output = Command::new("python3")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../../scripts/modern-watchman-oracle.py"),
                )
                .arg("check")
                .output()
                .map_err(|error| format!("cannot validate modern oracle: {error}"))?;
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
            }
            let digest = String::from_utf8_lossy(&output.stdout);
            validate_parity_binaries(&oracle, &rust_bin, digest.trim())
        } else if target != "legacy" {
            Err(format!("unknown WATCHMAN_PARITY_TARGET: {target}"))
        } else if cfg!(target_os = "macos") {
            let revision = std::env::var("WATCHMAN_ORACLE_SOURCE_REVISION")
                .map_err(|_| "macOS parity requires WATCHMAN_ORACLE_SOURCE_REVISION".to_string())?;
            if revision != profile.macos_oracle.source_revision {
                return Err(format!(
                    "macOS oracle source revision mismatch: expected {}, got {revision}",
                    profile.macos_oracle.source_revision
                ));
            }
            let digest = executable_sha256(&oracle)?;
            validate_parity_binaries(&oracle, &rust_bin, &digest)
        } else {
            validate_parity_binaries(&oracle, &rust_bin, &profile.oracle.executable_sha256)
        }
    });
    if let Err(error) = result {
        panic!("compatibility profile gate failed: {error}");
    }
}

/// The profile's `test_configuration` timeouts must equal these defaults.
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET_RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

fn parity_timeout_env(name: &str, default: Duration) -> Duration {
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

fn parity_wait_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_WAIT_TIMEOUT_SECS", WAIT_TIMEOUT))
}

fn parity_socket_response_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| {
        parity_timeout_env(
            "WATCHMAN_PARITY_SOCKET_TIMEOUT_SECS",
            SOCKET_RESPONSE_TIMEOUT,
        )
    })
}

fn parity_shutdown_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| {
        parity_timeout_env("WATCHMAN_PARITY_SHUTDOWN_TIMEOUT_SECS", SHUTDOWN_TIMEOUT)
    })
}

/// Needs the pinned Python, Node, and Rust Watchman clients (see
/// scripts/run-independent-watchman-consumers.sh).
async fn run_independent_consumers_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("independent-consumers-{}", implementation.name()));
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("consumer.txt"), b"consumer evidence\n")
        .expect("consumer fixture should be writable");

    let mut daemon = start_daemon(&implementation, &paths);
    let runner = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/run-independent-watchman-consumers.sh");
    let output = Command::new(runner)
        .arg(&paths.sock)
        .arg(&paths.root)
        .output()
        .expect("independent consumer runner should launch");
    assert!(
        output.status.success(),
        "{} independent consumers failed: stdout={} stderr={}",
        implementation.name(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let shutdown = shutdown_via_cli(&implementation, &paths);
    assert!(shutdown.get("shutdown-server").is_some());
    daemon.wait_for_shutdown();
    json!({"consumers_passed": true})
}

/// Declares one `#[ignore]`d test per scenario: both daemons run it and the
/// normalized snapshots must match. The test names are the scenario names
/// declared by docs/compatibility-profile.json and matched by
/// scripts/check-parity-results.py.
macro_rules! parity_tests {
    ($($test:ident => $scenario:ident,)*) => {
        $(
            #[tokio::test]
            #[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
            async fn $test() {
                let _guard = cpp_parity_test_lock().await;
                assert_cpp_rust_scenario_matches(stringify!($scenario), $scenario).await;
            }
        )*

        const PARITY_TEST_NAMES: &[&str] = &[$(stringify!($test)),*];
    };
}

parity_tests! {
    cpp_and_rust_daemons_match_on_smoke_scenario => run_smoke_scenario,
    cpp_and_rust_daemons_match_on_info_surface_scenario => run_info_surface_scenario,
    cpp_and_rust_daemons_match_on_get_config_surface_scenario => run_get_config_surface_scenario,
    cpp_and_rust_daemons_match_on_clock_surface_scenario => run_clock_surface_scenario,
    cpp_and_rust_daemons_match_on_watch_project_root_files_scenario => run_watch_project_root_files_scenario,
    cpp_and_rust_daemons_match_on_watch_identity_scenario => run_watch_identity_scenario,
    cpp_and_rust_daemons_match_on_watch_canonicalization_scenario => run_watch_canonicalization_scenario,
    cpp_and_rust_daemons_match_on_watch_admission_config_scenario => run_watch_admission_config_scenario,
    cpp_and_rust_daemons_match_on_absolute_root_contract_scenario => run_absolute_root_contract_scenario,
    cpp_and_rust_daemons_match_on_invalid_watchmanconfig_scenario => run_invalid_watchmanconfig_scenario,
    cpp_and_rust_daemons_match_on_watched_root_removal_scenario => run_watched_root_removal_scenario,
    cpp_and_rust_daemons_match_on_ignore_behavior_scenario => run_ignore_behavior_scenario,
    cpp_and_rust_daemons_match_on_case_change_scenario => run_case_change_scenario,
    cpp_and_rust_daemons_match_on_idle_reap_reload_scenario => run_idle_reap_reload_scenario,
    cpp_and_rust_daemons_match_on_idle_reap_blocker_scenario => run_idle_reap_blocker_scenario,
    cpp_and_rust_daemons_match_on_log_validation_scenario => run_log_validation_scenario,
    cpp_and_rust_daemons_match_on_log_session_surface_scenario => run_log_session_surface_scenario,
    cpp_and_rust_daemons_match_on_gc_age_out_scenario => run_gc_age_out_scenario,
    cpp_and_rust_daemons_match_on_trigger_execution_scenario => run_trigger_execution_scenario,
    cpp_and_rust_daemons_match_on_capability_surface_scenario => run_capability_surface_scenario,
    cpp_and_rust_daemons_match_on_watcher_runtime_scenario => run_watcher_runtime_scenario,
    cpp_and_rust_daemons_match_on_admin_debug_surface_scenario => run_admin_debug_surface_scenario,
    cpp_and_rust_daemons_match_on_debug_subscription_poison_scenario => run_debug_subscription_poison_scenario,
    cpp_and_rust_daemons_match_on_subscription_delivery_scenario => run_subscription_delivery_scenario,
    cpp_and_rust_daemons_match_on_subscription_state_sync_scenario => run_subscription_state_sync_scenario,
    cpp_and_rust_daemons_match_on_subscription_drop_state_scenario => run_subscription_drop_state_scenario,
    cpp_and_rust_daemons_match_on_subscription_defer_vcs_scenario => run_subscription_defer_vcs_scenario,
    cpp_and_rust_daemons_match_on_subscription_validation_scenario => run_subscription_validation_scenario,
    cpp_and_rust_daemons_match_on_query_semantics_scenario => run_query_semantics_scenario,
    cpp_and_rust_daemons_match_on_query_content_sha1hex_scenario => run_query_content_sha1hex_scenario,
    cpp_and_rust_daemons_match_on_query_glob_surface_scenario => run_query_glob_surface_scenario,
    cpp_and_rust_daemons_match_on_query_path_generator_scenario => run_query_path_generator_scenario,
    cpp_and_rust_daemons_match_on_query_dedup_results_scenario => run_query_dedup_results_scenario,
    cpp_and_rust_daemons_match_on_query_suffix_generator_scenario => run_query_suffix_generator_scenario,
    cpp_and_rust_daemons_match_on_find_command_scenario => run_find_command_scenario,
    cpp_and_rust_daemons_match_on_find_pcre_surface_scenario => run_find_pcre_surface_scenario,
    cpp_and_rust_daemons_match_on_two_deep_find_metadata_scenario => run_two_deep_find_metadata_scenario,
    cpp_and_rust_daemons_match_on_empty_expression_deletion_scenario => run_empty_expression_deletion_scenario,
    cpp_and_rust_daemons_match_on_permission_denied_scenario => run_permission_denied_scenario,
    cpp_and_rust_daemons_match_on_fields_contract_scenario => run_fields_contract_scenario,
    cpp_and_rust_daemons_match_on_type_expression_scenario => run_type_expression_scenario,
    cpp_and_rust_daemons_match_on_size_expression_scenario => run_size_expression_scenario,
    cpp_and_rust_daemons_match_on_big_file_size_scenario => run_big_file_size_scenario,
    cpp_and_rust_daemons_match_on_big_query_payload_scenario => run_big_query_payload_scenario,
    cpp_and_rust_daemons_match_on_dirname_depth_scenario => run_dirname_depth_scenario,
    cpp_and_rust_daemons_match_on_remove_flow_scenario => run_remove_flow_scenario,
    cpp_and_rust_daemons_match_on_glob_mutation_validation_scenario => run_glob_mutation_validation_scenario,
    cpp_and_rust_binaries_match_on_unknown_command_cli_scenario => run_unknown_command_cli_scenario,
    cpp_and_rust_daemons_match_on_since_relative_root_scenario => run_since_relative_root_scenario,
    cpp_and_rust_daemons_match_on_path_churn_scenario => run_path_churn_scenario,
    cpp_and_rust_daemons_match_on_query_name_expression_scenario => run_query_name_expression_scenario,
    cpp_and_rust_daemons_match_on_query_match_expression_scenario => run_query_match_expression_scenario,
    cpp_and_rust_daemons_match_on_query_option_validation_scenario => run_query_option_validation_scenario,
    cpp_and_rust_daemons_match_on_query_invalid_expression_scenario => run_query_invalid_expression_scenario,
    cpp_and_rust_daemons_match_on_query_exists_and_multislash_scenario => run_query_exists_and_multislash_scenario,
    cpp_and_rust_daemons_match_on_local_saved_state_config_validation_scenario => run_local_saved_state_config_validation_scenario,
    cpp_and_rust_daemons_match_on_watch_del_all_teardown_scenario => run_watch_del_all_teardown_scenario,
    cpp_and_rust_daemons_match_on_trigger_definition_surface_scenario => run_trigger_definition_surface_scenario,
    cpp_and_rust_daemons_match_on_trigger_registration_validation_scenario => run_trigger_registration_validation_scenario,
    cpp_and_rust_daemons_match_on_auth_drop_privs_scenario => run_auth_drop_privs_scenario,
    cpp_and_rust_daemons_match_on_trigger_since_env_scenario => run_trigger_since_env_scenario,
    cpp_and_rust_daemons_match_on_trigger_contract_surface_scenario => run_trigger_contract_surface_scenario,
    cpp_and_rust_daemons_match_on_since_command_surface_scenario => run_since_command_surface_scenario,
    cpp_and_rust_daemons_match_on_since_fresh_instance_scenario => run_since_fresh_instance_scenario,
    cpp_and_rust_daemons_match_on_named_cursor_contract_scenario => run_named_cursor_contract_scenario,
    cpp_and_rust_daemons_match_on_query_recrawl_warning_scenario => run_query_recrawl_warning_scenario,
    cpp_and_rust_daemons_match_on_force_recrawl_recovery_scenario => run_force_recrawl_recovery_scenario,
    cpp_and_rust_daemons_match_on_request_id_surface_scenario => run_request_id_surface_scenario,
    cpp_and_rust_daemons_match_on_query_debug_cookie_surface_scenario => run_query_debug_cookie_surface_scenario,
    cpp_and_rust_daemons_match_on_git_always_include_directories_scope_scenario => run_git_always_include_directories_scope_scenario,
    cpp_and_rust_daemons_match_on_cli_request_scenario => run_cli_request_scenario,
    cpp_and_rust_daemons_match_on_json_command_stdin_surface_scenario => run_json_command_stdin_surface_scenario,
    cpp_and_rust_daemons_match_on_cli_autospawn_scenario => run_cli_autospawn_scenario,
    cpp_and_rust_daemons_match_on_short_alias_cli_scenario => run_short_alias_cli_scenario,
    cpp_and_rust_binaries_match_on_version_flag_scenario => run_version_flag_scenario,
    cpp_and_rust_daemons_match_on_daemon_lifecycle_scenario => run_daemon_lifecycle_scenario,
    cpp_and_rust_daemons_match_on_inetd_lifecycle_scenario => run_inetd_lifecycle_scenario,
    cpp_and_rust_daemons_match_on_no_save_state_restart_scenario => run_no_save_state_restart_scenario,
    cpp_and_rust_daemons_match_on_watch_del_no_save_state_persistence_scenario => run_watch_del_no_save_state_persistence_scenario,
    cpp_and_rust_daemons_match_on_watch_del_all_no_save_state_persistence_scenario => run_watch_del_all_no_save_state_persistence_scenario,
    cpp_and_rust_daemons_match_on_error_surface_scenario => run_error_surface_scenario,
    cpp_and_rust_daemons_match_on_scm_saved_state_scenario => run_scm_saved_state_scenario,
    cpp_and_rust_daemons_match_on_hg_scm_query_scenario => run_hg_scm_query_scenario,
    cpp_and_rust_daemons_match_on_hg_scm_subscription_scenario => run_hg_scm_subscription_scenario,
    cpp_and_rust_daemons_match_on_hg_scm_state_notification_scenario => run_hg_scm_state_notification_scenario,
    cpp_and_rust_daemons_match_on_subscription_disconnect_cleanup_scenario => run_subscription_disconnect_cleanup_scenario,
    cpp_and_rust_daemons_match_on_subscription_recrawl_warning_scenario => run_subscription_recrawl_warning_scenario,
    cpp_and_rust_daemons_match_on_trigger_restart_scenario => run_trigger_restart_scenario,
    cpp_and_rust_daemons_match_on_trigger_del_persistence_scenario => run_trigger_del_persistence_scenario,
    cpp_and_rust_daemons_match_on_trigger_recrawl_scenario => run_trigger_recrawl_scenario,
    cpp_and_rust_daemons_match_on_trigger_overlap_scenario => run_trigger_overlap_scenario,
    cpp_and_rust_daemons_accept_pinned_independent_consumers => run_independent_consumers_scenario,
    cpp_and_rust_daemons_match_on_live_cli_scenario => run_live_cli_scenario,
    cpp_and_rust_daemons_match_on_query_inventory_scenario => run_query_inventory_scenario,
}

#[derive(Clone)]
enum Implementation {
    Rust { bin: PathBuf },
    Cpp { bin: PathBuf },
}

impl Implementation {
    fn name(&self) -> &'static str {
        match self {
            Self::Rust { .. } => "rust",
            Self::Cpp { .. } => "cpp",
        }
    }

    fn bin(&self) -> &Path {
        match self {
            Self::Rust { bin } | Self::Cpp { bin } => bin.as_path(),
        }
    }

    fn daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        let mut args = vec!["--foreground".to_string()];
        args.extend(self.listener_and_state_args(paths));
        args
    }

    fn inetd_daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        let mut args = vec!["--foreground".to_string(), "--inetd".to_string()];
        args.extend(self.listener_and_state_args(paths));
        args
    }

    fn short_alias_daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        let listener_flag = match self {
            Self::Rust { .. } => "-u",
            Self::Cpp { .. } => "-U",
        };
        vec![
            "-f".to_string(),
            listener_flag.to_string(),
            paths.sock.display().to_string(),
            "-o".to_string(),
            paths.log.display().to_string(),
            format!("--statefile={}", paths.state.display()),
            format!("--pidfile={}", paths.pid.display()),
        ]
    }

    fn listener_and_state_args(&self, paths: &ScenarioPaths) -> [String; 4] {
        let listener_flag = match self {
            Self::Rust { .. } => "--unix-listener-path",
            Self::Cpp { .. } => "--sockname",
        };
        [
            format!("{listener_flag}={}", paths.sock.display()),
            format!("--logfile={}", paths.log.display()),
            format!("--statefile={}", paths.state.display()),
            format!("--pidfile={}", paths.pid.display()),
        ]
    }
}

type TraceValue = serde_json::Value;

static PARITY_TRACES: OnceLock<Mutex<HashMap<String, Vec<TraceValue>>>> = OnceLock::new();
static CURRENT_PARITY_TRACE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static PARITY_TRACE_HOOK: OnceLock<()> = OnceLock::new();
static PARITY_TRACE_HOOK_EMITTED: OnceLock<()> = OnceLock::new();

fn trace_bytes(bytes: &[u8]) -> TraceValue {
    json!({"$bytes": bytes})
}

fn begin_parity_trace(implementation: &Implementation, paths: &ScenarioPaths) {
    let key = format!("{}:{}", implementation.name(), paths.base.display());
    let traces = PARITY_TRACES.get_or_init(|| Mutex::new(HashMap::new()));
    if matches!(implementation, Implementation::Rust { .. }) {
        traces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
    traces
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key.clone())
        .or_default();
    *CURRENT_PARITY_TRACE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(key);
}

fn record_parity_trace(operation: &str, request: TraceValue, response: TraceValue) {
    // Keep trace calls explicit at each protocol seam so a failure identifies
    // the operation and preserves its particular raw request/response shape.
    let key = CURRENT_PARITY_TRACE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(key) = key else {
        return;
    };
    let traces = PARITY_TRACES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut traces = traces
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entries = traces.entry(key).or_default();
    if entries.len() < 512 {
        let mut entry = json!({ "operation": operation });
        entry["request"] = request;
        entry["wire_response"] = response;
        entries.push(entry);
    }
}

fn parity_trace_report() -> String {
    let traces = PARITY_TRACES.get_or_init(|| Mutex::new(HashMap::new()));
    let traces = traces
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if traces.is_empty() {
        return String::new();
    }
    serde_json::to_string_pretty(&*traces)
        .unwrap_or_else(|error| format!("trace encoding failed: {error}"))
}

fn install_parity_trace_hook() {
    PARITY_TRACE_HOOK.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            previous(info);
            if PARITY_TRACE_HOOK_EMITTED.set(()).is_ok() {
                let report = parity_trace_report();
                if !report.is_empty() {
                    eprintln!("first-failure operation and wire traces:\n{report}");
                }
            }
        }));
    });
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|value| (*value).to_string())
        })
        .unwrap_or_else(|| "non-string panic payload".to_string())
}

fn assert_parity_snapshots(
    label: &str,
    rust_snapshot: &serde_json::Value,
    cpp_snapshot: &serde_json::Value,
) {
    if rust_snapshot == cpp_snapshot {
        return;
    }
    let traces = parity_trace_report();
    panic!(
        "normalized {label} snapshots differed\nRust: {}\nC++: {}\nfirst-failure operation and wire traces:\n{}",
        serde_json::to_string_pretty(rust_snapshot).unwrap(),
        serde_json::to_string_pretty(cpp_snapshot).unwrap(),
        traces
    );
}

async fn assert_cpp_rust_scenario_matches<F, Fut>(label: &str, run: F)
where
    F: Fn(Implementation) -> Fut + Copy,
    Fut: std::future::Future<Output = serde_json::Value>,
{
    let rust_bin = PathBuf::from(env!("CARGO_BIN_EXE_watchman"));
    let cpp_bin = required_cpp_bin();
    let rust_result = std::panic::AssertUnwindSafe(run(Implementation::Rust { bin: rust_bin }))
        .catch_unwind()
        .await;
    let cpp_result = std::panic::AssertUnwindSafe(run(Implementation::Cpp { bin: cpp_bin }))
        .catch_unwind()
        .await;

    match (rust_result, cpp_result) {
        (Ok(rust_snapshot), Ok(cpp_snapshot)) => {
            assert_parity_snapshots(label, &rust_snapshot, &cpp_snapshot);
        }
        (Err(payload), _) | (_, Err(payload)) => {
            panic!(
                "{label} semantic scenario failed on its single attempt: {}\nfirst-failure operation and wire traces:\n{}",
                panic_payload_message(payload.as_ref()),
                parity_trace_report()
            );
        }
    }
}

async fn run_smoke_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(implementation.name());
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    write_watchmanconfig(
        &paths.root,
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    );
    fs::write(paths.root.join("foo.c"), b"int main() {}\n").unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    observed.record(
        "version",
        request_json(&client, vec![json!("version")]).await,
    );
    observed.record(
        "get_sockname",
        request_json(&client, vec![json!("get-sockname")]).await,
    );
    let pid = observed.record(
        "get_pid",
        request_json(&client, vec![json!("get-pid")]).await,
    );
    assert!(pid["pid"].as_i64().unwrap_or_default() > 0);

    observed.record(
        "list_capabilities",
        request_json(&client, vec![json!("list-capabilities")]).await,
    );
    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.join("nested"))],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);
    observed.record(
        "watch_list",
        request_json(&client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "get_config",
        request_json(&client, vec![json!("get-config"), json!(watch_root)]).await,
    );
    observed.record(
        "find_all",
        request_json(&client, vec![json!("find"), json!(watch_root)]).await,
    );
    observed.record(
        "find_pcre",
        request_json(
            &client,
            vec![
                json!("find"),
                json!(watch_root),
                json!("-p"),
                json!(".*\\.txt$"),
            ],
        )
        .await,
    );

    observed.record(
        "initial_query",
        query(&client, &watch_root, json!({"fields": ["name"]})).await,
    );
    let clock = observed.record(
        "clock",
        request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await,
    );
    let since_clock = clock["clock"].clone();

    observed.record(
        "trigger_create",
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root),
                json!({
                    "name": "smoke-trigger",
                    "command": ["/bin/true"],
                }),
            ],
        )
        .await,
    );
    observed.record(
        "trigger_list",
        request_json(&client, vec![json!("trigger-list"), json!(watch_root)]).await,
    );

    fs::write(paths.root.join("nested/added.txt"), b"added\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "nested/added.txt").await;

    observed.record(
        "since_query",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "since": since_clock,
                "sync_timeout": 60000,
            }),
        )
        .await,
    );

    observed.record(
        "trigger_delete",
        request_json(
            &client,
            vec![
                json!("trigger-del"),
                json!(watch_root),
                json!("smoke-trigger"),
            ],
        )
        .await,
    );
    observed.record(
        "watch_del",
        request_json(&client, vec![json!("watch-del"), json!(watch_root)]).await,
    );
    observed.record(
        "watch_list_after_del",
        request_json(&client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "rewatch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.join("nested"))],
        )
        .await,
    );
    observed.record(
        "watch_del_all",
        request_json(&client, vec![json!("watch-del-all")]).await,
    );
    observed.record(
        "watch_list_after_del_all",
        request_json(&client, vec![json!("watch-list")]).await,
    );
    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_info_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("info-surface-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);
    wait_for_file(&paths.pid);

    let pidfile = fs::read_to_string(&paths.pid).expect("pidfile should be readable");
    let pidfile = pidfile
        .trim()
        .parse::<i64>()
        .expect("pidfile should contain an integer pid");

    let client = connect_client(&implementation, &paths).await;

    let socket_get_sockname = request_json(&client, vec![json!("get-sockname")]).await;
    let socket_get_pid = request_json(&client, vec![json!("get-pid")]).await;

    let cli_get_sockname = run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "get-sockname"],
    );
    let cli_get_pid = run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "get-pid"],
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("socket_get_sockname", json!({
                "sockname_matches": socket_get_sockname["sockname"] == json!(paths.sock),
                "unix_domain_matches": socket_get_sockname["unix_domain"] == json!(paths.sock),
                "legacy_matches_preferred": socket_get_sockname["sockname"] == socket_get_sockname["unix_domain"],
            }));
    observed.record(
        "socket_get_pid",
        json!({
            "pid_matches_pidfile": socket_get_pid["pid"] == json!(pidfile),
            "pid_positive": socket_get_pid["pid"].as_i64().unwrap_or_default() > 0,
        }),
    );
    observed.record("cli_get_sockname", json!({
                "sockname_matches": cli_get_sockname["sockname"] == json!(paths.sock),
                "unix_domain_matches": cli_get_sockname["unix_domain"] == json!(paths.sock),
                "legacy_matches_preferred": cli_get_sockname["sockname"] == cli_get_sockname["unix_domain"],
            }));
    observed.record(
        "cli_get_pid",
        json!({
            "pid_matches_pidfile": cli_get_pid["pid"] == json!(pidfile),
            "matches_socket_pid": cli_get_pid["pid"] == socket_get_pid["pid"],
        }),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_get_config_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("get-config-surface-{}", implementation.name()));
    let mut observed = Observations::default();
    let empty_root = paths.base.join("empty-root");
    let configured_root = paths.base.join("configured-root");
    fs::create_dir_all(&empty_root).unwrap();
    fs::create_dir_all(empty_root.join(".git")).unwrap();
    fs::create_dir_all(&configured_root).unwrap();
    write_watchmanconfig(
        &configured_root,
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    );

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    observed.record(
        "empty_watch",
        request_json(&client, vec![json!("watch-project"), json!(empty_root)]).await,
    );
    observed.record(
        "configured_watch",
        request_json(
            &client,
            vec![json!("watch-project"), json!(configured_root.clone())],
        )
        .await,
    );

    observed.record(
        "empty_config",
        request_json(&client, vec![json!("get-config"), json!(empty_root)]).await,
    );
    observed.record(
        "initial_config",
        request_json(
            &client,
            vec![json!("get-config"), json!(configured_root.clone())],
        )
        .await,
    );

    write_watchmanconfig(
        &configured_root,
        br#"{"test-key":"updated","ignore_dirs":["gen"]}"#,
    );

    observed.record(
        "stale_config",
        request_json(
            &client,
            vec![json!("get-config"), json!(configured_root.clone())],
        )
        .await,
    );
    observed.record(
        "watch_del",
        request_json(
            &client,
            vec![json!("watch-del"), json!(configured_root.clone())],
        )
        .await,
    );
    observed.record(
        "rewatch",
        request_json(
            &client,
            vec![json!("watch-project"), json!(configured_root.clone())],
        )
        .await,
    );
    let rewatched_config =
        request_json(&client, vec![json!("get-config"), json!(configured_root)]).await;

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("rewatched_config", json!(rewatched_config));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_clock_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("clock-surface-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    let default_clock_first =
        request_json(&client, vec![json!("clock"), json!(watch_root.clone())]).await;
    let default_clock_second =
        request_json(&client, vec![json!("clock"), json!(watch_root.clone())]).await;
    let sync_disabled = request_json(
        &client,
        vec![
            json!("clock"),
            json!(watch_root.clone()),
            json!({"sync_timeout": 0}),
        ],
    )
    .await;
    let sync_enabled = request_json(
        &client,
        vec![
            json!("clock"),
            json!(watch_root.clone()),
            json!({"sync_timeout": 1}),
        ],
    )
    .await;

    observed.record(
        "bad_third_arg",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(r#"["clock", "{}", 1]"#, watch_root.display()).as_bytes(),
        )),
    );
    observed.record(
        "bad_sync_timeout",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                r#"["clock", "{}", {{"sync_timeout": "bad"}}]"#,
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "default_same",
        json!(default_clock_first["clock"] == default_clock_second["clock"]),
    );
    observed.record(
        "sync_disabled_matches_default",
        json!(default_clock_second["clock"] == sync_disabled["clock"]),
    );
    observed.record(
        "sync_enabled_differs",
        json!(sync_enabled["clock"] != sync_disabled["clock"]),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watch_project_root_files_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "watch-project-root-files-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    let git_root = paths.base.join("git-root");
    let git_child = git_root.join("nested/dir");
    let fallback_root = paths.base.join("fallback-root");
    let fallback_child = fallback_root.join("child/leaf");
    let local_config_root = paths.base.join("local-config-root");
    let local_config_child = local_config_root.join("a/b/c");
    let blocked_root = paths.base.join("blocked-root");
    let blocked_child = blocked_root.join("child/leaf");
    fs::create_dir_all(&git_child).unwrap();
    fs::create_dir_all(git_root.join(".git")).unwrap();
    fs::create_dir_all(&fallback_child).unwrap();
    fs::create_dir_all(&local_config_child).unwrap();
    fs::create_dir_all(local_config_root.join("a/b/.hg")).unwrap();
    write_watchmanconfig(&local_config_root, b"{}\n");
    fs::create_dir_all(&blocked_child).unwrap();

    let root_files_config = paths.base.join("root-files.json");
    fs::write(&root_files_config, "{\n  \"root_files\": [\".git\"]\n}\n").unwrap();
    let enforced_root_files_config = paths.base.join("root-files-enforced.json");
    fs::write(
        &enforced_root_files_config,
        "{\n  \"enforce_root_files\": true,\n  \"root_files\": [\".git\"]\n}\n",
    )
    .unwrap();

    let mut root_files_daemon = spawn_daemon_with(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", root_files_config.as_path())],
    );
    wait_for_socket(&mut root_files_daemon, &paths.sock);

    let root_files_client = connect_client(&implementation, &paths).await;

    observed.record(
        "git_discovery",
        request_json(
            &root_files_client,
            vec![json!("watch-project"), json!(git_child.clone())],
        )
        .await,
    );
    observed.record(
        "fallback_watch",
        request_json(
            &root_files_client,
            vec![json!("watch-project"), json!(fallback_child.clone())],
        )
        .await,
    );
    observed.record(
        "local_config_watch",
        request_json(
            &root_files_client,
            vec![json!("watch-project"), json!(local_config_child.clone())],
        )
        .await,
    );
    let root_files_shutdown =
        request_json(&root_files_client, vec![json!("shutdown-server")]).await;
    drop(root_files_client);
    root_files_daemon.wait_for_shutdown();

    let mut enforced_daemon = spawn_daemon_with(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", enforced_root_files_config.as_path())],
    );
    wait_for_socket(&mut enforced_daemon, &paths.sock);

    let enforced_client = connect_client(&implementation, &paths).await;
    observed.record(
        "enforced_failure",
        request_json(
            &enforced_client,
            vec![json!("watch-project"), json!(blocked_child.clone())],
        )
        .await,
    );
    observed.record(
        "enforced_shutdown",
        request_json(&enforced_client, vec![json!("shutdown-server")]).await,
    );
    drop(enforced_client);
    enforced_daemon.wait_for_shutdown();

    observed.record("root_files_shutdown", json!(root_files_shutdown));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watch_identity_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-identity-{}", implementation.name()));
    let mut observed = Observations::default();
    let child = paths.root.join("nested/dir");
    fs::create_dir_all(&child).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_project =
        request_json(&client, vec![json!("watch-project"), json!(child.clone())]).await;
    observed.record(
        "watch_project_root",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    observed.record(
        "watch_list",
        request_json(&client, vec![json!("watch-list")]).await,
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("watch_project", json!(watch_project));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watch_canonicalization_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-canonicalization-{}", implementation.name()));
    let mut observed = Observations::default();
    let link_path = paths.base.join("watch-link");
    let missing_path = paths.base.join("missing-root");
    fs::create_dir_all(&paths.root).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    symlink(&paths.root, &link_path).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_via_symlink =
        request_json(&client, vec![json!("watch"), json!(link_path.clone())]).await;
    observed.record(
        "watch_list",
        request_json(&client, vec![json!("watch-list")]).await,
    );
    let watch_del_via_symlink =
        request_json(&client, vec![json!("watch-del"), json!(link_path.clone())]).await;
    observed.record(
        "missing_watch",
        request_json(&client, vec![json!("watch"), json!(missing_path)]).await,
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("watch_via_symlink", json!(watch_via_symlink));
    observed.record("watch_del_via_symlink", json!(watch_del_via_symlink));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watch_admission_config_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-admission-{}", implementation.name()));
    let mut observed = Observations::default();
    let illegal_root = paths.base.join("illegal-root");
    let restricted_root = paths.base.join("restricted-root");
    fs::create_dir_all(&illegal_root).unwrap();
    fs::create_dir_all(&restricted_root).unwrap();

    let fs_type = detect_watchman_filesystem_type(&illegal_root)
        .expect("Watchman-compatible filesystem type should resolve");
    let illegal_config = paths.base.join("illegal-fstype.json");
    fs::write(
        &illegal_config,
        format!(
            "{{\n  \"illegal_fstypes\": [\"{fs_type}\"],\n  \"illegal_fstypes_advice\": \"use a local directory\"\n}}\n"
        ),
    )
    .unwrap();
    let legacy_restrict_config = paths.base.join("legacy-root-restrict.json");
    fs::write(
        &legacy_restrict_config,
        "{\n  \"enforce_root_files\": true,\n  \"root_restrict_files\": [\".watchmanconfig\", \".git\"]\n}\n",
    )
    .unwrap();

    let mut illegal_daemon = spawn_daemon_with(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", illegal_config.as_path())],
    );
    wait_for_socket(&mut illegal_daemon, &paths.sock);
    let illegal_client = connect_client(&implementation, &paths).await;
    let illegal_watch =
        request_json(&illegal_client, vec![json!("watch"), json!(illegal_root)]).await;
    observed.record(
        "illegal_shutdown",
        request_json(&illegal_client, vec![json!("shutdown-server")]).await,
    );
    drop(illegal_client);
    illegal_daemon.wait_for_shutdown();

    let mut restricted_daemon = spawn_daemon_with(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", legacy_restrict_config.as_path())],
    );
    wait_for_socket(&mut restricted_daemon, &paths.sock);
    let restricted_client = connect_client(&implementation, &paths).await;
    observed.record(
        "restricted_watch",
        request_json(
            &restricted_client,
            vec![json!("watch"), json!(restricted_root)],
        )
        .await,
    );
    let restricted_shutdown =
        request_json(&restricted_client, vec![json!("shutdown-server")]).await;
    drop(restricted_client);
    restricted_daemon.wait_for_shutdown();

    observed.record("illegal_watch", json!(illegal_watch));
    observed.record("restricted_shutdown", json!(restricted_shutdown));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_absolute_root_contract_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("absolute-root-contract-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = start_daemon(&implementation, &paths);

    let sockname = paths.sock.to_str().unwrap();
    let cli_watch_dot = run_cli_json_request_in_dir(
        implementation.bin(),
        &["--sockname", sockname, "watch", "."],
        &paths.root,
    );

    let socket_watch_dot = wait_for_socket_json_response(
        &paths.sock,
        &serde_json::to_vec(&json!(["watch", "."])).unwrap(),
    );
    let socket_watch_root = wait_for_socket_json_response(
        &paths.sock,
        &serde_json::to_vec(&json!(["watch", "/"])).unwrap(),
    );
    observed.record(
        "shutdown_server",
        run_cli_json_request(
            implementation.bin(),
            &["--sockname", sockname, "shutdown-server"],
        ),
    );
    daemon.wait_for_shutdown();

    observed.record(
        "cli_watch_dot",
        json!(summarize_absolute_root_watch_response(
            cli_watch_dot,
            Some(&paths.root)
        )),
    );
    observed.record(
        "socket_watch_dot",
        json!(summarize_absolute_root_watch_response(
            socket_watch_dot,
            None
        )),
    );
    observed.record(
        "socket_watch_root",
        json!(summarize_absolute_root_watch_response(
            socket_watch_root,
            None
        )),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_invalid_watchmanconfig_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("invalid-watchmanconfig-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::write(
        paths.root.join(".watchmanconfig"),
        b"{\"ignore_dirs\":[\"foo\",],}\n",
    )
    .unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    observed.record(
        "invalid_watch",
        normalize_error_contains(
            request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
            "failed to parse json",
        ),
    );
    observed.record(
        "invalid_watch_project",
        normalize_error_contains(
            request_json(
                &client,
                vec![json!("watch-project"), json!(paths.root.clone())],
            )
            .await,
            "failed to parse json",
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watched_root_removal_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watched-root-removal-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join(".hg")).unwrap();
    fs::write(paths.root.join("foo"), b"foo\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = PathBuf::from(watch_project["watch"].as_str().unwrap());

    observed.record(
        "initial_files",
        normalize_named_file_listing(
            query(
                &client,
                &watch_root,
                json!({"fields": ["name"], "sync_timeout": 60000}),
            )
            .await,
        ),
    );

    fs::remove_dir(paths.root.join(".hg")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let names = response["files"].as_array().cloned().unwrap_or_default();
            !names.iter().any(|entry| file_name(entry) == Some(".hg"))
        },
    )
    .await;
    observed.record(
        "after_cookie_dir_removal",
        normalize_named_file_listing(
            query(
                &client,
                &watch_root,
                json!({"fields": ["name"], "sync_timeout": 60000}),
            )
            .await,
        ),
    );

    fs::remove_file(paths.root.join("foo")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            response["files"]
                .as_array()
                .is_some_and(std::vec::Vec::is_empty)
        },
    )
    .await;
    observed.record(
        "after_file_removal",
        normalize_named_file_listing(
            query(
                &client,
                &watch_root,
                json!({"fields": ["name"], "sync_timeout": 60000}),
            )
            .await,
        ),
    );

    fs::remove_dir(&paths.root).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            response
                .get("error")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|error| {
                    error.contains("No such file")
                        || error.contains("root dir was removed")
                        || error.contains("The system cannot find the file specified")
                        || error.contains("unable to resolve root")
                })
        },
    )
    .await;
    observed.record(
        "after_root_removal",
        normalize_root_removed_error(
            query(
                &client,
                &watch_root,
                json!({"fields": ["name"], "sync_timeout": 60000}),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_ignore_behavior_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("ignore-behavior-{}", implementation.name()));
    let mut observed = Observations::default();

    fs::create_dir_all(paths.root.join("build/lower")).unwrap();
    fs::create_dir_all(paths.root.join("builda")).unwrap();
    fs::create_dir_all(paths.root.join(".git/objects/pack")).unwrap();
    write_watchmanconfig(&paths.root, br#"{"ignore_dirs":["build"]}"#);
    fs::write(paths.root.join("foo"), b"foo\n").unwrap();
    fs::write(paths.root.join("build/bar"), b"bar\n").unwrap();
    fs::write(paths.root.join("build/lower/baz"), b"baz\n").unwrap();
    fs::write(paths.root.join("buildfile"), b"buildfile\n").unwrap();
    fs::write(paths.root.join("builda/hello"), b"hello\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = PathBuf::from(
        watchman::protocol_value::as_text(&watch_project["watch"])
            .expect("watch-project response should contain a UTF-8 watch path"),
    );

    let initial =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::write(paths.root.join(".git/objects/dontlookatme"), b"ignored\n").unwrap();
    fs::write(paths.root.join("build/orme"), b"ignored\n").unwrap();
    fs::write(paths.root.join("buil"), b"seen\n").unwrap();

    let updated =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    let overlap_root = paths.base.join("overlap-root");
    fs::create_dir_all(overlap_root.join(".hg")).unwrap();
    write_watchmanconfig(&overlap_root, br#"{"ignore_dirs":[".hg"]}"#);
    let overlap_watch = observed.record(
        "overlap_watch",
        request_json(
            &client,
            vec![json!("watch-project"), json!(overlap_root.clone())],
        )
        .await,
    );
    let overlap_watch_root = PathBuf::from(
        watchman::protocol_value::as_text(&overlap_watch["watch"])
            .expect("overlap watch-project response should contain a UTF-8 watch path"),
    );
    observed.record(
        "overlap_initial",
        normalize_name_query(
            query(&client, &overlap_watch_root, json!({"fields": ["name"]})).await,
        ),
    );
    fs::write(overlap_root.join("foo"), b"foo\n").unwrap();
    observed.record(
        "overlap_updated",
        normalize_name_query(
            query(&client, &overlap_watch_root, json!({"fields": ["name"]})).await,
        ),
    );

    let invalid_root = paths.base.join("invalid-ignore-root");
    fs::create_dir_all(&invalid_root).unwrap();
    write_watchmanconfig(&invalid_root, br#"{"ignore_vcs":["foo",123]}"#);
    observed.record(
        "invalid_watch",
        normalize_error_message(
            request_json(&client, vec![json!("watch"), json!(invalid_root)]).await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("initial", json!(initial));
    observed.record("updated", json!(updated));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_case_change_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("case-change-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("foo")).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    let initial =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::rename(paths.root.join("foo"), paths.root.join("FOO")).unwrap();
    fs::write(paths.root.join("FOO/bar"), b"bar\n").unwrap();
    wait_for_names(&client, &watch_root, &["FOO", "FOO/bar"], &[]).await;
    let after_upper_dir =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::rename(paths.root.join("FOO/bar"), paths.root.join("FOO/BAR")).unwrap();
    wait_for_names(&client, &watch_root, &["FOO/BAR"], &["FOO/bar"]).await;
    let after_upper_file =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::rename(paths.root.join("FOO"), paths.root.join("foo")).unwrap();
    wait_for_names(&client, &watch_root, &["foo", "foo/BAR"], &["FOO"]).await;
    let after_lower_dir =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::create_dir_all(paths.root.join("foo/baz")).unwrap();
    fs::write(paths.root.join("foo/baz/file"), b"file\n").unwrap();
    wait_for_names(&client, &watch_root, &["foo/baz", "foo/baz/file"], &[]).await;
    let after_baz =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::rename(paths.root.join("foo"), paths.root.join("Foo")).unwrap();
    wait_for_names(
        &client,
        &watch_root,
        &["Foo", "Foo/BAR", "Foo/baz", "Foo/baz/file"],
        &["foo"],
    )
    .await;
    let final_listing =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("initial", json!(initial));
    observed.record("after_upper_dir", json!(after_upper_dir));
    observed.record("after_upper_file", json!(after_upper_file));
    observed.record("after_lower_dir", json!(after_lower_dir));
    observed.record("after_baz", json!(after_baz));
    observed.record("final_listing", json!(final_listing));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_idle_reap_reload_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("idle-reap-reload-{}", implementation.name()));
    let mut observed = Observations::default();
    let global_root = paths.base.join("global-root");
    let local_override_root = paths.base.join("local-override-root");
    fs::create_dir_all(&global_root).unwrap();
    fs::create_dir_all(&local_override_root).unwrap();
    write_watchmanconfig(&global_root, b"{}\n");
    fs::write(
        local_override_root.join(".watchmanconfig"),
        b"{\"idle_reap_age_seconds\":60}\n",
    )
    .unwrap();

    let global_config = paths.base.join("idle-reap-config.json");
    fs::write(&global_config, b"{\"idle_reap_age_seconds\":60}\n").unwrap();

    let mut daemon = spawn_daemon_with(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", global_config.as_path())],
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let client = connect_client(&implementation, &paths).await;

    observed.record(
        "global_watch",
        request_json(
            &client,
            vec![json!("watch-project"), json!(global_root.clone())],
        )
        .await,
    );
    observed.record(
        "local_override_watch",
        request_json(
            &client,
            vec![json!("watch-project"), json!(local_override_root.clone())],
        )
        .await,
    );

    observed.record(
        "before_reload",
        summarize_watch_list_membership(
            request_json(&client, vec![json!("watch-list")]).await,
            &[&global_root, &local_override_root],
        ),
    );

    fs::write(&global_config, b"{\"idle_reap_age_seconds\":1}\n").unwrap();
    signal_daemon(&daemon, Signal::SIGHUP);

    tokio::time::sleep(Duration::from_secs(3)).await;
    let after_reload = summarize_watch_list_membership(
        run_cli_json_request(
            implementation.bin(),
            &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
        ),
        &[&global_root, &local_override_root],
    );

    let _shutdown = shutdown_via_cli(&implementation, &paths);
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "after_reload",
        json!(json!({
            "contains_global_root": after_reload["contains_expected_roots"][0].clone(),
            "root_count": after_reload["root_count"].clone(),
            "version": after_reload["version"].clone(),
        })),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_idle_reap_blocker_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("idle-reap-blocker-{}", implementation.name()));
    let mut observed = Observations::default();
    let second_root = paths.base.join("second-root");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&second_root).unwrap();
    write_watchmanconfig(&paths.root, br#"{"idle_reap_age_seconds":2}"#);
    write_watchmanconfig(&second_root, br#"{"idle_reap_age_seconds":2}"#);

    let mut daemon = start_daemon(&implementation, &paths);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watched_root = observed.record(
        "watch_project",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
        ),
    );
    let watch_root = watch_path(&watched_root);

    observed.record(
        "trigger_create",
        normalize_trigger_response(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "trigger",
                watch_root.clone(),
                {
                    "name": "idle-trigger",
                    "command": ["/bin/true"],
                }
            ]))
            .unwrap(),
        )),
    );

    tokio::time::sleep(Duration::from_secs(3)).await;
    observed.record(
        "watch_list_while_triggered",
        normalize_watch_list_response(run_cli_json_request(
            implementation.bin(),
            &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
        )),
    );

    observed.record(
        "trigger_delete",
        normalize_trigger_delete_response(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["trigger-del", watch_root.clone(), "idle-trigger"]))
                .unwrap(),
        )),
    );

    observed.record(
        "subscribe",
        normalize_subscription_name(
            socket_json_request(
                &mut stream,
                &mut read_buffer,
                &serde_json::to_vec(&json!([
                    "subscribe",
                    watch_root.clone(),
                    "idle_sub",
                    {"fields": ["name"]}
                ]))
                .unwrap(),
            ),
            "idle_sub",
        ),
    );

    tokio::time::sleep(Duration::from_secs(3)).await;
    observed.record(
        "watch_list_while_subscribed",
        normalize_watch_list_response(run_cli_json_request(
            implementation.bin(),
            &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
        )),
    );

    observed.record(
        "second_watch_project",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["watch-project", second_root.clone()])).unwrap(),
        ),
    );

    observed.record(
        "watch_list_with_two_roots",
        normalize_watch_list_response(run_cli_json_request(
            implementation.bin(),
            &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
        )),
    );

    observed.record(
        "unsubscribe",
        normalize_unsubscribe_response(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["unsubscribe", watch_root.clone(), "idle_sub"])).unwrap(),
        )),
    );

    observed.record(
        "watch_list_after_unsubscribe",
        wait_for_watch_list(
            implementation.bin(),
            &paths.sock,
            <[serde_json::Value]>::is_empty,
            "all watched roots to reap after unsubscribe",
        ),
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(stream);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_log_session_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("log-session-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let mut debug_stream = connect_json_socket(&paths.sock);
    let mut debug_buffer = Vec::new();
    let mut off_stream = connect_json_socket(&paths.sock);
    let mut off_buffer = Vec::new();

    observed.record(
        "debug_level",
        socket_json_request(
            &mut debug_stream,
            &mut debug_buffer,
            br#"["log-level","debug"]"#,
        ),
    );
    let off_level =
        socket_json_request(&mut off_stream, &mut off_buffer, br#"["log-level","off"]"#);
    observed.record(
        "log_response",
        socket_json_request(
            &mut debug_stream,
            &mut debug_buffer,
            br#"["log","debug","session scoped log"]"#,
        ),
    );

    let debug_packet = try_wait_for_json_matching(
        &mut debug_stream,
        &mut debug_buffer,
        |value| value.get("log").and_then(serde_json::Value::as_str) == Some("session scoped log"),
        Duration::from_secs(2),
    );
    let off_packet = try_wait_for_json_matching(
        &mut off_stream,
        &mut off_buffer,
        |value| value.get("log").and_then(serde_json::Value::as_str) == Some("session scoped log"),
        Duration::from_millis(500),
    );

    observed.record(
        "shutdown_server",
        socket_json_request(
            &mut debug_stream,
            &mut debug_buffer,
            br#"["shutdown-server"]"#,
        ),
    );
    drop(debug_stream);
    drop(off_stream);
    daemon.wait_for_shutdown();

    observed.record("off_level", json!(off_level));
    observed.record(
        "debug_packet",
        json!(debug_packet.unwrap_or(serde_json::Value::Null)),
    );
    observed.record("off_packet_present", json!(off_packet.is_some()));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_log_validation_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("log-validation-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    observed.record(
        "log_level_wrong_arity",
        normalize_error_contains(
            socket_json_request(&mut stream, &mut read_buffer, br#"["log-level"]"#),
            "wrong number of arguments",
        ),
    );
    observed.record(
        "log_level_invalid",
        normalize_error_contains(
            socket_json_request(&mut stream, &mut read_buffer, br#"["log-level","invalid"]"#),
            "invalid log level",
        ),
    );
    observed.record(
        "log_wrong_arity",
        normalize_error_contains(
            socket_json_request(&mut stream, &mut read_buffer, br#"["log"]"#),
            "wrong number of arguments",
        ),
    );
    observed.record(
        "log_missing_message",
        normalize_error_contains(
            socket_json_request(&mut stream, &mut read_buffer, br#"["log","debug"]"#),
            "wrong number of arguments",
        ),
    );
    observed.record(
        "log_invalid_level",
        normalize_error_contains(
            socket_json_request(
                &mut stream,
                &mut read_buffer,
                br#"["log","invalid","test"]"#,
            ),
            "invalid log level",
        ),
    );

    observed.record(
        "shutdown_server",
        socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#),
    );
    drop(stream);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_gc_age_out_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("gc-age-out-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(
        &paths.root,
        br#"{"gc_age_seconds":0,"gc_interval_seconds":1}"#,
    );
    fs::write(paths.root.join("deleted.txt"), b"gone soon\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);
    let initial_clock = request_json(
        &client,
        vec![json!("clock"), json!(watch_root.clone()), json!({})],
    )
    .await["clock"]
        .clone();

    fs::remove_file(paths.root.join("deleted.txt")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({
            "fields": ["name", "exists"],
            "since": initial_clock.clone(),
            "sync_timeout": 60000,
        }),
        |response| response.get("is_fresh_instance") == Some(&json!(true)),
    )
    .await;

    observed.record(
        "deleted_visible",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "expression": ["name", "deleted.txt"],
                    "fields": ["name", "exists"],
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    tokio::time::sleep(Duration::from_secs(2)).await;

    observed.record(
        "after_prune",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "expression": ["name", "deleted.txt"],
                    "fields": ["name", "exists"],
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    observed.record(
        "since_pre_prune",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "fields": ["name", "exists"],
                    "since": initial_clock,
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        wait_for_socket_json_response(&paths.sock, br#"["shutdown-server"]"#),
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_execution_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-exec-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("nested/existing.rs"), b"fn main() {}\n").unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.join("nested"))],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "trigger_create",
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root),
                json!({
                    "name": "smoke-trigger",
                    "command": [script, output],
                    "append_files": true,
                    "expression": ["suffix", "rs"],
                }),
            ],
        )
        .await,
    );
    wait_for_file_contains(&paths.base.join("trigger-output.txt"), "nested/existing.rs");
    observed.record(
        "create_output",
        fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap(),
    );

    fs::remove_file(paths.base.join("trigger-output.txt")).unwrap();

    observed.record("trigger_replace", request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root),
            json!({
                "name": "smoke-trigger",
                "command": [paths.base.join("record-trigger.sh"), paths.base.join("trigger-output.txt")],
                "append_files": true,
                "expression": ["suffix", "txt"],
            }),
        ],
    )
    .await);
    wait_for_file_contains(
        &paths.base.join("trigger-output.txt"),
        "nested/existing.txt",
    );
    observed.record(
        "replace_output",
        fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap(),
    );

    observed.record(
        "trigger_delete",
        request_json(
            &client,
            vec![
                json!("trigger-del"),
                json!(watch_root),
                json!("smoke-trigger"),
            ],
        )
        .await,
    );
    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_capability_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("capability-surface-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let version_plain = run_json_command(&implementation, &paths, br#"["version"]"#);
    let version_negotiated = run_json_request(
        &implementation,
        &paths,
        &json!([
            "version",
            {
                "optional": [
                    "cmd-get-pid",
                    "term-match",
                    "field-atime"
                ],
                "required": [
                    "cmd-shutdown-server",
                    "cmd-unknown-capability",
                ],
            }
        ]),
    );
    let list_capabilities = run_json_command(&implementation, &paths, br#"["list-capabilities"]"#);

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    let mut all_capabilities = list_capabilities["capabilities"].clone();
    normalize_capabilities(&mut all_capabilities);

    observed.record(
        "version_plain",
        json!({
            "version": version_plain["version"].clone(),
            "has_buildinfo": version_plain.get("buildinfo").is_some(),
            "has_capabilities": version_plain.get("capabilities").is_some(),
        }),
    );
    observed.record(
        "version_negotiated",
        json!({
            "version": version_negotiated["version"].clone(),
            "has_buildinfo": version_negotiated.get("buildinfo").is_some(),
            "requested": version_negotiated["capabilities"].clone(),
            "error": version_negotiated["error"].clone(),
        }),
    );
    observed.record("all_capabilities", json!(all_capabilities));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watcher_runtime_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watcher-runtime-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("nested/file.txt"), b"hello\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = watch_path(&watch_project);

    let root_status =
        request_json(&client, vec![json!("debug-root-status"), json!(watch_root)]).await;
    let watcher_info = request_json(
        &client,
        vec![json!("debug-watcher-info"), json!(watch_root)],
    )
    .await;
    observed.record(
        "watcher_clear",
        request_json(
            &client,
            vec![json!("debug-watcher-info-clear"), json!(watch_root)],
        )
        .await,
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "watch_project",
        json!({
            "watch": watch_project["watch"].clone(),
            "relative_path": watch_project["relative_path"].clone(),
            "watcher": watch_project["watcher"].clone(),
        }),
    );
    observed.record(
        "root_status",
        json!({
            "watcher": root_status["root_status"]["watcher"].clone(),
            "path": root_status["root_status"]["path"].clone(),
            "fstype": root_status["root_status"]["fstype"].clone(),
        }),
    );
    observed.record(
        "watcher_info",
        json!({
            "watcher": watcher_info["watcher-debug-info"]
                .get("watcher")
                .and_then(serde_json::Value::as_str)
                .map(serde_json::Value::from)
                .or_else(|| {
                    watcher_info["watcher-debug-info"]["watcher"]
                        .get("name")
                        .cloned()
                })
                .or_else(|| {
                    root_status["root_status"]["watcher"]
                        .as_str()
                        .map(serde_json::Value::from)
                }),
        }),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_admin_debug_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("admin-debug-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("file.txt"), b"hello\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);
    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root])).unwrap(),
    );
    let watch_root = watch_path(&watch_project);

    let _named_cursor = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["since", watch_root.clone(), "n:debug-cursor"])).unwrap(),
    );
    let status = socket_json_request(&mut stream, &mut read_buffer, br#"["debug-status"]"#);
    observed.record(
        "debug_recrawl",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["debug-recrawl", watch_root.clone()])).unwrap(),
        ),
    );
    observed.record(
        "debug_ageout",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["debug-ageout", watch_root.clone(), 0])).unwrap(),
        ),
    );
    let cursors = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-show-cursors", watch_root.clone()])).unwrap(),
    );
    let root_status = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-root-status", watch_root.clone()])).unwrap(),
    );
    let contenthash = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-contenthash", watch_root.clone()])).unwrap(),
    );
    let symlink_target_cache = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-symlink-target-cache", watch_root.clone()])).unwrap(),
    );
    observed.record(
        "debug_parallel_crawl",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "debug-set-parallel-crawl",
                watch_root.clone(),
                false
            ]))
            .unwrap(),
        ),
    );
    observed.record(
        "get_log",
        socket_json_request(&mut stream, &mut read_buffer, br#"["get-log"]"#),
    );
    observed.record(
        "global_log_level",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            br#"["global-log-level","off"]"#,
        ),
    );
    observed.record(
        "log_level",
        socket_json_request(&mut stream, &mut read_buffer, br#"["log-level","debug"]"#),
    );
    observed.record(
        "log",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            br#"["log","debug","admin-debug-scenario"]"#,
        ),
    );

    let drop_privs = socket_json_request(&mut stream, &mut read_buffer, br#"["debug-drop-privs"]"#);
    let drop_privs_again =
        socket_json_request(&mut stream, &mut read_buffer, br#"["debug-drop-privs"]"#);
    observed.record(
        "shutdown_server",
        socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#),
    );
    drop(stream);
    daemon.wait_for_shutdown();

    observed.record(
        "status_counts",
        json!(normalize_debug_status_counts(status)),
    );
    observed.record(
        "debug_show_cursors",
        json!(normalize_debug_show_cursors(cursors)),
    );
    observed.record(
        "debug_root_status",
        json!({
            "watcher": root_status["root_status"]["watcher"].clone(),
        }),
    );
    observed.record(
        "debug_contenthash",
        json!(normalize_cache_stats(contenthash)),
    );
    observed.record(
        "debug_symlink_target_cache",
        json!(normalize_cache_stats(symlink_target_cache)),
    );
    observed.record("drop_privs", json!(normalize_drop_privs(drop_privs)));
    observed.record(
        "drop_privs_again",
        json!(normalize_drop_privs(drop_privs_again)),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_debug_subscription_poison_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "debug-subscription-poison-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("file.txt"), b"hello\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root])).unwrap(),
    );
    let watch_root = watch_path(&watch_project);
    let subscribe = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["subscribe", watch_root.clone(), "sub", {"fields": ["name"]}]))
            .unwrap(),
    );
    let initial_unilateral = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });
    let subscriptions_before = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-get-subscriptions", watch_root.clone()])).unwrap(),
    );
    let pause = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-set-subscriptions-paused", {"sub": true}])).unwrap(),
    );
    let subscriptions_after = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-get-subscriptions", watch_root.clone()])).unwrap(),
    );
    let poison = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-poison", watch_root.clone()])).unwrap(),
    );
    let version_after_poison =
        socket_json_request(&mut stream, &mut read_buffer, br#"["version"]"#);
    let watch_list_after_poison =
        socket_json_request(&mut stream, &mut read_buffer, br#"["watch-list"]"#);
    observed.record(
        "shutdown_server",
        socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#),
    );
    drop(stream);
    daemon.wait_for_shutdown();

    observed.record(
        "watch_project",
        json!({
            "watch": watch_project["watch"].clone(),
            "watcher": watch_project["watcher"].clone(),
        }),
    );
    observed.record(
        "subscribe",
        json!(normalize_subscription_name(subscribe, "sub")),
    );
    observed.record(
        "initial_unilateral",
        json!(normalize_subscription_name(initial_unilateral, "sub")),
    );
    observed.record(
        "subscriptions_before",
        json!(normalize_debug_get_subscriptions_subset(
            subscriptions_before
        )),
    );
    observed.record("pause", json!(normalize_subscription_name(pause, "sub")));
    observed.record(
        "subscriptions_after",
        json!(normalize_debug_get_subscriptions_subset(
            subscriptions_after
        )),
    );
    observed.record("poison", json!(normalize_debug_poison_response(poison)));
    observed.record("version_after_poison", json!(version_after_poison));
    observed.record(
        "watch_list_after_poison",
        json!(normalize_error_presence(watch_list_after_poison)),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_subscription_delivery_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("subscription-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("a")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("a/lemon.txt"), b"lemon\n").unwrap();
    fs::write(paths.root.join("b.txt"), b"b\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();

    observed.record(
        "initial_event",
        match wait_for_subscription_event(&mut sub).await {
            SubscriptionData::FilesChanged(result) => render_subscription_result(result),
            other => panic!("expected initial FilesChanged event, got {other:?}"),
        },
    );

    fs::write(paths.root.join("a/new.txt"), b"new\n").unwrap();
    observed.record(
        "live_update",
        wait_for_subscription_file(&mut sub, "a/new.txt").await,
    );

    observed.record(
        "watch_del",
        request_json(
            &client,
            vec![
                json!("watch-del"),
                json!(paths.root.canonicalize().unwrap()),
            ],
        )
        .await,
    );

    observed.record(
        "canceled",
        match wait_for_subscription_event(&mut sub).await {
            SubscriptionData::Canceled => json!({"kind": "canceled"}),
            other => panic!("expected canceled event, got {other:?}"),
        },
    );

    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "subscribe_setup",
        json!({
            "subscribe": "<subname>",
            "clock": setup.clock,
            "asserted-states": setup.asserted_states,
            "saved-state-info": setup.saved_state_info,
            "version": setup.version,
        }),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_subscription_state_sync_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-state-sync-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("a")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("a/existing.txt"), b"existing\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let subscriber = connect_client(&implementation, &paths).await;

    let resolved = subscriber
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();
    let resolved_root = resolved.project_root().to_path_buf();

    let owner = connect_named_client(&implementation, &paths, "owner").await;

    let (mut sub, setup) = subscriber
        .subscribe::<NameOnly>(
            &resolved,
            SubscribeRequest {
                fields: vec!["name"],
                defer: vec!["busy"],
                ..SubscribeRequest::default()
            },
        )
        .await
        .unwrap();
    let sub_name = sub.name().to_string();

    observed.record(
        "initial_event",
        render_subscription_event(wait_for_subscription_event(&mut sub).await),
    );

    observed.record(
        "invalid_enter_sync_timeout",
        normalize_error_message(
            request_json(
                &owner,
                vec![
                    json!("state-enter"),
                    json!(resolved_root.clone()),
                    json!({"name":"busy","sync_timeout":"bad"}),
                ],
            )
            .await,
        ),
    );
    observed.record(
        "negative_enter_sync_timeout",
        normalize_error_message(
            request_json(
                &owner,
                vec![
                    json!("state-enter"),
                    json!(resolved_root.clone()),
                    json!({"name":"busy","sync_timeout":-1}),
                ],
            )
            .await,
        ),
    );
    observed.record(
        "too_large_enter_sync_timeout",
        normalize_error_message(
            request_json(
                &owner,
                vec![
                    json!("state-enter"),
                    json!(resolved_root.clone()),
                    json!({"name":"busy","sync_timeout":86_400_001u64}),
                ],
            )
            .await,
        ),
    );
    observed.record(
        "invalid_leave_sync_timeout",
        normalize_error_message(
            request_json(
                &owner,
                vec![
                    json!("state-leave"),
                    json!(resolved_root.clone()),
                    json!({"name":"busy","sync_timeout":"bad"}),
                ],
            )
            .await,
        ),
    );
    observed.record(
        "negative_leave_sync_timeout",
        normalize_error_message(
            request_json(
                &owner,
                vec![
                    json!("state-leave"),
                    json!(resolved_root.clone()),
                    json!({"name":"busy","sync_timeout":-1}),
                ],
            )
            .await,
        ),
    );
    observed.record(
        "too_large_leave_sync_timeout",
        normalize_error_message(
            request_json(
                &owner,
                vec![
                    json!("state-leave"),
                    json!(resolved_root.clone()),
                    json!({"name":"busy","sync_timeout":86_400_001u64}),
                ],
            )
            .await,
        ),
    );

    let state_enter = request_json(
        &owner,
        vec![
            json!("state-enter"),
            json!(resolved_root.clone()),
            json!({"name":"busy","metadata":"enter-meta"}),
        ],
    )
    .await;
    observed.record(
        "asserted_during",
        normalize_asserted_states_response(
            request_json(
                &owner,
                vec![
                    json!("debug-get-asserted-states"),
                    json!(resolved_root.clone()),
                ],
            )
            .await,
        ),
    );
    observed.record(
        "state_enter_event",
        render_subscription_event(wait_for_subscription_event(&mut sub).await),
    );

    fs::write(paths.root.join("a/deferred.txt"), b"deferred\n").unwrap();

    observed.record(
        "flush_subscriptions",
        normalize_subscription_name(
            normalize_flush_subscriptions_response(
                request_json(
                    &subscriber,
                    vec![
                        json!("flush-subscriptions"),
                        json!(resolved_root.clone()),
                        json!({"sync_timeout": 1000}),
                    ],
                )
                .await,
            ),
            &sub_name,
        ),
    );
    observed.record(
        "flushed_event",
        wait_for_subscription_file(&mut sub, "a/deferred.txt").await,
    );

    let state_leave = request_json(
        &owner,
        vec![
            json!("state-leave"),
            json!(resolved_root.clone()),
            json!({"name":"busy","metadata":"leave-meta"}),
        ],
    )
    .await;
    observed.record(
        "state_leave_event",
        render_subscription_event(wait_for_subscription_event(&mut sub).await),
    );
    observed.record(
        "asserted_after",
        normalize_asserted_states_response(
            request_json(
                &owner,
                vec![
                    json!("debug-get-asserted-states"),
                    json!(resolved_root.clone()),
                ],
            )
            .await,
        ),
    );

    fs::write(paths.root.join("a/resumed.txt"), b"resumed\n").unwrap();
    observed.record(
        "resumed_event",
        wait_for_subscription_file(&mut sub, "a/resumed.txt").await,
    );

    let abandoned_enter = request_json(
        &owner,
        vec![
            json!("state-enter"),
            json!(resolved_root.clone()),
            json!({"name":"busy","metadata":"abandon-meta"}),
        ],
    )
    .await;
    let abandoned_enter_event =
        render_subscription_event(wait_for_subscription_event(&mut sub).await);
    drop(owner);
    let abandoned_leave_event =
        render_subscription_event(wait_for_subscription_event(&mut sub).await);

    observed.record(
        "shutdown_server",
        request_json(&subscriber, vec![json!("shutdown-server")]).await,
    );
    drop(subscriber);
    daemon.wait_for_shutdown();

    observed.record(
        "subscribe_setup",
        json!({
            "subscribe": "<subname>",
            "clock": setup.clock,
            "asserted-states": setup.asserted_states,
            "saved-state-info": setup.saved_state_info,
            "version": setup.version,
        }),
    );
    observed.record(
        "state_enter",
        json!(normalize_state_transition_response(
            state_enter,
            "state-enter"
        )),
    );
    observed.record(
        "state_leave",
        json!(normalize_state_transition_response(
            state_leave,
            "state-leave"
        )),
    );
    observed.record(
        "abandoned_state_enter",
        json!(normalize_state_transition_response(
            abandoned_enter,
            "state-enter"
        )),
    );
    observed.record("abandoned_state_enter_event", json!(abandoned_enter_event));
    observed.record("abandoned_state_leave_event", json!(abandoned_leave_event));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_subscription_drop_state_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-drop-state-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("a")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("a/existing.txt"), b"existing\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let subscriber = connect_named_client(&implementation, &paths, "subscriber").await;

    let resolved = subscriber
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();
    let resolved_root = resolved.project_root().to_path_buf();

    let owner = connect_named_client(&implementation, &paths, "owner").await;

    let (mut sub, setup) = subscriber
        .subscribe::<NameOnly>(
            &resolved,
            SubscribeRequest {
                fields: vec!["name"],
                drop: vec!["busy"],
                ..SubscribeRequest::default()
            },
        )
        .await
        .unwrap();
    let sub_name = sub.name().to_string();

    observed.record(
        "initial_event",
        render_subscription_event(wait_for_subscription_event(&mut sub).await),
    );

    let state_enter = request_json(
        &owner,
        vec![
            json!("state-enter"),
            json!(resolved_root.clone()),
            json!({"name":"busy","metadata":"enter-meta"}),
        ],
    )
    .await;
    observed.record(
        "state_enter_event",
        render_subscription_event(wait_for_subscription_event(&mut sub).await),
    );

    fs::write(paths.root.join("a/dropped.txt"), b"dropped\n").unwrap();
    wait_for_name_in_query(&subscriber, &resolved_root, "a/dropped.txt").await;

    observed.record(
        "pre_flush_event",
        try_wait_for_subscription_event(&mut sub, Duration::from_millis(750))
            .await
            .map_or(serde_json::Value::Null, render_subscription_event),
    );

    observed.record(
        "flush_subscriptions",
        normalize_subscription_name(
            normalize_flush_subscriptions_response(
                request_json(
                    &subscriber,
                    vec![
                        json!("flush-subscriptions"),
                        json!(resolved_root.clone()),
                        json!({"sync_timeout": 1000}),
                    ],
                )
                .await,
            ),
            &sub_name,
        ),
    );

    let state_leave = request_json(
        &owner,
        vec![
            json!("state-leave"),
            json!(resolved_root.clone()),
            json!({"name":"busy","metadata":"leave-meta"}),
        ],
    )
    .await;
    observed.record(
        "state_leave_event",
        render_subscription_event(wait_for_subscription_event(&mut sub).await),
    );

    fs::write(paths.root.join("a/resumed.txt"), b"resumed\n").unwrap();
    wait_for_name_in_query(&subscriber, &resolved_root, "a/resumed.txt").await;
    observed.record(
        "resumed_event",
        wait_for_subscription_file(&mut sub, "a/resumed.txt").await,
    );

    observed.record(
        "shutdown_server",
        request_json(&subscriber, vec![json!("shutdown-server")]).await,
    );
    drop(owner);
    drop(subscriber);
    daemon.wait_for_shutdown();

    observed.record(
        "subscribe_setup",
        json!({
            "subscribe": "<subname>",
            "clock": setup.clock,
            "asserted-states": setup.asserted_states,
            "saved-state-info": setup.saved_state_info,
            "version": setup.version,
        }),
    );
    observed.record(
        "state_enter",
        json!(normalize_state_transition_response(
            state_enter,
            "state-enter"
        )),
    );
    observed.record(
        "state_leave",
        json!(normalize_state_transition_response(
            state_leave,
            "state-leave"
        )),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_subscription_defer_vcs_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("subscription-defer-vcs-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join(".hg")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("foo"), b"foo\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();
    let resolved_root = resolved.project_root().to_path_buf();

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();
    let sub_name = sub.name().to_string();

    observed.record(
        "initial_event",
        render_subscription_event(wait_for_subscription_event(&mut sub).await),
    );

    fs::write(paths.root.join(".hg/wlock"), b"locked\n").unwrap();
    wait_for_name_in_query(&client, &resolved_root, ".hg/wlock").await;

    let pre_flush_event = observed.record(
        "pre_flush_event",
        try_wait_for_subscription_event(&mut sub, Duration::from_millis(750))
            .await
            .map_or(serde_json::Value::Null, render_subscription_event),
    );

    observed.record(
        "flush_subscriptions",
        normalize_subscription_name(
            normalize_flush_subscriptions_response(
                request_json(
                    &client,
                    vec![
                        json!("flush-subscriptions"),
                        json!(resolved_root.clone()),
                        json!({"sync_timeout": 1000}),
                    ],
                )
                .await,
            ),
            &sub_name,
        ),
    );

    observed.record(
        "post_flush_event",
        if pre_flush_event.is_null() {
            wait_for_subscription_file(&mut sub, ".hg/wlock").await
        } else {
            serde_json::Value::Null
        },
    );

    fs::remove_file(paths.root.join(".hg/wlock")).unwrap();
    fs::write(paths.root.join("resumed.txt"), b"resumed\n").unwrap();
    wait_for_name_in_query(&client, &resolved_root, "resumed.txt").await;
    observed.record(
        "resumed_event",
        wait_for_subscription_file(&mut sub, "resumed.txt").await,
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "subscribe_setup",
        json!({
            "subscribe": "<subname>",
            "clock": setup.clock,
            "asserted-states": setup.asserted_states,
            "saved-state-info": setup.saved_state_info,
            "version": setup.version,
        }),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_subscription_validation_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-validation-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    let other_root = paths.base.join("other-root");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&other_root).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    write_watchmanconfig(&other_root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root])).unwrap(),
    );
    let watch_root = watch_path(&watch_root);
    let other_watch_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", other_root])).unwrap(),
    );
    let other_watch_root = watch_path(&other_watch_root);

    observed.record(
        "first_subscribe",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(
                &json!(["subscribe", watch_root.clone(), "sub_dup", {"fields": ["name"]}]),
            )
            .unwrap(),
        ),
    );
    let first_initial = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });

    observed.record(
        "invalid_expression",
        normalize_error_presence(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "subscribe",
                watch_root.clone(),
                "retry",
                {"fields": ["name"], "expression": ["unknown"]}
            ]))
            .unwrap(),
        )),
    );
    observed.record(
        "no_unilateral_after_invalid_expression",
        try_wait_for_json_matching(
            &mut stream,
            &mut read_buffer,
            |_| true,
            Duration::from_millis(250),
        )
        .is_none(),
    );
    let subscriptions_after_invalid_expression =
        normalize_debug_get_subscriptions_subset(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["debug-get-subscriptions", watch_root.clone()])).unwrap(),
        ));
    observed.record(
        "retry_subscribe",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "subscribe",
                watch_root.clone(),
                "retry",
                {"fields": ["name"]}
            ]))
            .unwrap(),
        ),
    );
    let retry_initial = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });

    let mut independent_stream = connect_json_socket(&paths.sock);
    let mut independent_read_buffer = Vec::new();
    observed.record(
        "independent_invalid",
        normalize_error_presence(socket_json_request(
            &mut independent_stream,
            &mut independent_read_buffer,
            &serde_json::to_vec(&json!([
                "subscribe",
                watch_root.clone(),
                "independent-retry",
                {"fields": ["name", 42]}
            ]))
            .unwrap(),
        )),
    );
    observed.record(
        "independent_no_unilateral_after_rejection",
        try_wait_for_json_matching(
            &mut independent_stream,
            &mut independent_read_buffer,
            |_| true,
            Duration::from_millis(250),
        )
        .is_none(),
    );
    observed.record(
        "independent_retry",
        socket_json_request(
            &mut independent_stream,
            &mut independent_read_buffer,
            &serde_json::to_vec(&json!([
                "subscribe",
                watch_root.clone(),
                "independent-retry",
                {"fields": ["name"]}
            ]))
            .unwrap(),
        ),
    );
    let independent_initial = read_next_json_matching(
        &mut independent_stream,
        &mut independent_read_buffer,
        |value| {
            value
                .get("unilateral")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        },
    );
    let primary_after_independent = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-get-subscriptions", watch_root.clone()])).unwrap(),
    );
    let independent_subscriptions = socket_json_request(
        &mut independent_stream,
        &mut independent_read_buffer,
        &serde_json::to_vec(&json!(["debug-get-subscriptions", watch_root.clone()])).unwrap(),
    );
    observed.record(
        "duplicate_subscribe",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(
                &json!(["subscribe", watch_root.clone(), "sub_dup", {"fields": ["name"]}]),
            )
            .unwrap(),
        ),
    );
    observed.record(
        "unsubscribe",
        normalize_unsubscribe_response(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["unsubscribe", watch_root.clone(), "sub_dup"])).unwrap(),
        )),
    );
    observed.record(
        "resubscribe",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(
                &json!(["subscribe", watch_root.clone(), "sub_dup", {"fields": ["name"]}]),
            )
            .unwrap(),
        ),
    );
    observed.record("other_subscribe", socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["subscribe", other_watch_root.clone(), "sub_other_root", {"fields": ["name"]}]),
        )
        .unwrap(),
    ));

    observed.record(
        "invalid_sync_timeout",
        normalize_error_presence(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(
                &json!(["flush-subscriptions", watch_root.clone(), {"sync_timeout": "bad"}]),
            )
            .unwrap(),
        )),
    );
    observed.record(
        "negative_sync_timeout",
        normalize_error_presence(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(
                &json!(["flush-subscriptions", watch_root.clone(), {"sync_timeout": -1}]),
            )
            .unwrap(),
        )),
    );
    observed.record(
        "non_object_third_arg",
        normalize_error_presence(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "flush-subscriptions",
                watch_root.clone(),
                "bad-third-arg"
            ]))
            .unwrap(),
        )),
    );
    observed.record(
        "unknown_subscription",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "flush-subscriptions",
                watch_root.clone(),
                {"subscriptions": ["missing"], "sync_timeout": 0}
            ]))
            .unwrap(),
        ),
    );
    observed.record(
        "cross_root_subscription",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "flush-subscriptions",
                watch_root.clone(),
                {"subscriptions": ["sub_other_root"], "sync_timeout": 0}
            ]))
            .unwrap(),
        ),
    );
    drop(independent_stream);
    observed.record(
        "shutdown_server",
        socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#),
    );
    drop(stream);

    daemon.wait_for_shutdown();

    observed.record(
        "first_initial",
        json!(normalize_subscription_name(first_initial, "sub_dup")),
    );
    observed.record(
        "subscriptions_after_invalid_expression",
        json!(subscriptions_after_invalid_expression),
    );
    observed.record(
        "retry_initial",
        json!(normalize_subscription_name(retry_initial, "retry")),
    );
    observed.record(
        "independent_initial",
        json!(normalize_subscription_name(
            independent_initial,
            "independent-retry"
        )),
    );
    observed.record(
        "primary_after_independent",
        json!(normalize_debug_get_subscriptions_subset(
            primary_after_independent
        )),
    );
    observed.record(
        "independent_subscriptions",
        json!(normalize_debug_get_subscriptions_subset(
            independent_subscriptions
        )),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_semantics_scenario(implementation: Implementation) -> serde_json::Value {
    assert_not_root("unreadable-file behavior");
    let paths = scenario_paths(&format!("query-semantics-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("empty-dir")).unwrap();
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::create_dir_all(paths.root.join("Hello")).unwrap();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::create_dir_all(paths.root.join("scoped")).unwrap();
    fs::create_dir_all(paths.root.join("src/inner")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();
    fs::write(paths.root.join(".hidden.c"), b"hidden\n").unwrap();
    fs::write(paths.root.join(".hidden.RS"), b"hidden-rs\n").unwrap();
    fs::write(paths.root.join("HelloFile"), b"x\n").unwrap();
    fs::write(paths.root.join("hello.c"), b"x\n").unwrap();
    fs::write(paths.root.join("escape*star.h"), b"x\n").unwrap();
    fs::write(paths.root.join("src/main.rs"), b"main\n").unwrap();
    fs::write(paths.root.join("src/inner/helper.TXT"), b"helper\n").unwrap();
    fs::write(paths.root.join("empty.txt"), b"").unwrap();
    fs::write(paths.root.join("hashed.txt"), b"watchman").unwrap();
    fs::write(paths.root.join("cursor-before.txt"), b"before\n").unwrap();
    fs::write(paths.root.join("nested/nonempty.txt"), b"nonempty\n").unwrap();
    fs::write(paths.root.join("permission-denied.txt"), b"forbidden").unwrap();
    fs::write(paths.root.join("scoped/keep.txt"), b"keep\n").unwrap();
    symlink("src/main.rs", paths.root.join("src-link")).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![
                json!("watch-project"),
                json!(paths.root.join("includes/second")),
            ],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    for (label, spec) in [
        (
            "watch_project_query",
            json!({
                "fields": ["name"],
                "relative_root": "includes/second",
            }),
        ),
        (
            "fresh_instance_empty",
            json!({
                "fields": ["name"],
                "empty_on_fresh_instance": true,
            }),
        ),
        (
            "default_fields",
            json!({
                "path": [
                    {"path": "src/main.rs", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
            }),
        ),
        (
            "rich_fields",
            json!({
                "fields": [
                    "name",
                    "exists",
                    "type",
                    "size",
                    "cclock",
                    "oclock",
                    "symlink_target",
                    "content.sha1hex",
                ],
                "path": [
                    {"path": "src/main.rs", "depth": 0},
                    {"path": "src-link", "depth": 0},
                    {"path": "empty.txt", "depth": 0},
                ],
            }),
        ),
        (
            "scalar_fields",
            json!({
                "fields": [
                    "name",
                    "uid",
                    "gid",
                    "mode",
                    "mtime",
                    "mtime_ms",
                    "mtime_us",
                    "mtime_ns",
                    "mtime_f",
                    "ctime",
                    "ctime_ms",
                    "ctime_us",
                    "ctime_ns",
                    "ctime_f",
                    "atime",
                    "atime_ms",
                    "atime_us",
                    "atime_ns",
                    "atime_f",
                    "ino",
                    "dev",
                    "nlink",
                    "type",
                ],
                "path": [
                    {"path": "src/main.rs", "depth": 0},
                ],
            }),
        ),
        (
            "relative_root",
            json!({
                "fields": ["name"],
                "glob": ["**/*.h"],
                "relative_root": "includes\\second",
            }),
        ),
        (
            "dotfiles_disabled",
            json!({"fields": ["name"], "glob": ["*.c"]}),
        ),
        (
            "dotfiles_enabled",
            json!({"fields": ["name"], "glob": ["*.c"], "glob_includedotfiles": true}),
        ),
        (
            "noescape_disabled",
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": false}),
        ),
        (
            "noescape_enabled",
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": true}),
        ),
        (
            "case_sensitive_true",
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": true}),
        ),
        (
            "case_sensitive_default",
            json!({"fields": ["name"], "glob": ["Hello*"]}),
        ),
        (
            "case_sensitive_false",
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": false}),
        ),
        (
            "dedup_overlap",
            json!({
                "fields": ["name"],
                "glob": ["**/*.h", "**/**/*.h", "includes/*.h"],
            }),
        ),
        (
            "path_depth_unlimited",
            json!({
                "fields": ["name"],
                "path": [{"path": "includes/second/bar.h", "depth": -1}],
            }),
        ),
        ("suffix_string", json!({"fields": ["name"], "suffix": "c"})),
        (
            "suffix_array",
            json!({"fields": ["name"], "suffix": ["c", "txt"]}),
        ),
        ("empty_glob", json!({"fields": ["name"], "glob": []})),
        ("empty_path", json!({"fields": ["name"], "path": []})),
        ("empty_suffix", json!({"fields": ["name"], "suffix": []})),
    ] {
        observed.record(label, query(&client, &watch_root, spec).await);
    }

    observed.record("suffix_glob_conflict", run_json_command(&implementation, &paths, format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"suffix\":[\"c\"],\"glob\":[\"**/*.h\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    observed.record(
        "absolute_glob",
        run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"//fbandroid/*.cpp\"]}}]",
                watch_root.display()
            )
            .as_bytes(),
        ),
    );

    observed.record("bad_glob_noescape", run_json_command(&implementation, &paths, format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"**/*.h\"],\"glob_noescape\":1}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    for (label, spec) in [
        (
            "match_basename",
            json!({
                "fields": ["name"],
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true, "noescape": false}],
            }),
        ),
        (
            "match_case_insensitive",
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "hello*", "basename"],
            }),
        ),
        (
            "match_dotfiles",
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true}],
            }),
        ),
        (
            "match_noescape",
            json!({
                "fields": ["name"],
                "expression": ["match", "escape\\*star.h", "basename", {"noescape": false}],
            }),
        ),
        (
            "ipcre_basename",
            json!({
                "fields": ["name"],
                "expression": ["ipcre", "helper\\.txt$", "basename"],
            }),
        ),
        (
            "imatch_basename",
            json!({
                "fields": ["name"],
                "expression": ["imatch", "*.txt", "basename"],
            }),
        ),
        (
            "suffix_set_expression",
            json!({
                "fields": ["name"],
                "expression": ["suffix", ["rs", "txt"]],
            }),
        ),
        (
            "name_array_wholename",
            json!({
                "fields": ["name"],
                "expression": ["name", ["src/main.rs", "empty.txt"], "wholename"],
            }),
        ),
        (
            "pcre_case_insensitive",
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["pcre", "helper\\.txt$", "basename"],
            }),
        ),
        (
            "dirname",
            json!({
                "fields": ["name"],
                "expression": ["dirname", "src", ["depth", "ge", 1]],
            }),
        ),
        (
            "idirname",
            json!({
                "fields": ["name"],
                "expression": ["idirname", "SRC", ["depth", "ge", 1]],
            }),
        ),
        (
            "dirname_case_insensitive",
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["dirname", "SRC", ["depth", "ge", 1]],
            }),
        ),
        (
            "boolean_combinators",
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": [
                    "allof",
                    ["type", "f"],
                    [
                        "anyof",
                        ["name", "HelloFile"],
                        ["imatch", "*.txt", "basename"]
                    ],
                    ["not", ["name", "hello.c"]]
                ],
            }),
        ),
        (
            "true_expression",
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": "true",
            }),
        ),
        (
            "false_expression",
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": "false",
            }),
        ),
        (
            "empty_expression",
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "nested/nonempty.txt", "depth": 0},
                ],
                "expression": "empty",
            }),
        ),
        (
            "size_zero_expression",
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "nested/nonempty.txt", "depth": 0},
                ],
                "expression": ["size", "eq", 0],
            }),
        ),
        (
            "type_file",
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
                "expression": ["type", "f"],
            }),
        ),
        (
            "type_directory",
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
                "expression": ["type", "d"],
            }),
        ),
        (
            "type_symlink",
            json!({
                "fields": ["name"],
                "expression": ["type", "l"],
            }),
        ),
        (
            "name_case_insensitive",
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["name", "SRC/INNER/HELPER.TXT", "wholename"],
            }),
        ),
        (
            "stat_since_mtime",
            json!({
                "fields": ["name"],
                "path": [{"path": "src/main.rs", "depth": 0}],
                "expression": ["since", 0, "mtime"],
            }),
        ),
    ] {
        observed.record(label, query(&client, &watch_root, spec).await);
    }

    observed.record("stat_since_invalid_clock", run_json_command(&implementation, &paths, format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":[\"since\",\"c:1:1\",\"mtime\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    observed.record(
        "invalid_lock_timeout",
        run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"lock_timeout\":-1}}]",
                watch_root.display()
            )
            .as_bytes(),
        ),
    );

    observed.record(
        "invalid_always_include_directories",
        run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"always_include_directories\":1}}]",
                watch_root.display()
            )
            .as_bytes(),
        ),
    );

    let initial_clock =
        request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let initial_clock_value = initial_clock["clock"].clone();

    observed.record(
        "since_null_clock",
        request_json(
            &client,
            vec![json!("since"), json!(watch_root), json!("c:0:0:0:0")],
        )
        .await,
    );

    observed.record(
        "named_cursor_first",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name", "new"],
                "since": "n:cpp-smoke-cursor",
                "glob": ["cursor-*.txt"],
            }),
        )
        .await,
    );

    fs::write(paths.root.join("cursor-after.txt"), b"after\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "cursor-after.txt").await;

    observed.record(
        "named_cursor_second",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name", "new"],
                "since": "n:cpp-smoke-cursor",
                "glob": ["cursor-*.txt"],
                "sync_timeout": 60000,
            }),
        )
        .await,
    );

    observed.record(
        "named_cursor_third",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "since": "n:cpp-smoke-cursor",
                "glob": ["cursor-*.txt"],
            }),
        )
        .await,
    );

    fs::write(paths.root.join("changed-outside.txt"), b"changed\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "changed-outside.txt").await;

    observed.record(
        "since_pattern",
        request_json(
            &client,
            vec![
                json!("since"),
                json!(watch_root),
                initial_clock_value.clone(),
                json!("*.txt"),
            ],
        )
        .await,
    );

    observed.record(
        "since_plus_path",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "since": initial_clock_value.clone(),
                "path": [{"path": "scoped/keep.txt", "depth": 0}],
                "sync_timeout": 60000,
            }),
        )
        .await,
    );

    fs::write(paths.root.join("src/fresh.rs"), b"fresh\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/fresh.rs").await;

    observed.record(
        "since_plus_glob",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "since": initial_clock_value.clone(),
                "glob": ["**/*.rs"],
                "sync_timeout": 60000,
            }),
        )
        .await,
    );

    observed.record("invalid_relative_root", run_json_command(&implementation, &paths, format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"*/*.h\"],\"relative_root\":\"bogus\"}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    observed.record(
        "malformed_name_expression",
        run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":\"name\"}}]",
                watch_root.display()
            )
            .as_bytes(),
        ),
    );

    observed.record("malformed_name_arity", run_json_command(&implementation, &paths, format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":[\"name\",\"one\",\"two\",\"three\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let delete_clock =
        request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let delete_clock_value = delete_clock["clock"].clone();
    fs::remove_file(paths.root.join("hashed.txt")).unwrap();

    observed.record(
        "deleted_sha1",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name", "content.sha1hex"],
                "since": delete_clock_value,
                "sync_timeout": 60000,
            }),
        )
        .await,
    );

    observed.record(
        "directory_sha1",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "empty-dir"],
            }),
        )
        .await,
    );

    let mut denied_perms = fs::metadata(paths.root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    denied_perms.set_mode(0o000);
    fs::set_permissions(paths.root.join("permission-denied.txt"), denied_perms).unwrap();

    observed.record(
        "unreadable_sha1",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "permission-denied.txt"],
            }),
        )
        .await,
    );

    let mut restored_perms = fs::metadata(paths.root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    restored_perms.set_mode(0o644);
    fs::set_permissions(paths.root.join("permission-denied.txt"), restored_perms).unwrap();

    fs::write(paths.root.join("src/new.rs"), b"new\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/new.rs").await;

    observed.record(
        "since_query",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "since": initial_clock_value,
                "sync_timeout": 60000,
            }),
        )
        .await,
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("initial_clock", json!(initial_clock));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_content_sha1hex_scenario(implementation: Implementation) -> serde_json::Value {
    assert_not_root("unreadable-file behavior");
    let paths = scenario_paths(&format!("query-content-sha1hex-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("dir-only")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("foo"), b"hello\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "first_hash",
        normalize_content_sha1hex_query(
            query(
                &client,
                &watch_root,
                json!({
                    "expression": ["name", "foo"],
                    "fields": ["name", "content.sha1hex"],
                }),
            )
            .await,
        ),
    );

    fs::write(paths.root.join("foo"), b"goodbye\n").unwrap();
    fs::write(paths.root.join("bar"), b"different\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "bar").await;

    observed.record(
        "multi_hash",
        normalize_content_sha1hex_query(
            query(
                &client,
                &watch_root,
                json!({
                    "path": ["foo", "bar"],
                    "fields": ["name", "content.sha1hex"],
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    observed.record(
        "directory_hash",
        normalize_content_sha1hex_query(
            query(
                &client,
                &watch_root,
                json!({
                    "expression": ["name", "dir-only"],
                    "fields": ["name", "content.sha1hex"],
                }),
            )
            .await,
        ),
    );

    let delete_clock = request_json(
        &client,
        vec![
            json!("clock"),
            json!(watch_root.clone()),
            json!({"sync_timeout": 0}),
        ],
    )
    .await["clock"]
        .clone();

    fs::remove_file(paths.root.join("foo")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({
            "fields": ["name", "content.sha1hex"],
            "since": delete_clock.clone(),
            "sync_timeout": 60000,
        }),
        |response| {
            response["files"]
                .as_array()
                .is_some_and(|files| files.iter().any(|entry| file_name(entry) == Some("foo")))
        },
    )
    .await;

    observed.record(
        "deleted_hash",
        normalize_content_sha1hex_query(
            query(
                &client,
                &watch_root,
                json!({
                    "fields": ["name", "content.sha1hex"],
                    "since": delete_clock,
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    fs::write(paths.root.join("permission-denied.txt"), b"forbidden").unwrap();
    let denied_path = paths.root.join("permission-denied.txt");
    let mut denied_perms = fs::metadata(&denied_path).unwrap().permissions();
    denied_perms.set_mode(0o000);
    fs::set_permissions(&denied_path, denied_perms).unwrap();
    wait_for_name_in_query(&client, &watch_root, "permission-denied.txt").await;

    observed.record(
        "denied_hash",
        normalize_content_sha1hex_query(
            query(
                &client,
                &watch_root,
                json!({
                    "expression": ["name", "permission-denied.txt"],
                    "fields": ["name", "content.sha1hex"],
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    let mut restored_perms = fs::metadata(&denied_path).unwrap().permissions();
    restored_perms.set_mode(0o644);
    fs::set_permissions(&denied_path, restored_perms).unwrap();

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_glob_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-glob-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::create_dir_all(paths.root.join("Hello")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("a.c"), b"a\n").unwrap();
    fs::write(paths.root.join("b.c"), b"b\n").unwrap();
    fs::write(paths.root.join(".a.c"), b"dot\n").unwrap();
    fs::write(paths.root.join("HelloFile"), b"x\n").unwrap();
    fs::write(paths.root.join("hello.c"), b"x\n").unwrap();
    fs::write(paths.root.join("includes/a.h"), b"a\n").unwrap();
    fs::write(paths.root.join("includes/b.h"), b"b\n").unwrap();
    fs::write(paths.root.join("includes/second/foo.h"), b"foo\n").unwrap();
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    for (label, spec) in [
        ("glob_none", json!({"glob": ["*.h"], "fields": ["name"]})),
        (
            "glob_relative_root",
            json!({
                "glob": ["*.h"],
                "relative_root": "includes",
                "fields": ["name"],
            }),
        ),
        (
            "glob_recursive",
            json!({"glob": ["**/*.h"], "fields": ["name"]}),
        ),
        (
            "glob_relative_root_windows",
            json!({
                "glob": ["**/*.h"],
                "relative_root": "includes\\second",
                "fields": ["name"],
            }),
        ),
        (
            "glob_relative_root_recursive",
            json!({
                "glob": ["**/*.h"],
                "relative_root": "includes",
                "fields": ["name"],
            }),
        ),
        (
            "glob_dotfiles_default",
            json!({"glob": ["*.c"], "fields": ["name"]}),
        ),
        (
            "glob_dotfiles_enabled",
            json!({
                "glob": ["*.c"],
                "glob_includedotfiles": true,
                "fields": ["name"],
            }),
        ),
        (
            "glob_overlap_dedup",
            json!({
                "glob": ["**/*.h", "**/**/*.h", "includes/*.h"],
                "fields": ["name"],
            }),
        ),
        (
            "glob_case_sensitive_true",
            json!({
                "glob": ["Hello*"],
                "case_sensitive": true,
                "fields": ["name"],
            }),
        ),
        (
            "glob_case_sensitive_default",
            json!({
                "glob": ["Hello*"],
                "fields": ["name"],
            }),
        ),
        (
            "glob_case_sensitive_false",
            json!({
                "glob": ["Hello*"],
                "case_sensitive": false,
                "fields": ["name"],
            }),
        ),
        ("glob_empty", json!({"glob": [], "fields": ["name"]})),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    observed.record("glob_bad_relative_root", normalize_error_presence(run_json_command(&implementation, &paths, format!(
            "[\"query\",\"{}\",{{\"glob\":[\"*/*.h\"],\"relative_root\":\"bogus\",\"fields\":[\"name\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    )));

    observed.record(
        "glob_absolute",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"glob\":[\"//fbandroid/*.cpp\"],\"fields\":[\"name\"]}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_path_generator_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-path-generator-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("foo")).unwrap();
    fs::create_dir_all(paths.root.join("mydir")).unwrap();
    fs::write(paths.root.join("foo/bar"), b"bar\n").unwrap();
    fs::write(paths.root.join("myfile"), b"plain\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    for (label, spec) in [
        ("path_dot", json!({"path": ["."], "fields": ["name"]})),
        (
            "path_dot_relative_root",
            json!({"relative_root": ".", "path": ["."], "fields": ["name"]}),
        ),
        ("path_plain", json!({"path": ["foo"], "fields": ["name"]})),
        (
            "path_relative_root",
            json!({
                "relative_root": "foo",
                "path": ["bar"],
                "fields": ["name"],
            }),
        ),
        (
            "path_relative_root_depth_unlimited",
            json!({
                "relative_root": "foo",
                "path": [{"path": "bar", "depth": -1}],
                "fields": ["name"],
            }),
        ),
        ("path_empty", json!({"path": [], "fields": ["name"]})),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_dedup_results_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-dedup-results-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("includes/a.h"), b"a\n").unwrap();
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record(
        "path_duplicates",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "fields": ["name"],
                    "path": ["includes", {"path": "includes/a.h", "depth": 0}],
                }),
            )
            .await,
        ),
    );

    observed.record(
        "dedup_path_duplicates",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "fields": ["name"],
                    "path": ["includes", {"path": "includes/a.h", "depth": 0}],
                    "dedup_results": true,
                }),
            )
            .await,
        ),
    );

    let initial_clock = request_json(
        &client,
        vec![json!("clock"), json!(watch_root.clone()), json!({})],
    )
    .await["clock"]
        .as_str()
        .expect("clock should be string")
        .to_string();

    fs::write(paths.root.join("includes/second/new.h"), b"new\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "includes/second/new.h").await;

    observed.record(
        "since_plus_path",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "fields": ["name"],
                    "since": initial_clock.clone(),
                    "path": ["includes/second"],
                }),
            )
            .await,
        ),
    );

    observed.record(
        "since_plus_path_dedup",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "fields": ["name"],
                    "since": initial_clock,
                    "path": ["includes/second"],
                    "dedup_results": true,
                }),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_suffix_generator_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-suffix-generator-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("subdir")).unwrap();
    fs::create_dir_all(paths.root.join("mydir")).unwrap();
    fs::create_dir_all(paths.root.join("mydir.dir")).unwrap();
    fs::write(paths.root.join("foo.C"), b"upper\n").unwrap();
    fs::write(paths.root.join("subdir/bar.txt"), b"text\n").unwrap();
    fs::write(paths.root.join("myfile"), b"plain\n").unwrap();
    fs::write(paths.root.join("myfile.txt"), b"txt\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    for (label, spec) in [
        ("suffix_string", json!({"suffix": "c", "fields": ["name"]})),
        (
            "suffix_array",
            json!({"suffix": ["c", "txt"], "fields": ["name"]}),
        ),
        (
            "suffix_relative_root",
            json!({
                "suffix": ["c", "txt"],
                "relative_root": "subdir",
                "fields": ["name"],
            }),
        ),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    observed.record(
        "suffix_invalid_shape",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"suffix\":{{\"a\":\"b\"}}}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "suffix_empty",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"suffix": [], "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_find_command_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("find-command-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::write(paths.root.join("foo.c"), b"int main() {}\n").unwrap();
    fs::write(paths.root.join("bar.txt"), b"bar\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record(
        "find_all_initial",
        normalize_named_file_listing(
            request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
        ),
    );

    observed.record(
        "find_pattern_initial",
        normalize_named_file_listing(
            request_json(
                &client,
                vec![
                    json!("find"),
                    json!(watch_root.clone()),
                    json!("-p"),
                    json!(".*\\.txt$"),
                ],
            )
            .await,
        ),
    );

    fs::remove_file(paths.root.join("bar.txt")).unwrap();
    wait_for_names(&client, &watch_root, &[], &["bar.txt"]).await;

    observed.record(
        "find_after_delete",
        normalize_named_file_listing(
            request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
        ),
    );

    fs::write(paths.root.join("bar.txt"), b"recreated\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "bar.txt").await;
    fs::remove_file(paths.root.join("bar.txt")).unwrap();
    wait_for_names(&client, &watch_root, &[], &["bar.txt"]).await;

    fs::create_dir_all(paths.root.join("adir/subdir")).unwrap();
    fs::write(paths.root.join("adir/subdir/file"), b"file\n").unwrap();
    std::fs::rename(
        paths.root.join("adir/subdir"),
        paths.root.join("adir/overhere"),
    )
    .unwrap();
    wait_for_names(&client, &watch_root, &["adir/overhere/file"], &[]).await;

    observed.record(
        "find_after_first_rename",
        normalize_named_file_listing(
            request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
        ),
    );

    std::fs::rename(paths.root.join("adir"), paths.root.join("bdir")).unwrap();
    wait_for_names(
        &client,
        &watch_root,
        &["bdir/overhere/file"],
        &["adir/overhere/file"],
    )
    .await;

    observed.record(
        "find_after_second_rename",
        normalize_named_file_listing(
            request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
        ),
    );

    let watch_del =
        request_json(&client, vec![json!("watch-del"), json!(watch_root.clone())]).await;
    observed.record(
        "watch_list_after_del",
        request_json(&client, vec![json!("watch-list")]).await,
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("watch_del", json!(watch_del));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_find_pcre_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("find-pcre-surface-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::write(paths.root.join("foo.c"), b"int main() {}\n").unwrap();
    fs::write(paths.root.join("bar.txt"), b"bar\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record(
        "find_lowercase_c",
        normalize_named_file_listing(
            request_json(
                &client,
                vec![
                    json!("find"),
                    json!(watch_root.clone()),
                    json!("-p"),
                    json!(".*c$"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "find_lowercase_txt",
        normalize_named_file_listing(
            request_json(
                &client,
                vec![
                    json!("find"),
                    json!(watch_root.clone()),
                    json!("-p"),
                    json!(".*txt$"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "find_invalid_pcre",
        normalize_error_contains(
            request_json(
                &client,
                vec![
                    json!("find"),
                    json!(watch_root.clone()),
                    json!("-p"),
                    json!("("),
                ],
            )
            .await,
            "at offset 1 in (",
        ),
    );

    observed.record(
        "find_uppercase_case_sensitive",
        normalize_named_file_listing(
            request_json(
                &client,
                vec![
                    json!("find"),
                    json!(watch_root.clone()),
                    json!("-p"),
                    json!(".*C$"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "find_uppercase_case_insensitive",
        normalize_named_file_listing(
            request_json(
                &client,
                vec![
                    json!("find"),
                    json!(watch_root.clone()),
                    json!("-P"),
                    json!(".*C$"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_two_deep_find_metadata_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("two-deep-find-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    fs::create_dir_all(paths.root.join("foo/bar")).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    fs::write(paths.root.join("foo/bar/111"), b"111\n").unwrap();

    wait_for_names(
        &client,
        &watch_root,
        &["foo", "foo/bar", "foo/bar/111"],
        &[],
    )
    .await;

    observed.record(
        "file_find",
        normalize_single_find_stat_entry(
            request_json(
                &client,
                vec![
                    json!("find"),
                    json!(watch_root.clone()),
                    json!("foo/bar/111"),
                ],
            )
            .await,
        ),
    );
    observed.record(
        "dir_find",
        normalize_single_find_stat_entry(
            request_json(
                &client,
                vec![json!("find"), json!(watch_root.clone()), json!("foo/bar")],
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_empty_expression_deletion_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("empty-expression-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::write(paths.root.join("empty"), b"").unwrap();
    fs::write(paths.root.join("notempty"), b"foo").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record(
        "empty_files",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"expression": "empty", "fields": ["name"]}),
            )
            .await,
        ),
    );

    let exists_before_delete = observed.record(
        "exists_before_delete",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"expression": "exists", "fields": ["name"]}),
            )
            .await,
        ),
    );
    let clock = exists_before_delete["clock"].clone();

    fs::remove_file(paths.root.join("empty")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let names = response["files"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|value| file_name(&value).map(str::to_string))
                .collect::<Vec<_>>();
            names == vec!["notempty".to_string()]
        },
    )
    .await;

    observed.record(
        "exists_after_delete",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"expression": "exists", "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "deleted_since",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "since": clock,
                    "expression": ["not", "exists"],
                    "fields": ["name"],
                }),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_permission_denied_scenario(implementation: Implementation) -> serde_json::Value {
    assert_not_root("permission-denied behavior");

    let paths = scenario_paths(&format!("permission-denied-{}", implementation.name()));
    let mut observed = Observations::default();
    let denied_subdir = paths.root.join("subdir");
    fs::create_dir_all(&denied_subdir).unwrap();
    fs::write(paths.root.join("visible.txt"), b"visible\n").unwrap();
    fs::write(denied_subdir.join("hidden.txt"), b"hidden\n").unwrap();

    let mut denied_perms = fs::metadata(&denied_subdir).unwrap().permissions();
    denied_perms.set_mode(0o000);
    fs::set_permissions(&denied_subdir, denied_perms).unwrap();

    let denied_root = paths.base.join("denied-root");
    fs::create_dir_all(&denied_root).unwrap();
    let mut denied_root_perms = fs::metadata(&denied_root).unwrap().permissions();
    denied_root_perms.set_mode(0o000);
    fs::set_permissions(&denied_root, denied_root_perms).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record(
        "exists_with_denied_subdir",
        normalize_permission_denied_query(
            query(
                &client,
                &watch_root,
                json!({"expression": "exists", "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "denied_root_watch",
        normalize_permission_denied_watch_error(
            request_json(&client, vec![json!("watch"), json!(denied_root.clone())]).await,
        ),
    );

    let mut restored_subdir_perms = fs::metadata(&denied_subdir).unwrap().permissions();
    restored_subdir_perms.set_mode(0o755);
    fs::set_permissions(&denied_subdir, restored_subdir_perms).unwrap();

    let mut restored_root_perms = fs::metadata(&denied_root).unwrap().permissions();
    restored_root_perms.set_mode(0o755);
    fs::set_permissions(&denied_root, restored_root_perms).unwrap();

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_fields_contract_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("fields-contract-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    fs::write(paths.root.join("a"), b"").unwrap();
    wait_for_name_in_query(&client, &watch_root, "a").await;

    let fields_query = query(
        &client,
        &watch_root,
        json!({
            "fields": [
                "name",
                "exists",
                "new",
                "size",
                "mode",
                "uid",
                "gid",
                "mtime",
                "mtime_ms",
                "mtime_us",
                "mtime_ns",
                "mtime_f",
                "ctime",
                "ctime_ms",
                "ctime_us",
                "ctime_ns",
                "ctime_f",
                "ino",
                "dev",
                "nlink",
                "oclock",
                "cclock",
            ],
            "since": "n:foo",
        }),
    )
    .await;

    let stat = fs::symlink_metadata(paths.root.join("a")).unwrap();
    observed.record(
        "fields_query",
        normalize_fields_contract_query(fields_query, &stat),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_type_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("type-expression-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("subdir")).unwrap();
    fs::write(paths.root.join("foo.c"), b"foo\n").unwrap();
    fs::write(paths.root.join("subdir/bar.txt"), b"bar\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);
    wait_for_names(
        &client,
        &watch_root,
        &["foo.c", "subdir", "subdir/bar.txt"],
        &[],
    )
    .await;

    observed.record(
        "type_file",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"expression": ["type", "f"], "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "type_dir",
        normalize_type_directory_query(
            query(
                &client,
                &watch_root,
                json!({"expression": ["type", "d"], "fields": ["name", "type"]}),
            )
            .await,
        ),
    );

    observed.record(
        "invalid_type",
        normalize_error_contains(
            query(&client, &watch_root, json!({"expression": ["type", "x"]})).await,
            "invalid type string 'x'",
        ),
    );

    observed.record(
        "missing_type_arg",
        normalize_error_contains(
            query(&client, &watch_root, json!({"expression": "type"})).await,
            "\"type\" term requires a type string parameter",
        ),
    );

    observed.record(
        "non_string_type_arg",
        normalize_error_contains(
            query(&client, &watch_root, json!({"expression": ["type", 123]})).await,
            "First parameter to \"type\" term must be a type string",
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_size_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("size-expression-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::write(paths.root.join("empty"), b"").unwrap();
    fs::write(paths.root.join("notempty"), b"foo").unwrap();
    let one_k = fs::File::create(paths.root.join("1k")).unwrap();
    one_k.set_len(1024).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);
    wait_for_names(&client, &watch_root, &["empty", "notempty", "1k"], &[]).await;

    for (label, spec) in [
        (
            "eq_zero",
            json!({"expression": ["size", "eq", 0], "fields": ["name"]}),
        ),
        (
            "ne_zero",
            json!({"expression": ["size", "ne", 0], "fields": ["name"]}),
        ),
        (
            "gt_zero",
            json!({"expression": ["size", "gt", 0], "fields": ["name"]}),
        ),
        (
            "gt_two",
            json!({"expression": ["size", "gt", 2], "fields": ["name"]}),
        ),
        (
            "ge_three",
            json!({"expression": ["size", "ge", 3], "fields": ["name"]}),
        ),
        (
            "gt_three",
            json!({"expression": ["size", "gt", 3], "fields": ["name"]}),
        ),
        (
            "le_three",
            json!({"expression": ["size", "le", 3], "fields": ["name"]}),
        ),
        (
            "lt_three",
            json!({"expression": ["size", "lt", 3], "fields": ["name"]}),
        ),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    fs::remove_file(paths.root.join("1k")).unwrap();
    wait_for_names(&client, &watch_root, &[], &["1k"]).await;

    observed.record(
        "removed_not_matched",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"expression": ["size", "gt", 100], "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_big_file_size_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("big-file-size-{}", implementation.name()));
    let mut observed = Observations::default();
    let big = paths.root.join("big");
    let file = fs::File::create(&big).unwrap();
    file.set_len(1u64 << 31).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name", "size"], "sync_timeout": 60000}),
        |response| {
            response["files"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .any(|entry| {
                    file_name(&entry) == Some("big")
                        && entry.get("size").and_then(serde_json::Value::as_u64) == Some(1u64 << 31)
                })
        },
    )
    .await;

    observed.record(
        "int32_overflow",
        summarize_big_file_query(
            query(&client, &watch_root, json!({"fields": ["name", "size"]})).await,
        ),
    );

    fs::OpenOptions::new()
        .write(true)
        .open(&big)
        .unwrap()
        .set_len(1u64 << 32)
        .unwrap();

    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name", "size"], "sync_timeout": 60000}),
        |response| {
            response["files"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .any(|entry| {
                    file_name(&entry) == Some("big")
                        && entry.get("size").and_then(serde_json::Value::as_u64) == Some(1u64 << 32)
                })
        },
    )
    .await;

    observed.record(
        "uint32_overflow",
        summarize_big_file_query(
            query(&client, &watch_root, json!({"fields": ["name", "size"]})).await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_big_query_payload_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("big-query-payload-{}", implementation.name()));
    let mut observed = Observations::default();
    let big_sizes = [
        2 * 1024 * 1024 - 256,
        2 * 1024 * 1024 - 193,
        2 * 1024 * 1024 + 185,
    ];

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    let mut big_queries = Vec::new();
    for size in big_sizes {
        let response = query(
            &client,
            &watch_root,
            json!({"expression": ["name", "a".repeat(size)], "fields": ["name"]}),
        )
        .await;
        big_queries.push(summarize_big_query_response(size, response));
    }

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("big_queries", json!(big_queries));
    observed.record("shutdown_server", json!(shutdown));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_dirname_depth_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("dirname-depth-{}", implementation.name()));
    let mut observed = Observations::default();

    for i in 0..5 {
        let istr = i.to_string();
        fs::create_dir_all(
            paths
                .root
                .join(format!("{istr}/{istr}/{istr}/{istr}/{istr}")),
        )
        .unwrap();
        fs::write(paths.root.join("a"), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{istr}/a")), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{istr}a")), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{istr}/{istr}/a")), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{istr}/{istr}/{istr}/a")), b"a\n").unwrap();
        fs::write(
            paths.root.join(format!("{istr}/{istr}/{istr}/{istr}/a")),
            b"a\n",
        )
        .unwrap();
        fs::write(
            paths
                .root
                .join(format!("{istr}/{istr}/{istr}/{istr}/{istr}/a")),
            b"a\n",
        )
        .unwrap();
    }

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    wait_for_names(
        &client,
        &watch_root,
        &["a", "0/0/0/0/0/a", "4/4/4/4/4/a"],
        &[],
    )
    .await;

    for (label, spec) in [
        (
            "root_all",
            json!({
                "expression": ["allof", ["dirname", ""], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "root_gt_four",
            json!({
                "expression": ["allof", ["dirname", "", ["depth", "gt", 4]], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "root_gt_three",
            json!({
                "expression": ["allof", ["dirname", "", ["depth", "gt", 3]], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "zero_all",
            json!({
                "expression": ["allof", ["dirname", "0"], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "one_all",
            json!({
                "expression": ["allof", ["dirname", "1"], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "one_gt_zero",
            json!({
                "expression": ["allof", ["dirname", "1", ["depth", "gt", 0]], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "one_gt_one",
            json!({
                "expression": ["allof", ["dirname", "1", ["depth", "gt", 1]], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "one_gt_two",
            json!({
                "expression": ["allof", ["dirname", "1", ["depth", "gt", 2]], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "one_gt_three",
            json!({
                "expression": ["allof", ["dirname", "1", ["depth", "gt", 3]], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
        (
            "one_gt_four",
            json!({
                "expression": ["allof", ["dirname", "1", ["depth", "gt", 4]], ["name", "a"]],
                "fields": ["name"],
            }),
        ),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_remove_flow_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("remove-flow-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("one/two")).unwrap();
    fs::write(paths.root.join("one/onefile"), b"one\n").unwrap();
    fs::write(paths.root.join("one/two/twofile"), b"two\n").unwrap();
    fs::write(paths.root.join("top"), b"top\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    let initial_listing =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::remove_dir_all(paths.root.join("one")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let names = response["files"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|value| file_name(&value).map(str::to_string))
                .collect::<Vec<_>>();
            names == vec!["top".to_string()]
        },
    )
    .await;
    let after_subtree_remove =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::write(paths.root.join("one"), b"recreated\n").unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let names = response["files"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|value| file_name(&value).map(str::to_string))
                .collect::<Vec<_>>();
            names == vec!["one".to_string(), "top".to_string()]
        },
    )
    .await;
    let after_readd =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::remove_file(paths.root.join("one")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let names = response["files"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|value| file_name(&value).map(str::to_string))
                .collect::<Vec<_>>();
            names == vec!["top".to_string()]
        },
    )
    .await;
    let after_remove_readded_file =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::remove_dir_all(&paths.root).unwrap();
    fs::create_dir_all(paths.root.join("notme")).unwrap();
    observed.record(
        "watch_list_after_root_replace",
        wait_for_watch_list(
            implementation.bin(),
            &paths.sock,
            |roots| {
                !roots
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|root| root == watch_root.to_str().unwrap())
            },
            "watched root to be canceled after root replacement",
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("initial_listing", json!(initial_listing));
    observed.record("after_subtree_remove", json!(after_subtree_remove));
    observed.record("after_readd", json!(after_readd));
    observed.record(
        "after_remove_readded_file",
        json!(after_remove_readded_file),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_glob_mutation_validation_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "glob-mutation-validation-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::write(paths.root.join("includes/a.h"), b"a\n").unwrap();
    fs::write(paths.root.join("includes/b.h"), b"b\n").unwrap();
    fs::write(paths.root.join("includes/second/foo.h"), b"foo\n").unwrap();
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record(
        "initial_one_level_glob",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"glob": ["*/*.h"], "fields": ["name"]}),
            )
            .await,
        ),
    );

    fs::remove_dir_all(paths.root.join("includes/second")).unwrap();
    wait_for_names(
        &client,
        &watch_root,
        &[],
        &["includes/second/foo.h", "includes/second/bar.h"],
    )
    .await;
    observed.record(
        "after_nested_remove",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"glob": ["**/*.h", "**/**/*.h"], "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "one_level_after_nested_remove",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"glob": ["*/*.h"], "fields": ["name"]}),
            )
            .await,
        ),
    );

    fs::remove_file(paths.root.join("includes/a.h")).unwrap();
    wait_for_names(&client, &watch_root, &[], &["includes/a.h"]).await;
    observed.record(
        "one_level_after_unlink",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"glob": ["*/*.h"], "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "invalid_glob_member",
        normalize_error_contains(
            run_json_command(
                &implementation,
                &paths,
                format!(
                    "[\"query\",\"{}\",{{\"glob\":[12345]}}]",
                    watch_root.display()
                )
                .as_bytes(),
            ),
            "expected json string object",
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_path_churn_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("path-churn-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("dir")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("dir/a"), b"dir-a\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    let initial_dir =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::create_dir_all(paths.root.join("foo/bar")).unwrap();
    fs::write(paths.root.join("foo/222"), b"222\n").unwrap();
    let remove_then_add_initial =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::remove_dir_all(paths.root.join("foo")).unwrap();
    let after_remove =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::create_dir_all(paths.root.join("foo")).unwrap();
    fs::write(paths.root.join("foo/222"), b"222\n").unwrap();
    let after_readd =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::create_dir_all(paths.root.join("alt")).unwrap();
    fs::write(paths.root.join("alt/a"), b"alt-a\n").unwrap();
    fs::rename(paths.root.join("dir"), paths.root.join("bye")).unwrap();
    fs::rename(paths.root.join("alt"), paths.root.join("dir")).unwrap();
    let atomic_move =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    fs::remove_dir_all(paths.root.join("dir")).unwrap();
    fs::create_dir_all(paths.root.join("dir")).unwrap();
    fs::write(paths.root.join("dir/a"), b"dir-a-2\n").unwrap();
    let non_atomic_move =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("initial_dir", json!(initial_dir));
    observed.record("remove_then_add_initial", json!(remove_then_add_initial));
    observed.record("after_remove", json!(after_remove));
    observed.record("after_readd", json!(after_readd));
    observed.record("atomic_move", json!(atomic_move));
    observed.record("non_atomic_move", json!(non_atomic_move));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_name_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-name-expression-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("subdir")).unwrap();
    fs::write(paths.root.join("foo.c"), b"foo\n").unwrap();
    fs::write(paths.root.join("subdir/bar.txt"), b"bar\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    for (label, spec) in [
        (
            "iname_string",
            json!({"expression": ["iname", "FOO.c"], "fields": ["name"]}),
        ),
        (
            "iname_array",
            json!({"expression": ["iname", ["FOO.c", "INVALID.txt"]], "fields": ["name"]}),
        ),
        (
            "name_string",
            json!({"expression": ["name", "foo.c"], "fields": ["name"]}),
        ),
        (
            "name_array",
            json!({"expression": ["name", ["foo.c", "invalid"]], "fields": ["name"]}),
        ),
        (
            "name_wholename",
            json!({"expression": ["name", "foo.c", "wholename"], "fields": ["name"]}),
        ),
        (
            "name_wholename_miss",
            json!({"expression": ["name", "bar.txt", "wholename"], "fields": ["name"]}),
        ),
        (
            "name_relative_root_hit",
            json!({
                "expression": ["name", "bar.txt", "wholename"],
                "relative_root": "subdir",
                "fields": ["name"],
            }),
        ),
        (
            "name_relative_root_miss",
            json!({
                "expression": ["name", "foo.c", "wholename"],
                "relative_root": "subdir",
                "fields": ["name"],
            }),
        ),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    observed.record(
        "malformed_name_expression",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"expression\":\"name\"}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "malformed_name_arity",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"expression\":[\"name\",\"one\",\"two\",\"three\"]}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "invalid_name_arg2",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"expression\":[\"name\",2]}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "invalid_name_arg3",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"expression\":[\"name\",\"one\",2]}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "invalid_name_scope",
        normalize_error_presence(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"expression\":[\"name\",\"one\",\"invalid\"]}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_match_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-match-expression-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("foo")).unwrap();
    fs::write(paths.root.join("foo.c"), b"foo\n").unwrap();
    fs::write(paths.root.join("bar.txt"), b"bar\n").unwrap();
    fs::write(paths.root.join("foo/.bar.c"), b"dot\n").unwrap();
    fs::write(paths.root.join("foo/baz.c"), b"baz\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    for (label, spec) in [
        (
            "match_basename",
            json!({"expression": ["match", "*.c"], "fields": ["name"]}),
        ),
        (
            "match_wholename",
            json!({"expression": ["match", "*.c", "wholename"], "fields": ["name"]}),
        ),
        (
            "match_nested_wholename",
            json!({"expression": ["match", "foo/*.c", "wholename"], "fields": ["name"]}),
        ),
        (
            "match_recursive_wholename",
            json!({"expression": ["match", "**/*.c", "wholename"], "fields": ["name"]}),
        ),
        (
            "match_recursive_dotfiles",
            json!({
                "expression": ["match", "**/*.c", "wholename", {"includedotfiles": true}],
                "fields": ["name"],
            }),
        ),
        (
            "match_recursive_subdir",
            json!({"expression": ["match", "foo/**/*.c", "wholename"], "fields": ["name"]}),
        ),
        (
            "match_case_default",
            json!({"expression": ["match", "FOO/*.c", "wholename"], "fields": ["name"]}),
        ),
        (
            "match_case_sensitive_true",
            json!({
                "expression": ["match", "FOO/*.c", "wholename"],
                "case_sensitive": true,
                "fields": ["name"],
            }),
        ),
        (
            "match_case_sensitive_false",
            json!({
                "expression": ["match", "FOO/*.c", "wholename"],
                "case_sensitive": false,
                "fields": ["name"],
            }),
        ),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_option_validation_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "query-option-validation-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("file.txt"), b"file\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "invalid_sync_timeout",
        normalize_error_message(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"sync_timeout\":-1}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "invalid_lock_timeout",
        normalize_error_message(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"lock_timeout\":-1}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "invalid_always_include_directories",
        normalize_error_message(run_json_command(
            &implementation,
            &paths,
            format!(
                "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"always_include_directories\":1}}]",
                watch_root.display()
            )
            .as_bytes(),
        )),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_invalid_expression_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "query-invalid-expression-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record("invalid_expr", normalize_error_message(run_json_command(&implementation, &paths, format!(
            "[\"query\",\"{}\",{{\"expression\":[\"allof\",\"dont-implement-this-term\",[\"anyof\",[\"suffix\",\"apcarc\"]]]}}]",
            watch_root.display()
        )
        .as_bytes(),
    )));

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_exists_and_multislash_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "query-exists-multislash-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("foo/bar")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();
    fs::write(paths.root.join("foo/bar/baz.txt"), b"tracked\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    for (label, spec) in [
        (
            "exists_with_atime_fields",
            json!({
                "fields": ["name", "atime", "atime_ms", "atime_us", "atime_ns", "atime_f"],
                "path": [{"path": "tracked.txt", "depth": 0}],
                "expression": "exists",
            }),
        ),
        (
            "match_multislash",
            json!({
                "fields": ["name"],
                "expression": ["match", "foo////bar//baz.txt", "wholename"],
            }),
        ),
        (
            "glob_multislash",
            json!({
                "fields": ["name"],
                "glob": ["foo////bar//baz.txt"],
            }),
        ),
    ] {
        observed.record(label, query(&client, &watch_root, spec).await);
    }

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_local_saved_state_config_validation_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "local-saved-state-config-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    let storage = paths.base.join("saved-state");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&storage).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("base.txt"), b"base\n").unwrap();

    git_run(&paths.root, &["init", "-b", "main"]);
    git_run(
        &paths.root,
        &["config", "user.email", "watchman@example.com"],
    );
    git_run(&paths.root, &["config", "user.name", "Watchman Test"]);
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "base"]);
    git_run(&paths.root, &["checkout", "-b", "feature"]);

    let mut daemon = start_daemon(&implementation, &paths);

    let watch_project = observed.record(
        "watch_project",
        run_cli_json_request(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "watch-project",
                paths.root.to_str().unwrap(),
            ],
        ),
    );
    let watch_root = watch_project["watch"]
        .as_str()
        .expect("watch-project should report watch root");

    for (label, request) in [
        (
            "missing_local_storage_path",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "non_string_local_storage_path",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": 7,
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "relative_local_storage_path",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": "relative/cache",
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "missing_project",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "local-storage-path": storage.display().to_string(),
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "non_string_project",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": 5,
                                    "local-storage-path": storage.display().to_string(),
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "absolute_project",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": paths.root.display().to_string(),
                                    "local-storage-path": storage.display().to_string(),
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "non_string_project_metadata",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": storage.display().to_string(),
                                    "project-metadata": 5,
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "string_max_commits",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": storage.display().to_string(),
                                    "max-commits": "ten",
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "zero_max_commits",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": storage.display().to_string(),
                                    "max-commits": 0,
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "valid_metadata_and_max_commits",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "expression": ["name", "base.txt", "wholename"],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": storage.display().to_string(),
                                    "project-metadata": "meta",
                                    "max-commits": 1,
                                }
                            }
                        }
                    }
                }
            ]),
        ),
    ] {
        observed.record(label, run_json_request(&implementation, &paths, &request));
    }

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watch_del_all_teardown_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-del-all-teardown-{}", implementation.name()));
    let mut observed = Observations::default();
    let other_root = paths.base.join("other-root");
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::create_dir_all(other_root.join("lib")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    write_watchmanconfig(&other_root, b"{}\n");
    fs::write(paths.root.join("src/a.txt"), b"a\n").unwrap();
    fs::write(other_root.join("lib/b.txt"), b"b\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
    );
    let watch_root = watch_path(&watch_root);
    let watch_other = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", other_root.clone()])).unwrap(),
    );
    let watch_other = watch_path(&watch_other);

    let subscribe_before = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["subscribe", watch_root.clone(), "sub_teardown", {"fields": ["name"]}]),
        )
        .unwrap(),
    );
    let initial_before = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });

    observed.record(
        "trigger_before",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!([
                "trigger",
                watch_root.clone(),
                {
                    "name": "teardown-trigger",
                    "command": ["/bin/true"],
                }
            ]))
            .unwrap(),
        ),
    );
    observed.record(
        "trigger_list_before",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["trigger-list", watch_root.clone()])).unwrap(),
        ),
    );
    let watch_list_before =
        socket_json_request(&mut stream, &mut read_buffer, br#"["watch-list"]"#);

    observed.record(
        "watch_del_all",
        socket_json_request(&mut stream, &mut read_buffer, br#"["watch-del-all"]"#),
    );
    observed.record(
        "watch_list_after",
        socket_json_request(&mut stream, &mut read_buffer, br#"["watch-list"]"#),
    );
    observed.record(
        "watch_del_after",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["watch-del", watch_root.clone()])).unwrap(),
        ),
    );

    observed.record(
        "rewatch",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
        ),
    );
    observed.record(
        "trigger_list_after_rewatch",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["trigger-list", watch_root.clone()])).unwrap(),
        ),
    );
    let subscribe_after = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["subscribe", watch_root.clone(), "sub_teardown", {"fields": ["name"]}]),
        )
        .unwrap(),
    );
    let initial_after = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });

    observed.record(
        "shutdown_server",
        socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#),
    );
    drop(stream);
    daemon.wait_for_shutdown();

    observed.record("watch_root", json!(watch_root));
    observed.record("watch_other", json!(watch_other));
    observed.record(
        "subscribe_before",
        json!(normalize_subscription_name(
            subscribe_before,
            "sub_teardown"
        )),
    );
    observed.record(
        "initial_before",
        json!(normalize_subscription_name(initial_before, "sub_teardown")),
    );
    observed.record("watch_list_before", json!(watch_list_before));
    observed.record(
        "subscribe_after",
        json!(normalize_subscription_name(subscribe_after, "sub_teardown")),
    );
    observed.record(
        "initial_after",
        json!(normalize_subscription_name(initial_after, "sub_teardown")),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_definition_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "trigger-definition-surface-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "extended_trigger",
        normalize_trigger_response(
            request_json(
                &client,
                vec![
                    json!("trigger"),
                    json!(watch_root.clone()),
                    json!({
                        "name": "extended-trigger",
                        "command": ["/bin/true"],
                        "expression": ["suffix", "txt"],
                        "stdin": "/dev/null",
                    }),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "simple_trigger",
        normalize_trigger_response(
            request_json(
                &client,
                vec![
                    json!("trigger"),
                    json!(watch_root.clone()),
                    json!("legacy-trigger"),
                    json!("*.rs"),
                    json!("--"),
                    json!("echo"),
                    json!("ok"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "trigger_list",
        normalize_trigger_list_subset(
            request_json(
                &client,
                vec![json!("trigger-list"), json!(watch_root.clone())],
            )
            .await,
        ),
    );

    observed.record(
        "delete_legacy",
        normalize_trigger_delete_response(
            request_json(
                &client,
                vec![
                    json!("trigger-del"),
                    json!(watch_root.clone()),
                    json!("legacy-trigger"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "trigger_list_after_delete",
        normalize_trigger_list_subset(
            request_json(
                &client,
                vec![json!("trigger-list"), json!(watch_root.clone())],
            )
            .await,
        ),
    );

    observed.record(
        "delete_extended",
        normalize_trigger_delete_response(
            request_json(
                &client,
                vec![
                    json!("trigger-del"),
                    json!(watch_root.clone()),
                    json!("extended-trigger"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "trigger_list_after_all_delete",
        normalize_trigger_list_subset(
            request_json(&client, vec![json!("trigger-list"), json!(watch_root)]).await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_since_env_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-since-env-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("nested/existing.rs"), b"fn main() {}\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.join("nested"))],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    let trigger_create = request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root.clone()),
            json!({
                "name": "since-trigger",
                "command": [script, output],
                "append_files": true,
                "expression": ["suffix", "rs"],
            }),
        ],
    )
    .await;

    wait_for_file_contains(&paths.base.join("trigger-output.txt"), "since_set=");
    observed.record(
        "first_invocation",
        parse_trigger_since_lines(
            &fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap(),
        ),
    );

    fs::write(paths.root.join("nested/updated.rs"), b"fn updated() {}\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "nested/updated.rs").await;
    wait_for_file_contains(&paths.base.join("trigger-output.txt"), "since_set=true");
    observed.record(
        "all_invocations",
        parse_trigger_since_lines(
            &fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap(),
        ),
    );

    let trigger_delete = request_json(
        &client,
        vec![
            json!("trigger-del"),
            json!(watch_root),
            json!("since-trigger"),
        ],
    )
    .await;
    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "trigger_create",
        json!(normalize_trigger_response(trigger_create)),
    );
    observed.record(
        "trigger_delete",
        json!(normalize_trigger_delete_response(trigger_delete)),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_registration_validation_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "trigger-registration-validation-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    for (label, request, expected) in [
        (
            "not_enough_arguments",
            vec![json!("trigger"), json!(watch_root.clone())],
            "not enough arguments",
        ),
        (
            "missing_command",
            vec![json!("trigger"), json!(watch_root.clone()), json!("oink")],
            "no command was specified",
        ),
        (
            "missing_command_after_separator",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!("oink"),
                json!("--"),
            ],
            "no command was specified",
        ),
        (
            "malformed_legacy_command",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!("oink"),
                json!("--"),
                json!(123),
            ],
            "failed to parse query: rule @ position 4 is not a string value",
        ),
        (
            "invalid_name_number",
            vec![json!("trigger"), json!(watch_root.clone()), json!(123)],
            "invalid or missing name",
        ),
        (
            "invalid_name_array",
            vec![json!("trigger"), json!(watch_root.clone()), json!([])],
            "invalid or missing name",
        ),
        (
            "invalid_name_in_object",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": 123}),
            ],
            "invalid or missing name",
        ),
        (
            "missing_command_array",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink"}),
            ],
            "invalid command array",
        ),
        (
            "empty_command_array",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": []}),
            ],
            "invalid command array",
        ),
        (
            "invalid_stdin_string",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stdin": "lemon"}),
            ],
            "invalid stdin value lemon",
        ),
        (
            "invalid_stdin_type",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stdin": 13}),
            ],
            "invalid value for stdin",
        ),
        (
            "invalid_max_files",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "max_files_stdin": -1}),
            ],
            "max_files_stdin must be >= 0",
        ),
        (
            "invalid_stdout",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stdout": "out"}),
            ],
            "stdout: must be prefixed with either > or >>, got out",
        ),
        (
            "invalid_stderr",
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stderr": "out"}),
            ],
            "stderr: must be prefixed with either > or >>, got out",
        ),
    ] {
        observed.record(
            label,
            normalize_error_contains(request_json(&client, request).await, expected),
        );
    }

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_auth_drop_privs_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("auth-drop-privs-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("existing")).unwrap();
    fs::write(paths.root.join("existing/file.txt"), b"hello\n").unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    let alt_root = paths.base.join("alt-root");
    fs::create_dir_all(&alt_root).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch", paths.root.clone()])).unwrap(),
    );
    let watch_root = watch_path(&watch);

    let drop_privs = socket_json_request(&mut stream, &mut read_buffer, br#"["debug-drop-privs"]"#);
    let rewatch_existing = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch", watch_root.clone()])).unwrap(),
    );
    let watch_new_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch", alt_root])).unwrap(),
    );
    let watch_del = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-del", watch_root.clone()])).unwrap(),
    );
    let trigger = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "trigger",
            watch_root.clone(),
            "trig",
            "*.js",
            "--",
            "false"
        ]))
        .unwrap(),
    );

    drop(stream);
    daemon.child.kill().expect("daemon should be killable");
    daemon.wait_for_shutdown();

    observed.record(
        "watch",
        json!(summarize_absolute_root_watch_response(
            watch,
            Some(paths.root.as_path())
        )),
    );
    observed.record("drop_privs", json!(normalize_drop_privs(drop_privs)));
    observed.record(
        "rewatch_existing",
        json!(summarize_absolute_root_watch_response(
            rewatch_existing,
            Some(paths.root.as_path())
        )),
    );
    observed.record(
        "watch_new_root",
        json!(normalize_error_presence(watch_new_root)),
    );
    observed.record("watch_del", json!(normalize_error_presence(watch_del)));
    observed.record("trigger", json!(normalize_error_presence(trigger)));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_contract_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-contract-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("sub1/sub2")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");

    let chdir_output = paths.base.join("trigger-chdir.txt");
    let chdir_script = write_contract_trigger_script(&paths.base);
    let overflow_output = paths.base.join("trigger-overflow.txt");
    let overflow_script = write_contract_trigger_script(&paths.base);

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "chdir_trigger",
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({
                    "name": "contract-env",
                    "command": [chdir_script, chdir_output],
                    "expression": ["suffix", "txt"],
                    "relative_root": "sub1",
                    "chdir": "sub2",
                    "stdin": "/dev/null",
                }),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("sub1/new.txt"), b"hello\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "sub1/new.txt").await;
    wait_for_file_contains(
        &paths.base.join("trigger-chdir.txt"),
        "trigger=contract-env",
    );
    observed.record("chdir_probe", parse_trigger_probe_output(&chdir_output));

    observed.record(
        "overflow_trigger",
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({
                    "name": "contract-overflow",
                    "command": [overflow_script, overflow_output],
                    "expression": ["suffix", "txt"],
                    "stdin": ["name"],
                    "max_files_stdin": 2,
                }),
            ],
        )
        .await,
    );

    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        fs::write(paths.root.join(name), b"x\n").unwrap();
    }
    wait_for_name_in_query(&client, &watch_root, "d.txt").await;
    wait_for_file_contains(
        &paths.base.join("trigger-overflow.txt"),
        "trigger=contract-overflow",
    );
    observed.record(
        "overflow_probe",
        summarize_trigger_overflow_probe(
            parse_trigger_probe_output(&overflow_output),
            &["a.txt", "b.txt", "c.txt", "d.txt"],
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_since_command_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("since-surface-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("changed.txt"), b"before\n").unwrap();
    fs::write(paths.root.join("changed.rs"), b"before\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;
    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = PathBuf::from(watch_project["watch"].as_str().unwrap());

    let initial_clock = request_json(
        &client,
        vec![json!("clock"), json!(watch_root.clone()), json!({})],
    )
    .await;
    let initial_clock_value = initial_clock["clock"].clone();

    fs::write(paths.root.join("changed.txt"), b"after\n").unwrap();
    fs::write(paths.root.join("changed.rs"), b"after\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "changed.txt").await;
    wait_for_name_in_query(&client, &watch_root, "changed.rs").await;

    observed.record(
        "since_null_clock",
        request_json(
            &client,
            vec![
                json!("since"),
                json!(watch_root.clone()),
                json!("c:0:0:0:0"),
            ],
        )
        .await,
    );
    observed.record(
        "since_pattern",
        request_json(
            &client,
            vec![
                json!("since"),
                json!(watch_root.clone()),
                initial_clock_value,
                json!("*.txt"),
            ],
        )
        .await,
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_since_fresh_instance_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("since-fresh-instance-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;
    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = PathBuf::from(watch["watch"].as_str().unwrap());

    fs::write(paths.root.join("111"), b"one\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "111").await;

    let initial_query =
        normalize_name_query(query(&client, &watch_root, json!({"fields": ["name"]})).await);

    observed.record(
        "relative_clock_fresh",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": "c:0:1:0:1", "fields": ["name"]}),
            )
            .await,
        ),
    );

    let pid = request_json(&client, vec![json!("get-pid")]).await["pid"]
        .as_i64()
        .expect("get-pid should return pid");
    observed.record(
        "old_style_clock_fresh",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": format!("c:{pid}:1"), "fields": ["name"]}),
            )
            .await,
        ),
    );

    let clock = request_json(
        &client,
        vec![json!("clock"), json!(watch_root.clone()), json!({})],
    )
    .await["clock"]
        .as_str()
        .expect("clock should be string")
        .to_string();
    let parts: Vec<&str> = clock.split(':').collect();
    assert_eq!(
        parts.len(),
        5,
        "clock should have upstream c:time:pid:root:ticks shape"
    );

    for (label, spec) in [
        (
            "replaced_start_time",
            json!({
                "since": format!("c:0:{}:{}:{}", parts[2], parts[3], parts[4]),
                "fields": ["name"],
            }),
        ),
        (
            "replaced_pid",
            json!({
                "since": format!("c:{}:1:{}:{}", parts[1], parts[3], parts[4]),
                "fields": ["name"],
            }),
        ),
        (
            "replaced_root_number_empty",
            json!({
                "since": format!("c:{}:{}:0:{}", parts[1], parts[2], parts[4]),
                "fields": ["name"],
                "empty_on_fresh_instance": true,
            }),
        ),
    ] {
        observed.record(
            label,
            normalize_name_query(query(&client, &watch_root, spec).await),
        );
    }

    fs::write(paths.root.join("222"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "222").await;

    observed.record(
        "non_fresh_empty",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "since": clock.clone(),
                    "fields": ["name"],
                    "empty_on_fresh_instance": true,
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    fs::remove_file(paths.root.join("111")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({
            "since": "c:0:1:0:1",
            "fields": ["name"],
            "sync_timeout": 60000,
        }),
        |response| {
            let files = response["files"].as_array().cloned().unwrap_or_default();
            let names = files.iter().filter_map(file_name).collect::<Vec<_>>();
            names == vec!["222"]
        },
    )
    .await;

    observed.record(
        "deleted_omitted",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "since": "c:0:1:0:1",
                    "fields": ["name"],
                    "sync_timeout": 60000,
                }),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("initial_query", json!(initial_query));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_named_cursor_contract_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("named-cursor-contract-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = PathBuf::from(watch["watch"].as_str().unwrap());

    observed.record(
        "initial_fresh_cursor",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            )
            .await,
        ),
    );

    fs::write(paths.root.join("one"), b"one\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "one").await;
    observed.record(
        "first_touch",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            )
            .await,
        ),
    );

    observed.record(
        "unchanged",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            )
            .await,
        ),
    );

    fs::write(paths.root.join("one"), b"one-again\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "one").await;
    observed.record(
        "second_touch",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            )
            .await,
        ),
    );

    fs::write(paths.root.join("two"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "two").await;
    fs::remove_file(paths.root.join("one")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({
            "since": "n:testCursor2",
            "fields": ["name", "new", "exists"],
            "sync_timeout": 60000,
        }),
        |response| {
            response["files"].as_array().is_some_and(|files| {
                files.iter().any(|entry| {
                    entry.get("name") == Some(&json!("two"))
                        && entry.get("new") == Some(&json!(true))
                        && entry.get("exists") == Some(&json!(true))
                })
            })
        },
    )
    .await;
    let fresh_cursor_omits_deleted = observed.record(
        "fresh_cursor_omits_deleted",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": "n:testCursor2", "fields": ["name", "new", "exists"]}),
            )
            .await,
        ),
    );

    fs::remove_file(paths.root.join("two")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({
            "since": fresh_cursor_omits_deleted["clock"].clone(),
            "fields": ["name", "new", "exists"],
            "sync_timeout": 60000,
        }),
        |response| {
            response["files"].as_array().is_some_and(|files| {
                files.iter().any(|entry| {
                    entry.get("name") == Some(&json!("two"))
                        && entry.get("new") == Some(&json!(false))
                        && entry.get("exists") == Some(&json!(false))
                })
            })
        },
    )
    .await;
    observed.record(
        "deleted_after_cursor",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": "n:testCursor2", "fields": ["name", "new", "exists"]}),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_recrawl_warning_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-recrawl-warning-{}", implementation.name()));
    let mut observed = Observations::default();
    let suppressed_root = paths.base.join("suppressed-root");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&suppressed_root).unwrap();
    fs::write(paths.root.join("111"), b"one\n").unwrap();
    write_watchmanconfig(&suppressed_root, br#"{"suppress_recrawl_warnings": true}"#);
    fs::write(suppressed_root.join("111"), b"one\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = PathBuf::from(watch["watch"].as_str().unwrap());
    let initial = query(&client, &watch_root, json!({"fields": ["name"]})).await;
    let clock = initial["clock"].clone();

    fs::remove_file(paths.root.join("111")).unwrap();
    observed.record(
        "debug_recrawl",
        request_json(
            &client,
            vec![json!("debug-recrawl"), json!(watch_root.clone())],
        )
        .await,
    );
    fs::write(paths.root.join("222"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "222").await;
    observed.record(
        "recrawl_query",
        normalize_recrawl_warning_query(
            query(
                &client,
                &watch_root,
                json!({"since": clock, "fields": ["name"]}),
            )
            .await,
        ),
    );

    let suppressed_watch = observed.record(
        "suppressed_watch",
        request_json(
            &client,
            vec![json!("watch"), json!(suppressed_root.clone())],
        )
        .await,
    );
    let suppressed_watch_root = PathBuf::from(suppressed_watch["watch"].as_str().unwrap());
    let suppressed_initial =
        query(&client, &suppressed_watch_root, json!({"fields": ["name"]})).await;
    let suppressed_clock = suppressed_initial["clock"].clone();

    fs::remove_file(suppressed_root.join("111")).unwrap();
    observed.record(
        "suppressed_debug_recrawl",
        request_json(
            &client,
            vec![json!("debug-recrawl"), json!(suppressed_watch_root.clone())],
        )
        .await,
    );
    fs::write(suppressed_root.join("222"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &suppressed_watch_root, "222").await;
    observed.record(
        "suppressed_query",
        normalize_recrawl_warning_query(
            query(
                &client,
                &suppressed_watch_root,
                json!({"since": suppressed_clock, "fields": ["name"]}),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "initial_query",
        json!(normalize_recrawl_warning_query(initial)),
    );
    observed.record(
        "suppressed_initial_query",
        json!(normalize_recrawl_warning_query(suppressed_initial)),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_force_recrawl_recovery_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("force-recrawl-recovery-{}", implementation.name()));
    let mut observed = Observations::default();
    let burst_dir = paths.root.join("foo");
    fs::create_dir_all(&burst_dir).unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = watch_path(&watch);

    observed.record(
        "initial_query",
        normalize_named_file_listing(
            query(
                &client,
                &watch_root,
                json!({"fields": ["name"], "sync_timeout": 60000}),
            )
            .await,
        ),
    );

    signal_daemon(&daemon, Signal::SIGSTOP);

    let file_count = 20_000usize;
    let mut expected_names = Vec::with_capacity(file_count + 1);
    expected_names.push("foo".to_string());
    for i in 0..file_count {
        let relative = format!("foo/{i}");
        fs::write(paths.root.join(&relative), i.to_string()).unwrap();
        expected_names.push(relative);
    }

    signal_daemon(&daemon, Signal::SIGCONT);

    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |value| query_matches_expected_names(value, &expected_names),
    )
    .await;

    observed.record(
        "after_resume_query",
        summarize_expected_named_listing(
            query(
                &client,
                &watch_root,
                json!({"fields": ["name"], "sync_timeout": 60000}),
            )
            .await,
            &expected_names,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_request_id_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("request-id-{}", implementation.name()));
    let mut observed = Observations::default();
    let mergebase_main = "1111111111111111111111111111111111111111";
    let log_request_id = "f13bd3bc02c27afe2413932c6fa6c4942b0574b3";
    let scm_request_id = "4c05a798ea1acc7c97b75e61fec5f640d90f8209";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();
    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["tracked.txt"]);
    touch_fake_hg_dirstate(&paths.root, "initial");

    let fake_hg = write_fake_hg_script(&paths.base);
    let mut daemon = start_daemon_with_fake_hg(&implementation, &paths, &fake_hg);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "log_level",
        request_json(&client, vec![json!("log-level"), json!("debug")]).await,
    );
    let log_query = query(
        &client,
        &watch_root,
        json!({"fields": ["name"], "since": "c:0:0", "request_id": log_request_id}),
    )
    .await;

    let scm_query = query(
        &client,
        &watch_root,
        json!({
            "fields": ["name"],
            "request_id": scm_request_id,
            "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
            "since": {"scm": {"mergebase-with": "main"}},
        }),
    )
    .await;
    let hg_request_ids = paths.root.join(".hg/watchman-shim/request-ids.log");
    wait_for_file_contains(&hg_request_ids, scm_request_id);

    let invalid_request_id_request = format!(
        "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"request_id\":7}}]",
        watch_root.display()
    );
    let invalid_request_id =
        wait_for_socket_json_response(&paths.sock, invalid_request_id_request.as_bytes());

    let _shutdown = shutdown_via_cli(&implementation, &paths);
    drop(client);
    daemon.wait_for_shutdown();

    observed.record("log_query", json!(normalize_name_query(log_query)));
    observed.record("scm_query", json!(normalize_name_query(scm_query)));
    observed.record(
        "hg_request_id_seen",
        json!(
            fs::read_to_string(&hg_request_ids)
                .is_ok_and(|contents| contents.contains(scm_request_id))
        ),
    );
    observed.record(
        "invalid_request_id",
        json!(json!({
            "has_error": invalid_request_id.get("error").is_some(),
            "error_mentions_request_id": invalid_request_id
                .get("error")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|error| error.contains("'request_id' must be a string")),
        })),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_query_debug_cookie_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-debug-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;
    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = PathBuf::from(watch_project["watch"].as_str().unwrap());

    observed.record(
        "query_default",
        query(&client, &watch_root, json!({"fields": ["name"]})).await,
    );
    observed.record(
        "query_sync_disabled",
        query(
            &client,
            &watch_root,
            json!({"fields": ["name"], "sync_timeout": 0}),
        )
        .await,
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_git_always_include_directories_scope_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("git-always-include-{}", implementation.name()));
    let mut observed = Observations::default();

    init_git_repo(&paths.root);
    git_run(&paths.root, &["checkout", "-b", "feature"]);
    fs::create_dir_all(paths.root.join("adir")).unwrap();
    fs::write(paths.root.join("adir/file"), b"changed\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "add nested file"]);

    let mut daemon = start_daemon(&implementation, &paths);

    let watch_project = observed.record(
        "watch_project",
        run_cli_json_request(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "watch-project",
                paths.root.to_str().unwrap(),
            ],
        ),
    );
    let watch_root = watch_project["watch"]
        .as_str()
        .expect("watch-project response should contain watch path");

    observed.record(
        "response",
        run_json_request(
            &implementation,
            &paths,
            &json!([
                "query",
                watch_root,
                {
                    "expression": [
                        "anyof",
                        ["match", "adir", "basename"],
                        ["dirname", "adir"],
                    ],
                    "fields": ["name", "type"],
                    "since": {"scm": {"mergebase-with": "main"}},
                    "sync_timeout": 0,
                    "always_include_directories": true,
                }
            ]),
        ),
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_cli_request_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("cli-request-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        b"{\"test-key\":\"test-value\"}\n",
    )
    .unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();
    let missing_sock = paths.base.join("missing.sock");

    let mut daemon = start_daemon(&implementation, &paths);

    observed.record(
        "watch_project",
        run_cli_json_request(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "watch-project",
                paths.root.join("nested").to_str().unwrap(),
            ],
        ),
    );

    observed.record(
        "get_config",
        run_cli_json_request(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "get-config",
                paths.root.to_str().unwrap(),
            ],
        ),
    );

    observed.record(
        "no_pretty_output",
        run_cli_raw_request(
            implementation.bin(),
            &[
                "--no-pretty",
                "--sockname",
                paths.sock.to_str().unwrap(),
                "get-sockname",
            ],
        ),
    );

    observed.record(
        "server_encoding_json",
        run_cli_bser_request(
            implementation.bin(),
            &[
                "--server-encoding",
                "json",
                "--sockname",
                paths.sock.to_str().unwrap(),
                "--output-encoding",
                "bser-v2",
                "get-sockname",
            ],
            false,
        ),
    );

    observed.record(
        "server_encoding_bser_v2",
        run_cli_json_request(
            implementation.bin(),
            &[
                "--server-encoding",
                "bser-v2",
                "--sockname",
                paths.sock.to_str().unwrap(),
                "get-sockname",
            ],
        ),
    );

    let bser_stdin_request = serde_bser::ser::serialize(Vec::new(), vec![json!("get-sockname")])
        .expect("BSER stdin request should serialize");
    observed.record(
        "json_command_bser_stdin",
        run_cli_bser_stdin_command(
            implementation.bin(),
            &["-j", "--sockname", paths.sock.to_str().unwrap()],
            &bser_stdin_request,
        ),
    );

    observed.record(
        "json_command",
        run_json_command(&implementation, &paths, br#"["get-sockname"]"#),
    );

    observed.record(
        "no_spawn",
        run_cli_bser_request(
            implementation.bin(),
            &[
                "--no-spawn",
                "--sockname",
                paths.sock.to_str().unwrap(),
                "--output-encoding",
                "bser-v2",
                "get-sockname",
            ],
            false,
        ),
    );

    observed.record(
        "no_spawn_client_mode_query",
        run_cli_json_command(
            implementation.bin(),
            &[
                "-j",
                "--no-spawn",
                "--sockname",
                missing_sock.to_str().unwrap(),
            ],
            format!(
                r#"["query","{}",{{"fields":["name"]}}]"#,
                paths.root.display()
            )
            .as_bytes(),
        ),
    );

    observed.record(
        "no_local",
        run_cli_json_command_failure(
            implementation.bin(),
            &[
                "-j",
                "--no-spawn",
                "--no-local",
                "--sockname",
                missing_sock.to_str().unwrap(),
            ],
            format!(
                r#"["query","{}",{{"fields":["name"]}}]"#,
                paths.root.display()
            )
            .as_bytes(),
        ),
    );

    observed.record(
        "bser_v1",
        run_cli_request_failure(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "--output-encoding",
                "bser-v1",
                "get-sockname",
            ],
        ),
    );

    observed.record(
        "bser_alias",
        run_cli_bser_request(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "--output-encoding",
                "bser",
                "get-sockname",
            ],
            true,
        ),
    );

    let mut persistent = Command::new(implementation.bin())
        .args([
            "--persistent",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-sockname",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("persistent CLI request failed to launch: {err}"));
    tokio::time::sleep(Duration::from_millis(250)).await;
    observed.record(
        "persistent_running_before_shutdown",
        persistent
            .try_wait()
            .expect("persistent request wait should succeed")
            .is_none(),
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    let persistent_output = persistent
        .wait_with_output()
        .expect("persistent CLI request should finish after shutdown");
    let persistent_output = json!({
        "status": persistent_output.status.code(),
        "stdout": serde_json::from_slice::<serde_json::Value>(&persistent_output.stdout)
            .expect("persistent CLI output should decode as JSON"),
    });
    daemon.wait_for_shutdown();

    observed.record("persistent_output", json!(persistent_output));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_json_command_stdin_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("json-command-stdin-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = start_daemon(&implementation, &paths);

    let sockname = paths.sock.to_str().unwrap();
    let args = ["-j", "--sockname", sockname];

    observed.record(
        "json_no_newline",
        summarize_sockname_response(run_cli_json_command(
            implementation.bin(),
            &args,
            br#"["get-sockname"]"#,
        )),
    );

    observed.record(
        "json_with_newline",
        summarize_sockname_response(run_cli_json_command(
            implementation.bin(),
            &args,
            b"[\"get-sockname\"]\n",
        )),
    );

    observed.record(
        "json_pretty",
        summarize_sockname_response(run_cli_json_command(
            implementation.bin(),
            &args,
            b"[\n\"get-sockname\"\n]\n",
        )),
    );

    let bser_stdin_request = serde_bser::ser::serialize(Vec::new(), vec![json!("get-sockname")])
        .expect("BSER stdin request should serialize");
    observed.record(
        "bser_input",
        summarize_bser_sockname_response(run_cli_bser_stdin_command(
            implementation.bin(),
            &args,
            &bser_stdin_request,
        )),
    );

    observed.record(
        "shutdown_server",
        run_cli_json_request(
            implementation.bin(),
            &["--sockname", sockname, "shutdown-server"],
        ),
    );
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_cli_autospawn_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("cli-autospawn-{}", implementation.name()));
    let mut observed = Observations::default();
    prepare_socket_parent(&paths);
    let runtime_dir = paths
        .sock
        .parent()
        .expect("socket path should have a parent")
        .to_path_buf();

    let output = Command::new(implementation.bin())
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .args([
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--pidfile",
            paths.pid.to_str().unwrap(),
            "--logfile",
            paths.log.to_str().unwrap(),
            "--statefile",
            paths.state.to_str().unwrap(),
            "--output-encoding",
            "bser-v2",
            "get-sockname",
        ])
        .output()
        .unwrap_or_else(|err| panic!("CLI autospawn request failed to launch: {err}"));
    assert!(
        output.status.success(),
        "CLI autospawn request failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let get_sockname =
        decode_bser_response(&output.stdout).expect("CLI autospawn BSER decode should succeed");

    wait_for_file(&paths.sock);
    wait_for_daemon_ready_for_path(&paths.sock);
    wait_for_file(&paths.pid);
    observed.record(
        "pidfile",
        fs::read_to_string(&paths.pid).expect("pidfile should be readable"),
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));

    observed.record("get_sockname", json!(get_sockname));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_short_alias_cli_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("short-alias-cli-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = spawn_daemon_with(
        &implementation,
        &paths,
        implementation.short_alias_daemon_args(&paths),
        &[],
    );
    wait_for_socket(&mut daemon, &paths.sock);

    observed.record(
        "get_sockname",
        run_cli_json_request(
            implementation.bin(),
            &["-U", paths.sock.to_str().unwrap(), "get-sockname"],
        ),
    );

    observed.record(
        "json_command",
        run_cli_json_command(
            implementation.bin(),
            &["-j", "-U", paths.sock.to_str().unwrap()],
            br#"["get-sockname"]"#,
        ),
    );

    observed.record(
        "shutdown_server",
        run_cli_json_request(
            implementation.bin(),
            &["-U", paths.sock.to_str().unwrap(), "shutdown-server"],
        ),
    );
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_version_flag_scenario(implementation: Implementation) -> serde_json::Value {
    let bin = implementation.bin();
    let long = Command::new(bin)
        .arg("--version")
        .output()
        .unwrap_or_else(|err| panic!("version scenario --version failed to launch: {err}"));
    assert!(
        long.status.success(),
        "--version failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&long.stdout),
        String::from_utf8_lossy(&long.stderr),
    );

    let short = Command::new(bin)
        .arg("-v")
        .output()
        .unwrap_or_else(|err| panic!("version scenario -v failed to launch: {err}"));
    assert!(
        short.status.success(),
        "-v failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&short.stdout),
        String::from_utf8_lossy(&short.stderr),
    );

    let long = String::from_utf8(long.stdout).expect("--version output should be UTF-8");
    let short = String::from_utf8(short.stdout).expect("-v output should be UTF-8");
    json!({
        "long_matches_short": long == short,
        "long_has_trailing_newline": long.ends_with('\n'),
        "short_has_trailing_newline": short.ends_with('\n'),
        "long_trimmed_nonempty": !long.trim().is_empty(),
        "short_trimmed_nonempty": !short.trim().is_empty(),
    })
}

async fn run_unknown_command_cli_scenario(implementation: Implementation) -> serde_json::Value {
    let bin = implementation.bin();
    let output = Command::new(bin)
        .arg("unknown-command")
        .output()
        .unwrap_or_else(|err| panic!("unknown-command pretty CLI failed to launch: {err}"));

    let stdout =
        String::from_utf8(output.stdout).expect("unknown-command stdout should be UTF-8 JSON");
    let stderr = String::from_utf8(output.stderr).expect("unknown-command stderr should be UTF-8");
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("unknown-command stdout should be JSON");
    let error = parsed
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();

    json!({
        "success": output.status.success(),
        "stderr_empty": stderr.is_empty(),
        "stdout_nonempty": !stdout.is_empty(),
        "stdout_has_trailing_newline": stdout.ends_with('\n'),
        "error_contains_unknown_command": error.contains("unknown command unknown-command"),
    })
}

async fn run_since_relative_root_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("since-relative-root-{}", implementation.name()));
    let mut observed = Observations::default();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch = observed.record(
        "watch",
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
    );
    let watch_root = PathBuf::from(watch["watch"].as_str().unwrap());
    let clock = request_json(&client, vec![json!("clock"), json!(watch_root.clone())]).await;
    let clock_value = clock["clock"]
        .as_str()
        .expect("clock should be string")
        .to_string();
    let parts: Vec<&str> = clock_value.split(':').collect();
    assert_eq!(
        parts.len(),
        5,
        "clock should have upstream c:time:pid:root:ticks shape"
    );
    let before_clock = format!(
        "c:{}:{}:{}:{}",
        parts[1]
            .parse::<i64>()
            .expect("clock start time should be numeric")
            - 1,
        parts[2],
        parts[3],
        parts[4]
    );

    fs::write(paths.root.join("a"), b"a\n").unwrap();
    fs::create_dir_all(paths.root.join("subdir")).unwrap();
    fs::write(paths.root.join("subdir/foo"), b"foo\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "subdir/foo").await;

    let before_clock_relative = observed.record(
        "before_clock_relative",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({"since": before_clock, "relative_root": "subdir", "fields": ["name"]}),
            )
            .await,
        ),
    );

    fs::write(paths.root.join("b"), b"b\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "b").await;
    let outside_relative_root = observed.record(
        "outside_relative_root",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "since": before_clock_relative["clock"].clone(),
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            )
            .await,
        ),
    );

    touch_path(&paths.root.join("subdir"));
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({
            "since": outside_relative_root["clock"].clone(),
            "relative_root": "subdir",
            "fields": ["name"],
            "sync_timeout": 60000,
        }),
        |response| {
            response["files"]
                .as_array()
                .is_some_and(std::vec::Vec::is_empty)
        },
    )
    .await;
    let subdir_touch_no_delta = observed.record(
        "subdir_touch_no_delta",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "since": outside_relative_root["clock"].clone(),
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            )
            .await,
        ),
    );

    fs::create_dir_all(paths.root.join("subdir/dir2")).unwrap();
    fs::write(paths.root.join("subdir/dir2/bar"), b"bar\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "subdir/dir2/bar").await;
    observed.record(
        "inside_relative_root",
        normalize_name_query(
            query(
                &client,
                &watch_root,
                json!({
                    "since": subdir_touch_no_delta["clock"].clone(),
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            )
            .await,
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_daemon_lifecycle_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("daemon-lifecycle-{}", implementation.name()));
    let mut observed = Observations::default();
    let mut daemon = start_daemon(&implementation, &paths);
    wait_for_file(&paths.pid);

    observed.record(
        "pidfile",
        fs::read_to_string(&paths.pid).expect("pidfile should be readable"),
    );

    let suppressed =
        wait_for_socket_json_response(&paths.sock, br#"["log","debug","startup-suppressed"]"#);
    let log_after_suppressed = fs::read_to_string(&paths.log).unwrap_or_default();
    observed.record(
        "runtime_log_level_response",
        wait_for_socket_json_response(&paths.sock, br#"["log-level","debug"]"#),
    );
    let enabled =
        wait_for_socket_json_response(&paths.sock, br#"["log","debug","enabled-after-update"]"#);

    observed.record(
        "get_pid",
        run_cli_json_request(
            implementation.bin(),
            &["--sockname", paths.sock.to_str().unwrap(), "get-pid"],
        ),
    );

    let shutdown = Command::new(implementation.bin())
        .args([
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ])
        .output()
        .unwrap_or_else(|err| panic!("daemon lifecycle shutdown failed to launch: {err}"));
    assert!(
        shutdown.status.success(),
        "daemon lifecycle shutdown failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&shutdown.stdout),
        String::from_utf8_lossy(&shutdown.stderr),
    );
    let shutdown: serde_json::Value = serde_json::from_slice(&shutdown.stdout)
        .expect("daemon lifecycle shutdown JSON decode should succeed");
    daemon.wait_for_shutdown();

    observed.record("startup_status", json!(0));
    observed.record("startup_log_suppressed_response", json!(suppressed));
    observed.record(
        "startup_log_suppressed_absent",
        json!(!log_after_suppressed.contains("startup-suppressed")),
    );
    observed.record("runtime_log_enabled_response", json!(enabled));
    observed.record("shutdown_server", json!(shutdown));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_inetd_lifecycle_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("inetd-lifecycle-{}", implementation.name()));
    let mut observed = Observations::default();
    prepare_socket_parent(&paths);
    let runtime_dir = paths
        .sock
        .parent()
        .expect("socket path should have a parent")
        .to_path_buf();

    let listener = UnixListener::bind(&paths.sock).unwrap();
    fs::set_permissions(&paths.sock, fs::Permissions::from_mode(0o600))
        .expect("inherited listener should be owner-only");
    let stdin_listener = listener
        .try_clone()
        .expect("inetd listener should be duplicable");

    let child = Command::new(implementation.bin())
        .args(implementation.inetd_daemon_args(&paths))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .stdin(Stdio::from(OwnedFd::from(stdin_listener)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| {
            panic!(
                "failed to spawn {} inetd watchman at {}: {err}",
                implementation.name(),
                implementation.bin().display()
            )
        });

    let mut daemon = ChildGuard {
        implementation: implementation.name(),
        log: paths.log.clone(),
        child,
    };
    drop(listener);

    wait_for_file(&paths.pid);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();
    observed.record(
        "get_sockname",
        socket_json_request(&mut stream, &mut read_buffer, br#"["get-sockname"]"#),
    );
    drop(stream);
    observed.record(
        "shutdown_server",
        wait_for_socket_json_response(&paths.sock, br#"["shutdown-server"]"#),
    );
    daemon.wait_for_shutdown();

    observed.record("socket_exists_after_shutdown", paths.sock.exists());

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_no_save_state_restart_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("no-save-state-restart-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("src")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut first_args = implementation.daemon_args(&paths);
    first_args.push("--no-save-state".to_string());
    let mut daemon = spawn_daemon_with(&implementation, &paths, first_args, &[]);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "trigger_create",
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({
                    "name": "no-save-state-trigger",
                    "command": [script, output],
                    "append_files": true,
                    "stdin": "NAME_PER_LINE",
                    "expression": ["suffix", "txt"],
                }),
            ],
        )
        .await,
    );

    observed.record(
        "first_shutdown",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "statefile_absent_after_first_shutdown",
        !paths.state.exists(),
    );

    let mut restarted = start_daemon(&implementation, &paths);

    let restarted_client = connect_named_client(&implementation, &paths, "restarted client").await;

    observed.record(
        "watch_list_after_restart",
        request_json(&restarted_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "rewatch",
        request_json(
            &restarted_client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    observed.record(
        "trigger_list_after_rewatch",
        request_json(
            &restarted_client,
            vec![json!("trigger-list"), json!(watch_root)],
        )
        .await,
    );

    observed.record(
        "second_shutdown",
        request_json(&restarted_client, vec![json!("shutdown-server")]).await,
    );
    drop(restarted_client);
    restarted.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watch_del_no_save_state_persistence_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "watch-del-no-save-state-persistence-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("src")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut seeded = start_daemon(&implementation, &paths);

    let seeded_client = connect_named_client(&implementation, &paths, "seeded client").await;

    let initial_watch_project = observed.record(
        "initial_watch_project",
        request_json(
            &seeded_client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&initial_watch_project);
    observed.record(
        "initial_trigger_create",
        request_json(
            &seeded_client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({
                    "name": "persisted-watch-del-trigger",
                    "command": ["/bin/true"],
                }),
            ],
        )
        .await,
    );
    observed.record(
        "initial_shutdown",
        request_json(&seeded_client, vec![json!("shutdown-server")]).await,
    );
    drop(seeded_client);
    seeded.wait_for_shutdown();

    let mut no_save_state_args = implementation.daemon_args(&paths);
    no_save_state_args.push("--no-save-state".to_string());
    let mut transient = spawn_daemon_with(&implementation, &paths, no_save_state_args, &[]);
    wait_for_socket(&mut transient, &paths.sock);

    let transient_client = connect_named_client(&implementation, &paths, "transient client").await;

    observed.record(
        "watch_list_before_delete",
        request_json(&transient_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "trigger_list_before_delete",
        request_json(
            &transient_client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );
    observed.record(
        "watch_del",
        request_json(
            &transient_client,
            vec![json!("watch-del"), json!(watch_root.clone())],
        )
        .await,
    );
    observed.record(
        "watch_list_after_delete",
        request_json(&transient_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "transient_shutdown",
        request_json(&transient_client, vec![json!("shutdown-server")]).await,
    );
    drop(transient_client);
    transient.wait_for_shutdown();

    let mut restarted = start_daemon(&implementation, &paths);

    let restarted_client = connect_named_client(&implementation, &paths, "restarted client").await;

    observed.record(
        "watch_list_after_restart",
        request_json(&restarted_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "trigger_list_after_restart",
        request_json(
            &restarted_client,
            vec![json!("trigger-list"), json!(watch_root)],
        )
        .await,
    );
    observed.record(
        "final_shutdown",
        request_json(&restarted_client, vec![json!("shutdown-server")]).await,
    );
    drop(restarted_client);
    restarted.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_watch_del_all_no_save_state_persistence_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "watch-del-all-no-save-state-persistence-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    let other_root = paths.base.join("other-root");
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::create_dir_all(other_root.join("lib")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    write_watchmanconfig(&other_root, b"{}\n");

    let mut seeded = start_daemon(&implementation, &paths);

    let seeded_client = connect_named_client(&implementation, &paths, "seeded client").await;

    let initial_watch_project = observed.record(
        "initial_watch_project",
        request_json(
            &seeded_client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&initial_watch_project);
    let other_watch_project = observed.record(
        "other_watch_project",
        request_json(
            &seeded_client,
            vec![json!("watch-project"), json!(other_root.clone())],
        )
        .await,
    );
    let other_watch_root = watch_path(&other_watch_project);

    observed.record(
        "first_trigger_create",
        request_json(
            &seeded_client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({
                    "name": "persisted-watch-del-all-trigger-a",
                    "command": ["/bin/true"],
                }),
            ],
        )
        .await,
    );
    observed.record(
        "second_trigger_create",
        request_json(
            &seeded_client,
            vec![
                json!("trigger"),
                json!(other_watch_root.clone()),
                json!({
                    "name": "persisted-watch-del-all-trigger-b",
                    "command": ["/bin/true"],
                }),
            ],
        )
        .await,
    );
    observed.record(
        "initial_shutdown",
        request_json(&seeded_client, vec![json!("shutdown-server")]).await,
    );
    drop(seeded_client);
    seeded.wait_for_shutdown();

    let mut no_save_state_args = implementation.daemon_args(&paths);
    no_save_state_args.push("--no-save-state".to_string());
    let mut transient = spawn_daemon_with(&implementation, &paths, no_save_state_args, &[]);
    wait_for_socket(&mut transient, &paths.sock);

    let transient_client = connect_named_client(&implementation, &paths, "transient client").await;

    observed.record(
        "watch_list_before_delete",
        request_json(&transient_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "watch_del_all",
        request_json(&transient_client, vec![json!("watch-del-all")]).await,
    );
    observed.record(
        "watch_list_after_delete",
        request_json(&transient_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "transient_shutdown",
        request_json(&transient_client, vec![json!("shutdown-server")]).await,
    );
    drop(transient_client);
    transient.wait_for_shutdown();

    let mut restarted = start_daemon(&implementation, &paths);

    let restarted_client = connect_named_client(&implementation, &paths, "restarted client").await;

    observed.record(
        "watch_list_after_restart",
        request_json(&restarted_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "trigger_list_after_restart",
        request_json(
            &restarted_client,
            vec![json!("trigger-list"), json!(watch_root)],
        )
        .await,
    );
    observed.record(
        "other_trigger_list_after_restart",
        request_json(
            &restarted_client,
            vec![json!("trigger-list"), json!(other_watch_root)],
        )
        .await,
    );
    observed.record(
        "final_shutdown",
        request_json(&restarted_client, vec![json!("shutdown-server")]).await,
    );
    drop(restarted_client);
    restarted.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_error_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("error-surface-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    observed.record(
        "unknown_command",
        run_json_command(&implementation, &paths, br#"["unknown-command"]"#),
    );

    observed.record(
        "required_capability",
        run_json_command(
            &implementation,
            &paths,
            br#"["version", {"required": ["cmd-unknown-capability"]}]"#,
        ),
    );

    let _watch_root = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.to_str().unwrap(),
        ],
    );

    observed.record(
        "malformed_query",
        run_json_command(
            &implementation,
            &paths,
            format!(
                r#"["query", "{}", {{"fields": ["name", "unknown_field"]}}]"#,
                paths.root.display()
            )
            .as_bytes(),
        ),
    );

    observed.record(
        "unwatched_root",
        run_json_command(
            &implementation,
            &paths,
            format!(
                r#"["query", "{}", {{"fields": ["name"]}}]"#,
                paths.root.join("nested").display()
            )
            .as_bytes(),
        ),
    );

    let malformed_bser_v1 =
        run_socket_bser_command(&paths.sock, &[0, 1, 0x05, 1, 0, 0, 0, 0xff], true);

    let malformed_bser_v2 =
        run_socket_bser_command(&paths.sock, &[0, 2, 0, 0, 0, 0, 0x03, 1, 0xff], false);

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    observed.record("malformed_bser_v1", json!(malformed_bser_v1));
    observed.record("malformed_bser_v2", json!(malformed_bser_v2));
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_scm_saved_state_scenario(implementation: Implementation) -> serde_json::Value {
    assert!(
        git_available(),
        "PARITY_SKIP: required SCM scenario needs git"
    );
    let paths = scenario_paths(&format!("scm-saved-state-{}", implementation.name()));
    let mut observed = Observations::default();
    let storage = paths.base.join("storage");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&storage).unwrap();

    init_git_repo(&paths.root);
    fs::write(paths.root.join("deleted.txt"), b"deleted\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "add deleted"]);
    git_run(&paths.root, &["checkout", "-b", "feature1"]);
    fs::create_dir_all(paths.root.join("a/b/c")).unwrap();
    fs::write(paths.root.join("a/b/c/f1"), b"f1\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "feature1"]);
    git_run(&paths.root, &["checkout", "main"]);
    fs::write(paths.root.join("m1"), b"m1\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "main-progress"]);
    git_run(&paths.root, &["checkout", "-b", "feature"]);
    fs::write(paths.root.join("changed.txt"), b"changed\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "changed"]);
    let changed_only = git_output(&paths.root, &["rev-parse", "HEAD~1"]);
    fs::remove_file(paths.root.join("deleted.txt")).unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "delete"]);

    fs::create_dir_all(storage.join("demo")).unwrap();
    fs::write(storage.join("demo").join(&changed_only), b"saved\n").unwrap();

    fs::write(paths.root.join("after.txt"), b"after\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "after"]);

    let mut daemon = start_daemon(&implementation, &paths);

    let watch_project = observed.record(
        "watch_project",
        run_cli_json_request(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "watch-project",
                paths.root.to_str().unwrap(),
            ],
        ),
    );
    let watch_root = watch_project["watch"].as_str().unwrap().to_string();

    let scm_query = observed.record("scm_query", run_json_command(&implementation, &paths, format!(
            r#"["query", "{watch_root}", {{"fields": ["name"], "since": {{"scm": {{"mergebase-with": "main"}}}}}}]"#
        )
        .as_bytes(),
    ));

    observed.record(
        "always_include_directories_git",
        run_json_request(
            &implementation,
            &paths,
            &json!([
                "query",
                watch_root,
                {
                    "expression": [
                        "anyof",
                        ["match", "a", "basename"],
                        ["dirname", "a"],
                    ],
                    "fields": ["name", "type"],
                    "since": {"scm": {"mergebase-with": "main"}},
                    "always_include_directories": true,
                }
            ]),
        ),
    );

    fs::write(paths.root.join("working.txt"), b"working\n").unwrap();
    let fat_clock_followup = observed.record(
        "fat_clock_followup",
        run_json_request(
            &implementation,
            &paths,
            &json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                    "since": scm_query["clock"].clone(),
                }
            ]),
        ),
    );

    git_run(&paths.root, &["checkout", "-f", "feature1"]);
    for (label, request) in [
        (
            "fat_clock_mergebase_change",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                    "since": fat_clock_followup["clock"].clone(),
                }
            ]),
        ),
        (
            "saved_state_hit",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": storage.display().to_string(),
                                }
                            }
                        }
                    }
                }
            ]),
        ),
        (
            "saved_state_hit_omit_changed_files",
            json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "omit_changed_files": true,
                    "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "demo",
                                    "local-storage-path": storage.display().to_string(),
                                }
                            }
                        }
                    }
                }
            ]),
        ),
    ] {
        observed.record(label, run_json_request(&implementation, &paths, &request));
    }

    observed.record("deleted_generator", run_json_command(&implementation, &paths, format!(
            r#"["query", "{watch_root}", {{"fields": ["name"], "path": ["unmatched"], "since": {{"scm": {{"mergebase-with": "main"}}}}}}]"#
        )
        .as_bytes(),
    ));

    observed.record("saved_state_miss", run_json_command(&implementation, &paths, format!(
            r#"["query", "{}", {{"fields": ["name"], "expression": ["name", "base.txt", "wholename"], "since": {{"scm": {{"mergebase-with": "main", "saved-state": {{"storage": "local", "config": {{"project": "missing", "local-storage-path": "{}"}}}}}}}}}}]"#,
            watch_root,
            storage.display()
        )
        .as_bytes(),
    ));

    observed.record(
        "fail_if_no_saved_state",
        run_json_request(
            &implementation,
            &paths,
            &json!([
                "query",
                watch_root,
                {
                    "fields": ["name"],
                    "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                    "fail_if_no_saved_state": true,
                    "since": {
                        "scm": {
                            "mergebase-with": "main",
                            "saved-state": {
                                "storage": "local",
                                "config": {
                                    "project": "missing",
                                    "local-storage-path": storage.display().to_string(),
                                }
                            }
                        }
                    }
                }
            ]),
        ),
    );

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_hg_scm_query_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("hg-scm-query-{}", implementation.name()));
    let mut observed = Observations::default();
    let mergebase_main = "1111111111111111111111111111111111111111";
    let mergebase_rebased = "2222222222222222222222222222222222222222";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    fs::create_dir_all(paths.root.join("a/b/c")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("a/b/c/f1"), b"f1\n").unwrap();

    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["a/b/c/f1"]);
    touch_fake_hg_dirstate(&paths.root, "initial");

    let fake_hg = write_fake_hg_script(&paths.base);
    let mut daemon = start_daemon_with_fake_hg(&implementation, &paths, &fake_hg);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    let scm_query = observed.record(
        "scm_query",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": {"scm": {"mergebase-with": "main"}},
            }),
        )
        .await,
    );

    observed.record(
        "always_include_directories_hg",
        query(
            &client,
            &watch_root,
            json!({
                "expression": [
                    "anyof",
                    ["match", "a", "basename"],
                    ["dirname", "a"],
                ],
                "fields": ["name", "type"],
                "since": {"scm": {"mergebase-with": "main"}},
                "always_include_directories": true,
            }),
        )
        .await,
    );

    fs::write(paths.root.join("working.txt"), b"working\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "working.txt").await;
    let fat_clock_followup = observed.record(
        "fat_clock_followup",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": scm_query["clock"].clone(),
            }),
        )
        .await,
    );

    write_fake_hg_mergebase(&paths.root, "main", mergebase_rebased);
    write_fake_hg_changed_files(&paths.root, mergebase_rebased, &["rebased.txt"]);
    fs::write(paths.root.join("rebased.txt"), b"rebased\n").unwrap();
    touch_fake_hg_dirstate(&paths.root, "rebased");
    wait_for_name_in_query(&client, &watch_root, "rebased.txt").await;
    observed.record(
        "fat_clock_mergebase_change",
        query(
            &client,
            &watch_root,
            json!({
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": fat_clock_followup["clock"].clone(),
            }),
        )
        .await,
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_hg_scm_subscription_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("hg-scm-subscription-{}", implementation.name()));
    let mut observed = Observations::default();
    let mergebase_main = "3333333333333333333333333333333333333333";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("changed.txt"), b"changed\n").unwrap();

    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["changed.txt"]);
    touch_fake_hg_dirstate(&paths.root, "initial-subscription");

    let fake_hg = write_fake_hg_script(&paths.base);
    let mut daemon = start_daemon_with_fake_hg(&implementation, &paths, &fake_hg);

    let client = connect_client(&implementation, &paths).await;

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = observed.record(
        "watch_project",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
        ),
    );
    let watch_root = watch_path(&watch_project);

    let (subscribe_ack, subscribe_packets) = socket_json_request_collect_packets(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "subscribe",
            watch_root.clone(),
            "scm-sub",
            {
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": {"scm": {"mergebase-with": "main"}},
            }
        ]))
        .unwrap(),
    );
    let initial_event = subscribe_packets
        .into_iter()
        .find(|value| {
            value
                .get("unilateral")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
        .unwrap_or(serde_json::Value::Null);

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    drop(stream);
    drop(client);
    daemon.wait_for_shutdown();

    observed.record(
        "subscribe_ack",
        json!(summarize_scm_subscription_response(subscribe_ack)),
    );
    observed.record(
        "initial_event",
        json!(summarize_scm_subscription_response(initial_event)),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_hg_scm_state_notification_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("hg-scm-state-{}", implementation.name()));
    let mut observed = Observations::default();
    let mergebase_main = "5555555555555555555555555555555555555555";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("changed.txt"), b"changed\n").unwrap();

    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["changed.txt"]);
    touch_fake_hg_dirstate(&paths.root, "state-notification");

    let fake_hg = write_fake_hg_script(&paths.base);
    let mut daemon = start_daemon_with_fake_hg(&implementation, &paths, &fake_hg);

    let owner = connect_named_client(&implementation, &paths, "owner").await;

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = observed.record(
        "watch_project",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
        ),
    );
    let watch_root = watch_path(&watch_project);

    let subscribe_ack = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "subscribe",
            watch_root.clone(),
            "scm-state-sub",
            {
                "fields": ["name"],
                "defer": ["busy"],
                "since": {"scm": {"mergebase-with": "main"}},
            }
        ]))
        .unwrap(),
    );
    let initial_event = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });

    let state_enter = request_json(
        &owner,
        vec![
            json!("state-enter"),
            json!(watch_root.clone()),
            json!({"name":"busy","metadata":"meta"}),
        ],
    )
    .await;
    let state_enter_event = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value.get("state-enter").and_then(serde_json::Value::as_str) == Some("busy")
    });

    let state_leave = request_json(
        &owner,
        vec![
            json!("state-leave"),
            json!(watch_root.clone()),
            json!({"name":"busy","metadata":"meta"}),
        ],
    )
    .await;
    let state_leave_event = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value.get("state-leave").and_then(serde_json::Value::as_str) == Some("busy")
    });

    observed.record(
        "shutdown_server",
        request_json(&owner, vec![json!("shutdown-server")]).await,
    );
    drop(owner);
    drop(stream);
    daemon.wait_for_shutdown();

    observed.record(
        "subscribe_ack",
        json!(summarize_scm_subscription_response(subscribe_ack)),
    );
    observed.record(
        "initial_event",
        json!(summarize_scm_subscription_response(initial_event)),
    );
    observed.record(
        "state_enter",
        json!(normalize_state_transition_response(
            state_enter,
            "state-enter"
        )),
    );
    observed.record(
        "state_enter_event",
        json!(summarize_scm_state_event(state_enter_event)),
    );
    observed.record(
        "state_leave",
        json!(normalize_state_transition_response(
            state_leave,
            "state-leave"
        )),
    );
    observed.record(
        "state_leave_event",
        json!(summarize_scm_state_event(state_leave_event)),
    );
    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_subscription_disconnect_cleanup_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-disconnect-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, br#"{"idle_reap_age_seconds":2}"#);
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();

    let (sub, _setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();

    observed.record(
        "before_disconnect",
        request_json(&client, vec![json!("watch-list")]).await,
    );

    let idle_keeper = StdUnixStream::connect(&paths.sock)
        .unwrap_or_else(|err| panic!("{} idle keeper failed: {err}", implementation.name()));

    drop(sub);
    drop(client);

    // Blocking on purpose: the runtime cannot close the dropped client's
    // connection while this thread sleeps, so the daemon observes it as open
    // for the whole idle-reap window. Yielding to the runtime here changes
    // what the daemon reaps.
    std::thread::sleep(Duration::from_secs(3));
    observed.record(
        "after_disconnect",
        run_cli_json_request(
            implementation.bin(),
            &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
        ),
    );

    drop(idle_keeper);

    observed.record("shutdown_server", shutdown_via_cli(&implementation, &paths));
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_subscription_recrawl_warning_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-recrawl-warning-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("a")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("a/lemon.txt"), b"lemon\n").unwrap();

    let mut daemon = start_daemon(&implementation, &paths);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = observed.record(
        "watch_project",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
        ),
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "subscribe",
        normalize_subscription_name(
            socket_json_request(
                &mut stream,
                &mut read_buffer,
                &serde_json::to_vec(&json!([
                    "subscribe",
                    watch_root.clone(),
                    "recrawl_sub",
                    {"fields": ["name"]}
                ]))
                .unwrap(),
            ),
            "recrawl_sub",
        ),
    );
    observed.record(
        "initial_event",
        normalize_subscription_name(
            read_next_json_matching(&mut stream, &mut read_buffer, |value| {
                value
                    .get("unilateral")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
            }),
            "recrawl_sub",
        ),
    );

    observed.record(
        "debug_recrawl",
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["debug-recrawl", watch_root.clone()])).unwrap(),
        ),
    );

    fs::write(paths.root.join("a/after-recrawl.txt"), b"after\n").unwrap();
    observed.record(
        "warning_event",
        normalize_subscription_warning_event(normalize_subscription_name(
            read_next_json_matching(&mut stream, &mut read_buffer, |value| {
                value
                    .get("unilateral")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                    && value.get("warning").is_some()
            }),
            "recrawl_sub",
        )),
    );

    fs::write(paths.root.join("a/still-alive.txt"), b"alive\n").unwrap();
    observed.record(
        "followup_event",
        normalize_subscription_warning_event(normalize_subscription_name(
            read_next_json_matching(&mut stream, &mut read_buffer, |value| {
                value
                    .get("unilateral")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                    && value
                        .get("files")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|files| {
                            files
                                .iter()
                                .any(|entry| entry.as_str() == Some("a/still-alive.txt"))
                        })
            }),
            "recrawl_sub",
        )),
    );

    observed.record(
        "shutdown_server",
        socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#),
    );
    drop(stream);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_restart_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-restart-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("src")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "trigger_create",
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({
                    "name": "restart-trigger",
                    "command": [script, output],
                    "append_files": true,
                    "stdin": "NAME_PER_LINE",
                    "expression": ["suffix", "txt"],
                }),
            ],
        )
        .await,
    );

    observed.record(
        "first_shutdown",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    let mut restarted = start_daemon(&implementation, &paths);

    let restarted_client = connect_named_client(&implementation, &paths, "restarted client").await;

    observed.record(
        "watch_list_after_restart",
        request_json(&restarted_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "trigger_list_after_restart",
        request_json(
            &restarted_client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    fs::write(paths.root.join("src/after-restart.txt"), b"after\n").unwrap();
    wait_for_name_in_query(&restarted_client, &watch_root, "src/after-restart.txt").await;
    wait_for_file_contains(
        &paths.base.join("trigger-output.txt"),
        "src/after-restart.txt",
    );
    observed.record(
        "trigger_output",
        fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap(),
    );

    observed.record(
        "second_shutdown",
        request_json(&restarted_client, vec![json!("shutdown-server")]).await,
    );
    drop(restarted_client);
    restarted.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_del_persistence_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "trigger-del-persistence-{}",
        implementation.name()
    ));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "trigger_create",
        normalize_trigger_response(
            request_json(
                &client,
                vec![
                    json!("trigger"),
                    json!(watch_root.clone()),
                    json!({
                        "name": "persisted-trigger",
                        "command": ["/bin/true"],
                        "expression": ["suffix", "txt"],
                        "stdin": "/dev/null",
                    }),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "trigger_list_before_delete",
        normalize_trigger_list_subset(
            request_json(
                &client,
                vec![json!("trigger-list"), json!(watch_root.clone())],
            )
            .await,
        ),
    );

    observed.record(
        "trigger_delete",
        normalize_trigger_delete_response(
            request_json(
                &client,
                vec![
                    json!("trigger-del"),
                    json!(watch_root.clone()),
                    json!("persisted-trigger"),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "trigger_list_after_delete",
        normalize_trigger_list_subset(
            request_json(
                &client,
                vec![json!("trigger-list"), json!(watch_root.clone())],
            )
            .await,
        ),
    );

    observed.record(
        "first_shutdown",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    let mut restarted = start_daemon(&implementation, &paths);

    let restarted_client = connect_named_client(&implementation, &paths, "restarted client").await;

    observed.record(
        "watch_list_after_restart",
        request_json(&restarted_client, vec![json!("watch-list")]).await,
    );
    observed.record(
        "trigger_list_after_restart",
        normalize_trigger_list_subset(
            request_json(
                &restarted_client,
                vec![json!("trigger-list"), json!(watch_root.clone())],
            )
            .await,
        ),
    );

    observed.record(
        "second_shutdown",
        request_json(&restarted_client, vec![json!("shutdown-server")]).await,
    );
    drop(restarted_client);
    restarted.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_recrawl_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-recrawl-{}", implementation.name()));
    let mut observed = Observations::default();
    write_watchmanconfig(&paths.root, b"{}\n");
    fs::write(paths.root.join("existing.c"), b"int existing;\n").unwrap();

    let legacy_output = paths.base.join("legacy-trigger-output.txt");
    let extended_output = paths.base.join("extended-trigger-output.txt");
    let legacy_script = write_trigger_script(&paths.base, &legacy_output);
    let extended_script = write_trigger_script(&paths.base, &extended_output);

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "legacy_trigger",
        normalize_trigger_response(
            request_json(
                &client,
                vec![
                    json!("trigger"),
                    json!(watch_root.clone()),
                    json!("legacy-recrawl-trigger"),
                    json!("*.c"),
                    json!("--"),
                    json!(legacy_script),
                    json!(legacy_output),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "extended_trigger",
        normalize_trigger_response(
            request_json(
                &client,
                vec![
                    json!("trigger"),
                    json!(watch_root.clone()),
                    json!({
                        "name": "extended-recrawl-trigger",
                        "command": [extended_script, extended_output],
                        "append_files": true,
                        "stdin": "NAME_PER_LINE",
                        "expression": ["suffix", "c"],
                    }),
                ],
            )
            .await,
        ),
    );

    observed.record(
        "trigger_list_before_recrawl",
        normalize_trigger_list_subset(
            request_json(
                &client,
                vec![json!("trigger-list"), json!(watch_root.clone())],
            )
            .await,
        ),
    );

    observed.record(
        "debug_recrawl",
        request_json(
            &client,
            vec![json!("debug-recrawl"), json!(watch_root.clone())],
        )
        .await,
    );

    observed.record(
        "trigger_list_after_recrawl",
        normalize_trigger_list_subset(
            request_json(
                &client,
                vec![json!("trigger-list"), json!(watch_root.clone())],
            )
            .await,
        ),
    );

    let after_recrawl = paths.root.join("after-recrawl.c");
    fs::write(&after_recrawl, b"int after_recrawl;\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "after-recrawl.c").await;
    wait_for_file_contains(&extended_output, "after-recrawl.c");

    observed.record(
        "extended_trigger_output",
        summarize_trigger_recording(
            &fs::read_to_string(&extended_output).unwrap(),
            &["existing.c", "after-recrawl.c"],
        ),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

async fn run_trigger_overlap_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-overlap-{}", implementation.name()));
    let mut observed = Observations::default();
    fs::create_dir_all(paths.root.join("src")).unwrap();
    write_watchmanconfig(&paths.root, b"{}\n");

    let output = paths.base.join("trigger-overlap.txt");
    let script = write_sleepy_trigger_script(&paths.base, &output);

    let mut daemon = start_daemon(&implementation, &paths);

    let client = connect_client(&implementation, &paths).await;

    let watch_project = observed.record(
        "watch_project",
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
    );
    let watch_root = watch_path(&watch_project);

    observed.record(
        "trigger_create",
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({
                    "name": "overlap-trigger",
                    "command": [script, output],
                    "append_files": true,
                    "stdin": "NAME_PER_LINE",
                    "expression": ["suffix", "txt"],
                }),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("src/one.txt"), b"one\n").unwrap();
    wait_for_file_contains(&paths.base.join("trigger-overlap.txt"), "start");

    fs::write(paths.root.join("src/two.txt"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/two.txt").await;
    wait_for_file_contains(&paths.base.join("trigger-overlap.txt"), "end");
    tokio::time::sleep(Duration::from_secs(2)).await;

    observed.record(
        "trigger_output",
        fs::read_to_string(paths.base.join("trigger-overlap.txt")).unwrap(),
    );

    observed.record(
        "shutdown_server",
        request_json(&client, vec![json!("shutdown-server")]).await,
    );
    drop(client);
    daemon.wait_for_shutdown();

    normalize_snapshot(observed.into_snapshot(), &paths)
}

// Keep support items in the test crate's root scope so Cargo reports the same test names.
include!("cpp_smoketest/process_support.rs");
include!("cpp_smoketest/comparison_support.rs");
include!("cpp_smoketest/live_cli.rs");
include!("cpp_smoketest/query_inventory.rs");
