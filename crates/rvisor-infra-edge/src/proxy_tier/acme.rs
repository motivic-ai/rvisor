use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::domains::DomainError;

const DEFAULT_MAX_CONNECTIONS: usize = 1024;
const ACME_TOTAL_DEADLINE: Duration = Duration::from_secs(5);

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < max).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Pluggable lookup for ACME HTTP-01 challenge tokens (`/.well-known/acme-challenge/<token>`).
pub trait AcmeChallengeLookup: Send + Sync {
    /// Resolve `key_authorization` for an incoming ACME HTTP-01 request carrying optional
    /// normalized HTTP `Host` header (port stripped) and challenge `token`.
    fn lookup_challenge(&self, host: Option<&str>, token: &str) -> Option<String>;
}

/// Thread-safe registry for active ACME HTTP-01 challenge tokens (`/.well-known/acme-challenge/<token>`).
#[derive(Default)]
pub struct AcmeHttp01Registry {
    tokens: RwLock<HashMap<String, String>>,
}

impl AcmeHttp01Registry {
    pub fn insert_challenge(
        &self,
        token: &str,
        key_authorization: &str,
    ) -> Result<(), DomainError> {
        if !is_valid_acme_token(token) {
            return Err(DomainError::InvalidDnsLabel(token.to_owned()));
        }
        self.tokens
            .write()
            .unwrap()
            .insert(token.to_owned(), key_authorization.to_owned());
        Ok(())
    }

    pub fn remove_challenge(&self, token: &str) {
        self.tokens.write().unwrap().remove(token);
    }

    pub fn lookup(&self, token: &str) -> Option<String> {
        if !is_valid_acme_token(token) {
            return None;
        }
        self.tokens.read().unwrap().get(token).cloned()
    }
}

impl AcmeChallengeLookup for AcmeHttp01Registry {
    fn lookup_challenge(&self, _host: Option<&str>, token: &str) -> Option<String> {
        self.lookup(token)
    }
}

/// Validate that `token` is a safe ACME HTTP-01 token (`1..=128` ASCII `[A-Za-z0-9-_]`).
pub fn is_valid_acme_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Minimal, `#![forbid(unsafe_code)]` HTTP/1.1 responder serving ACME HTTP-01
/// `GET /.well-known/acme-challenge/<token>` requests (port 80 in production; `127.0.0.1:0` in tests).
pub struct AcmeHttp01Server {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    worker_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl AcmeHttp01Server {
    pub fn start(listen_addr: SocketAddr, registry: Arc<AcmeHttp01Registry>) -> io::Result<Self> {
        let lookup: Arc<dyn AcmeChallengeLookup> = registry;
        Self::start_with_lookup(listen_addr, lookup)
    }

    /// Start an ACME HTTP-01 responder backed by any pluggable [`AcmeChallengeLookup`]
    /// (such as [`crate::api_client::ApiIngressDirectory`] or [`AcmeHttp01Registry`]).
    pub fn start_with_lookup(
        listen_addr: SocketAddr,
        lookup: Arc<dyn AcmeChallengeLookup>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let active_connections = Arc::new(AtomicUsize::new(0));
        let active_bg = Arc::clone(&active_connections);
        let worker_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let workers_bg = Arc::clone(&worker_threads);

        let accept_thread = thread::Builder::new()
            .name("rvisor-acme-http01".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let Some(permit) =
                                ConnectionPermit::try_acquire(&active_bg, DEFAULT_MAX_CONNECTIONS)
                            else {
                                drop(stream);
                                continue;
                            };
                            let _ = stream.set_nonblocking(false);
                            let lkp = Arc::clone(&lookup);
                            if let Ok(handle) = thread::Builder::new()
                                .name("rvisor-acme-conn".into())
                                .spawn(move || {
                                    let _permit = permit;
                                    handle_acme_http01_conn(stream, lkp.as_ref());
                                })
                            {
                                let mut list = workers_bg.lock().unwrap();
                                list.retain(|h| !h.is_finished());
                                list.push(handle);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => {
                            if stop_bg.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(2));
                        }
                    }
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            stop,
            worker_threads,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut list = self.worker_threads.lock().unwrap();
            std::mem::take(&mut *list)
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for AcmeHttp01Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn strip_host_header_port(raw_host: &str) -> &str {
    let trimmed = raw_host.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ip, _)) = rest.split_once(']') {
            return ip;
        }
        return trimmed;
    }
    let host_only = match trimmed.split_once(':') {
        Some((h, _port)) => h,
        None => trimmed,
    };
    host_only.trim_end_matches('.')
}

fn handle_acme_http01_conn(mut stream: TcpStream, lookup: &dyn AcmeChallengeLookup) {
    let deadline = Instant::now() + ACME_TOTAL_DEADLINE;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let mut filled = 0usize;
    while filled < buf.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_secs(2))));
        match stream.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    let req_text = String::from_utf8_lossy(&buf[..filled]);
    let mut lines = req_text.lines();
    let Some(first_line) = lines.next() else {
        return;
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut host_header: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            let host = strip_host_header_port(v);
            if !host.is_empty() {
                host_header = Some(host.to_ascii_lowercase());
            }
            break;
        }
    }

    let response = if method != "GET" {
        "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_owned()
    } else if let Some(token) = path.strip_prefix("/.well-known/acme-challenge/") {
        if is_valid_acme_token(token)
            && let Some(key_auth) = lookup.lookup_challenge(host_header.as_deref(), token)
        {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                key_auth.len(),
                key_auth
            )
        } else {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        }
    } else {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
    };

    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}
