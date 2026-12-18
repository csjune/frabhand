//! Bounded line framing for local IPC. A peer that does not send a newline must not be able to
//! grow the receiver's buffer without limit.

use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;

pub async fn line(reader: &mut (impl AsyncBufRead + Unpin), out: &mut Vec<u8>) -> io::Result<bool> {
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(!out.is_empty());
        }
        let end = chunk.iter().position(|&byte| byte == b'\n');
        let size = end.unwrap_or(chunk.len());
        if out.len() + size > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message exceeds 16 MiB",
            ));
        }
        out.extend_from_slice(&chunk[..size]);
        reader.consume(size + usize::from(end.is_some()));
        if end.is_some() {
            return Ok(true);
        }
    }
}
