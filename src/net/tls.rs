//! HTTPS через TLS 1.3 для пакетного менеджера — **fail-closed серверная
//! аутентификация** (issue #14).
//!      TCP-хэндла своего стека. Каждый poll берёт лок `NET`, продвигает стек на
//!      шаг, затем вычерпывает/заполняет сокет. Он НИКОГДА не держит лок `NET`

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use embedded_io::ErrorKind;
use embedded_tls::{
    Aes128GcmSha256, CertificateEntryRef, CertificateRef, CertificateVerifyRef, CryptoProvider,
    SignatureScheme, TlsConfig, TlsConnection, TlsContext, TlsError, TlsVerifier,
};

use crate::net::{IpEndpoint, SocketHandle};

use super::http::{build_get_request, parse_http_head, HeadParse};
use super::http_fetch::FetchError;
use super::tls_auth::{authenticate_server, verify_certificate_verify, AuthError, LeafKey};
use super::tls_chain::TrustAnchor;
use super::tls_verify::Tls13Scheme;
use super::NET;
use crate::task::scheduler;
use crate::{error, warn};

/// Default HTTPS port.
pub const HTTPS_PORT: u16 = 443;

/// Width of the handshake **transcript hash** the verifier consumes: the hash
const CIPHER_SUITE_HASH_LEN: usize = 32;
const _: () = assert!(
    CIPHER_SUITE_HASH_LEN
        == <<<Aes128GcmSha256 as embedded_tls::TlsCipherSuite>::Hash as sha2::digest::OutputSizeUser>::OutputSize as sha2::digest::typenum::Unsigned>::USIZE,
    "CIPHER_SUITE_HASH_LEN must match the negotiated cipher suite's hash width"
);

/// Connect timeout (~3 s), matching `http_get`.
const CONNECT_TIMEOUT_TICKS: u64 = crate::arch::x86_64::apic::ms_to_ticks(3_000);
/// Inactivity (idle) timeout for the TLS transport (~15 s). It is
const TLS_IDLE_TIMEOUT_TICKS: u64 = crate::arch::x86_64::apic::ms_to_ticks(15_000);
/// TLS record buffer size. 16 KiB+ is the safe maximum for any TLS 1.3 record.
const RECORD_BUF: usize = 16 * 1024 + 256;
/// Stall-report threshold for [`https_get`]: if the DECRYPTED body does not grow
/// socket snapshot (issue #19). A genuinely progressing-but-slow download never
/// trips it; a stop — which is what #19 was — names its own suspect immediately
const TLS_STALL_REPORT_TICKS: u64 = crate::arch::x86_64::apic::ms_to_ticks(5_000);
/// rx/tx TCP socket buffer sizes for the TLS connection.
/// THROUGHPUT (#1 lever): over QEMU user-net NAT the achievable bandwidth is
const TLS_RX_BYTES: usize = 256 * 1024;
const TLS_TX_BYTES: usize = 16 * 1024;
/// Upper bound on the decrypted HTTP response we will buffer.
const MAX_TOTAL: usize = 32 * 1024 * 1024;

// ───────────────────── hardware-backed TLS RNG ─────────────────────

/// Adapter from the kernel's fail-closed RDSEED/RDRAND entropy source to the
/// that point is treated as a kernel invariant failure rather than substituting
struct KernelRng;

impl KernelRng {
    fn new() -> Self {
        KernelRng
    }
}

impl rand_core::RngCore for KernelRng {
    fn next_u32(&mut self) -> u32 {
        crate::security::entropy::secure_u64().expect("TLS hardware entropy disappeared") as u32
    }

