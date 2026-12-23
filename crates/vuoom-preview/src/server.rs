//! Localhost WebSocket server that streams composited preview frames ("latest wins").
//!
//! Binds an ephemeral `127.0.0.1` port (returned to the webview), and pushes the most
//! recent packed frame to each connected client via a `watch` channel, so a slow client
//! never backs up the compositor. See `docs/05-Compositing-and-Preview.md`.

use futures_util::future::{select, Either};
use futures_util::{SinkExt, StreamExt};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;

const MAX_CLIENTS: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Generate a 128-bit random session token, hex-encoded to 32 ASCII chars.
///
/// Any local process can reach the preview port, so the frontend must prove it is the
/// legitimate client by presenting this token in the WS upgrade path. 128 bits from the OS
/// CSPRNG is far beyond guessable for a short-lived localhost socket.
fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    // The OS RNG is the same source the WS handshake itself relies on; a failure here means
    // the platform has no entropy source, in which case refusing to start is correct.
    getrandom::getrandom(&mut bytes).expect("OS RNG unavailable for preview auth token");
    let mut token = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        // char::from_digit is infallible for a radix-16 nibble (0..=15).
        token.push(char::from_digit(u32::from(b >> 4), 16).unwrap());
        token.push(char::from_digit(u32::from(b & 0x0f), 16).unwrap());
    }
    token
}

/// A handle for publishing the latest packed preview frame.
///
/// The frame is held as a ready-to-send WebSocket message: its bytes are reference
/// counted, so handing it to a client clones a pointer, not megabytes of pixels.
#[derive(Clone)]
pub struct FrameSink {
    tx: watch::Sender<Message>,
}

impl FrameSink {
    /// Retain the latest packed frame even while the webview is disconnected.
    pub fn publish(&self, frame: Vec<u8>) {
        self.tx.send_replace(Message::binary(frame));
    }

    /// Forget the previous clip before another stream connects.
    pub fn clear(&self) {
        self.publish(Vec::new());
    }
}

fn latest(rx: &mut watch::Receiver<Message>) -> Option<Message> {
    let frame = rx.borrow_and_update();
    (!frame.is_empty()).then(|| frame.clone())
}

async fn within_deadline<F: std::future::Future>(io: F) -> Option<F::Output> {
    timeout(IO_TIMEOUT, io).await.ok()
}

/// A `127.0.0.1` WebSocket server streaming composited frames to the webview.
pub struct PreviewServer {
    port: u16,
    token: String,
    sink: FrameSink,
}

impl PreviewServer {
    /// Bind an ephemeral localhost port and start accepting preview clients.
    ///
    /// Each instance mints a random session token; a client must present it in the WS
    /// upgrade path (`/ws/{token}`) or the connection is refused before it upgrades. This
    /// stops any other local process from opening the socket and reading the user's screen.
    ///
    /// # Errors
    /// Returns an [`io::Error`] if the listener cannot bind.
    pub async fn start() -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let token = generate_token();
        let (tx, _rx) = watch::channel(Message::binary(Vec::new()));
        let sink = FrameSink { tx: tx.clone() };

        let clients = Arc::new(Semaphore::new(MAX_CLIENTS));
        let accept_token = token.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _addr)) => {
                        let _ = stream.set_nodelay(true);
                        let Ok(permit) = Arc::clone(&clients).try_acquire_owned() else {
                            continue;
                        };
                        let tx = tx.clone();
                        let token = accept_token.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            serve_client(stream, tx, token).await;
                        });
                    }
                    Err(e) => {
                        tracing::warn!("preview accept failed: {e}");
                        sleep(ACCEPT_BACKOFF).await;
                    }
                }
            }
        });

        Ok(Self { port, token, sink })
    }

    /// The bound port, pass it to the webview so it can connect.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The per-session auth token the webview must include in the WS URL path.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// A cloneable handle for publishing frames from the compositor.
    #[must_use]
    pub fn sink(&self) -> FrameSink {
        self.sink.clone()
    }
}

