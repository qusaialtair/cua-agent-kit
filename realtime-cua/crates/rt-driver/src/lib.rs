// SPDX-License-Identifier: MIT

use rt_core::{
    AccessibilityElement, AccessibilitySnapshot, ElementFrame, WindowBounds, WindowTarget,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(windows)]
use tokio::io::{ReadHalf, WriteHalf};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::sync::Mutex;

const REPLY_DEADLINE: Duration = Duration::from_secs(90);

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("failed to connect to cua-driver socket {path}: {source}")]
    Connect {
        path: String,
        source: std::io::Error,
    },
    #[error("cua-driver socket I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("cua-driver returned invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cua-driver transport error (exit {exit_code:?}): {message}")]
    Transport {
        message: String,
        exit_code: Option<i64>,
    },
    #[error("cua-driver reply timed out")]
    Timeout,
    #[error("tool `{tool}` refused or failed: {message}")]
    Tool { tool: String, message: String },
    #[error("tool result had unexpected shape: {0}")]
    Shape(&'static str),
}

#[derive(Debug, Serialize)]
struct DaemonRequest<'a> {
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct ToolOutcome {
    pub raw: Value,
    pub structured: Value,
    pub text: String,
    pub is_error: bool,
}

impl ToolOutcome {
    pub fn code(&self) -> Option<&str> {
        self.structured.get("code").and_then(Value::as_str)
    }

    pub fn ensure_success(self, tool: &str) -> Result<Self, DriverError> {
        if self.is_error {
            let message = if self.text.is_empty() {
                self.code().unwrap_or("unknown tool error").to_owned()
            } else {
                self.text
            };
            return Err(DriverError::Tool {
                tool: tool.to_owned(),
                message,
            });
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriverPixelFrame {
    pub width: u32,
    pub height: u32,
}

#[cfg(unix)]
struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

#[cfg(windows)]
struct Connection {
    reader: BufReader<ReadHalf<NamedPipeClient>>,
    writer: WriteHalf<NamedPipeClient>,
}

pub const REALTIME_CURSOR_SESSION: &str = "rt-cua-realtime";
pub const REALTIME_ACTION_SESSION: &str = "rt-cua-action";

pub struct CuaDriverClient {
    connection: Mutex<Connection>,
}

impl CuaDriverClient {
    #[cfg(unix)]
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, DriverError> {
        let path_string = path.as_ref().display().to_string();
        let stream =
            UnixStream::connect(path.as_ref())
                .await
                .map_err(|source| DriverError::Connect {
                    path: path_string,
                    source,
                })?;
        let (read, write) = stream.into_split();
        Ok(Self {
            connection: Mutex::new(Connection {
                reader: BufReader::new(read),
                writer: write,
            }),
        })
    }

    #[cfg(windows)]
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, DriverError> {
        let path_string = path.as_ref().display().to_string();
        let client = ClientOptions::new()
            .open(path.as_ref())
            .map_err(|source| DriverError::Connect {
                path: path_string,
                source,
            })?;
        let (read, write) = tokio::io::split(client);
        Ok(Self {
            connection: Mutex::new(Connection {
                reader: BufReader::new(read),
                writer: write,
            }),
        })
    }

    pub async fn metadata(&self) -> Result<Value, DriverError> {
        self.request("metadata", None, None).await
    }

    pub async fn list_tools(&self) -> Result<Value, DriverError> {
        self.request("list", None, None).await
    }

    pub async fn configure_fast_cursor(&self) -> Result<ToolOutcome, DriverError> {
        self.configure_cursor_motion(10, 0).await
    }

    pub async fn configure_cursor_motion(
        &self,
        glide_duration_ms: u64,
        dwell_after_click_ms: u64,
    ) -> Result<ToolOutcome, DriverError> {
        self.call_tool(
            "set_agent_cursor_motion",
            json!({
                "session": REALTIME_CURSOR_SESSION,
                "timing": "fixed",
                "glide_duration_ms": glide_duration_ms,
                "dwell_after_click_ms": dwell_after_click_ms
            }),
        )
        .await?
        .ensure_success("set_agent_cursor_motion")
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> Result<ToolOutcome, DriverError> {
        let result = self.request("call", Some(name), Some(args)).await?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let structured = result
            .get("structuredContent")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|item| {
                    (item.get("type").and_then(Value::as_str) == Some("text")).then(|| {
                        item.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned()
                    })
                })
            })
            .unwrap_or_default();
        Ok(ToolOutcome {
            raw: result,
            structured,
            text,
            is_error,
        })
    }

    async fn request(
        &self,
        method: &str,
        name: Option<&str>,
        args: Option<Value>,
    ) -> Result<Value, DriverError> {
        let request = DaemonRequest { method, name, args };
        let mut line = serde_json::to_string(&request)?;
        line.push('\n');
        let mut connection = self.connection.lock().await;
        connection.writer.write_all(line.as_bytes()).await?;
        connection.writer.flush().await?;
        let mut response_line = String::new();
        let read = connection.reader.read_line(&mut response_line);
        let bytes = tokio::time::timeout(REPLY_DEADLINE, read)
            .await
            .map_err(|_| DriverError::Timeout)??;
        if bytes == 0 {
            return Err(DriverError::Transport {
                message: "daemon closed connection without a response".to_owned(),
                exit_code: None,
            });
        }
        let response: Value = serde_json::from_str(&response_line)?;
        if response.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(DriverError::Transport {
                message: response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown daemon error")
                    .to_owned(),
                exit_code: response.get("exit_code").and_then(Value::as_i64),
            });
        }
        response
            .get("result")
            .cloned()
            .ok_or(DriverError::Shape("daemon response omitted result"))
    }

