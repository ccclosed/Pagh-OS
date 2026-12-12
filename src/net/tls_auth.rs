//! Одноразовая TLS 1.3 server authentication (серия issue #14) — слой решения,
//! Чистый `core` + `alloc`, panic-free, самодостаточный: без сервисов ядра, RNG и

use alloc::vec::Vec;

use super::hostname::{hostname_matches, ip_matches, is_ip_literal, parse_ipv4_literal};
use super::tls_chain::{verify_chain, ChainError, TrustAnchor};
use super::tls_verify::{verify_certificate_verify_signature, SigVerifyError, TLS13_CTX_SERVER_CV};
use super::x509::{find_extension, parse_certificate, san_names, SpkiKey, OID_EXT_SAN};

// The scheme enum lives in `tls_verify`, next to the backends it dispatches to,
// accepted set must not be able to drift between the layers.
pub use super::tls_verify::Tls13Scheme;

/// The leaf certificate's public key, copied into owned memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeafKey {
    /// rsaEncryption: modulus and exponent (big-endian, sign-stripped).
    Rsa { n: Vec<u8>, e: Vec<u8> },
    /// EC P-256 uncompressed point (65 B).
    EcP256 { point: Vec<u8> },
    /// EC P-384 uncompressed point (97 B).
    EcP384 { point: Vec<u8> },
    /// Ed25519 raw 32-byte public key.
    Ed25519 { key: Vec<u8> },
}

impl LeafKey {
    /// Copy a parsed SPKI key into owned bytes; `None` for keys outside the
    /// supported surface (the handshake must fail, not defer to a later step).
    pub fn from_spki(key: &SpkiKey<'_>) -> Option<LeafKey> {
        match *key {
            SpkiKey::Rsa { n, e } => Some(LeafKey::Rsa {
                n: n.to_vec(),
                e: e.to_vec(),
            }),
            SpkiKey::EcP256 { point } => Some(LeafKey::EcP256 {
                point: point.to_vec(),
            }),
            SpkiKey::EcP384 { point } => Some(LeafKey::EcP384 {
                point: point.to_vec(),
            }),
            SpkiKey::Ed25519 { key } => Some(LeafKey::Ed25519 { key: key.to_vec() }),
            SpkiKey::Unsupported => None,
        }
    }

    /// Borrow back as a [`SpkiKey`] (for the signature backends, which speak
    pub fn as_spki(&self) -> SpkiKey<'_> {
        match self {
            LeafKey::Rsa { n, e } => SpkiKey::Rsa { n, e },
            LeafKey::EcP256 { point } => SpkiKey::EcP256 { point },
            LeafKey::EcP384 { point } => SpkiKey::EcP384 { point },
            LeafKey::Ed25519 { key } => SpkiKey::Ed25519 { key },
        }
    }
}

/// What `verify_certificate` hands to the `CertificateVerify` step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAuth {
    /// The verified leaf's public key — the only key allowed to sign the
    pub leaf_key: LeafKey,
}

/// Why the server failed authentication. Every variant is a hard reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// The certificate chain did not validate (wraps the chain builder's
    Chain(ChainError),
    /// No connection-target hostname was configured — nothing to authorize
    NoHostname,
    /// The certificate does not authorize the connection target: no SAN
    HostnameMismatch,
    /// The leaf's key algorithm is outside the supported verification
    UnsupportedLeafKey,
}

