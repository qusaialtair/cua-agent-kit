// SPDX-License-Identifier: MIT

use rt_core::{
    parse_planned_action, semantic_click_candidates, ActionUpdate, ActionUpdateOp, PlannedAction,
    PlannerParseError, WindowTarget,
};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc::UnboundedSender;

static COMMAND_SEQ: AtomicU64 = AtomicU64::new(1);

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
    #[error("Ollama stream I/O failed: {0}")]
    Io(#[from] std::io::Error),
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

    /// Stream one planner turn. The returned future resolves when the model is
    /// done, but complete field tuples are emitted through `updates` as soon as
    /// they are visible in the NDJSON stream. This is the local-model adapter
    /// boundary: inference stays out of the async hot path and no Python or
    /// subprocess participates in it.
    pub async fn plan_stream(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        let planner = self.clone();
        let instruction = instruction.to_owned();
        let target = target.clone();
        let jpeg_base64 = jpeg_base64.to_owned();
        tokio::task::spawn_blocking(move || {
            planner.plan_stream_blocking(
                &instruction,
                &target,
                &jpeg_base64,
                observation_basis,
                updates,
            )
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
            "options": {"num_predict": 1},
            "messages": [{
                "role": "user",
                "content": "ping",
                // A tiny valid PNG forces the vision tower/projector to load as
                // well as the text weights; a text-only warm-up leaves the first
                // real screenshot inference paying that initialization cost.
                "images": ["iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="]
            }]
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
        let url = format!("{}/api/chat", self.base_url);
        let body = self.request_body(instruction, target, jpeg_base64, false);
        let mut response = self.agent.post(&url).send_json(&body)?;
        let value: Value = response.body_mut().read_json()?;
        let content = message_content(&value)?;
        planner_output(content, &value)
    }

    fn plan_stream_blocking(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        let url = format!("{}/api/chat", self.base_url);
        let body = self.request_body(instruction, target, jpeg_base64, true);
        let mut response = self.agent.post(&url).send_json(&body)?;
        let reader = BufReader::new(response.body_mut().as_reader());
        let mut accumulated = String::new();
        let mut final_chunk = None;
        let mut emitter = PartialEmitter::new(observation_basis);

        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let chunk: Value = serde_json::from_str(&line)?;
            if let Some(fragment) = chunk
                .get("message")
                .and_then(|message| message.get("content"))
                .and_then(Value::as_str)
            {
                accumulated.push_str(fragment);
                emitter.ingest(&accumulated, &updates);
            }
            if chunk.get("done").and_then(Value::as_bool) == Some(true) {
                final_chunk = Some(chunk);
                break;
            }
        }

        let metrics = final_chunk.unwrap_or_else(|| json!({}));
        planner_output(accumulated, &metrics)
    }

    fn request_body(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        stream: bool,
    ) -> Value {
        let schema = planner_schema();
        let system = planner_system_prompt();
        let user = format!(
            "Instruction: {instruction}\nTarget application: {}\nWindow title: {}\nChoose the next action.",
            target.app_name, target.title
        );
        json!({
            "model": self.model,
            "stream": stream,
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
        })
    }
}

/// OpenAI-compatible llama.cpp server planner. This backend is useful because
/// Ollama currently forces qwen3-vl to at least 1024 image tokens per picture;
/// running the same bundled llama-server directly lets the realtime shell pick
/// a smaller adaptive image-token budget. The endpoint remains local and
/// model-agnostic: no OpenAI service or proprietary protocol is involved.
#[derive(Clone)]
pub struct LlamaCppPlanner {
    base_url: String,
    model: String,
    agent: ureq::Agent,
}

impl LlamaCppPlanner {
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

    pub async fn warm(&self) -> Result<(), PlannerError> {
        let planner = self.clone();
        tokio::task::spawn_blocking(move || planner.warm_blocking())
            .await
            .map_err(|_| PlannerError::Join)?
    }

    pub async fn plan_stream(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        let planner = self.clone();
        let instruction = instruction.to_owned();
        let target = target.clone();
        let jpeg_base64 = jpeg_base64.to_owned();
        tokio::task::spawn_blocking(move || {
            planner.plan_stream_blocking(
                &instruction,
                &target,
                &jpeg_base64,
                observation_basis,
                updates,
            )
        })
        .await
        .map_err(|_| PlannerError::Join)?
    }

    fn warm_blocking(&self) -> Result<(), PlannerError> {
        let url = format!("{}/v1/chat/completions", self.base_url);
        let body = json!({
            "model": self.model,
            "stream": false,
            "max_tokens": 1,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "ping"},
                    {"type": "image_url", "image_url": {"url": tiny_png_data_url()}}
                ]
            }]
        });
        let mut response = self.agent.post(&url).send_json(&body)?;
        let _ = response.body_mut().read_to_string()?;
        Ok(())
    }

    fn plan_stream_blocking(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        let url = format!("{}/v1/chat/completions", self.base_url);
        let body = self.request_body(instruction, target, jpeg_base64, true);
        let mut response = self.agent.post(&url).send_json(&body)?;
        let reader = BufReader::new(response.body_mut().as_reader());
        let mut accumulated = String::new();
        let mut final_chunk = None;
        let mut emitter = PartialEmitter::new(observation_basis);

        for line in reader.lines() {
            let line = line?;
            let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if payload == "[DONE]" {
                break;
            }
            let chunk: Value = serde_json::from_str(payload)?;
            if let Some(fragment) = chunk
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first())
                .and_then(|choice| choice.get("delta"))
                .and_then(|delta| delta.get("content"))
                .and_then(Value::as_str)
            {
                accumulated.push_str(fragment);
                emitter.ingest(&accumulated, &updates);
            }
            if chunk.get("usage").is_some() || chunk.get("timings").is_some() {
                final_chunk = Some(chunk);
            }
        }

        let metrics = final_chunk.unwrap_or_else(|| json!({}));
        llama_planner_output(accumulated, &metrics)
    }

    fn request_body(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        stream: bool,
    ) -> Value {
        let image_url = format!("data:image/jpeg;base64,{jpeg_base64}");
        if self.is_deixis_profile() {
            let candidates = semantic_click_candidates(instruction);
            let target_description = candidates
                .first()
                .map(|candidate| candidate.text.as_str())
                .unwrap_or(instruction);
            let prompt = format!(
                "Localize an element on the GUI image according to the provided target and output a click position.\n * You must output a valid JSON following the format: {{'anyOf': [{{'properties': {{'x': {{'type': 'integer'}}, 'y': {{'type': 'integer'}}}}, 'required': ['x', 'y'], 'type': 'object'}}, {{'properties': {{'not_found': {{'const': True, 'type': 'boolean'}}}}, 'required': ['not_found'], 'type': 'object'}}]}}\n * If the target is not visible on the screen, output {{\"not_found\": true}} instead.\n Your target is:\n{target_description}"
            );
            return json!({
                "model": self.model,
                "stream": stream,
                "stream_options": {"include_usage": true},
                "temperature": 0,
                "max_tokens": 64,
                "messages": [
                    {"role": "user", "content": [
                        {"type": "image_url", "image_url": {"url": image_url}},
                        {"type": "text", "text": prompt}
                    ]}
                ]
            });
        }
        let system = planner_system_prompt();
        let user = format!(
            "Instruction: {instruction}\nTarget application: {}\nWindow title: {}\nChoose the next action.",
            target.app_name, target.title
        );
        json!({
            "model": self.model,
            "stream": stream,
            "stream_options": {"include_usage": true},
            "temperature": 0,
            "max_tokens": 128,
            // Generic JSON mode preserves machine-readable output without the
            // verbose pretty-printing that llama.cpp's strict schema grammar
            // currently encourages. Fewer output tokens directly reduce the
            // action-dispatch latency of this small local model. If a model
            // ignores the flat contract, the executor rejects the parse and the
            // caller can fall back to the schema-constrained Ollama backend.
            "response_format": {"type": "json_object"},
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": [
                    {"type": "text", "text": user},
                    {"type": "image_url", "image_url": {"url": image_url}}
                ]}
            ]
        })
    }

    fn is_deixis_profile(&self) -> bool {
        self.model.to_ascii_lowercase().contains("deixis")
    }
}

