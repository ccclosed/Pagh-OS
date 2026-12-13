//! Проверка подписей для верификатора X.509-сертификатов (серия issue #14) —
//! чистый `core` + `alloc`, panic-free, самодостаточный.

use super::x509::SpkiKey;
use sha2::{Digest, Sha256, Sha384, Sha512};

// ── AlgorithmIdentifier OIDs (content bytes, DER-encoded) ──────────────

/// `1.2.840.113549.1.1.11` sha256WithRSAEncryption.
pub const OID_SHA256_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
/// `1.2.840.113549.1.1.12` sha384WithRSAEncryption.
pub const OID_SHA384_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
/// `1.2.840.113549.1.1.13` sha512WithRSAEncryption.
pub const OID_SHA512_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
/// `1.2.840.113549.1.1.10` RSASSA-PSS — explicitly REJECTED, see module docs.
pub const OID_RSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];
/// `1.2.840.10045.4.3.2` ecdsa-with-SHA256.
pub const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
/// `1.2.840.10045.4.3.3` ecdsa-with-SHA384.
pub const OID_ECDSA_WITH_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
/// `1.3.101.112` Ed25519.
pub const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];

/// TLS 1.3 `CertificateVerify` context string for the SERVER signature
pub const TLS13_CTX_SERVER_CV: &[u8] = b"TLS 1.3, server CertificateVerify\0";

/// The TLS 1.3 `CertificateVerify` signature schemes the verifier accepts
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tls13Scheme {
    EcdsaSecp256r1Sha256,
    EcdsaSecp384r1Sha384,
    Ed25519,
    RsaPssRsaeSha256,
    RsaPssRsaeSha384,
    RsaPssRsaeSha512,
}

/// Minimum RSA modulus we accept, in bits (NIST SP 800-57 / CA/B Forum).
const RSA_MIN_MODULUS_BITS: usize = 2048;

/// Actual bit length of a big-endian modulus. The byte length overstates it
fn modulus_bits(n: &[u8]) -> usize {
    match n.split_first() {
        None => 0,
        Some((&first, rest)) => rest.len() * 8 + (8 - first.leading_zeros() as usize),
    }
}

/// Why a certificate signature check refused to pass. Every variant is a
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigVerifyError {
    /// Signature algorithm OID outside the supported surface (including the
    UnsupportedAlg,
    /// SPKI key type does not fit the signature algorithm (RSA sig + EC key…).
    KeyTypeMismatch,
    /// SPKI key material malformed for the algorithm (short RSA modulus,
    MalformedKey,
    /// Signature blob malformed for the scheme (lengths, DER shape).
    MalformedSignature,
    /// Cryptographic verification failed — the bytes do not authenticate.
    VerifyFailed,
}

/// Verify the signature of one certificate against the ISSUER's public key.
pub fn verify_certificate_signature(
    sig_alg: &[u8],
    tbs: &[u8],
    signature: &[u8],
    key: &SpkiKey<'_>,
) -> Result<(), SigVerifyError> {
    if oid_is(sig_alg, OID_RSA_PSS) {
        // Explicit reject (see module docs): parameters-driven scheme.
        return Err(SigVerifyError::UnsupportedAlg);
    }
    if oid_is(sig_alg, OID_SHA256_WITH_RSA) {
        return verify_rsa_pkcs1::<Sha256>(tbs, signature, key);
    }
    if oid_is(sig_alg, OID_SHA384_WITH_RSA) {
        return verify_rsa_pkcs1::<Sha384>(tbs, signature, key);
    }
    if oid_is(sig_alg, OID_SHA512_WITH_RSA) {
        return verify_rsa_pkcs1::<Sha512>(tbs, signature, key);
    }
    if oid_is(sig_alg, OID_ECDSA_WITH_SHA256) {
        return match key {
            SpkiKey::EcP256 { point } => verify_ecdsa_p256(point, tbs, signature),
            _ => Err(SigVerifyError::KeyTypeMismatch),
        };
    }
    if oid_is(sig_alg, OID_ECDSA_WITH_SHA384) {
        return match key {
            SpkiKey::EcP384 { point } => verify_ecdsa_p384(point, tbs, signature),
            _ => Err(SigVerifyError::KeyTypeMismatch),
        };
    }
    if oid_is(sig_alg, OID_ED25519) {
        return match key {
            SpkiKey::Ed25519 { key: pk } => verify_ed25519(pk, tbs, signature),
            _ => Err(SigVerifyError::KeyTypeMismatch),
        };
    }
    Err(SigVerifyError::UnsupportedAlg)
}

