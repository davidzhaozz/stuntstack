//! Decoder for the `aws-chunked` body format SDKs use for streaming uploads.
//! Chunk signatures are accepted without being verified.
use crate::error::{AwsError, Result, err};
use bytes::{Buf, Bytes, BytesMut};

enum State {
    Size,
    Data(u64),
    DataEnd,
    Trailers,
    Done,
}

pub struct Decoder {
    state: State,
    buf: BytesMut,
    pub trailers: Vec<(String, String)>,
}

const MAX_LINE: usize = 16 * 1024;

impl Default for Decoder {
    fn default() -> Self {
        Self { state: State::Size, buf: BytesMut::new(), trailers: vec![] }
    }
}

fn bad() -> AwsError {
    AwsError::new(400, "IncompleteBody", "The aws-chunked request body is malformed or incomplete")
}

impl Decoder {
    fn line(&mut self) -> Result<Option<String>> {
        match self.buf.windows(2).position(|w| w == b"\r\n") {
            Some(i) => {
                let line = self.buf.split_to(i);
                self.buf.advance(2);
                Ok(Some(String::from_utf8(line.to_vec()).map_err(|_| bad())?))
            }
            None if self.buf.len() > MAX_LINE => Err(bad()),
            None => Ok(None),
        }
    }

    /// Feeds raw bytes in and returns whatever object data they completed.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Bytes>> {
        self.buf.extend_from_slice(data);
        let mut out = vec![];
        loop {
            match self.state {
                State::Size => {
                    let Some(line) = self.line()? else { break };
                    let size = line.split(';').next().unwrap_or("").trim();
                    let n = u64::from_str_radix(size, 16).map_err(|_| bad())?;
                    self.state = if n == 0 { State::Trailers } else { State::Data(n) };
                }
                State::Data(left) => {
                    if self.buf.is_empty() {
                        break;
                    }
                    let n = left.min(self.buf.len() as u64);
                    out.push(self.buf.split_to(n as usize).freeze());
                    self.state = if n == left { State::DataEnd } else { State::Data(left - n) };
                }
                State::DataEnd => {
                    if self.buf.len() < 2 {
                        break;
                    }
                    if &self.buf[..2] != b"\r\n" {
                        return Err(bad());
                    }
                    self.buf.advance(2);
                    self.state = State::Size;
                }
                State::Trailers => {
                    let Some(line) = self.line()? else { break };
                    if line.is_empty() {
                        self.state = State::Done;
                    } else if let Some((k, v)) = line.split_once(':') {
                        self.trailers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                    }
                }
                State::Done => break,
            }
        }
        Ok(out)
    }

    pub fn finish(&mut self) -> Result<()> {
        match self.state {
            State::Done => Ok(()),
            // Some clients leave out the final blank line.
            State::Trailers if self.buf.is_empty() => Ok(()),
            _ => err(400, "IncompleteBody", bad().message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BODY: &[u8] = b"5;chunk-signature=ab\r\nhello\r\n6\r\n world\r\n0\r\nx-amz-checksum-crc32:DUoRhQ==\r\n\r\n";

    #[test]
    fn decodes_at_every_split_size() {
        for step in 1..=BODY.len() {
            let mut d = Decoder::default();
            let mut out = vec![];
            for part in BODY.chunks(step) {
                for b in d.push(part).unwrap() {
                    out.extend_from_slice(&b);
                }
            }
            d.finish().unwrap();
            assert_eq!(out, b"hello world");
            assert_eq!(d.trailers, vec![("x-amz-checksum-crc32".into(), "DUoRhQ==".into())]);
        }
    }

    #[test]
    fn rejects_truncated_and_malformed_bodies() {
        let mut d = Decoder::default();
        d.push(&BODY[..30]).unwrap();
        assert!(d.finish().is_err());
        assert!(Decoder::default().push(b"zz\r\n").is_err());
        assert!(Decoder::default().push(b"1\r\nabc").is_err());
    }
}
