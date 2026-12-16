//! Bounded newline-delimited JSON framing.
use crate::error::{AcpError, Result};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum size of one frame (a 10 MiB attachment is ~14 MiB in base64).
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Read one JSON frame. `Ok(None)` is a clean EOF. Blank lines are skipped.
pub async fn read_frame<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> Result<Option<Value>> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            if buf.iter().all(|b| b.is_ascii_whitespace()) {
                return Ok(None);
            }
            return Err(AcpError::InvalidFrame("eof inside frame".into()));
        }
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if buf.len() + take > max + 1 {
            return Err(AcpError::FrameTooLarge);
        }
        buf.extend_from_slice(&chunk[..take]);
        r.consume(take);
        if done {
            if buf.iter().all(|b| b.is_ascii_whitespace()) {
                buf.clear();
                continue;
            }
            return serde_json::from_slice(&buf)
                .map(Some)
                .map_err(|e| AcpError::InvalidFrame(e.to_string()));
        }
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(v).map_err(|e| AcpError::InvalidFrame(e.to_string()))?;
    if bytes.len() > MAX_FRAME {
        return Err(AcpError::FrameTooLarge);
    }
    bytes.push(b'\n');
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn reads_frames_skips_blank_and_eof() {
        let data = b"{\"a\":1}\n\n{\"b\":2}\n".as_slice();
        let mut r = BufReader::new(data);
        assert_eq!(read_frame(&mut r, 100).await.unwrap().unwrap()["a"], 1);
        assert_eq!(read_frame(&mut r, 100).await.unwrap().unwrap()["b"], 2);
        assert!(read_frame(&mut r, 100).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_and_invalid_frames_error() {
        let big = format!("{{\"a\":\"{}\"}}\n", "x".repeat(200));
        let mut r = BufReader::with_capacity(16, big.as_bytes());
        assert!(matches!(
            read_frame(&mut r, 64).await,
            Err(AcpError::FrameTooLarge)
        ));
        let mut r = BufReader::new(b"nope\n".as_slice());
        assert!(matches!(
            read_frame(&mut r, 64).await,
            Err(AcpError::InvalidFrame(_))
        ));
        let mut r = BufReader::new(b"{\"a\":".as_slice());
        assert!(read_frame(&mut r, 64).await.is_err());
    }
}
