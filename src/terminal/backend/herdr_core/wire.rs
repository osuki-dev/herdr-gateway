//! herdr-core's framed mode: `[channel u32 LE][kind u8][len u32 LE][payload]`
//! after `hello { framed: true }`.

use std::io::{self, Read, Write};

use tokio::io::{AsyncRead, AsyncReadExt};

pub const HEADER: usize = 9;
pub const MAX_PAYLOAD: usize = 16 << 20;

/// JSON-RPC on channel 0, terminal bytes on attach channels.
pub const DATA: u8 = 0;
/// u32 LE: receiver consumed N bytes.
pub const CREDIT: u8 = 1;
/// Channel closed (JSON reason from core, empty from client).
pub const CLOSE: u8 = 2;
/// u16 LE cols, u16 LE rows.
pub const RESIZE: u8 = 3;
/// 1 byte: 1 = focused, 0 = unfocused.
pub const FOCUS: u8 = 4;
/// JSON display facts (`fg`, `bg`, `cursor`, `cell`).
pub const FACTS: u8 = 5;
/// Terminal-generated replies (DA1/DSR/etc.), not human input.
pub const AUTOMATIC_INPUT: u8 = 6;

pub type Frame = (u32, u8, Vec<u8>);

pub fn encode(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_header(h: &[u8; HEADER]) -> io::Result<(u32, u8, usize)> {
    let channel = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
    let kind = h[4];
    let len = u32::from_le_bytes([h[5], h[6], h[7], h[8]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("herdr-core frame of {len} bytes exceeds {MAX_PAYLOAD}"),
        ));
    }
    Ok((channel, kind, len))
}

/// Not cancel-safe: a partially read frame is lost if this future is dropped.
/// Callers that race it against anything else read it on a task of its own
/// ([`super::attach::HcAttach`]).
pub async fn read_frame_async(r: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER];
    match r.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let (channel, kind, len) = decode_header(&header)?;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Some((channel, kind, payload)))
}

pub fn read_frame_sync(r: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER];
    let mut filled = 0;
    while filled < HEADER {
        match r.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated herdr-core frame header",
                ))
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let (channel, kind, len) = decode_header(&header)?;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((channel, kind, payload)))
}

pub fn write_frame_sync(
    w: &mut impl Write,
    channel: u32,
    kind: u8,
    payload: &[u8],
) -> io::Result<()> {
    w.write_all(&encode(channel, kind, payload))?;
    w.flush()
}
