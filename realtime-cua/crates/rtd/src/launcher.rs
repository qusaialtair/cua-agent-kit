// SPDX-License-Identifier: MIT

//! Open Skydive Launcher & Control Center (`rtd launcher`).
//!
//! Serves an embedded single-page native-style desktop control center on
//! `127.0.0.1:<port>` with zero external web-framework dependencies and opens
//! it in a chromeless app window (Edge/Chrome `--app` on Windows, `open` on
//! macOS, `xdg-open` on Linux). Provides live bidirectional sync with the
//! floating Skydive capsule (`rt-hud`), 1-click RTX 5080 local model control,
//! live latency/KV telemetry via Server-Sent Events, readiness checks, and
//! in-process 12-task benchmarking.

use crate::skydive_cli::{DoctorArgs, LauncherArgs, SkydiveArgs};
use crate::skydive_runner::{collect_doctor_checks, parse_speed, run_skydive_with_hooks, LiveControlHooks};
use rt_bench::live_runner::{run_live_benchmark, BenchConfig};
use rt_core::ActionSpeed;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, Mutex};

const LAUNCHER_HTML: &str = include_str!("launcher_ui.html");

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct SessionSettings {
    qwen4_host: String,
    qwen4_port: u16,
    qwen4_model: String,
    vision_mode: String,
    video_fps: f64,
    speed: String,
    guide_mode: bool,
    dry_run: bool,
    allow_shell: bool,
    browser_fast_path: String,
    max_capture_width: u32,
    no_hud: bool,
    no_overlay: bool,
    voice: bool,
    custom_instructions: String,
    blocked_apps: Vec<String>,
    confirm_apps: Vec<String>,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            qwen4_host: "127.0.0.1".to_owned(),
            qwen4_port: 8080,
            qwen4_model: "qwen4-35b-a3b-ud-q4_k_xl".to_owned(),
            vision_mode: "auto".to_owned(),
            video_fps: 2.0,
            speed: "fast".to_owned(),
            guide_mode: false,
            dry_run: false,
            allow_shell: false,
            browser_fast_path: "auto".to_owned(),
            max_capture_width: 960,
            no_hud: false,
            no_overlay: false,
            voice: true,
            custom_instructions: String::new(),
            blocked_apps: Vec::new(),
            confirm_apps: Vec::new(),
        }
    }
}

struct RunningSession {
    task: tokio::task::JoinHandle<()>,
    intent_tx: mpsc::UnboundedSender<String>,
    mode_tx: mpsc::UnboundedSender<bool>,
    speed_tx: mpsc::UnboundedSender<ActionSpeed>,
    stop_tx: mpsc::UnboundedSender<()>,
}

struct LauncherState {
    url: String,
    settings: SessionSettings,
    custom_instructions: Arc<std::sync::Mutex<String>>,
    session: Option<RunningSession>,
    last_telemetry: Option<Value>,
    bench_running: bool,
    event_tx: broadcast::Sender<Value>,
}

