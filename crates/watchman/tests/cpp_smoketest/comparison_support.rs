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

fn normalize_name_query(mut value: serde_json::Value) -> serde_json::Value {
    // Query result order is unspecified; every other response distinction matters.
    if let Some(files) = value
        .get_mut("files")
        .and_then(serde_json::Value::as_array_mut)
    {
        files.sort_by_key(file_sort_key);
    }
    value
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
    normalize_name_query(value)
}

fn normalize_name_new_exists_query(value: serde_json::Value) -> serde_json::Value {
    normalize_name_query(value)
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
fn query_summaries_preserve_errors_missing_fields_and_invalid_shapes() {
    let paths = scenario_paths("query-response-distinction");
    for summarize in [
        normalize_name_query,
        normalize_name_exists_query,
        normalize_name_new_exists_query,
    ] {
        let responses = [
            json!({"files": []}),
            json!({}),
            json!({"files": null}),
            json!({"files": false}),
            json!({"files": {}}),
            json!({"files": [], "error": "query failed"}),
            json!({"files": [], "warning": "recrawl required"}),
            json!({"files": [], "is_fresh_instance": false}),
            json!({"files": [], "is_fresh_instance": null}),
            json!({"files": [{"name": "one", "new": false}]}),
            json!({"files": [{"name": "one", "new": false, "exists": null}]}),
        ];
        for (index, response) in responses.iter().enumerate() {
            let actual = normalize_snapshot(summarize(response.clone()), &paths);
            for other in &responses[..index] {
                assert_ne!(actual, normalize_snapshot(summarize(other.clone()), &paths));
            }
        }
        assert_eq!(
            summarize(json!({"files": ["b", "a", "a"]})),
            json!({"files": ["a", "a", "b"]})
        );
    }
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
