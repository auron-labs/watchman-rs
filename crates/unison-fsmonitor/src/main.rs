use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use unison_fsmonitor::backend::BackendEvent;
use unison_fsmonitor::logging;
use unison_fsmonitor::protocol::{MAX_LINE_BYTES, ProtocolError, Response, parse};
use unison_fsmonitor::runtime_backend::RuntimeBackend;
use unison_fsmonitor::{Config, Monitor};

#[derive(Debug, thiserror::Error)]
enum InputError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
}

struct LimitedLines<R> {
    reader: R,
    line: Vec<u8>,
}

impl<R> LimitedLines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
        }
    }
}

impl<R: AsyncBufRead + Unpin> LimitedLines<R> {
    async fn next_segment(&mut self) -> Result<Option<Vec<u8>>, InputError> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                return Ok((!self.line.is_empty()).then(|| std::mem::take(&mut self.line)));
            }

            let newline = available.iter().position(|byte| *byte == b'\n');
            let segment_len = newline.unwrap_or(available.len());
            if segment_len > MAX_LINE_BYTES - self.line.len() {
                return Err(ProtocolError::LineTooLong.into());
            }
            self.line.extend_from_slice(&available[..segment_len]);
            let consumed = newline.map_or(available.len(), |index| index + 1);
            self.reader.consume(consumed);

            if newline.is_some() {
                return Ok(Some(std::mem::take(&mut self.line)));
            }
        }
    }
}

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
    let mut lines = LimitedLines::new(stdin);
    let mut stdout = tokio::io::stdout();
    let mut monitor = Monitor::new(RuntimeBackend::new(config));

    loop {
        tokio::select! {
            line = lines.next_segment() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(InputError::Protocol(error)) => {
                        write_responses(&mut stdout, [Response::Error(error.to_string())]).await?;
                        return Err(Box::new(error));
                    }
                    Err(InputError::Io(error)) => return Err(Box::new(error)),
                };
                let command = match parse(&line) {
                    Ok(command) => command,
                    Err(error) => {
                        write_responses(&mut stdout, [Response::Error(error.to_string())]).await?;
                        return Err(Box::new(error));
                    }
                };
                match monitor.command(command).await {
                    Ok(responses) => write_responses(&mut stdout, responses).await?,
                    Err(error) => {
                        write_responses(&mut stdout, [Response::Error(error.to_string())]).await?;
                        return Err(Box::new(error));
                    }
                }
            }
            event = monitor.backend_mut().next_event() => {
                match event {
                    Some(tagged) if matches!(tagged.event, BackendEvent::Failed) => {
                        // A terminal signal from a removed watch is a late
                        // event; drop it instead of killing the helper.
                        if monitor.is_stale(tagged.watch) {
                            continue;
                        }
                        write_responses(&mut stdout, [Response::Error("backend error".to_owned())]).await?;
                        return Err("runtime backend failure".into());
                    }
                    Some(tagged) => write_responses(&mut stdout, monitor.event_tagged(tagged)).await?,
                    None => return Err("native notification backend stopped".into()),
                }
            }
        }
    }
    monitor.shutdown().await?;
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