/// Verify a TLS 1.3 `CertificateVerify` signature: dispatch on the
pub fn verify_certificate_verify_signature(
    scheme: Tls13Scheme,
    message: &[u8],
    signature: &[u8],
    key: &SpkiKey<'_>,
) -> Result<(), SigVerifyError> {
    match scheme {
        Tls13Scheme::EcdsaSecp256r1Sha256 => match key {
            SpkiKey::EcP256 { point } => verify_ecdsa_p256(point, message, signature),
            _ => Err(SigVerifyError::KeyTypeMismatch),
        },
        Tls13Scheme::EcdsaSecp384r1Sha384 => match key {
            SpkiKey::EcP384 { point } => verify_ecdsa_p384(point, message, signature),
            _ => Err(SigVerifyError::KeyTypeMismatch),
        },
        Tls13Scheme::Ed25519 => match key {
            SpkiKey::Ed25519 { key: pk } => verify_ed25519(pk, message, signature),
            _ => Err(SigVerifyError::KeyTypeMismatch),
        },
        Tls13Scheme::RsaPssRsaeSha256 => verify_rsa_pss::<Sha256>(message, signature, key),
        Tls13Scheme::RsaPssRsaeSha384 => verify_rsa_pss::<Sha384>(message, signature, key),
        Tls13Scheme::RsaPssRsaeSha512 => verify_rsa_pss::<Sha512>(message, signature, key),
    }
}

/// Compare an OID against a known content-byte constant (`x509::oid_is`
fn oid_is(oid: &[u8], known: &[u8]) -> bool {
    oid == known
}

/// RSASSA-PKCS1-v1_5 verification for one digest width.
fn verify_rsa_pkcs1<D>(
    tbs: &[u8],
    signature: &[u8],
    key: &SpkiKey<'_>,
) -> Result<(), SigVerifyError>
where
    D: Digest + const_oid::AssociatedOid,
{
    let SpkiKey::Rsa { n, e } = key else {
        return Err(SigVerifyError::KeyTypeMismatch);
    };
    // Empty/oversized-INTEGER encodings are already rejected by the parser;
    // is below 2048 bits and must be rejected.
    if modulus_bits(n) < RSA_MIN_MODULUS_BITS {
        return Err(SigVerifyError::MalformedKey);
    }
    let modulus = rsa::BigUint::from_bytes_be(n);
    let exponent = rsa::BigUint::from_bytes_be(e);
    let public =
        rsa::RsaPublicKey::new(modulus, exponent).map_err(|_| SigVerifyError::MalformedKey)?;
    let verifying = rsa::pkcs1v15::VerifyingKey::<D>::new(public);
    let sig = rsa::pkcs1v15::Signature::try_from(signature)
        .map_err(|_| SigVerifyError::MalformedSignature)?;
    use rsa::signature::Verifier;
    verifying
        .verify(tbs, &sig)
        .map_err(|_| SigVerifyError::VerifyFailed)
}