/// Authenticate a TLS 1.3 server: chain validation + hostname authorization
/// the caller MUST still run that step (a valid chain with a bogus
pub fn authenticate_server(
    entries: &[&[u8]],
    host: Option<&str>,
    anchors: &[TrustAnchor<'_>],
    now: i64,
) -> Result<ServerAuth, AuthError> {
    // Empty entry list: nothing to authenticate (the chain layer would also
    let first = match entries.first() {
        Some(e) => e,
        None => return Err(AuthError::Chain(ChainError::IncompleteChain)),
    };

    // 1. CHAIN. Concatenate the entries into the layout verify_chain expects
    let mut der = Vec::with_capacity(entries.iter().map(|e| e.len()).sum());
    for entry in entries {
        der.extend_from_slice(entry);
    }
    verify_chain(anchors, &der, now).map_err(AuthError::Chain)?;

    // 2. HOSTNAME. The leaf (first entry) must authorize the connection
    let host = match host {
        Some(h) => h,
        None => return Err(AuthError::NoHostname),
    };
    authorize_hostname(first, host.as_bytes())?;

    // 3. LEAF KEY. Copy the verified leaf's public key for the
    let (leaf, _) =
        parse_certificate(first).map_err(|_| AuthError::Chain(ChainError::IncompleteChain))?;
    let leaf_key = LeafKey::from_spki(&leaf.spki.key).ok_or(AuthError::UnsupportedLeafKey)?;

    Ok(ServerAuth { leaf_key })
}

/// RFC 6125 authorization of `host` against the leaf's SAN entries.
fn authorize_hostname(leaf_der: &[u8], host: &[u8]) -> Result<(), AuthError> {
    let (leaf, _) =
        parse_certificate(leaf_der).map_err(|_| AuthError::Chain(ChainError::IncompleteChain))?;
    // Collect the SAN GeneralNames; a missing extension or a malformed one
    let mut entries: Vec<super::x509::San<'_>> = Vec::new();
    if let Ok(Some(octets)) = find_extension(&leaf, OID_EXT_SAN) {
        if let Ok(iter) = san_names(octets) {
            // A malformed individual GeneralName stops the walk: the peer
            for item in iter {
                match item {
                    Ok(san) => entries.push(san),
                    Err(_) => {
                        entries.clear();
                        break;
                    }
                }
            }
        }
    }

    let matched = if is_ip_literal(host) {
        // An IPv4 target compares as raw octets against iPAddress entries.
        match parse_ipv4_literal(host) {
            Some(octets) => entries.iter().any(|san| match san {
                super::x509::San::Ip(raw) => ip_matches(&octets, raw),
                _ => false,
            }),
            None => false,
        }
    } else {
        entries.iter().any(|san| match san {
            super::x509::San::Dns(name) => hostname_matches(host, name),
            _ => false,
        })
    };

    if matched {
        Ok(())
    } else {
        Err(AuthError::HostnameMismatch)
    }
}

/// Build the exact message a TLS 1.3 server signs in its `CertificateVerify`
pub fn certificate_verify_message(transcript_hash: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(64 + TLS13_CTX_SERVER_CV.len() + transcript_hash.len());
    msg.extend_from_slice(&[0x20u8; 64]);
    msg.extend_from_slice(TLS13_CTX_SERVER_CV);
    msg.extend_from_slice(transcript_hash);
    msg
}

/// Verify the handshake's `CertificateVerify` against the authenticated leaf
///   `transcript_hash` must have: the transcript hash comes from the suite,
/// transcript hash must have the negotiated suite's width (otherwise the
/// the signature must verify over the exact RFC 8446 §4.4.3 message. No path
pub fn verify_certificate_verify(
    scheme: Tls13Scheme,
    cipher_suite_hash_len: usize,
    transcript_hash: &[u8],
    signature: &[u8],
    key: &LeafKey,
) -> Result<(), SigVerifyError> {
    if transcript_hash.len() != cipher_suite_hash_len {
        // Structural: hash of the wrong width for the suite that was
        return Err(SigVerifyError::MalformedSignature);
    }
    let msg = certificate_verify_message(transcript_hash);
    verify_certificate_verify_signature(scheme, &msg, signature, &key.as_spki())
}

// ───────────────────────────── self-tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// The RFC 8446 §4.4.3 message layout: 64 spaces + context string +
    #[test]
    fn certificate_verify_message_layout() {
        let hash = [0xabu8; 32];
        let msg = certificate_verify_message(&hash);
        assert_eq!(msg.len(), 64 + 34 + 32);
        assert!(msg[..64].iter().all(|&b| b == 0x20));
        assert_eq!(&msg[64..98], b"TLS 1.3, server CertificateVerify\0");
        assert_eq!(&msg[98..], &hash[..]);
    }

    /// The transcript hash is gated on the NEGOTIATED CIPHER SUITE's hash
    #[test]
    fn hash_length_gated_by_cipher_suite() {
        let key = LeafKey::Ed25519 { key: vec![0u8; 32] };
        // Suite hash is 32; a 48-byte "transcript hash" cannot be one.
        assert_eq!(
            verify_certificate_verify(Tls13Scheme::Ed25519, 32, &[0u8; 48], &[0u8; 64], &key),
            Err(SigVerifyError::MalformedSignature)
        );
    }

    /// A SHA-384/512-*scheme* is NOT refused for being wider than the
    /// hash with the scheme's digest, so such a leaf must reach the signature
    #[test]
    fn wide_scheme_reaches_signature_check() {
        let key = LeafKey::EcP384 {
            point: vec![0u8; 97],
        };
        let err = verify_certificate_verify(
            Tls13Scheme::EcdsaSecp384r1Sha384,
            32, // Aes128GcmSha256 transcript hash
            &[0u8; 32],
            &[0u8; 104],
            &key,
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                SigVerifyError::MalformedKey | SigVerifyError::MalformedSignature
            ),
            "wide scheme must reach the backend, got {err:?}"
        );
    }
}
