// SPDX-License-Identifier: MIT

use rt_core::{parse_planned_action, PlannedAction, PlannerParseError, WindowTarget};
use serde_json::{json, Value};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlannerError {
    #[error("Ollama HTTP request failed: {0}")]
    Http(#[from] ureq::Error),
    #[error("Ollama response was invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("planner output parse failed: {0}")]
    Parse(#[from] PlannerParseError),
    #[error("Ollama response omitted message.content")]
    MissingContent,
    #[error("planner task was cancelled or panicked")]
    Join,
}

#[derive(Clone, Debug)]
pub struct PlannerOutput {
    pub action: PlannedAction,
    pub raw_content: String,
    pub total_duration_ms: Option<f64>,
    pub load_duration_ms: Option<f64>,
    pub prompt_eval_count: Option<u64>,
    pub eval_count: Option<u64>,
}

#[derive(Clone)]
pub struct OllamaPlanner {
    base_url: String,
    model: String,
    agent: ureq::Agent,
}

impl OllamaPlanner {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .into();
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            agent,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Keep the model resident. This intentionally sends no messages.
    pub async fn warm(&self) -> Result<(), PlannerError> {
        let planner = self.clone();
        tokio::task::spawn_blocking(move || planner.warm_blocking())
            .await
            .map_err(|_| PlannerError::Join)?
    }

    pub async fn plan_once(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
    ) -> Result<PlannerOutput, PlannerError> {
        let planner = self.clone();
        let instruction = instruction.to_owned();
        let target = target.clone();
        let jpeg_base64 = jpeg_base64.to_owned();
        tokio::task::spawn_blocking(move || {
            planner.plan_once_blocking(&instruction, &target, &jpeg_base64)
        })
        .await
        .map_err(|_| PlannerError::Join)?
    }

    fn warm_blocking(&self) -> Result<(), PlannerError> {
        let url = format!("{}/api/chat", self.base_url);
        let body = json!({
            "model": self.model,
            "stream": false,
            "keep_alive": "10m",
            "messages": []
        });
        let mut response = self.agent.post(&url).send_json(&body)?;
        let _ = response.body_mut().read_to_string()?;
        Ok(())
    }

    fn plan_once_blocking(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
    ) -> Result<PlannerOutput, PlannerError> {
        let schema = json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["click", "type", "key", "scroll", "wait", "done", "noop"]},
                "x": {"type": "number"},
                "y": {"type": "number"},
                "text": {"type": "string"},
                "key": {"type": "string"},
                "delta_x": {"type": "number"},
                "delta_y": {"type": "number"},
                "ms": {"type": "integer"},
                "reason": {"type": "string"}
            },
            "required": ["action"],
            "additionalProperties": false
        });
        let system = "You are the planner for a realtime macOS computer-use agent. \
            Return exactly one JSON object and no prose. Choose only the next action. \
            Coordinates x and y are normalized 0 to 1000 relative to the provided window image, \
            with 0,0 at the top-left and 1000,1000 at the bottom-right. \
            Prefer done only when the user's instruction is visibly complete. \
            Never ask for confirmation in the JSON.";
        let user = format!(
            "Instruction: {instruction}\nTarget application: {}\nWindow title: {}\nChoose the next action.",
            target.app_name, target.title
        );
        let body = json!({
            "model": self.model,
            "stream": false,
            "think": false,
            "keep_alive": "10m",
            "format": schema,
            "options": {
                "temperature": 0,
                "num_ctx": 8192,
                "num_predict": 128,
                "seed": 1
            },
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user, "images": [jpeg_base64]}
            ]
        });
        let url = format!("{}/api/chat", self.base_url);
        let mut response = self.agent.post(&url).send_json(&body)?;
        let value: Value = response.body_mut().read_json()?;
        let content = value
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str)
            .ok_or(PlannerError::MissingContent)?
            .to_owned();
        let action = parse_planned_action(&content)?;
        Ok(PlannerOutput {
            action,
            raw_content: content,
            total_duration_ms: value
                .get("total_duration")
                .and_then(Value::as_f64)
                .map(|nanos| nanos / 1_000_000.0),
            load_duration_ms: value
                .get("load_duration")
                .and_then(Value::as_f64)
                .map(|nanos| nanos / 1_000_000.0),
            prompt_eval_count: value.get("prompt_eval_count").and_then(Value::as_u64),
            eval_count: value.get("eval_count").and_then(Value::as_u64),
        })
    }
}