    fn next_u64(&mut self) -> u64 {
        crate::security::entropy::secure_u64().expect("TLS hardware entropy disappeared")
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        crate::security::entropy::fill(dest).expect("TLS hardware entropy disappeared");
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

impl rand_core::CryptoRng for KernelRng {}

// ─────────────────── certificate verification (issue #14) ───────────────────

/// Parsed trust anchors, built once per boot (see [`bundle_anchors`]).
static ANCHORS: spin::Mutex<Option<Arc<Vec<TrustAnchor<'static>>>>> = spin::Mutex::new(None);

/// The configured trust-anchor list from the committed CA bundle
fn bundle_anchors() -> Arc<Vec<TrustAnchor<'static>>> {
    let mut cache = ANCHORS.lock();
    if let Some(anchors) = cache.as_ref() {
        return anchors.clone();
    }

    let mut out = Vec::with_capacity(super::ca_bundle::CA_BUNDLE.len());
    for (label, der) in super::ca_bundle::CA_BUNDLE.iter() {
        match super::x509::parse_certificate(der) {
            Ok((cert, rest)) if rest.is_empty() => out.push(TrustAnchor {
                subject: cert.subject,
                key: cert.spki.key,
            }),
            _ => error!(
                "net::tls: trust anchor {:?} in the CA bundle does not parse; skipping it \
                 (the bundle needs regeneration)",
                label
            ),
        }
    }

    // An empty anchor set makes EVERY handshake fail with `ChainError::NoAnchor`
    if out.is_empty() {
        warn!(
            "net::tls: the committed CA bundle yielded no usable trust anchors — \
             every HTTPS handshake will be refused (ChainError::NoAnchor); check \
             net::ca_bundle / tools/gen_ca_bundle.py"
        );
    }

    let anchors = Arc::new(out);
    *cache = Some(anchors.clone());
    anchors
}

/// `embedded-tls` verifier driving the pure decision layer
/// WHY THIS EXISTS ON TOP OF THE HANDSHAKE STATE MACHINE: a TLS 1.3 client must
static VERIFIED_HANDSHAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Snapshot of [`VERIFIED_HANDSHAKES`], taken before a handshake starts.
fn verified_handshakes() -> u64 {
    VERIFIED_HANDSHAKES.load(core::sync::atomic::Ordering::Acquire)
}

#[derive(Default)]
struct KernelVerifier {
    /// Connection target from `TlsConfig::server_name` — always set by
    host: Option<String>,
    /// Verified leaf key, set by `verify_certificate`.
    leaf_key: Option<LeafKey>,
    /// Handshake transcript hash at certificate time (the RFC 8446 §4.4.3
    transcript: Option<Vec<u8>>,
}

impl KernelVerifier {
    fn new() -> Self {
        KernelVerifier::default()
    }
}

impl TlsVerifier<Aes128GcmSha256> for KernelVerifier {
    fn set_hostname_verification(&mut self, hostname: &str) -> Result<(), TlsError> {
        self.host = Some(String::from(hostname));
        Ok(())
    }

    fn verify_certificate(
        &mut self,
        transcript: &<Aes128GcmSha256 as embedded_tls::TlsCipherSuite>::Hash,
        cert: CertificateRef,
    ) -> Result<(), TlsError> {
        // Collect the raw DER of every entry. A non-X.509 entry (raw public
        let mut entries: Vec<&[u8]> = Vec::with_capacity(cert.entries.len());
        for entry in cert.entries.iter() {
            match entry {
                CertificateEntryRef::X509(der) => entries.push(der),
                CertificateEntryRef::RawPublicKey(_) => {
                    error!(
                        "Package_Fetcher(tls): stage=verify cause=InvalidCertificate \
                         (raw public key entry is not supported)"
                    );
                    return Err(TlsError::InvalidCertificate);
                }
            }
        }

        let anchors = bundle_anchors();
        let now = crate::arch::x86_64::linux::rtc::now_unix() as i64;
        match authenticate_server(&entries, self.host.as_deref(), &anchors, now) {
            Ok(auth) => {
                self.leaf_key = Some(auth.leaf_key);
                use sha2::Digest;
                self.transcript = Some(transcript.clone().finalize().to_vec());
                // The chain/SAN/clock decision passed for THIS connection's
                VERIFIED_HANDSHAKES.fetch_add(1, core::sync::atomic::Ordering::Release);
                Ok(())
            }
            Err(e) => {
                // One structured diagnostic per failure class: the chain
                match e {
                    AuthError::Chain(c) => error!(
                        "Package_Fetcher(tls): stage=verify cause=InvalidCertificate (chain: {:?})",
                        c
                    ),
                    AuthError::NoHostname => error!(
                        "Package_Fetcher(tls): stage=verify cause=InvalidCertificate \
                         (no hostname configured for the connection)"
                    ),
                    AuthError::HostnameMismatch => error!(
                        "Package_Fetcher(tls): stage=verify cause=InvalidCertificate \
                         (certificate does not authorize the connection host)"
                    ),
                    AuthError::UnsupportedLeafKey => error!(
                        "Package_Fetcher(tls): stage=verify cause=InvalidCertificate \
                         (leaf public key algorithm is not supported)"
                    ),
                }
                Err(TlsError::InvalidCertificate)
            }
        }
    }

