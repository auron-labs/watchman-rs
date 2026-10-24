// Expected names and values come from the pinned query registries and
// fieldlist.cpp renderers, indexed in docs/upstream-contract/queries.inventory.json.
const QUERY_MATRIX_FIELDS: &[&str] = &[
    "name",
    "symlink_target",
    "exists",
    "size",
    "mode",
    "uid",
    "gid",
    "atime",
    "atime_ms",
    "atime_us",
    "atime_ns",
    "atime_f",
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
    "new",
    "oclock",
    "cclock",
    "type",
    "content.sha1hex",
];

fn query_matrix_expressions() -> Vec<(&'static str, serde_json::Value, Vec<&'static str>)> {
    let all = vec![
        ".watchmanconfig",
        "empty.bin",
        "nested",
        "nested/other.rs",
        "sample-link",
        "sample.txt",
    ];
    vec![
        (
            "allof",
            json!(["allof", ["type", "f"], ["suffix", "txt"]]),
            vec!["sample.txt"],
        ),
        (
            "anyof",
            json!(["anyof", ["name", "sample.txt"], ["name", "empty.bin"]]),
            vec!["empty.bin", "sample.txt"],
        ),
        (
            "dirname",
            json!(["dirname", "nested"]),
            vec!["nested/other.rs"],
        ),
        ("empty", json!("empty"), vec!["empty.bin"]),
        ("exists", json!("exists"), all.clone()),
        ("false", json!("false"), vec![]),
        (
            "idirname",
            json!(["idirname", "NESTED"]),
            vec!["nested/other.rs"],
        ),
        (
            "imatch",
            json!(["imatch", "SAMPLE.TXT"]),
            vec!["sample.txt"],
        ),
        ("iname", json!(["iname", "SAMPLE.TXT"]), vec!["sample.txt"]),
        (
            "ipcre",
            json!(["ipcre", "^SAMPLE\\.TXT$"]),
            vec!["sample.txt"],
        ),
        ("match", json!(["match", "sample.*"]), vec!["sample.txt"]),
        ("name", json!(["name", "sample.txt"]), vec!["sample.txt"]),
        ("not", json!(["not", "exists"]), vec![]),
        (
            "pcre",
            json!(["pcre", "^sample\\.txt$"]),
            vec!["sample.txt"],
        ),
        ("since", json!(["since", 0, "mtime"]), all.clone()),
        ("size", json!(["size", "eq", 3]), vec!["sample.txt"]),
        ("suffix", json!(["suffix", "txt"]), vec!["sample.txt"]),
        ("true", json!("true"), all),
        ("type", json!(["type", "l"]), vec!["sample-link"]),
    ]
}

#[test]
fn query_matrix_covers_every_pinned_expression_and_field_name() {
    let inventory: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../docs/upstream-contract/queries.inventory.json"
    ))
    .unwrap();
    let expressions = query_matrix_expressions();
    for version in ["modern", "legacy"] {
        for (kind, cases) in [
            (
                "expression",
                expressions
                    .iter()
                    .map(|(name, _, _)| *name)
                    .collect::<Vec<_>>(),
            ),
            ("query-field", QUERY_MATRIX_FIELDS.to_vec()),
        ] {
            let expected = inventory["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|surface| {
                    surface["kind"] == kind
                        && surface["versions"]
                            .as_array()
                            .unwrap()
                            .contains(&json!(version))
                })
                .map(|surface| surface["name"].as_str().unwrap())
                .collect::<HashSet<_>>();
            let actual = cases.iter().copied().collect::<HashSet<_>>();
            assert_eq!(actual.len(), cases.len(), "duplicate {kind} matrix case");
            assert_eq!(
                actual, expected,
                "{version} {kind} inventory has uncovered names"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires the pinned upstream Watchman executable"]
async fn cpp_and_rust_daemons_match_on_query_inventory_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let cpp_bin = std::env::var_os("WATCHMAN_CPP_BIN").expect("oracle was validated");
    assert_cpp_rust_scenario_matches("query inventory", cpp_bin, run_query_inventory_scenario)
        .await;
}

#[tokio::test]
async fn rust_query_inventory_scenario_runs_without_an_oracle() {
    run_query_inventory_scenario(Implementation::Rust {
        bin: PathBuf::from(env!("CARGO_BIN_EXE_watchman")),
    })
    .await;
}

#[expect(
    clippy::cast_precision_loss,
    reason = "upstream renders integer timestamps as doubles"
)]
fn assert_query_matrix_field_values(file: &serde_json::Value, stat: &fs::Metadata) {
    assert_eq!(file["name"], "sample.txt");
    assert_eq!(file["symlink_target"], serde_json::Value::Null);
    assert_eq!(file["type"], "f");
    assert_eq!(file["exists"], true);
    assert_eq!(file["new"], true);
    for (field, expected) in [
        ("size", stat.len()),
        ("mode", u64::from(stat.mode())),
        ("uid", u64::from(stat.uid())),
        ("gid", u64::from(stat.gid())),
        ("ino", stat.ino()),
        ("dev", stat.dev()),
        ("nlink", stat.nlink()),
    ] {
        assert_eq!(
            file[field].as_u64(),
            Some(expected),
            "wrong {field}: {file}"
        );
    }
    for (prefix, seconds, nanos) in [
        ("atime", stat.atime(), stat.atime_nsec()),
        ("mtime", stat.mtime(), stat.mtime_nsec()),
        ("ctime", stat.ctime(), stat.ctime_nsec()),
    ] {
        for (suffix, scale) in [
            ("", 1),
            ("_ms", 1_000),
            ("_us", 1_000_000),
            ("_ns", 1_000_000_000),
        ] {
            let field = format!("{prefix}{suffix}");
            assert_eq!(
                file[&field].as_i64(),
                Some(seconds * scale + nanos * scale / 1_000_000_000),
                "wrong {field}: {file}"
            );
        }
        let field = format!("{prefix}_f");
        assert!(file[&field].is_f64(), "{field} must be a float: {file}");
        assert_eq!(
            file[&field],
            json!(seconds as f64 + nanos as f64 * 1e-9),
            "wrong {field}: {file}"
        );
    }
    for field in ["oclock", "cclock"] {
        let clock = file[field].as_str().unwrap();
        let parts = clock.split(':').collect::<Vec<_>>();
        assert_eq!(parts.len(), 5, "invalid {field}: {clock}");
        assert_eq!(parts[0], "c");
        assert!(parts[1..].iter().all(|part| part.parse::<u64>().is_ok()));
    }
}

