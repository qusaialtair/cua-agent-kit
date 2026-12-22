// SPDX-License-Identifier: MIT

use crate::{BinaryFrame, MAX_CONTROL_FRAME_BYTES};
use futures_util::{SinkExt, StreamExt};
use rt_core::{BodyToBrain, BrainToBody};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, WebSocketStream};

#[derive(Clone, Debug)]
pub enum IncomingBodyPacket {
    Control(BodyToBrain),
    Binary(BinaryFrame),
}

/// WebSocket server hosted by the Fat Brain (RTX 5080 PC).
pub struct BrainServer {
    listener: TcpListener,
}

impl BrainServer {
    pub async fn bind(addr: &str) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        Ok(Self { listener })
    }

    pub fn local_addr(&self) -> anyhow::Result<std::net::SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    pub async fn accept(&self) -> anyhow::Result<BrainConnection> {
        let (stream, peer) = self.listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let ws = accept_async(stream).await?;
        tracing::info!(%peer, "body client connected");
        Ok(BrainConnection { ws })
    }
}

pub struct BrainConnection {
    ws: WebSocketStream<TcpStream>,
}

impl BrainConnection {
    pub async fn send(&mut self, msg: &BrainToBody) -> anyhow::Result<()> {
        let text = serde_json::to_string(msg)?;
        if text.len() > MAX_CONTROL_FRAME_BYTES {
            anyhow::bail!(
                "outgoing BrainToBody message exceeded {MAX_CONTROL_FRAME_BYTES} bytes"
            );
        }
        self.ws.send(Message::Text(text)).await?;
        Ok(())
    }

    pub async fn recv(&mut self) -> anyhow::Result<Option<IncomingBodyPacket>> {
        while let Some(item) = self.ws.next().await {
            match item? {
                Message::Text(text) => {
                    if text.len() > MAX_CONTROL_FRAME_BYTES {
                        anyhow::bail!("incoming control frame exceeded limit");
                    }
                    let parsed: BodyToBrain = serde_json::from_str(&text)?;
                    return Ok(Some(IncomingBodyPacket::Control(parsed)));
                }
                Message::Binary(bytes) => {
                    if let Some(frame) = BinaryFrame::decode(&bytes) {
                        return Ok(Some(IncomingBodyPacket::Binary(frame)));
                    }
                }
                Message::Close(_) => return Ok(None),
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            }
        }
        Ok(None)
    }
}
