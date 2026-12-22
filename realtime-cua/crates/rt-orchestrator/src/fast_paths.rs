// SPDX-License-Identifier: MIT

//! Wave-2 semantic/browser fast-path controllers.
//!
//! `DesktopCommand::Browser` actions are dispatched here instead of through
//! the slow pixel-perception loop. Two backends are provided:
//!
//! - [`CuaDriverBrowserController`] talks to the real `cua-driver` typed
//!   browser tools (`browser_navigate`, `browser_click`, ...) over the
//!   driver socket/named pipe.
//! - [`AgentBrowserCliController`] shells out to the `agent-browser` CLI with
//!   a bounded 10 s timeout and never panics when the CLI is absent.
//!
//! Both implement the mockable [`BrowserController`] trait, which returns a
//! boxed `Send` future so no `async-trait` dependency is required.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rt_driver::CuaDriverClient;
use serde_json::json;

/// Boxed, `Send` future used by [`BrowserController`] so the trait stays
/// object-safe and mockable without `async-trait`.
pub type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Honest result of a fast-path browser action. `detail` always explains
/// what happened (driver text, CLI output, or the failure reason).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FastPathOutcome {
    pub ok: bool,
    pub detail: String,
}

/// Semantic fast-path backend for `DesktopCommand::Browser`.
pub trait BrowserController: Send + Sync {
    fn execute_browser<'a>(
        &'a self,
        action: &'a str,
        selector: Option<&'a str>,
        value: Option<&'a str>,
    ) -> BoxFuture<'a, FastPathOutcome>;
}

/// Default cua-driver browser session used by [`CuaDriverBrowserController`].
pub const DEFAULT_BROWSER_SESSION: &str = "skydive-browser";

/// Lowercases/trims an action and maps common aliases onto the canonical set
/// `navigate | click | type | select | state`. Unknown actions are returned
/// trimmed so callers can report them honestly.
pub fn normalize_browser_action(action: &str) -> &str {
    let trimmed = action.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "goto" | "go" | "nav" | "open" | "visit" | "navigate" => "navigate",
        "click" | "tap" => "click",
        "type" | "fill" | "input" | "write" => "type",
        "select" | "choose" => "select",
        "state" | "snapshot" | "dom" | "get_state" => "state",
        _ => trimmed,
    }
}

/// Drives the real `cua-driver` typed browser tools over the driver socket /
/// named pipe.
pub struct CuaDriverBrowserController {
    driver: Arc<CuaDriverClient>,
    session: String,
}

impl CuaDriverBrowserController {
    /// Creates a controller bound to the default `"skydive-browser"` session.
    pub fn new(driver: Arc<CuaDriverClient>) -> Self {
        Self {
            driver,
            session: DEFAULT_BROWSER_SESSION.to_owned(),
        }
    }

