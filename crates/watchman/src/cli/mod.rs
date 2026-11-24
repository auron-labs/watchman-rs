//! The client side of the `watchman` binary: the command-line grammar, the
//! request-mode client, and the audit and diagnostic commands.

pub mod args;
pub mod audit;
pub mod diag;
pub mod request;