    pub async fn list_windows(&self, app: Option<&str>) -> Result<Vec<WindowTarget>, DriverError> {
        self.list_windows_with_visibility(app, true).await
    }

    pub async fn list_windows_including_offscreen(
        &self,
        app: Option<&str>,
    ) -> Result<Vec<WindowTarget>, DriverError> {
        self.list_windows_with_visibility(app, false).await
    }

    async fn list_windows_with_visibility(
        &self,
        app: Option<&str>,
        on_screen_only: bool,
    ) -> Result<Vec<WindowTarget>, DriverError> {
        let mut args = json!({"on_screen_only": on_screen_only});
        if let Some(app) = app {
            args["app"] = Value::String(app.to_owned());
        }
        let outcome = self
            .call_tool("list_windows", args)
            .await?
            .ensure_success("list_windows")?;
        parse_windows(&outcome.structured)
    }

    pub async fn bring_to_front(&self, target: &WindowTarget) -> Result<ToolOutcome, DriverError> {
        self.call_tool(
            "bring_to_front",
            json!({
                "pid": target.pid,
                "window_id": target.window_id
            }),
        )
        .await
    }

    pub async fn click_window_pixel(
        &self,
        target: &WindowTarget,
        x: f64,
        y: f64,
    ) -> Result<ToolOutcome, DriverError> {
        self.call_tool(
            "click",
            json!({
                "pid": target.pid,
                "window_id": target.window_id,
                "x": x,
                "y": y,
                "button": "left",
                "delivery_mode": "background"
            }),
        )
        .await
    }

    /// Establish the driver's screenshot pixel frame for coordinate actions.
    /// The daemon intentionally refuses to treat socket-supplied coordinates as
    /// native pixels unless a real get_window_state read established the scale,
    /// so the realtime shell primes that frame once and then uses its own
    /// continuous capture for freshness.
    pub async fn prime_window_pixels(
        &self,
        target: &WindowTarget,
        max_image_dimension: u32,
    ) -> Result<DriverPixelFrame, DriverError> {
        let outcome = self
            .call_tool(
                "get_window_state",
                json!({
                    "pid": target.pid,
                    "window_id": target.window_id,
                    "include_accessibility_tree": false,
                    "include_screenshot": true,
                    "screenshot_format": "jpeg",
                    "screenshot_quality": 60,
                    "max_image_dimension": max_image_dimension
                }),
            )
            .await?
            .ensure_success("get_window_state")?;
        let width = outcome
            .structured
            .get("screenshot_width")
            .and_then(Value::as_u64)
            .ok_or(DriverError::Shape(
                "get_window_state omitted screenshot_width",
            ))? as u32;
        let height = outcome
            .structured
            .get("screenshot_height")
            .and_then(Value::as_u64)
            .ok_or(DriverError::Shape(
                "get_window_state omitted screenshot_height",
            ))? as u32;
        if width == 0 || height == 0 {
            return Err(DriverError::Shape(
                "get_window_state returned an empty pixel frame",
            ));
        }
        Ok(DriverPixelFrame { width, height })
    }

