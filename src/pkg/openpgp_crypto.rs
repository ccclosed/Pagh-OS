//! Криптографические примитивы для чистого OpenPGP-верификатора (issue #32).
//! * **RSA** (public-key algo 1/3): PKCS#1 v1.5 с DigestInfo-префиксом, через
//!   Две ловушки: MPI подписи должен быть **дополнен слева до байтовой длины
//! подписи. [`sha1`] поэтому реализует RFC 3174 локально. Это никогда не хеш

#![allow(dead_code)]

use alloc::vec::Vec;

use rsa::traits::PublicKeyParts;
use sha2::{Digest, Sha256, Sha384, Sha512};

/// Minimum RSA modulus accepted (bits).
pub const RSA_MIN_MODULUS_BITS: usize = 2048;
/// Maximum RSA modulus: `rsa::RsaPublicKey::MAX_SIZE` is 4096 bits, so anything
pub const RSA_MAX_MODULUS_BITS: usize = 4096;

/// Signature-verification failure. Kept narrow on purpose: callers map it onto
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    /// The RSA modulus is below [`RSA_MIN_MODULUS_BITS`].
    KeyTooSmall,
    /// The RSA modulus exceeds [`RSA_MAX_MODULUS_BITS`].
    KeyTooLarge,
    /// Key material the backend rejected (bad point, non-invertible/exponent
    MalformedKey,
    /// Signature MPIs longer than the key size, or the wrong count for the algo.
    MalformedSignature,
    /// Mathematically valid encoding, wrong signature (or wrong key).
    VerifyFailed,
    /// Curve OID not supported by the compiled-in backends.
    UnsupportedCurve,
}

/// Hash algorithm identifiers (RFC 9580 §9.4) supported by the verifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgo {
    /// id 8 — SHA-256.
    Sha256,
    /// id 9 — SHA-384.
    Sha384,
    /// id 10 — SHA-512.
    Sha512,
}

impl HashAlgo {
    /// Map an OpenPGP hash-algorithm octet to a supported algorithm.
    pub fn from_id(id: u8) -> Option<HashAlgo> {
        match id {
            8 => Some(HashAlgo::Sha256),
            9 => Some(HashAlgo::Sha384),
            10 => Some(HashAlgo::Sha512),
            _ => None,
        }
    }

    /// The OpenPGP hash-algorithm octet (feeds the `Hash:` armor header check).
    pub fn id(self) -> u8 {
        match self {
            HashAlgo::Sha256 => 8,
            HashAlgo::Sha384 => 9,
            HashAlgo::Sha512 => 10,
        }
    }

    /// Digest length in octets.
    pub fn size(self) -> usize {
        match self {
            HashAlgo::Sha256 => 32,
            HashAlgo::Sha384 => 48,
            HashAlgo::Sha512 => 64,
        }
    }
}

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&h.finalize());
    out
}

/// Compute the v4 signature digest `H` over `parts || hashed_portion || trailer`.
pub fn v4_digest(alg: HashAlgo, parts: &[&[u8]], hashed_portion: &[u8]) -> Vec<u8> {
    // be32 length of the hashed portion; the parser bounds it far below 2^32.
    let len = (hashed_portion.len() as u32).to_be_bytes();
    let trailer = [0x04u8, 0xFF];
    match alg {
        HashAlgo::Sha256 => {
            let mut h = Sha256::new();
            for p in parts {
                h.update(p);
            }
            h.update(hashed_portion);
            h.update(trailer);
            h.update(len);
            h.finalize().to_vec()
        }
        HashAlgo::Sha384 => {
            let mut h = Sha384::new();
            for p in parts {
                h.update(p);
            }
            h.update(hashed_portion);
            h.update(trailer);
            h.update(len);
            h.finalize().to_vec()
        }
        HashAlgo::Sha512 => {
            let mut h = Sha512::new();
            for p in parts {
                h.update(p);
            }
            h.update(hashed_portion);
            h.update(trailer);
            h.update(len);
            h.finalize().to_vec()
        }
    }
}

/// The CTB GnuPG hashes a public key/subkey with: `0x99 || be16(len) || body`.
pub const KEY_HASH_HEADER: u8 = 0x99;

/// The legacy GnuPG `user ID packet` framing byte used by certification hashes:
pub const USERID_HASH_HEADER: u8 = 0xB4;

/// Append `key_body` in the hashed form (`0x99 || be16(len) || body`).
fn push_hashed_key(out: &mut Vec<u8>, key_body: &[u8]) {
    out.push(KEY_HASH_HEADER);
    out.extend_from_slice(&(key_body.len() as u16).to_be_bytes());
    out.extend_from_slice(key_body);
}

