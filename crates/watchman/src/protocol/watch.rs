//! Commands that choose which roots the daemon watches, and `get-config`.

use std::io::{self, ErrorKind};
use std::path::Path;

use serde_json::{Value, json};

use super::request::Request;
use super::{CommandError, CommandResult, ProtocolState, reply};
use crate::config;
use crate::root::RootAdmissionError;
use crate::wire_value::path_value;

fn realpath_not_found(path: &Path) -> CommandError {
    CommandError::root_resolve(
        path,
        format!("realpath({}) -> No such file or directory", path.display()),
    )
}

fn watch_error(path: &Path, err: &io::Error) -> CommandError {
    if err.kind() == ErrorKind::NotFound {
        return realpath_not_found(path);
    }
    if let Some(admission) = RootAdmissionError::from_io(err) {
        return format!("unable to resolve root {}: {admission}", path.display()).into();
    }
    match err.kind() {
        ErrorKind::PermissionDenied => CommandError::root_resolve(
            path,
            format!("opendir({}) -> Permission denied", path.display()),
        ),
        ErrorKind::InvalidData => {
            format!("unable to resolve root {}: {err}", path.display()).into()
        }
        _ => CommandError::root_resolve(path, err),
    }
}

pub(super) fn watch_project_error(path: &Path, err: &io::Error) -> CommandError {
    if err.kind() == ErrorKind::NotFound {
        return realpath_not_found(path);
    }
    if matches!(
        RootAdmissionError::from_io(err),
        Some(RootAdmissionError::RootFilesMissing)
    ) {
        return CommandError::CommandValidation(format!(
            "resolve_projpath:  None of the files listed in global config root_files are present in path `{}` or any of its parent directories.  root_files is defined by ",
            path.display()
        ));
    }
    if err.kind() == ErrorKind::InvalidData {
        return format!("unable to resolve root {}: {err}", path.display()).into();
    }
    CommandError::root_resolve(path, err)
}

fn require_owner_or_watched(
    state: &ProtocolState,
    request: &Request<'_>,
    path: &Path,
) -> Result<(), CommandError> {
    if state.roots.resolve_existing(path).ok().flatten().is_some() {
        return Ok(());
    }
    state.require_owner(request)
}

pub(super) fn watch(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let path = request.root_path()?;
    require_owner_or_watched(state, request, &path)?;

    let root = state
        .roots
        .watch_path(&path)
        .map_err(|err| watch_error(&path, &err))?;
    root.prepare_for_use()
        .map_err(|err| format!("failed to attach watcher backend: {err}"))?;
    state.persist()?;
    let mut response = json!({
        "version": crate::PROTOCOL_VERSION,
        "watch": path_value(root.canonical_path()),
        "watcher": root.watcher(),
    });
    super::query::attach_root_warning(&mut response, &root);
    reply(response)
}

pub(super) fn watch_project(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let path = request.root_path()?;
    require_owner_or_watched(state, request, &path)?;

    let resolution = state
        .roots
        .watch_project_path(&path)
        .map_err(|err| watch_project_error(&path, &err))?;
    resolution
        .root
        .prepare_for_use()
        .map_err(|err| format!("failed to attach watcher backend: {err}"))?;
    state.persist()?;
    let mut response = json!({
        "version": crate::PROTOCOL_VERSION,
        "watch": path_value(resolution.root.canonical_path()),
        "watcher": resolution.root.watcher(),
    });
    if let Some(relative_path) = resolution.relative_path {
        response["relative_path"] = path_value(&relative_path);
    }
    super::query::attach_root_warning(&mut response, &resolution.root);
    reply(response)
}

pub(super) fn watch_list(state: &mut ProtocolState, _request: &Request<'_>) -> CommandResult {
    let roots: Vec<Value> = state
        .roots
        .list_roots()
        .iter()
        .map(|root| path_value(root))
        .collect();
    reply(json!({"version": crate::PROTOCOL_VERSION, "roots": roots}))
}

pub(super) fn watch_del(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let path = request.root_path()?;
    state.require_owner(request)?;

    let not_watched = || CommandError::root_not_watched(request.path().as_deref());
    let unresolvable = |err: io::Error| format!("failed to resolve watch path: {err}");
    state
        .roots
        .resolve_existing(&path)
        .map_err(unresolvable)?
        .ok_or_else(not_watched)?;
    let root = state
        .roots
        .remove(&path)
        .map_err(unresolvable)?
        .ok_or_else(not_watched)?;
    state.retire_root(root.canonical_path(), "watch-del")?;
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "watch-del": true,
        "root": path_value(root.canonical_path()),
    }))
}

pub(super) fn watch_del_all(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    state.require_owner(request)?;
    let roots = state.roots.remove_all();
    for root in &roots {
        state.forget_root(root);
    }
    state.persist()?;
    let roots: Vec<Value> = roots.iter().map(|root| path_value(root)).collect();
    reply(json!({"version": crate::PROTOCOL_VERSION, "roots": roots}))
}

pub(super) fn get_config(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    if request.args.len() != 2 {
        return Err("wrong number of arguments for 'get-config'".into());
    }
    let path = request.root_path()?;
    let failed = |err: io::Error| format!("failed to load config: {err}");
    let config = match state.roots.resolve_existing(&path).map_err(failed)? {
        Some(root) => root.root.local_config_object(),
        None => config::Configuration::for_root(&path)
            .map_err(failed)?
            .local_object(),
    };
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "config": config.unwrap_or_else(|| json!({})),
    }))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use super::{watch_error, watch_project_error};

    #[test]
    fn invalid_root_config_errors_do_not_add_a_root_resolve_wrapper() {
        let error = io::Error::new(
            io::ErrorKind::InvalidData,
            "ignore_vcs must be an array of strings",
        );
        let wire = "unable to resolve root /tmp/root: ignore_vcs must be an array of strings";

        assert_eq!(
            watch_error(Path::new("/tmp/root"), &error).to_string(),
            wire
        );
        assert_eq!(
            watch_project_error(Path::new("/tmp/root"), &error).to_string(),
            wire
        );
    }
}
