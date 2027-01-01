use crate::client::{Rejected, ServerClient};
use crate::launch;
use chrono::{DateTime, TimeZone, Utc};
use shared::LogLine;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;
use uuid::Uuid;

/// Lines sent to the server in one request, and their size together.
const BATCH_LINES: usize = 500;
const BATCH_BYTES: usize = 1024 * 1024;
/// How long lines wait for company before being sent.
const FLUSH_INTERVAL: Duration = Duration::from_millis(400);
/// Lines kept while the server is unreachable. Older ones are dropped.
const MAX_BUFFERED: usize = 20_000;
/// Lines waiting between the apps and the shipper. When an app writes
/// faster than they can be taken, the surplus is dropped and counted.
const QUEUE: usize = 10_000;
/// Longest line forwarded. The rest of a longer one is cut off.
pub const MAX_LINE: usize = 8 * 1024;

/// The last lines a step wrote, for telling why it failed.
#[derive(Clone, Default)]
pub struct Kept(Arc<std::sync::Mutex<VecDeque<String>>>);

impl Kept {
    const LINES: usize = 200;

    fn keep(&self, line: &str) {
        let mut lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if lines.len() == Self::LINES {
            lines.pop_front();
        }
        lines.push_back(line.to_string());
    }

    pub fn lines(&self) -> Vec<String> {
        let lines = self.0.lock().unwrap_or_else(|e| e.into_inner());
        lines.iter().cloned().collect()
    }
}

/// Handle for sending app output to the server. Cheap to clone.
#[derive(Clone)]
pub struct LogSink {
    tx: mpsc::Sender<LogLine>,
    dropped: Arc<AtomicU64>,
}

impl LogSink {
    /// Create the sink and start the background task that ships lines. The
    /// task ends once every sink is dropped and the queue is empty, so
    /// awaiting the handle at shutdown delivers the last lines.
    pub fn start(client: ServerClient) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        let shipper = tokio::spawn(ship(client, rx, dropped.clone()));
        (Self { tx, dropped }, shipper)
    }

    #[cfg(test)]
    pub fn capture() -> (Self, mpsc::Receiver<LogLine>) {
        let (tx, rx) = mpsc::channel(QUEUE);
        (
            Self {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            rx,
        )
    }

    pub fn send(&self, app_id: Uuid, stream: &str, message: impl Into<String>) {
        self.send_at(app_id, stream, message, Utc::now());
    }

    fn send_at(&self, app_id: Uuid, stream: &str, message: impl Into<String>, at: DateTime<Utc>) {
        let message = message.into();
        if stream != "system" && is_file_server_chatter(&message) {
            return;
        }
        let line = LogLine {
            app_id,
            stream: stream.to_string(),
            message: shorten(message),
            at: Some(at),
        };
        if self.tx.try_send(line).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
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
        self.pipe_keeping(app_id, stream, reader, None)
    }

    /// As `pipe`, and the last lines are kept in `kept` as well.
    pub fn pipe_keeping<R>(
        &self,
        app_id: Uuid,
        stream: &'static str,
        reader: R,
        kept: Option<Kept>,
    ) -> tokio::task::JoinHandle<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let sink = self.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            while let Some(line) = read_line(&mut reader).await {
                if let Some(kept) = &kept {
                    kept.keep(&line);
                }
                sink.send(app_id, stream, line);
            }
        })
    }

    /// Follow the output of every app unit in the system journal. The place
    /// reached is remembered in `cursor`, so a restart of the agent neither
    /// repeats lines nor loses the ones written while it was away.
    pub fn follow_journal(&self, cursor: PathBuf) -> tokio::task::JoinHandle<()> {
        let sink = self.clone();
        tokio::spawn(async move {
            loop {
                let child = tokio::process::Command::new("journalctl")
                    .args(["--follow", "--output=json", "--all", "--no-pager"])
                    .arg("--output-fields=MESSAGE,_SYSTEMD_UNIT")
                    .arg("--cursor-file")
                    .arg(&cursor)
                    .arg(format!("_SYSTEMD_SLICE={}", launch::APPS_SLICE))
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn();
                match child {
                    Ok(mut child) => {
                        if let Some(out) = child.stdout.take() {
                            let mut reader = BufReader::new(out);
                            let mut entry = String::new();
                            loop {
                                entry.clear();
                                match reader.read_line(&mut entry).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => sink.journal_entry(&entry),
                                }
                            }
                        }
                        let _ = child.wait().await;
                    }
                    Err(e) => eprintln!("Could not follow app output in the journal: {e}"),
                }
                // journalctl ended: the journal was rotated or restarted.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
    }

    fn journal_entry(&self, entry: &str) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(entry) else {
            return;
        };
        let Some(app_id) = value
            .get("_SYSTEMD_UNIT")
            .and_then(|unit| unit.as_str())
            .and_then(launch::app_of_unit)
        else {
            return;
        };
        let message = match value.get("MESSAGE") {
            Some(serde_json::Value::String(text)) => text.clone(),
            // Output that is not UTF-8 arrives as a list of bytes.
            Some(serde_json::Value::Array(bytes)) => {
                let bytes: Vec<u8> = bytes
                    .iter()
                    .filter_map(|byte| byte.as_u64())
                    .map(|byte| byte as u8)
                    .collect();
                String::from_utf8_lossy(&bytes).to_string()
            }
            _ => return,
        };
        let at = value
            .get("__REALTIME_TIMESTAMP")
            .and_then(|stamp| stamp.as_str())
            .and_then(|stamp| stamp.parse::<i64>().ok())
            .and_then(|micros| Utc.timestamp_micros(micros).single())
            .unwrap_or_else(Utc::now);
        self.send_at(app_id, "stdout", message, at);
    }
}

