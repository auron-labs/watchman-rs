use std::env;
use std::path::PathBuf;

use watchman_client::Connector;
use watchman_client::expr::{Expr, NameTerm};
use watchman_client::prelude::{CanonicalPath, NameOnly, QueryRequestCommon};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let socket = PathBuf::from(args.next().ok_or("missing socket path")?);
    let root = PathBuf::from(args.next().ok_or("missing root path")?);
    if args.next().is_some() {
        return Err("unexpected arguments".into());
    }

    let client = Connector::new()
        .unix_domain_socket(socket)
        .connect()
        .await?;
    let version = client.version().await?;
    let watch = client
        .resolve_root(CanonicalPath::canonicalize(root)?)
        .await?;
    let query = client
        .query::<NameOnly>(
            &watch,
            QueryRequestCommon {
                expression: Some(Expr::Name(NameTerm {
                    paths: vec![PathBuf::from("consumer.txt")],
                    wholename: true,
                })),
                ..QueryRequestCommon::default()
            },
        )
        .await?;
    let files = query.files.ok_or("missing query files")?;
    if version.version.is_empty()
        || !query.is_fresh_instance
        || files.len() != 1
        || files[0].name.as_path() != std::path::Path::new("consumer.txt")
    {
        return Err("unexpected Watchman response".into());
    }

    println!("independent Rust Watchman client passed");
    Ok(())
}
