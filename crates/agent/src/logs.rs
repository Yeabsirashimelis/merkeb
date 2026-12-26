use crate::client::ServerClient;
use shared::LogLine;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;
use uuid::Uuid;

/// Lines sent to the server in one request.
const BATCH_SIZE: usize = 500;
/// How long lines wait for company before being sent.
const FLUSH_INTERVAL: Duration = Duration::from_millis(400);
/// Lines kept while the server is unreachable. Older ones are dropped.
const MAX_BUFFERED: usize = 20_000;

/// Handle for sending app output to the server. Cheap to clone.
#[derive(Clone)]
pub struct LogSink {
    tx: mpsc::UnboundedSender<LogLine>,
}

impl LogSink {
    /// Create the sink and start the background task that ships lines. The
    /// task ends once every sink is dropped and the queue is empty, so
    /// awaiting the handle at shutdown delivers the last lines.
    pub fn start(client: ServerClient) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let shipper = tokio::spawn(ship(client, rx));
        (Self { tx }, shipper)
    }

    #[cfg(test)]
    pub fn capture() -> (Self, mpsc::UnboundedReceiver<LogLine>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    pub fn send(&self, app_id: Uuid, stream: &str, message: impl Into<String>) {
        let _ = self.tx.send(LogLine {
            app_id,
            stream: stream.to_string(),
            message: message.into(),
        });
    }

    /// A line written by the platform itself rather than by the app.
    pub fn system(&self, app_id: Uuid, message: impl Into<String>) {
        self.send(app_id, "system", message);
    }

    /// Forward every line read from `reader` until it closes.
    pub fn pipe<R>(
        &self,
        app_id: Uuid,
        stream: &'static str,
        reader: R,
    ) -> tokio::task::JoinHandle<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let sink = self.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                match reader.read_until(b'\n', &mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        // Output is not guaranteed to be UTF-8.
                        let line = String::from_utf8_lossy(&buffer);
                        sink.send(app_id, stream, line.trim_end_matches(['\n', '\r']));
                    }
                }
            }
        })
    }
}

/// Batch lines and send them, keeping them queued while the server is down.
async fn ship(client: ServerClient, mut rx: mpsc::UnboundedReceiver<LogLine>) {
    let mut pending: VecDeque<LogLine> = VecDeque::new();
    let mut incoming = Vec::new();

    loop {
        if pending.is_empty() {
            // Nothing queued: sleep until a line arrives.
            match rx.recv().await {
                Some(line) => pending.push_back(line),
                None => return,
            }
            tokio::time::sleep(FLUSH_INTERVAL).await;
        }

        incoming.clear();
        while let Ok(line) = rx.try_recv() {
            incoming.push(line);
        }
        pending.extend(incoming.drain(..));
        while pending.len() > MAX_BUFFERED {
            pending.pop_front();
        }

        let count = pending.len().min(BATCH_SIZE);
        let batch: Vec<LogLine> = pending.iter().take(count).cloned().collect();
        match client.push_logs(&batch).await {
            Ok(()) => {
                pending.drain(..count);
            }
            Err(e) => {
                eprintln!("Could not send logs ({} queued): {e:#}", pending.len());
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}
