/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Source-control queries: merge base, files changed since a commit, and
//! local saved state.

mod command;
mod query;
mod repo;
mod saved_state;

pub(crate) use query::{
    ScmError, query_requests_scm, resolve_scm_query, scm_initial_since, scm_view_query,
};
