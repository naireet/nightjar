//! Encrypted RTSP framing (`rtspenc://`) and TCP request/response transport.

use super::RtspError;
use crate::priority::{self, Qos};
use ring::aead;
use socket2::{Domain, Protocol, Socket, Type};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request keeps retrying a refused or unanswered connection: a host can take over
/// 10 seconds to set up its display after answering /launch.
const CONNECT_WINDOW: Duration = Duration::from_secs(25);
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_DELAY: Duration = Duration::from_millis(500);
const INTERRUPT_SLICE: Duration = Duration::from_millis(50);
const MAX_RESPONSE_SIZE: usize = 1024 * 1024;

pub(super) const ENCRYPTED_RTSP_BIT: u32 = 0x8000_0000;
pub(super) const ENCRYPTED_HEADER: usize = 24;

/// Sunshine's encrypted RTSP: AES-128-GCM with the remote input key. Each message carries
/// its length with the top bit set, a sequence number and the tag; the IV is the sequence
/// number (little-endian) with 'C' or 'H' and 'R' in its last two bytes.
pub(super) struct RtspCipher {
    key: aead::LessSafeKey,
    sequence: u32,
    last_received: Option<u32>,
    strict: bool,
    non_monotonic_before_describe: bool,
}

pub(super) fn rtsp_iv(sequence: u32, origin: u8) -> aead::Nonce {
    let mut iv = [0u8; 12];
    iv[..4].copy_from_slice(&sequence.to_le_bytes());
    iv[10] = origin;
    iv[11] = b'R';
    aead::Nonce::assume_unique_for_key(iv)
}

impl RtspCipher {
    pub(super) fn new(key: &[u8; 16]) -> Self {
        let key = aead::UnboundKey::new(&aead::AES_128_GCM, key).expect("AES-128 key length");
        Self {
            key: aead::LessSafeKey::new(key),
            sequence: 0,
            last_received: None,
            strict: false,
            non_monotonic_before_describe: false,
        }
    }

