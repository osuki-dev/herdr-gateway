//! Blocking herdr-core client used by Muqun Desktop's terminal threads.
//!
//! Transitional: Desktop is moving to the gateway's HTTP/WebSocket API (see
//! CONTEXT.md, "Kept terminals"), after which this module goes. It shares the
//! gateway's embedded executable and private socket and never looks on PATH.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::wire::{self, Frame};
use super::{
    next_id, server, HcAttachResult, HcDisplay, HcTerminal, LABEL_PANE_TITLE, PROTOCOL_GENERATION,
    REQUEST_TIMEOUT,
};

/// Start (or upgrade) the gateway-managed herdr-core server and return its
/// socket. `socket_path` overrides the managed socket.
pub fn ensure_server_running_sync(socket_path: Option<&Path>) -> io::Result<PathBuf> {
    let socket = match socket_path {
        Some(path) => path.to_path_buf(),
        None => server::default_socket().map_err(io::Error::other)?,
    };
    let root = server::binary_root().map_err(io::Error::other)?;
    server::ensure_blocking(&socket, &root).map_err(io::Error::other)?;
    Ok(socket)
}

#[derive(Debug, Clone)]
pub struct HcSyncClient {
    socket_path: PathBuf,
}

pub struct HcSyncAttach {
    pub channel: u32,
    pub terminal: HcTerminal,
    pub automatic_input: bool,
    pub early_frames: Vec<Frame>,
    pub reader: BufReader<UnixStream>,
    pub writer: UnixStream,
}

