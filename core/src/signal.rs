//! Signaling client: one WebSocket to the room's Durable Object, on its own
//! thread so DNS, TLS and reconnects never stall the link thread. The link
//! talks to it through two channels.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Error, Message};

use crate::diag;

const PING_EVERY: Duration = Duration::from_secs(25);
const PONG_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_STAGGER: Duration = Duration::from_millis(250);
const MAX_EINTR_RETRIES: usize = 8;

pub enum Msg {
    /// Connected (again). The object's `ice` message follows.
    Up,
    /// Unreachable or dropped; retrying with backoff.
    Down,
    Text(String),
}

/// Drop it to close the socket and end the thread.
pub struct Signal {
    pub out: Sender<String>,
    pub inbox: Receiver<Msg>,
}

impl Signal {
    /// `path` is `/<slug>/host?key=…` or `/<slug>/peer`.
    pub fn connect(site: &str, path: &str, inst: u64) -> Self {
        let (out, out_rx) = mpsc::channel();
        let (in_tx, inbox) = mpsc::channel();
        let (site, url) = (site.to_owned(), format!("wss://{site}{path}"));
        let _ = thread::Builder::new()
            .name("relay-signal".into())
            .spawn(move || run(&site, &url, inst, &out_rx, &in_tx));
        Self { out, inbox }
    }

    pub fn send(&self, msg: &serde_json::Value) {
        let _ = self.out.send(msg.to_string());
    }
}

