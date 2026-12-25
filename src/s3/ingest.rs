//! Reads request bodies: plain or aws-chunked, hashed and verified on the way.
use super::store::{Checksum, PendingBlob, Store};
use crate::{
    checksum::{ALL, Alg, Hasher},
    chunked::Decoder,
    error::{AwsError, Result, err},
};
use axum::{body::Body, http::HeaderMap};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::StreamExt;
use md5::{Digest, Md5};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};

pub struct Ingested {
    pub blob: PendingBlob,
    pub size: u64,
    pub md5: String,
    pub checksum: Checksum,
}

pub fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

struct BodyReader {
    stream: axum::body::BodyDataStream,
    chunked: Option<Decoder>,
}

impl BodyReader {
    fn new(headers: &HeaderMap, body: Body) -> Self {
        let chunked = header(headers, "x-amz-content-sha256").is_some_and(|v| v.starts_with("STREAMING-"))
            || header(headers, "content-encoding").is_some_and(|v| v.split(',').any(|e| e.trim() == "aws-chunked"));
        Self { stream: body.into_data_stream(), chunked: chunked.then(Decoder::default) }
    }

    async fn next(&mut self) -> Result<Option<Vec<Bytes>>> {
        match self.stream.next().await {
            Some(Err(_)) => err(400, "IncompleteBody", "The request body ended before it was complete"),
            Some(Ok(b)) => Ok(Some(match &mut self.chunked {
                Some(d) => d.push(&b)?,
                None => vec![b],
            })),
            None => {
                if let Some(d) = &mut self.chunked {
                    d.finish()?;
                }
                Ok(None)
            }
        }
    }
}

/// Reads a small body, such as an XML document, into memory.
pub async fn read_text(headers: &HeaderMap, body: Body) -> Result<String> {
    let mut reader = BodyReader::new(headers, body);
    let mut out = vec![];
    while let Some(parts) = reader.next().await? {
        for p in parts {
            out.extend_from_slice(&p);
        }
        if out.len() > 8 << 20 {
            return err(400, "MaxMessageLengthExceeded", "Your request was too big.");
        }
    }
    String::from_utf8(out).map_err(|_| AwsError::new(400, "MalformedXML", "The request body is not valid UTF-8"))
}

/// The checksum algorithm a request asks for, if any.
pub fn requested_alg(h: &HeaderMap) -> Option<Alg> {
    ALL.into_iter()
        .find(|a| h.contains_key(a.header()))
        .or_else(|| header(h, "x-amz-trailer")?.split(',').find_map(Alg::from_header))
        .or_else(|| Alg::from_name(header(h, "x-amz-sdk-checksum-algorithm")?))
        .or_else(|| Alg::from_name(header(h, "x-amz-checksum-algorithm")?))
}

/// Streams a request body to disk, checking every digest the client sent.
pub async fn receive(store: &Store, h: &HeaderMap, body: Body, default: Alg) -> Result<Ingested> {
    let alg = requested_alg(h).unwrap_or(default);
    let blob = store.new_blob();
    let mut file = BufWriter::with_capacity(256 * 1024, tokio::fs::File::create(&blob.path).await?);
    let (mut md5, mut sum, mut size) = (Md5::new(), Hasher::new(alg), 0u64);
    let signed_sha = header(h, "x-amz-content-sha256").filter(|v| v.len() == 64);
    let mut sha = signed_sha.map(|_| Sha256::new());
    let mut reader = BodyReader::new(h, body);
    while let Some(parts) = reader.next().await? {
        for p in parts {
            md5.update(&p);
            sum.update(&p);
            if let Some(s) = &mut sha {
                s.update(&p);
            }
            size += p.len() as u64;
            file.write_all(&p).await?;
        }
    }
    file.flush().await?;

    if header(h, "x-amz-decoded-content-length").is_some_and(|n| n.parse() != Ok(size)) {
        return err(400, "IncompleteBody", "You did not provide the number of bytes specified by the x-amz-decoded-content-length header");
    }
    let md5 = md5.finalize();
    if header(h, "content-md5").is_some_and(|want| want != STANDARD.encode(md5)) {
        return err(400, "BadDigest", "The Content-MD5 you specified did not match what we received.");
    }
    if let (Some(want), Some(s)) = (signed_sha, sha)
        && !want.eq_ignore_ascii_case(&hex::encode(s.finalize()))
    {
        return err(400, "XAmzContentSHA256Mismatch", "The provided 'x-amz-content-sha256' header does not match what was computed.");
    }
    let value = sum.finish();
    let trailer = reader.chunked.as_ref().and_then(|d| d.trailers.iter().find(|(k, _)| k == alg.header()));
    if let Some(want) = header(h, alg.header()).or(trailer.map(|(_, v)| v.as_str()))
        && want != value
    {
        return err(400, "BadDigest", format!("The {} you specified did not match the calculated checksum.", alg.name()));
    }
    Ok(Ingested { blob, size, md5: hex::encode(md5), checksum: Checksum { alg, value, full: true } })
}

/// Copies part of a stored body into a new one.
pub async fn copy_range(store: &Store, from: &str, start: u64, len: u64, alg: Alg) -> Result<Ingested> {
    use tokio::io::AsyncSeekExt;
    let mut src = tokio::fs::File::open(store.blob_path(from)).await?;
    src.seek(std::io::SeekFrom::Start(start)).await?;
    let mut src = src.take(len);
    let blob = store.new_blob();
    let mut out = tokio::fs::File::create(&blob.path).await?;
    let (mut md5, mut sum) = (Md5::new(), Hasher::new(alg));
    let mut buf = vec![0; 256 * 1024];
    let mut size = 0;
    loop {
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        md5.update(&buf[..n]);
        sum.update(&buf[..n]);
        out.write_all(&buf[..n]).await?;
        size += n as u64;
    }
    out.flush().await?;
    if size != len {
        return err(500, "InternalError", "A stored object body is shorter than expected");
    }
    Ok(Ingested { blob, size, md5: hex::encode(md5.finalize()), checksum: Checksum { alg, value: sum.finish(), full: true } })
}
