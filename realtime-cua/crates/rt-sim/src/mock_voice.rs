// SPDX-License-Identifier: MIT

//! Local HTTP mock servers for Cohere Transcribe 2 Nano ASR and Kyutai Pocket
//! TTS streaming so `VoicePipeline` executes end-to-end (including barge-in).

use crate::mock_qwen::read_http_body;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub struct MockAsrServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl MockAsrServer {
    pub async fn start(transcripts: Vec<(&str, &str)>) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let queue = Arc::new(Mutex::new(
            transcripts
                .into_iter()
                .map(|(t, l)| (t.to_owned(), l.to_owned()))
                .collect::<VecDeque<_>>(),
        ));

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let q = Arc::clone(&queue);
                tokio::spawn(async move {
                    let _ = read_http_body(&mut stream).await;
                    let (text, lang) = q
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pop_front()
                        .unwrap_or_else(|| (String::new(), "en".to_owned()));
                    let body = serde_json::json!({
                        "text": text,
                        "language": lang,
                        "words": []
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        Ok(Self { addr, task })
    }

    pub fn host(&self) -> String {
        self.addr.ip().to_string()
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn stop(self) {
        self.task.abort();
    }
}

pub struct MockTtsServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl MockTtsServer {
    pub async fn start(chunks: usize, chunk_delay_ms: u64) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = read_http_body(&mut stream).await;
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n";
                    if stream.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    let payload = vec![0x55u8; 512];
                    for _ in 0..chunks {
                        if chunk_delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(chunk_delay_ms)).await;
                        }
                        if stream.write_all(&payload).await.is_err() {
                            return;
                        }
                        let _ = stream.flush().await;
                    }
                });
            }
        });
        Ok(Self { addr, task })
    }

    pub fn host(&self) -> String {
        self.addr.ip().to_string()
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn stop(self) {
        self.task.abort();
    }
}