/// Opens the Launcher UI in a chromeless desktop app window (Edge/Chrome `--app`
/// on Windows, default browser/app on macOS & Linux).
pub fn open_launcher_window(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let candidates = [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ];
        for bin in candidates {
            if Path::new(bin).exists() {
                let _ = StdCommand::new(bin)
                    .args([
                        &format!("--app={url}"),
                        "--window-size=1040,740",
                        "--new-window",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                return;
            }
        }
        let _ = StdCommand::new("cmd")
            .args(["/C", "start", "", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = StdCommand::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = StdCommand::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Spawns `rtd launcher` detached when a user clicks the `UI` button inside a
/// standalone `rt-hud` floating pill.
pub fn spawn_detached_launcher() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = StdCommand::new(exe)
            .arg("launcher")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

pub async fn run_launcher(args: LauncherArgs) -> anyhow::Result<()> {
    let _ = rt_capture::prepare_window_server();
    let bind_addr = format!("127.0.0.1:{}", args.port);
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(_) => {
            // If another Launcher instance is already bound on `args.port`, just
            // pop open its window and return cleanly instead of erroring.
            let existing = format!("http://127.0.0.1:{}", args.port);
            if !args.no_browser {
                open_launcher_window(&existing);
            }
            tracing::info!(url = %existing, "launcher already listening; opened window");
            return Ok(());
        }
    };
    let actual_port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{actual_port}");
    tracing::info!(%url, "Open Skydive Launcher listening");
    println!("Open Skydive Launcher ready at {url}");

    let (event_tx, _) = broadcast::channel::<Value>(128);
    let mut settings = SessionSettings::default();
    settings.qwen4_host = args.qwen4_host;
    settings.qwen4_port = args.qwen4_port;
    settings.qwen4_model = args.qwen4_model;

    let state = Arc::new(Mutex::new(LauncherState {
        url: url.clone(),
        settings,
        custom_instructions: Arc::new(std::sync::Mutex::new(String::new())),
        session: None,
        last_telemetry: None,
        bench_running: false,
        event_tx,
    }));

    // Track latest telemetry in LauncherState so newly opened tabs immediately see it.
    {
        let mut rx = state.lock().await.event_tx.subscribe();
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
                if kind == "telemetry" {
                    st.lock().await.last_telemetry = Some(ev);
                } else if kind == "mode" {
                    if let Some(g) = ev.get("guide_mode").and_then(Value::as_bool) {
                        st.lock().await.settings.guide_mode = g;
                    }
                } else if kind == "speed" {
                    if let Some(sp) = ev.get("speed").and_then(Value::as_str) {
                        st.lock().await.settings.speed = sp.to_owned();
                    }
                }
            }
        });
    }

    // Auto-start Cohere Transcribe 2 Nano CPU ASR (:8091, 0 MB VRAM) in the
    // background if offline so voice works seamlessly out-of-the-box.
    tokio::task::spawn_blocking(|| {
        if !probe_asr_endpoint("127.0.0.1", 8091)
            .get("online")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let _ = trigger_local_model_script("cohere_asr");
        }
    });

    if !args.no_autostart {
        let _ = start_session_inner(&state, None, None).await;
    }

    if !args.no_browser {
        open_launcher_window(&url);
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = handle_http_client(stream, st).await {
                tracing::debug!(%err, "launcher HTTP connection closed");
            }
        });
    }
}

async fn start_session_inner(
    state: &Arc<Mutex<LauncherState>>,
    override_settings: Option<SessionSettings>,
    initial_goal: Option<String>,
) -> Value {
    let mut guard = state.lock().await;
    if let Some(prev) = guard.session.take() {
        prev.task.abort();
    }
    if let Some(s) = override_settings {
        if let Ok(mut ci) = guard.custom_instructions.lock() {
            *ci = s.custom_instructions.clone();
        }
        guard.settings = s;
    }
    let cfg = guard.settings.clone();
    let event_tx = guard.event_tx.clone();
    let launcher_url = guard.url.clone();
    let custom_instructions = Arc::clone(&guard.custom_instructions);

    let (intent_tx, intent_rx) = mpsc::unbounded_channel::<String>();
    let (mode_tx, mode_rx) = mpsc::unbounded_channel::<bool>();
    let (speed_tx, speed_rx) = mpsc::unbounded_channel::<ActionSpeed>();
    let (stop_tx, stop_rx) = mpsc::unbounded_channel::<()>();

    let skydive_args = SkydiveArgs {
        qwen4_host: cfg.qwen4_host.clone(),
        qwen4_port: cfg.qwen4_port,
        qwen4_model: cfg.qwen4_model.clone(),
        api_key: None,
        qwen4_tls: false,
        reasoning_effort: "none".to_owned(),
        vision_mode: cfg.vision_mode.clone(),
        video_fps: cfg.video_fps,
        speed: cfg.speed.clone(),
        guide_mode: cfg.guide_mode,
        dry_run: cfg.dry_run,
        allow_shell: cfg.allow_shell,
        browser_fast_path: cfg.browser_fast_path.clone(),
        cua_driver_socket: None,
        max_capture_width: cfg.max_capture_width,
        goal: initial_goal,
        one_shot: false,
        timeout_secs: 60,
        no_hud: cfg.no_hud,
        no_overlay: cfg.no_overlay,
        voice: cfg.voice,
        asr_host: "127.0.0.1".to_owned(),
        asr_port: 8091,
        tts_port: 8092,
        blocked_apps: cfg.blocked_apps.clone(),
        confirm_apps: cfg.confirm_apps.clone(),
    };

    let hooks = LiveControlHooks {
        external_intent_rx: Some(intent_rx),
        external_mode_rx: Some(mode_rx),
        external_speed_rx: Some(speed_rx),
        external_stop_rx: Some(stop_rx),
        event_tx: Some(event_tx.clone()),
        launcher_url: Some(launcher_url),
        custom_instructions: Some(custom_instructions),
    };

    let st_done = Arc::clone(state);
    let ev_done = event_tx.clone();
    let task = tokio::spawn(async move {
        if let Err(err) = run_skydive_with_hooks(skydive_args, hooks).await {
            tracing::warn!(%err, "skydive session exited with error");
            let _ = ev_done.send(json!({"kind": "error", "message": err.to_string()}));
        }
        let mut g = st_done.lock().await;
        g.session = None;
        let _ = ev_done.send(json!({"kind": "session", "running": false}));
    });

    guard.session = Some(RunningSession {
        task,
        intent_tx,
        mode_tx,
        speed_tx,
        stop_tx,
    });
    let _ = event_tx.send(json!({"kind": "session", "running": true, "settings": cfg}));
    json!({"ok": true, "running": true})
}