/// Backend-neutral planner facade used by rtd. Keeping this enum small avoids
/// infecting the executor with HTTP/backend details while still making the
/// backend explicitly swappable at the process boundary.
#[derive(Clone)]
pub enum Planner {
    Ollama(OllamaPlanner),
    LlamaCpp(LlamaCppPlanner),
}

impl Planner {
    pub fn model(&self) -> &str {
        match self {
            Self::Ollama(planner) => planner.model(),
            Self::LlamaCpp(planner) => planner.model(),
        }
    }

    pub async fn warm(&self) -> Result<(), PlannerError> {
        match self {
            Self::Ollama(planner) => planner.warm().await,
            Self::LlamaCpp(planner) => planner.warm().await,
        }
    }

    pub async fn plan_stream(
        &self,
        instruction: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        match self {
            Self::Ollama(planner) => {
                planner
                    .plan_stream(instruction, target, jpeg_base64, observation_basis, updates)
                    .await
            }
            Self::LlamaCpp(planner) => {
                planner
                    .plan_stream(instruction, target, jpeg_base64, observation_basis, updates)
                    .await
            }
        }
    }
}

fn tiny_png_data_url() -> &'static str {
    "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
}

fn planner_system_prompt() -> &'static str {
    "You are the planner for a realtime macOS computer-use agent. \
     Return exactly one minified flat JSON object and no prose or markdown. Choose only the next action. \
     Coordinates x and y are integers normalized 0 to 1000 relative to the provided window image, \
     with 0,0 at the top-left and 1000,1000 at the bottom-right; never nest them inside another object. \
     Example click shape: {\"action\":\"click\",\"x\":720,\"y\":588}. Example terminal shape: {\"action\":\"done\"}. \
     Prefer done only when the user's instruction is visibly complete. \
     If actions already performed are listed, treat them as completed. Never execute the same \
     physical action twice in a row; if the next candidate is identical to a completed action, \
     return done unless visible evidence clearly proves that the prior attempt failed. \
     Never ask for confirmation in the JSON."
}

