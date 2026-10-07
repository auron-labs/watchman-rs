/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]
#![recursion_limit = "256"]

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::FutureExt;
use serde::Deserialize;
use serde_json::json;
use watchman::CanonicalPath;
use watchman::Connector;
use watchman::SubscriptionData;
use watchman::Value as BserValue;
use watchman::fields::NameOnly;
use watchman::fs_detect::detect_watchman_filesystem_type;
use watchman::pdu::SubscribeRequest;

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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityProfile {
    schema_version: u64,
    profile: String,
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
    for scenario in &profile.test_configuration.required_scenarios {
        println!("COMPATIBILITY_REQUIRED_SCENARIO: {scenario}");
    }
}

fn compatibility_profile() -> CompatibilityProfile {
    serde_json::from_str(COMPATIBILITY_PROFILE)
        .expect("compatibility profile should be valid machine-readable JSON")
}

fn validate_compatibility_profile(profile: &CompatibilityProfile) {
    assert_eq!(
        profile.schema_version, 1,
        "unsupported compatibility profile schema"
    );
    assert_nonempty("profile", &profile.profile);
    assert_nonempty("claim", &profile.claim);

    assert_nonempty("oracle.project", &profile.oracle.project);
    assert_nonempty("oracle.version", &profile.oracle.version);
    assert_nonempty("oracle.source_revision", &profile.oracle.source_revision);
    assert_nonempty("oracle.buildinfo", &profile.oracle.buildinfo);
    assert_nonempty("oracle.distribution", &profile.oracle.distribution);
    assert!(!profile.oracle.build_features.is_empty());
    for feature in &profile.oracle.build_features {
        assert_nonempty("oracle.build_features", feature);
    }
    assert_sha256("oracle.package_sha256", &profile.oracle.package_sha256);
    assert_sha256(
        "oracle.executable_sha256",
        &profile.oracle.executable_sha256,
    );
    assert_eq!(
        profile.macos_oracle.repository,
        "https://github.com/facebook/watchman.git"
    );
    assert_eq!(
        profile.macos_oracle.source_revision,
        profile.oracle.source_revision
    );
    assert_eq!(profile.macos_oracle.version, profile.oracle.version);
    assert_eq!(
        profile.macos_oracle.installer,
        "scripts/install-pinned-macos-watchman.sh"
    );
    assert_eq!(
        profile.macos_oracle.build_command,
        "./autogen.sh && ./configure --prefix=PREFIX --enable-lenient --without-python --disable-cppclient --disable-statedir && make -j2 && make install"
    );
    assert!(profile.macos_oracle.receipt.contains("SHA-256"));

    assert!(
        !profile.supported_hosts.is_empty(),
        "supported_hosts must not be empty"
    );
    for host in &profile.supported_hosts {
        assert_nonempty("supported_hosts.os", &host.os);
        assert_nonempty("supported_hosts.architecture", &host.architecture);
        assert_nonempty("supported_hosts.watcher", &host.watcher);
    }
    let expected_hosts = [
        ("linux", "x86_64", "inotify"),
        ("macos", "x86_64", "fsevents"),
        ("macos", "arm64", "fsevents"),
    ];
    assert_eq!(profile.supported_hosts.len(), expected_hosts.len());
    for (os, architecture, watcher) in expected_hosts {
        assert!(
            profile.supported_hosts.iter().any(|host| {
                host.os == os && host.architecture == architecture && host.watcher == watcher
            }),
            "supported_hosts must include {os} {architecture} with {watcher}"
        );
    }

    assert!(
        !profile.evidence_hosts.is_empty(),
        "evidence_hosts must not be empty"
    );
    for host in &profile.evidence_hosts {
        assert_nonempty("evidence_hosts.os", &host.os);
        assert_nonempty("evidence_hosts.architecture", &host.architecture);
        assert_nonempty("evidence_hosts.runner", &host.runner);
        assert_nonempty("evidence_hosts.oracle", &host.oracle);
    }
    assert!(
        profile.evidence_hosts.iter().any(|host| {
            host.os == "linux" && host.architecture == "x86_64" && host.runner == "ubuntu-24.04"
        }),
        "evidence_hosts must include the pinned Ubuntu parity runner"
    );
    for (architecture, runner) in [("x86_64", "macos-15-intel"), ("arm64", "macos-15")] {
        assert!(
            profile.evidence_hosts.iter().any(|host| {
                host.os == "macos" && host.architecture == architecture && host.runner == runner
            }),
            "evidence_hosts must include the pinned macOS {architecture} parity runner"
        );
    }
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

    assert_nonempty(
        "rust_revision.source_revision",
        &profile.rust_revision.source_revision,
    );
    assert_nonempty("rust_revision.toolchain", &profile.rust_revision.toolchain);
    assert!(
        profile.rust_revision.build_features.is_empty()
            || profile
                .rust_revision
                .build_features
                .iter()
                .all(|feature| !feature.is_empty()),
        "rust_revision.build_features contains an empty feature"
    );

    assert_eq!(profile.independent_consumers.len(), 3);
    let expected_consumers = [
        ("python", "pywatchman", "3.0.0", "pywatchman.client"),
        (
            "node",
            "fb-watchman",
            "2.0.2",
            "require('fb-watchman').Client",
        ),
        (
            "rust",
            "watchman_client",
            "0.9.0",
            "watchman_client::Connector",
        ),
    ];
    for (language, package, version, entry_point) in expected_consumers {
        assert!(
            profile.independent_consumers.iter().any(|consumer| {
                consumer.language == language
                    && consumer.package == package
                    && consumer.version == version
                    && consumer.entry_point == entry_point
            }),
            "independent consumer is not pinned: {language} {package} {version}"
        );
    }

    assert!(!profile.relevant_defaults.root_files.is_empty());
    for root_file in &profile.relevant_defaults.root_files {
        assert_nonempty("relevant_defaults.root_files", root_file);
    }
    assert_nonempty(
        "relevant_defaults.default_socket",
        &profile.relevant_defaults.default_socket,
    );
    assert_eq!(
        profile.relevant_defaults.statefile,
        "Unix default: adjacent to the selected listener; $XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock uses $XDG_RUNTIME_DIR/watchman/watchman-<euid>.state (or ${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.state fallback); custom /path/name uses /path/name.state, including /path/name.sock.state. Clean same-version restarts restore watched roots and trigger registrations. Persistence is best-effort and not crash-durable. Unusable, corrupt, unreadable, unsupported, or partial state starts conservatively and is not overwritten for that daemon run. On Unix filesystems that can represent non-UTF-8 path components, watched roots with such names remain usable at runtime but are omitted from the JSON statefile and must be registered again after restart; filesystems that cannot represent them (such as APFS on macOS) reject the path with EILSEQ, so such a watch cannot be registered. Upstream state import and byte-identical state compatibility are not claimed."
    );
    assert!(profile.relevant_defaults.query_lock_timeout_ms > 0);
    assert!(profile.relevant_defaults.sync_timeout_ms > 0);
    assert_eq!(
        profile.relevant_defaults.settle_ms, 20,
        "the pinned profile declares the upstream local settle default"
    );
    assert!(profile.relevant_defaults.max_request_frame_bytes > 0);
    assert!(profile.relevant_defaults.pending_unilateral_events > 0);

    let configuration = &profile.configuration;
    assert_eq!(
        configuration.supported_sources,
        [
            "WATCHMAN_CONFIG_FILE global JSON object",
            "/etc/watchman.json global JSON object when WATCHMAN_CONFIG_FILE is unset",
            ".watchmanconfig root-local JSON object",
        ]
    );
    assert_eq!(
        configuration.unsupported_sources,
        [
            "~/.watchman.json user configuration",
            "<global-config>.default fallback",
        ]
    );
    assert_eq!(
        configuration.root_admission.keys,
        [
            "illegal_fstypes",
            "illegal_fstypes_advice",
            "enforce_root_files",
            "root_files",
            "root_restrict_files",
        ]
    );
    assert_eq!(
        configuration.root_admission.default_root_files,
        [".watchmanconfig", ".hg", ".git", ".svn"]
    );
    assert!(!configuration.root_admission.default_enforce_root_files);
    assert_eq!(
        configuration.root_local.ignore_dirs_default,
        Vec::<String>::new()
    );
    assert_eq!(
        configuration.root_local.ignore_vcs_default,
        [".git", ".svn", ".hg", ".jj"]
    );
    assert_eq!(configuration.root_local.settle_default_ms, 20);
    assert_eq!(
        configuration.root_local.reload,
        "root-local configuration is fixed when a root is created and reloads after watch-del followed by watch"
    );
    assert_eq!(
        configuration.global_reload,
        "SIGHUP reloads the selected global file on the next runtime poll; malformed reloads retain the previous global configuration"
    );
    assert_eq!(
        configuration.malformed_file_behavior,
        "malformed selected global files log a startup error and use an empty global configuration; malformed selected-global reloads report failure and retain the previous global configuration; malformed root-local JSON is ignored for that root; missing global files use an empty global configuration without fallback"
    );

    let discovery = &profile.discovery;
    assert_eq!(
        discovery.unix_request_precedence,
        [
            "--sockname",
            "WATCHMAN_SOCK",
            "published discovery file",
            "existing default socket"
        ]
    );
    assert_nonempty("discovery.published_file", &discovery.published_file);
    assert_nonempty(
        "discovery.published_file_format",
        &discovery.published_file_format,
    );
    assert_nonempty("discovery.auto_spawn", &discovery.auto_spawn);
    assert_nonempty(
        "discovery.inherited_listener",
        &discovery.inherited_listener,
    );

    assert!(!profile.protocol.encodings.is_empty());
    assert!(!profile.protocol.supported_commands.is_empty());
    for encoding in &profile.protocol.encodings {
        assert_nonempty("protocol.encodings", encoding);
    }
    for command in &profile.protocol.supported_commands {
        assert_nonempty("protocol.supported_commands", command);
        assert!(
            profile
                .protocol
                .advertised_capabilities
                .iter()
                .any(|capability| capability == &format!("cmd-{command}")),
            "protocol.supported_commands entry {command} is not advertised as a capability"
        );
    }
    assert!(!profile.protocol.advertised_capabilities.is_empty());
    for capability in &profile.protocol.advertised_capabilities {
        assert_nonempty("protocol.advertised_capabilities", capability);
        if let Some(command) = capability.strip_prefix("cmd-") {
            assert!(
                profile
                    .protocol
                    .supported_commands
                    .iter()
                    .any(|entry| entry == command),
                "advertised command capability {capability} is not in protocol.supported_commands"
            );
        }
    }
    assert_eq!(
        profile.protocol.platform_native_watcher_capabilities.len(),
        3,
        "the profile declares one native watcher capability for each supported OS"
    );
    assert!(
        profile
            .protocol
            .platform_native_watcher_capabilities
            .iter()
            .any(|watcher| watcher.os == "linux" && watcher.capability == "watcher-inotify")
    );
    assert!(
        profile
            .protocol
            .platform_native_watcher_capabilities
            .iter()
            .any(|watcher| watcher.os == "macos" && watcher.capability == "watcher-fsevents")
    );
    // Windows has no dedicated watcher capability; the notify backend is
    // advertised under the generic `watcher-inotify` name there too.
    assert!(
        profile
            .protocol
            .platform_native_watcher_capabilities
            .iter()
            .any(|watcher| watcher.os == "windows" && watcher.capability == "watcher-inotify")
    );
    assert!(!profile.protocol.omitted_optional_capabilities.is_empty());
    for capability in &profile.protocol.omitted_optional_capabilities {
        assert_nonempty("protocol.omitted_optional_capabilities", capability);
        assert!(
            !profile
                .protocol
                .advertised_capabilities
                .contains(capability),
            "omitted optional capability is advertised: {capability}"
        );
    }
    for omitted in [
        "watcher-eden",
        "watcher-kqueue",
        "watcher-kqueue+fsevents",
        "watcher-win32",
        "cmd-debug-fsevents-inject-drop",
        "cmd-debug-kqueue-and-fsevents-recrawl",
    ] {
        assert!(
            profile
                .protocol
                .omitted_optional_capabilities
                .iter()
                .any(|capability| capability == omitted),
            "protocol.omitted_optional_capabilities must declare {omitted}"
        );
    }

    let configuration = &profile.test_configuration;
    assert_nonempty("test_configuration.harness", &configuration.harness);
    assert_nonempty(
        "test_configuration.oracle_environment",
        &configuration.oracle_environment,
    );
    assert_nonempty("test_configuration.command", &configuration.command);
    assert_nonempty(
        "test_configuration.cargo_command",
        &configuration.cargo_command,
    );
    assert_eq!(configuration.semantic_attempts, 1);
    assert!(configuration.readiness_timeout_seconds > 0);
    assert!(configuration.socket_response_timeout_seconds > 0);
    assert!(configuration.shutdown_timeout_seconds > 0);
    assert!(!configuration.required_scenarios.is_empty());
    assert!(configuration.approved_skips.is_empty());
    assert_nonempty(
        "test_configuration.first_failure_trace",
        &configuration.first_failure_trace,
    );

    let mut scenarios = HashSet::with_capacity(configuration.required_scenarios.len());
    for scenario in &configuration.required_scenarios {
        assert!(
            scenario.starts_with("cpp_and_rust_"),
            "required scenario is not a parity test: {scenario}"
        );
        assert!(
            scenarios.insert(scenario),
            "required scenario is duplicated: {scenario}"
        );
    }
    assert!(!profile.explicit_exclusions.is_empty());
    for exclusion in &profile.explicit_exclusions {
        assert_nonempty("explicit_exclusions", exclusion);
    }
    assert!(
        profile
            .explicit_exclusions
            .iter()
            .any(|exclusion| exclusion.contains("settle_period")
                && exclusion.contains("settle_timeout")),
        "explicit_exclusions must declare the unsupported upstream query settle fields"
    );
}

fn assert_nonempty(field: &str, value: &str) {
    assert!(!value.is_empty(), "{field} must not be empty");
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
    validate_configured_parity_binaries();
    install_parity_trace_hook();
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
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

        if cfg!(target_os = "macos") {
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

fn parity_timeout_env(name: &str, default_secs: u64) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(default_secs))
}

fn parity_wait_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_WAIT_TIMEOUT_SECS", 5))
}

fn parity_socket_response_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_SOCKET_TIMEOUT_SECS", 15))
}

fn parity_shutdown_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_SHUTDOWN_TIMEOUT_SECS", 3))
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_smoke_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_smoke_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_smoke_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized smoke snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_info_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_info_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_info_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized info surface snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_get_config_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_get_config_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_get_config_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized get-config snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_clock_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_clock_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_clock_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized clock snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watch_project_root_files_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_watch_project_root_files_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watch_project_root_files_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watch-project root-files snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watch_identity_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_watch_identity_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watch_identity_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watch identity snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watch_canonicalization_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_watch_canonicalization_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watch_canonicalization_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watch canonicalization snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watch_admission_config_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_watch_admission_config_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watch_admission_config_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watch admission snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_absolute_root_contract_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_absolute_root_contract_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_absolute_root_contract_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized absolute-root snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_invalid_watchmanconfig_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_invalid_watchmanconfig_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_invalid_watchmanconfig_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized invalid-watchmanconfig snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watched_root_removal_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_watched_root_removal_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watched_root_removal_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watched-root-removal snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_ignore_behavior_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_ignore_behavior_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_ignore_behavior_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized ignore behavior snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_case_change_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("case change", cpp_bin, run_case_change_scenario).await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_idle_reap_reload_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_idle_reap_reload_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_idle_reap_reload_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized idle reap reload snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_idle_reap_blocker_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_idle_reap_blocker_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_idle_reap_blocker_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized idle reap blocker snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_log_validation_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_log_validation_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_log_validation_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized log validation snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_log_session_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_log_session_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_log_session_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized log session snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_gc_age_out_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("gc age-out", cpp_bin, run_gc_age_out_scenario).await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_execution_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_trigger_execution_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_execution_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_capability_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_capability_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_capability_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized capability snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watcher_runtime_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_watcher_runtime_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watcher_runtime_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watcher snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_admin_debug_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("admin/debug", cpp_bin, run_admin_debug_surface_scenario)
        .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_debug_subscription_poison_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_debug_subscription_poison_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_debug_subscription_poison_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized debug subscription/poison snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_delivery_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_delivery_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_delivery_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized subscription snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_state_sync_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_state_sync_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_state_sync_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized subscription state-sync snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_drop_state_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_drop_state_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_drop_state_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized subscription drop-state snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_defer_vcs_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_defer_vcs_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_defer_vcs_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized defer_vcs subscription snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_validation_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_validation_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_validation_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized subscription validation snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_semantics_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_query_semantics_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_semantics_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_content_sha1hex_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_content_sha1hex_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_content_sha1hex_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized content.sha1hex snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_glob_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_glob_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_glob_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query glob snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_path_generator_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_path_generator_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_path_generator_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query path-generator snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_dedup_results_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_dedup_results_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_dedup_results_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query dedup_results snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_suffix_generator_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_suffix_generator_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_suffix_generator_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query suffix-generator snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_find_command_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_find_command_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_find_command_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized find-command snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_find_pcre_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("find-pcre", cpp_bin, run_find_pcre_surface_scenario).await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_two_deep_find_metadata_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_two_deep_find_metadata_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_two_deep_find_metadata_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized two-deep find metadata snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_empty_expression_deletion_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches(
        "empty-expression deletion",
        cpp_bin,
        run_empty_expression_deletion_scenario,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_permission_denied_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_permission_denied_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_permission_denied_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized permission-denied snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_fields_contract_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("fields-contract", cpp_bin, run_fields_contract_scenario)
        .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_type_expression_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_type_expression_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_type_expression_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized type-expression snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_size_expression_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_size_expression_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_size_expression_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized size-expression snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_big_file_size_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("big-file-size", cpp_bin, run_big_file_size_scenario).await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_big_query_payload_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("big-query-payload", cpp_bin, run_big_query_payload_scenario)
        .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_dirname_depth_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_dirname_depth_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_dirname_depth_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized dirname-depth snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_remove_flow_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_remove_flow_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_remove_flow_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized remove-flow snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_glob_mutation_validation_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches(
        "glob-mutation-validation",
        cpp_bin,
        run_glob_mutation_validation_scenario,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_binaries_match_on_unknown_command_cli_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_unknown_command_cli_scenario(&rust_bin);
    let cpp_snapshot = run_unknown_command_cli_scenario(&PathBuf::from(cpp_bin));

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized unknown-command CLI snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_since_relative_root_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_since_relative_root_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_since_relative_root_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized since-relative-root snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_path_churn_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_path_churn_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_path_churn_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized path churn snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_name_expression_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_name_expression_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_name_expression_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query name-expression snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_match_expression_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_match_expression_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_match_expression_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query match-expression snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_option_validation_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_option_validation_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_option_validation_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query option validation snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_invalid_expression_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_invalid_expression_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_invalid_expression_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query invalid-expression snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_exists_and_multislash_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_exists_and_multislash_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_exists_and_multislash_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query exists/multislash snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_local_saved_state_config_validation_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_local_saved_state_config_validation_scenario(Implementation::Rust { bin: rust_bin })
            .await;
    let cpp_snapshot = run_local_saved_state_config_validation_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized local saved-state config validation snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watch_del_all_teardown_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_watch_del_all_teardown_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watch_del_all_teardown_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watch-del-all teardown snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_definition_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_trigger_definition_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_definition_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger definition surface snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_registration_validation_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_trigger_registration_validation_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_registration_validation_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger registration validation snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_auth_drop_privs_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_auth_drop_privs_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_auth_drop_privs_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized auth drop-privs snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_since_env_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_trigger_since_env_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_since_env_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger since-env snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_contract_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_trigger_contract_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_contract_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger contract snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_since_command_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_since_command_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_since_command_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized since-command snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_since_fresh_instance_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_since_fresh_instance_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_since_fresh_instance_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized since fresh-instance snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_named_cursor_contract_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_named_cursor_contract_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_named_cursor_contract_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized named-cursor snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_recrawl_warning_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_recrawl_warning_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_recrawl_warning_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query recrawl warning snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_force_recrawl_recovery_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches(
        "force-recrawl-recovery",
        cpp_bin,
        run_force_recrawl_recovery_scenario,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_request_id_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_request_id_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_request_id_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized request-id snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_debug_cookie_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_debug_cookie_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_debug_cookie_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query-debug snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_git_always_include_directories_scope_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_git_always_include_directories_scope_scenario(Implementation::Rust { bin: rust_bin })
            .await;
    let cpp_snapshot = run_git_always_include_directories_scope_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized SCM always_include_directories snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_cli_request_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_cli_request_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_cli_request_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized CLI snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_json_command_stdin_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_json_command_stdin_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_json_command_stdin_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized json-command stdin snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_cli_autospawn_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_cli_autospawn_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_cli_autospawn_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized CLI autospawn snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_short_alias_cli_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_short_alias_cli_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_short_alias_cli_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized short-alias CLI snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_binaries_match_on_version_flag_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_version_flag_scenario(&rust_bin);
    let cpp_snapshot = run_version_flag_scenario(&PathBuf::from(cpp_bin));

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized version-flag snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_daemon_lifecycle_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_daemon_lifecycle_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_daemon_lifecycle_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized lifecycle snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_inetd_lifecycle_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_inetd_lifecycle_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_inetd_lifecycle_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized inetd lifecycle snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_no_save_state_restart_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_no_save_state_restart_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_no_save_state_restart_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized no-save-state restart snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watch_del_no_save_state_persistence_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_watch_del_no_save_state_persistence_scenario(Implementation::Rust { bin: rust_bin })
            .await;
    let cpp_snapshot = run_watch_del_no_save_state_persistence_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watch-del no-save-state persistence snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watch_del_all_no_save_state_persistence_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_watch_del_all_no_save_state_persistence_scenario(Implementation::Rust {
            bin: rust_bin,
        })
        .await;
    let cpp_snapshot = run_watch_del_all_no_save_state_persistence_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watch-del-all no-save-state persistence snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_error_surface_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_error_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_error_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized error snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_scm_saved_state_scenario() {
    let _guard = cpp_parity_test_lock().await;
    assert!(
        tool_available("git"),
        "PARITY_SKIP: required SCM scenario needs git"
    );

    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_scm_saved_state_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_scm_saved_state_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized SCM/saved-state snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_hg_scm_query_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches("Mercurial SCM", cpp_bin, run_hg_scm_query_scenario).await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_hg_scm_subscription_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches(
        "Mercurial SCM subscription",
        cpp_bin,
        run_hg_scm_subscription_scenario,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_hg_scm_state_notification_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };
    assert_cpp_rust_scenario_matches(
        "Mercurial SCM state notification",
        cpp_bin,
        run_hg_scm_state_notification_scenario,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_disconnect_cleanup_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_disconnect_cleanup_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_disconnect_cleanup_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized disconnect-cleanup snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_recrawl_warning_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_recrawl_warning_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_recrawl_warning_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized subscription recrawl warning snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_restart_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_trigger_restart_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_restart_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger-restart snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_del_persistence_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_trigger_del_persistence_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_del_persistence_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger-del persistence snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_recrawl_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_trigger_recrawl_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_recrawl_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger-recrawl snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_overlap_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_trigger_overlap_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_overlap_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger-overlap snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires the pinned independent Python, Node, and Rust Watchman clients"]
async fn cpp_and_rust_daemons_accept_pinned_independent_consumers() {
    let _guard = cpp_parity_test_lock().await;
    let cpp_bin = std::env::var_os("WATCHMAN_CPP_BIN")
        .expect("compatibility profile gate requires WATCHMAN_CPP_BIN");
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    for implementation in [
        Implementation::Rust { bin: rust_bin },
        Implementation::Cpp {
            bin: PathBuf::from(cpp_bin.clone()),
        },
    ] {
        let paths = scenario_paths(&format!("independent-consumers-{}", implementation.name()));
        fs::create_dir_all(&paths.root).expect("consumer root should be creatable");
        fs::write(paths.root.join(".watchmanconfig"), b"{}\n")
            .expect("consumer root configuration should be writable");
        fs::write(paths.root.join("consumer.txt"), b"consumer evidence\n")
            .expect("consumer fixture should be writable");

        let mut daemon = spawn_daemon(&implementation, &paths);
        wait_for_socket(&mut daemon, &paths.sock);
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

        let shutdown = run_cli_json_request(
            implementation.bin(),
            &[
                "--sockname",
                paths.sock.to_str().unwrap(),
                "shutdown-server",
            ],
        );
        assert!(shutdown.get("shutdown-server").is_some());
        daemon.wait(Duration::from_secs(5));
    }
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
        match self {
            Self::Rust { .. } => vec![
                "--foreground".to_string(),
                format!("--unix-listener-path={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "--foreground".to_string(),
                format!("--sockname={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
    }

    fn inetd_daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        match self {
            Self::Rust { .. } => vec![
                "--foreground".to_string(),
                "--inetd".to_string(),
                format!("--unix-listener-path={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "--foreground".to_string(),
                "--inetd".to_string(),
                format!("--sockname={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
    }

    fn short_alias_daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        match self {
            Self::Rust { .. } => vec![
                "-f".to_string(),
                "-u".to_string(),
                paths.sock.display().to_string(),
                "-o".to_string(),
                paths.log.display().to_string(),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "-f".to_string(),
                "-U".to_string(),
                paths.sock.display().to_string(),
                "-o".to_string(),
                paths.log.display().to_string(),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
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
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }
    traces
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(key.clone())
        .or_default();
    *CURRENT_PARITY_TRACE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(key);
}

fn record_parity_trace(operation: &str, request: TraceValue, response: TraceValue) {
    // Keep trace calls explicit at each protocol seam so a failure identifies
    // the operation and preserves its particular raw request/response shape.
    let key = CURRENT_PARITY_TRACE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let Some(key) = key else {
        return;
    };
    let traces = PARITY_TRACES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut traces = traces.lock().unwrap_or_else(|error| error.into_inner());
    let entries = traces.entry(key).or_default();
    if entries.len() < 512 {
        entries.push(json!({
            "operation": operation,
            "request": request,
            "wire_response": response,
        }));
    }
}

fn parity_trace_report() -> String {
    let traces = PARITY_TRACES.get_or_init(|| Mutex::new(HashMap::new()));
    let traces = traces.lock().unwrap_or_else(|error| error.into_inner());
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

async fn assert_cpp_rust_scenario_matches<F, Fut>(label: &str, cpp_bin: std::ffi::OsString, run: F)
where
    F: Fn(Implementation) -> Fut + Copy,
    Fut: std::future::Future<Output = serde_json::Value>,
{
    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");
    let cpp_bin = PathBuf::from(cpp_bin);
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

struct ScenarioPaths {
    base: PathBuf,
    root: PathBuf,
    sock: PathBuf,
    log: PathBuf,
    state: PathBuf,
    pid: PathBuf,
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
        let timeout = timeout.min(parity_shutdown_timeout());
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.try_wait().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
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

async fn run_smoke_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(implementation.name());
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    )
    .unwrap();
    fs::write(paths.root.join("foo.c"), b"int main() {}\n").unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let version = request_json(&client, vec![json!("version")]).await;
    let sockname = request_json(&client, vec![json!("get-sockname")]).await;
    let pid = request_json(&client, vec![json!("get-pid")]).await;
    assert!(pid["pid"].as_i64().unwrap_or_default() > 0);

    let capabilities = request_json(&client, vec![json!("list-capabilities")]).await;
    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
    let watch_list = request_json(&client, vec![json!("watch-list")]).await;
    let get_config = request_json(&client, vec![json!("get-config"), json!(watch_root)]).await;
    let find_all = request_json(&client, vec![json!("find"), json!(watch_root)]).await;
    let find_pcre = request_json(
        &client,
        vec![
            json!("find"),
            json!(watch_root),
            json!("-p"),
            json!(".*\\.txt$"),
        ],
    )
    .await;

    let initial_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"]}),
        ],
    )
    .await;
    let clock = request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let since_clock = clock["clock"].clone();

    let trigger_create = request_json(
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
    .await;
    let trigger_list = request_json(&client, vec![json!("trigger-list"), json!(watch_root)]).await;

    fs::write(paths.root.join("nested/added.txt"), b"added\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "nested/added.txt").await;

    let since_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": since_clock,
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let trigger_delete = request_json(
        &client,
        vec![
            json!("trigger-del"),
            json!(watch_root),
            json!("smoke-trigger"),
        ],
    )
    .await;
    let watch_del = request_json(&client, vec![json!("watch-del"), json!(watch_root)]).await;
    let watch_list_after_del = request_json(&client, vec![json!("watch-list")]).await;
    let rewatch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_del_all = request_json(&client, vec![json!("watch-del-all")]).await;
    let watch_list_after_del_all = request_json(&client, vec![json!("watch-list")]).await;
    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "version": version,
            "get_sockname": sockname,
            "get_pid": pid,
            "list_capabilities": capabilities,
            "watch_project": watch_project,
            "watch_list": watch_list,
            "get_config": get_config,
            "find_all": find_all,
            "find_pcre": find_pcre,
            "initial_query": initial_query,
            "clock": clock,
            "trigger_create": trigger_create,
            "trigger_list": trigger_list,
            "since_query": since_query,
            "trigger_delete": trigger_delete,
            "watch_del": watch_del,
            "watch_list_after_del": watch_list_after_del,
            "rewatch_project": rewatch_project,
            "watch_del_all": watch_del_all,
            "watch_list_after_del_all": watch_list_after_del_all,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_info_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("info-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);
    wait_for_file(&paths.pid);

    let pidfile = fs::read_to_string(&paths.pid).expect("pidfile should be readable");
    let pidfile = pidfile
        .trim()
        .parse::<i64>()
        .expect("pidfile should contain an integer pid");

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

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

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "socket_get_sockname": {
                "sockname_matches": socket_get_sockname["sockname"] == json!(paths.sock),
                "unix_domain_matches": socket_get_sockname["unix_domain"] == json!(paths.sock),
                "legacy_matches_preferred": socket_get_sockname["sockname"] == socket_get_sockname["unix_domain"],
            },
            "socket_get_pid": {
                "pid_matches_pidfile": socket_get_pid["pid"] == json!(pidfile),
                "pid_positive": socket_get_pid["pid"].as_i64().unwrap_or_default() > 0,
            },
            "cli_get_sockname": {
                "sockname_matches": cli_get_sockname["sockname"] == json!(paths.sock),
                "unix_domain_matches": cli_get_sockname["unix_domain"] == json!(paths.sock),
                "legacy_matches_preferred": cli_get_sockname["sockname"] == cli_get_sockname["unix_domain"],
            },
            "cli_get_pid": {
                "pid_matches_pidfile": cli_get_pid["pid"] == json!(pidfile),
                "matches_socket_pid": cli_get_pid["pid"] == socket_get_pid["pid"],
            },
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_get_config_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("get-config-surface-{}", implementation.name()));
    let empty_root = paths.base.join("empty-root");
    let configured_root = paths.base.join("configured-root");
    fs::create_dir_all(&empty_root).unwrap();
    fs::create_dir_all(empty_root.join(".git")).unwrap();
    fs::create_dir_all(&configured_root).unwrap();
    fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    )
    .unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let empty_watch = request_json(&client, vec![json!("watch-project"), json!(empty_root)]).await;
    let configured_watch = request_json(
        &client,
        vec![json!("watch-project"), json!(configured_root.clone())],
    )
    .await;

    let empty_config = request_json(&client, vec![json!("get-config"), json!(empty_root)]).await;
    let initial_config = request_json(
        &client,
        vec![json!("get-config"), json!(configured_root.clone())],
    )
    .await;

    fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"updated","ignore_dirs":["gen"]}"#,
    )
    .unwrap();

    let stale_config = request_json(
        &client,
        vec![json!("get-config"), json!(configured_root.clone())],
    )
    .await;
    let watch_del = request_json(
        &client,
        vec![json!("watch-del"), json!(configured_root.clone())],
    )
    .await;
    let rewatch = request_json(
        &client,
        vec![json!("watch-project"), json!(configured_root.clone())],
    )
    .await;
    let rewatched_config =
        request_json(&client, vec![json!("get-config"), json!(configured_root)]).await;

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "empty_watch": empty_watch,
            "configured_watch": configured_watch,
            "empty_config": empty_config,
            "initial_config": initial_config,
            "stale_config": stale_config,
            "watch_del": watch_del,
            "rewatch": rewatch,
            "rewatched_config": rewatched_config,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_clock_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("clock-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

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

    let bad_third_arg = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(r#"["clock", "{}", 1]"#, watch_root.display()).as_bytes(),
    ));
    let bad_sync_timeout = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["clock", "{}", {{"sync_timeout": "bad"}}]"#,
            watch_root.display()
        )
        .as_bytes(),
    ));

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "default_same": default_clock_first["clock"] == default_clock_second["clock"],
            "sync_disabled_matches_default": default_clock_second["clock"] == sync_disabled["clock"],
            "sync_enabled_differs": sync_enabled["clock"] != sync_disabled["clock"],
            "bad_third_arg": bad_third_arg,
            "bad_sync_timeout": bad_sync_timeout,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_watch_project_root_files_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "watch-project-root-files-{}",
        implementation.name()
    ));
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
    fs::write(local_config_root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::create_dir_all(&blocked_child).unwrap();

    let root_files_config = paths.base.join("root-files.json");
    fs::write(&root_files_config, "{\n  \"root_files\": [\".git\"]\n}\n").unwrap();
    let enforced_root_files_config = paths.base.join("root-files-enforced.json");
    fs::write(
        &enforced_root_files_config,
        "{\n  \"enforce_root_files\": true,\n  \"root_files\": [\".git\"]\n}\n",
    )
    .unwrap();

    let mut root_files_daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", root_files_config.as_path())],
    );
    wait_for_socket(&mut root_files_daemon, &paths.sock);

    let root_files_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let git_discovery = request_json(
        &root_files_client,
        vec![json!("watch-project"), json!(git_child.clone())],
    )
    .await;
    let fallback_watch = request_json(
        &root_files_client,
        vec![json!("watch-project"), json!(fallback_child.clone())],
    )
    .await;
    let local_config_watch = request_json(
        &root_files_client,
        vec![json!("watch-project"), json!(local_config_child.clone())],
    )
    .await;
    let root_files_shutdown =
        request_json(&root_files_client, vec![json!("shutdown-server")]).await;
    drop(root_files_client);
    root_files_daemon.wait(Duration::from_secs(5));

    let mut enforced_daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", enforced_root_files_config.as_path())],
    );
    wait_for_socket(&mut enforced_daemon, &paths.sock);

    let enforced_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));
    let enforced_failure = request_json(
        &enforced_client,
        vec![json!("watch-project"), json!(blocked_child.clone())],
    )
    .await;
    let enforced_shutdown = request_json(&enforced_client, vec![json!("shutdown-server")]).await;
    drop(enforced_client);
    enforced_daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "git_discovery": git_discovery,
            "fallback_watch": fallback_watch,
            "local_config_watch": local_config_watch,
            "enforced_failure": enforced_failure,
            "root_files_shutdown": root_files_shutdown,
            "enforced_shutdown": enforced_shutdown,
        }),
        &paths,
    )
}

