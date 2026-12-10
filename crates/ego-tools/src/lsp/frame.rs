//! JSON-RPC framing over language server stdio.

use futures::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};
use serde_json::Value;

/// The largest frame a server may send.
const MAX_FRAME: usize = 16 * 1024 * 1024;
const MAX_HEADER: u64 = 8 * 1024;

pub(super) async fn write_frame(
    writer: &mut (impl futures::AsyncWrite + Unpin),
    message: &Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(message).expect("JSON value serializes");
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

/// Read one frame, or `None` at a clean end of stream.
pub(super) async fn read_frame(
    reader: &mut (impl futures::AsyncBufRead + Unpin),
) -> Result<Option<Value>, String> {
    let mut length = None;
    let mut header_bytes = (&mut *reader).take(MAX_HEADER + 1);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = header_bytes
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| format!("cannot read from the language server: {error}"))?;
        if header_bytes.limit() == 0 {
            return Err(format!(
                "the language server sent a frame header over the {MAX_HEADER} byte limit"
            ));
        }
        if read == 0 || !line.ends_with(b"\n") {
            return if header_bytes.limit() == MAX_HEADER + 1 {
                Ok(None)
            } else {
                Err("the language server closed inside a frame header".into())
            };
        }
        let header = std::str::from_utf8(&line)
            .map_err(|error| format!("the language server sent an invalid frame header: {error}"))?
            .trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length =
                Some(value.trim().parse::<usize>().map_err(|_| {
                    format!("the language server sent a bad frame header: {header}")
                })?);
        }
    }
    let length = length.ok_or("the language server sent a frame without Content-Length")?;
    if length > MAX_FRAME {
        return Err(format!(
            "the language server sent a frame of {length} bytes, over the {MAX_FRAME} byte limit"
        ));
    }
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|error| format!("the language server closed inside a frame: {error}"))?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| format!("the language server sent invalid JSON: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: a frame whose header and body arrive in separate reads lost,
    // or the second of two frames in one read dropped, so a response never
    // reaches its request and the tool waits until its timeout.
    #[tokio::test]
    async fn frames_split_across_reads_and_packed_in_one_read_are_all_read() {
        let first = br#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let second = br#"{"jsonrpc":"2.0","method":"window/logMessage","params":{}}"#;
        let mut bytes = format!("Content-Length: {}\r\n\r\n", first.len()).into_bytes();
        bytes.extend_from_slice(first);
        bytes.extend_from_slice(format!("Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n", second.len()).as_bytes());
        bytes.extend_from_slice(second);
        // One byte per read is the worst split a pipe can produce.
        let reader = futures::io::BufReader::with_capacity(1, futures::io::Cursor::new(bytes));
        let mut reader = reader;
        let one = read_frame(&mut reader).await.unwrap().unwrap();
        let two = read_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(one["id"], 1);
        assert_eq!(two["method"], "window/logMessage");
        assert_eq!(read_frame(&mut reader).await.unwrap(), None);
    }

    // Catches: accepting an oversized single header line or only bounding
    // individual lines and accepting an oversized total header.
    #[tokio::test]
    async fn oversized_lsp_headers_are_refused() {
        for extra in [
            format!("X: {}\r\n", "a".repeat(8192)),
            "X: a\r\n".repeat(2048),
        ] {
            let bytes = format!("Content-Length: 2\r\n{extra}\r\n{{}}").into_bytes();
            let mut reader = futures::io::BufReader::new(futures::io::Cursor::new(bytes));
            let result = read_frame(&mut reader).await;
            assert!(
                matches!(result, Err(ref e) if e.contains("header over")),
                "{result:?}"
            );
        }
    }

    // Catches: a server announcing a huge frame making the client allocate
    // it before reading a byte.
    #[tokio::test]
    async fn a_frame_over_the_limit_is_refused_before_it_is_read() {
        let bytes = format!("Content-Length: {}\r\n\r\n", MAX_FRAME + 1).into_bytes();
        let mut reader = futures::io::BufReader::new(futures::io::Cursor::new(bytes));
        let error = read_frame(&mut reader).await.unwrap_err();
        assert!(error.contains("over the"), "{error}");
    }
}
