//! The five checksum algorithms S3 supports.
use base64::{Engine, engine::general_purpose::STANDARD};
use crc_fast::{CrcAlgorithm, Digest as Crc};
use serde::{Deserialize, Serialize};
use sha2::Digest;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Alg {
    Crc32,
    Crc32c,
    Crc64Nvme,
    Sha1,
    Sha256,
}

pub const ALL: [Alg; 5] = [Alg::Crc32, Alg::Crc32c, Alg::Crc64Nvme, Alg::Sha1, Alg::Sha256];

impl Alg {
    pub fn name(self) -> &'static str {
        match self {
            Alg::Crc32 => "CRC32",
            Alg::Crc32c => "CRC32C",
            Alg::Crc64Nvme => "CRC64NVME",
            Alg::Sha1 => "SHA1",
            Alg::Sha256 => "SHA256",
        }
    }
    pub fn header(self) -> &'static str {
        match self {
            Alg::Crc32 => "x-amz-checksum-crc32",
            Alg::Crc32c => "x-amz-checksum-crc32c",
            Alg::Crc64Nvme => "x-amz-checksum-crc64nvme",
            Alg::Sha1 => "x-amz-checksum-sha1",
            Alg::Sha256 => "x-amz-checksum-sha256",
        }
    }
    pub fn from_name(s: &str) -> Option<Alg> {
        ALL.into_iter().find(|a| a.name().eq_ignore_ascii_case(s))
    }
    pub fn from_header(s: &str) -> Option<Alg> {
        ALL.into_iter().find(|a| a.header().eq_ignore_ascii_case(s.trim()))
    }
}

pub enum Hasher {
    Crc(Crc, usize),
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
}

impl Hasher {
    pub fn new(alg: Alg) -> Self {
        match alg {
            Alg::Crc32 => Hasher::Crc(Crc::new(CrcAlgorithm::Crc32IsoHdlc), 4),
            Alg::Crc32c => Hasher::Crc(Crc::new(CrcAlgorithm::Crc32Iscsi), 4),
            Alg::Crc64Nvme => Hasher::Crc(Crc::new(CrcAlgorithm::Crc64Nvme), 8),
            Alg::Sha1 => Hasher::Sha1(sha1::Sha1::new()),
            Alg::Sha256 => Hasher::Sha256(sha2::Sha256::new()),
        }
    }
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Crc(c, _) => c.update(data),
            Hasher::Sha1(h) => h.update(data),
            Hasher::Sha256(h) => h.update(data),
        }
    }
    pub fn finish(self) -> String {
        match self {
            Hasher::Crc(c, n) => STANDARD.encode(&c.finalize().to_be_bytes()[8 - n..]),
            Hasher::Sha1(h) => STANDARD.encode(h.finalize()),
            Hasher::Sha256(h) => STANDARD.encode(h.finalize()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn published_check_values() {
        let sum = |a| {
            let mut h = Hasher::new(a);
            h.update(b"1234");
            h.update(b"56789");
            hex::encode(STANDARD.decode(h.finish()).unwrap())
        };
        assert_eq!(sum(Alg::Crc32), "cbf43926");
        assert_eq!(sum(Alg::Crc32c), "e3069283");
        assert_eq!(sum(Alg::Crc64Nvme), "ae8b14860a799888");
        assert_eq!(sum(Alg::Sha1), "f7c3bc1d808e04732adf679965ccc34ca7ae3441");
    }
}