/// ECDSA (P-256) verification. The certificate carries a DER-encoded
fn verify_ecdsa_p256(point: &[u8], tbs: &[u8], signature: &[u8]) -> Result<(), SigVerifyError> {
    let verifying = p256::ecdsa::VerifyingKey::from_sec1_bytes(point)
        .map_err(|_| SigVerifyError::MalformedKey)?;
    let sig = p256::ecdsa::Signature::from_der(signature)
        .map_err(|_| SigVerifyError::MalformedSignature)?;
    use signature::Verifier;
    verifying
        .verify(tbs, &sig)
        .map_err(|_| SigVerifyError::VerifyFailed)
}

/// ECDSA (P-384) verification — same shape as P-256.
fn verify_ecdsa_p384(point: &[u8], tbs: &[u8], signature: &[u8]) -> Result<(), SigVerifyError> {
    let verifying = p384::ecdsa::VerifyingKey::from_sec1_bytes(point)
        .map_err(|_| SigVerifyError::MalformedKey)?;
    let sig = p384::ecdsa::Signature::from_der(signature)
        .map_err(|_| SigVerifyError::MalformedSignature)?;
    use signature::Verifier;
    verifying
        .verify(tbs, &sig)
        .map_err(|_| SigVerifyError::VerifyFailed)
}

/// Pure Ed25519 verification (RFC 8410): 32-byte key, 64-byte signature,
fn verify_ed25519(pk: &[u8], tbs: &[u8], signature: &[u8]) -> Result<(), SigVerifyError> {
    let pk: [u8; 32] = <[u8; 32]>::try_from(pk).map_err(|_| SigVerifyError::MalformedKey)?;
    let verifying =
        ed25519_dalek::VerifyingKey::from_bytes(&pk).map_err(|_| SigVerifyError::MalformedKey)?;
    let sig = ed25519_dalek::Signature::from_slice(signature)
        .map_err(|_| SigVerifyError::MalformedSignature)?;
    use signature::Verifier;
    verifying
        .verify(tbs, &sig)
        .map_err(|_| SigVerifyError::VerifyFailed)
}

/// RSASSA-PSS verification for one digest width — the TLS 1.3
fn verify_rsa_pss<D>(
    message: &[u8],
    signature: &[u8],
    key: &SpkiKey<'_>,
) -> Result<(), SigVerifyError>
where
    D: Digest + sha2::digest::FixedOutputReset,
{
    let SpkiKey::Rsa { n, e } = key else {
        return Err(SigVerifyError::KeyTypeMismatch);
    };
    // Same modulus floor as the PKCS1-v1_5 path: TLS does not make a weak
    if modulus_bits(n) < RSA_MIN_MODULUS_BITS {
        return Err(SigVerifyError::MalformedKey);
    }
    let modulus = rsa::BigUint::from_bytes_be(n);
    let exponent = rsa::BigUint::from_bytes_be(e);
    let public =
        rsa::RsaPublicKey::new(modulus, exponent).map_err(|_| SigVerifyError::MalformedKey)?;
    let verifying = rsa::pss::VerifyingKey::<D>::new(public);
    let sig =
        rsa::pss::Signature::try_from(signature).map_err(|_| SigVerifyError::MalformedSignature)?;
    use rsa::signature::Verifier;
    verifying
        .verify(message, &sig)
        .map_err(|_| SigVerifyError::VerifyFailed)
}

