use std::io;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use unison_fsmonitor::backend::BackendEvent;
use unison_fsmonitor::logging;
use unison_fsmonitor::protocol::{Response, parse};
use unison_fsmonitor::runtime_backend::RuntimeBackend;
use unison_fsmonitor::{Config, Monitor};

#[tokio::main]
async fn main() {
    let exit_code = match run().await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("unison-fsmonitor: {error}");
            1
        }
    };
    std::process::exit(exit_code);
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    logging::init();
    let config = Config::from_env()?;
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.split(b'\n');
    let mut stdout = tokio::io::stdout();
    let mut monitor = Monitor::new(RuntimeBackend::new(config));

    loop {
        tokio::select! {
            line = lines.next_segment() => {
                let Some(line) = line? else { break };
                let command = match parse(&line) {
                    Ok(command) => command,
                    Err(error) => {
                        write_responses(&mut stdout, [Response::Error(error.to_string())]).await?;
                        return Err(Box::new(error));
                    }
                };
                match monitor.command(command) {
                    Ok(responses) => write_responses(&mut stdout, responses).await?,
                    Err(error) => {
                        write_responses(&mut stdout, [Response::Error(error.to_string())]).await?;
                        return Err(Box::new(error));
                    }
                }
            }
            event = monitor.backend_mut().next_event() => {
                match event {
                    Some(BackendEvent::Failed) => {
                        write_responses(&mut stdout, [Response::Error("backend error".to_owned())]).await?;
                        return Err("runtime backend failure".into());
                    }
                    Some(event) => write_responses(&mut stdout, monitor.event(event)).await?,
                    None => return Err("native notification backend stopped".into()),
                }
            }
        }
    }
    monitor.shutdown()?;
    Ok(())
}

async fn write_responses(
    stdout: &mut tokio::io::Stdout,
    responses: impl IntoIterator<Item = Response>,
) -> io::Result<()> {
    let mut wrote = false;
    for response in responses {
        stdout.write_all(response.encode().as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        wrote = true;
    }
    if wrote {
        stdout.flush().await?;
    }
    Ok(())
}