async fn run_query_inventory_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-inventory-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}").unwrap();
    fs::write(paths.root.join("sample.txt"), b"abc").unwrap();
    fs::write(paths.root.join("empty.bin"), b"").unwrap();
    fs::write(paths.root.join("nested/other.rs"), b"rust").unwrap();
    symlink("sample.txt", paths.root.join("sample-link")).unwrap();
    // Use nonzero fractional timestamps to catch wrong units and truncation.
    fs::File::open(paths.root.join("sample.txt"))
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_accessed(std::time::UNIX_EPOCH + Duration::new(2_000_000_000, 123_456_789))
                .set_modified(std::time::UNIX_EPOCH + Duration::new(1_600_000_000, 987_654_321)),
        )
        .unwrap();
    let stat = fs::symlink_metadata(paths.root.join("sample.txt")).unwrap();
    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);
    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap();
    let watch = request_json(&client, vec![json!("watch"), json!(paths.root)]).await;
    assert!(watch.get("watch").is_some(), "watch failed: {watch}");
    let mut observations = serde_json::Map::new();
    for (name, expression, expected) in query_matrix_expressions() {
        let response = request_json(
            &client,
            vec![
                json!("query"),
                json!(paths.root),
                json!({"fields": ["name"], "expression": expression}),
            ],
        )
        .await;
        let response = normalize_name_query(response);
        assert_eq!(
            response["files"],
            json!(expected),
            "{name} returned the wrong files: {response}"
        );
        assert!(response.get("error").is_none(), "{name} failed: {response}");
        observations.insert(name.to_string(), response["files"].clone());
    }
    let expression = json!(["name", "sample.txt", "wholename"]);
    let (hash_field, metadata_fields) = QUERY_MATRIX_FIELDS.split_last().unwrap();
    assert_eq!(*hash_field, "content.sha1hex");
    // Check metadata before hashing can advance atime on strictatime hosts.
    let response = request_json(
        &client,
        vec![
            json!("query"),
            json!(paths.root),
            json!({"fields": metadata_fields, "expression": expression}),
        ],
    )
    .await;
    let files = response["files"]
        .as_array()
        .expect("metadata query must succeed");
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert_eq!(file.as_object().unwrap().len(), metadata_fields.len());
    assert_query_matrix_field_values(file, &stat);
    for field in QUERY_MATRIX_FIELDS {
        let expected = if field == hash_field {
            json!("a9993e364706816aba3e25717850c26c9cd0d89d")
        } else {
            file.get(*field)
                .unwrap_or_else(|| panic!("missing selected field: {field}"))
                .clone()
        };
        let response = request_json(
            &client,
            vec![
                json!("query"),
                json!(paths.root),
                json!({"fields": [field], "expression": expression}),
            ],
        )
        .await;
        assert_eq!(
            response["files"],
            json!([expected]),
            "wrong singleton shape or value for {field}: {response}"
        );
    }
    let hash_object = request_json(
        &client,
        vec![
            json!("query"),
            json!(paths.root),
            json!({
                "fields": ["name", hash_field], "expression": expression,
            }),
        ],
    )
    .await;
    assert_eq!(
        hash_object["files"],
        json!([{
            "name": "sample.txt", "content.sha1hex": "a9993e364706816aba3e25717850c26c9cd0d89d",
        }])
    );
    let empty = request_json(
        &client,
        vec![
            json!("query"),
            json!(paths.root),
            json!({"fields": [], "expression": expression}),
        ],
    )
    .await;
    assert_eq!(empty["files"], json!([{}]));
    let defaults = request_json(
        &client,
        vec![
            json!("query"),
            json!(paths.root),
            json!({"expression": expression}),
        ],
    )
    .await;
    assert_eq!(
        defaults["files"],
        json!([{
            "name": "sample.txt", "exists": true, "new": true, "size": 3, "mode": stat.mode(),
        }])
    );
    for fields in [json!(["not-a-field"]), json!([null])] {
        let response = request_json(
            &client,
            vec![json!("query"), json!(paths.root), json!({"fields": fields})],
        )
        .await;
        assert!(
            response["error"].is_string(),
            "invalid fields were accepted: {response}"
        );
    }
    request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(parity_shutdown_timeout());
    json!({"expressions": observations, "checked_fields": QUERY_MATRIX_FIELDS})
}