fn probe_local_llm(host: &str, port: u16) -> Value {
    let url = format!("http://{host}:{port}/v1/models");
    let t0 = Instant::now();
    match ureq::get(&url)
        .config()
        .timeout_global(Some(Duration::from_millis(800)))
        .build()
        .call()
    {
        Ok(mut resp) => {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
            let model = parsed
                .get("data")
                .and_then(|d| d.as_array())
                .and_then(|a| a.first())
                .and_then(|m| m.get("id"))
                .and_then(|s| s.as_str())
                .unwrap_or("unknown");
            json!({
                "online": true,
                "model": model,
                "latency_ms": t0.elapsed().as_millis() as u64,
                "vision_image": body.contains("\"image\""),
                "vision_video": body.contains("\"video\""),
            })
        }
        Err(_) => json!({
            "online": false,
            "model": null,
            "latency_ms": null,
            "vision_image": false,
            "vision_video": false,
        }),
    }
}

fn probe_asr_endpoint(host: &str, port: u16) -> Value {
    let url = format!("http://{host}:{port}/health");
    let t0 = Instant::now();
    match ureq::get(&url)
        .config()
        .timeout_global(Some(Duration::from_millis(500)))
        .build()
        .call()
    {
        Ok(mut resp) => {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
            json!({
                "online": true,
                "model": parsed.get("model").and_then(Value::as_str).unwrap_or("cohere-transcribe-2-nano"),
                "backend": parsed.get("backend").and_then(Value::as_str).unwrap_or("onnx-int8-cpu"),
                "latency_ms": t0.elapsed().as_millis() as u64,
            })
        }
        Err(_) => json!({
            "online": false,
            "model": "cohere-transcribe-2-nano",
            "backend": "onnx-int8-cpu",
            "latency_ms": null,
        }),
    }
}

fn find_cohere_asr_script() -> Option<String> {
    let candidates = [
        r"D:\cua-agent-kit\services\cohere_asr_server.py",
        "services/cohere_asr_server.py",
        "../services/cohere_asr_server.py",
    ];
    for c in candidates {
        if Path::new(c).exists() {
            return Some(c.to_owned());
        }
    }
    None
}

fn available_model_scripts() -> Value {
    let qwen4 = Path::new(r"D:\inference-launchers\start-qwen4.ps1").exists();
    let mistral = Path::new(r"D:\inference-launchers\start-mistral-nemochonk.ps1").exists();
    let stop = Path::new(r"D:\inference-launchers\stop-inference.ps1").exists();
    let cohere_asr = find_cohere_asr_script().is_some();
    json!({
        "qwen4": qwen4,
        "mistral": mistral,
        "stop": stop,
        "cohere_asr": cohere_asr,
    })
}

