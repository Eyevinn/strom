//! WebSocket client for real-time bidirectional updates.
//!
//! Supports both WASM (using gloo-net) and native (using tokio-tungstenite) platforms.

use std::sync::mpsc::Sender;
use strom_types::StromEvent;

use crate::state::{AppMessage, ConnectionState};

/// WebSocket client for connecting to the backend event stream.
pub struct WebSocketClient {
    url: String,
    /// Optional auth token for authentication
    auth_token: Option<String>,
    /// Native connection task. Aborted on drop so a replaced or discarded client
    /// stops reconnecting. WASM reloads the page instead and keeps no handle.
    #[cfg(not(target_arch = "wasm32"))]
    task: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for WebSocketClient {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl WebSocketClient {
    /// Create a new WebSocket client (WASM only, no auth).
    #[cfg(target_arch = "wasm32")]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            auth_token: None,
        }
    }

    /// Create a new WebSocket client with auth token (native only).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_with_auth(url: impl Into<String>, auth_token: Option<String>) -> Self {
        Self {
            url: url.into(),
            auth_token,
            task: None,
        }
    }

    /// Connect to the WebSocket and start listening for events.
    /// Automatically reconnects on disconnect with exponential backoff.
    ///
    /// The `tx` sender will be used to send messages to the main UI thread.
    /// The `ctx` is used to request repaints when events are received.
    ///
    /// On native, the connection task ends when this client is dropped. Calling
    /// `connect` again on the same client stops the previous task first.
    pub fn connect(&mut self, tx: Sender<AppMessage>, ctx: egui::Context) {
        tracing::info!("Connecting to WebSocket: {}", self.url);

        // Build URL with auth token as query parameter if present
        let url = if let Some(ref token) = self.auth_token {
            if self.url.contains('?') {
                format!("{}&auth_token={}", self.url, token)
            } else {
                format!("{}?auth_token={}", self.url, token)
            }
        } else {
            self.url.clone()
        };

        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen_futures::spawn_local;
            spawn_local(async move {
                Self::wasm_connection_loop(url, tx, ctx).await;
            });
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(old) = self.task.take() {
                old.abort();
            }
            self.task = Some(tokio::spawn(async move {
                Self::native_connection_loop(url, tx, ctx).await;
            }));
        }
    }
}

// ============================================================================
// WASM Implementation (using gloo-net)
// ============================================================================