async fn run_watch_identity_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-identity-{}", implementation.name()));
    let child = paths.root.join("nested/dir");
    fs::create_dir_all(&child).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_project =
        request_json(&client, vec![json!("watch-project"), json!(child.clone())]).await;
    let watch_project_root = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_list = request_json(&client, vec![json!("watch-list")]).await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "watch_project": watch_project,
            "watch_project_root": watch_project_root,
            "watch_list": watch_list,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_watch_canonicalization_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-canonicalization-{}", implementation.name()));
    let link_path = paths.base.join("watch-link");
    let missing_path = paths.base.join("missing-root");
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    symlink(&paths.root, &link_path).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_via_symlink =
        request_json(&client, vec![json!("watch"), json!(link_path.clone())]).await;
    let watch_list = request_json(&client, vec![json!("watch-list")]).await;
    let watch_del_via_symlink =
        request_json(&client, vec![json!("watch-del"), json!(link_path.clone())]).await;
    let missing_watch = request_json(&client, vec![json!("watch"), json!(missing_path)]).await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_via_symlink": watch_via_symlink,
            "watch_list": watch_list,
            "watch_del_via_symlink": watch_del_via_symlink,
            "missing_watch": missing_watch,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_watch_admission_config_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-admission-{}", implementation.name()));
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
            "{{\n  \"illegal_fstypes\": [\"{}\"],\n  \"illegal_fstypes_advice\": \"use a local directory\"\n}}\n",
            fs_type
        ),
    )
    .unwrap();
    let legacy_restrict_config = paths.base.join("legacy-root-restrict.json");
    fs::write(
        &legacy_restrict_config,
        "{\n  \"enforce_root_files\": true,\n  \"root_restrict_files\": [\".watchmanconfig\", \".git\"]\n}\n",
    )
    .unwrap();

    let mut illegal_daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", illegal_config.as_path())],
    );
    wait_for_socket(&mut illegal_daemon, &paths.sock);
    let illegal_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));
    let illegal_watch =
        request_json(&illegal_client, vec![json!("watch"), json!(illegal_root)]).await;
    let illegal_shutdown = request_json(&illegal_client, vec![json!("shutdown-server")]).await;
    drop(illegal_client);
    illegal_daemon.wait(Duration::from_secs(5));

    let mut restricted_daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", legacy_restrict_config.as_path())],
    );
    wait_for_socket(&mut restricted_daemon, &paths.sock);
    let restricted_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));
    let restricted_watch = request_json(
        &restricted_client,
        vec![json!("watch"), json!(restricted_root)],
    )
    .await;
    let restricted_shutdown =
        request_json(&restricted_client, vec![json!("shutdown-server")]).await;
    drop(restricted_client);
    restricted_daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "illegal_watch": illegal_watch,
            "illegal_shutdown": illegal_shutdown,
            "restricted_watch": restricted_watch,
            "restricted_shutdown": restricted_shutdown,
        }),
        &paths,
    )
}

async fn run_absolute_root_contract_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("absolute-root-contract-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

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
    let shutdown = run_cli_json_request(
        implementation.bin(),
        &["--sockname", sockname, "shutdown-server"],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "cli_watch_dot": summarize_absolute_root_watch_response(cli_watch_dot, Some(&paths.root)),
            "socket_watch_dot": summarize_absolute_root_watch_response(socket_watch_dot, None),
            "socket_watch_root": summarize_absolute_root_watch_response(socket_watch_root, None),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_invalid_watchmanconfig_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("invalid-watchmanconfig-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        b"{\"ignore_dirs\":[\"foo\",],}\n",
    )
    .unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let invalid_watch = normalize_error_contains(
        request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await,
        "failed to parse json",
    );
    let invalid_watch_project = normalize_error_contains(
        request_json(
            &client,
            vec![json!("watch-project"), json!(paths.root.clone())],
        )
        .await,
        "failed to parse json",
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "invalid_watch": invalid_watch,
            "invalid_watch_project": invalid_watch_project,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_watched_root_removal_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watched-root-removal-{}", implementation.name()));
    fs::create_dir_all(paths.root.join(".hg")).unwrap();
    fs::write(paths.root.join("foo"), b"foo\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(watch_project["watch"].as_str().unwrap());

    let initial_files = normalize_named_file_listing(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await,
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
    let after_cookie_dir_removal = normalize_named_file_listing(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await,
    );

    fs::remove_file(paths.root.join("foo")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            response["files"]
                .as_array()
                .is_some_and(|files| files.is_empty())
        },
    )
    .await;
    let after_file_removal = normalize_named_file_listing(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await,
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
    let after_root_removal = normalize_root_removed_error(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "initial_files": initial_files,
            "after_cookie_dir_removal": after_cookie_dir_removal,
            "after_file_removal": after_file_removal,
            "after_root_removal": after_root_removal,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_ignore_behavior_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("ignore-behavior-{}", implementation.name()));

    fs::create_dir_all(paths.root.join("build/lower")).unwrap();
    fs::create_dir_all(paths.root.join("builda")).unwrap();
    fs::create_dir_all(paths.root.join(".git/objects/pack")).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        br#"{"ignore_dirs":["build"]}"#,
    )
    .unwrap();
    fs::write(paths.root.join("foo"), b"foo\n").unwrap();
    fs::write(paths.root.join("build/bar"), b"bar\n").unwrap();
    fs::write(paths.root.join("build/lower/baz"), b"baz\n").unwrap();
    fs::write(paths.root.join("buildfile"), b"buildfile\n").unwrap();
    fs::write(paths.root.join("builda/hello"), b"hello\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watchman::protocol_value::as_text(&watch_project["watch"])
            .expect("watch-project response should contain a UTF-8 watch path"),
    );

    let initial = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::write(paths.root.join(".git/objects/dontlookatme"), b"ignored\n").unwrap();
    fs::write(paths.root.join("build/orme"), b"ignored\n").unwrap();
    fs::write(paths.root.join("buil"), b"seen\n").unwrap();

    let updated = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    let overlap_root = paths.base.join("overlap-root");
    fs::create_dir_all(overlap_root.join(".hg")).unwrap();
    fs::write(
        overlap_root.join(".watchmanconfig"),
        br#"{"ignore_dirs":[".hg"]}"#,
    )
    .unwrap();
    let overlap_watch = request_json(
        &client,
        vec![json!("watch-project"), json!(overlap_root.clone())],
    )
    .await;
    let overlap_watch_root = PathBuf::from(
        watchman::protocol_value::as_text(&overlap_watch["watch"])
            .expect("overlap watch-project response should contain a UTF-8 watch path"),
    );
    let overlap_initial = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(overlap_watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );
    fs::write(overlap_root.join("foo"), b"foo\n").unwrap();
    let overlap_updated = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(overlap_watch_root),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    let invalid_root = paths.base.join("invalid-ignore-root");
    fs::create_dir_all(&invalid_root).unwrap();
    fs::write(
        invalid_root.join(".watchmanconfig"),
        br#"{"ignore_vcs":["foo",123]}"#,
    )
    .unwrap();
    let invalid_watch = normalize_error_message(
        request_json(&client, vec![json!("watch"), json!(invalid_root)]).await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "initial": initial,
            "updated": updated,
            "overlap_watch": overlap_watch,
            "overlap_initial": overlap_initial,
            "overlap_updated": overlap_updated,
            "invalid_watch": invalid_watch,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_case_change_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("case-change-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("foo")).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let initial = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::rename(paths.root.join("foo"), paths.root.join("FOO")).unwrap();
    fs::write(paths.root.join("FOO/bar"), b"bar\n").unwrap();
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
            names.contains(&"FOO".to_string()) && names.contains(&"FOO/bar".to_string())
        },
    )
    .await;
    let after_upper_dir = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::rename(paths.root.join("FOO/bar"), paths.root.join("FOO/BAR")).unwrap();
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
            names.contains(&"FOO/BAR".to_string()) && !names.contains(&"FOO/bar".to_string())
        },
    )
    .await;
    let after_upper_file = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::rename(paths.root.join("FOO"), paths.root.join("foo")).unwrap();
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
            names.contains(&"foo".to_string())
                && names.contains(&"foo/BAR".to_string())
                && !names.contains(&"FOO".to_string())
        },
    )
    .await;
    let after_lower_dir = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::create_dir_all(paths.root.join("foo/baz")).unwrap();
    fs::write(paths.root.join("foo/baz/file"), b"file\n").unwrap();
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
            names.contains(&"foo/baz".to_string()) && names.contains(&"foo/baz/file".to_string())
        },
    )
    .await;
    let after_baz = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::rename(paths.root.join("foo"), paths.root.join("Foo")).unwrap();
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
            names.contains(&"Foo".to_string())
                && names.contains(&"Foo/BAR".to_string())
                && names.contains(&"Foo/baz".to_string())
                && names.contains(&"Foo/baz/file".to_string())
                && !names.contains(&"foo".to_string())
        },
    )
    .await;
    let final_listing = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "initial": initial,
            "after_upper_dir": after_upper_dir,
            "after_upper_file": after_upper_file,
            "after_lower_dir": after_lower_dir,
            "after_baz": after_baz,
            "final_listing": final_listing,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_idle_reap_reload_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("idle-reap-reload-{}", implementation.name()));
    let global_root = paths.base.join("global-root");
    let local_override_root = paths.base.join("local-override-root");
    fs::create_dir_all(&global_root).unwrap();
    fs::create_dir_all(&local_override_root).unwrap();
    fs::write(global_root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(
        local_override_root.join(".watchmanconfig"),
        b"{\"idle_reap_age_seconds\":60}\n",
    )
    .unwrap();

    let global_config = paths.base.join("idle-reap-config.json");
    fs::write(&global_config, b"{\"idle_reap_age_seconds\":60}\n").unwrap();

    let mut daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &[("WATCHMAN_CONFIG_FILE", global_config.as_path())],
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let global_watch = request_json(
        &client,
        vec![json!("watch-project"), json!(global_root.clone())],
    )
    .await;
    let local_override_watch = request_json(
        &client,
        vec![json!("watch-project"), json!(local_override_root.clone())],
    )
    .await;

    let before_reload = summarize_watch_list_membership(
        request_json(&client, vec![json!("watch-list")]).await,
        &[&global_root, &local_override_root],
    );

    fs::write(&global_config, b"{\"idle_reap_age_seconds\":1}\n").unwrap();
    unsafe {
        libc::kill(daemon.child.id() as i32, libc::SIGHUP);
    }

    std::thread::sleep(Duration::from_secs(3));
    let after_reload = summarize_watch_list_membership(
        run_cli_json_request(
            implementation.bin(),
            &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
        ),
        &[&global_root, &local_override_root],
    );

    let _shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "global_watch": global_watch,
            "local_override_watch": local_override_watch,
            "before_reload": before_reload,
            "after_reload": json!({
                "contains_global_root": after_reload["contains_expected_roots"][0].clone(),
                "root_count": after_reload["root_count"].clone(),
                "version": after_reload["version"].clone(),
            }),
        }),
        &paths,
    )
}