    pub(super) fn enable_strict(&mut self) -> Result<(), RtspError> {
        self.strict = true;
        if self.non_monotonic_before_describe {
            return Err(RtspError::Encryption(
                "replayed or out-of-order RTSP response".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn seal(&mut self, plain: &[u8]) -> Result<Vec<u8>, RtspError> {
        self.sequence = self.sequence.wrapping_add(1);
        let mut body = plain.to_vec();
        let tag = self
            .key
            .seal_in_place_separate_tag(rtsp_iv(self.sequence, b'C'), aead::Aad::empty(), &mut body)
            .map_err(|_| RtspError::Encryption("RTSP encryption failed".into()))?;
        let mut out = Vec::with_capacity(ENCRYPTED_HEADER + body.len());
        out.extend_from_slice(&(ENCRYPTED_RTSP_BIT | plain.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.sequence.to_be_bytes());
        out.extend_from_slice(tag.as_ref());
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub(super) fn open(&mut self, raw: &[u8]) -> Result<Vec<u8>, RtspError> {
        let fail = |what: &str| RtspError::Encryption(what.into());
        if raw.len() <= ENCRYPTED_HEADER {
            return Err(fail("RTSP encrypted header too small"));
        }
        let type_and_length = u32::from_be_bytes(raw[..4].try_into().unwrap());
        if type_and_length & ENCRYPTED_RTSP_BIT == 0 {
            return Err(fail("rejecting unencrypted RTSP message"));
        }
        let length = (type_and_length & !ENCRYPTED_RTSP_BIT) as usize;
        if length + ENCRYPTED_HEADER != raw.len() {
            return Err(fail("encrypted RTSP message length mismatch"));
        }
        let sequence = u32::from_be_bytes(raw[4..8].try_into().unwrap());
        let non_monotonic = self.last_received.is_some_and(|prev| sequence <= prev);
        if non_monotonic {
            if self.strict {
                return Err(fail("replayed or out-of-order RTSP response"));
            }
            self.non_monotonic_before_describe = true;
        }
        let mut body = raw[ENCRYPTED_HEADER..].to_vec();
        body.extend_from_slice(&raw[8..24]);
        let plain = self
            .key
            .open_in_place(rtsp_iv(sequence, b'H'), aead::Aad::empty(), &mut body)
            .map_err(|_| fail("failed to decrypt RTSP response"))?;
        self.last_received = Some(self.last_received.map_or(sequence, |prev| prev.max(sequence)));
        Ok(plain.to_vec())
    }
}

fn sleep_interruptible(duration: Duration, interrupted: &AtomicBool) -> Result<(), RtspError> {
    let until = Instant::now() + duration;
    loop {
        if interrupted.load(Ordering::SeqCst) {
            return Err(RtspError::Interrupted);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(INTERRUPT_SLICE));
    }
}

fn is_connect_pending(error: &io::Error) -> bool {
    if error.kind() == ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(10035..=10037))
    }
    #[cfg(unix)]
    {
        matches!(
            error.raw_os_error(),
            Some(libc::EINPROGRESS | libc::EALREADY | libc::EINTR)
        )
    }
    #[cfg(not(any(windows, unix)))]
    false
}

fn poll_writable(socket: &Socket, timeout: Duration) -> io::Result<bool> {
    let millis = i32::try_from(timeout.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{POLLWRNORM, WSAPOLLFD, WSAPoll};
        let mut fd = WSAPOLLFD {
            fd: socket.as_raw_socket() as _,
            events: POLLWRNORM,
            revents: 0,
        };
        let ready = unsafe { WSAPoll(&mut fd, 1, millis) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        Ok(ready > 0 && fd.revents != 0)
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut fd = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, millis) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        Ok(ready > 0 && fd.revents != 0)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = socket;
        std::thread::sleep(timeout);
        Ok(false)
    }
}

fn connect_interruptible(
    address: SocketAddr,
    timeout: Duration,
    interrupted: &AtomicBool,
) -> Result<TcpStream, RtspError> {
    if interrupted.load(Ordering::SeqCst) {
        return Err(RtspError::Interrupted);
    }
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    match socket.connect(&address.into()) {
        Ok(()) => {}
        Err(e) if is_connect_pending(&e) => {
            let deadline = Instant::now() + timeout;
            loop {
                if interrupted.load(Ordering::SeqCst) {
                    return Err(RtspError::Interrupted);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(RtspError::Io(ErrorKind::TimedOut.into()));
                }
                let ready = poll_writable(&socket, left.min(INTERRUPT_SLICE))?;
                if let Some(err) = socket.take_error()? {
                    return Err(err.into());
                }
                if ready && socket.peer_addr().is_ok() {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(RtspError::Io(ErrorKind::TimedOut.into()));
                }
            }
        }
        Err(e) => return Err(e.into()),
    }
    socket.set_nonblocking(false)?;
    Ok(socket.into())
}

/// One request on its own connection, read until the host closes it. Refused or unanswered
/// connections, and connections the host closes without an answer, are retried for
/// [`CONNECT_WINDOW`]: GFE 3.22 answers /launch before it listens for RTSP, and a host that
/// restarts its display may take over 10 seconds to answer.
pub fn transact(
    address: SocketAddr,
    request: &[u8],
    interrupted: &AtomicBool,
    network_priority: bool,
    warn: impl Fn(&str),
) -> Result<Vec<u8>, RtspError> {
    let started = Instant::now();
    let window = started + CONNECT_WINDOW;
    let mut retries = 0u32;
    let ms = || started.elapsed().as_millis();
    loop {
        let result = attempt(address, request, interrupted, network_priority, window, &warn);
        let retry = match &result {
            Ok(response) if response.is_empty() => Some("the PC closed RTSP without an answer".to_owned()),
            Ok(_) => None,
            Err(RtspError::Io(e))
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionRefused
                        | ErrorKind::TimedOut
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                ) =>
            {
                Some(format!("the PC is not taking RTSP yet ({e})"))
            }
            Err(_) => None,
        };
        match retry {
            Some(why) if Instant::now() + RETRY_DELAY < window => {
                if retries == 0 {
                    warn(&format!(
                        "[c1-rtsp] {why}; retrying for up to {} s",
                        CONNECT_WINDOW.as_secs()
                    ));
                }
                retries += 1;
                sleep_interruptible(RETRY_DELAY, interrupted)?;
            }
            _ => {
                match &result {
                    Ok(response) if !response.is_empty() => {
                        if retries > 0 {
                            warn(&format!("[c1-rtsp] the PC answered RTSP after {retries} retries, {} ms", ms()));
                        }
                    }
                    Ok(_) => warn(&format!("[c1-rtsp] RTSP got no answer after {retries} retries, {} ms", ms())),
                    Err(RtspError::Interrupted) => {}
                    Err(e) => warn(&format!("[c1-rtsp] RTSP failed after {retries} retries, {} ms: {e}", ms())),
                }
                return result;
            }
        }
    }
}

/// One connection: connect, send `request` and read until the host closes it.
fn attempt(
    address: SocketAddr,
    request: &[u8],
    interrupted: &AtomicBool,
    network_priority: bool,
    window: Instant,
    warn: &impl Fn(&str),
) -> Result<Vec<u8>, RtspError> {
    let check = || {
        if interrupted.load(Ordering::SeqCst) {
            Err(RtspError::Interrupted)
        } else {
            Ok(())
        }
    };
    check()?;
    let left = window.saturating_duration_since(Instant::now());
    let mut socket = connect_interruptible(address, CONNECT_TIMEOUT.min(left.max(RETRY_DELAY)), interrupted)?;
    socket.set_nodelay(true)?;
    // "Prioritize stream traffic" raises this connection like the rest, as the former C engine did.
    if let Err(e) = priority::prioritize_socket(&socket, Qos::BestEffort, network_priority) {
        warn(&format!("Could not set the RTSP socket priority: {e}"));
    }
    socket.write_all(request)?;
    let deadline = Instant::now() + RECEIVE_TIMEOUT;
    let mut response = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        check()?;
        let now = Instant::now();
        if now >= deadline {
            return Err(RtspError::Io(ErrorKind::TimedOut.into()));
        }
        socket.set_read_timeout(Some((deadline - now).min(Duration::from_millis(100))))?;
        match socket.read(&mut chunk) {
            Ok(0) => return Ok(response),
            Ok(n) => {
                if response.len() + n > MAX_RESPONSE_SIZE {
                    return Err(RtspError::Malformed(
                        "RTSP response exceeded maximum allowed size".into(),
                    ));
                }
                response.extend_from_slice(&chunk[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
}