/// Digest of a signature made *directly over a key* (type 0x1F) or of a key
pub fn key_digest(alg: HashAlgo, key_body: &[u8], hashed_portion: &[u8]) -> Vec<u8> {
    let mut pre: Vec<u8> = Vec::with_capacity(key_body.len() + 3);
    push_hashed_key(&mut pre, key_body);
    v4_digest(alg, &[&pre], hashed_portion)
}

/// Digest of a subkey binding (0x18) or subkey revocation (0x28):
pub fn key_pair_digest(
    alg: HashAlgo,
    primary_body: &[u8],
    subkey_body: &[u8],
    hashed_portion: &[u8],
) -> Vec<u8> {
    let mut pre: Vec<u8> = Vec::with_capacity(primary_body.len() + subkey_body.len() + 6);
    push_hashed_key(&mut pre, primary_body);
    push_hashed_key(&mut pre, subkey_body);
    v4_digest(alg, &[&pre], hashed_portion)
}

/// Digest of a User ID certification (0x10–0x13):
pub fn certification_digest(
    alg: HashAlgo,
    key_body: &[u8],
    uid: &[u8],
    hashed_portion: &[u8],
) -> Vec<u8> {
    let mut pre: Vec<u8> = Vec::with_capacity(key_body.len() + uid.len() + 8);
    push_hashed_key(&mut pre, key_body);
    pre.push(USERID_HASH_HEADER);
    pre.extend_from_slice(&(uid.len() as u32).to_be_bytes());
    pre.extend_from_slice(uid);
    v4_digest(alg, &[&pre], hashed_portion)
}

/// Number of significant bits in a big-endian magnitude without leading zeros.
fn bit_len(bytes: &[u8]) -> usize {
    let trimmed = trim_zeros(bytes);
    match trimmed.first() {
        None => 0,
        Some(&first) => {
            let leading = first.leading_zeros() as usize;
            (trimmed.len() - 1) * 8 + (8 - leading)
        }
    }
}

/// Strip leading zero octets (MPIs are transmitted without them, but a redundant
/// zero must not change the value or the byte size the signature is padded to).
fn trim_zeros(bytes: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < bytes.len() && bytes[i] == 0 {
        i += 1;
    }
    &bytes[i..]
}

/// Left-pad `value` with zeros to `len` octets; `None` if it does not fit.
fn left_pad(value: &[u8], len: usize) -> Option<Vec<u8>> {
    let v = trim_zeros(value);
    if v.len() > len {
        return None;
    }
    let mut out = alloc::vec![0u8; len];
    out[len - v.len()..].copy_from_slice(v);
    Some(out)
}

/// RSA PKCS#1 v1.5 verification over the pre-computed digest `H`.
pub fn verify_rsa(
    n: &[u8],
    e: &[u8],
    alg: HashAlgo,
    digest: &[u8],
    sig: &[u8],
) -> Result<(), CryptoError> {
    let bits = bit_len(n);
    if bits < RSA_MIN_MODULUS_BITS {
        return Err(CryptoError::KeyTooSmall);
    }
    if bits > RSA_MAX_MODULUS_BITS {
        return Err(CryptoError::KeyTooLarge);
    }
    if digest.len() != alg.size() {
        return Err(CryptoError::MalformedSignature);
    }
    let modulus = rsa::BigUint::from_bytes_be(trim_zeros(n));
    let exponent = rsa::BigUint::from_bytes_be(trim_zeros(e));
    let public =
        rsa::RsaPublicKey::new(modulus, exponent).map_err(|_| CryptoError::MalformedKey)?;
    let k = public.size();
    let sig = left_pad(sig, k).ok_or(CryptoError::MalformedSignature)?;
    let scheme = match alg {
        HashAlgo::Sha256 => rsa::Pkcs1v15Sign::new::<Sha256>(),
        HashAlgo::Sha384 => rsa::Pkcs1v15Sign::new::<Sha384>(),
        HashAlgo::Sha512 => rsa::Pkcs1v15Sign::new::<Sha512>(),
    };
    public
        .verify(scheme, digest, &sig)
        .map_err(|_| CryptoError::VerifyFailed)
}