    pub async fn accessibility_snapshot(
        &self,
        target: &WindowTarget,
        query: Option<&str>,
        max_elements: u32,
    ) -> Result<AccessibilitySnapshot, DriverError> {
        self.accessibility_snapshot_in_session(target, query, max_elements, REALTIME_CURSOR_SESSION)
            .await
    }

    pub async fn accessibility_snapshot_in_session(
        &self,
        target: &WindowTarget,
        query: Option<&str>,
        max_elements: u32,
        session: &str,
    ) -> Result<AccessibilitySnapshot, DriverError> {
        let mut args = json!({
            "session": session,
            "pid": target.pid,
            "window_id": target.window_id,
            "include_accessibility_tree": true,
            "include_screenshot": false,
            "tree_format": "elements",
            "max_elements": max_elements
        });
        if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
            args["query"] = Value::String(query.to_owned());
        }
        let outcome = self
            .call_tool("get_window_state", args)
            .await?
            .ensure_success("get_window_state")?;
        parse_accessibility_snapshot(&outcome.structured)
    }

    pub async fn click_element(
        &self,
        target: &WindowTarget,
        element_token: &str,
        ui_tree_revision: u64,
    ) -> Result<ToolOutcome, DriverError> {
        self.click_element_in_session(
            target,
            element_token,
            ui_tree_revision,
            REALTIME_CURSOR_SESSION,
        )
        .await
    }

    pub async fn click_element_in_session(
        &self,
        target: &WindowTarget,
        element_token: &str,
        ui_tree_revision: u64,
        session: &str,
    ) -> Result<ToolOutcome, DriverError> {
        self.call_tool(
            "click",
            json!({
                "session": session,
                "pid": target.pid,
                "window_id": target.window_id,
                "element_token": element_token,
                "ui_tree_revision": ui_tree_revision,
                "delivery_mode": "background",
                "post_action_wait": "none"
            }),
        )
        .await
    }

    pub async fn type_text(
        &self,
        target: &WindowTarget,
        text: &str,
    ) -> Result<ToolOutcome, DriverError> {
        self.call_tool(
            "type_text",
            json!({
                "session": REALTIME_CURSOR_SESSION,
                "pid": target.pid,
                "window_id": target.window_id,
                "text": text,
                "literal": true,
                "delivery_mode": "background"
            }),
        )
        .await
    }

    pub async fn press_key(
        &self,
        target: &WindowTarget,
        key: &str,
    ) -> Result<ToolOutcome, DriverError> {
        self.call_tool(
            "press_key",
            json!({
                "session": REALTIME_CURSOR_SESSION,
                "pid": target.pid,
                "window_id": target.window_id,
                "key": key,
                "delivery_mode": "background"
            }),
        )
        .await
    }
}

