use std::sync::OnceLock;

use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;

type ReloadHandle = tracing_subscriber::reload::Handle<EnvFilter, tracing_subscriber::Registry>;

static FILTER: OnceLock<ReloadHandle> = OnceLock::new();

/// Install structured logging on stderr. Protocol stdout remains exclusively
/// owned by the executable's response writer.
pub fn init() {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::WARN.into())
        .from_env_lossy();
    let (filter, handle) = tracing_subscriber::reload::Layer::new(filter);
    let subscriber = tracing_subscriber::registry().with(filter).with(
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(false),
    );
    if tracing::subscriber::set_global_default(subscriber).is_ok() {
        let _ignored = FILTER.set(handle);
    }
}

/// The V1 `DEBUG` command enables helper diagnostics for the remainder of
/// this process. Reload failure only means another embedding subscriber owns
/// filtering; protocol behavior must remain unchanged.
pub fn enable_debug() {
    if let Some(filter) = FILTER.get() {
        let _ignored = filter.reload(EnvFilter::new("unison_fsmonitor=debug"));
    }
}
