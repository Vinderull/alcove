use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// QMP commands emitted by Alcove. Keeping these typed prevents protocol
/// command names from drifting as free-form strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QmpCommand {
    Capabilities,
    QueryStatus,
    SystemPowerdown,
    Quit,
}

impl QmpCommand {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Capabilities => "qmp_capabilities",
            Self::QueryStatus => "query-status",
            Self::SystemPowerdown => "system_powerdown",
            Self::Quit => "quit",
        }
    }
}

/// Minimal synchronous QMP client for a single QEMU instance.
pub struct QmpClient {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl QmpClient {
    pub fn connect(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .with_context(|| format!("connecting to QMP socket {}", path.display()))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .context("setting QMP read timeout")?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .context("setting QMP write timeout")?;
        let reader_stream = stream.try_clone().context("cloning QMP socket")?;
        let mut client = Self {
            writer: stream,
            reader: BufReader::new(reader_stream),
        };
        let greeting = client.read_message()?;
        if greeting.get("QMP").is_none() {
            bail!("unexpected QMP greeting: {greeting}");
        }
        client.execute(QmpCommand::Capabilities, None)?;
        Ok(client)
    }

    fn execute(&mut self, command: QmpCommand, arguments: Option<Value>) -> Result<Value> {
        let command_name = command.as_str();
        let request = match arguments {
            Some(args) => json!({"execute": command_name, "arguments": args}),
            None => json!({"execute": command_name}),
        };
        serde_json::to_writer(&mut self.writer, &request).context("encoding QMP request")?;
        self.writer
            .write_all(b"\n")
            .context("writing QMP newline")?;
        self.writer.flush().context("flushing QMP request")?;

        loop {
            let message = self.read_message()?;
            if let Some(error) = message.get("error") {
                bail!("QMP command '{command_name}' failed: {error}");
            }
            if let Some(result) = message.get("return") {
                return Ok(result.clone());
            }
            // Ignore asynchronous QMP events while waiting for the command result.
        }
    }

    pub fn query_status(&mut self) -> Result<Value> {
        self.execute(QmpCommand::QueryStatus, None)
    }

    pub fn system_powerdown(&mut self) -> Result<()> {
        self.execute(QmpCommand::SystemPowerdown, None)?;
        Ok(())
    }

    pub fn quit(&mut self) -> Result<()> {
        self.execute(QmpCommand::Quit, None)?;
        Ok(())
    }

    fn read_message(&mut self) -> Result<Value> {
        let mut line = String::new();
        let read = self
            .reader
            .read_line(&mut line)
            .context("reading QMP message")?;
        if read == 0 {
            return Err(anyhow!("QMP connection closed"));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("empty QMP message"));
        }
        serde_json::from_str(trimmed).with_context(|| format!("invalid QMP JSON: {trimmed}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    fn fake_server(listener: UnixListener) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(
                    br#"{"QMP":{"version":{"qemu":{"micro":0,"minor":0,"major":10},"package":""},"capabilities":[]}}"#,
                )
                .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                let request: Value = serde_json::from_str(line.trim()).unwrap();
                let name = request["execute"].as_str().unwrap();
                let response = match name {
                    "qmp_capabilities" => json!({"return": {}}),
                    "query-status" => {
                        // Exercise event-skipping in the client.
                        stream
                            .write_all(br#"{"event":"STOP","data":{},"timestamp":{"seconds":1,"microseconds":0}}"#)
                            .unwrap();
                        stream.write_all(b"\n").unwrap();
                        json!({"return": {"status": "running"}})
                    }
                    "system_powerdown" | "quit" => json!({"return": {}}),
                    _ => json!({"error": {"class": "CommandNotFound", "desc": name}}),
                };
                serde_json::to_writer(&mut stream, &response).unwrap();
                stream.write_all(b"\n").unwrap();
                stream.flush().unwrap();
                line.clear();
            }
        })
    }

    #[test]
    fn handshake_commands_and_event_skip() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("qmp.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = fake_server(listener);

        let mut client = QmpClient::connect(&sock).unwrap();
        let status = client.query_status().unwrap();
        assert_eq!(status["status"], "running");
        client.system_powerdown().unwrap();
        client.quit().unwrap();
        drop(client);
        handle.join().unwrap();
    }

    #[test]
    fn error_response_is_reported() {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join("qmp.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(br#"{"QMP":{"version":{},"capabilities":[]}}"#)
                .unwrap();
            stream.write_all(b"\n").unwrap();
            stream.flush().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                let request: Value = serde_json::from_str(line.trim()).unwrap();
                let response = if request["execute"] == "qmp_capabilities" {
                    json!({"return": {}})
                } else {
                    json!({"error": {"class": "CommandNotFound", "desc": "nope"}})
                };
                serde_json::to_writer(&mut stream, &response).unwrap();
                stream.write_all(b"\n").unwrap();
                stream.flush().unwrap();
                line.clear();
            }
        });
        let mut client = QmpClient::connect(&sock).unwrap();
        let err = client
            .execute(QmpCommand::QueryStatus, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed") || err.contains("nope"), "{err}");
        drop(client);
        handle.join().unwrap();
    }
}
