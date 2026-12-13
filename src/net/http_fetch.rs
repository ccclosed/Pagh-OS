//! Эффектная загрузка `.deb` поверх собственного TCP-стека ядра (Component 7,
//! открытия соединения и module-global лок `NET` для его прокрутки, а также

use alloc::vec::Vec;

use crate::net::IpEndpoint;

use super::http::{build_get_request, parse_http_head, HeadParse};
use super::NET;
use crate::task::scheduler;
use crate::{error, warn};

/// Why a `.deb` fetch failed (design component 7). Each variant carries enough
#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    /// No network interface has an assigned address; no connection was attempted
    NoNetwork,
    /// The TCP connection could not be established within the connect timeout
    ConnectTimeout,
    /// The HTTP response status was not 200; carries the numeric code (R8.5).
    Status(u16),
    /// The 200 response had no parseable `Content-Length`; data discarded (R8.3).
    UnknownLength,
    /// The connection closed before `Content-Length` bytes arrived; the partial
    Incomplete,
    /// The read timeout elapsed before `Content-Length` bytes arrived; the
    ReadTimeout,
    /// A TLS-layer failure (`https_get` only): the handshake did not complete,
    Tls(&'static str),
}

/// A successfully downloaded `.deb` image.
pub struct DebBytes(pub Vec<u8>);

/// Connect timeout (~3 s).
const CONNECT_TIMEOUT_TICKS: u64 = crate::arch::x86_64::apic::ms_to_ticks(3_000);
/// Idle read timeout (~15 s). This is an *inactivity*
const READ_TIMEOUT_TICKS: u64 = crate::arch::x86_64::apic::ms_to_ticks(15_000);
/// Hard upper bound on pump iterations, a safety net independent of the clock.
const MAX_STEPS: u32 = 2_000_000;
/// Upper bound on the bytes we will buffer for one response (head + body), to
const MAX_TOTAL: usize = 32 * 1024 * 1024;

/// rx/tx TCP socket buffer sizes for the cleartext HTTP fetch.
const HTTP_RX_BYTES: usize = 256 * 1024;
const HTTP_TX_BYTES: usize = 16 * 1024;

/// Download a single `.deb` from `host:port` at `path` over HTTP/1.1 (R8.1–R8.7).
pub fn fetch_deb(host: &str, port: u16, path: &str) -> Result<DebBytes, FetchError> {
    http_get(host, port, path).map(DebBytes)
}