    /// Creates a controller bound to an explicit cua-driver browser session.
    pub fn with_session(driver: Arc<CuaDriverClient>, session: impl Into<String>) -> Self {
        Self {
            driver,
            session: session.into(),
        }
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    /// Connects to the cua-driver socket (or Windows named pipe) and wraps it.
    pub async fn connect(socket_or_pipe: &str) -> anyhow::Result<Self> {
        let driver = CuaDriverClient::connect(socket_or_pipe)
            .await
            .with_context(|| format!("connecting to cua-driver at `{socket_or_pipe}`"))?;
        Ok(Self::new(Arc::new(driver)))
    }
}

impl BrowserController for CuaDriverBrowserController {
    fn execute_browser<'a>(
        &'a self,
        action: &'a str,
        selector: Option<&'a str>,
        value: Option<&'a str>,
    ) -> BoxFuture<'a, FastPathOutcome> {
        let driver = Arc::clone(&self.driver);
        let session = self.session.clone();
        let action = normalize_browser_action(action).to_owned();
        let selector = selector.map(str::to_owned);
        let value = value.map(str::to_owned);
        Box::pin(async move {
            let (tool, args) = match action.as_str() {
                "navigate" => match value.as_deref().or(selector.as_deref()) {
                    Some(url) => (
                        "browser_navigate",
                        json!({ "session": session, "url": url }),
                    ),
                    None => {
                        return FastPathOutcome {
                            ok: false,
                            detail: "navigate requires a url in `value` (or `selector`)".to_owned(),
                        }
                    }
                },
                "click" => match selector.as_deref() {
                    Some(sel) => (
                        "browser_click",
                        json!({ "session": session, "selector": sel }),
                    ),
                    None => {
                        return FastPathOutcome {
                            ok: false,
                            detail: "click requires a selector".to_owned(),
                        }
                    }
                },
                "type" => match (selector.as_deref(), value.as_deref()) {
                    (Some(sel), Some(text)) => (
                        "browser_type",
                        json!({ "session": session, "selector": sel, "text": text }),
                    ),
                    _ => {
                        return FastPathOutcome {
                            ok: false,
                            detail: "type requires both selector and text".to_owned(),
                        }
                    }
                },
                "select" => match (selector.as_deref(), value.as_deref()) {
                    (Some(sel), Some(v)) => (
                        "browser_select",
                        json!({ "session": session, "selector": sel, "value": v }),
                    ),
                    _ => {
                        return FastPathOutcome {
                            ok: false,
                            detail: "select requires both selector and value".to_owned(),
                        }
                    }
                },
                "state" => ("get_browser_state", json!({ "session": session })),
                other => {
                    return FastPathOutcome {
                        ok: false,
                        detail: format!("unsupported browser action `{other}`"),
                    }
                }
            };
            match driver.call_tool(tool, args).await {
                Ok(outcome) => {
                    let text = outcome.text.trim();
                    let detail = if text.is_empty() {
                        format!("{tool} completed")
                    } else {
                        text.chars().take(2_000).collect()
                    };
                    FastPathOutcome {
                        ok: !outcome.is_error,
                        detail,
                    }
                }
                Err(err) => FastPathOutcome {
                    ok: false,
                    detail: err.to_string(),
                },
            }
        })
    }
}

/// Fallback backend that shells out to the `agent-browser` CLI. Every failure
/// mode (not installed, spawn error, timeout, non-zero exit) is reported as an
/// honest `FastPathOutcome { ok: false, .. }` — it never panics.
pub struct AgentBrowserCliController {
    binary: String,
    timeout: Duration,
}

impl Default for AgentBrowserCliController {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentBrowserCliController {
    /// CLI binary name (`agent-browser`) with the bounded 10 s timeout.
    pub fn new() -> Self {
        Self {
            binary: "agent-browser".to_owned(),
            timeout: Duration::from_secs(10),
        }
    }

    /// Overrides the CLI binary path/name (useful for tests or custom installs).
    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    /// Runs `agent-browser <args...>` bounded by [`Duration::from_secs`]`10`.
    /// `kill_on_drop` guarantees the child dies if the timeout drops the future.
    async fn run_cli(&self, args: &[&str]) -> FastPathOutcome {
        let mut cmd = tokio::process::Command::new(&self.binary);
        cmd.args(args).kill_on_drop(true);
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW: keep headless agents from flashing consoles.
            // (tokio::process::Command exposes `creation_flags` natively on Windows.)
            cmd.creation_flags(0x0800_0000);
        }
        match tokio::time::timeout(self.timeout, cmd.output()).await {
            Err(_) => FastPathOutcome {
                ok: false,
                detail: format!(
                    "`{}` timed out after {}s",
                    self.binary,
                    self.timeout.as_secs()
                ),
            },
            Ok(Err(err)) => FastPathOutcome {
                ok: false,
                detail: format!(
                    "`{}` could not be started (installed and on PATH?): {err}",
                    self.binary
                ),
            },
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let snippet: String = format!("{stdout}{stderr}").trim().chars().take(2_000).collect();
                match out.status.code() {
                    Some(0) => FastPathOutcome {
                        ok: true,
                        detail: if snippet.is_empty() {
                            format!("{} {} completed", self.binary, args.join(" "))
                        } else {
                            snippet
                        },
                    },
                    Some(code) => FastPathOutcome {
                        ok: false,
                        detail: format!("`{}` exited with {code}: {snippet}", self.binary),
                    },
                    None => FastPathOutcome {
                        ok: false,
                        detail: format!("`{}` terminated by signal: {snippet}", self.binary),
                    },
                }
            }
        }
    }
}