impl HcSyncClient {
    pub fn new(socket_path: Option<PathBuf>) -> Self {
        Self {
            socket_path: socket_path
                .or_else(|| server::default_socket().ok())
                .unwrap_or_default(),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn call(&self, method: &str, params: Value) -> io::Result<Value> {
        let mut stream = UnixStream::connect(&self.socket_path)?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        let request = json!({
            "jsonrpc": "2.0",
            "id": next_id(),
            "method": method,
            "params": params,
        });
        let mut raw = serde_json::to_vec(&request).map_err(io::Error::other)?;
        raw.push(b'\n');
        stream.write_all(&raw)?;
        let mut line = String::new();
        if BufReader::new(stream).read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "herdr-core closed connection before replying",
            ));
        }
        let value: Value = serde_json::from_str(line.trim()).map_err(io::Error::other)?;
        if let Some(error) = value.get("error") {
            let message = error["message"]
                .as_str()
                .unwrap_or("herdr-core request refused");
            return Err(io::Error::other(message.to_owned()));
        }
        Ok(value["result"].clone())
    }

    pub fn list_live_terminals(&self) -> io::Result<Vec<HcTerminal>> {
        let result = self.call("terminal.list", json!({ "all": false }))?;
        let terminals: Vec<HcTerminal> =
            serde_json::from_value(result.get("terminals").cloned().unwrap_or(json!([])))
                .map_err(io::Error::other)?;
        Ok(terminals.into_iter().filter(HcTerminal::is_live).collect())
    }

    pub fn run_shell(
        &self,
        cwd: Option<&Path>,
        cols: u16,
        rows: u16,
        label: Option<&str>,
        display: Option<HcDisplay>,
    ) -> io::Result<HcTerminal> {
        let mut params = json!({
            "size": { "cols": cols.max(1), "rows": rows.max(1) },
            "keep": true,
            "rm": true,
        });
        if let Some(dir) = cwd {
            params["cwd"] = json!(dir.to_string_lossy());
        }
        if let Some(label) = label.filter(|s| !s.is_empty()) {
            params["labels"] = json!({ LABEL_PANE_TITLE: label });
        }
        if let Some(display) = display {
            params["display"] = serde_json::to_value(display).map_err(io::Error::other)?;
        }
        let result = self.call("terminal.run", params)?;
        serde_json::from_value(result.get("terminal").cloned().unwrap_or(result))
            .map_err(io::Error::other)
    }

    /// End the terminal's program and remove the finished terminal.
    pub fn kill_terminal(&self, terminal_id: &str) -> io::Result<()> {
        self.call("terminal.kill", json!({ "terminal": terminal_id }))?;
        let _ = self.call("terminal.rm", json!({ "terminal": terminal_id }));
        Ok(())
    }

    pub fn read_terminal(&self, terminal_id: &str, lines: usize) -> io::Result<String> {
        let result = self.call(
            "terminal.read",
            json!({ "terminal": terminal_id, "lines": lines }),
        )?;
        Ok(result["text"].as_str().unwrap_or_default().to_owned())
    }

    /// Type `bytes` into the terminal without resizing it (a `resumed` attach
    /// at its current size).
    pub fn send_input_raw(&self, terminal_id: &str, bytes: &[u8]) -> io::Result<()> {
        let terminal: HcTerminal =
            serde_json::from_value(self.call("terminal.get", json!({ "terminal": terminal_id }))?)
                .map_err(io::Error::other)?;
        let mut attach = self.attach(terminal_id, terminal.cols, terminal.rows, 0, None, true)?;
        wire::write_frame_sync(&mut attach.writer, attach.channel, wire::DATA, bytes)?;
        let _ = wire::write_frame_sync(&mut attach.writer, attach.channel, wire::CLOSE, &[]);
        Ok(())
    }

    pub fn attach_framed(
        &self,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        history: usize,
        display: Option<HcDisplay>,
    ) -> io::Result<HcSyncAttach> {
        self.attach(terminal_id, cols, rows, history, display, false)
    }

    fn attach(
        &self,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        history: usize,
        display: Option<HcDisplay>,
        resumed: bool,
    ) -> io::Result<HcSyncAttach> {
        let stream = UnixStream::connect(&self.socket_path)?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);

        let hello = json!({
            "jsonrpc": "2.0",
            "id": next_id(),
            "method": "hello",
            "params": { "generation": PROTOCOL_GENERATION, "framed": true }
        });
        let mut line = serde_json::to_vec(&hello).map_err(io::Error::other)?;
        line.push(b'\n');
        writer.write_all(&line)?;
        let mut reply = String::new();
        if reader.read_line(&mut reply)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "herdr-core closed connection during framed hello",
            ));
        }
        let reply: Value = serde_json::from_str(reply.trim()).map_err(io::Error::other)?;
        if let Some(error) = reply.get("error") {
            let message = error["message"].as_str().unwrap_or("hello refused");
            return Err(io::Error::other(message.to_owned()));
        }
        if reply["result"]["framed"].as_bool() != Some(true) {
            return Err(io::Error::other("herdr-core did not enter framed mode"));
        }

        let attach_id = next_id();
        let mut params = json!({
            "terminal": terminal_id,
            "cols": cols.max(1),
            "rows": rows.max(1),
            "history": history,
            "resumed": resumed,
        });
        if let Some(display) = display {
            params["display"] = serde_json::to_value(display).map_err(io::Error::other)?;
        }
        let request = json!({
            "jsonrpc": "2.0",
            "id": attach_id,
            "method": "terminal.attach",
            "params": params,
        });
        let raw = serde_json::to_vec(&request).map_err(io::Error::other)?;
        wire::write_frame_sync(&mut writer, 0, wire::DATA, &raw)?;

        let mut early_frames = Vec::new();
        let result: HcAttachResult = loop {
            let Some((channel, kind, payload)) = wire::read_frame_sync(&mut reader)? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "herdr-core closed connection during terminal.attach",
                ));
            };
            if channel == 0 && kind == wire::DATA {
                let value: Value = serde_json::from_slice(&payload).map_err(io::Error::other)?;
                if value.get("id").and_then(Value::as_u64) == Some(attach_id) {
                    if let Some(error) = value.get("error") {
                        let message = error["message"].as_str().unwrap_or("attach failed");
                        return Err(io::Error::other(message.to_owned()));
                    }
                    break serde_json::from_value(value["result"].clone())
                        .map_err(io::Error::other)?;
                }
            } else {
                early_frames.push((channel, kind, payload));
            }
        };

        // Long-lived interactive streaming from here on.
        reader.get_ref().set_read_timeout(None)?;
        writer.set_write_timeout(None)?;
        Ok(HcSyncAttach {
            channel: result.channel,
            terminal: result.terminal,
            automatic_input: result.automatic_input,
            early_frames,
            reader,
            writer,
        })
    }
}
