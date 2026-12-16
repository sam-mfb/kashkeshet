//! Hashing: the SHA-256 digest of some bytes, over sha2: [`sha256`] for
//! bytes in hand, [`Sha256`] for bytes that come in parts.

use sha2::Digest;

/// The SHA-256 digest of some bytes.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    sha2::Sha256::digest(bytes).into()
}

/// The SHA-256 digest of bytes given in parts.
pub struct Sha256(sha2::Sha256);

impl Sha256 {
    /// The digest of no bytes yet.
    pub fn start() -> Sha256 {
        Sha256(sha2::Sha256::new())
    }

    /// Adds the next bytes.
    pub fn add(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// The digest of every byte added, in order.
    pub fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use super::{Sha256, sha256};

    fn hex(digest: [u8; 32]) -> String {
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn digests_match_the_standard_vectors() {
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn bytes_in_parts_have_the_digest_of_the_whole() {
        let mut parts = Sha256::start();
        for part in [&b"a"[..], b"", b"bc"] {
            parts.add(part);
        }
        assert_eq!(parts.finish(), sha256(b"abc"));
    }
}