/// Ed25519 (OpenPGP algo 22) verification. `point` is the 32-octet public key
pub fn verify_ed25519(point: &[u8], digest: &[u8], r: &[u8], s: &[u8]) -> Result<(), CryptoError> {
    let key: [u8; 32] = <[u8; 32]>::try_from(point).map_err(|_| CryptoError::MalformedKey)?;
    let verifying =
        ed25519_dalek::VerifyingKey::from_bytes(&key).map_err(|_| CryptoError::MalformedKey)?;
    let r = left_pad(r, 32).ok_or(CryptoError::MalformedSignature)?;
    let s = left_pad(s, 32).ok_or(CryptoError::MalformedSignature)?;
    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&r);
    sig[32..].copy_from_slice(&s);
    let sig = ed25519_dalek::Signature::from_bytes(&sig);
    // `verify_strict` additionally rejects non-canonical S and small-order
    verifying
        .verify_strict(digest, &sig)
        .map_err(|_| CryptoError::VerifyFailed)
}

/// ECDSA (P-256) verification over the digest `H`.
pub fn verify_ecdsa_p256(
    point: &[u8],
    digest: &[u8],
    r: &[u8],
    s: &[u8],
) -> Result<(), CryptoError> {
    use signature::hazmat::PrehashVerifier;
    let verifying =
        p256::ecdsa::VerifyingKey::from_sec1_bytes(point).map_err(|_| CryptoError::MalformedKey)?;
    let r = left_pad(r, 32).ok_or(CryptoError::MalformedSignature)?;
    let s = left_pad(s, 32).ok_or(CryptoError::MalformedSignature)?;
    let mut raw = [0u8; 64];
    raw[..32].copy_from_slice(&r);
    raw[32..].copy_from_slice(&s);
    let sig =
        p256::ecdsa::Signature::from_slice(&raw).map_err(|_| CryptoError::MalformedSignature)?;
    // `verify_prehash` truncates/zero-extends the digest to the field size
    verifying
        .verify_prehash(digest, &sig)
        .map_err(|_| CryptoError::VerifyFailed)
}

/// ECDSA (P-384) verification over the digest `H` — same shape as P-256.
pub fn verify_ecdsa_p384(
    point: &[u8],
    digest: &[u8],
    r: &[u8],
    s: &[u8],
) -> Result<(), CryptoError> {
    use signature::hazmat::PrehashVerifier;
    let verifying =
        p384::ecdsa::VerifyingKey::from_sec1_bytes(point).map_err(|_| CryptoError::MalformedKey)?;
    let r = left_pad(r, 48).ok_or(CryptoError::MalformedSignature)?;
    let s = left_pad(s, 48).ok_or(CryptoError::MalformedSignature)?;
    let mut raw = [0u8; 96];
    raw[..48].copy_from_slice(&r);
    raw[48..].copy_from_slice(&s);
    let sig =
        p384::ecdsa::Signature::from_slice(&raw).map_err(|_| CryptoError::MalformedSignature)?;
    verifying
        .verify_prehash(digest, &sig)
        .map_err(|_| CryptoError::VerifyFailed)
}

// ── SHA-1 (fingerprints only — see the module docs) ───────────────────────────

const SHA1_INIT: [u32; 5] = [
    0x6745_2301,
    0xEFCD_AB89,
    0x98BA_DCFE,
    0x1032_5476,
    0xC3D2_E1F0,
];

/// Streaming SHA-1 (RFC 3174). Used for OpenPGP v4 fingerprints only.
#[derive(Clone)]
pub struct Sha1 {
    h: [u32; 5],
    block: [u8; 64],
    used: usize,
    total: u64,
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1 {
    /// A fresh SHA-1 state.
    pub fn new() -> Sha1 {
        Sha1 {
            h: SHA1_INIT,
            block: [0u8; 64],
            used: 0,
            total: 0,
        }
    }

    /// Absorb `data`.
    pub fn update(&mut self, data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        let mut rest = data;

        if self.used > 0 {
            let need = 64 - self.used;
            let take = core::cmp::min(need, rest.len());
            self.block[self.used..self.used + take].copy_from_slice(&rest[..take]);
            self.used += take;
            rest = &rest[take..];
            if self.used == 64 {
                let block = self.block;
                self.compress(&block);
                self.used = 0;
            }
        }

        while rest.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&rest[..64]);
            self.compress(&block);
            rest = &rest[64..];
        }

        if !rest.is_empty() {
            self.block[..rest.len()].copy_from_slice(rest);
            self.used = rest.len();
        }
    }

    /// Finish and return the 20-octet digest.
    pub fn finish(mut self) -> [u8; 20] {
        let bits = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.used != 56 {
            self.update(&[0x00]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 20];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) =
            (self.h[0], self.h[1], self.h[2], self.h[3], self.h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }
}

/// One-shot SHA-1.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finish()
}

/// OpenPGP v4 fingerprint of a public key / subkey packet body:
pub fn v4_fingerprint(body: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(&[0x99]);
    h.update(&(body.len() as u16).to_be_bytes());
    h.update(body);
    h.finish()
}