fn planner_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": ["click", "type", "key", "scroll", "wait", "done", "noop"]},
            "x": {"type": "integer", "minimum": 0, "maximum": 1000},
            "y": {"type": "integer", "minimum": 0, "maximum": 1000},
            "text": {"type": "string"},
            "key": {"type": "string"},
            "delta_x": {"type": "number"},
            "delta_y": {"type": "number"},
            "ms": {"type": "integer"},
            "reason": {"type": "string"}
        },
        "required": ["action"],
        "additionalProperties": false
    })
}

fn llama_planner_output(content: String, value: &Value) -> Result<PlannerOutput, PlannerError> {
    let action = parse_planned_action(&content)?;
    let usage = value.get("usage").cloned().unwrap_or_else(|| json!({}));
    let timings = value.get("timings").cloned().unwrap_or_else(|| json!({}));
    let prompt_ms = timings.get("prompt_ms").and_then(Value::as_f64);
    let predicted_ms = timings.get("predicted_ms").and_then(Value::as_f64);
    Ok(PlannerOutput {
        action,
        raw_content: content,
        total_duration_ms: prompt_ms
            .zip(predicted_ms)
            .map(|(prompt, predicted)| prompt + predicted),
        load_duration_ms: None,
        prompt_eval_count: usage.get("prompt_tokens").and_then(Value::as_u64),
        eval_count: usage.get("completion_tokens").and_then(Value::as_u64),
    })
}

fn message_content(value: &Value) -> Result<String, PlannerError> {
    value
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(PlannerError::MissingContent)
}