// ───────────────────────────── self-tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid-looking RSA SPKI shape for dispatch tests (short modulus —
    /// must be rejected by the size gate before any math).
    #[test]
    fn short_rsa_modulus_rejected() {
        let key = SpkiKey::Rsa {
            n: &[0xc1; 16], // 127 bits — far below the 2048-bit gate
            e: &[0x01, 0x00, 0x01],
        };
        assert_eq!(
            verify_certificate_signature(OID_SHA256_WITH_RSA, &[0u8; 8], &[0u8; 32], &key),
            Err(SigVerifyError::MalformedKey)
        );
    }

    /// The modulus floor is the ACTUAL bit length, not the byte length: a
    /// documented 2048-bit floor and must be rejected, while an exactly
    #[test]
    fn modulus_floor_is_bit_exact() {
        // 256 bytes, top byte 0x01 → 2041 bits: BELOW the floor.
        let below = SpkiKey::Rsa {
            n: &[0x01; 256],
            e: &[0x01, 0x00, 0x01],
        };
        assert_eq!(
            verify_certificate_signature(OID_SHA256_WITH_RSA, &[0u8; 8], &[0u8; 256], &below),
            Err(SigVerifyError::MalformedKey)
        );
        // 255 bytes, top byte 0xFF → 2040 bits: BELOW the floor (byte-length
        let short = SpkiKey::Rsa {
            n: &[0xff; 255],
            e: &[0x01, 0x00, 0x01],
        };
        assert_eq!(
            verify_certificate_signature(OID_SHA256_WITH_RSA, &[0u8; 8], &[0u8; 256], &short),
            Err(SigVerifyError::MalformedKey)
        );
        // Exactly 2048 bits, odd (a key rsa would even construct): the gate
        let mut n_exact = [0x01u8; 256];
        n_exact[0] = 0x80; // top bit set → exactly 2048 bits; last byte 0x01 → odd
        let exact = SpkiKey::Rsa {
            n: &n_exact,
            e: &[0x01, 0x00, 0x01],
        };
        assert_ne!(
            verify_certificate_signature(OID_SHA256_WITH_RSA, &[0u8; 8], &[0u8; 256], &exact),
            Err(SigVerifyError::MalformedKey)
        );
    }

    /// OID → key-type mismatch is a hard error, never a lax try.
    #[test]
    fn key_type_mismatches() {
        let ec = SpkiKey::EcP256 { point: &[0u8; 65] };
        assert_eq!(
            verify_certificate_signature(OID_SHA256_WITH_RSA, &[0u8; 8], &[0u8; 32], &ec),
            Err(SigVerifyError::KeyTypeMismatch)
        );
        let rsa = SpkiKey::Rsa {
            n: &[0xc1; 256],
            e: &[0x01, 0x00, 0x01],
        };
        assert_eq!(
            verify_certificate_signature(OID_ECDSA_WITH_SHA256, &[0u8; 8], &[0u8; 8], &rsa),
            Err(SigVerifyError::KeyTypeMismatch)
        );
        assert_eq!(
            verify_certificate_signature(OID_ED25519, &[0u8; 8], &[0u8; 64], &rsa),
            Err(SigVerifyError::KeyTypeMismatch)
        );
    }

    /// RSA-PSS and unknown OIDs are rejected without touching the key.
    #[test]
    fn unsupported_algorithms() {
        let key = SpkiKey::Rsa {
            n: &[0xc1; 256],
            e: &[0x01, 0x00, 0x01],
        };
        assert_eq!(
            verify_certificate_signature(OID_RSA_PSS, &[0u8; 8], &[0u8; 32], &key),
            Err(SigVerifyError::UnsupportedAlg)
        );
        assert_eq!(
            verify_certificate_signature(&[0x2a, 0x85, 0x00], &[0u8; 8], &[0u8; 32], &key),
            Err(SigVerifyError::UnsupportedAlg)
        );
        assert_eq!(
            verify_certificate_signature(&[], &[0u8; 8], &[0u8; 32], &key),
            Err(SigVerifyError::UnsupportedAlg)
        );
    }

    /// Signature-blob shape errors for Ed25519: key must be 32 bytes and the
    #[test]
    fn ed25519_shape_errors() {
        let key = SpkiKey::Ed25519 { key: &[0u8; 31] };
        assert_eq!(
            verify_certificate_signature(OID_ED25519, &[0u8; 8], &[0u8; 64], &key),
            Err(SigVerifyError::MalformedKey)
        );
        let key = SpkiKey::Ed25519 { key: &[0u8; 32] };
        assert_eq!(
            verify_certificate_signature(OID_ED25519, &[0u8; 8], &[0u8; 63], &key),
            Err(SigVerifyError::MalformedSignature)
        );
    }
}