async fn run_idle_reap_blocker_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("idle-reap-blocker-{}", implementation.name()));
    let second_root = paths.base.join("second-root");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&second_root).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":2}"#,
    )
    .unwrap();
    fs::write(
        second_root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":2}"#,
    )
    .unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watched_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watched_root["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = normalize_trigger_response(socket_json_request(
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
    ));

    std::thread::sleep(Duration::from_secs(3));
    let watch_list_while_triggered = normalize_watch_list_response(run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
    ));

    let trigger_delete = normalize_trigger_delete_response(socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["trigger-del", watch_root.clone(), "idle-trigger"])).unwrap(),
    ));

    let subscribe = normalize_subscription_name(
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
    );

    std::thread::sleep(Duration::from_secs(3));
    let watch_list_while_subscribed = normalize_watch_list_response(run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
    ));

    let second_watch = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", second_root.clone()])).unwrap(),
    );

    let watch_list_with_two_roots = normalize_watch_list_response(run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
    ));

    let unsubscribe = normalize_unsubscribe_response(socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["unsubscribe", watch_root.clone(), "idle_sub"])).unwrap(),
    ));

    let watch_list_after_unsubscribe = wait_for_watch_list(
        implementation.bin(),
        &paths.sock,
        |roots| roots.is_empty(),
        "all watched roots to reap after unsubscribe",
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watched_root,
            "trigger_create": trigger_create,
            "watch_list_while_triggered": watch_list_while_triggered,
            "trigger_delete": trigger_delete,
            "subscribe": subscribe,
            "watch_list_while_subscribed": watch_list_while_subscribed,
            "second_watch_project": second_watch,
            "watch_list_with_two_roots": watch_list_with_two_roots,
            "unsubscribe": unsubscribe,
            "watch_list_after_unsubscribe": watch_list_after_unsubscribe,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_log_session_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("log-session-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut debug_stream = connect_json_socket(&paths.sock);
    let mut debug_buffer = Vec::new();
    let mut off_stream = connect_json_socket(&paths.sock);
    let mut off_buffer = Vec::new();

    let debug_level = socket_json_request(
        &mut debug_stream,
        &mut debug_buffer,
        br#"["log-level","debug"]"#,
    );
    let off_level =
        socket_json_request(&mut off_stream, &mut off_buffer, br#"["log-level","off"]"#);
    let log_response = socket_json_request(
        &mut debug_stream,
        &mut debug_buffer,
        br#"["log","debug","session scoped log"]"#,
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

    let shutdown = socket_json_request(
        &mut debug_stream,
        &mut debug_buffer,
        br#"["shutdown-server"]"#,
    );
    drop(debug_stream);
    drop(off_stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "debug_level": debug_level,
            "off_level": off_level,
            "log_response": log_response,
            "debug_packet": debug_packet.unwrap_or(serde_json::Value::Null),
            "off_packet_present": off_packet.is_some(),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_log_validation_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("log-validation-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let log_level_wrong_arity = normalize_error_contains(
        socket_json_request(&mut stream, &mut read_buffer, br#"["log-level"]"#),
        "wrong number of arguments",
    );
    let log_level_invalid = normalize_error_contains(
        socket_json_request(&mut stream, &mut read_buffer, br#"["log-level","invalid"]"#),
        "invalid log level",
    );
    let log_wrong_arity = normalize_error_contains(
        socket_json_request(&mut stream, &mut read_buffer, br#"["log"]"#),
        "wrong number of arguments",
    );
    let log_missing_message = normalize_error_contains(
        socket_json_request(&mut stream, &mut read_buffer, br#"["log","debug"]"#),
        "wrong number of arguments",
    );
    let log_invalid_level = normalize_error_contains(
        socket_json_request(
            &mut stream,
            &mut read_buffer,
            br#"["log","invalid","test"]"#,
        ),
        "invalid log level",
    );

    let shutdown = socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#);
    drop(stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "log_level_wrong_arity": log_level_wrong_arity,
            "log_level_invalid": log_level_invalid,
            "log_wrong_arity": log_wrong_arity,
            "log_missing_message": log_missing_message,
            "log_invalid_level": log_invalid_level,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_gc_age_out_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("gc-age-out-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        br#"{"gc_age_seconds":0,"gc_interval_seconds":1}"#,
    )
    .unwrap();
    fs::write(paths.root.join("deleted.txt"), b"gone soon\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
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

    let deleted_visible = normalize_name_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["name", "deleted.txt"],
                    "fields": ["name", "exists"],
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
    );

    std::thread::sleep(Duration::from_secs(2));

    let after_prune = normalize_name_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["name", "deleted.txt"],
                    "fields": ["name", "exists"],
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
    );

    let since_pre_prune = normalize_name_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "fields": ["name", "exists"],
                    "since": initial_clock,
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
    );

    let shutdown = wait_for_socket_json_response(&paths.sock, br#"["shutdown-server"]"#);
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "deleted_visible": deleted_visible,
            "after_prune": after_prune,
            "since_pre_prune": since_pre_prune,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_execution_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-exec-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("nested/existing.rs"), b"fn main() {}\n").unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = request_json(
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
    .await;
    wait_for_file_contains(&paths.base.join("trigger-output.txt"), "nested/existing.rs");
    let create_output = fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap();

    fs::remove_file(paths.base.join("trigger-output.txt")).unwrap();

    let trigger_replace = request_json(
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
    .await;
    wait_for_file_contains(
        &paths.base.join("trigger-output.txt"),
        "nested/existing.txt",
    );
    let replace_output = fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap();

    let trigger_delete = request_json(
        &client,
        vec![
            json!("trigger-del"),
            json!(watch_root),
            json!("smoke-trigger"),
        ],
    )
    .await;
    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "create_output": create_output,
            "trigger_replace": trigger_replace,
            "replace_output": replace_output,
            "trigger_delete": trigger_delete,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_capability_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("capability-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let version_plain = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["version"]"#,
    );
    let version_negotiated = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );
    let list_capabilities = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["list-capabilities"]"#,
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    let mut all_capabilities = list_capabilities["capabilities"].clone();
    normalize_capabilities(&mut all_capabilities);

    normalize_snapshot(
        json!({
            "version_plain": {
                "version": version_plain["version"].clone(),
                "has_buildinfo": version_plain.get("buildinfo").is_some(),
                "has_capabilities": version_plain.get("capabilities").is_some(),
            },
            "version_negotiated": {
                "version": version_negotiated["version"].clone(),
                "has_buildinfo": version_negotiated.get("buildinfo").is_some(),
                "requested": version_negotiated["capabilities"].clone(),
                "error": version_negotiated["error"].clone(),
            },
            "all_capabilities": all_capabilities,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_watcher_runtime_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watcher-runtime-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("nested/file.txt"), b"hello\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let root_status =
        request_json(&client, vec![json!("debug-root-status"), json!(watch_root)]).await;
    let watcher_info = request_json(
        &client,
        vec![json!("debug-watcher-info"), json!(watch_root)],
    )
    .await;
    let watcher_clear = request_json(
        &client,
        vec![json!("debug-watcher-info-clear"), json!(watch_root)],
    )
    .await;

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": {
                "watch": watch_project["watch"].clone(),
                "relative_path": watch_project["relative_path"].clone(),
                "watcher": watch_project["watcher"].clone(),
            },
            "root_status": {
                "watcher": root_status["root_status"]["watcher"].clone(),
                "path": root_status["root_status"]["path"].clone(),
                "fstype": root_status["root_status"]["fstype"].clone(),
            },
            "watcher_info": {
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
            },
            "watcher_clear": watcher_clear,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_admin_debug_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("admin-debug-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("file.txt"), b"hello\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);
    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let _named_cursor = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["since", watch_root.clone(), "n:debug-cursor"])).unwrap(),
    );
    let status = socket_json_request(&mut stream, &mut read_buffer, br#"["debug-status"]"#);
    let recrawl = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-recrawl", watch_root.clone()])).unwrap(),
    );
    let ageout = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-ageout", watch_root.clone(), 0])).unwrap(),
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
    let parallel = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "debug-set-parallel-crawl",
            watch_root.clone(),
            false
        ]))
        .unwrap(),
    );
    let get_log = socket_json_request(&mut stream, &mut read_buffer, br#"["get-log"]"#);
    let global_log_level = socket_json_request(
        &mut stream,
        &mut read_buffer,
        br#"["global-log-level","off"]"#,
    );
    let log_level = socket_json_request(&mut stream, &mut read_buffer, br#"["log-level","debug"]"#);
    let log = socket_json_request(
        &mut stream,
        &mut read_buffer,
        br#"["log","debug","admin-debug-scenario"]"#,
    );

    let drop_privs = socket_json_request(&mut stream, &mut read_buffer, br#"["debug-drop-privs"]"#);
    let drop_privs_again =
        socket_json_request(&mut stream, &mut read_buffer, br#"["debug-drop-privs"]"#);
    let shutdown = socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#);
    drop(stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "status_counts": normalize_debug_status_counts(status),
            "debug_recrawl": recrawl,
            "debug_ageout": ageout,
            "debug_show_cursors": normalize_debug_show_cursors(cursors),
            "debug_root_status": {
                "watcher": root_status["root_status"]["watcher"].clone(),
            },
            "debug_contenthash": normalize_cache_stats(contenthash),
            "debug_symlink_target_cache": normalize_cache_stats(symlink_target_cache),
            "debug_parallel_crawl": parallel,
            "get_log": get_log,
            "global_log_level": global_log_level,
            "log_level": log_level,
            "log": log,
            "drop_privs": normalize_drop_privs(drop_privs),
            "drop_privs_again": normalize_drop_privs(drop_privs_again),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_debug_subscription_poison_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "debug-subscription-poison-{}",
        implementation.name()
    ));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("file.txt"), b"hello\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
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
    let shutdown = socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#);
    drop(stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": {
                "watch": watch_project["watch"].clone(),
                "watcher": watch_project["watcher"].clone(),
            },
            "subscribe": normalize_subscription_name(subscribe, "sub"),
            "initial_unilateral": normalize_subscription_name(initial_unilateral, "sub"),
            "subscriptions_before": normalize_debug_get_subscriptions_subset(subscriptions_before),
            "pause": normalize_subscription_name(pause, "sub"),
            "subscriptions_after": normalize_debug_get_subscriptions_subset(subscriptions_after),
            "poison": normalize_debug_poison_response(poison),
            "version_after_poison": version_after_poison,
            "watch_list_after_poison": normalize_error_presence(watch_list_after_poison),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_delivery_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("subscription-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("a")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("a/lemon.txt"), b"lemon\n").unwrap();
    fs::write(paths.root.join("b.txt"), b"b\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();

    let initial = match wait_for_subscription_event(&mut sub).await {
        SubscriptionData::FilesChanged(result) => render_subscription_result(result),
        other => panic!("expected initial FilesChanged event, got {other:?}"),
    };

    fs::write(paths.root.join("a/new.txt"), b"new\n").unwrap();
    let live_update = wait_for_subscription_file(&mut sub, "a/new.txt").await;

    let watch_del = request_json(
        &client,
        vec![
            json!("watch-del"),
            json!(paths.root.canonicalize().unwrap()),
        ],
    )
    .await;

    let canceled = match wait_for_subscription_event(&mut sub).await {
        SubscriptionData::Canceled => json!({"kind": "canceled"}),
        other => panic!("expected canceled event, got {other:?}"),
    };

    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "subscribe_setup": {
                "subscribe": "<subname>",
                "clock": setup.clock,
                "asserted-states": setup.asserted_states,
                "saved-state-info": setup.saved_state_info,
                "version": setup.version,
            },
            "initial_event": initial,
            "live_update": live_update,
            "watch_del": watch_del,
            "canceled": canceled,
        }),
        &paths,
    )
}

async fn run_subscription_state_sync_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-state-sync-{}",
        implementation.name()
    ));
    fs::create_dir_all(paths.root.join("a")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("a/existing.txt"), b"existing\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let subscriber = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let resolved = subscriber
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();
    let resolved_root = resolved.project_root().to_path_buf();

    let owner = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} owner connect failed: {err}", implementation.name()));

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

    let initial = render_subscription_event(wait_for_subscription_event(&mut sub).await);

    let invalid_enter_sync_timeout = normalize_error_message(
        request_json(
            &owner,
            vec![
                json!("state-enter"),
                json!(resolved_root.clone()),
                json!({"name":"busy","sync_timeout":"bad"}),
            ],
        )
        .await,
    );
    let negative_enter_sync_timeout = normalize_error_message(
        request_json(
            &owner,
            vec![
                json!("state-enter"),
                json!(resolved_root.clone()),
                json!({"name":"busy","sync_timeout":-1}),
            ],
        )
        .await,
    );
    let too_large_enter_sync_timeout = normalize_error_message(
        request_json(
            &owner,
            vec![
                json!("state-enter"),
                json!(resolved_root.clone()),
                json!({"name":"busy","sync_timeout":86_400_001u64}),
            ],
        )
        .await,
    );
    let invalid_leave_sync_timeout = normalize_error_message(
        request_json(
            &owner,
            vec![
                json!("state-leave"),
                json!(resolved_root.clone()),
                json!({"name":"busy","sync_timeout":"bad"}),
            ],
        )
        .await,
    );
    let negative_leave_sync_timeout = normalize_error_message(
        request_json(
            &owner,
            vec![
                json!("state-leave"),
                json!(resolved_root.clone()),
                json!({"name":"busy","sync_timeout":-1}),
            ],
        )
        .await,
    );
    let too_large_leave_sync_timeout = normalize_error_message(
        request_json(
            &owner,
            vec![
                json!("state-leave"),
                json!(resolved_root.clone()),
                json!({"name":"busy","sync_timeout":86_400_001u64}),
            ],
        )
        .await,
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
    let asserted_during = normalize_asserted_states_response(
        request_json(
            &owner,
            vec![
                json!("debug-get-asserted-states"),
                json!(resolved_root.clone()),
            ],
        )
        .await,
    );
    let entered = render_subscription_event(wait_for_subscription_event(&mut sub).await);

    fs::write(paths.root.join("a/deferred.txt"), b"deferred\n").unwrap();

    let flush = normalize_subscription_name(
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
    );
    let flushed = wait_for_subscription_file(&mut sub, "a/deferred.txt").await;

    let state_leave = request_json(
        &owner,
        vec![
            json!("state-leave"),
            json!(resolved_root.clone()),
            json!({"name":"busy","metadata":"leave-meta"}),
        ],
    )
    .await;
    let left = render_subscription_event(wait_for_subscription_event(&mut sub).await);
    let asserted_after = normalize_asserted_states_response(
        request_json(
            &owner,
            vec![
                json!("debug-get-asserted-states"),
                json!(resolved_root.clone()),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("a/resumed.txt"), b"resumed\n").unwrap();
    let resumed = wait_for_subscription_file(&mut sub, "a/resumed.txt").await;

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

    let shutdown = request_json(&subscriber, vec![json!("shutdown-server")]).await;
    drop(subscriber);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "subscribe_setup": {
                "subscribe": "<subname>",
                "clock": setup.clock,
                "asserted-states": setup.asserted_states,
                "saved-state-info": setup.saved_state_info,
                "version": setup.version,
            },
            "initial_event": initial,
            "invalid_enter_sync_timeout": invalid_enter_sync_timeout,
            "negative_enter_sync_timeout": negative_enter_sync_timeout,
            "too_large_enter_sync_timeout": too_large_enter_sync_timeout,
            "invalid_leave_sync_timeout": invalid_leave_sync_timeout,
            "negative_leave_sync_timeout": negative_leave_sync_timeout,
            "too_large_leave_sync_timeout": too_large_leave_sync_timeout,
            "state_enter": normalize_state_transition_response(state_enter, "state-enter"),
            "asserted_during": asserted_during,
            "state_enter_event": entered,
            "flush_subscriptions": flush,
            "flushed_event": flushed,
            "state_leave": normalize_state_transition_response(state_leave, "state-leave"),
            "state_leave_event": left,
            "asserted_after": asserted_after,
            "resumed_event": resumed,
            "abandoned_state_enter": normalize_state_transition_response(abandoned_enter, "state-enter"),
            "abandoned_state_enter_event": abandoned_enter_event,
            "abandoned_state_leave_event": abandoned_leave_event,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_drop_state_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-drop-state-{}",
        implementation.name()
    ));
    fs::create_dir_all(paths.root.join("a")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("a/existing.txt"), b"existing\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let subscriber = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} subscriber connect failed: {err}", implementation.name()));

    let resolved = subscriber
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();
    let resolved_root = resolved.project_root().to_path_buf();

    let owner = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} owner connect failed: {err}", implementation.name()));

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

    let initial = render_subscription_event(wait_for_subscription_event(&mut sub).await);

    let state_enter = request_json(
        &owner,
        vec![
            json!("state-enter"),
            json!(resolved_root.clone()),
            json!({"name":"busy","metadata":"enter-meta"}),
        ],
    )
    .await;
    let entered = render_subscription_event(wait_for_subscription_event(&mut sub).await);

    fs::write(paths.root.join("a/dropped.txt"), b"dropped\n").unwrap();
    wait_for_name_in_query(&subscriber, &resolved_root, "a/dropped.txt").await;

    let pre_flush_event = try_wait_for_subscription_event(&mut sub, Duration::from_millis(750))
        .await
        .map(render_subscription_event)
        .unwrap_or(serde_json::Value::Null);

    let flush = normalize_subscription_name(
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
    let left = render_subscription_event(wait_for_subscription_event(&mut sub).await);

    fs::write(paths.root.join("a/resumed.txt"), b"resumed\n").unwrap();
    wait_for_name_in_query(&subscriber, &resolved_root, "a/resumed.txt").await;
    let resumed = wait_for_subscription_file(&mut sub, "a/resumed.txt").await;

    let shutdown = request_json(&subscriber, vec![json!("shutdown-server")]).await;
    drop(owner);
    drop(subscriber);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "subscribe_setup": {
                "subscribe": "<subname>",
                "clock": setup.clock,
                "asserted-states": setup.asserted_states,
                "saved-state-info": setup.saved_state_info,
                "version": setup.version,
            },
            "initial_event": initial,
            "state_enter": normalize_state_transition_response(state_enter, "state-enter"),
            "state_enter_event": entered,
            "pre_flush_event": pre_flush_event,
            "flush_subscriptions": flush,
            "state_leave": normalize_state_transition_response(state_leave, "state-leave"),
            "state_leave_event": left,
            "resumed_event": resumed,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_defer_vcs_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("subscription-defer-vcs-{}", implementation.name()));
    fs::create_dir_all(paths.root.join(".hg")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("foo"), b"foo\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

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

    let initial = render_subscription_event(wait_for_subscription_event(&mut sub).await);

    fs::write(paths.root.join(".hg/wlock"), b"locked\n").unwrap();
    wait_for_name_in_query(&client, &resolved_root, ".hg/wlock").await;

    let pre_flush_event = try_wait_for_subscription_event(&mut sub, Duration::from_millis(750))
        .await
        .map(render_subscription_event)
        .unwrap_or(serde_json::Value::Null);

    let flush = normalize_subscription_name(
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
    );

    let post_flush_event = if pre_flush_event.is_null() {
        wait_for_subscription_file(&mut sub, ".hg/wlock").await
    } else {
        serde_json::Value::Null
    };

    fs::remove_file(paths.root.join(".hg/wlock")).unwrap();
    fs::write(paths.root.join("resumed.txt"), b"resumed\n").unwrap();
    wait_for_name_in_query(&client, &resolved_root, "resumed.txt").await;
    let resumed_event = wait_for_subscription_file(&mut sub, "resumed.txt").await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "subscribe_setup": {
                "subscribe": "<subname>",
                "clock": setup.clock,
                "asserted-states": setup.asserted_states,
                "saved-state-info": setup.saved_state_info,
                "version": setup.version,
            },
            "initial_event": initial,
            "pre_flush_event": pre_flush_event,
            "flush_subscriptions": flush,
            "post_flush_event": post_flush_event,
            "resumed_event": resumed_event,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_validation_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-validation-{}",
        implementation.name()
    ));
    let other_root = paths.base.join("other-root");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&other_root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(other_root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch_root["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
    let other_watch_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", other_root])).unwrap(),
    );
    let other_watch_root = PathBuf::from(
        other_watch_root["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let first_subscribe = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["subscribe", watch_root.clone(), "sub_dup", {"fields": ["name"]}]),
        )
        .unwrap(),
    );
    let first_initial = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });

    let invalid_expression = normalize_error_presence(socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "subscribe",
            watch_root.clone(),
            "retry",
            {"fields": ["name"], "expression": ["unknown"]}
        ]))
        .unwrap(),
    ));
    let no_unilateral_after_invalid_expression = try_wait_for_json_matching(
        &mut stream,
        &mut read_buffer,
        |_| true,
        Duration::from_millis(250),
    )
    .is_none();
    let subscriptions_after_invalid_expression =
        normalize_debug_get_subscriptions_subset(socket_json_request(
            &mut stream,
            &mut read_buffer,
            &serde_json::to_vec(&json!(["debug-get-subscriptions", watch_root.clone()])).unwrap(),
        ));
    let retry_subscribe = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "subscribe",
            watch_root.clone(),
            "retry",
            {"fields": ["name"]}
        ]))
        .unwrap(),
    );
    let retry_initial = read_next_json_matching(&mut stream, &mut read_buffer, |value| {
        value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    });

    let mut independent_stream = connect_json_socket(&paths.sock);
    let mut independent_read_buffer = Vec::new();
    let independent_invalid = normalize_error_presence(socket_json_request(
        &mut independent_stream,
        &mut independent_read_buffer,
        &serde_json::to_vec(&json!([
            "subscribe",
            watch_root.clone(),
            "independent-retry",
            {"fields": ["name", 42]}
        ]))
        .unwrap(),
    ));
    let independent_no_unilateral_after_rejection = try_wait_for_json_matching(
        &mut independent_stream,
        &mut independent_read_buffer,
        |_| true,
        Duration::from_millis(250),
    )
    .is_none();
    let independent_retry = socket_json_request(
        &mut independent_stream,
        &mut independent_read_buffer,
        &serde_json::to_vec(&json!([
            "subscribe",
            watch_root.clone(),
            "independent-retry",
            {"fields": ["name"]}
        ]))
        .unwrap(),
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
    let duplicate_subscribe = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["subscribe", watch_root.clone(), "sub_dup", {"fields": ["name"]}]),
        )
        .unwrap(),
    );
    let unsubscribe = normalize_unsubscribe_response(socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["unsubscribe", watch_root.clone(), "sub_dup"])).unwrap(),
    ));
    let resubscribe = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["subscribe", watch_root.clone(), "sub_dup", {"fields": ["name"]}]),
        )
        .unwrap(),
    );
    let other_subscribe = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["subscribe", other_watch_root.clone(), "sub_other_root", {"fields": ["name"]}]),
        )
        .unwrap(),
    );

    let invalid_sync_timeout = normalize_error_presence(socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["flush-subscriptions", watch_root.clone(), {"sync_timeout": "bad"}]),
        )
        .unwrap(),
    ));
    let negative_sync_timeout = normalize_error_presence(socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(
            &json!(["flush-subscriptions", watch_root.clone(), {"sync_timeout": -1}]),
        )
        .unwrap(),
    ));
    let non_object_third_arg = normalize_error_presence(socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "flush-subscriptions",
            watch_root.clone(),
            "bad-third-arg"
        ]))
        .unwrap(),
    ));
    let unknown_subscription = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "flush-subscriptions",
            watch_root.clone(),
            {"subscriptions": ["missing"], "sync_timeout": 0}
        ]))
        .unwrap(),
    );
    let cross_root_subscription = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!([
            "flush-subscriptions",
            watch_root.clone(),
            {"subscriptions": ["sub_other_root"], "sync_timeout": 0}
        ]))
        .unwrap(),
    );
    drop(independent_stream);
    let shutdown = socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#);
    drop(stream);

    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "first_subscribe": first_subscribe,
            "first_initial": normalize_subscription_name(first_initial, "sub_dup"),
            "invalid_expression": invalid_expression,
            "no_unilateral_after_invalid_expression": no_unilateral_after_invalid_expression,
            "subscriptions_after_invalid_expression": subscriptions_after_invalid_expression,
            "retry_subscribe": retry_subscribe,
            "retry_initial": normalize_subscription_name(retry_initial, "retry"),
            "independent_invalid": independent_invalid,
            "independent_no_unilateral_after_rejection": independent_no_unilateral_after_rejection,
            "independent_retry": independent_retry,
            "independent_initial": normalize_subscription_name(independent_initial, "independent-retry"),
            "primary_after_independent": normalize_debug_get_subscriptions_subset(primary_after_independent),
            "independent_subscriptions": normalize_debug_get_subscriptions_subset(independent_subscriptions),
            "duplicate_subscribe": duplicate_subscribe,
            "unsubscribe": unsubscribe,
            "resubscribe": resubscribe,
            "other_subscribe": other_subscribe,
            "invalid_sync_timeout": invalid_sync_timeout,
            "negative_sync_timeout": negative_sync_timeout,
            "non_object_third_arg": non_object_third_arg,
            "unknown_subscription": unknown_subscription,
            "cross_root_subscription": cross_root_subscription,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_semantics_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-semantics-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("empty-dir")).unwrap();
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::create_dir_all(paths.root.join("Hello")).unwrap();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::create_dir_all(paths.root.join("scoped")).unwrap();
    fs::create_dir_all(paths.root.join("src/inner")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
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

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![
            json!("watch-project"),
            json!(paths.root.join("includes/second")),
        ],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let watch_project_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "relative_root": "includes/second",
            }),
        ],
    )
    .await;

    let fresh_instance_empty = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "empty_on_fresh_instance": true,
            }),
        ],
    )
    .await;

    let default_fields = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "path": [
                    {"path": "src/main.rs", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
            }),
        ],
    )
    .await;

    let rich_fields = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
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
        ],
    )
    .await;

    let scalar_fields = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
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
        ],
    )
    .await;

    let relative_root = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "glob": ["**/*.h"],
                "relative_root": "includes\\second",
            }),
        ],
    )
    .await;

    let dotfiles_disabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["*.c"]}),
        ],
    )
    .await;

    let dotfiles_enabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["*.c"], "glob_includedotfiles": true}),
        ],
    )
    .await;

    let noescape_disabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": false}),
        ],
    )
    .await;

    let noescape_enabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": true}),
        ],
    )
    .await;

    let case_sensitive_true = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": true}),
        ],
    )
    .await;

    let case_sensitive_default = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["Hello*"]}),
        ],
    )
    .await;

    let case_sensitive_false = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": false}),
        ],
    )
    .await;

    let dedup_overlap = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "glob": ["**/*.h", "**/**/*.h", "includes/*.h"],
            }),
        ],
    )
    .await;

    let path_depth_unlimited = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [{"path": "includes/second/bar.h", "depth": -1}],
            }),
        ],
    )
    .await;

    let suffix_string = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "suffix": "c"}),
        ],
    )
    .await;

    let suffix_array = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "suffix": ["c", "txt"]}),
        ],
    )
    .await;

    let empty_glob = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": []}),
        ],
    )
    .await;

    let empty_path = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "path": []}),
        ],
    )
    .await;

    let empty_suffix = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "suffix": []}),
        ],
    )
    .await;

    let suffix_glob_conflict = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"suffix\":[\"c\"],\"glob\":[\"**/*.h\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let absolute_glob = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"//fbandroid/*.cpp\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let bad_glob_noescape = run_cli_json_command(
        implementation.bin(),
        &[
            "-j",
            "--sockname",
            paths.sock.to_str().unwrap(),
        ],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"**/*.h\"],\"glob_noescape\":1}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let match_basename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true, "noescape": false}],
            }),
        ],
    )
    .await;

    let match_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "hello*", "basename"],
            }),
        ],
    )
    .await;

    let match_dotfiles = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true}],
            }),
        ],
    )
    .await;

    let match_noescape = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["match", "escape\\*star.h", "basename", {"noescape": false}],
            }),
        ],
    )
    .await;

    let ipcre_basename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["ipcre", "helper\\.txt$", "basename"],
            }),
        ],
    )
    .await;

    let imatch_basename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["imatch", "*.txt", "basename"],
            }),
        ],
    )
    .await;

    let suffix_set_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["suffix", ["rs", "txt"]],
            }),
        ],
    )
    .await;

    let name_array_wholename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["name", ["src/main.rs", "empty.txt"], "wholename"],
            }),
        ],
    )
    .await;

    let pcre_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["pcre", "helper\\.txt$", "basename"],
            }),
        ],
    )
    .await;

    let dirname = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["dirname", "src", ["depth", "ge", 1]],
            }),
        ],
    )
    .await;

    let idirname = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["idirname", "SRC", ["depth", "ge", 1]],
            }),
        ],
    )
    .await;

    let dirname_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["dirname", "SRC", ["depth", "ge", 1]],
            }),
        ],
    )
    .await;

    let boolean_combinators = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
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
        ],
    )
    .await;

    let true_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": "true",
            }),
        ],
    )
    .await;

    let false_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": "false",
            }),
        ],
    )
    .await;

    let empty_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "nested/nonempty.txt", "depth": 0},
                ],
                "expression": "empty",
            }),
        ],
    )
    .await;

    let size_zero_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "nested/nonempty.txt", "depth": 0},
                ],
                "expression": ["size", "eq", 0],
            }),
        ],
    )
    .await;

    let type_file = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
                "expression": ["type", "f"],
            }),
        ],
    )
    .await;

    let type_directory = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
                "expression": ["type", "d"],
            }),
        ],
    )
    .await;

    let type_symlink = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["type", "l"],
            }),
        ],
    )
    .await;

    let name_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["name", "SRC/INNER/HELPER.TXT", "wholename"],
            }),
        ],
    )
    .await;

    let stat_since_mtime = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [{"path": "src/main.rs", "depth": 0}],
                "expression": ["since", 0, "mtime"],
            }),
        ],
    )
    .await;

    let stat_since_invalid_clock = run_cli_json_command(
        implementation.bin(),
        &[
            "-j",
            "--sockname",
            paths.sock.to_str().unwrap(),
        ],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":[\"since\",\"c:1:1\",\"mtime\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let invalid_lock_timeout = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"lock_timeout\":-1}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let invalid_always_include_directories = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"always_include_directories\":1}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let initial_clock =
        request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let initial_clock_value = initial_clock["clock"].clone();

    let since_null_clock = request_json(
        &client,
        vec![json!("since"), json!(watch_root), json!("c:0:0:0:0")],
    )
    .await;

    let named_cursor_first = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name", "new"],
                "since": "n:cpp-smoke-cursor",
                "glob": ["cursor-*.txt"],
            }),
        ],
    )
    .await;

    fs::write(paths.root.join("cursor-after.txt"), b"after\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "cursor-after.txt").await;

    let named_cursor_second = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name", "new"],
                "since": "n:cpp-smoke-cursor",
                "glob": ["cursor-*.txt"],
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let named_cursor_third = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "since": "n:cpp-smoke-cursor",
                "glob": ["cursor-*.txt"],
            }),
        ],
    )
    .await;

    fs::write(paths.root.join("changed-outside.txt"), b"changed\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "changed-outside.txt").await;

    let since_pattern = request_json(
        &client,
        vec![
            json!("since"),
            json!(watch_root),
            initial_clock_value.clone(),
            json!("*.txt"),
        ],
    )
    .await;

    let since_plus_path = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": initial_clock_value.clone(),
                "path": [{"path": "scoped/keep.txt", "depth": 0}],
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    fs::write(paths.root.join("src/fresh.rs"), b"fresh\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/fresh.rs").await;

    let since_plus_glob = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": initial_clock_value.clone(),
                "glob": ["**/*.rs"],
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let invalid_relative_root = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"*/*.h\"],\"relative_root\":\"bogus\"}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let malformed_name_expression = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":\"name\"}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let malformed_name_arity = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":[\"name\",\"one\",\"two\",\"three\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let delete_clock =
        request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let delete_clock_value = delete_clock["clock"].clone();
    fs::remove_file(paths.root.join("hashed.txt")).unwrap();

    let deleted_sha1 = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name", "content.sha1hex"],
                "since": delete_clock_value,
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let directory_sha1 = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "empty-dir"],
            }),
        ],
    )
    .await;

    let mut denied_perms = fs::metadata(paths.root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    denied_perms.set_mode(0o000);
    fs::set_permissions(paths.root.join("permission-denied.txt"), denied_perms).unwrap();

    let unreadable_sha1 = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "permission-denied.txt"],
            }),
        ],
    )
    .await;

    let mut restored_perms = fs::metadata(paths.root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    restored_perms.set_mode(0o644);
    fs::set_permissions(paths.root.join("permission-denied.txt"), restored_perms).unwrap();

    fs::write(paths.root.join("src/new.rs"), b"new\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/new.rs").await;

    let since_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": initial_clock_value,
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "watch_project_query": watch_project_query,
            "fresh_instance_empty": fresh_instance_empty,
            "default_fields": default_fields,
            "rich_fields": rich_fields,
            "scalar_fields": scalar_fields,
            "relative_root": relative_root,
            "dotfiles_disabled": dotfiles_disabled,
            "dotfiles_enabled": dotfiles_enabled,
            "noescape_disabled": noescape_disabled,
            "noescape_enabled": noescape_enabled,
            "case_sensitive_default": case_sensitive_default,
            "case_sensitive_true": case_sensitive_true,
            "case_sensitive_false": case_sensitive_false,
            "dedup_overlap": dedup_overlap,
            "path_depth_unlimited": path_depth_unlimited,
            "suffix_string": suffix_string,
            "suffix_array": suffix_array,
            "empty_glob": empty_glob,
            "empty_path": empty_path,
            "empty_suffix": empty_suffix,
            "suffix_glob_conflict": suffix_glob_conflict,
            "absolute_glob": absolute_glob,
            "bad_glob_noescape": bad_glob_noescape,
            "match_basename": match_basename,
            "match_case_insensitive": match_case_insensitive,
            "match_dotfiles": match_dotfiles,
            "match_noescape": match_noescape,
            "ipcre_basename": ipcre_basename,
            "imatch_basename": imatch_basename,
            "suffix_set_expression": suffix_set_expression,
            "name_array_wholename": name_array_wholename,
            "pcre_case_insensitive": pcre_case_insensitive,
            "dirname": dirname,
            "idirname": idirname,
            "dirname_case_insensitive": dirname_case_insensitive,
            "boolean_combinators": boolean_combinators,
            "true_expression": true_expression,
            "false_expression": false_expression,
            "empty_expression": empty_expression,
            "size_zero_expression": size_zero_expression,
            "type_file": type_file,
            "type_directory": type_directory,
            "type_symlink": type_symlink,
            "name_case_insensitive": name_case_insensitive,
            "stat_since_mtime": stat_since_mtime,
            "stat_since_invalid_clock": stat_since_invalid_clock,
            "invalid_lock_timeout": invalid_lock_timeout,
            "invalid_always_include_directories": invalid_always_include_directories,
            "initial_clock": initial_clock,
            "since_null_clock": since_null_clock,
            "named_cursor_first": named_cursor_first,
            "named_cursor_second": named_cursor_second,
            "named_cursor_third": named_cursor_third,
            "since_pattern": since_pattern,
            "since_plus_path": since_plus_path,
            "since_plus_glob": since_plus_glob,
            "invalid_relative_root": invalid_relative_root,
            "malformed_name_expression": malformed_name_expression,
            "malformed_name_arity": malformed_name_arity,
            "deleted_sha1": deleted_sha1,
            "directory_sha1": directory_sha1,
            "unreadable_sha1": unreadable_sha1,
            "since_query": since_query,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_content_sha1hex_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-content-sha1hex-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("dir-only")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("foo"), b"hello\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let first_hash = normalize_content_sha1hex_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["name", "foo"],
                    "fields": ["name", "content.sha1hex"],
                }),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("foo"), b"goodbye\n").unwrap();
    fs::write(paths.root.join("bar"), b"different\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "bar").await;

    let multi_hash = normalize_content_sha1hex_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "path": ["foo", "bar"],
                    "fields": ["name", "content.sha1hex"],
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
    );

    let directory_hash = normalize_content_sha1hex_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["name", "dir-only"],
                    "fields": ["name", "content.sha1hex"],
                }),
            ],
        )
        .await,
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

    let deleted_hash = normalize_content_sha1hex_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "fields": ["name", "content.sha1hex"],
                    "since": delete_clock,
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("permission-denied.txt"), b"forbidden").unwrap();
    let denied_path = paths.root.join("permission-denied.txt");
    let mut denied_perms = fs::metadata(&denied_path).unwrap().permissions();
    denied_perms.set_mode(0o000);
    fs::set_permissions(&denied_path, denied_perms).unwrap();
    wait_for_name_in_query(&client, &watch_root, "permission-denied.txt").await;

    let denied_hash = normalize_content_sha1hex_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["name", "permission-denied.txt"],
                    "fields": ["name", "content.sha1hex"],
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
    );

    let mut restored_perms = fs::metadata(&denied_path).unwrap().permissions();
    restored_perms.set_mode(0o644);
    fs::set_permissions(&denied_path, restored_perms).unwrap();

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "first_hash": first_hash,
            "multi_hash": multi_hash,
            "directory_hash": directory_hash,
            "deleted_hash": deleted_hash,
            "denied_hash": denied_hash,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_glob_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-glob-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::create_dir_all(paths.root.join("Hello")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("a.c"), b"a\n").unwrap();
    fs::write(paths.root.join("b.c"), b"b\n").unwrap();
    fs::write(paths.root.join(".a.c"), b"dot\n").unwrap();
    fs::write(paths.root.join("HelloFile"), b"x\n").unwrap();
    fs::write(paths.root.join("hello.c"), b"x\n").unwrap();
    fs::write(paths.root.join("includes/a.h"), b"a\n").unwrap();
    fs::write(paths.root.join("includes/b.h"), b"b\n").unwrap();
    fs::write(paths.root.join("includes/second/foo.h"), b"foo\n").unwrap();
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let glob_none = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": ["*.h"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let glob_relative_root = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["*.h"],
                    "relative_root": "includes",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_recursive = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": ["**/*.h"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let glob_relative_root_windows = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["**/*.h"],
                    "relative_root": "includes\\second",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_relative_root_recursive = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["**/*.h"],
                    "relative_root": "includes",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_dotfiles_default = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": ["*.c"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let glob_dotfiles_enabled = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["*.c"],
                    "glob_includedotfiles": true,
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_overlap_dedup = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["**/*.h", "**/**/*.h", "includes/*.h"],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_case_sensitive_true = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["Hello*"],
                    "case_sensitive": true,
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_case_sensitive_default = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["Hello*"],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_case_sensitive_false = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "glob": ["Hello*"],
                    "case_sensitive": false,
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let glob_empty = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": [], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let glob_bad_relative_root = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"glob\":[\"*/*.h\"],\"relative_root\":\"bogus\",\"fields\":[\"name\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let glob_absolute = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"glob\":[\"//fbandroid/*.cpp\"],\"fields\":[\"name\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "glob_none": glob_none,
            "glob_relative_root": glob_relative_root,
            "glob_recursive": glob_recursive,
            "glob_relative_root_windows": glob_relative_root_windows,
            "glob_relative_root_recursive": glob_relative_root_recursive,
            "glob_dotfiles_default": glob_dotfiles_default,
            "glob_dotfiles_enabled": glob_dotfiles_enabled,
            "glob_overlap_dedup": glob_overlap_dedup,
            "glob_case_sensitive_true": glob_case_sensitive_true,
            "glob_case_sensitive_default": glob_case_sensitive_default,
            "glob_case_sensitive_false": glob_case_sensitive_false,
            "glob_empty": glob_empty,
            "glob_bad_relative_root": glob_bad_relative_root,
            "glob_absolute": glob_absolute,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_path_generator_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-path-generator-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("foo")).unwrap();
    fs::create_dir_all(paths.root.join("mydir")).unwrap();
    fs::write(paths.root.join("foo/bar"), b"bar\n").unwrap();
    fs::write(paths.root.join("myfile"), b"plain\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let path_dot = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"path": ["."], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let path_dot_relative_root = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"relative_root": ".", "path": ["."], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let path_plain = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"path": ["foo"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let path_relative_root = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "relative_root": "foo",
                    "path": ["bar"],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let path_relative_root_depth_unlimited = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "relative_root": "foo",
                    "path": [{"path": "bar", "depth": -1}],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let path_empty = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"path": [], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "path_dot": path_dot,
            "path_dot_relative_root": path_dot_relative_root,
            "path_plain": path_plain,
            "path_relative_root": path_relative_root,
            "path_relative_root_depth_unlimited": path_relative_root_depth_unlimited,
            "path_empty": path_empty,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_dedup_results_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-dedup-results-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("includes/a.h"), b"a\n").unwrap();
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let path_duplicates = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "fields": ["name"],
                    "path": ["includes", {"path": "includes/a.h", "depth": 0}],
                }),
            ],
        )
        .await,
    );

    let dedup_path_duplicates = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "fields": ["name"],
                    "path": ["includes", {"path": "includes/a.h", "depth": 0}],
                    "dedup_results": true,
                }),
            ],
        )
        .await,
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

    let since_plus_path = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "fields": ["name"],
                    "since": initial_clock.clone(),
                    "path": ["includes/second"],
                }),
            ],
        )
        .await,
    );

    let since_plus_path_dedup = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "fields": ["name"],
                    "since": initial_clock,
                    "path": ["includes/second"],
                    "dedup_results": true,
                }),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "path_duplicates": path_duplicates,
            "dedup_path_duplicates": dedup_path_duplicates,
            "since_plus_path": since_plus_path,
            "since_plus_path_dedup": since_plus_path_dedup,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_suffix_generator_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-suffix-generator-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("subdir")).unwrap();
    fs::create_dir_all(paths.root.join("mydir")).unwrap();
    fs::create_dir_all(paths.root.join("mydir.dir")).unwrap();
    fs::write(paths.root.join("foo.C"), b"upper\n").unwrap();
    fs::write(paths.root.join("subdir/bar.txt"), b"text\n").unwrap();
    fs::write(paths.root.join("myfile"), b"plain\n").unwrap();
    fs::write(paths.root.join("myfile.txt"), b"txt\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let suffix_string = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"suffix": "c", "fields": ["name"]}),
            ],
        )
        .await,
    );

    let suffix_array = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"suffix": ["c", "txt"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let suffix_relative_root = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "suffix": ["c", "txt"],
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let suffix_invalid_shape = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"suffix\":{{\"a\":\"b\"}}}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let suffix_empty = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"suffix": [], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "suffix_string": suffix_string,
            "suffix_array": suffix_array,
            "suffix_relative_root": suffix_relative_root,
            "suffix_invalid_shape": suffix_invalid_shape,
            "suffix_empty": suffix_empty,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_find_command_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("find-command-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join("foo.c"), b"int main() {}\n").unwrap();
    fs::write(paths.root.join("bar.txt"), b"bar\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let find_all_initial = normalize_named_file_listing(
        request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
    );

    let find_pattern_initial = normalize_named_file_listing(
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
    );

    fs::remove_file(paths.root.join("bar.txt")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let files = response["files"].as_array().cloned().unwrap_or_default();
            let names = files.iter().filter_map(file_name).collect::<Vec<_>>();
            !names.contains(&"bar.txt")
        },
    )
    .await;

    let find_after_delete = normalize_named_file_listing(
        request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
    );

    fs::write(paths.root.join("bar.txt"), b"recreated\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "bar.txt").await;
    fs::remove_file(paths.root.join("bar.txt")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let files = response["files"].as_array().cloned().unwrap_or_default();
            let names = files.iter().filter_map(file_name).collect::<Vec<_>>();
            !names.contains(&"bar.txt")
        },
    )
    .await;

    fs::create_dir_all(paths.root.join("adir/subdir")).unwrap();
    fs::write(paths.root.join("adir/subdir/file"), b"file\n").unwrap();
    std::fs::rename(
        paths.root.join("adir/subdir"),
        paths.root.join("adir/overhere"),
    )
    .unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let files = response["files"].as_array().cloned().unwrap_or_default();
            let names = files.iter().filter_map(file_name).collect::<Vec<_>>();
            names.contains(&"adir/overhere/file")
        },
    )
    .await;

    let find_after_first_rename = normalize_named_file_listing(
        request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
    );

    std::fs::rename(paths.root.join("adir"), paths.root.join("bdir")).unwrap();
    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |response| {
            let files = response["files"].as_array().cloned().unwrap_or_default();
            let names = files.iter().filter_map(file_name).collect::<Vec<_>>();
            names.contains(&"bdir/overhere/file") && !names.contains(&"adir/overhere/file")
        },
    )
    .await;

    let find_after_second_rename = normalize_named_file_listing(
        request_json(&client, vec![json!("find"), json!(watch_root.clone())]).await,
    );

    let watch_del =
        request_json(&client, vec![json!("watch-del"), json!(watch_root.clone())]).await;
    let watch_list_after_del = request_json(&client, vec![json!("watch-list")]).await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "find_all_initial": find_all_initial,
            "find_pattern_initial": find_pattern_initial,
            "find_after_delete": find_after_delete,
            "find_after_first_rename": find_after_first_rename,
            "find_after_second_rename": find_after_second_rename,
            "watch_del": watch_del,
            "watch_list_after_del": watch_list_after_del,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_find_pcre_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("find-pcre-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join("foo.c"), b"int main() {}\n").unwrap();
    fs::write(paths.root.join("bar.txt"), b"bar\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let find_lowercase_c = normalize_named_file_listing(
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
    );

    let find_lowercase_txt = normalize_named_file_listing(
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
    );

    let find_invalid_pcre = normalize_error_contains(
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
    );

    let find_uppercase_case_sensitive = normalize_named_file_listing(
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
    );

    let find_uppercase_case_insensitive = normalize_named_file_listing(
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
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "find_lowercase_c": find_lowercase_c,
            "find_lowercase_txt": find_lowercase_txt,
            "find_invalid_pcre": find_invalid_pcre,
            "find_uppercase_case_sensitive": find_uppercase_case_sensitive,
            "find_uppercase_case_insensitive": find_uppercase_case_insensitive,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_two_deep_find_metadata_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("two-deep-find-{}", implementation.name()));

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    fs::create_dir_all(paths.root.join("foo/bar")).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    fs::write(paths.root.join("foo/bar/111"), b"111\n").unwrap();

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
            names.contains(&"foo".to_string())
                && names.contains(&"foo/bar".to_string())
                && names.contains(&"foo/bar/111".to_string())
        },
    )
    .await;

    let file_find = normalize_single_find_stat_entry(
        request_json(
            &client,
            vec![
                json!("find"),
                json!(watch_root.clone()),
                json!("foo/bar/111"),
            ],
        )
        .await,
    );
    let dir_find = normalize_single_find_stat_entry(
        request_json(
            &client,
            vec![json!("find"), json!(watch_root.clone()), json!("foo/bar")],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "file_find": file_find,
            "dir_find": dir_find,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_empty_expression_deletion_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("empty-expression-{}", implementation.name()));
    fs::write(paths.root.join("empty"), b"").unwrap();
    fs::write(paths.root.join("notempty"), b"foo").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let empty_files = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": "empty", "fields": ["name"]}),
            ],
        )
        .await,
    );

    let exists_before_delete = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": "exists", "fields": ["name"]}),
            ],
        )
        .await,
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

    let exists_after_delete = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": "exists", "fields": ["name"]}),
            ],
        )
        .await,
    );

    let deleted_since = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": clock,
                    "expression": ["not", "exists"],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "empty_files": empty_files,
            "exists_before_delete": exists_before_delete,
            "exists_after_delete": exists_after_delete,
            "deleted_since": deleted_since,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_permission_denied_scenario(implementation: Implementation) -> serde_json::Value {
    if unsafe { libc::geteuid() } == 0 {
        return json!({
            "skipped_as_root": true,
        });
    }

    let paths = scenario_paths(&format!("permission-denied-{}", implementation.name()));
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

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let exists_with_denied_subdir = normalize_permission_denied_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": "exists", "fields": ["name"]}),
            ],
        )
        .await,
    );

    let denied_root_watch = normalize_permission_denied_watch_error(
        request_json(&client, vec![json!("watch"), json!(denied_root.clone())]).await,
    );

    let mut restored_subdir_perms = fs::metadata(&denied_subdir).unwrap().permissions();
    restored_subdir_perms.set_mode(0o755);
    fs::set_permissions(&denied_subdir, restored_subdir_perms).unwrap();

    let mut restored_root_perms = fs::metadata(&denied_root).unwrap().permissions();
    restored_root_perms.set_mode(0o755);
    fs::set_permissions(&denied_root, restored_root_perms).unwrap();

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "exists_with_denied_subdir": exists_with_denied_subdir,
            "denied_root_watch": denied_root_watch,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_fields_contract_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("fields-contract-{}", implementation.name()));

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    fs::write(paths.root.join("a"), b"").unwrap();
    wait_for_name_in_query(&client, &watch_root, "a").await;

    let fields_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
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
        ],
    )
    .await;

    let stat = fs::symlink_metadata(paths.root.join("a")).unwrap();
    let normalized_fields = normalize_fields_contract_query(fields_query, &stat);

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "fields_query": normalized_fields,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_type_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("type-expression-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("subdir")).unwrap();
    fs::write(paths.root.join("foo.c"), b"foo\n").unwrap();
    fs::write(paths.root.join("subdir/bar.txt"), b"bar\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );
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
            names.contains(&"foo.c".to_string())
                && names.contains(&"subdir".to_string())
                && names.contains(&"subdir/bar.txt".to_string())
        },
    )
    .await;

    let type_file = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["type", "f"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let type_dir = normalize_type_directory_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["type", "d"], "fields": ["name", "type"]}),
            ],
        )
        .await,
    );

    let invalid_type = normalize_type_expression_error(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["type", "x"]}),
            ],
        )
        .await,
        "invalid type string 'x'",
    );

    let missing_type_arg = normalize_type_expression_error(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": "type"}),
            ],
        )
        .await,
        "\"type\" term requires a type string parameter",
    );

    let non_string_type_arg = normalize_type_expression_error(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["type", 123]}),
            ],
        )
        .await,
        "First parameter to \"type\" term must be a type string",
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "type_file": type_file,
            "type_dir": type_dir,
            "invalid_type": invalid_type,
            "missing_type_arg": missing_type_arg,
            "non_string_type_arg": non_string_type_arg,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_size_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("size-expression-{}", implementation.name()));
    fs::write(paths.root.join("empty"), b"").unwrap();
    fs::write(paths.root.join("notempty"), b"foo").unwrap();
    let one_k = fs::File::create(paths.root.join("1k")).unwrap();
    one_k.set_len(1024).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );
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
            names.contains(&"empty".to_string())
                && names.contains(&"notempty".to_string())
                && names.contains(&"1k".to_string())
        },
    )
    .await;

    let eq_zero = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "eq", 0], "fields": ["name"]}),
            ],
        )
        .await,
    );
    let ne_zero = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "ne", 0], "fields": ["name"]}),
            ],
        )
        .await,
    );
    let gt_zero = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "gt", 0], "fields": ["name"]}),
            ],
        )
        .await,
    );
    let gt_two = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "gt", 2], "fields": ["name"]}),
            ],
        )
        .await,
    );
    let ge_three = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "ge", 3], "fields": ["name"]}),
            ],
        )
        .await,
    );
    let gt_three = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "gt", 3], "fields": ["name"]}),
            ],
        )
        .await,
    );
    let le_three = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "le", 3], "fields": ["name"]}),
            ],
        )
        .await,
    );
    let lt_three = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "lt", 3], "fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::remove_file(paths.root.join("1k")).unwrap();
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
            !names.contains(&"1k".to_string())
        },
    )
    .await;

    let removed_not_matched = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["size", "gt", 100], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "eq_zero": eq_zero,
            "ne_zero": ne_zero,
            "gt_zero": gt_zero,
            "gt_two": gt_two,
            "ge_three": ge_three,
            "gt_three": gt_three,
            "le_three": le_three,
            "lt_three": lt_three,
            "removed_not_matched": removed_not_matched,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_big_file_size_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("big-file-size-{}", implementation.name()));
    let big = paths.root.join("big");
    let file = fs::File::create(&big).unwrap();
    file.set_len(1u64 << 31).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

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

    let int32_overflow = summarize_big_file_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name", "size"]}),
            ],
        )
        .await,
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

    let uint32_overflow = summarize_big_file_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name", "size"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "int32_overflow": int32_overflow,
            "uint32_overflow": uint32_overflow,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_big_query_payload_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("big-query-payload-{}", implementation.name()));
    let big_sizes = [
        2 * 1024 * 1024 - 256,
        2 * 1024 * 1024 - 193,
        2 * 1024 * 1024 + 185,
    ];

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let mut big_queries = Vec::new();
    for size in big_sizes {
        let response = request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["name", "a".repeat(size)], "fields": ["name"]}),
            ],
        )
        .await;
        big_queries.push(summarize_big_query_response(size, response));
    }

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "big_queries": big_queries,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_dirname_depth_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("dirname-depth-{}", implementation.name()));

    for i in 0..5 {
        let istr = i.to_string();
        fs::create_dir_all(paths.root.join(format!("{0}/{0}/{0}/{0}/{0}", istr))).unwrap();
        fs::write(paths.root.join("a"), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{0}/a", istr)), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{0}a", istr)), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{0}/{0}/a", istr)), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{0}/{0}/{0}/a", istr)), b"a\n").unwrap();
        fs::write(paths.root.join(format!("{0}/{0}/{0}/{0}/a", istr)), b"a\n").unwrap();
        fs::write(
            paths.root.join(format!("{0}/{0}/{0}/{0}/{0}/a", istr)),
            b"a\n",
        )
        .unwrap();
    }

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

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
            names.contains(&"a".to_string())
                && names.contains(&"0/0/0/0/0/a".to_string())
                && names.contains(&"4/4/4/4/4/a".to_string())
        },
    )
    .await;

    let root_all = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", ""], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let root_gt_four = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "", ["depth", "gt", 4]], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let root_gt_three = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "", ["depth", "gt", 3]], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let zero_all = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "0"], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let one_all = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "1"], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let one_gt_zero = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "1", ["depth", "gt", 0]], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let one_gt_one = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "1", ["depth", "gt", 1]], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let one_gt_two = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "1", ["depth", "gt", 2]], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let one_gt_three = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "1", ["depth", "gt", 3]], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );
    let one_gt_four = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["allof", ["dirname", "1", ["depth", "gt", 4]], ["name", "a"]],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "root_all": root_all,
            "root_gt_four": root_gt_four,
            "root_gt_three": root_gt_three,
            "zero_all": zero_all,
            "one_all": one_all,
            "one_gt_zero": one_gt_zero,
            "one_gt_one": one_gt_one,
            "one_gt_two": one_gt_two,
            "one_gt_three": one_gt_three,
            "one_gt_four": one_gt_four,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_remove_flow_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("remove-flow-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("one/two")).unwrap();
    fs::write(paths.root.join("one/onefile"), b"one\n").unwrap();
    fs::write(paths.root.join("one/two/twofile"), b"two\n").unwrap();
    fs::write(paths.root.join("top"), b"top\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let initial_listing = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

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
    let after_subtree_remove = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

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
    let after_readd = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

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
    let after_remove_readded_file = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::remove_dir_all(&paths.root).unwrap();
    fs::create_dir_all(paths.root.join("notme")).unwrap();
    let watch_list_after_root_replace = wait_for_watch_list(
        implementation.bin(),
        &paths.sock,
        |roots| {
            !roots
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|root| root == watch_root.to_str().unwrap())
        },
        "watched root to be canceled after root replacement",
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "initial_listing": initial_listing,
            "after_subtree_remove": after_subtree_remove,
            "after_readd": after_readd,
            "after_remove_readded_file": after_remove_readded_file,
            "watch_list_after_root_replace": watch_list_after_root_replace,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_glob_mutation_validation_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "glob-mutation-validation-{}",
        implementation.name()
    ));
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::write(paths.root.join("includes/a.h"), b"a\n").unwrap();
    fs::write(paths.root.join("includes/b.h"), b"b\n").unwrap();
    fs::write(paths.root.join("includes/second/foo.h"), b"foo\n").unwrap();
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let initial_one_level_glob = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": ["*/*.h"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::remove_dir_all(paths.root.join("includes/second")).unwrap();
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
            !names.contains(&"includes/second/foo.h".to_string())
                && !names.contains(&"includes/second/bar.h".to_string())
        },
    )
    .await;
    let after_nested_remove = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": ["**/*.h", "**/**/*.h"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let one_level_after_nested_remove = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": ["*/*.h"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::remove_file(paths.root.join("includes/a.h")).unwrap();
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
            !names.contains(&"includes/a.h".to_string())
        },
    )
    .await;
    let one_level_after_unlink = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"glob": ["*/*.h"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let invalid_glob_member = normalize_glob_validation_error(
        run_cli_json_command(
            implementation.bin(),
            &["-j", "--sockname", paths.sock.to_str().unwrap()],
            format!(
                "[\"query\",\"{}\",{{\"glob\":[12345]}}]",
                watch_root.display()
            )
            .as_bytes(),
        ),
        "expected json string object",
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "initial_one_level_glob": initial_one_level_glob,
            "after_nested_remove": after_nested_remove,
            "one_level_after_nested_remove": one_level_after_nested_remove,
            "one_level_after_unlink": one_level_after_unlink,
            "invalid_glob_member": invalid_glob_member,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_path_churn_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("path-churn-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("dir")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("dir/a"), b"dir-a\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let initial_dir = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::create_dir_all(paths.root.join("foo/bar")).unwrap();
    fs::write(paths.root.join("foo/222"), b"222\n").unwrap();
    let remove_then_add_initial = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::remove_dir_all(paths.root.join("foo")).unwrap();
    let after_remove = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::create_dir_all(paths.root.join("foo")).unwrap();
    fs::write(paths.root.join("foo/222"), b"222\n").unwrap();
    let after_readd = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::create_dir_all(paths.root.join("alt")).unwrap();
    fs::write(paths.root.join("alt/a"), b"alt-a\n").unwrap();
    fs::rename(paths.root.join("dir"), paths.root.join("bye")).unwrap();
    fs::rename(paths.root.join("alt"), paths.root.join("dir")).unwrap();
    let atomic_move = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::remove_dir_all(paths.root.join("dir")).unwrap();
    fs::create_dir_all(paths.root.join("dir")).unwrap();
    fs::write(paths.root.join("dir/a"), b"dir-a-2\n").unwrap();
    let non_atomic_move = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "initial_dir": initial_dir,
            "remove_then_add_initial": remove_then_add_initial,
            "after_remove": after_remove,
            "after_readd": after_readd,
            "atomic_move": atomic_move,
            "non_atomic_move": non_atomic_move,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_name_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-name-expression-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("subdir")).unwrap();
    fs::write(paths.root.join("foo.c"), b"foo\n").unwrap();
    fs::write(paths.root.join("subdir/bar.txt"), b"bar\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let iname_string = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["iname", "FOO.c"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let iname_array = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["iname", ["FOO.c", "INVALID.txt"]], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let name_string = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["name", "foo.c"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let name_array = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["name", ["foo.c", "invalid"]], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let name_wholename = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["name", "foo.c", "wholename"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let name_wholename_miss = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["name", "bar.txt", "wholename"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let name_relative_root_hit = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["name", "bar.txt", "wholename"],
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let name_relative_root_miss = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["name", "foo.c", "wholename"],
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let malformed_name_expression = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"expression\":\"name\"}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let malformed_name_arity = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"expression\":[\"name\",\"one\",\"two\",\"three\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let invalid_name_arg2 = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"expression\":[\"name\",2]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let invalid_name_arg3 = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"expression\":[\"name\",\"one\",2]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let invalid_name_scope = normalize_error_presence(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"expression\":[\"name\",\"one\",\"invalid\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "iname_string": iname_string,
            "iname_array": iname_array,
            "name_string": name_string,
            "name_array": name_array,
            "name_wholename": name_wholename,
            "name_wholename_miss": name_wholename_miss,
            "name_relative_root_hit": name_relative_root_hit,
            "name_relative_root_miss": name_relative_root_miss,
            "malformed_name_expression": malformed_name_expression,
            "malformed_name_arity": malformed_name_arity,
            "invalid_name_arg2": invalid_name_arg2,
            "invalid_name_arg3": invalid_name_arg3,
            "invalid_name_scope": invalid_name_scope,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_match_expression_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-match-expression-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("foo")).unwrap();
    fs::write(paths.root.join("foo.c"), b"foo\n").unwrap();
    fs::write(paths.root.join("bar.txt"), b"bar\n").unwrap();
    fs::write(paths.root.join("foo/.bar.c"), b"dot\n").unwrap();
    fs::write(paths.root.join("foo/baz.c"), b"baz\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let match_basename = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["match", "*.c"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let match_wholename = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["match", "*.c", "wholename"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let match_nested_wholename = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["match", "foo/*.c", "wholename"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let match_recursive_wholename = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["match", "**/*.c", "wholename"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let match_recursive_dotfiles = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["match", "**/*.c", "wholename", {"includedotfiles": true}],
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let match_recursive_subdir = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["match", "foo/**/*.c", "wholename"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let match_case_default = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"expression": ["match", "FOO/*.c", "wholename"], "fields": ["name"]}),
            ],
        )
        .await,
    );

    let match_case_sensitive_true = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["match", "FOO/*.c", "wholename"],
                    "case_sensitive": true,
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let match_case_sensitive_false = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "expression": ["match", "FOO/*.c", "wholename"],
                    "case_sensitive": false,
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "match_basename": match_basename,
            "match_wholename": match_wholename,
            "match_nested_wholename": match_nested_wholename,
            "match_recursive_wholename": match_recursive_wholename,
            "match_recursive_dotfiles": match_recursive_dotfiles,
            "match_recursive_subdir": match_recursive_subdir,
            "match_case_default": match_case_default,
            "match_case_sensitive_true": match_case_sensitive_true,
            "match_case_sensitive_false": match_case_sensitive_false,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_option_validation_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "query-option-validation-{}",
        implementation.name()
    ));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("file.txt"), b"file\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let invalid_sync_timeout = normalize_error_message(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"sync_timeout\":-1}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let invalid_lock_timeout = normalize_error_message(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"lock_timeout\":-1}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let invalid_always_include_directories = normalize_error_message(run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"always_include_directories\":1}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "invalid_sync_timeout": invalid_sync_timeout,
            "invalid_lock_timeout": invalid_lock_timeout,
            "invalid_always_include_directories": invalid_always_include_directories,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_invalid_expression_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "query-invalid-expression-{}",
        implementation.name()
    ));
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let invalid_expr = normalize_error_message(run_cli_json_command(
        implementation.bin(),
        &[
            "-j",
            "--sockname",
            paths.sock.to_str().unwrap(),
        ],
        format!(
            "[\"query\",\"{}\",{{\"expression\":[\"allof\",\"dont-implement-this-term\",[\"anyof\",[\"suffix\",\"apcarc\"]]]}}]",
            watch_root.display()
        )
        .as_bytes(),
    ));

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "invalid_expr": invalid_expr,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_exists_and_multislash_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "query-exists-multislash-{}",
        implementation.name()
    ));
    fs::create_dir_all(paths.root.join("foo/bar")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();
    fs::write(paths.root.join("foo/bar/baz.txt"), b"tracked\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let exists_with_atime_fields = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name", "atime", "atime_ms", "atime_us", "atime_ns", "atime_f"],
                "path": [{"path": "tracked.txt", "depth": 0}],
                "expression": "exists",
            }),
        ],
    )
    .await;

    let match_multislash = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["match", "foo////bar//baz.txt", "wholename"],
            }),
        ],
    )
    .await;

    let glob_multislash = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "glob": ["foo////bar//baz.txt"],
            }),
        ],
    )
    .await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "exists_with_atime_fields": exists_with_atime_fields,
            "match_multislash": match_multislash,
            "glob_multislash": glob_multislash,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_local_saved_state_config_validation_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "local-saved-state-config-{}",
        implementation.name()
    ));
    let storage = paths.base.join("saved-state");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&storage).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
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

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let watch_project = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.to_str().unwrap(),
        ],
    );
    let watch_root = watch_project["watch"]
        .as_str()
        .expect("watch-project should report watch root");

    let missing_local_storage_path = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let non_string_local_storage_path = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let relative_local_storage_path = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let missing_project = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let non_string_project = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let absolute_project = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let non_string_project_metadata = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let string_max_commits = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let zero_max_commits = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let valid_metadata_and_max_commits = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "missing_local_storage_path": missing_local_storage_path,
            "non_string_local_storage_path": non_string_local_storage_path,
            "relative_local_storage_path": relative_local_storage_path,
            "missing_project": missing_project,
            "non_string_project": non_string_project,
            "absolute_project": absolute_project,
            "non_string_project_metadata": non_string_project_metadata,
            "string_max_commits": string_max_commits,
            "zero_max_commits": zero_max_commits,
            "valid_metadata_and_max_commits": valid_metadata_and_max_commits,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_watch_del_all_teardown_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watch-del-all-teardown-{}", implementation.name()));
    let other_root = paths.base.join("other-root");
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::create_dir_all(other_root.join("lib")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(other_root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("src/a.txt"), b"a\n").unwrap();
    fs::write(other_root.join("lib/b.txt"), b"b\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_root = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch_root["watch"]
            .as_str()
            .expect("watch-project should contain watch path"),
    );
    let watch_other = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", other_root.clone()])).unwrap(),
    );
    let watch_other = PathBuf::from(
        watch_other["watch"]
            .as_str()
            .expect("watch-project should contain watch path"),
    );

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

    let trigger_before = socket_json_request(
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
    );
    let trigger_list_before = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["trigger-list", watch_root.clone()])).unwrap(),
    );
    let watch_list_before =
        socket_json_request(&mut stream, &mut read_buffer, br#"["watch-list"]"#);

    let watch_del_all = socket_json_request(&mut stream, &mut read_buffer, br#"["watch-del-all"]"#);
    let watch_list_after = socket_json_request(&mut stream, &mut read_buffer, br#"["watch-list"]"#);
    let watch_del_after = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-del", watch_root.clone()])).unwrap(),
    );

    let rewatch = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
    );
    let trigger_list_after_rewatch = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["trigger-list", watch_root.clone()])).unwrap(),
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

    let shutdown = socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#);
    drop(stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_root": watch_root,
            "watch_other": watch_other,
            "subscribe_before": normalize_subscription_name(subscribe_before, "sub_teardown"),
            "initial_before": normalize_subscription_name(initial_before, "sub_teardown"),
            "trigger_before": trigger_before,
            "trigger_list_before": trigger_list_before,
            "watch_list_before": watch_list_before,
            "watch_del_all": watch_del_all,
            "watch_list_after": watch_list_after,
            "watch_del_after": watch_del_after,
            "rewatch": rewatch,
            "trigger_list_after_rewatch": trigger_list_after_rewatch,
            "subscribe_after": normalize_subscription_name(subscribe_after, "sub_teardown"),
            "initial_after": normalize_subscription_name(initial_after, "sub_teardown"),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_definition_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "trigger-definition-surface-{}",
        implementation.name()
    ));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let extended_trigger = normalize_trigger_response(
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
    );

    let simple_trigger = normalize_trigger_response(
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
    );

    let trigger_list = normalize_trigger_list_subset(
        request_json(
            &client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    let delete_legacy = normalize_trigger_delete_response(
        request_json(
            &client,
            vec![
                json!("trigger-del"),
                json!(watch_root.clone()),
                json!("legacy-trigger"),
            ],
        )
        .await,
    );

    let trigger_list_after_delete = normalize_trigger_list_subset(
        request_json(
            &client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    let delete_extended = normalize_trigger_delete_response(
        request_json(
            &client,
            vec![
                json!("trigger-del"),
                json!(watch_root.clone()),
                json!("extended-trigger"),
            ],
        )
        .await,
    );

    let trigger_list_after_all_delete = normalize_trigger_list_subset(
        request_json(&client, vec![json!("trigger-list"), json!(watch_root)]).await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "extended_trigger": extended_trigger,
            "simple_trigger": simple_trigger,
            "trigger_list": trigger_list,
            "delete_legacy": delete_legacy,
            "trigger_list_after_delete": trigger_list_after_delete,
            "delete_extended": delete_extended,
            "trigger_list_after_all_delete": trigger_list_after_all_delete,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_since_env_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-since-env-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("nested/existing.rs"), b"fn main() {}\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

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
    let first_invocation = parse_trigger_since_lines(
        &fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap(),
    );

    fs::write(paths.root.join("nested/updated.rs"), b"fn updated() {}\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "nested/updated.rs").await;
    wait_for_file_contains(&paths.base.join("trigger-output.txt"), "since_set=true");
    let all_invocations = parse_trigger_since_lines(
        &fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap(),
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
    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": normalize_trigger_response(trigger_create),
            "first_invocation": first_invocation,
            "all_invocations": all_invocations,
            "trigger_delete": normalize_trigger_delete_response(trigger_delete),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_registration_validation_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "trigger-registration-validation-{}",
        implementation.name()
    ));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let not_enough_arguments = normalize_error_contains(
        request_json(&client, vec![json!("trigger"), json!(watch_root.clone())]).await,
        "not enough arguments",
    );
    let missing_command = normalize_error_contains(
        request_json(
            &client,
            vec![json!("trigger"), json!(watch_root.clone()), json!("oink")],
        )
        .await,
        "no command was specified",
    );
    let missing_command_after_separator = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!("oink"),
                json!("--"),
            ],
        )
        .await,
        "no command was specified",
    );
    let malformed_legacy_command = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!("oink"),
                json!("--"),
                json!(123),
            ],
        )
        .await,
        "failed to parse query: rule @ position 4 is not a string value",
    );
    let invalid_name_number = normalize_error_contains(
        request_json(
            &client,
            vec![json!("trigger"), json!(watch_root.clone()), json!(123)],
        )
        .await,
        "invalid or missing name",
    );
    let invalid_name_array = normalize_error_contains(
        request_json(
            &client,
            vec![json!("trigger"), json!(watch_root.clone()), json!([])],
        )
        .await,
        "invalid or missing name",
    );
    let invalid_name_in_object = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": 123}),
            ],
        )
        .await,
        "invalid or missing name",
    );
    let missing_command_array = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink"}),
            ],
        )
        .await,
        "invalid command array",
    );
    let empty_command_array = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": []}),
            ],
        )
        .await,
        "invalid command array",
    );
    let invalid_stdin_string = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stdin": "lemon"}),
            ],
        )
        .await,
        "invalid stdin value lemon",
    );
    let invalid_stdin_type = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stdin": 13}),
            ],
        )
        .await,
        "invalid value for stdin",
    );
    let invalid_max_files = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "max_files_stdin": -1}),
            ],
        )
        .await,
        "max_files_stdin must be >= 0",
    );
    let invalid_stdout = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stdout": "out"}),
            ],
        )
        .await,
        "stdout: must be prefixed with either > or >>, got out",
    );
    let invalid_stderr = normalize_error_contains(
        request_json(
            &client,
            vec![
                json!("trigger"),
                json!(watch_root.clone()),
                json!({"name": "oink", "command": ["cat"], "stderr": "out"}),
            ],
        )
        .await,
        "stderr: must be prefixed with either > or >>, got out",
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "not_enough_arguments": not_enough_arguments,
            "missing_command": missing_command,
            "missing_command_after_separator": missing_command_after_separator,
            "malformed_legacy_command": malformed_legacy_command,
            "invalid_name_number": invalid_name_number,
            "invalid_name_array": invalid_name_array,
            "invalid_name_in_object": invalid_name_in_object,
            "missing_command_array": missing_command_array,
            "empty_command_array": empty_command_array,
            "invalid_stdin_string": invalid_stdin_string,
            "invalid_stdin_type": invalid_stdin_type,
            "invalid_max_files": invalid_max_files,
            "invalid_stdout": invalid_stdout,
            "invalid_stderr": invalid_stderr,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_auth_drop_privs_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("auth-drop-privs-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(paths.root.join("existing")).unwrap();
    fs::write(paths.root.join("existing/file.txt"), b"hello\n").unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    let alt_root = paths.base.join("alt-root");
    fs::create_dir_all(&alt_root).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch", paths.root.clone()])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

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
    let _ = daemon.child.kill();
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": summarize_absolute_root_watch_response(watch, Some(paths.root.as_path())),
            "drop_privs": normalize_drop_privs(drop_privs),
            "rewatch_existing": summarize_absolute_root_watch_response(
                rewatch_existing,
                Some(paths.root.as_path())
            ),
            "watch_new_root": normalize_error_presence(watch_new_root),
            "watch_del": normalize_error_presence(watch_del),
            "trigger": normalize_error_presence(trigger),
        }),
        &paths,
    )
}

async fn run_trigger_contract_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-contract-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("sub1/sub2")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let chdir_output = paths.base.join("trigger-chdir.txt");
    let chdir_script = write_contract_trigger_script(&paths.base);
    let overflow_output = paths.base.join("trigger-overflow.txt");
    let overflow_script = write_contract_trigger_script(&paths.base);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let chdir_trigger = request_json(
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
    .await;

    fs::write(paths.root.join("sub1/new.txt"), b"hello\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "sub1/new.txt").await;
    wait_for_file_contains(
        &paths.base.join("trigger-chdir.txt"),
        "trigger=contract-env",
    );
    let chdir_probe = parse_trigger_probe_output(&chdir_output);

    let overflow_trigger = request_json(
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
    .await;

    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        fs::write(paths.root.join(name), b"x\n").unwrap();
    }
    wait_for_name_in_query(&client, &watch_root, "d.txt").await;
    wait_for_file_contains(
        &paths.base.join("trigger-overflow.txt"),
        "trigger=contract-overflow",
    );
    let overflow_probe = summarize_trigger_overflow_probe(
        parse_trigger_probe_output(&overflow_output),
        &["a.txt", "b.txt", "c.txt", "d.txt"],
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "chdir_trigger": chdir_trigger,
            "chdir_probe": chdir_probe,
            "overflow_trigger": overflow_trigger,
            "overflow_probe": overflow_probe,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_since_command_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("since-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("changed.txt"), b"before\n").unwrap();
    fs::write(paths.root.join("changed.rs"), b"before\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap();
    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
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

    let since_null_clock = request_json(
        &client,
        vec![
            json!("since"),
            json!(watch_root.clone()),
            json!("c:0:0:0:0"),
        ],
    )
    .await;
    let since_pattern = request_json(
        &client,
        vec![
            json!("since"),
            json!(watch_root.clone()),
            initial_clock_value,
            json!("*.txt"),
        ],
    )
    .await;

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "since_null_clock": since_null_clock,
            "since_pattern": since_pattern,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_since_fresh_instance_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("since-fresh-instance-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));
    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(watch["watch"].as_str().unwrap());

    fs::write(paths.root.join("111"), b"one\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "111").await;

    let initial_query = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"]}),
            ],
        )
        .await,
    );

    let relative_clock_fresh = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": "c:0:1:0:1", "fields": ["name"]}),
            ],
        )
        .await,
    );

    let pid = request_json(&client, vec![json!("get-pid")]).await["pid"]
        .as_i64()
        .expect("get-pid should return pid");
    let old_style_clock_fresh = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": format!("c:{pid}:1"), "fields": ["name"]}),
            ],
        )
        .await,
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

    let replaced_start_time = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": format!("c:0:{}:{}:{}", parts[2], parts[3], parts[4]),
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let replaced_pid = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": format!("c:{}:1:{}:{}", parts[1], parts[3], parts[4]),
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let replaced_root_number_empty = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": format!("c:{}:{}:0:{}", parts[1], parts[2], parts[4]),
                    "fields": ["name"],
                    "empty_on_fresh_instance": true,
                }),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("222"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "222").await;

    let non_fresh_empty = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": clock.clone(),
                    "fields": ["name"],
                    "empty_on_fresh_instance": true,
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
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

    let deleted_omitted = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": "c:0:1:0:1",
                    "fields": ["name"],
                    "sync_timeout": 60000,
                }),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "initial_query": initial_query,
            "relative_clock_fresh": relative_clock_fresh,
            "old_style_clock_fresh": old_style_clock_fresh,
            "replaced_start_time": replaced_start_time,
            "replaced_pid": replaced_pid,
            "replaced_root_number_empty": replaced_root_number_empty,
            "non_fresh_empty": non_fresh_empty,
            "deleted_omitted": deleted_omitted,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_named_cursor_contract_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("named-cursor-contract-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(watch["watch"].as_str().unwrap());

    let initial_fresh_cursor = normalize_name_new_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("one"), b"one\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "one").await;
    let first_touch = normalize_name_new_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            ],
        )
        .await,
    );

    let unchanged = normalize_name_new_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("one"), b"one-again\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "one").await;
    let second_touch = normalize_name_new_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": "n:testCursor", "fields": ["name", "new"]}),
            ],
        )
        .await,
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
    let fresh_cursor_omits_deleted = normalize_name_new_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": "n:testCursor2", "fields": ["name", "new", "exists"]}),
            ],
        )
        .await,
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
    let deleted_after_cursor = normalize_name_new_exists_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": "n:testCursor2", "fields": ["name", "new", "exists"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "initial_fresh_cursor": initial_fresh_cursor,
            "first_touch": first_touch,
            "unchanged": unchanged,
            "second_touch": second_touch,
            "fresh_cursor_omits_deleted": fresh_cursor_omits_deleted,
            "deleted_after_cursor": deleted_after_cursor,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_recrawl_warning_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-recrawl-warning-{}", implementation.name()));
    let suppressed_root = paths.base.join("suppressed-root");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&suppressed_root).unwrap();
    fs::write(paths.root.join("111"), b"one\n").unwrap();
    fs::write(
        suppressed_root.join(".watchmanconfig"),
        br#"{"suppress_recrawl_warnings": true}"#,
    )
    .unwrap();
    fs::write(suppressed_root.join("111"), b"one\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(watch["watch"].as_str().unwrap());
    let initial = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({"fields": ["name"]}),
        ],
    )
    .await;
    let clock = initial["clock"].clone();

    fs::remove_file(paths.root.join("111")).unwrap();
    let debug_recrawl = request_json(
        &client,
        vec![json!("debug-recrawl"), json!(watch_root.clone())],
    )
    .await;
    fs::write(paths.root.join("222"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "222").await;
    let recrawl_query = normalize_recrawl_warning_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": clock, "fields": ["name"]}),
            ],
        )
        .await,
    );

    let suppressed_watch = request_json(
        &client,
        vec![json!("watch"), json!(suppressed_root.clone())],
    )
    .await;
    let suppressed_watch_root = PathBuf::from(suppressed_watch["watch"].as_str().unwrap());
    let suppressed_initial = request_json(
        &client,
        vec![
            json!("query"),
            json!(suppressed_watch_root.clone()),
            json!({"fields": ["name"]}),
        ],
    )
    .await;
    let suppressed_clock = suppressed_initial["clock"].clone();

    fs::remove_file(suppressed_root.join("111")).unwrap();
    let suppressed_debug_recrawl = request_json(
        &client,
        vec![json!("debug-recrawl"), json!(suppressed_watch_root.clone())],
    )
    .await;
    fs::write(suppressed_root.join("222"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &suppressed_watch_root, "222").await;
    let suppressed_query = normalize_recrawl_warning_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(suppressed_watch_root.clone()),
                json!({"since": suppressed_clock, "fields": ["name"]}),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "initial_query": normalize_recrawl_warning_query(initial),
            "debug_recrawl": debug_recrawl,
            "recrawl_query": recrawl_query,
            "suppressed_watch": suppressed_watch,
            "suppressed_initial_query": normalize_recrawl_warning_query(suppressed_initial),
            "suppressed_debug_recrawl": suppressed_debug_recrawl,
            "suppressed_query": suppressed_query,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_force_recrawl_recovery_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("force-recrawl-recovery-{}", implementation.name()));
    let burst_dir = paths.root.join("foo");
    fs::create_dir_all(&burst_dir).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
    let watch_root = PathBuf::from(
        watch["watch"]
            .as_str()
            .expect("watch response should contain watch path"),
    );

    let initial_query = normalize_named_file_listing(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await,
    );

    #[cfg(unix)]
    unsafe {
        libc::kill(daemon.child.id() as i32, libc::SIGSTOP);
    }

    let file_count = 20_000usize;
    let mut expected_names = Vec::with_capacity(file_count + 1);
    expected_names.push("foo".to_string());
    for i in 0..file_count {
        let relative = format!("foo/{i}");
        fs::write(paths.root.join(&relative), i.to_string()).unwrap();
        expected_names.push(relative);
    }

    #[cfg(unix)]
    unsafe {
        libc::kill(daemon.child.id() as i32, libc::SIGCONT);
    }

    wait_for_query_shape(
        &client,
        &watch_root,
        json!({"fields": ["name"], "sync_timeout": 60000}),
        |value| query_matches_expected_names(value, &expected_names),
    )
    .await;

    let after_resume_query = summarize_expected_named_listing(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await,
        &expected_names,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "initial_query": initial_query,
            "after_resume_query": after_resume_query,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_request_id_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("request-id-{}", implementation.name()));
    let mergebase_main = "1111111111111111111111111111111111111111";
    let log_request_id = "f13bd3bc02c27afe2413932c6fa6c4942b0574b3";
    let scm_request_id = "4c05a798ea1acc7c97b75e61fec5f640d90f8209";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();
    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["tracked.txt"]);
    touch_fake_hg_dirstate(&paths.root, "initial");

    let fake_hg = write_fake_hg_script(&paths.base);
    let fake_hg_dir = fake_hg.parent().expect("fake hg should have a parent");
    let inherited_path = std::env::var_os("PATH")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let path_env = if inherited_path.is_empty() {
        PathBuf::from(fake_hg_dir)
    } else {
        PathBuf::from(format!("{}:{inherited_path}", fake_hg_dir.display()))
    };
    let envs = [
        ("PATH", path_env.as_path()),
        ("EDEN_HG_BINARY", fake_hg.as_path()),
    ];

    let mut daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &envs,
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let log_level = request_json(&client, vec![json!("log-level"), json!("debug")]).await;
    let log_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({"fields": ["name"], "since": "c:0:0", "request_id": log_request_id}),
        ],
    )
    .await;

    let scm_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "request_id": scm_request_id,
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": {"scm": {"mergebase-with": "main"}},
            }),
        ],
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

    let _shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "log_level": log_level,
            "log_query": normalize_name_query(log_query),
            "scm_query": normalize_name_query(scm_query),
            "hg_request_id_seen": fs::read_to_string(&hg_request_ids)
                .map(|contents| contents.contains(scm_request_id))
                .unwrap_or(false),
            "invalid_request_id": json!({
                "has_error": invalid_request_id.get("error").is_some(),
                "error_mentions_request_id": invalid_request_id
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|error| error.contains("'request_id' must be a string")),
            }),
        }),
        &paths,
    )
}

async fn run_query_debug_cookie_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-debug-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap();
    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(watch_project["watch"].as_str().unwrap());

    let query_default = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({"fields": ["name"]}),
        ],
    )
    .await;
    let query_sync_disabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({"fields": ["name"], "sync_timeout": 0}),
        ],
    )
    .await;

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "query_default": query_default,
            "query_sync_disabled": query_sync_disabled,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_git_always_include_directories_scope_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("git-always-include-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();

    init_git_repo(&paths.root);
    git_run(&paths.root, &["checkout", "-b", "feature"]);
    fs::create_dir_all(paths.root.join("adir")).unwrap();
    fs::write(paths.root.join("adir/file"), b"changed\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "add nested file"]);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let watch_project = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.to_str().unwrap(),
        ],
    );
    let watch_root = watch_project["watch"]
        .as_str()
        .expect("watch-project response should contain watch path");

    let response = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "response": response,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_cli_request_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("cli-request-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        b"{\"test-key\":\"test-value\"}\n",
    )
    .unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();
    let missing_sock = paths.base.join("missing.sock");

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let watch_project = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.join("nested").to_str().unwrap(),
        ],
    );

    let get_config = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-config",
            paths.root.to_str().unwrap(),
        ],
    );

    let no_pretty_output = run_cli_raw_request(
        implementation.bin(),
        &[
            "--no-pretty",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-sockname",
        ],
    );

    let server_encoding_json = run_cli_bser_request(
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
    );

    let server_encoding_bser_v2 = run_cli_json_request(
        implementation.bin(),
        &[
            "--server-encoding",
            "bser-v2",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-sockname",
        ],
    );

    let bser_stdin_request = serde_bser::ser::serialize(Vec::new(), vec![json!("get-sockname")])
        .expect("BSER stdin request should serialize");
    let json_command_bser_stdin = run_cli_bser_stdin_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        &bser_stdin_request,
    );

    let json_command = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["get-sockname"]"#,
    );

    let no_spawn = run_cli_bser_request(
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
    );

    let no_spawn_client_mode_query = run_cli_json_command(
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
    );

    let no_local = run_cli_json_command_failure(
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
    );

    let bser_v1 = run_cli_request_failure(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--output-encoding",
            "bser-v1",
            "get-sockname",
        ],
    );

    let bser_alias = run_cli_bser_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--output-encoding",
            "bser",
            "get-sockname",
        ],
        true,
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
    std::thread::sleep(Duration::from_millis(250));
    let persistent_running_before_shutdown = persistent
        .try_wait()
        .expect("persistent request wait should succeed")
        .is_none();

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    let persistent_output = persistent
        .wait_with_output()
        .expect("persistent CLI request should finish after shutdown");
    let persistent_output = json!({
        "status": persistent_output.status.code(),
        "stdout": serde_json::from_slice::<serde_json::Value>(&persistent_output.stdout)
            .expect("persistent CLI output should decode as JSON"),
    });
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "get_config": get_config,
            "no_pretty_output": no_pretty_output,
            "server_encoding_json": server_encoding_json,
            "server_encoding_bser_v2": server_encoding_bser_v2,
            "json_command_bser_stdin": json_command_bser_stdin,
            "json_command": json_command,
            "no_spawn": no_spawn,
            "no_spawn_client_mode_query": no_spawn_client_mode_query,
            "no_local": no_local,
            "bser_v1": bser_v1,
            "bser_alias": bser_alias,
            "persistent_running_before_shutdown": persistent_running_before_shutdown,
            "persistent_output": persistent_output,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_json_command_stdin_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("json-command-stdin-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let sockname = paths.sock.to_str().unwrap();
    let args = ["-j", "--sockname", sockname];

    let json_no_newline = summarize_sockname_response(run_cli_json_command(
        implementation.bin(),
        &args,
        br#"["get-sockname"]"#,
    ));

    let json_with_newline = summarize_sockname_response(run_cli_json_command(
        implementation.bin(),
        &args,
        b"[\"get-sockname\"]\n",
    ));

    let json_pretty = summarize_sockname_response(run_cli_json_command(
        implementation.bin(),
        &args,
        b"[\n\"get-sockname\"\n]\n",
    ));

    let bser_stdin_request = serde_bser::ser::serialize(Vec::new(), vec![json!("get-sockname")])
        .expect("BSER stdin request should serialize");
    let bser_input = summarize_bser_sockname_response(run_cli_bser_stdin_command(
        implementation.bin(),
        &args,
        &bser_stdin_request,
    ));

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &["--sockname", sockname, "shutdown-server"],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "json_no_newline": json_no_newline,
            "json_with_newline": json_with_newline,
            "json_pretty": json_pretty,
            "bser_input": bser_input,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_cli_autospawn_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("cli-autospawn-{}", implementation.name()));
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
    let pidfile = fs::read_to_string(&paths.pid).expect("pidfile should be readable");

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );

    normalize_snapshot(
        json!({
            "get_sockname": get_sockname,
            "pidfile": pidfile,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_short_alias_cli_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("short-alias-cli-{}", implementation.name()));

    let mut daemon = spawn_daemon_with_args(
        &implementation,
        &paths,
        implementation.short_alias_daemon_args(&paths),
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let get_sockname = run_cli_json_request(
        implementation.bin(),
        &["-U", paths.sock.to_str().unwrap(), "get-sockname"],
    );

    let json_command = run_cli_json_command(
        implementation.bin(),
        &["-j", "-U", paths.sock.to_str().unwrap()],
        br#"["get-sockname"]"#,
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &["-U", paths.sock.to_str().unwrap(), "shutdown-server"],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "get_sockname": get_sockname,
            "json_command": json_command,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

fn run_version_flag_scenario(bin: &Path) -> serde_json::Value {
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

fn run_unknown_command_cli_scenario(bin: &Path) -> serde_json::Value {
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
    fs::create_dir_all(&paths.root).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch = request_json(&client, vec![json!("watch"), json!(paths.root.clone())]).await;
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

    let before_clock_relative = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({"since": before_clock, "relative_root": "subdir", "fields": ["name"]}),
            ],
        )
        .await,
    );

    fs::write(paths.root.join("b"), b"b\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "b").await;
    let outside_relative_root = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": before_clock_relative["clock"].clone(),
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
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
                .is_some_and(|files| files.is_empty())
        },
    )
    .await;
    let subdir_touch_no_delta = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": outside_relative_root["clock"].clone(),
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    fs::create_dir_all(paths.root.join("subdir/dir2")).unwrap();
    fs::write(paths.root.join("subdir/dir2/bar"), b"bar\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "subdir/dir2/bar").await;
    let inside_relative_root = normalize_name_query(
        request_json(
            &client,
            vec![
                json!("query"),
                json!(watch_root.clone()),
                json!({
                    "since": subdir_touch_no_delta["clock"].clone(),
                    "relative_root": "subdir",
                    "fields": ["name"],
                }),
            ],
        )
        .await,
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch": watch,
            "before_clock_relative": before_clock_relative,
            "outside_relative_root": outside_relative_root,
            "subdir_touch_no_delta": subdir_touch_no_delta,
            "inside_relative_root": inside_relative_root,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_daemon_lifecycle_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("daemon-lifecycle-{}", implementation.name()));
    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);
    wait_for_file(&paths.pid);

    let pidfile = fs::read_to_string(&paths.pid).expect("pidfile should be readable");

    let suppressed =
        wait_for_socket_json_response(&paths.sock, br#"["log","debug","startup-suppressed"]"#);
    let log_after_suppressed = fs::read_to_string(&paths.log).unwrap_or_default();
    let set_level = wait_for_socket_json_response(&paths.sock, br#"["log-level","debug"]"#);
    let enabled =
        wait_for_socket_json_response(&paths.sock, br#"["log","debug","enabled-after-update"]"#);

    let get_pid = run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "get-pid"],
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
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "startup_status": 0,
            "pidfile": pidfile,
            "startup_log_suppressed_response": suppressed,
            "startup_log_suppressed_absent": !log_after_suppressed.contains("startup-suppressed"),
            "runtime_log_level_response": set_level,
            "runtime_log_enabled_response": enabled,
            "get_pid": get_pid,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_inetd_lifecycle_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("inetd-lifecycle-{}", implementation.name()));
    prepare_socket_parent(&paths);
    let runtime_dir = paths
        .sock
        .parent()
        .expect("socket path should have a parent")
        .to_path_buf();

    let listener = UnixListener::bind(&paths.sock).unwrap();
    fs::set_permissions(&paths.sock, fs::Permissions::from_mode(0o600))
        .expect("inherited listener should be owner-only");
    let stdin_fd = unsafe { libc::dup(listener.as_raw_fd()) };
    assert!(stdin_fd >= 0, "dup should succeed for inetd listener");
    let stdin_file = unsafe { fs::File::from_raw_fd(stdin_fd) };

    let child = Command::new(implementation.bin())
        .args(implementation.inetd_daemon_args(&paths))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .stdin(Stdio::from(stdin_file))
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
    wait_for_daemon_ready(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();
    let get_sockname = socket_json_request(&mut stream, &mut read_buffer, br#"["get-sockname"]"#);
    drop(stream);
    let shutdown = wait_for_socket_json_response(&paths.sock, br#"["shutdown-server"]"#);
    daemon.wait(Duration::from_secs(5));

    let socket_exists_after_shutdown = paths.sock.exists();

    let _ = fs::remove_file(&paths.sock);
    let _ = fs::remove_dir_all(&runtime_dir);

    normalize_snapshot(
        json!({
            "get_sockname": get_sockname,
            "shutdown_server": shutdown,
            "socket_exists_after_shutdown": socket_exists_after_shutdown,
        }),
        &paths,
    )
}

async fn run_no_save_state_restart_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("no-save-state-restart-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut first_args = implementation.daemon_args(&paths);
    first_args.push("--no-save-state".to_string());
    let mut daemon = spawn_daemon_with_args(&implementation, &paths, first_args);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = request_json(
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
    .await;

    let first_shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    let statefile_absent_after_first_shutdown = !paths.state.exists();

    let mut restarted = spawn_daemon(&implementation, &paths);
    wait_for_daemon_ready(&mut restarted, &paths.sock);

    let restarted_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} restarted client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list_after_restart = request_json(&restarted_client, vec![json!("watch-list")]).await;
    let rewatch = request_json(
        &restarted_client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let trigger_list_after_rewatch = request_json(
        &restarted_client,
        vec![json!("trigger-list"), json!(watch_root)],
    )
    .await;

    let second_shutdown = request_json(&restarted_client, vec![json!("shutdown-server")]).await;
    drop(restarted_client);
    restarted.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "first_shutdown": first_shutdown,
            "statefile_absent_after_first_shutdown": statefile_absent_after_first_shutdown,
            "watch_list_after_restart": watch_list_after_restart,
            "rewatch": rewatch,
            "trigger_list_after_rewatch": trigger_list_after_rewatch,
            "second_shutdown": second_shutdown,
        }),
        &paths,
    )
}

async fn run_watch_del_no_save_state_persistence_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "watch-del-no-save-state-persistence-{}",
        implementation.name()
    ));
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut seeded = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut seeded, &paths.sock);

    let seeded_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} seeded client connect failed: {err}",
                implementation.name()
            )
        });

    let initial_watch_project = request_json(
        &seeded_client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        initial_watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
    let initial_trigger_create = request_json(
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
    .await;
    let initial_shutdown = request_json(&seeded_client, vec![json!("shutdown-server")]).await;
    drop(seeded_client);
    seeded.wait(Duration::from_secs(5));

    let mut no_save_state_args = implementation.daemon_args(&paths);
    no_save_state_args.push("--no-save-state".to_string());
    let mut transient = spawn_daemon_with_args(&implementation, &paths, no_save_state_args);
    wait_for_daemon_ready(&mut transient, &paths.sock);

    let transient_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} transient client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list_before_delete = request_json(&transient_client, vec![json!("watch-list")]).await;
    let trigger_list_before_delete = request_json(
        &transient_client,
        vec![json!("trigger-list"), json!(watch_root.clone())],
    )
    .await;
    let watch_del = request_json(
        &transient_client,
        vec![json!("watch-del"), json!(watch_root.clone())],
    )
    .await;
    let watch_list_after_delete = request_json(&transient_client, vec![json!("watch-list")]).await;
    let transient_shutdown = request_json(&transient_client, vec![json!("shutdown-server")]).await;
    drop(transient_client);
    transient.wait(Duration::from_secs(5));

    let mut restarted = spawn_daemon(&implementation, &paths);
    wait_for_daemon_ready(&mut restarted, &paths.sock);

    let restarted_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} restarted client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list_after_restart = request_json(&restarted_client, vec![json!("watch-list")]).await;
    let trigger_list_after_restart = request_json(
        &restarted_client,
        vec![json!("trigger-list"), json!(watch_root)],
    )
    .await;
    let final_shutdown = request_json(&restarted_client, vec![json!("shutdown-server")]).await;
    drop(restarted_client);
    restarted.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "initial_watch_project": initial_watch_project,
            "initial_trigger_create": initial_trigger_create,
            "initial_shutdown": initial_shutdown,
            "watch_list_before_delete": watch_list_before_delete,
            "trigger_list_before_delete": trigger_list_before_delete,
            "watch_del": watch_del,
            "watch_list_after_delete": watch_list_after_delete,
            "transient_shutdown": transient_shutdown,
            "watch_list_after_restart": watch_list_after_restart,
            "trigger_list_after_restart": trigger_list_after_restart,
            "final_shutdown": final_shutdown,
        }),
        &paths,
    )
}

async fn run_watch_del_all_no_save_state_persistence_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "watch-del-all-no-save-state-persistence-{}",
        implementation.name()
    ));
    let other_root = paths.base.join("other-root");
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::create_dir_all(other_root.join("lib")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(other_root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut seeded = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut seeded, &paths.sock);

    let seeded_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} seeded client connect failed: {err}",
                implementation.name()
            )
        });

    let initial_watch_project = request_json(
        &seeded_client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        initial_watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
    let other_watch_project = request_json(
        &seeded_client,
        vec![json!("watch-project"), json!(other_root.clone())],
    )
    .await;
    let other_watch_root = PathBuf::from(
        other_watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let first_trigger_create = request_json(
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
    .await;
    let second_trigger_create = request_json(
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
    .await;
    let initial_shutdown = request_json(&seeded_client, vec![json!("shutdown-server")]).await;
    drop(seeded_client);
    seeded.wait(Duration::from_secs(5));

    let mut no_save_state_args = implementation.daemon_args(&paths);
    no_save_state_args.push("--no-save-state".to_string());
    let mut transient = spawn_daemon_with_args(&implementation, &paths, no_save_state_args);
    wait_for_daemon_ready(&mut transient, &paths.sock);

    let transient_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} transient client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list_before_delete = request_json(&transient_client, vec![json!("watch-list")]).await;
    let watch_del_all = request_json(&transient_client, vec![json!("watch-del-all")]).await;
    let watch_list_after_delete = request_json(&transient_client, vec![json!("watch-list")]).await;
    let transient_shutdown = request_json(&transient_client, vec![json!("shutdown-server")]).await;
    drop(transient_client);
    transient.wait(Duration::from_secs(5));

    let mut restarted = spawn_daemon(&implementation, &paths);
    wait_for_daemon_ready(&mut restarted, &paths.sock);

    let restarted_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} restarted client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list_after_restart = request_json(&restarted_client, vec![json!("watch-list")]).await;
    let trigger_list_after_restart = request_json(
        &restarted_client,
        vec![json!("trigger-list"), json!(watch_root)],
    )
    .await;
    let other_trigger_list_after_restart = request_json(
        &restarted_client,
        vec![json!("trigger-list"), json!(other_watch_root)],
    )
    .await;
    let final_shutdown = request_json(&restarted_client, vec![json!("shutdown-server")]).await;
    drop(restarted_client);
    restarted.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "initial_watch_project": initial_watch_project,
            "other_watch_project": other_watch_project,
            "first_trigger_create": first_trigger_create,
            "second_trigger_create": second_trigger_create,
            "initial_shutdown": initial_shutdown,
            "watch_list_before_delete": watch_list_before_delete,
            "watch_del_all": watch_del_all,
            "watch_list_after_delete": watch_list_after_delete,
            "transient_shutdown": transient_shutdown,
            "watch_list_after_restart": watch_list_after_restart,
            "trigger_list_after_restart": trigger_list_after_restart,
            "other_trigger_list_after_restart": other_trigger_list_after_restart,
            "final_shutdown": final_shutdown,
        }),
        &paths,
    )
}

async fn run_error_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("error-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let unknown_command = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["unknown-command"]"#,
    );

    let required_capability = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["version", {"required": ["cmd-unknown-capability"]}]"#,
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

    let malformed_query = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name", "unknown_field"]}}]"#,
            paths.root.display()
        )
        .as_bytes(),
    );

    let unwatched_root = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"]}}]"#,
            paths.root.join("nested").display()
        )
        .as_bytes(),
    );

    let malformed_bser_v1 =
        run_socket_bser_command(&paths.sock, &[0, 1, 0x05, 1, 0, 0, 0, 0xff], true);

    let malformed_bser_v2 =
        run_socket_bser_command(&paths.sock, &[0, 2, 0, 0, 0, 0, 0x03, 1, 0xff], false);

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "unknown_command": unknown_command,
            "required_capability": required_capability,
            "malformed_query": malformed_query,
            "unwatched_root": unwatched_root,
            "malformed_bser_v1": malformed_bser_v1,
            "malformed_bser_v2": malformed_bser_v2,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_scm_saved_state_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("scm-saved-state-{}", implementation.name()));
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

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let watch_project = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.to_str().unwrap(),
        ],
    );
    let watch_root = watch_project["watch"].as_str().unwrap().to_string();

    let scm_query = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"], "since": {{"scm": {{"mergebase-with": "main"}}}}}}]"#,
            watch_root
        )
        .as_bytes(),
    );

    let always_include_directories_git = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    fs::write(paths.root.join("working.txt"), b"working\n").unwrap();
    let fat_clock_followup = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "since": scm_query["clock"].clone(),
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    git_run(&paths.root, &["checkout", "-f", "feature1"]);
    let fat_clock_mergebase_change = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "since": fat_clock_followup["clock"].clone(),
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    let saved_state_hit = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );
    let saved_state_hit_omit_changed_files = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let deleted_generator = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"], "path": ["unmatched"], "since": {{"scm": {{"mergebase-with": "main"}}}}}}]"#,
            watch_root
        )
        .as_bytes(),
    );

    let saved_state_miss = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"], "expression": ["name", "base.txt", "wholename"], "since": {{"scm": {{"mergebase-with": "main", "saved-state": {{"storage": "local", "config": {{"project": "missing", "local-storage-path": "{}"}}}}}}}}}}]"#,
            watch_root,
            storage.display()
        )
        .as_bytes(),
    );

    let fail_if_no_saved_state = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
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
        ]))
        .unwrap()
        .as_slice(),
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "scm_query": scm_query,
            "always_include_directories_git": always_include_directories_git,
            "fat_clock_followup": fat_clock_followup,
            "fat_clock_mergebase_change": fat_clock_mergebase_change,
            "saved_state_hit": saved_state_hit,
            "saved_state_hit_omit_changed_files": saved_state_hit_omit_changed_files,
            "deleted_generator": deleted_generator,
            "saved_state_miss": saved_state_miss,
            "fail_if_no_saved_state": fail_if_no_saved_state,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_hg_scm_query_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("hg-scm-query-{}", implementation.name()));
    let mergebase_main = "1111111111111111111111111111111111111111";
    let mergebase_rebased = "2222222222222222222222222222222222222222";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    fs::create_dir_all(paths.root.join("a/b/c")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("a/b/c/f1"), b"f1\n").unwrap();

    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["a/b/c/f1"]);
    touch_fake_hg_dirstate(&paths.root, "initial");

    let fake_hg = write_fake_hg_script(&paths.base);
    let fake_hg_dir = fake_hg.parent().expect("fake hg should have a parent");
    let inherited_path = std::env::var_os("PATH")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let path_env = if inherited_path.is_empty() {
        PathBuf::from(fake_hg_dir)
    } else {
        PathBuf::from(format!("{}:{inherited_path}", fake_hg_dir.display()))
    };
    let envs = [
        ("PATH", path_env.as_path()),
        ("EDEN_HG_BINARY", fake_hg.as_path()),
    ];

    let mut daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &envs,
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let scm_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": {"scm": {"mergebase-with": "main"}},
            }),
        ],
    )
    .await;

    let always_include_directories_hg = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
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
        ],
    )
    .await;

    fs::write(paths.root.join("working.txt"), b"working\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "working.txt").await;
    let fat_clock_followup = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": scm_query["clock"].clone(),
            }),
        ],
    )
    .await;

    write_fake_hg_mergebase(&paths.root, "main", mergebase_rebased);
    write_fake_hg_changed_files(&paths.root, mergebase_rebased, &["rebased.txt"]);
    fs::write(paths.root.join("rebased.txt"), b"rebased\n").unwrap();
    touch_fake_hg_dirstate(&paths.root, "rebased");
    wait_for_name_in_query(&client, &watch_root, "rebased.txt").await;
    let fat_clock_mergebase_change = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".hg"], ["dirname", ".hg"]]],
                "since": fat_clock_followup["clock"].clone(),
            }),
        ],
    )
    .await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "scm_query": scm_query,
            "always_include_directories_hg": always_include_directories_hg,
            "fat_clock_followup": fat_clock_followup,
            "fat_clock_mergebase_change": fat_clock_mergebase_change,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_hg_scm_subscription_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("hg-scm-subscription-{}", implementation.name()));
    let mergebase_main = "3333333333333333333333333333333333333333";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("changed.txt"), b"changed\n").unwrap();

    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["changed.txt"]);
    touch_fake_hg_dirstate(&paths.root, "initial-subscription");

    let fake_hg = write_fake_hg_script(&paths.base);
    let fake_hg_dir = fake_hg.parent().expect("fake hg should have a parent");
    let inherited_path = std::env::var_os("PATH")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let path_env = if inherited_path.is_empty() {
        PathBuf::from(fake_hg_dir)
    } else {
        PathBuf::from(format!("{}:{inherited_path}", fake_hg_dir.display()))
    };
    let envs = [
        ("PATH", path_env.as_path()),
        ("EDEN_HG_BINARY", fake_hg.as_path()),
    ];

    let mut daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &envs,
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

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

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    drop(stream);
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "subscribe_ack": summarize_scm_subscription_response(subscribe_ack),
            "initial_event": summarize_scm_subscription_response(initial_event),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_hg_scm_state_notification_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("hg-scm-state-{}", implementation.name()));
    let mergebase_main = "5555555555555555555555555555555555555555";

    fs::create_dir_all(paths.root.join(".hg/watchman-shim")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("changed.txt"), b"changed\n").unwrap();

    write_fake_hg_mergebase(&paths.root, "main", mergebase_main);
    write_fake_hg_changed_files(&paths.root, mergebase_main, &["changed.txt"]);
    touch_fake_hg_dirstate(&paths.root, "state-notification");

    let fake_hg = write_fake_hg_script(&paths.base);
    let fake_hg_dir = fake_hg.parent().expect("fake hg should have a parent");
    let inherited_path = std::env::var_os("PATH")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let path_env = if inherited_path.is_empty() {
        PathBuf::from(fake_hg_dir)
    } else {
        PathBuf::from(format!("{}:{inherited_path}", fake_hg_dir.display()))
    };
    let envs = [
        ("PATH", path_env.as_path()),
        ("EDEN_HG_BINARY", fake_hg.as_path()),
    ];

    let mut daemon = spawn_daemon_with_env(
        &implementation,
        &paths,
        implementation.daemon_args(&paths),
        &envs,
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let owner = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} owner connect failed: {err}", implementation.name()));

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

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

    let shutdown = request_json(&owner, vec![json!("shutdown-server")]).await;
    drop(owner);
    drop(stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "subscribe_ack": summarize_scm_subscription_response(subscribe_ack),
            "initial_event": summarize_scm_subscription_response(initial_event),
            "state_enter": normalize_state_transition_response(state_enter, "state-enter"),
            "state_enter_event": summarize_scm_state_event(state_enter_event),
            "state_leave": normalize_state_transition_response(state_leave, "state-leave"),
            "state_leave_event": summarize_scm_state_event(state_leave_event),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_disconnect_cleanup_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-disconnect-{}",
        implementation.name()
    ));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":2}"#,
    )
    .unwrap();
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();

    let (sub, _setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();

    let before_disconnect = request_json(&client, vec![json!("watch-list")]).await;

    let idle_keeper = StdUnixStream::connect(&paths.sock)
        .unwrap_or_else(|err| panic!("{} idle keeper failed: {err}", implementation.name()));

    drop(sub);
    drop(client);

    std::thread::sleep(Duration::from_secs(3));
    let after_disconnect = run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
    );

    drop(idle_keeper);

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "before_disconnect": before_disconnect,
            "after_disconnect": after_disconnect,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_recrawl_warning_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-recrawl-warning-{}",
        implementation.name()
    ));
    fs::create_dir_all(paths.root.join("a")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("a/lemon.txt"), b"lemon\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let mut stream = connect_json_socket(&paths.sock);
    let mut read_buffer = Vec::new();

    let watch_project = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["watch-project", paths.root.clone()])).unwrap(),
    );
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let subscribe = normalize_subscription_name(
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
    );
    let initial_event = normalize_subscription_name(
        read_next_json_matching(&mut stream, &mut read_buffer, |value| {
            value
                .get("unilateral")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        }),
        "recrawl_sub",
    );

    let debug_recrawl = socket_json_request(
        &mut stream,
        &mut read_buffer,
        &serde_json::to_vec(&json!(["debug-recrawl", watch_root.clone()])).unwrap(),
    );

    fs::write(paths.root.join("a/after-recrawl.txt"), b"after\n").unwrap();
    let warning_event = normalize_subscription_warning_event(normalize_subscription_name(
        read_next_json_matching(&mut stream, &mut read_buffer, |value| {
            value
                .get("unilateral")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
                && value.get("warning").is_some()
        }),
        "recrawl_sub",
    ));

    fs::write(paths.root.join("a/still-alive.txt"), b"alive\n").unwrap();
    let followup_event = normalize_subscription_warning_event(normalize_subscription_name(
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
    ));

    let shutdown = socket_json_request(&mut stream, &mut read_buffer, br#"["shutdown-server"]"#);
    drop(stream);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "subscribe": subscribe,
            "initial_event": initial_event,
            "debug_recrawl": debug_recrawl,
            "warning_event": warning_event,
            "followup_event": followup_event,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_restart_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-restart-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = request_json(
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
    .await;

    let first_shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    let mut restarted = spawn_daemon(&implementation, &paths);
    wait_for_daemon_ready(&mut restarted, &paths.sock);

    let restarted_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} restarted client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list = request_json(&restarted_client, vec![json!("watch-list")]).await;
    let trigger_list = request_json(
        &restarted_client,
        vec![json!("trigger-list"), json!(watch_root.clone())],
    )
    .await;

    fs::write(paths.root.join("src/after-restart.txt"), b"after\n").unwrap();
    wait_for_name_in_query(&restarted_client, &watch_root, "src/after-restart.txt").await;
    wait_for_file_contains(
        &paths.base.join("trigger-output.txt"),
        "src/after-restart.txt",
    );
    let trigger_output = fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap();

    let second_shutdown = request_json(&restarted_client, vec![json!("shutdown-server")]).await;
    drop(restarted_client);
    restarted.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "first_shutdown": first_shutdown,
            "watch_list_after_restart": watch_list,
            "trigger_list_after_restart": trigger_list,
            "trigger_output": trigger_output,
            "second_shutdown": second_shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_del_persistence_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "trigger-del-persistence-{}",
        implementation.name()
    ));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = normalize_trigger_response(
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
    );

    let trigger_list_before_delete = normalize_trigger_list_subset(
        request_json(
            &client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    let trigger_delete = normalize_trigger_delete_response(
        request_json(
            &client,
            vec![
                json!("trigger-del"),
                json!(watch_root.clone()),
                json!("persisted-trigger"),
            ],
        )
        .await,
    );

    let trigger_list_after_delete = normalize_trigger_list_subset(
        request_json(
            &client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    let first_shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    let mut restarted = spawn_daemon(&implementation, &paths);
    wait_for_daemon_ready(&mut restarted, &paths.sock);

    let restarted_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} restarted client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list_after_restart = request_json(&restarted_client, vec![json!("watch-list")]).await;
    let trigger_list_after_restart = normalize_trigger_list_subset(
        request_json(
            &restarted_client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    let second_shutdown = request_json(&restarted_client, vec![json!("shutdown-server")]).await;
    drop(restarted_client);
    restarted.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "trigger_list_before_delete": trigger_list_before_delete,
            "trigger_delete": trigger_delete,
            "trigger_list_after_delete": trigger_list_after_delete,
            "first_shutdown": first_shutdown,
            "watch_list_after_restart": watch_list_after_restart,
            "trigger_list_after_restart": trigger_list_after_restart,
            "second_shutdown": second_shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_recrawl_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-recrawl-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("existing.c"), b"int existing;\n").unwrap();

    let legacy_output = paths.base.join("legacy-trigger-output.txt");
    let extended_output = paths.base.join("extended-trigger-output.txt");
    let legacy_script = write_trigger_script(&paths.base, &legacy_output);
    let extended_script = write_trigger_script(&paths.base, &extended_output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let legacy_trigger = normalize_trigger_response(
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
    );

    let extended_trigger = normalize_trigger_response(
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
    );

    let trigger_list_before_recrawl = normalize_trigger_list_subset(
        request_json(
            &client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    let debug_recrawl = request_json(
        &client,
        vec![json!("debug-recrawl"), json!(watch_root.clone())],
    )
    .await;

    let trigger_list_after_recrawl = normalize_trigger_list_subset(
        request_json(
            &client,
            vec![json!("trigger-list"), json!(watch_root.clone())],
        )
        .await,
    );

    let after_recrawl = paths.root.join("after-recrawl.c");
    fs::write(&after_recrawl, b"int after_recrawl;\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "after-recrawl.c").await;
    wait_for_file_contains(&extended_output, "after-recrawl.c");

    let extended_trigger_output = summarize_trigger_recording(
        &fs::read_to_string(&extended_output).unwrap(),
        &["existing.c", "after-recrawl.c"],
    );

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "legacy_trigger": legacy_trigger,
            "extended_trigger": extended_trigger,
            "trigger_list_before_recrawl": trigger_list_before_recrawl,
            "debug_recrawl": debug_recrawl,
            "trigger_list_after_recrawl": trigger_list_after_recrawl,
            "extended_trigger_output": extended_trigger_output,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_overlap_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-overlap-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let output = paths.base.join("trigger-overlap.txt");
    let script = write_sleepy_trigger_script(&paths.base, &output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = request_json(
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
    .await;

    fs::write(paths.root.join("src/one.txt"), b"one\n").unwrap();
    wait_for_file_contains(&paths.base.join("trigger-overlap.txt"), "start");

    fs::write(paths.root.join("src/two.txt"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/two.txt").await;
    wait_for_file_contains(&paths.base.join("trigger-overlap.txt"), "end");
    std::thread::sleep(Duration::from_secs(2));

    let trigger_output = fs::read_to_string(paths.base.join("trigger-overlap.txt")).unwrap();

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "trigger_output": trigger_output,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

fn spawn_daemon(implementation: &Implementation, paths: &ScenarioPaths) -> ChildGuard {
    spawn_daemon_with_args(implementation, paths, implementation.daemon_args(paths))
}

fn spawn_daemon_with_env(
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

fn spawn_daemon_with_args(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    args: Vec<String>,
) -> ChildGuard {
    begin_parity_trace(implementation, paths);
    prepare_socket_parent(paths);
    let child = Command::new(implementation.bin())
        .args(args)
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

fn prepare_socket_parent(paths: &ScenarioPaths) {
    let parent = paths
        .sock
        .parent()
        .expect("socket path should have a parent");
    fs::create_dir_all(parent).expect("socket parent should be creatable");
    let mut permissions = fs::metadata(parent)
        .expect("socket parent should be readable")
        .permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(parent, permissions).expect("socket parent permissions should be settable");

    // Rust only mutates an existing explicit socket parent when it carries
    // its owner-only runtime marker. The marker is inert to the C++ oracle,
    // so both implementations still receive the same listener location.
    let marker = parent.join(".watchman-runtime");
    fs::write(&marker, b"").expect("runtime marker should be creatable");
    let mut permissions = fs::metadata(&marker)
        .expect("runtime marker should be readable")
        .permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(marker, permissions)
        .expect("runtime marker permissions should be settable");
}

fn run_cli_json_request(bin: &Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI request {:?} failed to launch: {err}", args));
    record_parity_trace(
        "cli.json_request.wire",
        json!({"args": args}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        output.status.success(),
        "CLI request {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("CLI JSON decode failed for {:?}: {err}", args));
    record_parity_trace("cli.json_request", json!({"args": args}), value.clone());
    value
}

fn run_cli_json_request_in_dir(bin: &Path, args: &[&str], cwd: &Path) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|err| {
            panic!(
                "CLI request {:?} in {} failed to launch: {err}",
                args,
                cwd.display()
            )
        });
    record_parity_trace(
        "cli.json_request_in_dir.wire",
        json!({"args": args, "cwd": cwd.display().to_string()}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        output.status.success(),
        "CLI request {:?} in {} failed: stdout={:?} stderr={:?}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "CLI JSON decode failed for {:?} in {}: {err}",
            args,
            cwd.display()
        )
    });
    record_parity_trace(
        "cli.json_request_in_dir",
        json!({"args": args, "cwd": cwd.display().to_string()}),
        value.clone(),
    );
    value
}

fn run_cli_raw_request(bin: &Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI raw request {:?} failed to launch: {err}", args));
    record_parity_trace(
        "cli.raw_request.wire",
        json!({"args": args}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        output.status.success(),
        "CLI raw request {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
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
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("CLI json-command {:?} failed to launch: {err}", args));

    child
        .stdin
        .take()
        .expect("stdin pipe should exist")
        .write_all(stdin)
        .expect("json-command stdin write should succeed");
    let output = child
        .wait_with_output()
        .expect("json-command wait_with_output should succeed");
    record_parity_trace(
        "cli.json_command.wire",
        json!({"args": args, "stdin": trace_bytes(stdin)}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        output.status.success(),
        "CLI json-command {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("CLI json-command decode failed for {:?}: {err}", args));
    record_parity_trace(
        "cli.json_command",
        json!({"args": args, "stdin": String::from_utf8_lossy(stdin)}),
        value.clone(),
    );
    value
}

fn run_cli_bser_stdin_command(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("CLI BSER stdin command {:?} failed to launch: {err}", args));

    child
        .stdin
        .take()
        .expect("stdin pipe should exist")
        .write_all(stdin)
        .expect("BSER stdin write should succeed");
    let output = child
        .wait_with_output()
        .expect("BSER stdin command wait_with_output should succeed");
    record_parity_trace(
        "cli.bser_stdin.wire",
        json!({"args": args, "stdin": trace_bytes(stdin)}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        output.status.success(),
        "CLI BSER stdin command {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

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
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("CLI json-command {:?} failed to launch: {err}", args));

    child
        .stdin
        .take()
        .expect("stdin pipe should exist")
        .write_all(stdin)
        .expect("json-command stdin write should succeed");
    let output = child
        .wait_with_output()
        .expect("json-command wait_with_output should succeed");
    record_parity_trace(
        "cli.json_command_failure.wire",
        json!({"args": args, "stdin": trace_bytes(stdin)}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        !output.status.success(),
        "CLI json-command failure {:?} unexpectedly succeeded: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    json!({
        "status": output.status.code(),
        "contains_invalid_encoding": stderr.contains("Invalid encoding 'bser-v1'"),
        "contains_supported_encodings": stderr.contains("json, bser or bser-v2"),
    })
}

fn run_cli_bser_request(bin: &Path, args: &[&str], v1: bool) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI BSER request {:?} failed to launch: {err}", args));
    record_parity_trace(
        "cli.bser_request.wire",
        json!({"args": args, "v1": v1}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        output.status.success(),
        "CLI BSER request {:?} failed: stdout={:?} stderr={:?}",
        args,
        output.stdout,
        String::from_utf8_lossy(&output.stderr),
    );
    let value = if v1 {
        decode_bser_v1_response(&output.stdout)
    } else {
        decode_bser_response(&output.stdout)
            .unwrap_or_else(|err| panic!("CLI BSER decode failed for {:?}: {err}", args))
    };
    record_parity_trace("cli.bser_request", json!({"args": args}), value.clone());
    value
}

fn run_cli_request_failure(bin: &Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI failure request {:?} failed to launch: {err}", args));
    record_parity_trace(
        "cli.failure_request.wire",
        json!({"args": args}),
        json!({
            "status": output.status.code(),
            "stdout": trace_bytes(&output.stdout),
            "stderr": trace_bytes(&output.stderr),
        }),
    );
    assert!(
        !output.status.success(),
        "CLI failure request {:?} unexpectedly succeeded: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    json!({
        "status": output.status.code(),
        "contains_invalid_encoding": stderr.contains("Invalid encoding 'bser-v1'"),
        "contains_supported_encodings": stderr.contains("json, bser or bser-v2"),
    })
}

fn run_socket_bser_command(sock: &Path, request: &[u8], v1: bool) -> serde_json::Value {
    let mut stream =
        StdUnixStream::connect(sock).unwrap_or_else(|err| panic!("socket connect failed: {err}"));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    stream
        .write_all(request)
        .unwrap_or_else(|err| panic!("socket BSER write failed: {err}"));

    match read_bser_frame(&mut stream) {
        Some(response) => {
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
        }
        None => {
            let value = json!({"closed_without_response": true});
            record_parity_trace("socket.bser_request", trace_bytes(request), value.clone());
            value
        }
    }
}

fn wait_for_socket(daemon: &mut ChildGuard, sock: &Path) {
    let deadline = Instant::now() + parity_wait_timeout();
    while Instant::now() < deadline {
        if sock.exists() && StdUnixStream::connect(sock).is_ok() {
            return;
        }
        if let Some(status) = daemon.try_wait() {
            let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
            panic!(
                "{} daemon exited before becoming connectable with status {}. log {}:\n{}",
                daemon.implementation,
                status,
                daemon.log.display(),
                log
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
    panic!(
        "{} daemon did not become connectable on {} within timeout. log {}:\n{}",
        daemon.implementation,
        sock.display(),
        daemon.log.display(),
        log
    );
}

fn wait_for_daemon_ready(daemon: &mut ChildGuard, sock: &Path) {
    let deadline = Instant::now() + parity_wait_timeout();
    while Instant::now() < deadline {
        if let Some(status) = daemon.try_wait() {
            let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
            panic!(
                "{} daemon exited before becoming connectable with status {}. log {}:\n{}",
                daemon.implementation,
                status,
                daemon.log.display(),
                log
            );
        }
        if sock.exists() && StdUnixStream::connect(sock).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
    panic!(
        "{} daemon did not become connectable on {} within timeout. log {}:\n{}",
        daemon.implementation,
        sock.display(),
        daemon.log.display(),
        log
    );
}

fn wait_for_file(path: &Path) {
    wait_for_file_with_timeout(path, parity_wait_timeout());
}

fn wait_for_socket_json_response(path: &Path, request: &[u8]) -> serde_json::Value {
    let deadline = Instant::now() + parity_socket_response_timeout();
    while Instant::now() < deadline {
        if let Ok(mut stream) = StdUnixStream::connect(path) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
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
        std::thread::sleep(Duration::from_millis(25));
    }

    panic!(
        "timed out waiting for socket response on {}",
        path.display()
    );
}

fn connect_json_socket(path: &Path) -> StdUnixStream {
    let mut last_err = None;
    let deadline = Instant::now() + parity_wait_timeout();
    while Instant::now() < deadline {
        match StdUnixStream::connect(path) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                return stream;
            }
            Err(err) => last_err = Some(err),
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    panic!(
        "timed out connecting persistent socket {}: {}",
        path.display(),
        last_err
            .map(|err| err.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    );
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
        if !value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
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

fn wait_for_watch_list(
    bin: &Path,
    sock: &Path,
    predicate: impl Fn(&[serde_json::Value]) -> bool,
    description: &str,
) -> serde_json::Value {
    let deadline = Instant::now() + parity_wait_timeout();
    let mut last = serde_json::Value::Null;
    while Instant::now() < deadline {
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
            return value;
        }
        last = value;
        std::thread::sleep(Duration::from_millis(100));
    }

    panic!(
        "timed out waiting for {description}; last watch-list: {}",
        serde_json::to_string_pretty(&last).unwrap()
    );
}

fn read_next_non_unilateral_json(
    stream: &mut StdUnixStream,
    read_buffer: &mut Vec<u8>,
) -> serde_json::Value {
    read_next_json_matching(stream, read_buffer, |value| {
        !value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    })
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
    try_read_next_json_matching(stream, read_buffer, |value| {
        !value
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    })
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
                .split_last()
                .map(|(_, rest)| rest)
                .unwrap_or_else(|| line.as_slice());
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

fn wait_for_file_with_timeout(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {}", path.display());
}

fn wait_for_daemon_ready_for_path(sock: &Path) {
    let deadline = Instant::now() + parity_wait_timeout();
    while Instant::now() < deadline {
        if sock.exists() && StdUnixStream::connect(sock).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out waiting for {} to become connectable",
        sock.display()
    );
}

async fn request_json(
    client: &watchman::Client,
    request: Vec<serde_json::Value>,
) -> serde_json::Value {
    let request_for_trace = request.clone();
    let response: BserValue = client
        .generic_request(request)
        .await
        .expect("watchman request should succeed");
    let response = decode_parity_response(response);
    record_parity_trace(
        "client.generic_request",
        json!(request_for_trace),
        response.clone(),
    );
    response
}

/// Decodes a socket response for the comparator.
///
/// The pinned upstream oracle carries ordinary text (paths, watcher names,
/// query field names, versions, and errors) as BSER byte strings, while this
/// implementation writes the same values as BSER UTF-8 strings. A byte string
/// whose bytes are valid UTF-8 is therefore the oracle's rendering of text,
/// not a meaningful byte-string value, so project it to text exactly like the
/// JSON and CLI surfaces do. Bytes that are not valid UTF-8 remain tagged, so
/// the comparator still separates real byte strings from text.
fn decode_parity_response(value: BserValue) -> serde_json::Value {
    watchman::protocol_value::from_bser_response(value, true)
}

fn bser_value_to_json(value: BserValue) -> serde_json::Value {
    // Reuse the daemon's conversion so the comparator sees the same distinct
    // representations: a BSER byte string becomes the `$bytes` tag while an
    // ordinary object whose key resembles that tag stays an object. This is
    // deliberately stricter than `decode_parity_response`; the comparator's
    // value-distinction regressions use it directly.
    watchman::protocol_value::from_bser_value(value)
}

async fn wait_for_name_in_query(client: &watchman::Client, root: &Path, wanted: &str) {
    let deadline = Instant::now() + parity_wait_timeout();
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let _ = request_json(client, vec![json!("clock"), json!(root), json!({})]).await;
        let response = request_json(
            client,
            vec![
                json!("query"),
                json!(root),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await;
        last_response = response.clone();
        let files = response["files"].as_array().cloned().unwrap_or_default();
        if files.iter().any(|entry| file_name(entry) == Some(wanted)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    panic!(
        "timed out waiting for {wanted} to appear in query results; last response: {}",
        serde_json::to_string_pretty(&last_response).unwrap()
    );
}

async fn wait_for_query_shape(
    client: &watchman::Client,
    root: &Path,
    query: serde_json::Value,
    predicate: impl Fn(&serde_json::Value) -> bool,
) {
    let deadline = Instant::now() + parity_wait_timeout();
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let response = request_json(client, vec![json!("query"), json!(root), query.clone()]).await;
        last_response = response.clone();
        if predicate(&response) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    panic!(
        "timed out waiting for query predicate; last response: {}",
        serde_json::to_string_pretty(&last_response).unwrap()
    );
}

async fn wait_for_subscription_event(
    sub: &mut watchman::Subscription<NameOnly>,
) -> SubscriptionData<NameOnly> {
    tokio::time::timeout(parity_wait_timeout(), sub.next())
        .await
        .expect("timed out waiting for subscription event")
        .expect("subscription event should decode")
}

async fn try_wait_for_subscription_event(
    sub: &mut watchman::Subscription<NameOnly>,
    timeout: Duration,
) -> Option<SubscriptionData<NameOnly>> {
    match tokio::time::timeout(timeout, sub.next()).await {
        Ok(Ok(event)) => Some(event),
        Ok(Err(err)) => panic!("subscription optional event should decode: {err}"),
        Err(_) => None,
    }
}

async fn wait_for_subscription_file(
    sub: &mut watchman::Subscription<NameOnly>,
    wanted: &str,
) -> serde_json::Value {
    let deadline = Instant::now() + parity_wait_timeout();
    let mut last = None;
    while Instant::now() < deadline {
        match wait_for_subscription_event(sub).await {
            SubscriptionData::FilesChanged(result) => {
                let rendered = render_subscription_result(result);
                last = Some(rendered.clone());
                let files = rendered["files"].as_array().cloned().unwrap_or_default();
                if files.iter().any(|entry| file_name(entry) == Some(wanted)) {
                    return rendered;
                }
            }
            other => last = Some(json!({"unexpected": format!("{other:?}")})),
        }
    }

    panic!(
        "timed out waiting for subscription file {wanted}; last event: {}",
        serde_json::to_string_pretty(&last.unwrap_or(serde_json::Value::Null)).unwrap()
    );
}

fn render_subscription_event(event: SubscriptionData<NameOnly>) -> serde_json::Value {
    match event {
        SubscriptionData::Canceled => json!({"kind": "canceled"}),
        SubscriptionData::FilesChanged(result) => render_subscription_result(result),
        SubscriptionData::StateEnter {
            state_name,
            metadata,
        } => json!({
            "kind": "state-enter",
            "state-enter": state_name,
            "metadata": metadata,
        }),
        SubscriptionData::StateLeave {
            state_name,
            metadata,
        } => json!({
            "kind": "state-leave",
            "state-leave": state_name,
            "metadata": metadata,
        }),
    }
}

fn normalize_subscription_warning_event(value: serde_json::Value) -> serde_json::Value {
    let mut files = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    files.sort_by(|left, right| {
        left.as_str()
            .unwrap_or_default()
            .cmp(right.as_str().unwrap_or_default())
    });
    json!({
        "subscription": value.get("subscription").cloned().unwrap_or(serde_json::Value::Null),
        "unilateral": value.get("unilateral").cloned().unwrap_or(serde_json::Value::Null),
        "is_fresh_instance": value.get("is_fresh_instance").cloned().unwrap_or(serde_json::Value::Null),
        "files": files,
        "has_warning": value.get("warning").is_some(),
        "warning_contains_recrawl": value
            .get("warning")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|warning| warning.contains("Recrawled this watch")),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_subscription_name(
    value: serde_json::Value,
    subscription_name: &str,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(entries) => serde_json::Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key, normalize_subscription_name(value, subscription_name)))
                .collect(),
        ),
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .map(|item| normalize_subscription_name(item, subscription_name))
                .collect(),
        ),
        serde_json::Value::String(text) if text == subscription_name => json!("<subname>"),
        other => other,
    }
}

fn normalize_flush_subscriptions_response(value: serde_json::Value) -> serde_json::Value {
    let mut value = value;
    if let Some(object) = value.as_object_mut() {
        object.remove("clock");
    }
    value
}

fn normalize_state_transition_response(value: serde_json::Value, field: &str) -> serde_json::Value {
    json!({
        field: value.get(field).cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_asserted_states_response(value: serde_json::Value) -> serde_json::Value {
    let states = value
        .get("states")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| match entry {
            serde_json::Value::String(state) => Some(serde_json::Value::String(state)),
            serde_json::Value::Object(object) => object.get("name").cloned(),
            _ => None,
        })
        .collect::<Vec<_>>();

    json!({
        "root": value.get("root").cloned().unwrap_or(serde_json::Value::Null),
        "states": states,
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_unsubscribe_response(value: serde_json::Value) -> serde_json::Value {
    json!({
        "unsubscribe": value.get("unsubscribe").cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_watch_list_response(value: serde_json::Value) -> serde_json::Value {
    let mut roots = value
        .get("roots")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    roots.sort_by(|left, right| {
        left.as_str()
            .unwrap_or_default()
            .cmp(right.as_str().unwrap_or_default())
    });
    json!({
        "roots": roots,
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn summarize_watch_list_membership(
    value: serde_json::Value,
    expected_roots: &[&Path],
) -> serde_json::Value {
    let roots = value
        .get("roots")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "contains_expected_roots": expected_roots.iter().map(|path| {
            let path = path.display().to_string();
            roots.iter().any(|root| root.as_str() == Some(path.as_str()))
        }).collect::<Vec<_>>(),
        "root_count": roots.len(),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_debug_status_counts(value: serde_json::Value) -> serde_json::Value {
    json!({
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "roots": value
            .get("roots")
            .and_then(serde_json::Value::as_array)
            .map(|roots| roots.len())
            .unwrap_or_default(),
        "clients": value
            .get("clients")
            .and_then(serde_json::Value::as_array)
            .map(|clients| clients.len())
            .unwrap_or_default(),
    })
}

fn normalize_debug_show_cursors(value: serde_json::Value) -> serde_json::Value {
    let mut cursor_names = value
        .get("cursors")
        .and_then(serde_json::Value::as_object)
        .map(|cursors| cursors.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    cursor_names.sort();
    json!({
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "cursor_names": cursor_names,
    })
}

fn normalize_debug_get_subscriptions_subset(value: serde_json::Value) -> serde_json::Value {
    let mut subscription_names = value
        .get("subscriptions")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| entry.get("name").cloned())
        .collect::<Vec<_>>();
    subscription_names.sort_by(|left, right| {
        left.as_str()
            .unwrap_or_default()
            .cmp(right.as_str().unwrap_or_default())
    });
    json!({
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "subscription_names": subscription_names,
        "subscription_count": value
            .get("subscriptions")
            .and_then(serde_json::Value::as_array)
            .map(|entries| entries.len())
            .unwrap_or_default(),
    })
}

fn normalize_trigger_response(value: serde_json::Value) -> serde_json::Value {
    json!({
        "triggerid": value.get("triggerid").cloned().unwrap_or(serde_json::Value::Null),
        "disposition": value.get("disposition").cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_trigger_delete_response(value: serde_json::Value) -> serde_json::Value {
    json!({
        "deleted": value.get("deleted").cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "trigger": value.get("trigger").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_trigger_list_subset(value: serde_json::Value) -> serde_json::Value {
    let mut triggers = value
        .get("triggers")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|trigger| {
            json!({
                "name": trigger.get("name").cloned().unwrap_or(serde_json::Value::Null),
                "command": trigger.get("command").cloned().unwrap_or(serde_json::Value::Null),
                "expression": trigger.get("expression").cloned().unwrap_or(serde_json::Value::Null),
                "stdin": trigger.get("stdin").cloned().unwrap_or(serde_json::Value::Null),
                "append_files": trigger.get("append_files").cloned().unwrap_or(serde_json::Value::Null),
                "has_stdout": trigger.get("stdout").is_some(),
                "has_stderr": trigger.get("stderr").is_some(),
                "has_max_files_stdin": trigger.get("max_files_stdin").is_some(),
            })
        })
        .collect::<Vec<_>>();
    triggers.sort_by(|left, right| {
        left.get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .cmp(
                right
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
            )
    });
    json!({
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "triggers": triggers,
    })
}

fn normalize_cache_stats(value: serde_json::Value) -> serde_json::Value {
    json!({
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "cacheHit": value.get("cacheHit").cloned().unwrap_or(serde_json::Value::Null),
        "cacheShare": value.get("cacheShare").cloned().unwrap_or(serde_json::Value::Null),
        "cacheMiss": value.get("cacheMiss").cloned().unwrap_or(serde_json::Value::Null),
        "size": value.get("size").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn summarize_absolute_root_watch_response(
    value: serde_json::Value,
    expected_watch: Option<&Path>,
) -> serde_json::Value {
    let error = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let watch = value.get("watch").and_then(serde_json::Value::as_str);
    json!({
        "has_watch": watch.is_some(),
        "watch_matches_expected": expected_watch.is_none_or(|expected| watch == Some(expected.to_str().unwrap())),
        "has_error": value.get("error").is_some(),
        "error_mentions_absolute": error.contains("must be absolute"),
        "error_mentions_cannot_watch": error.contains("cannot watch"),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_content_sha1hex_query(value: serde_json::Value) -> serde_json::Value {
    let mut files = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            let name = entry
                .get("name")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let hash = entry
                .get("content.sha1hex")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let normalized_hash = match hash {
                serde_json::Value::Null => serde_json::Value::Null,
                serde_json::Value::String(text) => json!(text),
                serde_json::Value::Object(object) => {
                    json!({"has_error": object.get("error").is_some()})
                }
                other => other,
            };
            json!({
                "name": name,
                "content.sha1hex": normalized_hash,
            })
        })
        .collect::<Vec<_>>();
    files.sort_by_key(file_sort_key);
    json!({
        "files": files,
        "is_fresh_instance": value.get("is_fresh_instance").cloned(),
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn normalize_name_query(value: serde_json::Value) -> serde_json::Value {
    let mut files = value["files"].as_array().cloned().unwrap_or_default();
    files.sort_by_key(file_sort_key);
    json!({
        "files": files,
        "is_fresh_instance": value.get("is_fresh_instance").cloned(),
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn summarize_big_file_query(value: serde_json::Value) -> serde_json::Value {
    let file = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .and_then(|files| files.iter().find(|entry| file_name(entry) == Some("big")));
    json!({
        "file_count": value.get("files").and_then(serde_json::Value::as_array).map(|files| files.len()).unwrap_or(0),
        "name": file.and_then(|entry| entry.get("name")).cloned().unwrap_or(serde_json::Value::Null),
        "size": file.and_then(|entry| entry.get("size")).cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn summarize_big_query_response(size: usize, value: serde_json::Value) -> serde_json::Value {
    json!({
        "size": size,
        "file_count": value.get("files").and_then(serde_json::Value::as_array).map(|files| files.len()).unwrap_or(0),
        "has_error": value.get("error").is_some(),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_name_exists_query(value: serde_json::Value) -> serde_json::Value {
    let mut files = value["files"].as_array().cloned().unwrap_or_default();
    files.sort_by_key(file_sort_key);
    json!({
        "files": files,
        "is_fresh_instance": value.get("is_fresh_instance").cloned(),
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn normalize_name_new_exists_query(value: serde_json::Value) -> serde_json::Value {
    let mut files = value["files"].as_array().cloned().unwrap_or_default();
    files.sort_by_key(file_sort_key);
    let files = files
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.get("name").cloned().unwrap_or(serde_json::Value::Null),
                "new": entry.get("new").cloned().unwrap_or(serde_json::Value::Null),
                "exists": entry.get("exists").cloned().unwrap_or(serde_json::Value::Null),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "files": files,
        "is_fresh_instance": value.get("is_fresh_instance").cloned(),
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn normalize_recrawl_warning_query(value: serde_json::Value) -> serde_json::Value {
    let mut files = value["files"].as_array().cloned().unwrap_or_default();
    files.sort_by_key(file_sort_key);
    json!({
        "files": files,
        "is_fresh_instance": value.get("is_fresh_instance").cloned(),
        "has_warning": value.get("warning").is_some(),
        "warning_contains_recrawl": value
            .get("warning")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|warning| warning.contains("Recrawled this watch")),
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn normalize_permission_denied_query(value: serde_json::Value) -> serde_json::Value {
    let mut files = value["files"].as_array().cloned().unwrap_or_default();
    files.sort_by_key(file_sort_key);
    json!({
        "files": files,
        "has_warning": value.get("warning").is_some(),
        "warning_marks_tree_deleted": value
            .get("warning")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|warning| warning.contains("Marking this portion of the tree deleted")),
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn normalize_permission_denied_watch_error(value: serde_json::Value) -> serde_json::Value {
    let error = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    json!({
        "has_error": value.get("error").is_some(),
        "mentions_access_syscall": error.contains("open")
            || error.contains("opendir")
            || error.contains("realpath"),
        "mentions_permission_denied": error.contains("Permission denied")
            || error.contains("permission denied"),
        "version": value.get("version").cloned(),
    })
}

fn normalize_fields_contract_query(
    value: serde_json::Value,
    stat: &std::fs::Metadata,
) -> serde_json::Value {
    let file = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .and_then(|files| files.first())
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let mtime = file.get("mtime").and_then(serde_json::Value::as_i64);
    let mtime_ms = file.get("mtime_ms").and_then(serde_json::Value::as_i64);
    let mtime_us = file.get("mtime_us").and_then(serde_json::Value::as_i64);
    let mtime_ns = file.get("mtime_ns").and_then(serde_json::Value::as_i64);
    let ctime = file.get("ctime").and_then(serde_json::Value::as_i64);
    let ctime_ms = file.get("ctime_ms").and_then(serde_json::Value::as_i64);
    let ctime_us = file.get("ctime_us").and_then(serde_json::Value::as_i64);
    let ctime_ns = file.get("ctime_ns").and_then(serde_json::Value::as_i64);
    let cclock = file
        .get("cclock")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let oclock = file
        .get("oclock")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();

    json!({
        "file_count": value
            .get("files")
            .and_then(serde_json::Value::as_array)
            .map(|files| files.len())
            .unwrap_or_default(),
        "name": file.get("name").cloned().unwrap_or(serde_json::Value::Null),
        "exists": file.get("exists").cloned().unwrap_or(serde_json::Value::Null),
        "new": file.get("new").cloned().unwrap_or(serde_json::Value::Null),
        "size_matches_stat": file.get("size").and_then(serde_json::Value::as_u64) == Some(stat.len()),
        "mode_matches_stat": file.get("mode").and_then(serde_json::Value::as_u64) == Some(stat.mode() as u64),
        "uid_matches_stat": file.get("uid").and_then(serde_json::Value::as_u64) == Some(stat.uid() as u64),
        "gid_matches_stat": file.get("gid").and_then(serde_json::Value::as_u64) == Some(stat.gid() as u64),
        "ino_matches_stat": file.get("ino").and_then(serde_json::Value::as_u64) == Some(stat.ino()),
        "dev_matches_stat": file.get("dev").and_then(serde_json::Value::as_u64) == Some(stat.dev()),
        "nlink_matches_stat": file.get("nlink").and_then(serde_json::Value::as_u64) == Some(stat.nlink()),
        "mtime_matches_stat_seconds": mtime == Some(stat.mtime()),
        "ctime_matches_stat_seconds": ctime == Some(stat.ctime()),
        "mtime_chain_consistent": matches!((mtime, mtime_ms, mtime_us, mtime_ns), (Some(sec), Some(ms), Some(us), Some(ns)) if ms / 1000 == sec && us / 1000 == ms && ns / 1000 == us),
        "ctime_chain_consistent": matches!((ctime, ctime_ms, ctime_us, ctime_ns), (Some(sec), Some(ms), Some(us), Some(ns)) if ms / 1000 == sec && us / 1000 == ms && ns / 1000 == us),
        "mtime_f_is_float": file.get("mtime_f").is_some_and(serde_json::Value::is_number),
        "ctime_f_is_float": file.get("ctime_f").is_some_and(serde_json::Value::is_number),
        "cclock_shape_ok": cclock.starts_with("c:") && cclock.matches(':').count() == 4,
        "oclock_shape_ok": oclock.starts_with("c:") && oclock.matches(':').count() == 4,
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn normalize_type_directory_query(value: serde_json::Value) -> serde_json::Value {
    let mut files = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.get("name").cloned().unwrap_or(serde_json::Value::Null),
                "type": entry.get("type").cloned().unwrap_or(serde_json::Value::Null),
            })
        })
        .collect::<Vec<_>>();
    files.sort_by_key(file_sort_key);
    json!({
        "files": files,
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn normalize_type_expression_error(
    value: serde_json::Value,
    expected_substring: &str,
) -> serde_json::Value {
    let error = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    json!({
        "has_error": value.get("error").is_some(),
        "contains_expected_substring": error.contains(expected_substring),
        "version": value.get("version").cloned(),
    })
}

fn normalize_error_contains(
    value: serde_json::Value,
    expected_substring: &str,
) -> serde_json::Value {
    let error = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    json!({
        "has_error": value.get("error").is_some(),
        "contains_expected_substring": error.contains(expected_substring),
        "version": value.get("version").cloned(),
    })
}

fn normalize_glob_validation_error(
    value: serde_json::Value,
    expected_substring: &str,
) -> serde_json::Value {
    let error = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    json!({
        "has_error": value.get("error").is_some(),
        "contains_expected_substring": error.contains(expected_substring),
        "version": value.get("version").cloned(),
    })
}

fn normalize_named_file_listing(value: serde_json::Value) -> serde_json::Value {
    let mut files = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.get("name").cloned().unwrap_or(serde_json::Value::Null),
            })
        })
        .collect::<Vec<_>>();
    files.sort_by_key(file_sort_key);
    json!({
        "files": files,
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn summarize_expected_named_listing(
    value: serde_json::Value,
    expected_names: &[String],
) -> serde_json::Value {
    let mut actual_names = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| file_name(&entry).map(str::to_owned))
        .collect::<Vec<_>>();
    actual_names.sort();

    let mut expected_names = expected_names.to_vec();
    expected_names.sort();

    json!({
        "file_count": actual_names.len(),
        "matches_expected_names": actual_names == expected_names,
        "has_foo_dir": actual_names.binary_search(&"foo".to_string()).is_ok(),
        "has_first_burst_file": actual_names.binary_search(&"foo/0".to_string()).is_ok(),
        "has_last_burst_file": actual_names.binary_search(&"foo/19999".to_string()).is_ok(),
        "clock": value.get("clock").cloned(),
        "version": value.get("version").cloned(),
    })
}

fn query_matches_expected_names(value: &serde_json::Value, expected_names: &[String]) -> bool {
    let mut actual_names = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| file_name(&entry).map(str::to_owned))
        .collect::<Vec<_>>();
    actual_names.sort();

    let mut expected_names = expected_names.to_vec();
    expected_names.sort();
    actual_names == expected_names
}

fn normalize_root_removed_error(value: serde_json::Value) -> serde_json::Value {
    let error = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    json!({
        "has_error": value.get("error").is_some(),
        "mentions_no_such_file": error.contains("No such file")
            || error.contains("The system cannot find the file specified"),
        "mentions_root_dir_removed": error.contains("root dir was removed"),
        "mentions_unable_to_resolve_root": error.contains("unable to resolve root"),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_single_find_stat_entry(value: serde_json::Value) -> serde_json::Value {
    let entry = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .and_then(|files| files.first())
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    json!({
        "name": entry.get("name").cloned().unwrap_or(serde_json::Value::Null),
        "mtime": entry.get("mtime").cloned().unwrap_or(serde_json::Value::Null),
        "type": entry.get("type").cloned().unwrap_or(serde_json::Value::Null),
        "exists": entry.get("exists").cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_debug_poison_response(value: serde_json::Value) -> serde_json::Value {
    json!({
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "poison": value.get("poison").cloned().unwrap_or(serde_json::Value::Null),
        "poisoned": value.get("poisoned").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_drop_privs(value: serde_json::Value) -> serde_json::Value {
    json!({
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
        "owner": value.get("owner").cloned().unwrap_or(serde_json::Value::Null),
        "has_error": value.get("error").is_some(),
    })
}

fn normalize_error_presence(value: serde_json::Value) -> serde_json::Value {
    json!({
        "has_error": value.get("error").is_some(),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn normalize_error_message(value: serde_json::Value) -> serde_json::Value {
    json!({
        "error": value.get("error").cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn summarize_sockname_response(value: serde_json::Value) -> serde_json::Value {
    json!({
        "has_sockname": value.get("sockname").is_some(),
        "has_unix_domain": value.get("unix_domain").is_some(),
        "sockname_equals_unix_domain": value.get("sockname") == value.get("unix_domain"),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn summarize_bser_sockname_response(value: serde_json::Value) -> serde_json::Value {
    let decoded = value
        .get("decoded")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    json!({
        "uses_v1_framing": value.get("uses_v1_framing").cloned().unwrap_or(serde_json::Value::Null),
        "uses_v2_framing": value.get("uses_v2_framing").cloned().unwrap_or(serde_json::Value::Null),
        "decoded": summarize_sockname_response(decoded),
    })
}

fn summarize_scm_subscription_response(value: serde_json::Value) -> serde_json::Value {
    let files = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| entry.get("name").cloned().or(Some(entry)))
        .collect::<Vec<_>>();
    let mut files = files;
    files.sort_by(|left, right| {
        left.as_str()
            .unwrap_or_default()
            .cmp(right.as_str().unwrap_or_default())
    });

    json!({
        "subscription": value.get("subscription").cloned().unwrap_or(serde_json::Value::Null),
        "subscribe": value.get("subscribe").cloned().unwrap_or(serde_json::Value::Null),
        "is_fresh_instance": value.get("is_fresh_instance").cloned().unwrap_or(serde_json::Value::Null),
        "files": files,
        "clock": summarize_fat_clock(value.get("clock")),
        "since": summarize_fat_clock(value.get("since")),
        "saved-state-info": value.get("saved-state-info").cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn summarize_fat_clock(value: Option<&serde_json::Value>) -> serde_json::Value {
    let Some(value) = value else {
        return serde_json::Value::Null;
    };
    match value {
        serde_json::Value::Object(object) => json!({
            "is_object": true,
            "has_clock": object.get("clock").is_some(),
            "mergebase": object
                .get("scm")
                .and_then(serde_json::Value::as_object)
                .and_then(|scm| scm.get("mergebase"))
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            "mergebase-with": object
                .get("scm")
                .and_then(serde_json::Value::as_object)
                .and_then(|scm| scm.get("mergebase-with"))
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        }),
        serde_json::Value::String(_) => json!({
            "is_object": false,
            "has_clock": false,
            "mergebase": serde_json::Value::Null,
            "mergebase-with": serde_json::Value::Null,
        }),
        other => json!({
            "is_object": false,
            "has_clock": false,
            "mergebase": other,
            "mergebase-with": serde_json::Value::Null,
        }),
    }
}

fn summarize_scm_state_event(value: serde_json::Value) -> serde_json::Value {
    json!({
        "state-enter": value.get("state-enter").cloned().unwrap_or(serde_json::Value::Null),
        "state-leave": value.get("state-leave").cloned().unwrap_or(serde_json::Value::Null),
        "clock": summarize_fat_clock(value.get("clock")),
        "metadata": value.get("metadata").cloned().unwrap_or(serde_json::Value::Null),
        "version": value.get("version").cloned().unwrap_or(serde_json::Value::Null),
    })
}

fn render_subscription_result(result: watchman::pdu::QueryResult<NameOnly>) -> serde_json::Value {
    json!({
        "version": result.version,
        "is_fresh_instance": result.is_fresh_instance,
        "files": result.files.unwrap_or_default().into_iter().map(|file| file.name.display().to_string()).collect::<Vec<_>>(),
        "saved-state-info": result.saved_state_info,
    })
}

fn wait_for_file_contains(path: &Path, wanted: &str) {
    let deadline = Instant::now() + parity_wait_timeout();
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(path) {
            if contents.contains(wanted) {
                return;
            }
            last = contents;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    panic!(
        "timed out waiting for {wanted} in {}. last contents:\n{}",
        path.display(),
        last
    );
}

fn write_trigger_script(dir: &Path, output: &Path) -> PathBuf {
    let script = dir.join("record-trigger.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nout=\"$1\"\nshift\nprintf 'since_set=%s\\n' \"${{WATCHMAN_SINCE+true}}\" >> \"{}\"\nprintf 'args=%s\\n' \"$*\" >> \"{}\"\ncat >> \"{}\"\n",
            output.display(),
            output.display(),
            output.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn write_sleepy_trigger_script(dir: &Path, output: &Path) -> PathBuf {
    let script = dir.join("sleepy-trigger.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nout=\"$1\"\nshift\nprintf 'start args=%s\\n' \"$*\" >> \"{}\"\nsleep 1\nprintf 'end args=%s\\n' \"$*\" >> \"{}\"\n",
            output.display(),
            output.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn write_contract_trigger_script(dir: &Path) -> PathBuf {
    let script = dir.join("contract-trigger.sh");
    fs::write(
        &script,
        "#!/bin/sh\nout=\"$1\"\nshift\nprintf 'cwd=%s\\n' \"$PWD\" >> \"$out\"\nprintf 'root=%s\\n' \"${WATCHMAN_ROOT}\" >> \"$out\"\nprintf 'trigger=%s\\n' \"${WATCHMAN_TRIGGER}\" >> \"$out\"\nprintf 'relative_root=%s\\n' \"${WATCHMAN_RELATIVE_ROOT}\" >> \"$out\"\nprintf 'files_overflow=%s\\n' \"${WATCHMAN_FILES_OVERFLOW}\" >> \"$out\"\nprintf 'args=%s\\n' \"$*\" >> \"$out\"\ncat >> \"$out\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn write_fake_hg_script(dir: &Path) -> PathBuf {
    let script = dir.join("hg");
    fs::write(
        &script,
        "#!/bin/sh\nstate_dir=\"$PWD/.hg/watchman-shim\"\nmkdir -p \"$state_dir\"\nif [ -n \"$HGREQUESTID\" ]; then\n  printf '%s\\n' \"$HGREQUESTID\" >> \"$state_dir/request-ids.log\"\nfi\ncmd=\"\"\nprev=\"\"\nrev=\"\"\nnul=0\nfor arg in \"$@\"; do\n  if [ -n \"$prev\" ]; then\n    case \"$prev\" in\n      -r|--rev) rev=\"$arg\" ;;\n      -T) : ;;\n    esac\n    prev=\"\"\n    continue\n  fi\n  case \"$arg\" in\n    log|status)\n      if [ -z \"$cmd\" ]; then\n        cmd=\"$arg\"\n      fi\n      ;;\n    -r|--rev|-T)\n      prev=\"$arg\"\n      ;;\n    -0)\n      nul=1\n      ;;\n  esac\ndone\ncase \"$cmd\" in\n  log)\n    target=\"$rev\"\n    case \"$target\" in\n      ancestor\\(.,*\\))\n        target=\"${target#ancestor(.,}\"\n        target=\"${target%)}\"\n        target=\"${target# }\"\n        target=\"${target#\\\"}\"\n        target=\"${target%\\\"}\"\n        cat \"$state_dir/mergebase-$target\"\n        ;;\n      *)\n        if [ -f \"$state_dir/rev-$target\" ]; then\n          cat \"$state_dir/rev-$target\"\n        else\n          printf '%s' \"$target\"\n        fi\n        ;;\n    esac\n    ;;\n  status)\n    file=\"$state_dir/changes-$rev.txt\"\n    [ -f \"$file\" ] || exit 0\n    if [ \"$nul\" -eq 1 ]; then\n      while IFS= read -r line || [ -n \"$line\" ]; do\n        printf '%s\\0' \"$line\"\n      done < \"$file\"\n    else\n      cat \"$file\"\n    fi\n    ;;\n  *)\n    echo \"unsupported hg shim invocation: $*\" >&2\n    exit 1\n    ;;\nesac\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn write_fake_hg_mergebase(root: &Path, bookmark: &str, mergebase: &str) {
    fs::create_dir_all(root.join(".hg/watchman-shim")).unwrap();
    fs::write(
        root.join(".hg/watchman-shim")
            .join(format!("mergebase-{bookmark}")),
        mergebase,
    )
    .unwrap();
}

fn write_fake_hg_changed_files(root: &Path, mergebase: &str, paths: &[&str]) {
    fs::create_dir_all(root.join(".hg/watchman-shim")).unwrap();
    let mut contents = paths.join("\n");
    if !contents.is_empty() {
        contents.push('\n');
    }
    fs::write(
        root.join(".hg/watchman-shim")
            .join(format!("changes-{mergebase}.txt")),
        contents,
    )
    .unwrap();
}

fn touch_fake_hg_dirstate(root: &Path, marker: &str) {
    fs::create_dir_all(root.join(".hg")).unwrap();
    fs::write(root.join(".hg/dirstate"), marker).unwrap();
}

fn touch_path(path: &Path) {
    let display = path.display().to_string();
    let path = CString::new(path.as_os_str().as_bytes()).expect("path should not contain NUL");
    let now = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_NOW,
    };
    let times = [now, now];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "failed to touch {display}");
}

fn parse_trigger_probe_output(path: &Path) -> serde_json::Value {
    let contents = fs::read_to_string(path).unwrap_or_else(|err| {
        panic!(
            "failed to read trigger probe output {}: {err}",
            path.display()
        )
    });
    let mut result = serde_json::Map::new();
    let mut payload = None;
    for line in contents.lines() {
        if let Some((key, value)) = line.split_once('=') {
            if matches!(
                key,
                "cwd" | "root" | "trigger" | "relative_root" | "files_overflow" | "args"
            ) {
                result.insert(key.to_string(), json!(value));
                continue;
            }
        }
        if line.trim_start().starts_with('[') {
            payload = Some(serde_json::from_str::<serde_json::Value>(line).unwrap());
        }
    }
    result.insert(
        "payload".to_string(),
        payload.unwrap_or(serde_json::Value::Null),
    );
    serde_json::Value::Object(result)
}

fn summarize_trigger_overflow_probe(
    probe: serde_json::Value,
    expected_names: &[&str],
) -> serde_json::Value {
    let mut probe = probe;
    let Some(object) = probe.as_object_mut() else {
        return probe;
    };
    let payload = object.remove("payload").unwrap_or(serde_json::Value::Null);
    let payload_entries = payload.as_array().cloned().unwrap_or_default();
    let expected_names = expected_names
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    let payload_known_only = payload_entries.iter().all(|entry| {
        entry
            .as_str()
            .is_some_and(|name| expected_names.contains(name))
    });
    object.insert("payload_len".to_string(), json!(payload_entries.len()));
    object.insert("payload_known_only".to_string(), json!(payload_known_only));
    serde_json::Value::Object(object.clone())
}

fn tool_available(program: &str) -> bool {
    scm_command(program, std::env::temp_dir().as_path())
        .arg("--version")
        .output()
        .is_ok()
}

fn init_git_repo(root: &Path) {
    git_run(root, &["init", "-b", "main"]);
    git_run(root, &["config", "user.email", "watchman@example.com"]);
    git_run(root, &["config", "user.name", "Watchman Test"]);
    fs::write(root.join("base.txt"), b"base\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "base"]);
}

fn git_run(cwd: &Path, args: &[&str]) {
    let output = scm_command("git", cwd).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = scm_command("git", cwd).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn scm_command(program: &str, cwd: &Path) -> Command {
    let mut command = if program == "git" {
        Command::new("/usr/bin/git")
    } else {
        Command::new(program)
    };
    command.current_dir(cwd);
    if program == "git" {
        command.env_clear();
        command.env("PATH", "/usr/bin:/bin");
        command.env("HOME", cwd);
        command.env("XDG_CONFIG_HOME", cwd.join(".config"));
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("GIT_PAGER", "cat");
        command.env("GIT_AUTHOR_NAME", "Watchman Test");
        command.env("GIT_AUTHOR_EMAIL", "watchman@example.com");
        command.env("GIT_COMMITTER_NAME", "Watchman Test");
        command.env("GIT_COMMITTER_EMAIL", "watchman@example.com");
        command.env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z");
        command.env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z");
    }
    command
}

fn decode_bser_v1_response(frame: &[u8]) -> serde_json::Value {
    assert!(
        frame.len() >= 2 && frame[..2] == [0, 1],
        "expected BSER v1 header, got: {frame:?}"
    );
    let mut normalized = Vec::with_capacity(frame.len() + 4);
    normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
    normalized.extend_from_slice(&frame[2..]);
    decode_bser_response(&normalized).expect("normalized BSER v1 decode should succeed")
}

fn decode_bser_response(frame: &[u8]) -> Result<serde_json::Value, String> {
    let value: BserValue = serde_bser::from_slice(frame).map_err(|err| err.to_string())?;
    Ok(bser_value_to_json(value))
}

fn read_bser_frame(stream: &mut StdUnixStream) -> Option<Vec<u8>> {
    let mut frame = Vec::new();
    loop {
        let mut byte = [0; 1];
        let read = stream.read(&mut byte).expect("frame read should succeed");
        if read == 0 {
            return if frame.is_empty() {
                None
            } else {
                panic!("daemon closed connection mid-frame");
            };
        }
        frame.push(byte[0]);
        if let Some(expected_len) = bser_frame_len(&frame) {
            while frame.len() < expected_len {
                let mut chunk = vec![0; expected_len - frame.len()];
                let read = stream.read(&mut chunk).expect("frame read should succeed");
                assert!(
                    read > 0,
                    "daemon closed connection before full frame arrived"
                );
                frame.extend_from_slice(&chunk[..read]);
            }
            return Some(frame);
        }
    }
}

fn bser_frame_len(buffer: &[u8]) -> Option<usize> {
    serde_bser::frame::parse_frame_length(buffer)
        .unwrap_or_else(|error| panic!("unexpected BSER frame: {error}"))
}

fn normalize_snapshot(value: serde_json::Value, paths: &ScenarioPaths) -> serde_json::Value {
    install_parity_trace_hook();
    let mut state = NormalizationState::default();
    normalize_value(value, None, paths, &mut state)
}

#[derive(Default)]
struct NormalizationState {
    // These maps are deliberately test-local: they encode comparator identity
    // relations, not a production identity service or public representation.
    clocks: HashMap<String, String>,
    identities: HashMap<(String, IdentityValue), String>,
    identity_counts: HashMap<String, usize>,
}

#[derive(Hash, PartialEq, Eq)]
enum IdentityValue {
    Text(String),
    Bytes(Vec<u8>),
}

fn normalize_value(
    value: serde_json::Value,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
    state: &mut NormalizationState,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(normalized) = normalize_known_path_byte_string(&map, paths) {
                return normalized;
            }
            if let Some(normalized) = normalize_socket_byte_string(&map, parent_key, paths, state) {
                return normalized;
            }
            if let Some(normalized) =
                normalize_implementation_version_byte_string(&map, parent_key, state)
            {
                return normalized;
            }
            let mut normalized = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                let mut child = normalize_value(value, Some(&key), paths, state);
                if key == "capabilities" {
                    normalize_capabilities(&mut child);
                }
                if key == "files" {
                    normalize_files_array(&mut child, parent_key, paths);
                }
                if key == "roots" {
                    sort_string_array(&mut child);
                }
                if key == "triggers" {
                    sort_triggers_array(&mut child);
                }
                normalized.insert(key, child);
            }
            serde_json::Value::Object(normalized)
        }
        serde_json::Value::Array(mut items) => {
            // File result order is not contractual. Establish its stable
            // order before assigning identity markers so a backend's
            // traversal order cannot change the mapping.
            if parent_key == Some("files") {
                items.sort_by_key(file_sort_key);
            }
            serde_json::Value::Array(
                items
                    .into_iter()
                    .map(|item| normalize_value(item, parent_key, paths, state))
                    .collect(),
            )
        }
        serde_json::Value::String(text) => normalize_string(text, parent_key, paths, state),
        serde_json::Value::Number(number) => match parent_key {
            Some("pid") => normalize_numeric_identity(number.to_string(), "pid", state),
            Some(
                "uid" | "gid" | "mode" | "mtime" | "mtime_ms" | "mtime_us" | "mtime_ns" | "ctime"
                | "ctime_ms" | "ctime_us" | "ctime_ns" | "atime" | "atime_ms" | "atime_us"
                | "atime_ns" | "ino" | "dev" | "nlink",
            ) => {
                if number.is_i64() || number.is_u64() {
                    normalize_numeric_identity(number.to_string(), parent_key.unwrap(), state)
                } else {
                    json!("<nonint>")
                }
            }
            Some("mtime_f" | "ctime_f" | "atime_f") => {
                if number.is_f64() {
                    normalize_numeric_identity(number.to_string(), parent_key.unwrap(), state)
                } else {
                    json!("<nonfloat>")
                }
            }
            _ => serde_json::Value::Number(number),
        },
        other => {
            if matches!(parent_key, Some("buildinfo")) {
                json!("<buildinfo>")
            } else {
                other
            }
        }
    }
}

fn normalize_known_path_byte_string(
    object: &serde_json::Map<String, serde_json::Value>,
    paths: &ScenarioPaths,
) -> Option<serde_json::Value> {
    let value = serde_json::Value::Object(object.clone());
    let bytes = watchman::protocol_value::as_byte_string(&value)?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let rewritten = rewrite_known_paths_in_text(text, paths)?;
    Some(watchman::protocol_value::byte_string_value(rewritten))
}

fn normalize_numeric_identity(
    value: String,
    field: &str,
    state: &mut NormalizationState,
) -> serde_json::Value {
    normalize_identity(value, field, state)
}

fn normalize_identity(
    value: String,
    field: &str,
    state: &mut NormalizationState,
) -> serde_json::Value {
    json!(normalize_identity_marker(value, field, state))
}

fn normalize_identity_marker(value: String, field: &str, state: &mut NormalizationState) -> String {
    normalize_identity_value(IdentityValue::Text(value), field, state)
}

fn normalize_byte_identity_marker(
    value: Vec<u8>,
    field: &str,
    state: &mut NormalizationState,
) -> String {
    normalize_identity_value(IdentityValue::Bytes(value), field, state)
}

fn normalize_identity_value(
    value: IdentityValue,
    field: &str,
    state: &mut NormalizationState,
) -> String {
    let key = (field.to_string(), value);
    if let Some(marker) = state.identities.get(&key) {
        return marker.clone();
    }

    let count = state.identity_counts.entry(field.to_string()).or_default();
    let marker = if *count == 0 {
        format!("<{field}>")
    } else {
        format!("<{field}-{}>", *count)
    };
    *count += 1;
    state.identities.insert(key, marker.clone());
    marker
}

fn normalize_socket_byte_string(
    object: &serde_json::Map<String, serde_json::Value>,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
    state: &mut NormalizationState,
) -> Option<serde_json::Value> {
    if parent_key != Some("sockname") {
        return None;
    }

    let value = serde_json::Value::Object(object.clone());
    let bytes = watchman::protocol_value::as_byte_string(&value)?;
    if bytes != paths.sock.as_os_str().as_bytes() {
        return None;
    }

    let marker = normalize_byte_identity_marker(bytes, "sockname", state);
    Some(watchman::protocol_value::byte_string_value(marker))
}

fn normalize_implementation_version_byte_string(
    object: &serde_json::Map<String, serde_json::Value>,
    parent_key: Option<&str>,
    state: &mut NormalizationState,
) -> Option<serde_json::Value> {
    if parent_key != Some("version") {
        return None;
    }

    // This is the typed counterpart of `normalize_string`'s pre-existing
    // `version` identity rule. Only a genuine tagged BSER byte string directly
    // under `version` is normalized; the tag remains, and byte values in every
    // other field retain both their bytes and distinct identity.
    let value = serde_json::Value::Object(object.clone());
    let bytes = watchman::protocol_value::as_byte_string(&value)?;
    let marker = normalize_byte_identity_marker(bytes, "version", state);
    Some(watchman::protocol_value::byte_string_value(marker))
}

fn normalize_string(
    text: String,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
    state: &mut NormalizationState,
) -> serde_json::Value {
    let text = normalize_poison_text(&text).unwrap_or(text);
    if let Some(rewritten) = normalize_trigger_output_probe(&text) {
        return json!(rewritten);
    }
    if matches!(parent_key, Some("error")) {
        if let Some((prefix, suffix)) = text
            .split_once("glob_generator could not resolve ")
            .and_then(|(prefix, rest)| {
                rest.rsplit_once(", check your relative_root parameter!")
                    .map(|(_, suffix)| {
                        (
                            prefix,
                            format!(", check your relative_root parameter!{suffix}"),
                        )
                    })
            })
        {
            return json!(format!(
                "{prefix}glob_generator could not resolve <relative_root>{suffix}"
            ));
        }
    }
    if matches!(parent_key, Some("version")) {
        return json!("<version>");
    }
    if matches!(parent_key, Some("buildinfo")) {
        return json!("<buildinfo>");
    }
    if matches!(parent_key, Some("pidfile")) {
        return json!("<pid>");
    }
    if matches!(parent_key, Some("clock" | "cclock" | "oclock")) {
        let next_clock = state.clocks.len();
        let normalized = state
            .clocks
            .entry(text)
            .or_insert_with(|| format!("<clock-{next_clock}>"));
        return json!(normalized);
    }
    if text.contains("/.watchman-cookie-") {
        if parent_key == Some("cookie_files") {
            return normalize_identity(text, "cookie", state);
        }
        return json!("<cookie>");
    }

    if let Some(rewritten) = rewrite_known_paths_in_text(&text, paths) {
        return json!(rewritten);
    }

    let path = Path::new(&text);
    if paths_match(path, &paths.sock) {
        return json!("<sockname>");
    }
    if paths_match(path, &paths.root) {
        return json!("<root>");
    }
    if let Some(relative) = strip_known_prefix(path, &paths.root) {
        let rendered = if relative.as_os_str().is_empty() {
            "<root>".to_string()
        } else {
            format!("<root>/{}", relative.display())
        };
        return json!(rendered);
    }
    if let Some(relative) = strip_known_prefix(path, &paths.base) {
        let rendered = if relative.as_os_str().is_empty() {
            "<scenario>".to_string()
        } else {
            format!("<scenario>/{}", relative.display())
        };
        return json!(rendered);
    }

    json!(text)
}

fn rewrite_known_paths_in_text(text: &str, paths: &ScenarioPaths) -> Option<String> {
    let replacements = [
        (&paths.sock, "<sockname>"),
        (&paths.root, "<root>"),
        (&paths.base, "<scenario>"),
    ];

    let mut rewritten = text.to_string();
    let mut changed = false;
    for (path, marker) in replacements {
        for candidate in path_renderings(path) {
            if candidate.is_empty() || !rewritten.contains(&candidate) {
                continue;
            }
            rewritten = rewritten.replace(&candidate, marker);
            changed = true;
        }
    }

    changed.then_some(rewritten)
}

fn normalize_trigger_output_probe(text: &str) -> Option<String> {
    let rest = text.strip_prefix("since_set=")?;
    let (_, suffix) = rest.split_once('\n')?;
    Some(format!("since_set=<normalized>\n{suffix}"))
}

fn parse_trigger_since_lines(text: &str) -> serde_json::Value {
    let entries = text
        .lines()
        .filter_map(|line| {
            let value = line.strip_prefix("since_set=")?;
            Some(json!({
                "since_is_set": value == "true",
            }))
        })
        .collect::<Vec<_>>();
    json!(entries)
}

fn summarize_trigger_recording(text: &str, names: &[&str]) -> serde_json::Value {
    json!({
        "contains_names": names
            .iter()
            .map(|name| text.contains(name))
            .collect::<Vec<_>>(),
        "has_args_line": text.lines().any(|line| line.starts_with("args=")),
        "has_json_payload": text.contains("\"name\""),
    })
}

fn normalize_poison_text(text: &str) -> Option<String> {
    let marker = "The triggering condition was at timestamp=";
    let start = text.find(marker)?;
    let value_start = start + marker.len();
    let suffix = &text[value_start..];
    let end = suffix.find(':')?;
    let mut normalized = text.to_string();
    normalized.replace_range(value_start..value_start + end, "<timestamp>");
    Some(normalized)
}

fn path_renderings(path: &Path) -> Vec<String> {
    let mut renderings = Vec::new();
    if let Some(raw) = path.to_str() {
        renderings.push(raw.to_string());
        if let Some(stripped) = raw.strip_prefix("/private") {
            renderings.push(stripped.to_string());
        }
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        let canonical = canonical.to_string_lossy().into_owned();
        renderings.push(canonical.clone());
        if let Some(stripped) = canonical.strip_prefix("/private") {
            renderings.push(stripped.to_string());
        }
    }
    renderings.sort();
    renderings.dedup();
    renderings.sort_by_key(|entry| std::cmp::Reverse(entry.len()));
    renderings
}

fn paths_match(candidate: &Path, expected: &Path) -> bool {
    candidate == expected || canonicalize_path(candidate) == canonicalize_path(expected)
}

fn strip_known_prefix(candidate: &Path, expected: &Path) -> Option<PathBuf> {
    candidate
        .strip_prefix(expected)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| strip_canonical_prefix(candidate, expected))
}

fn strip_canonical_prefix(candidate: &Path, expected: &Path) -> Option<PathBuf> {
    let candidate_text = canonicalize_path(candidate)?;
    let expected_text = canonicalize_path(expected)?;
    let suffix = candidate_text.strip_prefix(&expected_text)?;
    let suffix = suffix.strip_prefix('/').unwrap_or(suffix);
    Some(PathBuf::from(suffix))
}

fn canonicalize_path(path: &Path) -> Option<String> {
    fs::canonicalize(path)
        .ok()
        .map(|canonical| canonical.to_string_lossy().into_owned())
        .or_else(|| {
            path.to_str()
                .map(|text| text.strip_prefix("/private").unwrap_or(text).to_string())
        })
}

fn sort_string_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        left.as_str()
            .unwrap_or_default()
            .cmp(right.as_str().unwrap_or_default())
    });
}

fn normalize_capabilities(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.retain(|item| {
        item.as_str()
            .is_some_and(|capability| SMOKE_CAPABILITIES.contains(&capability))
    });
    sort_string_array(value);
}

fn normalize_files_array(
    value: &mut serde_json::Value,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    if matches!(parent_key, Some("since_null_clock")) {
        for item in items.iter_mut() {
            normalize_since_null_clock_entry(item, paths);
        }
    }
    sort_files_array(value);
}

fn normalize_since_null_clock_entry(value: &mut serde_json::Value, paths: &ScenarioPaths) {
    let Some(entry) = value.as_object_mut() else {
        return;
    };
    let Some(name) = entry.get("name").and_then(serde_json::Value::as_str) else {
        return;
    };
    if paths.root.join(name).is_dir() {
        entry.insert("size".to_string(), json!("<dirsize>"));
    }
}

fn sort_files_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by_key(file_sort_key);
}

fn file_name(value: &serde_json::Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("name").and_then(serde_json::Value::as_str))
}

fn file_sort_key(value: &serde_json::Value) -> Vec<u8> {
    if let Some(text) = file_name(value) {
        return text.as_bytes().to_vec();
    }
    if let Some(bytes) = watchman::protocol_value::as_byte_string(value) {
        return bytes;
    }
    value.get("name").map(file_sort_key).unwrap_or_default()
}

fn sort_triggers_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        left["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["name"].as_str().unwrap_or_default())
    });
}

fn scenario_paths(name: &str) -> ScenarioPaths {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let slug: String = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(12)
        .collect();
    let base = std::env::temp_dir().join(format!("wmps-{}-{}-{}", std::process::id(), slug, id));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let mut permissions = fs::metadata(&base).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&base, permissions).unwrap();
    fs::create_dir_all(base.join("root")).unwrap();
    // Canonicalize to avoid macOS /var vs /private/var aliasing reaching the C++ daemon.
    let base = base.canonicalize().expect("base dir should exist");

    ScenarioPaths {
        root: base.join("root"),
        sock: base.join("runtime").join("s"),
        log: base.join("log"),
        state: base.join("st"),
        pid: base.join("pid"),
        base,
    }
}

#[test]
fn normalize_value_sorts_unordered_surfaces() {
    let paths = scenario_paths("normalize");
    let normalized = normalize_snapshot(
        json!({
            "capabilities": ["cmd-version", "unknown-capability", "bser-v2"],
            "roots": [paths.root.join("b"), paths.root.join("a")],
            "files": [{"name": "z"}, {"name": "a"}],
            "triggers": [{"name": "z"}, {"name": "a"}],
            "sockname": paths.sock,
            "version": "2026.01.01.00",
            "buildinfo": "abcdef123456",
            "pid": 42,
        }),
        &paths,
    );

    assert_eq!(
        normalized,
        json!({
            "capabilities": ["bser-v2", "cmd-version"],
            "roots": ["<root>/a", "<root>/b"],
            "files": [{"name": "a"}, {"name": "z"}],
            "triggers": [{"name": "a"}, {"name": "z"}],
            "sockname": "<sockname>",
            "version": "<version>",
            "buildinfo": "<buildinfo>",
            "pid": "<pid>",
        })
    );
}

#[test]
fn comparator_sorts_byte_string_file_results_without_changing_type_or_multiplicity() {
    let paths = scenario_paths("byte-file-order");
    let first = watchman::protocol_value::byte_string_value(b"a");
    let second = watchman::protocol_value::byte_string_value(b"z");
    let rust = normalize_snapshot(
        json!({"files": [second.clone(), first.clone(), first]}),
        &paths,
    );
    let cpp = normalize_snapshot(
        json!({"files": [watchman::protocol_value::byte_string_value(b"a"), watchman::protocol_value::byte_string_value(b"a"), watchman::protocol_value::byte_string_value(b"z")]}),
        &paths,
    );

    assert_eq!(rust, cpp, "file traversal order is not contractual");
    assert_eq!(rust["files"].as_array().unwrap().len(), 3);
    assert_eq!(
        watchman::protocol_value::as_byte_string(&rust["files"][0]),
        Some(b"a".to_vec()),
        "normalization must retain byte-string file names"
    );
}

#[test]
fn comparator_rejects_wrong_freshness() {
    let paths = scenario_paths("wrong-freshness");
    let rust = normalize_snapshot(json!({"is_fresh_instance": true}), &paths);
    let cpp = normalize_snapshot(json!({"is_fresh_instance": false}), &paths);
    assert_ne!(rust, cpp);
}

#[test]
fn comparator_rejects_wrong_singleton_shape() {
    let paths = scenario_paths("wrong-singleton-shape");
    let rust = normalize_snapshot(json!({"files": [{"name": "one", "size": 1}]}), &paths);
    let cpp = normalize_snapshot(json!({"files": [{"name": "one", "size": [1]}]}), &paths);
    assert_ne!(rust, cpp);
}

#[test]
fn comparator_rejects_omitted_file_and_preserves_duplicates() {
    let paths = scenario_paths("omitted-file");
    let rust = normalize_snapshot(
        json!({"files": [{"name": "same"}, {"name": "same"}, {"name": "gone"}]}),
        &paths,
    );
    let cpp = normalize_snapshot(
        json!({"files": [{"name": "same"}, {"name": "same"}]}),
        &paths,
    );
    assert_ne!(rust, cpp);
    assert_eq!(rust["files"].as_array().unwrap().len(), 3);
}

#[test]
fn comparator_does_not_filter_omitted_files_from_nested_queries() {
    let paths = scenario_paths("nested-omitted-file");
    let rust = normalize_snapshot(
        json!({"initial_query": {"files": [{"name": "without-extension"}]}}),
        &paths,
    );
    let cpp = normalize_snapshot(json!({"initial_query": {"files": []}}), &paths);
    assert_ne!(rust, cpp);
}

#[test]
fn comparator_preserves_ordering_and_missing_value_distinctions() {
    let paths = scenario_paths("comparator-distinction");
    let ordered = normalize_snapshot(json!({"argv": ["second", "first"]}), &paths);
    assert_eq!(ordered["argv"], json!(["second", "first"]));

    let missing = normalize_snapshot(json!({}), &paths);
    let null = normalize_snapshot(json!({"value": null}), &paths);
    assert_ne!(missing, null);
}

#[test]
fn comparator_preserves_stable_error_structure_and_value_types() {
    let paths = scenario_paths("error-structure");
    let structured = normalize_snapshot(
        json!({"error": {"code": "invalid", "message": "bad request"}}),
        &paths,
    );
    let changed_shape = normalize_snapshot(
        json!({"error": {"code": "invalid", "message": "bad request", "details": {}}}),
        &paths,
    );
    let text_error = normalize_snapshot(json!({"error": "bad request"}), &paths);
    assert_ne!(structured, changed_shape);
    assert_ne!(structured, text_error);

    let false_value = normalize_snapshot(json!({"value": false}), &paths);
    let empty_value = normalize_snapshot(json!({"value": []}), &paths);
    assert_ne!(false_value, empty_value);
}

#[test]
fn comparator_preserves_clock_relations() {
    let paths = scenario_paths("clock-relations");
    let repeated = normalize_snapshot(
        json!({"first": {"clock": "c:one"}, "second": {"clock": "c:one"}}),
        &paths,
    );
    let different = normalize_snapshot(
        json!({"first": {"clock": "c:one"}, "second": {"clock": "c:two"}}),
        &paths,
    );
    assert_ne!(repeated, different);

    let other_instance = normalize_snapshot(
        json!({"first": {"clock": "c:other"}, "second": {"clock": "c:other"}}),
        &paths,
    );
    assert_eq!(repeated, other_instance);
}

#[test]
fn comparator_preserves_stable_identity_aliasing() {
    let paths = scenario_paths("identity-aliasing");
    let aliases = normalize_snapshot(
        json!({"files": [{"name": "a", "ino": 7}, {"name": "b", "ino": 7}]}),
        &paths,
    );
    let split_identity = normalize_snapshot(
        json!({"files": [{"name": "a", "ino": 7}, {"name": "b", "ino": 8}]}),
        &paths,
    );
    let aliases_from_other_instance = normalize_snapshot(
        json!({"files": [{"name": "a", "ino": 70}, {"name": "b", "ino": 70}]}),
        &paths,
    );

    assert_ne!(aliases, split_identity);
    assert_eq!(aliases, aliases_from_other_instance);
}

#[test]
fn comparator_preserves_cookie_multiplicity_and_path_bytes() {
    let paths = scenario_paths("cookie-and-path-bytes");
    let cookies = normalize_snapshot(
        json!({
            "cookie_files": [
                "/tmp/.watchman-cookie-a",
                "/tmp/.watchman-cookie-a",
                "/tmp/.watchman-cookie-b",
            ]
        }),
        &paths,
    );
    assert_eq!(
        cookies["cookie_files"],
        json!(["<cookie>", "<cookie>", "<cookie-1>"])
    );

    let path_value = bser_value_to_json(BserValue::ByteString(vec![b'a', b'/', 0, 255].into()));
    let path_bytes = normalize_snapshot(json!({"name": path_value}), &paths);
    assert_eq!(path_bytes["name"], json!({"$bytes": [97, 47, 0, 255]}));
}

#[test]
fn comparator_normalizes_byte_string_socket_identities_without_hiding_other_bytes() {
    let rust_paths = scenario_paths("byte-socket-rust");
    let cpp_paths = scenario_paths("byte-socket-cpp");
    let rust_socket = watchman::protocol_value::byte_string_value(
        rust_paths.sock.as_os_str().as_bytes().to_vec(),
    );
    let cpp_socket =
        watchman::protocol_value::byte_string_value(cpp_paths.sock.as_os_str().as_bytes().to_vec());

    let rust = normalize_snapshot(json!({"sockname": rust_socket}), &rust_paths);
    let cpp = normalize_snapshot(json!({"sockname": cpp_socket}), &cpp_paths);
    let changed = normalize_snapshot(
        json!({"sockname": watchman::protocol_value::byte_string_value(b"/tmp/other.sock")}),
        &rust_paths,
    );

    assert_eq!(
        rust, cpp,
        "per-run temporary socket identities should compare"
    );
    assert!(
        watchman::protocol_value::as_byte_string(&rust["sockname"]).is_some(),
        "normalization must retain the BSER byte-string type"
    );
    assert_ne!(
        rust, changed,
        "meaningful byte-string differences must compare"
    );
}

#[test]
fn comparator_normalizes_byte_string_implementation_versions_without_hiding_other_bytes() {
    let paths = scenario_paths("byte-version");
    let rust = normalize_snapshot(
        json!({
            "version": watchman::protocol_value::byte_string_value(b"0.1.0"),
            "nested": {"version": watchman::protocol_value::byte_string_value(b"0.1.0")},
        }),
        &paths,
    );
    let cpp = normalize_snapshot(
        json!({
            "version": watchman::protocol_value::byte_string_value(b"4.9.0"),
            "nested": {"version": watchman::protocol_value::byte_string_value(b"4.9.0")},
        }),
        &paths,
    );
    let split_version_alias = normalize_snapshot(
        json!({
            "version": watchman::protocol_value::byte_string_value(b"4.9.0"),
            "nested": {"version": watchman::protocol_value::byte_string_value(b"4.9.1")},
        }),
        &paths,
    );

    assert_eq!(rust, cpp, "implementation version values should compare");
    assert_eq!(
        rust["version"], rust["nested"]["version"],
        "repeated implementation versions must retain their aliasing"
    );
    assert!(
        watchman::protocol_value::as_byte_string(&rust["version"]).is_some(),
        "normalization must retain the BSER byte-string type"
    );
    assert_ne!(
        normalize_snapshot(
            json!({
                "version": watchman::protocol_value::byte_string_value(b"0.1.0"),
                "nested": {"version": watchman::protocol_value::byte_string_value(b"0.1.0")},
                "name": watchman::protocol_value::byte_string_value(b"different"),
            }),
            &paths,
        ),
        rust,
        "byte strings outside the implementation-version field must not normalize"
    );
    assert_ne!(
        rust, split_version_alias,
        "distinct version values must not alias"
    );
}

#[test]
fn comparator_preserves_text_byte_object_and_null_distinctions() {
    let paths = scenario_paths("text-byte-object");
    let text = normalize_snapshot(json!({"name": "bad\\xff"}), &paths);
    let bytes = normalize_snapshot(
        json!({"name": bser_value_to_json(BserValue::ByteString(
            vec![b'b', b'a', b'd', 0xff].into()
        ))}),
        &paths,
    );
    let tag_shaped_object = normalize_snapshot(
        json!({"name": bser_value_to_json(BserValue::Object(HashMap::from([(
            "$bytes".to_string(),
            BserValue::Array(vec![
                BserValue::Integer(98),
                BserValue::Integer(97),
                BserValue::Integer(100),
                BserValue::Integer(255),
            ]),
        )])))}),
        &paths,
    );
    let null = normalize_snapshot(json!({"name": null}), &paths);
    let empty = normalize_snapshot(json!({"name": []}), &paths);
    let utf8 = normalize_snapshot(
        json!({"name": bser_value_to_json(BserValue::Utf8String("hello".to_string()))}),
        &paths,
    );
    let valid_byte_string = normalize_snapshot(
        json!({"name": bser_value_to_json(BserValue::ByteString(b"hello".to_vec().into()))}),
        &paths,
    );

    assert_eq!(bytes["name"], json!({"$bytes": [98, 97, 100, 255]}));
    assert_ne!(text, bytes, "text and raw bytes must stay distinct");
    assert_eq!(utf8["name"], json!("hello"));
    assert_eq!(
        valid_byte_string["name"],
        json!({"$bytes": [104, 101, 108, 108, 111]})
    );
    assert_ne!(
        utf8, valid_byte_string,
        "a valid-UTF-8 byte string must not collapse to text"
    );
    assert_ne!(
        bytes, tag_shaped_object,
        "a tagged byte string and an ordinary object must stay distinct"
    );
    assert_ne!(null, empty, "null and an empty array must stay distinct");
    assert_ne!(text, null, "text and null must stay distinct");
}

#[test]
fn first_comparator_failure_retains_operation_and_wire_trace() {
    let paths = scenario_paths("failure-trace");
    begin_parity_trace(
        &Implementation::Rust {
            bin: paths.base.join("rust"),
        },
        &paths,
    );
    record_parity_trace(
        "negative-test-operation",
        json!({"command": "query"}),
        json!({"error": "wrong freshness"}),
    );

    let failure = std::panic::catch_unwind(|| {
        assert_parity_snapshots("negative-trace", &json!({"a": 1}), &json!({"a": 2}));
    })
    .expect_err("deliberately different snapshots should fail");
    let message = panic_payload_message(failure.as_ref());
    assert!(message.contains("negative-test-operation"));
    assert!(message.contains("wire_response"));
}
