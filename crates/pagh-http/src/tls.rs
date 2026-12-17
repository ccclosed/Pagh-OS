use super::{response, tls_auth, tls_chain::TrustAnchor, tls_verify::Tls13Scheme, FetchError};
use embedded_tls::{
    Aes128GcmSha256, CertificateEntryRef, CertificateRef, CertificateVerifyRef, CryptoProvider,
    SignatureScheme, TlsConfig, TlsContext, TlsError, TlsVerifier,
};
use sha2::Digest;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct Socket(TcpStream);
impl embedded_io::ErrorType for Socket {
    type Error = io::Error;
}
impl embedded_io::Read for Socket {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }
}
impl embedded_io::Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn entropy(bytes: &mut [u8]) -> io::Result<()> {
    let mut done = 0;
    while done < bytes.len() {
        // SAFETY: getrandom writes only within the remaining live slice.
        let n =
            unsafe { libc::getrandom(bytes[done..].as_mut_ptr().cast(), bytes.len() - done, 0) };
        if n < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "getrandom made no progress",
            ));
        }
        done += n as usize;
    }
    Ok(())
}

struct Rng;
impl rand_core::RngCore for Rng {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0; 4];
        self.fill_bytes(&mut b);
        u32::from_le_bytes(b)
    }
    fn next_u64(&mut self) -> u64 {
        let mut b = [0; 8];
        self.fill_bytes(&mut b);
        u64::from_le_bytes(b)
    }
    fn fill_bytes(&mut self, bytes: &mut [u8]) {
        // RngCore has infallible methods: terminate this process if entropy is lost.
        // No fallback PRNG and no application bytes are sent after this failure.
        entropy(bytes).expect("ppkg: OS entropy unavailable");
    }
    fn try_fill_bytes(&mut self, bytes: &mut [u8]) -> Result<(), rand_core::Error> {
        entropy(bytes).map_err(|_| {
            rand_core::Error::from(
                core::num::NonZeroU32::new(rand_core::Error::CUSTOM_START).unwrap(),
            )
        })
    }
}
impl rand_core::CryptoRng for Rng {}

struct Verifier {
    host: String,
    leaf: Option<tls_auth::LeafKey>,
    transcript: Vec<u8>,
    verified: Arc<AtomicBool>,
}
impl TlsVerifier<Aes128GcmSha256> for Verifier {
    fn set_hostname_verification(&mut self, host: &str) -> Result<(), TlsError> {
        if host != self.host {
            return Err(TlsError::InvalidCertificate);
        }
        Ok(())
    }
    fn verify_certificate(
        &mut self,
        transcript: &<Aes128GcmSha256 as embedded_tls::TlsCipherSuite>::Hash,
        certificate: CertificateRef,
    ) -> Result<(), TlsError> {
        self.verified.store(false, Ordering::Release);
        self.leaf = None;
        let entries: Result<Vec<&[u8]>, TlsError> = certificate
            .entries
            .iter()
            .map(|entry| match entry {
                CertificateEntryRef::X509(der) => Ok(*der),
                _ => Err(TlsError::InvalidCertificate),
            })
            .collect();
        let mut anchors = Vec::new();
        for (_, der) in super::ca_bundle::CA_BUNDLE {
            let (cert, rest) =
                super::x509::parse_certificate(der).map_err(|_| TlsError::InvalidCertificate)?;
            if !rest.is_empty() {
                return Err(TlsError::InvalidCertificate);
            }
            anchors.push(TrustAnchor {
                subject: cert.subject,
                key: cert.spki.key,
            });
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| TlsError::InvalidCertificate)?
            .as_secs();
        let now = i64::try_from(now).map_err(|_| TlsError::InvalidCertificate)?;
        let auth = tls_auth::authenticate_server(&entries?, Some(&self.host), &anchors, now)
            .map_err(|_| TlsError::InvalidCertificate)?;
        self.leaf = Some(auth.leaf_key);
        self.transcript = transcript.clone().finalize().to_vec();
        Ok(())
    }
    fn verify_signature(&mut self, verify: CertificateVerifyRef) -> Result<(), TlsError> {
        let scheme = match verify.signature_scheme {
            SignatureScheme::EcdsaSecp256r1Sha256 => Tls13Scheme::EcdsaSecp256r1Sha256,
            SignatureScheme::EcdsaSecp384r1Sha384 => Tls13Scheme::EcdsaSecp384r1Sha384,
            SignatureScheme::Ed25519 => Tls13Scheme::Ed25519,
            SignatureScheme::RsaPssRsaeSha256 => Tls13Scheme::RsaPssRsaeSha256,
            SignatureScheme::RsaPssRsaeSha384 => Tls13Scheme::RsaPssRsaeSha384,
            SignatureScheme::RsaPssRsaeSha512 => Tls13Scheme::RsaPssRsaeSha512,
            _ => return Err(TlsError::InvalidSignatureScheme),
        };
        tls_auth::verify_certificate_verify(
            scheme,
            32,
            &self.transcript,
            verify.signature,
            self.leaf.as_ref().ok_or(TlsError::InvalidCertificate)?,
        )
        .map_err(|_| TlsError::InvalidSignature)?;
        self.verified.store(true, Ordering::Release);
        Ok(())
    }
}
struct Provider {
    rng: Rng,
    verifier: Verifier,
}
impl CryptoProvider for Provider {
    type CipherSuite = Aes128GcmSha256;
    type Signature = p256::ecdsa::DerSignature;
    fn rng(&mut self) -> impl rand_core::CryptoRngCore {
        &mut self.rng
    }
    fn verifier(&mut self) -> Result<&mut impl TlsVerifier<Self::CipherSuite>, TlsError> {
        Ok(&mut self.verifier)
    }
}

