use std::env;
use std::path::PathBuf;

use serde_json::{json, Value};
use watchman_client::Connector;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let socket = PathBuf::from(args.next().ok_or("missing socket path")?);
    let root = PathBuf::from(args.next().ok_or("missing root path")?);
    if args.next().is_some() {
        return Err("unexpected arguments".into());
    }

    let client = Connector::new().unix_domain_socket(socket).connect().await?;
    let version: Value = client.generic_request(vec![json!("version")]).await?;
    let watch: Value = client
        .generic_request(vec![json!("watch-project"), json!(root)])
        .await?;
    let watch_root = watch
        .get("watch")
        .and_then(Value::as_str)
        .ok_or("watch-project response lacks watch")?;
    let query: Value = client
        .generic_request(vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"]}),
        ])
        .await?;
    if version.get("version").is_none() || query.get("files").and_then(Value::as_array).is_none() {
        return Err("unexpected Watchman response".into());
    }

    println!("independent Rust Watchman client passed");
    Ok(())
}