/// Cut a line down to [`MAX_LINE`], on a character boundary.
/// What the file server of a static site says each time it starts and
/// stops, which is nothing its owner has to read: Caddy's own notes that
/// it found its configuration and that the parts merkeb turns off are
/// off. They are written before its configured log level applies.
fn is_file_server_chatter(line: &str) -> bool {
    line.starts_with("{\"level\":")
        && [
            "\"msg\":\"using provided configuration\"",
            "\"msg\":\"admin endpoint disabled\"",
            "\"msg\":\"automatic HTTPS is completely disabled for server\"",
            "\"msg\":\"shutting down apps, then terminating\"",
            "\"msg\":\"exiting; byeee!! ",
            "\"msg\":\"shutdown complete\"",
            "\"msg\":\"stopped background certificate maintenance\"",
        ]
        .iter()
        .any(|note| line.contains(note))
}

fn shorten(mut message: String) -> String {
    if message.len() > MAX_LINE {
        let mut end = MAX_LINE;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str(" … (line cut)");
    }
    message
}

/// Read one line without ever holding more than [`MAX_LINE`] of it. What a
/// longer line has beyond that is read and thrown away.
async fn read_line<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Option<String> {
    let mut line: Vec<u8> = Vec::new();
    let mut seen = false;
    loop {
        let (used, done) = {
            let available = match reader.fill_buf().await {
                Ok(available) => available,
                Err(_) => return None,
            };
            if available.is_empty() {
                // End of the stream: a last line without a newline counts.
                return seen.then(|| String::from_utf8_lossy(&line).to_string());
            }
            seen = true;
            let (chunk, done) = match available.iter().position(|byte| *byte == b'\n') {
                Some(position) => (&available[..position], true),
                None => (available, false),
            };
            let room = (MAX_LINE + 1).saturating_sub(line.len());
            line.extend_from_slice(&chunk[..chunk.len().min(room)]);
            (chunk.len() + usize::from(done), done)
        };
        reader.consume(used);
        if done {
            let text = String::from_utf8_lossy(&line);
            return Some(text.trim_end_matches('\r').to_string());
        }
    }
}