pub(super) fn get(stream: TcpStream, host: &str, request: &[u8]) -> Result<Vec<u8>, FetchError> {
    let mut probe = [0; 32];
    entropy(&mut probe).map_err(FetchError::Entropy)?;
    let verified = Arc::new(AtomicBool::new(false));
    let provider = Provider {
        rng: Rng,
        verifier: Verifier {
            host: host.to_owned(),
            leaf: None,
            transcript: Vec::new(),
            verified: verified.clone(),
        },
    };
    let config = TlsConfig::new()
        .with_server_name(host)
        .enable_rsa_signatures();
    let mut read_buffer = vec![0; 16640];
    let mut write_buffer = vec![0; 16640];
    let mut connection = embedded_tls::blocking::TlsConnection::<_, Aes128GcmSha256>::new(
        Socket(stream),
        &mut read_buffer,
        &mut write_buffer,
    );
    connection
        .open(TlsContext::new(&config, provider))
        .map_err(FetchError::Tls)?;
    if !verified.load(Ordering::Acquire) {
        return Err(FetchError::Tls(TlsError::InvalidCertificate));
    }
    let mut sent = 0;
    while sent < request.len() {
        let n = connection
            .write(&request[sent..])
            .map_err(FetchError::Tls)?;
        if n == 0 {
            return Err(FetchError::Protocol("TLS write made no progress"));
        }
        sent += n;
    }
    connection.flush().map_err(FetchError::Tls)?;
    response(|| {
        let mut bytes = vec![0; 8192];
        let n = connection.read(&mut bytes).map_err(FetchError::Tls)?;
        bytes.truncate(n);
        Ok(bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn certificate_verify_without_certificate_never_authenticates() {
        let verified = Arc::new(AtomicBool::new(false));
        let mut verifier = Verifier {
            host: "deb.debian.org".into(),
            leaf: None,
            transcript: Vec::new(),
            verified: verified.clone(),
        };
        assert!(verifier
            .set_hostname_verification("attacker.invalid")
            .is_err());
        assert!(verifier
            .verify_signature(CertificateVerifyRef {
                signature_scheme: SignatureScheme::Ed25519,
                signature: &[0; 64],
            })
            .is_err());
        assert!(!verified.load(Ordering::Acquire));
    }
}
