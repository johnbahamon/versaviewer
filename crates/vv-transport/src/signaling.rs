//! Signaling client: JSON messages over a WebSocket.
//!
//! One [`SignalingClient`] is one connection. It never reconnects by itself:
//! [`SignalingClient::recv`] returns `None` once the connection is gone and
//! the owner decides what to do (the agent connects again, see `vv-engine`).
//!
//! A connection that dies silently (cable pulled, server machine asleep) is
//! detected with keep-alive pings: without them a client that only listens
//! would wait forever on a dead socket.

use anyhow::{Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use std::fmt;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};
use vv_protocol::signal::{ClientMessage, ServerMessage};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the client pings the server. The pong proves the link is alive.
const PING_INTERVAL: Duration = Duration::from_secs(15);
/// No frame at all for this long (two pings unanswered) means the link is dead.
const IDLE_TIMEOUT: Duration = Duration::from_secs(40);
/// A second chance before giving the link up. The silence may have been
/// ours: a process that was suspended, or a machine that slept, wakes up
/// with the idle time long gone and the server's messages still waiting to
/// be read. Those are worth reading (one of them may say that a session
/// ended), and if they are there the link is not dead.
const WAKE_GRACE: Duration = Duration::from_secs(2);

/// Why a connection attempt failed.
#[derive(Debug)]
pub enum ConnectError {
    /// The URL itself is unusable; trying again cannot help.
    InvalidUrl { url: String, detail: String },
    /// The server could not be reached right now.
    Unreachable { url: String, detail: String },
}

impl ConnectError {
    /// Whether trying again later can succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(self, ConnectError::Unreachable { .. })
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::InvalidUrl { url, detail } => {
                write!(f, "invalid signaling server URL {url}: {detail}")
            }
            ConnectError::Unreachable { url, detail } => {
                write!(f, "cannot reach signaling server {url}: {detail}")
            }
        }
    }
}

impl std::error::Error for ConnectError {}

pub struct SignalingClient {
    tx: mpsc::UnboundedSender<ClientMessage>,
    rx: mpsc::UnboundedReceiver<ServerMessage>,
}

impl SignalingClient {
    /// Connects to `url` (e.g. `ws://192.168.1.10:8080`).
    pub async fn connect(url: &str) -> Result<Self, ConnectError> {
        let invalid = |detail: String| ConnectError::InvalidUrl { url: url.to_owned(), detail };
        let unreachable = |detail: String| ConnectError::Unreachable { url: url.to_owned(), detail };
        // Checked before touching the network: the library only looks at the
        // scheme after the TCP connection is up, so a mistyped URL pointing
        // at an unreachable host would otherwise look like a network problem.
        let request = url.into_client_request().map_err(|e| invalid(e.to_string()))?;
        if !matches!(request.uri().scheme_str(), Some("ws" | "wss")) {
            return Err(invalid("expected ws:// or wss://".into()));
        }
        let (ws, _) = match tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async(request),
        )
        .await
        {
            Err(_) => return Err(unreachable("timed out".into())),
            Ok(Err(e @ (tungstenite::Error::Url(_) | tungstenite::Error::HttpFormat(_)))) => {
                return Err(invalid(e.to_string()));
            }
            Ok(Err(e)) => return Err(unreachable(e.to_string())),
            Ok(Ok(ws)) => ws,
        };
        let (mut sink, mut stream) = ws.split();

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ClientMessage>();
        let (in_tx, in_rx) = mpsc::unbounded_channel::<ServerMessage>();
        // Dropped by the reader when the connection ends, which stops the writer.
        let (closed_tx, mut closed_rx) = watch::channel(());

        tokio::spawn(async move {
            let mut ping = tokio::time::interval_at(
                tokio::time::Instant::now() + PING_INTERVAL,
                PING_INTERVAL,
            );
            ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let frame = tokio::select! {
                    msg = out_rx.recv() => {
                        let Some(msg) = msg else { break }; // client dropped
                        match vv_protocol::encode(&msg) {
                            Ok(text) => Message::text(text),
                            Err(e) => {
                                tracing::error!("encoding signaling message: {e}");
                                continue;
                            }
                        }
                    }
                    _ = ping.tick() => Message::Ping(Default::default()),
                    _ = closed_rx.changed() => break,
                };
                if let Err(e) = sink.send(frame).await {
                    tracing::warn!("signaling send failed: {e}");
                    break;
                }
            }
            let _ = sink.close().await;
        });

        tokio::spawn(async move {
            let _closed_tx = closed_tx;
            let reason = loop {
                let frame = tokio::select! {
                    frame = tokio::time::timeout(IDLE_TIMEOUT, stream.next()) => frame,
                    _ = in_tx.closed() => break "client closed".to_owned(),
                };
                let frame = match frame {
                    Ok(frame) => Ok(frame),
                    Err(_) => tokio::time::timeout(WAKE_GRACE, stream.next()).await,
                };
                match frame {
                    Err(_) => break "no response from the server".to_owned(),
                    Ok(None) | Ok(Some(Ok(Message::Close(_)))) => break "closed by the server".to_owned(),
                    Ok(Some(Ok(Message::Text(text)))) => {
                        match vv_protocol::decode::<ServerMessage>(&text) {
                            Ok(msg) => {
                                if in_tx.send(msg).is_err() {
                                    break "client closed".to_owned();
                                }
                            }
                            Err(e) => tracing::warn!("invalid signaling message: {e}"),
                        }
                    }
                    // Pings, pongs: all they say is that the link is alive.
                    Ok(Some(Ok(_))) => {}
                    Ok(Some(Err(e))) => break e.to_string(),
                }
            };
            tracing::info!("signaling connection closed ({reason})");
        });

        Ok(Self { tx: out_tx, rx: in_rx })
    }

    pub fn send(&self, msg: ClientMessage) -> Result<()> {
        self.tx.send(msg).map_err(|_| anyhow!("signaling connection closed"))
    }

    /// Next message from the server; `None` once the connection is gone.
    pub async fn recv(&mut self) -> Option<ServerMessage> {
        self.rx.recv().await
    }
}
