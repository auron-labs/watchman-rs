use std::error::Error;
use std::io;

use tokio::io::{AsyncWriteExt, BufReader};
use unison_fsmonitor::logging;
use unison_fsmonitor::protocol::{ProtocolError, ReadLineError, Response, parse, read_line};
use unison_fsmonitor::runtime_backend::RuntimeBackend;
use unison_fsmonitor::{Config, Monitor};

#[tokio::main]
#[expect(clippy::print_stderr, reason = "a fatal error is reported on stderr")]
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

async fn run() -> Result<(), Box<dyn Error>> {
    logging::init();
    let config = Config::from_env()?;
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut partial_line = Vec::new();
    let mut stdout = tokio::io::stdout();
    let mut monitor = Monitor::new(RuntimeBackend::new(config));

    loop {
        tokio::select! {
            line = read_line(&mut stdin, &mut partial_line) => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(ReadLineError::Protocol(error)) => return fail(&mut stdout, error).await,
                    Err(ReadLineError::Io(error)) => return Err(Box::new(error)),
                };
                let responses = match parse(&line) {
                    Ok(command) => monitor.command(command).await,
                    Err(error) => Err(error),
                };
                match responses {
                    Ok(responses) => write_responses(&mut stdout, responses).await?,
                    Err(error) => return fail(&mut stdout, error).await,
                }
            }
            event = monitor.next_event() => {
                let Some(tagged) = event else {
                    return Err("backend event stream stopped".into());
                };
                match monitor.event_tagged(tagged) {
                    Ok(responses) => write_responses(&mut stdout, responses).await?,
                    Err(error) => return fail(&mut stdout, error).await,
                }
            }
        }
    }
    monitor.shutdown().await?;
    Ok(())
}

/// Report a protocol error to the peer, then end the session with it.
async fn fail(stdout: &mut tokio::io::Stdout, error: ProtocolError) -> Result<(), Box<dyn Error>> {
    write_responses(stdout, [Response::Error(error.to_string())]).await?;
    Err(Box::new(error))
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
