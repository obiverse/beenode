//! Nostr relay client - tokio-tungstenite WebSocket
//!
//! Minimal implementation for connecting to relays and publishing events.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// Relay connection state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayState {
    Disconnected,
    Connecting,
    Connected,
}

/// Nostr relay client
pub struct RelayClient {
    url: String,
    state: Arc<RwLock<RelayState>>,
    tx: Option<mpsc::Sender<String>>,
}

impl RelayClient {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            state: Arc::new(RwLock::new(RelayState::Disconnected)),
            tx: None,
        }
    }

    pub async fn state(&self) -> RelayState {
        *self.state.read().await
    }

    /// Connect to relay
    pub async fn connect(&mut self) -> anyhow::Result<mpsc::Receiver<String>> {
        *self.state.write().await = RelayState::Connecting;

        tracing::debug!("[RelayClient] Connecting to: {}", self.url);

        // Add 10 second timeout to prevent hanging
        let connect_result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            connect_async(&self.url)
        ).await;

        let (ws, _) = match connect_result {
            Ok(Ok(conn)) => {
                tracing::debug!("[RelayClient] WebSocket connected");
                conn
            }
            Ok(Err(e)) => {
                tracing::error!("[RelayClient] WebSocket error: {:?}", e);
                return Err(anyhow::anyhow!("WebSocket error: {}", e));
            }
            Err(_) => {
                tracing::error!("[RelayClient] Connection timeout after 10s");
                return Err(anyhow::anyhow!("Connection timeout"));
            }
        };
        let (mut write, mut read) = ws.split();

        // Channel for outgoing messages
        let (out_tx, mut out_rx) = mpsc::channel::<String>(32);
        self.tx = Some(out_tx);

        // Channel for incoming messages
        let (in_tx, in_rx) = mpsc::channel::<String>(64);

        let state = self.state.clone();
        *state.write().await = RelayState::Connected;

        // Spawn writer task
        let state_w = state.clone();
        tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                if write.send(Message::Text(msg)).await.is_err() {
                    break;
                }
            }
            *state_w.write().await = RelayState::Disconnected;
        });

        // Spawn reader task
        let state_r = state.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = read.next().await {
                if let Message::Text(txt) = msg {
                    if in_tx.send(txt).await.is_err() {
                        break;
                    }
                }
            }
            *state_r.write().await = RelayState::Disconnected;
        });

        Ok(in_rx)
    }

    /// Send raw message
    pub async fn send(&self, msg: &str) -> anyhow::Result<()> {
        if let Some(tx) = &self.tx {
            tx.send(msg.to_string()).await?;
            Ok(())
        } else {
            anyhow::bail!("Not connected")
        }
    }

    /// Publish event (NIP-01)
    pub async fn publish(&self, event: &nostr::Event) -> anyhow::Result<()> {
        let msg = json!(["EVENT", event]).to_string();
        self.send(&msg).await
    }

    /// Publish and wait up to `wait` for the relay's verdict (NIP-01 `OK`).
    /// True only when the relay accepted the event; sent bytes are not enough.
    pub async fn publish_accepted(
        &self,
        rx: &mut mpsc::Receiver<String>,
        event: &nostr::Event,
        wait: std::time::Duration,
    ) -> bool {
        if self.publish(event).await.is_err() {
            return false;
        }
        let id = event.id.to_hex();
        tokio::time::timeout(wait, async {
            while let Some(msg) = rx.recv().await {
                if let Some(RelayMessage::Ok { event_id, accepted, .. }) = parse_relay_message(&msg) {
                    if event_id == id {
                        return accepted;
                    }
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    }

    /// Subscribe (NIP-01)
    pub async fn subscribe(&self, id: &str, filters: Vec<Value>) -> anyhow::Result<()> {
        let mut msg = vec![json!("REQ"), json!(id)];
        msg.extend(filters);
        self.send(&Value::Array(msg).to_string()).await
    }

    /// Unsubscribe (NIP-01)
    pub async fn unsubscribe(&self, id: &str) -> anyhow::Result<()> {
        let msg = json!(["CLOSE", id]).to_string();
        self.send(&msg).await
    }
}

/// Parse relay message
pub fn parse_relay_message(msg: &str) -> Option<RelayMessage> {
    let arr: Vec<Value> = serde_json::from_str(msg).ok()?;
    let cmd = arr.first()?.as_str()?;
    match cmd {
        "EVENT" => {
            let sub_id = arr.get(1)?.as_str()?.to_string();
            let event: nostr::Event = serde_json::from_value(arr.get(2)?.clone()).ok()?;
            Some(RelayMessage::Event { sub_id, event })
        }
        "OK" => {
            let event_id = arr.get(1)?.as_str()?.to_string();
            let accepted = arr.get(2)?.as_bool()?;
            let message = arr.get(3).and_then(|v| v.as_str()).map(String::from);
            Some(RelayMessage::Ok { event_id, accepted, message })
        }
        "EOSE" => {
            let sub_id = arr.get(1)?.as_str()?.to_string();
            Some(RelayMessage::Eose { sub_id })
        }
        "NOTICE" => {
            let message = arr.get(1)?.as_str()?.to_string();
            Some(RelayMessage::Notice { message })
        }
        _ => None,
    }
}

/// Relay message types
#[derive(Debug)]
pub enum RelayMessage {
    Event { sub_id: String, event: nostr::Event },
    Ok { event_id: String, accepted: bool, message: Option<String> },
    Eose { sub_id: String },
    Notice { message: String },
}

/// Auto-reconnecting relay pool
pub struct RelayPool {
    relays: Arc<RwLock<Vec<(String, RelayClient)>>>,
    shutdown: Arc<RwLock<bool>>,
}

impl RelayPool {
    pub fn new(urls: Vec<String>) -> Self {
        let relays = urls.into_iter().map(|u| (u.clone(), RelayClient::new(u))).collect();
        Self {
            relays: Arc::new(RwLock::new(relays)),
            shutdown: Arc::new(RwLock::new(false)),
        }
    }

    /// Start pool with automatic reconnection
    pub async fn start(&self) {
        let relays = self.relays.clone();
        let shutdown = self.shutdown.clone();

        tokio::spawn(async move {
            loop {
                if *shutdown.read().await { break; }

                let mut clients = relays.write().await;
                for (url, client) in clients.iter_mut() {
                    if client.state().await == RelayState::Disconnected {
                        tracing::info!("Reconnecting to {}", url);
                        let _ = client.connect().await;
                    }
                }
                drop(clients);

                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
    }

    /// Publish to all connected relays
    pub async fn publish(&self, event: &nostr::Event) -> usize {
        let clients = self.relays.read().await;
        let mut count = 0;
        for (_, client) in clients.iter() {
            if client.state().await == RelayState::Connected {
                if client.publish(event).await.is_ok() { count += 1; }
            }
        }
        count
    }

    /// Graceful shutdown
    pub async fn shutdown(&self) {
        *self.shutdown.write().await = true;
    }
}

#[cfg(test)]
mod publish_accepted_tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::TcpListener;

    /// A one-connection relay that answers EVENT with `verdict`
    /// (`Some(true)` OK, `Some(false)` rejected, `None` silence).
    async fn fake_relay(verdict: Option<bool>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                if let (Some(ok), "EVENT") = (verdict, v[0].as_str().unwrap_or("")) {
                    let reply = json!(["OK", v[1]["id"], ok, ""]).to_string();
                    ws.send(Message::Text(reply)).await.unwrap();
                }
            }
        });
        url
    }

    async fn publish_to(verdict: Option<bool>) -> bool {
        let keys = nostr::Keys::generate();
        let event = nostr::EventBuilder::text_note("hi", []).sign_with_keys(&keys).unwrap();
        let mut client = RelayClient::new(fake_relay(verdict).await);
        let mut rx = client.connect().await.unwrap();
        client.publish_accepted(&mut rx, &event, Duration::from_millis(500)).await
    }

    #[tokio::test]
    async fn published_only_when_the_relay_says_ok() {
        assert!(publish_to(Some(true)).await);
        assert!(!publish_to(Some(false)).await);
        assert!(!publish_to(None).await);
    }
}