fn planner_output(content: String, value: &Value) -> Result<PlannerOutput, PlannerError> {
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

struct PartialEmitter {
    batch_seq: u64,
    command_id: String,
    observation_basis: u64,
    began: bool,
    ready: bool,
    last_fields: String,
}

impl PartialEmitter {
    fn new(observation_basis: u64) -> Self {
        let batch_seq = COMMAND_SEQ.fetch_add(1, Ordering::Relaxed);
        Self {
            batch_seq,
            command_id: format!("ollama-{}-{batch_seq}", std::process::id()),
            observation_basis,
            began: false,
            ready: false,
            last_fields: String::new(),
        }
    }

    fn ingest(&mut self, accumulated: &str, updates: &UnboundedSender<ActionUpdate>) {
        if self.ready {
            return;
        }
        let Some(kind) = string_field(accumulated, "action").or_else(|| {
            (number_field(accumulated, "x").is_some() || number_field(accumulated, "y").is_some())
                .then(|| "click".to_owned())
        }) else {
            return;
        };
        let fields = partial_fields(accumulated, &kind);
        let serialized = fields.to_string();
        if !self.began {
            self.send(
                updates,
                ActionUpdateOp::Begin,
                Some(kind.clone()),
                fields.clone(),
            );
            self.began = true;
            self.last_fields = serialized.clone();
        } else if serialized != self.last_fields {
            self.send(
                updates,
                ActionUpdateOp::Delta,
                Some(kind.clone()),
                fields.clone(),
            );
            self.last_fields = serialized;
        }
        if action_fields_ready(&kind, &fields) {
            self.send(updates, ActionUpdateOp::Ready, Some(kind), fields);
            self.ready = true;
        }
    }

    fn send(
        &self,
        updates: &UnboundedSender<ActionUpdate>,
        op: ActionUpdateOp,
        kind: Option<String>,
        fields: Value,
    ) {
        let _ = updates.send(ActionUpdate::new(
            self.batch_seq,
            self.command_id.clone(),
            op,
            kind,
            fields,
            Some(self.observation_basis),
        ));
    }
}

fn partial_fields(document: &str, kind: &str) -> Value {
    let mut fields = Map::new();
    fields.insert("action".to_owned(), Value::String(kind.to_owned()));
    for key in ["x", "y", "delta_x", "delta_y"] {
        if let Some(number) = number_field(document, key) {
            fields.insert(key.to_owned(), json!(number));
        }
    }
    for key in ["text", "key", "reason"] {
        if let Some(text) = string_field(document, key) {
            fields.insert(key.to_owned(), Value::String(text));
        }
    }
    if let Some(ms) = number_field(document, "ms") {
        fields.insert("ms".to_owned(), json!(ms));
    }
    Value::Object(fields)
}

fn action_fields_ready(kind: &str, fields: &Value) -> bool {
    match kind {
        "click" => fields.get("x").is_some() && fields.get("y").is_some(),
        "type" => fields.get("text").is_some(),
        "key" => fields.get("key").is_some(),
        "scroll" => fields.get("delta_x").is_some() || fields.get("delta_y").is_some(),
        "wait" => fields.get("ms").is_some(),
        "done" | "noop" => true,
        _ => false,
    }
}

fn field_position(document: &str, key: &str) -> Option<usize> {
    let needle = format!("\"{key}\"");
    let start = document.find(&needle)? + needle.len();
    let bytes = document.as_bytes();
    let mut index = start;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if bytes.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    Some(index)
}

fn string_field(document: &str, key: &str) -> Option<String> {
    let start = field_position(document, key)?;
    let bytes = document.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut index = start + 1;
    let mut escaped = false;
    while index < bytes.len() {
        match (bytes[index], escaped) {
            (b'\\', false) => escaped = true,
            (b'"', false) => {
                return serde_json::from_str::<String>(&document[start..=index]).ok();
            }
            (_, true) => escaped = false,
            _ => {}
        }
        index += 1;
    }
    None
}

fn number_field(document: &str, key: &str) -> Option<f64> {
    let start = field_position(document, key)?;
    let bytes = document.as_bytes();
    let mut end = start;
    while end < bytes.len() && matches!(bytes[end], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
    {
        end += 1;
    }
    if end == start || end == bytes.len() {
        // A number that reaches the current end of stream may still grow.
        return None;
    }
    document[start..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_complete_string_field() {
        assert_eq!(
            string_field(r#"{"action":"click","x":50"#, "action"),
            Some("click".to_owned())
        );
        assert_eq!(string_field(r#"{"action":"cli"#, "action"), None);
    }

    #[test]
    fn extracts_only_complete_number_field() {
        assert_eq!(number_field(r#"{"x":750,"#, "x"), Some(750.0));
        assert_eq!(number_field(r#"{"x":75"#, "x"), None);
    }

    #[test]
    fn click_is_ready_with_coordinates() {
        let fields = partial_fields(r#"{"action":"click","x":750,"y":600}"#, "click");
        assert!(action_fields_ready("click", &fields));
    }

    #[test]
    fn bare_grounding_point_is_ready_with_coordinates() {
        let fields = partial_fields(r#"{"x":716,"y":584}"#, "click");
        assert!(action_fields_ready("click", &fields));
    }
}
