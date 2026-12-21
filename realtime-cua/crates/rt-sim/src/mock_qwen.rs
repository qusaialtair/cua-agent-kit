// SPDX-License-Identifier: MIT

//! Local OpenAI-compatible HTTP SSE server simulating `Qwen4-35B-A3B` served by
//! `vLLM` / `SGLang`. Streams incremental JSON-line `DesktopCommand`s at
//! configurable delays and records incoming request bodies for assertions.

use rt_core::DesktopCommand;
use serde_json::Value;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

#[derive(Clone, Debug)]
pub struct ScriptedAction {
    pub delay_ms: u64,
    pub command: DesktopCommand,
}

#[derive(Clone, Debug)]
pub struct RecordedQwenRequest {
    pub raw_body: String,
    pub json: Option<Value>,
}

pub struct MockQwenServer {
    addr: SocketAddr,
    recorded: Arc<Mutex<Vec<RecordedQwenRequest>>>,
    task: JoinHandle<()>,
}

impl MockQwenServer {
    pub async fn start(turns: Vec<Vec<ScriptedAction>>) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let queue = Arc::new(Mutex::new(VecDeque::from(turns)));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let q = Arc::clone(&queue);
                let rec = Arc::clone(&recorded_clone);
                tokio::spawn(async move {
                    let _ = handle_conn(stream, q, rec).await;
                });
            }
        });

        Ok(Self {
            addr,
            recorded,
            task,
        })
    }

    pub fn host(&self) -> String {
        self.addr.ip().to_string()
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn recorded_requests(&self) -> Vec<RecordedQwenRequest> {
        self.recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn stop(self) {
        self.task.abort();
    }
}

async fn handle_conn(
    mut stream: TcpStream,
    queue: Arc<Mutex<VecDeque<Vec<ScriptedAction>>>>,
    recorded: Arc<Mutex<Vec<RecordedQwenRequest>>>,
) -> anyhow::Result<()> {
    let body = read_http_body(&mut stream).await?;
    let json = serde_json::from_str::<Value>(&body).ok();
    recorded
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(RecordedQwenRequest {
            raw_body: body,
            json,
        });

    let script = queue
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop_front()
        .unwrap_or_default();

    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    stream.write_all(header.as_bytes()).await?;
    stream.flush().await?;

    for step in script {
        if step.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(step.delay_ms)).await;
        }
        let line = format!("{}\n", serde_json::to_string(&step.command)?);
        let chunk = serde_json::json!({
            "choices": [{
                "delta": { "content": line }
            }]
        });
        let sse = format!("data: {chunk}\n\n");
        if stream.write_all(sse.as_bytes()).await.is_err() {
            return Ok(());
        }
        let _ = stream.flush().await;
    }

    let _ = stream.write_all(b"data: [DONE]\n\n").await;
    let _ = stream.flush().await;
    Ok(())
}

pub(crate) async fn read_http_body(stream: &mut TcpStream) -> anyhow::Result<String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;

    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if header_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let hdr = String::from_utf8_lossy(&buf[..pos]);
                for line in hdr.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(end) = header_end {
            if buf.len() >= end + content_len {
                return Ok(String::from_utf8_lossy(&buf[end..end + content_len]).into_owned());
            }
        }
    }

    if let Some(end) = header_end {
        Ok(String::from_utf8_lossy(&buf[end..]).into_owned())
    } else {
        Ok(String::new())
    }
}
