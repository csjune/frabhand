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

// A chunk may contain many events or just part of a UTF-8 character. Count
// bytes before decoding, including comments and fields the consumer ignores.
pub(crate) fn events(
    chunks: impl futures_util::Stream<Item = io::Result<bytes::Bytes>>,
    limit: usize,
) -> impl futures_util::Stream<Item = io::Result<String>> {
    use futures_util::{StreamExt, stream};
    use io::{Error, ErrorKind};
    let mut remaining = limit;
    let bounded = chunks.map(move |chunk| {
        let bytes = chunk?;
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or(ErrorKind::FileTooLarge)?;
        Ok::<_, Error>(bytes)
    });
    // Compatible servers sometimes close without the final blank line.
    let eof = stream::iter([Ok(bytes::Bytes::from_static(b"\n\n"))]);
    sse_stream::SseByteStream::new(bounded.chain(eof)).filter_map(|frame| {
        let data = match frame {
            Ok(event) => event.data.filter(|s| !s.is_empty()).map(Ok),
            Err(sse_stream::Error::Body(e)) => Some(Err(e
                .downcast::<Error>()
                .map(|e| *e)
                .unwrap_or_else(Error::other))),
            Err(_) => Some(Err(ErrorKind::InvalidData.into())),
        };
        std::future::ready(data)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::{TryStreamExt, stream};

    #[tokio::test]
    async fn sse_checks_bytes_before_decoding_and_never_repairs_invalid_utf8() {
        let decode = |bytes: &'static [u8], limit| {
            events(
                stream::iter(bytes.chunks(1).map(|b| Ok(Bytes::from_static(b)))),
                limit,
            )
            .try_collect::<Vec<_>>()
        };
        let text = b": ping\r\ndata: first\r\n\r\ndata: last";
        assert_eq!(decode(text, text.len()).await.unwrap(), ["first", "last"]);
        assert_eq!(
            decode(text, text.len() - 1).await.unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert_eq!(
            decode(b"data: \xff\n\n", 128).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            decode(b"\xef\xbb\xbfdata: a\r\rdata: b\r\r", 128)
                .await
                .unwrap(),
            ["a", "b"]
        );
        assert!(
            decode(b"data:\n\n: ping\nretry: 1000\n\n", 128)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