async fn serve_client(stream: TcpStream, tx: watch::Sender<Message>, token: String) {
    let expected_path = format!("/ws/{token}");
    // Validate the token during the WS upgrade: on mismatch we return 403 and the handshake
    // is rejected before it ever upgrades, so an unauthorized peer never receives a frame.
    // The Result<Response, ErrorResponse> shape is tungstenite's `Callback` contract, the
    // large Err variant is not ours to box.
    #[allow(clippy::result_large_err)]
    let check_token = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        if req.uri().path() == expected_path {
            Ok(resp)
        } else {
            let mut err = ErrorResponse::new(Some("invalid preview token".to_string()));
            *err.status_mut() = StatusCode::FORBIDDEN;
            Err(err)
        }
    };
    let handshake = tokio_tungstenite::accept_hdr_async(stream, check_token);
    let ws = match within_deadline(handshake).await {
        None => return,
        Some(Ok(ws)) => ws,
        Some(Err(e)) => {
            tracing::debug!("preview handshake rejected: {e}");
            return;
        }
    };
    let (mut write, mut read) = ws.split();
    let mut rx = tx.subscribe();
    drop(tx);
    // Immediately deliver the latest published frame to newly connected or reconnecting
    // clients so hidden-window reconnects restore the stage without waiting for a new seek.
    if let Some(initial) = latest(&mut rx) {
        if !matches!(within_deadline(write.send(initial)).await, Some(Ok(()))) {
            return;
        }
    }
    loop {
        let should_send = {
            let changed = std::pin::pin!(rx.changed());
            let incoming = std::pin::pin!(read.next());
            match select(changed, incoming).await {
                Either::Left((Ok(()), _)) => true,
                Either::Left((Err(_), _)) => break,
                Either::Right((Some(Ok(Message::Close(_))) | Some(Err(_)) | None, _)) => break,
                Either::Right((Some(Ok(_)), _)) => false,
            }
        };
        if !should_send {
            continue;
        }
        // A cheap clone: the message's `Bytes` payload is shared, not copied.
        let Some(frame) = latest(&mut rx) else {
            continue;
        };
        if !matches!(within_deadline(write.send(frame)).await, Some(Ok(()))) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_replays_only_the_latest_uncleared_frame() {
        let (tx, rx) = watch::channel(Message::binary(Vec::new()));
        let sink = FrameSink { tx };
        sink.publish(vec![1]);
        drop(rx);
        sink.publish(vec![2]);
        let mut client = sink.tx.subscribe();
        assert_eq!(latest(&mut client), Some(Message::binary(vec![2])));
        sink.clear();
        assert!(latest(&mut client).is_none());
        assert!(latest(&mut sink.tx.subscribe()).is_none());
        sink.publish(vec![3]);
        assert_eq!(latest(&mut client), Some(Message::binary(vec![3])));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_io_times_out_and_frees_a_client_slot() {
        let clients = Arc::new(Semaphore::new(MAX_CLIENTS));
        let mut permits: Vec<_> = (0..8)
            .map(|_| Arc::clone(&clients).try_acquire_owned().unwrap())
            .collect();
        assert!(Arc::clone(&clients).try_acquire_owned().is_err());
        let start = tokio::time::Instant::now();
        assert!(within_deadline(std::future::pending::<()>())
            .await
            .is_none());
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        permits.pop();
        assert!(clients.try_acquire_owned().is_ok());
        assert!(ACCEPT_BACKOFF > Duration::ZERO && ACCEPT_BACKOFF < IO_TIMEOUT);
    }

    #[tokio::test]
    async fn server_binds_an_ephemeral_port() {
        let server = PreviewServer::start().await.expect("bind");
        assert!(server.port() > 0);
        // Publishing with no clients connected must not panic.
        server.sink().publish(vec![1, 2, 3]);
    }

    #[test]
    fn tokens_are_128_bit_hex_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 32, "128 bits hex-encodes to 32 chars");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "each token must be distinct");
    }
}