#[cfg(target_arch = "wasm32")]
impl WebSocketClient {
    async fn wasm_connection_loop(url: String, tx: Sender<AppMessage>, ctx: egui::Context) {
        use futures_util::stream::StreamExt;
        use gloo_net::websocket::{futures::WebSocket, Message};
        use gloo_timers::future::sleep;
        use std::time::Duration;

        let mut attempt = 1u32;

        loop {
            // Notify that we're attempting to connect
            let _ = tx.send(AppMessage::ConnectionStateChanged(
                ConnectionState::Reconnecting { attempt },
            ));
            ctx.request_repaint();

            tracing::info!("WebSocket connection attempt {} to: {}", attempt, url);

            match WebSocket::open(&url) {
                Ok(mut ws) => {
                    tracing::info!(
                        "WebSocket handshake initiated, waiting for stream readiness..."
                    );

                    // Track if we've marked as connected
                    let mut marked_connected = false;

                    // Read messages from the WebSocket
                    while let Some(msg) = ws.next().await {
                        match msg {
                            Ok(Message::Text(text)) => {
                                // Only mark as connected after we receive a valid text message
                                if !marked_connected {
                                    tracing::info!(
                                        "Received text message from backend - connection confirmed"
                                    );
                                    let _ = tx.send(AppMessage::ConnectionStateChanged(
                                        ConnectionState::Connected,
                                    ));
                                    ctx.request_repaint();
                                    marked_connected = true;
                                    attempt = 1;
                                }

                                tracing::trace!("Received WebSocket message: {}", text);

                                // Parse the event
                                match serde_json::from_str::<StromEvent>(&text) {
                                    Ok(event) => {
                                        tracing::trace!(
                                            "Parsed WebSocket event: {}",
                                            event.description()
                                        );
                                        let _ = tx.send(AppMessage::Event(event));
                                        ctx.request_repaint();
                                    }
                                    Err(err) => {
                                        tracing::error!("Failed to parse WebSocket event: {}", err);
                                    }
                                }
                            }
                            Ok(Message::Bytes(_)) => {
                                tracing::trace!("Received binary message (ignored)");
                            }
                            Err(e) => {
                                tracing::error!("WebSocket error: {:?}", e);
                                break;
                            }
                        }
                    }

                    // Connection closed
                    if marked_connected {
                        tracing::warn!("WebSocket connection lost, will attempt to reconnect...");
                    } else {
                        tracing::warn!("WebSocket connection attempt failed, will retry...");
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to open WebSocket: {:?}", e);
                }
            }

            // Wait before reconnecting (exponential backoff with max 10 seconds)
            let delay_ms = (1000u64 * 2u64.pow(attempt.min(4) - 1)).min(10000);
            tracing::info!("Waiting {}ms before reconnection attempt...", delay_ms);
            sleep(Duration::from_millis(delay_ms)).await;

            attempt += 1;
        }
    }
}

// ============================================================================
// Native Implementation (using tokio-tungstenite)
// ============================================================================

#[cfg(not(target_arch = "wasm32"))]
impl WebSocketClient {
    async fn native_connection_loop(url: String, tx: Sender<AppMessage>, ctx: egui::Context) {
        use futures_util::stream::StreamExt;
        use tokio::time::{sleep, Duration};
        use tokio_tungstenite::{connect_async, tungstenite::Message};

        let mut attempt = 1u32;

        loop {
            // Notify that we're attempting to connect
            let _ = tx.send(AppMessage::ConnectionStateChanged(
                ConnectionState::Reconnecting { attempt },
            ));
            ctx.request_repaint();

            tracing::info!("WebSocket connection attempt {} to: {}", attempt, url);

            match connect_async(&url).await {
                Ok((mut ws_stream, _)) => {
                    tracing::info!("WebSocket connected successfully");

                    // Track if we've marked as connected
                    let mut marked_connected = false;

                    // Read messages from the WebSocket
                    while let Some(msg_result) = ws_stream.next().await {
                        match msg_result {
                            Ok(Message::Text(text)) => {
                                // Only mark as connected after we receive a valid text message
                                if !marked_connected {
                                    tracing::info!(
                                        "Received text message from backend - connection confirmed"
                                    );
                                    let _ = tx.send(AppMessage::ConnectionStateChanged(
                                        ConnectionState::Connected,
                                    ));
                                    ctx.request_repaint();
                                    marked_connected = true;
                                    attempt = 1;
                                }

                                tracing::trace!("Received WebSocket message: {}", text);

                                // Parse the event
                                match serde_json::from_str::<StromEvent>(&text) {
                                    Ok(event) => {
                                        tracing::trace!(
                                            "Parsed WebSocket event: {}",
                                            event.description()
                                        );
                                        let _ = tx.send(AppMessage::Event(event));
                                        ctx.request_repaint();
                                    }
                                    Err(err) => {
                                        tracing::error!("Failed to parse WebSocket event: {}", err);
                                    }
                                }
                            }
                            Ok(Message::Binary(_)) => {
                                tracing::trace!("Received binary message (ignored)");
                            }
                            Ok(Message::Ping(_)) => {
                                // Pong is automatically handled by tokio-tungstenite
                                tracing::trace!("Received ping");
                            }
                            Ok(Message::Pong(_)) => {
                                tracing::trace!("Received pong");
                            }
                            Ok(Message::Close(_)) => {
                                tracing::info!("WebSocket closed by server");
                                break;
                            }
                            Ok(Message::Frame(_)) => {
                                // Raw frames are not used
                            }
                            Err(e) => {
                                tracing::error!("WebSocket error: {:?}", e);
                                break;
                            }
                        }
                    }

                    // Connection closed
                    if marked_connected {
                        tracing::warn!("WebSocket connection lost, will attempt to reconnect...");
                    } else {
                        tracing::warn!("WebSocket connection attempt failed, will retry...");
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to connect WebSocket: {:?}", e);
                }
            }

            // Wait before reconnecting (exponential backoff with max 10 seconds)
            let delay_ms = (1000u64 * 2u64.pow(attempt.min(4) - 1)).min(10000);
            tracing::info!("Waiting {}ms before reconnection attempt...", delay_ms);
            sleep(Duration::from_millis(delay_ms)).await;

            attempt += 1;
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Duration;

    /// A URL on a local port with nothing listening, so every attempt fails at once.
    fn closed_port_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("ws://127.0.0.1:{port}/api/ws")
    }

    /// Dropping the client must end its reconnect loop (#913). The first backoff is
    /// 1 s, so after the drop a live loop would send `Reconnecting { attempt: 2 }`
    /// within the 2.5 s wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_client_stops_reconnecting() {
        let (tx, rx) = channel();
        let mut client = WebSocketClient::new_with_auth(closed_port_url(), None);
        client.connect(tx, egui::Context::default());

        let first = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first attempt");
        assert!(matches!(
            first,
            AppMessage::ConnectionStateChanged(ConnectionState::Reconnecting { attempt: 1 })
        ));

        drop(client);
        // Anything already queued before the drop is not a failure.
        while rx.try_recv().is_ok() {}

        let got = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_millis(2500)))
            .await
            .unwrap();
        assert!(
            matches!(got, Err(RecvTimeoutError::Disconnected)),
            "loop kept running after the client was dropped"
        );
    }

    /// A second `connect` on the same client must stop the first task (#913). The first
    /// task owns the only sender of `rx1`, so once it is aborted `rx1` is disconnected.
    /// Without the abort the first loop keeps running, sends `Reconnecting { attempt: 2 }`
    /// after its 1 s backoff and `rx1` never reports `Disconnected`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_connect_stops_previous_loop() {
        let (tx1, rx1) = channel();
        let (tx2, rx2) = channel();
        let mut client = WebSocketClient::new_with_auth(closed_port_url(), None);
        client.connect(tx1, egui::Context::default());

        let first = rx1
            .recv_timeout(Duration::from_secs(5))
            .expect("first attempt");
        assert!(matches!(
            first,
            AppMessage::ConnectionStateChanged(ConnectionState::Reconnecting { attempt: 1 })
        ));

        client.connect(tx2, egui::Context::default());
        // Anything already queued before the second connect is not a failure.
        while rx1.try_recv().is_ok() {}

        let wait = Duration::from_millis(2500);
        let got = tokio::task::spawn_blocking(move || rx1.recv_timeout(wait))
            .await
            .unwrap();
        assert!(
            matches!(got, Err(RecvTimeoutError::Disconnected)),
            "previous loop kept running after a second connect"
        );

        // The replacement task is alive and reports its own first attempt.
        let second = rx2
            .recv_timeout(Duration::from_secs(5))
            .expect("replacement attempt");
        assert!(matches!(
            second,
            AppMessage::ConnectionStateChanged(ConnectionState::Reconnecting { attempt: 1 })
        ));
    }
}
