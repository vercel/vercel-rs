//! SHA-256 for identity digests, from the TLS provider's crypto crate:
//! aws-lc-rs when enabled (as vercel-core prefers), else ring.

#[cfg(feature = "rustls-aws-lc-rs")]
use aws_lc_rs as provider;
#[cfg(all(not(feature = "rustls-aws-lc-rs"), feature = "rustls-ring"))]
use ring as provider;

#[cfg(not(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring")))]
compile_error!("feature `verify` needs a crypto provider: `rustls-aws-lc-rs` or `rustls-ring`");

/// The lowercase hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = provider::digest::digest(&provider::digest::SHA256, bytes);
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_matches_the_reference() {
        assert_eq!(
            super::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
