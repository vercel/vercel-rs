//! RS256 signatures from aws-lc-rs when enabled, else ring.

#[cfg(feature = "aws-lc-rs")]
use aws_lc_rs as provider;
#[cfg(all(not(feature = "aws-lc-rs"), feature = "ring"))]
use ring as provider;

#[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
compile_error!("vercel-jwt needs a crypto provider: feature `aws-lc-rs` or `ring`");

/// Whether `signature` is a valid RSASSA-PKCS1-v1_5 SHA-256 signature of
/// `message` under the public key (`n`, `e`), with a 2048-8192-bit modulus.
pub(crate) fn verify_rs256(n: &[u8], e: &[u8], message: &[u8], signature: &[u8]) -> bool {
    provider::signature::RsaPublicKeyComponents { n, e }
        .verify(
            &provider::signature::RSA_PKCS1_2048_8192_SHA256,
            message,
            signature,
        )
        .is_ok()
}