impl BrowserController for AgentBrowserCliController {
    fn execute_browser<'a>(
        &'a self,
        action: &'a str,
        selector: Option<&'a str>,
        value: Option<&'a str>,
    ) -> BoxFuture<'a, FastPathOutcome> {
        let normalized = normalize_browser_action(action);
        let cli_args: Vec<String> = match normalized {
            "navigate" => match value.or(selector) {
                Some(url) => vec!["open".to_owned(), url.to_owned()],
                None => {
                    return Box::pin(async {
                        FastPathOutcome {
                            ok: false,
                            detail: "navigate requires a url in `value` (or `selector`)".to_owned(),
                        }
                    })
                }
            },
            "click" => match selector {
                Some(sel) => vec!["click".to_owned(), sel.to_owned()],
                None => {
                    return Box::pin(async {
                        FastPathOutcome {
                            ok: false,
                            detail: "click requires a selector".to_owned(),
                        }
                    })
                }
            },
            "type" => match (selector, value) {
                (Some(sel), Some(text)) => vec!["fill".to_owned(), sel.to_owned(), text.to_owned()],
                _ => {
                    return Box::pin(async {
                        FastPathOutcome {
                            ok: false,
                            detail: "type requires both selector and text".to_owned(),
                        }
                    })
                }
            },
            "state" => vec!["snapshot".to_owned()],
            other => {
                let detail = format!("unsupported browser action `{other}`");
                return Box::pin(async move { FastPathOutcome { ok: false, detail } });
            }
        };
        Box::pin(async move {
            let refs: Vec<&str> = cli_args.iter().map(String::as_str).collect();
            self.run_cli(&refs).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockBrowserController {
        calls: Mutex<Vec<(String, Option<String>, Option<String>)>>,
    }

    impl BrowserController for MockBrowserController {
        fn execute_browser<'a>(
            &'a self,
            action: &'a str,
            selector: Option<&'a str>,
            value: Option<&'a str>,
        ) -> BoxFuture<'a, FastPathOutcome> {
            let record = (
                action.to_owned(),
                selector.map(str::to_owned),
                value.map(str::to_owned),
            );
            Box::pin(async move {
                self.calls.lock().unwrap().push(record);
                if action == "boom" {
                    FastPathOutcome {
                        ok: false,
                        detail: "boom failed on purpose".to_owned(),
                    }
                } else {
                    FastPathOutcome {
                        ok: true,
                        detail: format!("mock ok: {action}"),
                    }
                }
            })
        }
    }

    #[tokio::test]
    async fn mock_browser_controller_dispatches_and_reports_outcomes() {
        let ctrl = MockBrowserController::default();

        let ok = ctrl.execute_browser("click", Some("#a"), None).await;
        assert!(ok.ok);
        assert_eq!(ok.detail, "mock ok: click");

        let typed = ctrl
            .execute_browser("fill", Some("#field"), Some("hello"))
            .await;
        assert!(typed.ok);

        let bad = ctrl.execute_browser("boom", None, Some("x")).await;
        assert!(!bad.ok);
        assert_eq!(bad.detail, "boom failed on purpose");

        let calls = ctrl.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            ("click".to_owned(), Some("#a".to_owned()), None)
        );
        assert_eq!(
            calls[1],
            (
                "fill".to_owned(),
                Some("#field".to_owned()),
                Some("hello".to_owned())
            )
        );
        assert_eq!(calls[2], ("boom".to_owned(), None, Some("x".to_owned())));
    }

    #[test]
    fn normalize_browser_action_maps_aliases() {
        assert_eq!(normalize_browser_action("goto"), "navigate");
        assert_eq!(normalize_browser_action("OPEN"), "navigate");
        assert_eq!(normalize_browser_action("  Go  "), "navigate");
        assert_eq!(normalize_browser_action("tap"), "click");
        assert_eq!(normalize_browser_action("Click"), "click");
        assert_eq!(normalize_browser_action("Fill"), "type");
        assert_eq!(normalize_browser_action("input"), "type");
        assert_eq!(normalize_browser_action("select"), "select");
        assert_eq!(normalize_browser_action("snapshot"), "state");
        assert_eq!(normalize_browser_action("DOM"), "state");
        assert_eq!(normalize_browser_action("click send"), "click send");
        assert_eq!(normalize_browser_action("weird-action"), "weird-action");
    }
}