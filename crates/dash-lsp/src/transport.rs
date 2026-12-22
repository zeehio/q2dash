//! LSP base protocol framing: `Content-Length` headers + JSON-RPC bodies over
//! stdio. Kept dependency-free so the server only needs `serde_json`.

use std::io::{self, BufRead, Write};

use serde_json::Value;

/// Read one framed JSON-RPC message. Returns `Ok(None)` on clean EOF.
pub fn read_message<R: BufRead>(reader: &mut R) -> Result<Option<Value>, String> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|err| format!("failed to read LSP header: {err}"))?;
        if read == 0 {
            if saw_header {
                return Err("unexpected EOF inside LSP headers".to_string());
            }
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;
        let Some((name, value)) = trimmed.split_once(':') else {
            return Err(format!("malformed LSP header: {trimmed:?}"));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            let length = value
                .trim()
                .parse::<usize>()
                .map_err(|_| format!("invalid Content-Length header: {trimmed:?}"))?;
            content_length = Some(length);
        }
    }
    let length = content_length.ok_or_else(|| "missing Content-Length header".to_string())?;
    if length > 64 * 1024 * 1024 {
        return Err(format!("LSP message too large ({length} bytes)"));
    }
    let mut body = vec![0u8; length];
    reader
        .read_exact(&mut body)
        .map_err(|err| format!("failed to read LSP message body: {err}"))?;
    let value = serde_json::from_slice(&body)
        .map_err(|err| format!("invalid JSON in LSP message: {err}"))?;
    Ok(Some(value))
}

/// Write one framed JSON-RPC message and flush.
pub fn write_message<W: Write + ?Sized>(writer: &mut W, message: &Value) -> io::Result<()> {
    let body = serde_json::to_string(message)
        .map_err(|err| io::Error::other(format!("failed to serialize LSP message: {err}")))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body.as_bytes())?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_and_writes_content_length_frames() {
        let message =
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"x": "é"}});
        let mut buffer = Vec::new();
        write_message(&mut buffer, &message).unwrap();
        let text = String::from_utf8(buffer.clone()).unwrap();
        assert!(text.starts_with("Content-Length: "));
        let length = text
            .strip_prefix("Content-Length: ")
            .unwrap()
            .split("\r\n")
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert_eq!(length, text.split("\r\n\r\n").nth(1).unwrap().len());

        let mut cursor = io::Cursor::new(buffer);
        let decoded = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, message);
        assert!(read_message(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn header_names_are_case_insensitive_and_extra_headers_allowed() {
        let body = r#"{"jsonrpc":"2.0","id":2,"result":null}"#;
        let raw = format!(
            "content-type: application/vscode-jsonrpc; charset=utf-8\r\nCONTENT-LENGTH: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let decoded = read_message(&mut io::Cursor::new(raw.into_bytes()))
            .unwrap()
            .unwrap();
        assert_eq!(decoded["id"], 2);
    }

    #[test]
    fn rejects_malformed_frames() {
        let err = read_message(&mut io::Cursor::new(
            b"Content-Length: 5\r\n\r\n{}".to_vec(),
        ));
        assert!(err.is_err());
        let err = read_message(&mut io::Cursor::new(b"X-Test: 1\r\n\r\n{}".to_vec()));
        assert!(err.is_err());
    }
}
