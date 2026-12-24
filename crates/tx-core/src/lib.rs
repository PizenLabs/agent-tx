//! `tx-core` — the deterministic core of `agent-tx`.
//!
//! Contains the manifest (canonical hashes of a workspace), the execution
//! receipt schema, the transaction index (SQLite), filesystem utilities and
//! the transaction lock. No policy decisions and no process execution live
//! here: this crate is the control/data boundary.

pub mod fsutil;
pub mod lock;
pub mod manifest;
pub mod receipt;
pub mod store;

/// Hex-encode bytes using lowercase hex digits.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// SHA-256 digest of `data`, hex-encoded.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_encode(&hasher.finalize())
}

/// SHA-256 digest of a file's contents, hex-encoded.
pub fn sha256_file(path: &std::path::Path) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        use std::io::Read;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}
