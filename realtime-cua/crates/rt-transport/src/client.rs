// SPDX-License-Identifier: MIT

use crate::{BinaryFrame, MAX_CONTROL_FRAME_BYTES};
use futures_util::{SinkExt, StreamExt};
use rt_core::{BodyToBrain, BrainToBody};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

/// WebSocket client hosted by the Thin Body (M2 MacBook Air or Windows loopback).
pub struct BodyClient {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl BodyClient {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let (ws, _) = connect_async(url).await?;
        if let MaybeTlsStream::Plain(tcp) = ws.get_ref() {
            let _ = tcp.set_nodelay(true);
        }
        tracing::info!(%url, "connected to brain server");
        Ok(Self { ws })
    }

    pub async fn send_control(&mut self, msg: &BodyToBrain) -> anyhow::Result<()> {
        let text = serde_json::to_string(msg)?;
        if text.len() > MAX_CONTROL_FRAME_BYTES {
            anyhow::bail!(
                "outgoing BodyToBrain message exceeded {MAX_CONTROL_FRAME_BYTES} bytes"
            );
        }
        self.ws.send(Message::Text(text)).await?;
        Ok(())
    }

    pub async fn send_binary_frame(&mut self, frame: &BinaryFrame) -> anyhow::Result<()> {
        self.ws.send(Message::Binary(frame.encode())).await?;
        Ok(())
    }

    pub async fn recv(&mut self) -> anyhow::Result<Option<BrainToBody>> {
        while let Some(item) = self.ws.next().await {
            match item? {
                Message::Text(text) => {
                    if text.len() > MAX_CONTROL_FRAME_BYTES {
                        anyhow::bail!("incoming BrainToBody frame exceeded limit");
                    }
                    let parsed: BrainToBody = serde_json::from_str(&text)?;
                    return Ok(Some(parsed));
                }
                Message::Close(_) => return Ok(None),
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            }
        }
        Ok(None)
    }

    pub async fn close(mut self) {
        let _ = self.ws.close(None).await;
    }
}
