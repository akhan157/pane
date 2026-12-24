//! The code both screens show while a device waits to be allowed.

use anyhow::Result;
use sha2::{Digest, Sha256};

/// A random number for [`pairing_code`]. Never use one twice.
pub fn pairing_nonce() -> Result<[u8; 32]> {
    let mut nonce = [0; 32];
    fill_random(&mut nonce)?;
    Ok(nonce)
}

/// What the host sends before it learns the client's number: it can no longer choose its own.
pub fn commit_to(host_nonce: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"pane pairing commitment v2");
    h.update(host_nonce);
    h.finalize().into()
}

/// Six digits shown on both screens while a device waits for approval. Someone in between has to
/// use certificates of their own, so the two sides get different codes. The random numbers keep
/// them from searching for certificates that give the same one.
pub fn pairing_code(
    host_fp: &[u8; 32],
    client_fp: &[u8; 32],
    host_nonce: &[u8; 32],
    client_nonce: &[u8; 32],
) -> String {
    let mut h = Sha256::new();
    h.update(b"pane pairing code v2");
    for part in [host_fp, client_fp, host_nonce, client_nonce] {
        h.update(part);
    }
    let d = h.finalize();
    let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000;
    format!("{:03} {:03}", n / 1000, n % 1000)
}

pub(crate) fn fill_random(buf: &mut [u8]) -> Result<()> {
    let random = crate::crypto_provider().secure_random;
    random
        .fill(buf)
        .map_err(|_| anyhow::anyhow!("the system has no random numbers"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_depends_on_both_sides() {
        let code = |parts: [u8; 4]| {
            let [a, b, c, d] = parts.map(|n| [n; 32]);
            pairing_code(&a, &b, &c, &d)
        };
        let usual = code([1, 2, 3, 4]);
        assert_eq!(usual.len(), 7);
        for i in 0..4 {
            let mut other = [1, 2, 3, 4];
            other[i] = 9;
            assert_ne!(code(other), usual);
        }
        assert_ne!(code([2, 1, 3, 4]), usual);
        assert_ne!(pairing_nonce().unwrap(), pairing_nonce().unwrap());
    }
}
