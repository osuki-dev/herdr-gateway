//! An async framed attach to one herdr-core terminal.
//!
//! Frames are read on a task of their own and handed over a channel:
//! [`wire::read_frame_async`] is two `read_exact`s and loses a half-read frame
//! when its future is dropped, so it must never be one arm of a `select!`
//! (review W3). `HcAttach::frames` is an mpsc receiver, which is cancel-safe.

use std::io;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use super::wire::{self, Frame};
use super::{map_error, next_id, HcAttachResult, HcDisplay, HcTerminal, PROTOCOL_GENERATION};
use crate::backend::BackendError;

/// Connect, `hello`, and `terminal.attach` together must finish within this.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_QUEUE: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct AttachOptions {
    pub cols: u16,
    pub rows: u16,
    /// Scrollback lines to paint first (main screen only).
    pub history: usize,
    pub display: Option<HcDisplay>,
    /// herdr-core's `resumed`: take the size only once this viewer types.
    /// Attached at the terminal's current size, that is the closest to a
    /// non-sizing writer the protocol has; observers cannot type at all.
    pub resumed: bool,
}

pub struct HcAttach {
    pub channel: u32,
    pub terminal: HcTerminal,
    pub automatic_input: bool,
    /// Every frame after the attach reply, in order; `Err` once, then closed,
    /// when the connection fails; closed without one at end of stream.
    pub frames: mpsc::Receiver<io::Result<Frame>>,
    writer: OwnedWriteHalf,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for HcAttach {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl HcAttach {
    pub async fn connect(
        socket: &Path,
        terminal_id: &str,
        options: AttachOptions,
    ) -> Result<Self, BackendError> {
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            Self::handshake(socket, terminal_id, options),
        )
        .await
        .map_err(|_| BackendError::Unavailable)?
    }

    async fn handshake(
        socket: &Path,
        terminal_id: &str,
        options: AttachOptions,
    ) -> Result<Self, BackendError> {
        let unavailable = |_| BackendError::Unavailable;
        let stream = UnixStream::connect(socket).await.map_err(unavailable)?;
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let hello = json!({
            "jsonrpc": "2.0",
            "id": next_id(),
            "method": "hello",
            "params": { "generation": PROTOCOL_GENERATION, "framed": true },
        });
        let mut line = hello.to_string().into_bytes();
        line.push(b'\n');
        writer.write_all(&line).await.map_err(unavailable)?;
        let mut reply = String::new();
        if reader.read_line(&mut reply).await.map_err(unavailable)? == 0 {
            return Err(BackendError::Unavailable);
        }
        let reply: Value = serde_json::from_str(reply.trim())
            .map_err(|_| BackendError::InvalidResponse("hello"))?;
        if let Some(error) = reply.get("error") {
            return Err(map_error(error));
        }
        if reply["result"]["framed"].as_bool() != Some(true) {
            return Err(BackendError::InvalidResponse("hello"));
        }

        let attach_id = next_id();
        let mut params = json!({
            "terminal": terminal_id,
            "cols": options.cols.max(1),
            "rows": options.rows.max(1),
            "history": options.history,
            "resumed": options.resumed,
        });
        if let Some(display) = options.display {
            params["display"] = serde_json::to_value(display).unwrap_or(Value::Null);
        }
        let request = json!({
            "jsonrpc": "2.0",
            "id": attach_id,
            "method": "terminal.attach",
            "params": params,
        });
        writer
            .write_all(&wire::encode(0, wire::DATA, request.to_string().as_bytes()))
            .await
            .map_err(unavailable)?;

        let mut early = Vec::new();
        let result: HcAttachResult = loop {
            let Some((channel, kind, payload)) = wire::read_frame_async(&mut reader)
                .await
                .map_err(unavailable)?
            else {
                return Err(BackendError::Unavailable);
            };
            if channel == 0 && kind == wire::DATA {
                let value: Value = serde_json::from_slice(&payload)
                    .map_err(|_| BackendError::InvalidResponse("terminal.attach"))?;
                if value.get("id").and_then(Value::as_u64) == Some(attach_id) {
                    if let Some(error) = value.get("error") {
                        return Err(map_error(error));
                    }
                    break serde_json::from_value(value["result"].clone())
                        .map_err(|_| BackendError::InvalidResponse("terminal.attach"))?;
                }
            } else {
                early.push((channel, kind, payload));
            }
        };

        let (tx, frames) = mpsc::channel(FRAME_QUEUE);
        let reader = tokio::spawn(async move {
            for frame in early {
                if tx.send(Ok(frame)).await.is_err() {
                    return;
                }
            }
            loop {
                match wire::read_frame_async(&mut reader).await {
                    Ok(Some(frame)) => {
                        if tx.send(Ok(frame)).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(error) => {
                        let _ = tx.send(Err(error)).await;
                        return;
                    }
                }
            }
        });
        Ok(Self {
            channel: result.channel,
            terminal: result.terminal,
            automatic_input: result.automatic_input,
            frames,
            writer,
            reader,
        })
    }

    /// One frame of `kind` on this attach's channel.
    pub async fn send(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        self.writer
            .write_all(&wire::encode(self.channel, kind, payload))
            .await
    }

    pub async fn send_resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let mut payload = [0u8; 4];
        payload[0..2].copy_from_slice(&cols.max(1).to_le_bytes());
        payload[2..4].copy_from_slice(&rows.max(1).to_le_bytes());
        self.send(wire::RESIZE, &payload).await
    }

    /// Detach this viewer; the terminal keeps running.
    pub async fn detach(&mut self) -> io::Result<()> {
        self.send(wire::CLOSE, &[]).await?;
        self.writer.flush().await
    }
}