    fn verify_signature(&mut self, verify: CertificateVerifyRef) -> Result<(), TlsError> {
        // Both facts must come from THIS handshake's verified certificate.
        let leaf_key = match self.leaf_key.as_ref() {
            Some(k) => k,
            None => return Err(TlsError::InvalidCertificate),
        };
        let hash = match self.transcript.as_ref() {
            Some(h) => h,
            None => return Err(TlsError::InvalidCertificate),
        };
        let scheme = tls13_scheme(verify.signature_scheme).ok_or_else(|| {
            error!(
                "Package_Fetcher(tls): stage=verify cause=InvalidSignatureScheme \
                 ({:?} is not accepted for TLS 1.3 CertificateVerify)",
                verify.signature_scheme
            );
            TlsError::InvalidSignatureScheme
        })?;
        verify_certificate_verify(
            scheme,
            CIPHER_SUITE_HASH_LEN,
            hash,
            verify.signature,
            leaf_key,
        )
        .map_err(|e| {
            error!(
                "Package_Fetcher(tls): stage=verify cause=InvalidSignature (CertificateVerify: {:?})",
                e
            );
            TlsError::InvalidSignature
        })
    }
}

/// Map the negotiated TLS `SignatureScheme` onto the verifier's own enum.
fn tls13_scheme(scheme: SignatureScheme) -> Option<Tls13Scheme> {
    match scheme {
        SignatureScheme::EcdsaSecp256r1Sha256 => Some(Tls13Scheme::EcdsaSecp256r1Sha256),
        SignatureScheme::EcdsaSecp384r1Sha384 => Some(Tls13Scheme::EcdsaSecp384r1Sha384),
        SignatureScheme::Ed25519 => Some(Tls13Scheme::Ed25519),
        SignatureScheme::RsaPssRsaeSha256 => Some(Tls13Scheme::RsaPssRsaeSha256),
        SignatureScheme::RsaPssRsaeSha384 => Some(Tls13Scheme::RsaPssRsaeSha384),
        SignatureScheme::RsaPssRsaeSha512 => Some(Tls13Scheme::RsaPssRsaeSha512),
        _ => None,
    }
}

/// The `embedded-tls` crypto provider: hardware entropy + the fail-closed
struct KernelProvider {
    rng: KernelRng,
    verifier: KernelVerifier,
}

impl KernelProvider {
    fn new() -> Self {
        KernelProvider {
            rng: KernelRng::new(),
            verifier: KernelVerifier::new(),
        }
    }
}

impl CryptoProvider for KernelProvider {
    type CipherSuite = Aes128GcmSha256;
    type Signature = p256::ecdsa::DerSignature;

    fn rng(&mut self) -> impl rand_core::CryptoRngCore {
        &mut self.rng
    }

    fn verifier(&mut self) -> Result<&mut impl TlsVerifier<Self::CipherSuite>, TlsError> {
        Ok(&mut self.verifier)
    }
}

// ─────────────────────────── minimal executor ───────────────────────────

/// Build a no-op `RawWaker`: `block_on` re-polls unconditionally, so waking is a
fn noop_raw_waker() -> RawWaker {
    fn no_op(_: *const ()) {}
    fn clone(_: *const ()) -> RawWaker {
        noop_raw_waker()
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no_op, no_op, no_op);
    RawWaker::new(core::ptr::null(), &VTABLE)
}

/// Minimal single-future executor: poll `fut` to completion with a no-op waker,
fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    // SAFETY: the vtable's clone/wake/drop are all no-ops over a null data pointer,
    // so the resulting `Waker` upholds the `RawWaker` contract trivially.
    let waker = unsafe { Waker::from_raw(noop_raw_waker()) };
    let mut cx = Context::from_waker(&waker);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => {
                // Cooperative yield (halt until the next timer tick) instead of
                scheduler::sleep_ticks(1);
            }
        }
    }
}

// ────────────────────────── transport adapter ──────────────────────────

/// Raw bytes pulled off the TCP socket by the TLS transport since the current
/// BYTE-TRACE counters (issue #19): they separate the three layers a large-stream
static TLS_RAW_IN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static TLS_READ_POLLS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static TLS_READ_PENDING: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn trace_reset() {
    use core::sync::atomic::Ordering::Relaxed;
    TLS_RAW_IN.store(0, Relaxed);
    TLS_READ_POLLS.store(0, Relaxed);
    TLS_READ_PENDING.store(0, Relaxed);
}