/// Batch lines and send them, keeping them queued while the server is down.
async fn ship(client: ServerClient, mut rx: mpsc::Receiver<LogLine>, dropped: Arc<AtomicU64>) {
    let mut pending: VecDeque<LogLine> = VecDeque::new();
    loop {
        if pending.is_empty() {
            // Nothing queued: sleep until a line arrives.
            match rx.recv().await {
                Some(line) => pending.push_back(line),
                None => return,
            }
            tokio::time::sleep(FLUSH_INTERVAL).await;
        }
        while let Ok(line) = rx.try_recv() {
            pending.push_back(line);
        }
        let mut lost = dropped.swap(0, Ordering::Relaxed);
        while pending.len() > MAX_BUFFERED {
            pending.pop_front();
            lost += 1;
        }
        if lost > 0 {
            // Say so in the log of whichever app is next in line.
            if let Some(first) = pending.front() {
                let note = LogLine {
                    app_id: first.app_id,
                    stream: "system".to_string(),
                    message: format!(
                        "{lost} line(s) of output were dropped: they arrived faster than they could be stored"
                    ),
                    at: first.at,
                };
                pending.push_front(note);
            }
        }

        let mut count = 0;
        let mut bytes = 0;
        for line in pending.iter().take(BATCH_LINES) {
            bytes += line.message.len() + 96;
            if count > 0 && bytes > BATCH_BYTES {
                break;
            }
            count += 1;
        }
        let batch: Vec<LogLine> = pending.iter().take(count).cloned().collect();
        match client.push_logs(&batch).await {
            Ok(()) => {
                pending.drain(..count);
            }
            Err(e) if e.downcast_ref::<Rejected>().is_some_and(Rejected::is_final) => {
                // The server will never take these: do not let them block
                // everything behind them.
                eprintln!("The server refused {count} log line(s), dropping them: {e:#}");
                pending.drain(..count);
            }
            Err(e) => {
                eprintln!("Could not send logs ({} queued): {e:#}", pending.len());
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn long_lines_are_cut_and_the_next_line_survives() {
        let mut input = vec![b'x'; MAX_LINE * 3];
        input.extend_from_slice(b"\nsecond\r\nlast");
        let mut reader = BufReader::with_capacity(512, &input[..]);

        let first = read_line(&mut reader).await.unwrap();
        assert_eq!(first.len(), MAX_LINE + 1);
        assert_eq!(read_line(&mut reader).await.unwrap(), "second");
        assert_eq!(read_line(&mut reader).await.unwrap(), "last");
        assert!(read_line(&mut reader).await.is_none());

        assert!(shorten(first).ends_with("(line cut)"));
    }

    #[tokio::test]
    async fn a_full_queue_drops_lines_instead_of_growing() {
        let (sink, mut rx) = LogSink::capture();
        let app = Uuid::new_v4();
        for number in 0..QUEUE + 50 {
            sink.send(app, "stdout", format!("line {number}"));
        }
        assert_eq!(sink.dropped.load(Ordering::Relaxed), 50);
        assert_eq!(rx.recv().await.unwrap().message, "line 0");
    }

    #[tokio::test]
    async fn journal_entries_become_lines_of_their_app() {
        let (sink, mut rx) = LogSink::capture();
        let app = Uuid::new_v4();
        let unit = format!("{}abcd1234.service", launch::unit_prefix(app));
        sink.journal_entry(&format!(
            r#"{{"MESSAGE":"hello","_SYSTEMD_UNIT":"{unit}","__REALTIME_TIMESTAMP":"1798380000000000"}}"#
        ));
        sink.journal_entry(&format!(
            r#"{{"MESSAGE":[104,105,255],"_SYSTEMD_UNIT":"{unit}"}}"#
        ));
        sink.journal_entry(r#"{"MESSAGE":"other","_SYSTEMD_UNIT":"ssh.service"}"#);
        sink.journal_entry("not json");

        let first = rx.recv().await.unwrap();
        assert_eq!((first.app_id, first.message.as_str()), (app, "hello"));
        assert_eq!(first.at.unwrap().timestamp(), 1_798_380_000);
        assert!(rx.recv().await.unwrap().message.starts_with("hi"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_file_servers_own_notes_are_not_an_apps_log() {
        let (logs, mut rx) = LogSink::capture();
        let app = Uuid::new_v4();
        for line in [
            r#"{"level":"info","ts":1798467321.99,"msg":"using provided configuration","config_file":".merkeb-static.caddy","config_adapter":"caddyfile"}"#,
            r#"{"level":"warn","ts":1798467322.0,"logger":"admin","msg":"admin endpoint disabled"}"#,
            r#"{"level":"warn","ts":1798467321.9,"msg":"exiting; byeee!! 👋","signal":"SIGTERM"}"#,
            // Something really went wrong: kept.
            r#"{"level":"error","ts":1798467322.1,"msg":"listen tcp :10000: bind: address already in use"}"#,
            // An app that happens to say the same in its own words: kept.
            "shutdown complete",
        ] {
            logs.send(app, "out", line);
        }
        let first = rx.recv().await.unwrap();
        assert!(first.message.contains("address already in use"));
        assert_eq!(rx.recv().await.unwrap().message, "shutdown complete");
        assert!(rx.try_recv().is_err());
    }
}
