//! RS256 verification and SHA-256 through the TLS crypto provider rustls
//! already builds, so token handling adds no compiled crypto of its own.
//! aws-lc-rs wins when both providers are enabled, as in vercel-core.

#[cfg(feature = "rustls-aws-lc-rs")]
use aws_lc_rs::{digest, signature};
#[cfg(all(feature = "rustls-ring", not(feature = "rustls-aws-lc-rs")))]
use ring::{digest, signature};

/// SHA-256 of `data`.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = digest::digest(&digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Lower-case hex SHA-256 of `data`.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use std::fmt::Write;
    sha256(data)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Verifies an RSASSA-PKCS1-v1_5 SHA-256 signature with the public key given
/// by its modulus and exponent (big-endian). Keys of 2048 to 8192 bits only.
pub(crate) fn verify_rs256(n: &[u8], e: &[u8], message: &[u8], sig: &[u8]) -> bool {
    signature::RsaPublicKeyComponents { n, e }
        .verify(&signature::RSA_PKCS1_2048_8192_SHA256, message, sig)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