fn send_retry(ws: &mut Ws, msg: Message) -> Result<(), Error> {
    for _ in 0..MAX_EINTR_RETRIES {
        match ws.send(msg.clone()) {
            Ok(()) => return Ok(()),
            Err(Error::Io(ref e)) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    ws.send(msg)
}

fn tcp_ref(ws: &Ws) -> Option<&TcpStream> {
    match ws.get_ref() {
        tungstenite::stream::MaybeTlsStream::Rustls(s) => Some(&s.sock),
        tungstenite::stream::MaybeTlsStream::Plain(s) => Some(s),
        _ => None,
    }
}

fn run(site: &str, url: &str, inst: u64, out: &Receiver<String>, inbox: &Sender<Msg>) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match open(site, url) {
            Ok(mut ws) => {
                backoff = Duration::from_secs(1);
                let connected_at = Instant::now();
                diag::log(inst, "signal_up", json!({"site": site}));
                if inbox.send(Msg::Up).is_err() {
                    return;
                }
                let mut ping = Instant::now();
                let mut awaiting_pong: Option<Instant> = None;
                let mut eintr_count: u32 = 0;
                loop {
                    match out.try_recv() {
                        Ok(text) => {
                            if let Err(e) = send_retry(&mut ws, Message::text(text)) {
                                diag::log(
                                    inst,
                                    "signal_down",
                                    json!({
                                        "reason": "send_err",
                                        "err": e.to_string(),
                                        "upMs": connected_at.elapsed().as_millis() as u64,
                                        "eintr": eintr_count,
                                    }),
                                );
                                break;
                            }
                            continue;
                        }
                        Err(TryRecvError::Disconnected) => {
                            if let Some(tcp) = tcp_ref(&ws) {
                                let _ = tcp.set_write_timeout(Some(Duration::from_millis(200)));
                            }
                            let _ = ws.close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "stop".into(),
                            }));
                            let _ = ws.flush();
                            diag::log(
                                inst,
                                "signal_down",
                                json!({
                                    "reason": "stopped",
                                    "code": 1000,
                                    "upMs": connected_at.elapsed().as_millis() as u64,
                                    "eintr": eintr_count,
                                }),
                            );
                            return;
                        }
                        Err(TryRecvError::Empty) => {}
                    }
                    if awaiting_pong.is_some_and(|t| t.elapsed() >= PONG_TIMEOUT) {
                        if let Some(tcp) = tcp_ref(&ws) {
                            let _ = tcp.set_write_timeout(Some(Duration::from_millis(200)));
                        }
                        let _ = ws.close(Some(CloseFrame {
                            code: CloseCode::Library(4002),
                            reason: "pong-timeout".into(),
                        }));
                        let _ = ws.flush();
                        diag::log(
                            inst,
                            "signal_down",
                            json!({
                                "reason": "pong_timeout",
                                "code": 4002,
                                "upMs": connected_at.elapsed().as_millis() as u64,
                                "eintr": eintr_count,
                            }),
                        );
                        break;
                    }
                    if ping.elapsed() >= PING_EVERY {
                        ping = Instant::now();
                        awaiting_pong.get_or_insert(ping);
                        if let Err(e) = send_retry(&mut ws, Message::text("ping")) {
                            diag::log(
                                inst,
                                "signal_down",
                                json!({
                                    "reason": "ping_send_err",
                                    "err": e.to_string(),
                                    "upMs": connected_at.elapsed().as_millis() as u64,
                                    "eintr": eintr_count,
                                }),
                            );
                            break;
                        }
                    }
                    match ws.read() {
                        Ok(Message::Text(t)) => {
                            awaiting_pong = None;
                            if t.as_str() != "pong"
                                && inbox.send(Msg::Text(t.as_str().to_owned())).is_err()
                            {
                                return;
                            }
                        }
                        Ok(Message::Pong(_)) => {
                            awaiting_pong = None;
                        }
                        Ok(Message::Close(frame)) => {
                            let code = frame.as_ref().map(|f| u16::from(f.code));
                            let close_reason = frame
                                .as_ref()
                                .map(|f| f.reason.as_str().to_owned())
                                .unwrap_or_default();
                            diag::log(
                                inst,
                                "signal_down",
                                json!({
                                    "reason": "remote_close",
                                    "code": code,
                                    "closeReason": close_reason,
                                    "upMs": connected_at.elapsed().as_millis() as u64,
                                    "eintr": eintr_count,
                                }),
                            );
                            break;
                        }
                        Ok(_) => {}
                        Err(Error::Io(e))
                            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                        Err(Error::Io(e)) if e.kind() == ErrorKind::Interrupted => {
                            eintr_count = eintr_count.saturating_add(1);
                        }
                        Err(e) => {
                            diag::log(
                                inst,
                                "signal_down",
                                json!({
                                    "reason": "read_err",
                                    "err": e.to_string(),
                                    "upMs": connected_at.elapsed().as_millis() as u64,
                                    "eintr": eintr_count,
                                }),
                            );
                            break;
                        }
                    }
                }
            }
            Err(err) => {
                diag::log(
                    inst,
                    "signal_down",
                    json!({
                        "reason": "connect_failed",
                        "err": err,
                        "backoffMs": backoff.as_millis() as u64,
                    }),
                );
            }
        }
        if inbox.send(Msg::Down).is_err() {
            return;
        }
        // Wait out the backoff, still noticing when the link hangs up.
        let end = Instant::now() + backoff;
        while Instant::now() < end {
            if let Err(RecvTimeoutError::Disconnected) =
                out.recv_timeout(Duration::from_millis(100))
            {
                return;
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

// Preserve the resolver's preferred family, but alternate IPv4/IPv6 before
// racing addresses. A blackholed route must not hold a working route hostage.
fn connect<T: Send + 'static>(
    mut addresses: Vec<SocketAddr>,
    dial: impl Fn(SocketAddr) -> Option<T> + Send + Sync + 'static,
) -> Option<T> {
    for i in 1..addresses.len() {
        if let Some(offset) = addresses[i..]
            .iter()
            .position(|a| a.is_ipv6() != addresses[i - 1].is_ipv6())
        {
            let address = addresses.remove(i + offset);
            addresses.insert(i, address);
        }
    }
    let dial = std::sync::Arc::new(dial);
    let (tx, rx) = mpsc::channel();
    // Bound temporary threads even if DNS returns an unusually large set.
    for address in addresses.into_iter().take(8) {
        let (dial, tx) = (std::sync::Arc::clone(&dial), tx.clone());
        if thread::Builder::new()
            .name("relay-connect".into())
            .spawn(move || {
                let _ = tx.send(dial(address));
            })
            .is_err()
        {
            continue;
        }
        if let Ok(Some(stream)) = rx.recv_timeout(CONNECT_STAGGER) {
            return Some(stream);
        }
    }
    drop(tx);
    rx.into_iter().flatten().next()
}

fn open(site: &str, url: &str) -> Result<Ws, String> {
    let addresses = (site, 443)
        .to_socket_addrs()
        .map_err(|e| format!("dns: {e}"))?
        .collect();
    let tcp = connect(addresses, |a| {
        TcpStream::connect_timeout(&a, Duration::from_secs(5)).ok()
    })
    .ok_or_else(|| "tcp: connect failed".to_owned())?;
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("tcp_rto: {e}"))?;
    tcp.set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("tcp_wto: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let (ws, _) = tungstenite::client_tls(url, tcp).map_err(|e| format!("ws_tls: {e}"))?;
    // Short reads from here on so outgoing messages go out promptly.
    let tcp = tcp_ref(&ws).ok_or_else(|| "tcp: unsupported stream".to_owned())?;
    tcp.set_read_timeout(Some(Duration::from_millis(20)))
        .map_err(|e| format!("tcp_poll_rto: {e}"))?;
    Ok(ws)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_family_does_not_wait_for_stalled_addresses() {
        let slow: SocketAddr = "[::1]:443".parse().unwrap();
        let slow2: SocketAddr = "[::1]:444".parse().unwrap();
        let good: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));
        let unblock = std::sync::Arc::clone(&release);
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = connect(vec![slow, slow2, good], move |address| {
                if address == slow {
                    unblock.wait();
                    return None;
                }
                assert_eq!(
                    address, good,
                    "alternate families before another slow route"
                );
                Some(address)
            });
            tx.send(result).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(2));
        release.wait();
        worker.join().unwrap();
        assert_eq!(result.unwrap(), Some(good));
    }

    #[test]
    fn refused_addresses_fall_back_and_all_failures_finish() {
        let a = "127.0.0.1:443".parse().unwrap();
        let b = "127.0.0.1:444".parse().unwrap();
        assert_eq!(connect(vec![a, b], move |x| (x == b).then_some(x)), Some(b));
        assert_eq!(connect(vec![a, b], |_| None::<SocketAddr>), None);
        assert_eq!(connect(Vec::new(), Some), None::<SocketAddr>);
    }
}