/// Perform one HTTP/1.1 `GET` of `http://host:port/path` and return the
pub fn http_get(host: &str, port: u16, path: &str) -> Result<Vec<u8>, FetchError> {
    // R8.7: with no assigned interface address, fail WITHOUT attempting a
    if super::ip_config().is_none() {
        warn!(
            "Package_Fetcher: stage=preflight host={} path={} cause=NoNetwork (no interface address)",
            host, path
        );
        return Err(FetchError::NoNetwork);
    }

    // Resolve the host to an address. Accepts an IPv4 literal directly or a
    let addr = match super::resolve(host) {
        Some(a) => a,
        None => {
            error!(
                "Package_Fetcher: stage=resolve host={} path={} cause=ConnectTimeout (could not resolve host)",
                host, path
            );
            return Err(FetchError::ConnectTimeout);
        }
    };
    let remote = IpEndpoint::new(addr, port);

    // Open the outbound TCP socket via the existing net primitive, with a large
    let handle = match super::tcp_connect_buffered(remote, HTTP_RX_BYTES, HTTP_TX_BYTES) {
        Ok(h) => h,
        Err(_) => {
            error!(
                "Package_Fetcher: stage=connect host={} path={} cause=ConnectTimeout (socket open failed)",
                host, path
            );
            return Err(FetchError::ConnectTimeout);
        }
    };

    let connect_deadline = scheduler::ticks() + CONNECT_TIMEOUT_TICKS;
    let mut read_deadline: Option<u64> = None;

    let mut established = false;
    let mut sent = false;
    let mut buf: Vec<u8> = Vec::new();
    let mut head: Option<(usize, u64)> = None; // (body_off, content_length)
    let mut tmp = [0u8; 2048];
    // High-water mark of received bytes, used to re-arm the idle read timeout
    let mut last_len: usize = 0;
    // In-place progress-bar throttle state: last integer percent drawn (once
    let mut last_pct: u64 = u64::MAX;
    let mut byte_mark: usize = 0;

    for _ in 0..MAX_STEPS {
        // Bytes buffered before this pump step; compared after the drain to tell
        let len_before = buf.len();

        // One pump step under the NET lock; the socket borrow ends with the block.
        let outcome = {
            let mut guard = NET.lock();
            let state = match guard.as_mut() {
                Some(s) => s,
                // Interface disappeared mid-fetch: discard and report incomplete
                None => return fail_after(FetchError::Incomplete, host, path),
            };

            state.step();

            if state
                .tcp
                .get(handle)
                .map(|k| k.is_active())
                .unwrap_or(false)
            {
                established = true;
            }

            let mut step = Step::Continue;

            if !established {
                // The socket vanishing before we ever became active means the
                if state.tcp.get(handle).is_none()
                    || state
                        .tcp
                        .get(handle)
                        .map(|k| k.state() == super::tcp::State::Closed)
                        .unwrap_or(true)
                {
                    step = Step::Fail(FetchError::ConnectTimeout);
                }
            } else {
                let can_tx = state.tcp.get(handle).map(|k| k.can_send()).unwrap_or(false);

                // Send the request exactly once, as soon as tx is writable. The
                if !sent && can_tx {
                    let req = build_get_request(host, path);
                    let _ = state.tcp.get_mut(handle).map(|k| k.send_slice(&req));
                    sent = true;
                }

                // Drain whatever is available into the accumulation buffer.
                if state.tcp.get(handle).map(|k| k.can_recv()).unwrap_or(false) {
                    loop {
                        let n = state
                            .tcp
                            .get_mut(handle)
                            .map(|k| k.recv_slice(&mut tmp))
                            .unwrap_or(0);
                        match n {
                            0 => break,
                            m => buf.extend_from_slice(&tmp[..m]),
                        }
                        if buf.len() > MAX_TOTAL {
                            break;
                        }
                    }
                }

                if buf.len() > MAX_TOTAL {
                    step = Step::Fail(FetchError::Incomplete);
                }

                // Parse the response head once it is complete.
                if matches!(step, Step::Continue) && head.is_none() {
                    match parse_http_head(&buf) {
                        HeadParse::Need => {}
                        HeadParse::Malformed => {
                            step = Step::Fail(FetchError::Incomplete);
                        }
                        HeadParse::Done {
                            status,
                            content_length,
                            body_off,
                        } => {
                            if status != 200 {
                                // R8.5: non-200 -> Status(code), discard.
                                step = Step::Fail(FetchError::Status(status));
                            } else if let Some(cl) = content_length {
                                head = Some((body_off, cl));
                            } else {
                                // R8.3: 200 without parseable Content-Length.
                                step = Step::Fail(FetchError::UnknownLength);
                            }
                        }
                    }
                }

                // Body complete? (R8.2)
                if matches!(step, Step::Continue) {
                    if let Some((body_off, cl)) = head {
                        let received = (buf.len().saturating_sub(body_off)) as u64;
                        if received >= cl {
                            let end = body_off + cl as usize;
                            let body = buf[body_off..end].to_vec();
                            step = Step::Done(body);
                        }
                    }
                }

                // Peer closed and rx is drained before we completed: incomplete
                let peer_done = state
                    .tcp
                    .get(handle)
                    .map(|k| !k.may_recv() && !k.can_recv())
                    .unwrap_or(true);
                if matches!(step, Step::Continue) && sent && peer_done {
                    step = Step::Fail(FetchError::Incomplete);
                }
            }

            step
        };

        match outcome {
            Step::Done(body) => {
                super::progress::finish();
                release(handle);
                return Ok(body);
            }
            Step::Fail(err) => {
                // The socket is released and the partial buffer (dropped with
                release(handle);
                emit_failure(&err, host, path);
                return Err(err);
            }
            Step::Continue => {}
        }

        // Arm the read deadline once the connection is established, and re-arm
        if established {
            if buf.len() > last_len {
                last_len = buf.len();
                read_deadline = Some(scheduler::ticks() + READ_TIMEOUT_TICKS);

                // OBSERVABILITY: redraw an in-place download progress bar (same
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
            } else if read_deadline.is_none() {
                read_deadline = Some(scheduler::ticks() + READ_TIMEOUT_TICKS);
            }
        }

        // R8.6: connect timeout -> release the socket and report.
        if !established && scheduler::ticks() >= connect_deadline {
            release(handle);
            let err = FetchError::ConnectTimeout;
            emit_failure(&err, host, path);
            return Err(err);
        }

        // R8.4: read timeout before the body completed -> discard, release.
        if let Some(deadline) = read_deadline {
            if scheduler::ticks() >= deadline {
                release(handle);
                let err = FetchError::ReadTimeout;
                emit_failure(&err, host, path);
                return Err(err);
            }
        }

        // Release the lock and let time / QEMU advance between steps. The wait
        // connect/read deadlines and the MAX_STEPS safety net all still hold.
        let made_progress = buf.len() > len_before;
        if made_progress {
            for _ in 0..256 {
                core::hint::spin_loop();
            }
        } else {
            scheduler::sleep_ticks(1);
        }
    }

    // Step budget exhausted: treat as a timeout, release and report.
    release(handle);
    let err = if established {
        FetchError::ReadTimeout
    } else {
        FetchError::ConnectTimeout
    };
    emit_failure(&err, host, path);
    Err(err)
}