fn parse_accessibility_snapshot(structured: &Value) -> Result<AccessibilitySnapshot, DriverError> {
    let elements =
        structured
            .get("elements")
            .and_then(Value::as_array)
            .ok_or(DriverError::Shape(
                "get_window_state omitted elements array",
            ))?;
    let parsed = elements
        .iter()
        .map(|element| {
            let frame = element.get("frame").and_then(|frame| {
                Some(ElementFrame {
                    x: frame.get("x").and_then(Value::as_f64)?,
                    y: frame.get("y").and_then(Value::as_f64)?,
                    width: frame
                        .get("w")
                        .and_then(Value::as_f64)
                        .or_else(|| frame.get("width").and_then(Value::as_f64))?,
                    height: frame
                        .get("h")
                        .and_then(Value::as_f64)
                        .or_else(|| frame.get("height").and_then(Value::as_f64))?,
                })
            });
            Ok(AccessibilityElement {
                element_index: element
                    .get("element_index")
                    .and_then(Value::as_u64)
                    .ok_or(DriverError::Shape("element omitted element_index"))?
                    as u32,
                element_token: element
                    .get("element_token")
                    .and_then(Value::as_str)
                    .ok_or(DriverError::Shape("element omitted element_token"))?
                    .to_owned(),
                role: element
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                label: element
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                title: element
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                value: element
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                help: element
                    .get("help")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                enabled: element
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                frame,
                actions: element
                    .get("actions")
                    .and_then(Value::as_array)
                    .map(|actions| {
                        actions
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                depth: element.get("depth").and_then(Value::as_u64).unwrap_or(0) as u32,
                parent_index: element
                    .get("parent_index")
                    .and_then(Value::as_u64)
                    .map(|index| index as u32),
                in_web_content: element
                    .get("in_web_content")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect::<Result<Vec<_>, DriverError>>()?;
    Ok(AccessibilitySnapshot {
        snapshot_id: structured
            .get("snapshot_id")
            .and_then(Value::as_str)
            .ok_or(DriverError::Shape("get_window_state omitted snapshot_id"))?
            .to_owned(),
        ui_tree_revision: structured
            .get("ui_tree_revision")
            .and_then(Value::as_u64)
            .ok_or(DriverError::Shape(
                "get_window_state omitted ui_tree_revision",
            ))?,
        elements: parsed,
        truncated: structured
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_windows(structured: &Value) -> Result<Vec<WindowTarget>, DriverError> {
    let windows = structured
        .get("windows")
        .and_then(Value::as_array)
        .ok_or(DriverError::Shape("list_windows omitted windows array"))?;
    windows
        .iter()
        .map(|window| {
            let bounds = window
                .get("bounds")
                .ok_or(DriverError::Shape("window omitted bounds"))?;
            Ok(WindowTarget {
                pid: window
                    .get("pid")
                    .and_then(Value::as_i64)
                    .ok_or(DriverError::Shape("window omitted pid"))? as i32,
                window_id: window
                    .get("window_id")
                    .and_then(Value::as_u64)
                    .ok_or(DriverError::Shape("window omitted window_id"))?
                    as u32,
                app_name: window
                    .get("app_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                title: window
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                bounds: WindowBounds {
                    x: bounds.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                    y: bounds.get("y").and_then(Value::as_f64).unwrap_or(0.0),
                    width: bounds.get("width").and_then(Value::as_f64).unwrap_or(0.0),
                    height: bounds.get("height").and_then(Value::as_f64).unwrap_or(0.0),
                },
                z_index: window.get("z_index").and_then(Value::as_i64),
                is_on_screen: window
                    .get("is_on_screen")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                on_current_space: window.get("on_current_space").and_then(Value::as_bool),
            })
        })
        .collect()
}

pub fn frontmost_window(mut windows: Vec<WindowTarget>) -> Option<WindowTarget> {
    windows.sort_by_key(|window| window.z_index.unwrap_or(i64::MIN));
    windows.into_iter().rev().find(|window| {
        window.is_on_screen
            && window.on_current_space != Some(false)
            // Menu-bar strips, overlays and one-pixel utility windows are
            // valid WindowServer records but unsafe default automation targets.
            // An explicit window_id can still select them in the caller.
            && window.bounds.width >= 100.0
            && window.bounds.height >= 100.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmost_uses_highest_z() {
        let mut low = WindowTarget {
            pid: 1,
            window_id: 1,
            app_name: "A".into(),
            title: "low".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            z_index: Some(0),
            is_on_screen: true,
            on_current_space: Some(true),
        };
        let mut high = low.clone();
        high.window_id = 2;
        high.title = "high".into();
        high.z_index = Some(5);
        low.window_id = 1;
        let front = frontmost_window(vec![low, high]).unwrap();
        assert_eq!(front.window_id, 2);
    }
}
