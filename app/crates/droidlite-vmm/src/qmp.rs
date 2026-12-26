use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;

use serde_json::{json, Value};

use crate::VmError;

pub trait QmpTransport {
    fn read_line(&mut self) -> Result<String, VmError>;
    fn write_line(&mut self, line: &str) -> Result<(), VmError>;
}

pub struct TcpQmpTransport {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl TcpQmpTransport {
    pub fn connect_loopback(port: u16) -> Result<Self, VmError> {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .map_err(|e| VmError::Qmp(format!("Failed to connect QMP TCP 127.0.0.1:{port}: {e}")))?;
        let reader_stream = stream
            .try_clone()
            .map_err(|e| VmError::Qmp(format!("Failed to clone QMP TCP stream: {e}")))?;
        Ok(Self {
            reader: BufReader::new(reader_stream),
            writer: stream,
        })
    }
}

impl QmpTransport for TcpQmpTransport {
    fn read_line(&mut self) -> Result<String, VmError> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| VmError::Qmp(format!("Failed to read QMP line: {e}")))?;
        if n == 0 {
            return Err(VmError::Qmp("QMP connection closed".to_string()));
        }
        Ok(line.trim_end().to_string())
    }

    fn write_line(&mut self, line: &str) -> Result<(), VmError> {
        writeln!(self.writer, "{line}")
            .and_then(|_| self.writer.flush())
            .map_err(|e| VmError::Qmp(format!("Failed to write QMP line: {e}")))
    }
}

#[cfg(unix)]
pub struct UnixQmpTransport {
    reader: BufReader<std::os::unix::net::UnixStream>,
    writer: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl UnixQmpTransport {
    pub fn connect(path: &std::path::Path) -> Result<Self, VmError> {
        let stream = std::os::unix::net::UnixStream::connect(path)
            .map_err(|e| VmError::Qmp(format!("Failed to connect QMP unix socket {}: {e}", path.display())))?;
        let reader_stream = stream
            .try_clone()
            .map_err(|e| VmError::Qmp(format!("Failed to clone QMP unix stream: {e}")))?;
        Ok(Self {
            reader: BufReader::new(reader_stream),
            writer: stream,
        })
    }
}

#[cfg(unix)]
impl QmpTransport for UnixQmpTransport {
    fn read_line(&mut self) -> Result<String, VmError> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| VmError::Qmp(format!("Failed to read QMP line: {e}")))?;
        if n == 0 {
            return Err(VmError::Qmp("QMP connection closed".to_string()));
        }
        Ok(line.trim_end().to_string())
    }

    fn write_line(&mut self, line: &str) -> Result<(), VmError> {
        writeln!(self.writer, "{line}")
            .and_then(|_| self.writer.flush())
            .map_err(|e| VmError::Qmp(format!("Failed to write QMP line: {e}")))
    }
}

pub struct QmpClient<T: QmpTransport> {
    transport: T,
}

impl<T: QmpTransport> QmpClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn handshake(&mut self) -> Result<(), VmError> {
        let greeting_raw = self.transport.read_line()?;
        let greeting: Value = serde_json::from_str(&greeting_raw)
            .map_err(|e| VmError::Qmp(format!("Invalid QMP greeting JSON: {e}")))?;
        if greeting.get("QMP").is_none() {
            return Err(VmError::Qmp(format!(
                "Expected QMP greeting object, got: {greeting_raw}"
            )));
        }
        self.execute(json!({ "execute": "qmp_capabilities" }))?;
        Ok(())
    }

    pub fn system_powerdown(&mut self) -> Result<(), VmError> {
        self.execute(json!({ "execute": "system_powerdown" }))?;
        Ok(())
    }

    pub fn quit(&mut self) -> Result<(), VmError> {
        self.execute(json!({ "execute": "quit" }))?;
        Ok(())
    }

    pub fn savevm(&mut self, tag: &str) -> Result<String, VmError> {
        self.hmp(&format!("savevm {tag}"))
    }

    pub fn loadvm(&mut self, tag: &str) -> Result<String, VmError> {
        self.hmp(&format!("loadvm {tag}"))
    }

    fn hmp(&mut self, cmd_line: &str) -> Result<String, VmError> {
        let ret = self.execute(json!({
            "execute": "human-monitor-command",
            "arguments": { "command-line": cmd_line }
        }))?;
        Ok(ret.as_str().unwrap_or_default().to_string())
    }

    fn execute(&mut self, cmd: Value) -> Result<Value, VmError> {
        let encoded = serde_json::to_string(&cmd)
            .map_err(|e| VmError::Qmp(format!("Failed to encode QMP command: {e}")))?;
        self.transport.write_line(&encoded)?;

        loop {
            let line = self.transport.read_line()?;
            let val: Value = serde_json::from_str(&line)
                .map_err(|e| VmError::Qmp(format!("Invalid QMP response JSON: {e}")))?;
            if val.get("event").is_some() {
                continue;
            }
            if let Some(err) = val.get("error") {
                let desc = err
                    .get("desc")
                    .and_then(|d| d.as_str())
                    .unwrap_or("unknown QMP error");
                return Err(VmError::Qmp(desc.to_string()));
            }
            if let Some(ret) = val.get("return") {
                return Ok(ret.clone());
            }
        }
    }
}
