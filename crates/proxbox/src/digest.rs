//! SHA-256 checksums and random names, both as lower-case hex.

use std::io::{Read, Write};

use sha2::{Digest, Sha256};

/// Size of one read while copying or hashing a file.
pub const CHUNK: usize = 256 * 1024;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `bytes` random bytes from the OS, as hex.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the OS random source is available");
    hex(&buf)
}

/// Copies until end of input; returns the byte count and the SHA-256 of
/// what was copied. Copy into `std::io::sink()` to only hash.
pub fn copy_sha256(from: &mut impl Read, to: &mut impl Write) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    to.flush()?;
    Ok((total, hex(&hasher.finalize())))
}