fn trace_raw_in() -> u64 {
    TLS_RAW_IN.load(core::sync::atomic::Ordering::Relaxed)
}

/// An `embedded-io[-async]` byte transport over a TCP socket handle from the
/// Each poll takes the `NET` lock, advances the stack once, then drains rx /
/// fills tx for the held socket. No `await` happens while the lock is held. An
struct TlsTransport {
    handle: SocketHandle,
    /// Tick at which an idle transport gives up. Re-armed whenever bytes move.
    deadline: u64,
}

impl TlsTransport {
    fn new(handle: SocketHandle) -> Self {
        TlsTransport {
            handle,
            deadline: scheduler::ticks() + TLS_IDLE_TIMEOUT_TICKS,
        }
    }

    /// Re-arm the inactivity deadline after observable progress.
    fn touch(&mut self) {
        self.deadline = scheduler::ticks() + TLS_IDLE_TIMEOUT_TICKS;
    }

    /// Return `Ready(Err)` if the inactivity budget has elapsed, else `None`.
    fn timed_out(&self) -> bool {
        scheduler::ticks() >= self.deadline
    }

    /// One locked pump + send step. `Ready(Ok(n>0))` once tx accepted bytes,
    fn poll_write_impl(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, ErrorKind>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        {
            let mut guard = NET.lock();
            let state = match guard.as_mut() {
                Some(s) => s,
                None => return Poll::Ready(Err(ErrorKind::NotConnected)),
            };
            state.step();

            let sock_state_ok = state
                .tcp
                .get(self.handle)
                .map(|k| k.may_send() || k.is_active())
                .unwrap_or(false);
            if !sock_state_ok {
                // Connection gone for sending (peer reset / fully closed).
                return Poll::Ready(Err(ErrorKind::BrokenPipe));
            }
            if state
                .tcp
                .get(self.handle)
                .map(|k| k.can_send())
                .unwrap_or(false)
            {
                let n = state
                    .tcp
                    .get_mut(self.handle)
                    .map(|k| k.send_slice(buf))
                    .unwrap_or(0);
                if n > 0 {
                    drop(guard);
                    self.touch();
                    return Poll::Ready(Ok(n));
                }
            }
        }
        if self.timed_out() {
            return Poll::Ready(Err(ErrorKind::TimedOut));
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    /// One locked pump + recv step. `Ready(Ok(n>=1))` with data, `Ready(Ok(0))` on
    fn poll_read_impl(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<Result<usize, ErrorKind>> {
        use core::sync::atomic::Ordering::Relaxed;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        TLS_READ_POLLS.fetch_add(1, Relaxed);
        {
            let mut guard = NET.lock();
            let state = match guard.as_mut() {
                Some(s) => s,
                None => return Poll::Ready(Err(ErrorKind::NotConnected)),
            };
            state.step();

            // THROUGHPUT: drain aggressively. Fill as much of `buf` as possible
            // across repeated `recv_slice` calls within this single lock hold
            let mut filled = 0usize;
            while filled < buf.len() {
                let n = state
                    .tcp
                    .get_mut(self.handle)
                    .map(|k| k.recv_slice(&mut buf[filled..]))
                    .unwrap_or(0);
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled > 0 {
                TLS_RAW_IN.fetch_add(filled as u64, Relaxed);
                drop(guard);
                self.touch();
                return Poll::Ready(Ok(filled));
            }

            // Peer closed its half and rx is drained: clean EOF.
            let eof = state
                .tcp
                .get(self.handle)
                .map(|k| !k.may_recv() && !k.can_recv())
                .unwrap_or(true);
            if eof {
                return Poll::Ready(Ok(0));
            }
        }
        if self.timed_out() {
            return Poll::Ready(Err(ErrorKind::TimedOut));
        }
        TLS_READ_PENDING.fetch_add(1, Relaxed);
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl embedded_io::ErrorType for TlsTransport {
    type Error = ErrorKind;
}

impl embedded_io_async::Read for TlsTransport {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        core::future::poll_fn(move |cx| self.poll_read_impl(cx, &mut buf[..])).await
    }
}

impl embedded_io_async::Write for TlsTransport {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        core::future::poll_fn(move |cx| self.poll_write_impl(cx, buf)).await
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        // egress happens inside each poll; a no-op flush is correct here.
        Ok(())
    }
}

// ───────────────────────────── https_get ─────────────────────────────

/// Perform one HTTPS (TLS 1.3) `GET` of `https://host:port/path` and return the
pub fn https_get(host: &str, port: u16, path: &str) -> Result<Vec<u8>, FetchError> {
    if !crate::security::entropy::is_available() {
        error!(
            "Package_Fetcher(tls): stage=entropy host={} path={} cause=Tls \
             (secure hardware entropy unavailable: CPUID reports {})",
            host,
            path,
            crate::security::entropy::capabilities_str()
        );
        return Err(FetchError::Tls("entropy"));
    }

    // Preflight: no interface address -> fail without a connection (R8.7).
    if super::ip_config().is_none() {
        warn!(
            "Package_Fetcher(tls): stage=preflight host={} path={} cause=NoNetwork (no interface address)",
            host, path
        );
        return Err(FetchError::NoNetwork);
    }

    // Resolve host (IPv4 literal or DNS).
    let addr = match super::resolve(host) {
        Some(a) => a,
        None => {
            error!(
                "Package_Fetcher(tls): stage=resolve host={} path={} cause=ConnectTimeout (could not resolve host)",
                host, path
            );
            return Err(FetchError::ConnectTimeout);
        }
    };
    let remote = IpEndpoint::new(addr, port);

    // Open the TCP socket with larger buffers for multi-KiB TLS records.
    let handle = match super::tcp_connect_buffered(remote, TLS_RX_BYTES, TLS_TX_BYTES) {
        Ok(h) => h,
        Err(_) => {
            error!(
                "Package_Fetcher(tls): stage=connect host={} path={} cause=ConnectTimeout (socket open failed)",
                host, path
            );
            return Err(FetchError::ConnectTimeout);
        }
    };

    // Locked-step pump until the TCP connection is established (or times out).
    if let Err(e) = pump_until_established(handle) {
        release(handle);
        emit_tls_failure(&e, host, path);
        return Err(e);
    }

    // Build the TLS connection over the established socket and run the exchange.
    let config = TlsConfig::new().with_server_name(host);
    let mut read_buf = vec![0u8; RECORD_BUF];
    let mut write_buf = vec![0u8; RECORD_BUF];
    let transport = TlsTransport::new(handle);
    let mut tls: TlsConnection<TlsTransport, Aes128GcmSha256> =
        TlsConnection::new(transport, &mut read_buf[..], &mut write_buf[..]);

    // Snapshot the authentication counter BEFORE the handshake: `open()`
    // verified, so the counter must advance (see `VERIFIED_HANDSHAKES`).
    let auth_before = verified_handshakes();

    // Byte-trace counters for the stall watchdog below (issue #19).
    trace_reset();
    let started_tick = scheduler::ticks();

    let result = block_on(async {
        // Handshake — server authenticated (chain + hostname + clock +
        let context = TlsContext::new(&config, KernelProvider::new());
        tls.open(context).await.map_err(map_tls_err("handshake"))?;

        // The handshake completed. Belt to the state machine's braces: refuse
        // `CertificateVerify` (which the TLS 1.3 state machine must reject, and
        if verified_handshakes() == auth_before {
            error!(
                "Package_Fetcher(tls): stage=verify host={} path={} cause=InvalidCertificate \
                 (handshake completed without a verified server certificate — refusing to \
                 continue)",
                host, path
            );
            return Err(FetchError::Tls("unverified"));
        }

        // Send the HTTP/1.1 GET through the encrypted channel.
        let req = build_get_request(host, path);
        let mut off = 0usize;
        while off < req.len() {
            let n = tls.write(&req[off..]).await.map_err(map_tls_err("write"))?;
            if n == 0 {
                break;
            }
            off += n;
        }
        tls.flush().await.map_err(map_tls_err("write"))?;

        // Read + decrypt the response, collecting the Content-Length body.
        let mut buf: Vec<u8> = Vec::new();
        let mut head: Option<(usize, u64)> = None;
        // App-level read buffer. embedded-tls returns at most
        let mut tmp = [0u8; 16 * 1024];
        // In-place progress-bar throttle state: last integer percent drawn (once
        let mut last_pct: u64 = u64::MAX;
        let mut byte_mark: usize = 0;
        // Stall watchdog state (issue #19): tick of the last body growth and
        let mut last_body_tick = scheduler::ticks();
        let mut last_body_len = 0usize;
        let mut stall_reported = false;
        // Why the record stream ended early (if it did). A TLS read error after
        let mut read_err: Option<TlsError> = None;
        loop {
            let n = match tls.read(&mut tmp).await {
                Ok(0) => break, // clean EOF
                Ok(n) => n,
                Err(e) => {
                    read_err = Some(e);
                    break;
                }
            };
            buf.extend_from_slice(&tmp[..n]);

            // BYTE TRACE (issue #19): a body that stops growing is the failure
            if buf.len() > last_body_len {
                last_body_len = buf.len();
                last_body_tick = scheduler::ticks();
                stall_reported = false;
            } else if !stall_reported
                && scheduler::ticks().saturating_sub(last_body_tick) >= TLS_STALL_REPORT_TICKS
            {
                stall_reported = true;
                warn!(
                    "Package_Fetcher(tls): stage=stall host={} path={} cause=BodyStalled \
                     (no decrypted body for {} ms) body={} raw_in={} read_polls={} \
                     pending_polls={} sock={}",
                    host,
                    path,
                    (scheduler::ticks().saturating_sub(last_body_tick) * 1000)
                        / crate::arch::x86_64::apic::TICK_HZ.max(1),
                    buf.len(),
                    trace_raw_in(),
                    TLS_READ_POLLS.load(core::sync::atomic::Ordering::Relaxed),
                    TLS_READ_PENDING.load(core::sync::atomic::Ordering::Relaxed),
                    socket_diag(handle),
                );
            }

            if buf.len() > MAX_TOTAL {
                return Err(FetchError::Incomplete);
            }

            // OBSERVABILITY: redraw an in-place download progress bar (same line,
            let total = head.map(|(off, cl)| off as u64 + cl);
            let refresh = match total {
                Some(t) if t > 0 => {
                    let pct = 100 * (buf.len() as u64).min(t) / t;
                    if pct != last_pct {
                        last_pct = pct;
                        true
                    } else {
                        false
                    }
                }
                _ => {
                    let step = buf.len() / (512 * 1024);
                    if step > byte_mark {
                        byte_mark = step;
                        true
                    } else {
                        false
                    }
                }
            };
            if refresh {
                super::progress::show(&super::progress::line(buf.len() as u64, total));
            }

            if head.is_none() {
                match parse_http_head(&buf) {
                    HeadParse::Need => {}
                    HeadParse::Malformed => return Err(FetchError::Incomplete),
                    HeadParse::Done {
                        status,
                        content_length,
                        body_off,
                    } => {
                        if status != 200 {
                            return Err(FetchError::Status(status));
                        }
                        match content_length {
                            Some(cl) => {
                                head = Some((body_off, cl));
                            }
                            None => return Err(FetchError::UnknownLength),
                        }
                    }
                }
            }

            if let Some((body_off, cl)) = head {
                let received = (buf.len().saturating_sub(body_off)) as u64;
                if received >= cl {
                    let end = body_off + cl as usize;
                    return Ok(buf[body_off..end].to_vec());
                }
            }
        }

        // Stream ended before the full body arrived. If TLS itself failed (as
        // into a named failure (issue #19).
        if let Some(e) = read_err {
            let got = head
                .map(|(off, cl)| (buf.len().saturating_sub(off) as u64, cl))
                .unwrap_or((0, 0));
            error!(
                "Package_Fetcher(tls): stage=read host={} path={} cause=Tls ({:?}) \
                 - the record stream failed after {} of {} body bytes ({} raw socket bytes, \
                 {} read polls)",
                host,
                path,
                e,
                got.0,
                got.1,
                trace_raw_in(),
                TLS_READ_POLLS.load(core::sync::atomic::Ordering::Relaxed),
            );
        }
        Err(FetchError::Incomplete)
    });

    // Drop the TLS connection (and its borrows) before releasing the socket.
    let _tls_done: TlsConnection<TlsTransport, Aes128GcmSha256> = tls;
    release(handle);

    match result {
        Ok(body) => {
            super::progress::finish();
            // THROUGHPUT EVIDENCE (issue #19): one line per completed fetch with
            let elapsed = scheduler::ticks().saturating_sub(started_tick).max(1);
            crate::info!(
                "Package_Fetcher(tls): stage=done host={} path={} body={} raw_in={} \
                 read_polls={} pending_polls={} bytes_per_s={}",
                host,
                path,
                body.len(),
                trace_raw_in(),
                TLS_READ_POLLS.load(core::sync::atomic::Ordering::Relaxed),
                TLS_READ_PENDING.load(core::sync::atomic::Ordering::Relaxed),
                (body.len() as u64) * crate::arch::x86_64::apic::TICK_HZ / elapsed,
            );
            Ok(body)
        }
        Err(e) => {
            emit_tls_failure(&e, host, path);
            Err(e)
        }
    }
}

/// Snapshot of the TLS socket's TCP flow-control state (stall watchdog).
fn socket_diag(handle: SocketHandle) -> String {
    NET.lock()
        .as_ref()
        .and_then(|s| s.tcp.get(handle))
        .map(|k| k.diag())
        .unwrap_or_else(|| String::from("<socket gone>"))
}

/// Map an `embedded-tls` error to a [`FetchError::Tls`] carrying the failed stage.
fn map_tls_err(stage: &'static str) -> impl Fn(TlsError) -> FetchError {
    move |_e| FetchError::Tls(stage)
}

/// Pump the stack in short, individually-locked steps until the TCP connection
fn pump_until_established(handle: SocketHandle) -> Result<(), FetchError> {
    let connect_deadline = scheduler::ticks() + CONNECT_TIMEOUT_TICKS;
    let mut active = false;

    loop {
        {
            let mut guard = NET.lock();
            let state = match guard.as_mut() {
                Some(s) => s,
                None => return Err(FetchError::ConnectTimeout),
            };
            state.step();

            if state
                .tcp
                .get(handle)
                .map(|k| k.is_active())
                .unwrap_or(false)
            {
                active = true;
            }
            // Gone before becoming active = refused / unreachable.
            let dead = state
                .tcp
                .get(handle)
                .map(|k| !k.ever_established() && k.state() == super::tcp::State::Closed)
                .unwrap_or(true);
            if !active && dead {
                return Err(FetchError::ConnectTimeout);
            }
            // Established and writable: ready to start the TLS handshake.
            let ready = state
                .tcp
                .get(handle)
                .map(|k| k.state() == super::tcp::State::Established && k.may_send())
                .unwrap_or(false);
            if ready {
                return Ok(());
            }
        }

        if scheduler::ticks() >= connect_deadline {
            return Err(FetchError::ConnectTimeout);
        }
        // Cooperative yield instead of a busy-spin (see `block_on`).
        scheduler::sleep_ticks(1);
    }
}

/// Release a still-open socket handle from the TCP table (idempotent).
fn release(handle: SocketHandle) {
    if let Some(state) = NET.lock().as_mut() {
        state.tcp.remove(handle);
    }
}

/// Emit exactly one structured diagnostic for an HTTPS fetch failure.
fn emit_tls_failure(err: &FetchError, host: &str, path: &str) {
    // Terminate any in-place progress bar before the diagnostic line.
    super::progress::finish();
    match err {
        FetchError::NoNetwork => warn!(
            "Package_Fetcher(tls): stage=preflight host={} path={} cause=NoNetwork",
            host, path
        ),
        FetchError::ConnectTimeout => error!(
            "Package_Fetcher(tls): stage=connect host={} path={} cause=ConnectTimeout",
            host, path
        ),
        FetchError::Status(code) => error!(
            "Package_Fetcher(tls): stage=response host={} path={} cause=Status({})",
            host, path, code
        ),
        FetchError::UnknownLength => error!(
            "Package_Fetcher(tls): stage=response host={} path={} cause=UnknownLength",
            host, path
        ),
        FetchError::Incomplete => error!(
            "Package_Fetcher(tls): stage=body host={} path={} cause=Incomplete",
            host, path
        ),
        FetchError::ReadTimeout => error!(
            "Package_Fetcher(tls): stage=body host={} path={} cause=ReadTimeout",
            host, path
        ),
        FetchError::Tls(stage) => error!(
            "Package_Fetcher(tls): stage=tls:{} host={} path={} cause=Tls (handshake/record failure; no application data was exchanged)",
            stage, host, path
        ),
    }
}

// No `#[cfg(test)]` block here: this module is kernel-only (it needs