fn trigger_local_model_script(action: &str) -> Value {
    if action == "cohere_asr" {
        if let Some(script) = find_cohere_asr_script() {
            let mut cmd = StdCommand::new(if cfg!(windows) { "python" } else { "python3" });
            cmd.args([&script, "--host", "127.0.0.1", "--port", "8091"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            return match cmd.spawn() {
                Ok(_) => json!({"ok": true, "action": "cohere_asr", "script": script}),
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            };
        }
        return json!({"ok": false, "error": "services/cohere_asr_server.py not found"});
    }
    #[cfg(target_os = "windows")]
    {
        let script = match action {
            "qwen4" => r"D:\inference-launchers\start-qwen4.ps1",
            "mistral" => r"D:\inference-launchers\start-mistral-nemochonk.ps1",
            "stop" => r"D:\inference-launchers\stop-inference.ps1",
            _ => {
                return json!({"ok": false, "error": "unknown model action"});
            }
        };
        if !Path::new(script).exists() {
            return json!({"ok": false, "error": format!("script not found: {script}")});
        }
        match StdCommand::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => json!({"ok": true, "action": action, "script": script}),
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = action;
        json!({"ok": false, "error": "local PowerShell inference launchers are Windows-only"})
    }
}

async fn handle_http_client(
    mut stream: TcpStream,
    state: Arc<Mutex<LauncherState>>,
) -> anyhow::Result<()> {
    let mut raw = vec![0u8; 32 * 1024];
    let mut total = 0usize;
    let header_end = loop {
        if total >= raw.len() {
            return Ok(());
        }
        let n = stream.read(&mut raw[total..]).await?;
        if n == 0 {
            return Ok(());
        }
        total += n;
        if let Some(pos) = raw[..total].windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let full_path = parts.next().unwrap_or("/");
    let path = full_path.split('?').next().unwrap_or("/");

    let mut content_length = 0usize;
    for line in lines {
        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }

    let mut body_bytes = raw[header_end + 4..total].to_vec();
    while body_bytes.len() < content_length && body_bytes.len() < 256 * 1024 {
        let mut chunk = vec![0u8; (content_length - body_bytes.len()).min(8192)];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&chunk[..n]);
    }
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));

    if method == "GET" && path == "/api/events" {
        let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
        stream.write_all(header.as_bytes()).await?;
        stream.flush().await?;
        let mut rx = state.lock().await.event_tx.subscribe();
        let mut ping = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    if stream.write_all(b": keepalive\n\n").await.is_err() {
                        break;
                    }
                    let _ = stream.flush().await;
                }
                msg = rx.recv() => {
                    match msg {
                        Ok(val) => {
                            let line = format!("data: {}\n\n", val);
                            if stream.write_all(line.as_bytes()).await.is_err() {
                                break;
                            }
                            let _ = stream.flush().await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        return Ok(());
    }

    if method == "GET" && path == "/" {
        write_http_response(&mut stream, "200 OK", "text/html; charset=utf-8", LAUNCHER_HTML.as_bytes()).await?;
        return Ok(());
    }

    let resp_val = match (method, path) {
        ("GET", "/api/state") => {
            let (running, settings, last_telemetry, bench_running) = {
                let g = state.lock().await;
                (
                    g.session.is_some(),
                    g.settings.clone(),
                    g.last_telemetry.clone(),
                    g.bench_running,
                )
            };
            let host = settings.qwen4_host.clone();
            let port = settings.qwen4_port;
            let (llm, asr) = tokio::task::spawn_blocking(move || {
                (probe_local_llm(&host, port), probe_asr_endpoint("127.0.0.1", 8091))
            })
            .await
            .unwrap_or_else(|_| (json!({"online": false}), json!({"online": false})));
            json!({
                "running": running,
                "settings": settings,
                "last_telemetry": last_telemetry,
                "bench_running": bench_running,
                "llm": llm,
                "asr": asr,
                "scripts": available_model_scripts(),
                "platform": std::env::consts::OS,
            })
        }
        ("GET", "/api/doctor") => {
            let (host, port) = {
                let g = state.lock().await;
                (g.settings.qwen4_host.clone(), g.settings.qwen4_port)
            };
            let checks = collect_doctor_checks(&DoctorArgs {
                qwen4_host: host,
                qwen4_port: port,
                asr_host: "127.0.0.1".to_owned(),
                asr_port: 8091,
                tts_port: 8092,
                cua_driver_socket: None,
                json: true,
            })
            .await;
            json!({"checks": checks})
        }
        ("POST", "/api/start") => {
            let parsed: Option<SessionSettings> = serde_json::from_value(body_json).ok();
            start_session_inner(&state, parsed, None).await
        }
        ("POST", "/api/stop") => {
            let mut g = state.lock().await;
            if let Some(sess) = g.session.take() {
                let _ = sess.stop_tx.send(());
                sess.task.abort();
            }
            let _ = g.event_tx.send(json!({"kind": "session", "running": false}));
            json!({"ok": true, "running": false})
        }
        ("POST", "/api/abort") => {
            let g = state.lock().await;
            if let Some(sess) = &g.session {
                let _ = sess.stop_tx.send(());
                let _ = g.event_tx.send(json!({"kind": "status", "title": "Stopped by user"}));
                json!({"ok": true})
            } else {
                json!({"ok": false, "error": "session not running"})
            }
        }
        ("POST", "/api/steer") => {
            let text = body_json
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if text.is_empty() {
                json!({"ok": false, "error": "empty goal"})
            } else {
                let sent = {
                    let g = state.lock().await;
                    if let Some(sess) = &g.session {
                        sess.intent_tx.send(text.clone()).is_ok()
                    } else {
                        false
                    }
                };
                if sent {
                    let g = state.lock().await;
                    let _ = g.event_tx.send(json!({"kind": "goal", "text": text}));
                    json!({"ok": true, "dispatched": true})
                } else {
                    // Auto-start session with the requested goal!
                    start_session_inner(&state, None, Some(text)).await
                }
            }
        }
        ("POST", "/api/settings") => {
            if let Ok(parsed) = serde_json::from_value::<SessionSettings>(body_json) {
                let mut g = state.lock().await;
                if let Ok(mut ci) = g.custom_instructions.lock() {
                    *ci = parsed.custom_instructions.clone();
                }
                g.settings = parsed.clone();
                let _ = g.event_tx.send(json!({"kind": "settings", "settings": parsed}));
                json!({"ok": true, "settings": parsed})
            } else {
                json!({"ok": false, "error": "invalid settings payload"})
            }
        }
        ("POST", "/api/mode") => {
            let guide = body_json
                .get("guide_mode")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut g = state.lock().await;
            g.settings.guide_mode = guide;
            if let Some(sess) = &g.session {
                let _ = sess.mode_tx.send(guide);
            }
            let _ = g.event_tx.send(json!({"kind": "mode", "guide_mode": guide}));
            json!({"ok": true, "guide_mode": guide})
        }
        ("POST", "/api/speed") => {
            let raw_sp = body_json
                .get("speed")
                .and_then(Value::as_str)
                .unwrap_or("balanced");
            let parsed = parse_speed(raw_sp);
            let norm = match parsed {
                ActionSpeed::Fast => "fast",
                ActionSpeed::Balanced => "balanced",
                ActionSpeed::Deliberate => "deliberate",
            };
            let mut g = state.lock().await;
            g.settings.speed = norm.to_owned();
            if let Some(sess) = &g.session {
                let _ = sess.speed_tx.send(parsed);
            }
            let _ = g.event_tx.send(json!({"kind": "speed", "speed": norm}));
            json!({"ok": true, "speed": norm})
        }
        ("POST", "/api/model") => {
            let action = body_json
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("");
            let res = trigger_local_model_script(action);
            let g = state.lock().await;
            let _ = g.event_tx.send(json!({"kind": "model_action", "result": res}));
            res
        }
        ("POST", "/api/bench") => {
            let mode = body_json
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("video")
                .to_owned();
            let (host, port, model, already) = {
                let mut g = state.lock().await;
                if g.bench_running {
                    (String::new(), 0, String::new(), true)
                } else {
                    g.bench_running = true;
                    (
                        g.settings.qwen4_host.clone(),
                        g.settings.qwen4_port,
                        g.settings.qwen4_model.clone(),
                        false,
                    )
                }
            };
            if already {
                json!({"ok": false, "error": "benchmark already running"})
            } else {
                let cfg = BenchConfig {
                    host,
                    port,
                    model,
                    trials: 1,
                    reasoning_effort: "none".to_owned(),
                    include_video: mode != "image",
                    video_all_tasks: mode == "video",
                    task_filter: None,
                };
                let result = run_live_benchmark(&cfg).await;
                let mut g = state.lock().await;
                g.bench_running = false;
                match result {
                    Ok(report) => {
                        let val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
                        let _ = g.event_tx.send(json!({
                            "kind": "bench_done",
                            "mode": mode,
                            "pass_at_1": report.suite_report.pass_at_1,
                            "median_wall_ms": report.suite_report.median_wall_ms,
                        }));
                        json!({"ok": true, "report": val})
                    }
                    Err(err) => json!({"ok": false, "error": err.to_string()}),
                }
            }
        }
        _ => {
            write_http_response(
                &mut stream,
                "404 Not Found",
                "application/json",
                br#"{"error":"not_found"}"#,
            )
            .await?;
            return Ok(());
        }
    };

    let bytes = serde_json::to_vec(&resp_val)?;
    write_http_response(&mut stream, "200 OK", "application/json", &bytes).await?;
    Ok(())
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}