/// The result of a single socket pump step.
enum Step {
    /// Keep pumping.
    Continue,
    /// The full body was collected.
    Done(Vec<u8>),
    /// Terminal failure (the socket has already been removed).
    Fail(FetchError),
}

/// Emit the failure diagnostic and return the corresponding `Err`. Used on the
fn fail_after(err: FetchError, host: &str, path: &str) -> Result<Vec<u8>, FetchError> {
    emit_failure(&err, host, path);
    Err(err)
}

/// Release a still-open socket handle from the TCP table. Idempotent: a no-op
fn release(handle: crate::net::SocketHandle) {
    if let Some(state) = NET.lock().as_mut() {
        state.tcp.remove(handle);
    }
}

/// Emit exactly one structured diagnostic for a fetch failure (R12.4, R12.5):
fn emit_failure(err: &FetchError, host: &str, path: &str) {
    // Terminate any in-place progress bar before the diagnostic line.
    super::progress::finish();
    match err {
        FetchError::NoNetwork => warn!(
            "Package_Fetcher: stage=preflight host={} path={} cause=NoNetwork",
            host, path
        ),
        FetchError::ConnectTimeout => error!(
            "Package_Fetcher: stage=connect host={} path={} cause=ConnectTimeout",
            host, path
        ),
        FetchError::Status(code) => error!(
            "Package_Fetcher: stage=response host={} path={} cause=Status({})",
            host, path, code
        ),
        FetchError::UnknownLength => error!(
            "Package_Fetcher: stage=response host={} path={} cause=UnknownLength",
            host, path
        ),
        FetchError::Incomplete => error!(
            "Package_Fetcher: stage=body host={} path={} cause=Incomplete",
            host, path
        ),
        FetchError::ReadTimeout => error!(
            "Package_Fetcher: stage=body host={} path={} cause=ReadTimeout",
            host, path
        ),
        FetchError::Tls(stage) => error!(
            "Package_Fetcher: stage=tls:{} host={} path={} cause=Tls (handshake/record failure; no application data was exchanged)",
            stage, host, path
        ),
    }
}
