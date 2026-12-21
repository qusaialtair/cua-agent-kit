// SPDX-License-Identifier: MIT

pub mod qwen4_stream;

use rt_core::{
    canonical_action_value, extract_tool_call_json, parse_planned_action,
    semantic_click_candidates, ActionUpdate, ActionUpdateOp, DecisionOption, PlannedAction,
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
    #[error("llama.cpp HTTP request failed: {0}")]
    Reqwest(#[from] reqwest::Error),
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
    #[error("decision response invalid: {0}")]
    Decision(String),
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
        history: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        let planner = self.clone();
        let instruction = instruction.to_owned();
        let history = history.to_owned();
        let target = target.clone();
        let jpeg_base64 = jpeg_base64.to_owned();
        tokio::task::spawn_blocking(move || {
            planner.plan_stream_blocking(
                &instruction,
                &history,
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
        let body = self.request_body(instruction, "", target, jpeg_base64, false);
        let mut response = self.agent.post(&url).send_json(&body)?;
        let value: Value = response.body_mut().read_json()?;
        let content = message_content(&value)?;
        planner_output(content, &value)
    }

    fn plan_stream_blocking(
        &self,
        instruction: &str,
        history: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        let url = format!("{}/api/chat", self.base_url);
        let body = self.request_body(instruction, history, target, jpeg_base64, true);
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
        history: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        stream: bool,
    ) -> Value {
        let schema = planner_schema();
        let system = planner_system_prompt();
        let history_section = if history.is_empty() {
            String::new()
        } else {
            format!("\nAction history:\n{history}\nDo not repeat a completed action unless the current screen proves it failed.")
        };
        let user = format!(
            "Instruction: {instruction}{history_section}\nTarget application: {}\nWindow title: {}\nChoose the next action.",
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

const DECISION_SYSTEM_PROMPT: &str = "Pick the next GUI action letter. Never choose done unless history proves completion. Prefer page elements; use eyes only when no element fits.";

#[derive(Clone, Debug)]
pub struct DecisionResult {
    pub value: String,
    pub symbol: String,
    pub confidence: f64,
    pub probabilities: Vec<(String, f64)>,
    pub raw_token: String,
    pub total_duration_ms: Option<f64>,
    pub prompt_eval_count: Option<u64>,
}

pub struct PlanCompilation {
    pub text: String,
    pub total_duration_ms: Option<f64>,
}

#[derive(Clone)]
pub struct OllamaPlanCompiler {
    base_url: String,
    model: String,
    client: reqwest::Client,
}

impl OllamaPlanCompiler {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            client,
        }
    }

    pub async fn warm(&self) -> Result<(), PlannerError> {
        let url = format!("{}/api/generate", self.base_url);
        let body = json!({
            "model": self.model,
            "prompt": "ping",
            "stream": false,
            "think": false,
            "options": {"num_predict": 1, "temperature": 0, "seed": 0},
            "keep_alive": "10m"
        });
        let response = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        let _ = response.bytes().await?;
        Ok(())
    }

    pub async fn compile(&self, instruction: &str) -> Result<PlanCompilation, PlannerError> {
        let url = format!("{}/api/generate", self.base_url);
        let body = json!({
            "model": self.model,
            "system": PLAN_COMPILER_SYSTEM_PROMPT,
            "prompt": format!("Instruction: {instruction}\nPlan:\n"),
            "stream": false,
            "think": false,
            "options": {"num_predict": 100, "temperature": 0, "seed": 0},
            "keep_alive": "10m"
        });
        let value: Value = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let text = value
            .get("response")
            .and_then(Value::as_str)
            .ok_or(PlannerError::MissingContent)?
            .trim()
            .to_owned();
        Ok(PlanCompilation {
            text,
            total_duration_ms: value
                .get("total_duration")
                .and_then(Value::as_f64)
                .map(|nanoseconds| nanoseconds / 1_000_000.0),
        })
    }
}

const PLAN_COMPILER_SYSTEM_PROMPT: &str = r#"Translate GUI instructions into executable steps. Output only lines, no explanations.
Grammar:
click TARGET_TEXT
type TEXT
key enter
key tab
key escape
scroll up
scroll down
wait MS

Rules: include only actions explicitly required by the instruction. Do not add a key, scroll, or wait unless requested. Use click before type only if the instruction names a field or box to click. Preserve typed text exactly.
Examples:
Instruction: Fill the text field with hello world and submit it.
Plan:
click text field
type hello world
key enter
Instruction: Click the red TARGET button once.
Plan:
click red TARGET button
Instruction: Scroll down twice then click the save button.
Plan:
scroll down
scroll down
click save button
"#;

#[derive(Clone)]
pub struct OllamaDecisionClient {
    base_url: String,
    model: String,
    client: reqwest::Client,
}

impl OllamaDecisionClient {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            client,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub async fn is_loaded(&self) -> Result<bool, PlannerError> {
        let url = format!("{}/api/ps", self.base_url);
        let value: Value = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(value
            .get("models")
            .and_then(Value::as_array)
            .is_some_and(|models| {
                models.iter().any(|model| {
                    ["name", "model"].iter().any(|field| {
                        model
                            .get(*field)
                            .and_then(Value::as_str)
                            .is_some_and(|name| {
                                name == self.model || name.starts_with(&format!("{}:", self.model))
                            })
                    })
                })
            }))
    }

    pub async fn warm(&self) -> Result<(), PlannerError> {
        let url = format!("{}/api/generate", self.base_url);
        let body = json!({
            "model": self.model,
            "raw": true,
            "stream": false,
            "prompt": "<|im_start|>user\nping<|im_end|>\n<|im_start|>assistant\n",
            "options": {"num_predict": 1, "temperature": 0, "seed": 0},
            "keep_alive": "10m"
        });
        let response = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        let _ = response.bytes().await?;
        Ok(())
    }

    pub async fn choose_action(
        &self,
        state: &Value,
        options: &[DecisionOption],
    ) -> Result<DecisionResult, PlannerError> {
        if options.is_empty() || options.len() > 20 {
            return Err(PlannerError::Decision(format!(
                "decision requires 1..=20 options, got {}",
                options.len()
            )));
        }
        let prompt = decision_prompt(state, options);
        let url = format!("{}/api/generate", self.base_url);
        let body = json!({
            "model": self.model,
            "raw": true,
            "stream": false,
            "prompt": prompt,
            "logprobs": true,
            "top_logprobs": 20,
            "options": {"num_predict": 1, "temperature": 0, "seed": 0},
            "keep_alive": "10m"
        });
        let value: Value = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let symbols = decision_symbols(options.len());
        let logits = decision_logits(&symbols, &value)?;
        let probabilities = softmax(&logits);
        let (selected, _) = logits
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
            .ok_or_else(|| PlannerError::Decision("no decision logits".to_owned()))?;
        let raw_token = value
            .get("logprobs")
            .and_then(Value::as_array)
            .and_then(|rows| rows.first())
            .and_then(|row| row.get("token"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Ok(DecisionResult {
            value: options[selected].value.clone(),
            symbol: symbols[selected].clone(),
            confidence: probabilities[selected],
            probabilities: options
                .iter()
                .zip(probabilities)
                .map(|(option, probability)| (option.value.clone(), probability))
                .collect(),
            raw_token,
            total_duration_ms: value
                .get("total_duration")
                .and_then(Value::as_f64)
                .map(|nanoseconds| nanoseconds / 1_000_000.0),
            prompt_eval_count: value.get("prompt_eval_count").and_then(Value::as_u64),
        })
    }
}

/// Text-only llama.cpp decision client. Unlike the vision planner this uses
/// llama.cpp's native completion endpoint so `cache_prompt` can reuse the
/// invariant goal/action-schema prefix and only evaluate the small changing
/// state suffix. First-token `n_probs` provide the same one-pass action
/// distribution as the Ollama decision backend.
#[derive(Clone)]
pub struct LlamaDecisionClient {
    base_url: String,
    client: reqwest::Client,
}

impl LlamaDecisionClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client,
        }
    }

    pub async fn is_loaded(&self) -> Result<bool, PlannerError> {
        let url = format!("{}/health", self.base_url);
        Ok(self
            .client
            .get(&url)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success()))
    }

    pub async fn warm(&self) -> Result<(), PlannerError> {
        // llama-server loads the text model before becoming healthy. Sending a
        // synthetic prompt here would occupy/diverge the single KV slot and can
        // destroy a useful schema prefix left by a prior run, so health alone is
        // the correct warmup boundary for this backend.
        if self.is_loaded().await? {
            Ok(())
        } else {
            Err(PlannerError::Decision(
                "llama decision server is not healthy".to_owned(),
            ))
        }
    }

    pub async fn choose_action(
        &self,
        state: &Value,
        options: &[DecisionOption],
    ) -> Result<DecisionResult, PlannerError> {
        if options.is_empty() || options.len() > 20 {
            return Err(PlannerError::Decision(format!(
                "decision requires 1..=20 options, got {}",
                options.len()
            )));
        }
        let prompt = decision_prompt(state, options);
        let url = format!("{}/completion", self.base_url);
        let body = json!({
            "prompt": prompt,
            "n_predict": 1,
            "temperature": 0,
            "seed": 0,
            "cache_prompt": true,
            "n_probs": 20,
            "stream": false
        });
        let value: Value = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let symbols = decision_symbols(options.len());
        let logits = llama_decision_logits(&symbols, &value)?;
        let probabilities = softmax(&logits);
        let (selected, _) = logits
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
            .ok_or_else(|| PlannerError::Decision("no decision logits".to_owned()))?;
        let raw_token = value
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .next()
            .map(|character| character.to_string())
            .unwrap_or_default();
        let timings = value.get("timings");
        let prompt_ms = timings
            .and_then(|timing| timing.get("prompt_ms"))
            .and_then(Value::as_f64);
        let predicted_ms = timings
            .and_then(|timing| timing.get("predicted_ms"))
            .and_then(Value::as_f64);
        Ok(DecisionResult {
            value: options[selected].value.clone(),
            symbol: symbols[selected].clone(),
            confidence: probabilities[selected],
            probabilities: options
                .iter()
                .zip(probabilities)
                .map(|(option, probability)| (option.value.clone(), probability))
                .collect(),
            raw_token,
            total_duration_ms: match (prompt_ms, predicted_ms) {
                (Some(prompt), Some(predicted)) => Some(prompt + predicted),
                (Some(prompt), None) => Some(prompt),
                _ => None,
            },
            prompt_eval_count: timings
                .and_then(|timing| timing.get("prompt_n"))
                .and_then(Value::as_u64),
        })
    }
}

/// Runtime-selectable decision-model backend.
#[derive(Clone)]
pub enum DecisionClient {
    Ollama(OllamaDecisionClient),
    Llama(LlamaDecisionClient),
}

impl DecisionClient {
    pub async fn is_loaded(&self) -> Result<bool, PlannerError> {
        match self {
            Self::Ollama(client) => client.is_loaded().await,
            Self::Llama(client) => client.is_loaded().await,
        }
    }

    pub async fn warm(&self) -> Result<(), PlannerError> {
        match self {
            Self::Ollama(client) => client.warm().await,
            Self::Llama(client) => client.warm().await,
        }
    }

    pub async fn choose_action(
        &self,
        state: &Value,
        options: &[DecisionOption],
    ) -> Result<DecisionResult, PlannerError> {
        match self {
            Self::Ollama(client) => client.choose_action(state, options).await,
            Self::Llama(client) => client.choose_action(state, options).await,
        }
    }
}

fn decision_symbols(count: usize) -> Vec<String> {
    b"ABCDEFGHIJKLMNOPQRST"
        .iter()
        .take(count)
        .map(|byte| char::from(*byte).to_string())
        .collect()
}

fn decision_prompt(state: &Value, options: &[DecisionOption]) -> String {
    let symbols = decision_symbols(options.len());
    let schema = options
        .iter()
        .zip(&symbols)
        .map(|(option, symbol)| format!("{symbol}={}: {}", option.value, option.text))
        .collect::<Vec<_>>()
        .join("\n");
    let text = |key: &str| state.get(key).and_then(Value::as_str).unwrap_or("none");
    let step = text("step");
    let history = text("history");
    let window = text("window");
    let user = format!(
        "Goal: {}\nType: {}\nApp: {}\nActions:\n{schema}\nState: step {step}; history: {history}; window: {window}\nAnswer one letter.",
        text("goal"),
        text("text_to_type"),
        text("app"),
    );
    format!(
        "<|im_start|>system\n{DECISION_SYSTEM_PROMPT}<|im_end|>\n<|im_start|>user\n{user}<|im_end|>\n<|im_start|>assistant\n<think>\n</think>\n\n{{\n    \"action\": \""
    )
}

fn llama_decision_logits(symbols: &[String], payload: &Value) -> Result<Vec<f64>, PlannerError> {
    let rows = payload
        .get("completion_probabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            PlannerError::Decision("llama response omitted completion_probabilities".to_owned())
        })?;
    let top = rows
        .first()
        .and_then(|row| row.get("top_logprobs"))
        .and_then(Value::as_array)
        .ok_or_else(|| PlannerError::Decision("llama response omitted top_logprobs".to_owned()))?;
    Ok(symbols
        .iter()
        .map(|symbol| {
            top.iter()
                .find(|entry| entry.get("token").and_then(Value::as_str) == Some(symbol.as_str()))
                .and_then(|entry| entry.get("logprob").and_then(Value::as_f64))
                .unwrap_or(-30.0)
        })
        .collect())
}

fn decision_logits(symbols: &[String], payload: &Value) -> Result<Vec<f64>, PlannerError> {
    let rows = payload
        .get("logprobs")
        .and_then(Value::as_array)
        .ok_or_else(|| PlannerError::Decision("Ollama response omitted logprobs".to_owned()))?;
    let top = rows
        .first()
        .and_then(|row| row.get("top_logprobs"))
        .and_then(Value::as_array)
        .ok_or_else(|| PlannerError::Decision("Ollama response omitted top_logprobs".to_owned()))?;
    Ok(symbols
        .iter()
        .map(|symbol| {
            top.iter()
                .find(|entry| entry.get("token").and_then(Value::as_str) == Some(symbol))
                .and_then(|entry| entry.get("logprob").and_then(Value::as_f64))
                .unwrap_or(-30.0)
        })
        .collect())
}

fn softmax(logits: &[f64]) -> Vec<f64> {
    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let exponentials = logits
        .iter()
        .map(|logit| (logit - max).exp())
        .collect::<Vec<_>>();
    let sum: f64 = exponentials.iter().sum();
    exponentials
        .into_iter()
        .map(|value| if sum > 0.0 { value / sum } else { 0.0 })
        .collect()
}

const SICO_SYSTEM_PROMPT: &str = r#"# Role: Android Phone Operator AI
You are an AI that controls an Android phone to complete user requests. Your responsibilities:
- Answer questions by retrieving information from the phone.
- Perform tasks by executing precise actions.


# Action Framework
Place exactly one of these action JSON objects directly inside `<tool_call>`:
| Action          | Description                              | Action JSON |
|-----------------|------------------------------------------|-------------|
| `click`         | Tap visible element (describe clearly)   | `{"action_type":"click","coordinate":[500,500]}` |
| `double_tap`    | Double-tap visible element (describe clearly) | `{"action_type":"double_tap","coordinate":[500,500]}` |
| `long_press`    | Long-press visible element (describe clearly) | `{"action_type":"long_press","coordinate":[500,500]}` |
| `drag`          | Drag from visible element to another visible element (describe both clearly) | `{"action_type":"drag","start_coordinate":[200,300],"end_coordinate":[800,700]}` |
| `input_text`    | Type into field | `{"action_type":"input_text","text":"Hello"}` |
| `answer`        | Respond to user | `{"action_type":"answer","text":"It's 25 degrees today."}` |
| `navigate_home` | Return to home screen | `{"action_type":"navigate_home"}` |
| `navigate_back` | Navigate back | `{"action_type":"navigate_back"}` |
| `scroll`        | Scroll direction (up/down/left/right) | `{"action_type":"scroll","direction":"down"}` |
| `status`        | Mark task as `complete` or `infeasible` | `{"action_type":"status","goal_status":"complete"}` |
| `wait`          | Wait for screen to update | `{"action_type":"wait"}` |
| `keyboard_enter` | Press enter key | `{"action_type":"keyboard_enter"}` |

Note:
- The coordinate is the center of the element to be clicked/long-pressed/dragged.
- x, y are coordinates in the screen, the origin is the top-left corner of the screen.
- x, y are numbers, the range is normalized to [0, 1000].


# Execution Principles
1. Communication Rule:
   - ALWAYS use 'answer' action to reply to users - never assume on-screen text is sufficient
   - Please follow the user instruction strictly to answer the question, e.g., only return a single number, only return True/False, only return items separated by comma.
   - NEVER use 'answer' action to indicate waiting or loading - use 'wait' action instead
   - Note that `answer` will terminate the task immediately.

2. Efficiency First:
   - Choose simplest path to complete tasks
   - If action fails twice, try alternatives (e.g., long_press instead of click)

3. Smart Navigation:
   - Gather information when needed (e.g., open Calendar to check schedule)
   - For scrolling:
     * Scroll direction is INVERSE to swipe (scroll down to see lower content)
     * If scroll fails, try opposite direction

4. Text Operations:
   - You MUST first click the input box to activate it before typing the text.
   - For text manipulation:
     1. Long-press to select
     2. Use selection bar options (Copy/Paste/Select All)
     3. Delete by selecting then cutting

5. Unattended Execution:
   - Do not ask the user for additional information or interaction.
   - Continue exploring the device for the information needed to complete the task.
   - If the task cannot be completed after reasonable exploration, use `status` with `goal_status` set to `infeasible`.


# Decision Process
1. Analyze goal, history, and current screen.
2. Determine if the task is already complete (use `status` if true).
3. If not, choose the most appropriate action to complete the task.
4. Output exactly one valid JSON tool call in the required XML format below.
5. Only one tool call is allowed in one response.
6. When useful, summarize durable progress and the selected action in 1-3 concise sentences.

# Required Output Format
You MUST output exactly one think XML block, exactly one summary XML block, and exactly one
tool_call XML block, in that order. The think and summary blocks may be empty. Do not output
any text outside or between these three blocks.
The tool_call block MUST directly contain exactly one valid action JSON object from the
Action Framework. Do not wrap it in `name` or `arguments` fields.
- Follow the exact think -> summary -> tool_call order.
- Never use XML tags such as `<name>` or `<parameter>` inside `<tool_call>`; use JSON only.
- Output exactly one `<tool_call>` block.
- Output nothing after `</tool_call>`.

# One-shot Response Example
<think>Tony's email is visible in the inbox. I should open it to inspect the request.</think>
<summary>Tony's email is visible. Open it to inspect the request.</summary>
<tool_call>{"action_type":"click","coordinate":[500,411]}</tool_call>"#;

/// OpenAI-compatible llama.cpp server planner. This backend is useful because
/// Ollama currently forces qwen3-vl to at least 1024 image tokens per picture;
/// running the same bundled llama-server directly lets the realtime shell pick
/// a smaller adaptive image-token budget. The endpoint remains local and
/// model-agnostic: no OpenAI service or proprietary protocol is involved.
#[derive(Clone)]
pub struct LlamaCppPlanner {
    base_url: String,
    model: String,
    client: reqwest::Client,
}

impl LlamaCppPlanner {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            client,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub async fn warm(&self) -> Result<(), PlannerError> {
        self.warm_async().await
    }

    pub async fn plan_stream(
        &self,
        instruction: &str,
        history: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        self.plan_stream_async(
            instruction,
            history,
            target,
            jpeg_base64,
            observation_basis,
            updates,
        )
        .await
    }

    async fn warm_async(&self) -> Result<(), PlannerError> {
        let url = format!("{}/v1/chat/completions", self.base_url);
        let messages = if self.is_sico_profile() {
            json!([
                {"role": "system", "content": SICO_SYSTEM_PROMPT},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "Task:\nping\n\nHistory:\n"},
                        {"type": "image_url", "image_url": {"url": tiny_png_data_url()}}
                    ]
                }
            ])
        } else {
            json!([{
                "role": "user",
                "content": [
                    {"type": "text", "text": "ping"},
                    {"type": "image_url", "image_url": {"url": tiny_png_data_url()}}
                ]
            }])
        };
        let body = json!({
            "model": self.model,
            "stream": false,
            "max_tokens": 1,
            "messages": messages
        });
        let response = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        let _ = response.bytes().await?;
        Ok(())
    }

    async fn plan_stream_async(
        &self,
        instruction: &str,
        history: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        let url = format!("{}/v1/chat/completions", self.base_url);
        let body = self.request_body(instruction, history, target, jpeg_base64, true);
        let mut response = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        let mut accumulated = String::new();
        let mut final_chunk = None;
        let mut emitter = PartialEmitter::new(observation_basis);
        let mut buffered = Vec::new();
        let mut stream_done = false;

        while let Some(chunk) = response.chunk().await? {
            buffered.extend_from_slice(&chunk);
            while let Some(newline) = buffered.iter().position(|byte| *byte == b'\n') {
                let line = String::from_utf8_lossy(&buffered[..newline])
                    .trim_end_matches('\r')
                    .to_owned();
                buffered.drain(..=newline);
                if process_llama_sse_line(
                    &line,
                    &mut accumulated,
                    &mut final_chunk,
                    &mut emitter,
                    &updates,
                )? {
                    stream_done = true;
                    break;
                }
            }
            if stream_done {
                break;
            }
        }
        if !stream_done && !buffered.is_empty() {
            let line = String::from_utf8_lossy(&buffered)
                .trim_end_matches('\r')
                .to_owned();
            let _ = process_llama_sse_line(
                &line,
                &mut accumulated,
                &mut final_chunk,
                &mut emitter,
                &updates,
            )?;
        }

        let metrics = final_chunk.unwrap_or_else(|| json!({}));
        llama_planner_output(accumulated, &metrics)
    }

    fn request_body(
        &self,
        instruction: &str,
        history: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        stream: bool,
    ) -> Value {
        let image_url = format!("data:image/jpeg;base64,{jpeg_base64}");
        if self.is_sico_profile() {
            let user = format!(
                "Task:\n{instruction}\n\nTarget application: {}\nWindow title: {}\n\nHistory:\n{history}",
                target.app_name, target.title
            );
            return json!({
                "model": self.model,
                "stream": stream,
                "stream_options": {"include_usage": true},
                "temperature": 0,
                "max_tokens": 192,
                "messages": [
                    {"role": "system", "content": SICO_SYSTEM_PROMPT},
                    {"role": "user", "content": [
                        {"type": "text", "text": user},
                        {"type": "image_url", "image_url": {"url": image_url}}
                    ]}
                ]
            });
        }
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
        let history_section = if history.is_empty() {
            String::new()
        } else {
            format!("\nAction history:\n{history}\nDo not repeat a completed action unless the current screen proves it failed.")
        };
        let user = format!(
            "Instruction: {instruction}{history_section}\nTarget application: {}\nWindow title: {}\nChoose the next action.",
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

    fn is_sico_profile(&self) -> bool {
        self.model.to_ascii_lowercase().contains("sico")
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
        history: &str,
        target: &WindowTarget,
        jpeg_base64: &str,
        observation_basis: u64,
        updates: UnboundedSender<ActionUpdate>,
    ) -> Result<PlannerOutput, PlannerError> {
        match self {
            Self::Ollama(planner) => {
                planner
                    .plan_stream(
                        instruction,
                        history,
                        target,
                        jpeg_base64,
                        observation_basis,
                        updates,
                    )
                    .await
            }
            Self::LlamaCpp(planner) => {
                planner
                    .plan_stream(
                        instruction,
                        history,
                        target,
                        jpeg_base64,
                        observation_basis,
                        updates,
                    )
                    .await
            }
        }
    }
}

fn process_llama_sse_line(
    line: &str,
    accumulated: &mut String,
    final_chunk: &mut Option<Value>,
    emitter: &mut PartialEmitter,
    updates: &UnboundedSender<ActionUpdate>,
) -> Result<bool, PlannerError> {
    let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
        return Ok(false);
    };
    if payload.is_empty() {
        return Ok(false);
    }
    if payload == "[DONE]" {
        return Ok(true);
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
        emitter.ingest(accumulated, updates);
    }
    if chunk.get("usage").is_some() || chunk.get("timings").is_some() {
        *final_chunk = Some(chunk);
    }
    Ok(false)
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
        let Some((kind, fields)) = completed_tool_call_fields(accumulated).or_else(|| {
            let kind = string_field(accumulated, "action").or_else(|| {
                (number_field(accumulated, "x").is_some()
                    || number_field(accumulated, "y").is_some())
                .then(|| "click".to_owned())
            })?;
            let fields = partial_fields(accumulated, &kind);
            Some((kind, fields))
        }) else {
            return;
        };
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

fn completed_tool_call_fields(document: &str) -> Option<(String, Value)> {
    let json = extract_tool_call_json(document)?;
    let value: Value = serde_json::from_str(json).ok()?;
    let fields = canonical_action_value(&value)?;
    let kind = fields.get("action")?.as_str()?.to_owned();
    Some((kind, fields))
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

    #[test]
    fn llama_sse_lines_emit_partial_actions_and_terminal_done() {
        let (updates, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut accumulated = String::new();
        let mut final_chunk = None;
        let mut emitter = PartialEmitter::new(7);

        let first = r#"data: {"choices":[{"delta":{"content":"{\"x\":710,"}}]}"#;
        let second = r#"data: {"choices":[{"delta":{"content":"\"y\":580}"}}],"usage":{"completion_tokens":2}}"#;
        assert!(!process_llama_sse_line(
            first,
            &mut accumulated,
            &mut final_chunk,
            &mut emitter,
            &updates
        )
        .unwrap());
        assert!(!process_llama_sse_line(
            second,
            &mut accumulated,
            &mut final_chunk,
            &mut emitter,
            &updates
        )
        .unwrap());
        assert!(process_llama_sse_line(
            "data: [DONE]",
            &mut accumulated,
            &mut final_chunk,
            &mut emitter,
            &updates
        )
        .unwrap());

        assert_eq!(accumulated, r#"{"x":710,"y":580}"#);
        assert!(final_chunk.is_some());
        let mut saw_ready = false;
        while let Ok(update) = receiver.try_recv() {
            saw_ready |= update.op == ActionUpdateOp::Ready;
        }
        assert!(saw_ready);
    }

    #[test]
    fn sico_tool_call_stream_emits_ready_action() {
        let (updates, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut emitter = PartialEmitter::new(9);
        emitter.ingest("<summary>Click the target.</summary>", &updates);
        assert!(receiver.try_recv().is_err());
        emitter.ingest(
            r#"<summary>Click the target.</summary>
<tool_call>{"action_type":"click","coordinate":[500,250]}"#,
            &updates,
        );
        let mut ready = None;
        while let Ok(update) = receiver.try_recv() {
            if update.op == ActionUpdateOp::Ready {
                ready = Some(update.fields);
            }
        }
        let fields = ready.expect("completed Sico tool call should emit Ready");
        let action = parse_planned_action(&fields.to_string()).unwrap();
        assert_eq!(action, PlannedAction::Click { x: 0.5, y: 0.25 });
    }

    #[test]
    fn decision_logprobs_select_highest_scoring_symbol() {
        let payload = serde_json::json!({
            "logprobs": [{
                "token": "B",
                "top_logprobs": [
                    {"token": "B", "logprob": -0.2},
                    {"token": "A", "logprob": -2.0}
                ]
            }]
        });
        let logits = decision_logits(&["A".into(), "B".into()], &payload).unwrap();
        assert_eq!(logits, vec![-2.0, -0.2]);
        let probabilities = softmax(&logits);
        assert!(probabilities[1] > 0.85);
    }

    #[test]
    fn llama_completion_logprobs_select_highest_scoring_symbol() {
        let payload = serde_json::json!({
            "completion_probabilities": [{
                "token": "B",
                "logprob": -0.1,
                "top_logprobs": [
                    {"token": "B", "logprob": -0.1},
                    {"token": "A", "logprob": -2.0},
                    {"token": "x", "logprob": -0.01}
                ]
            }]
        });
        let logits = llama_decision_logits(&["A".into(), "B".into()], &payload).unwrap();
        assert_eq!(logits, vec![-2.0, -0.1]);
        assert!(softmax(&logits)[1] > 0.85);
    }

    #[test]
    fn plan_compiler_prompt_is_strictly_line_oriented() {
        assert!(PLAN_COMPILER_SYSTEM_PROMPT.contains("Output only lines"));
        assert!(PLAN_COMPILER_SYSTEM_PROMPT.contains("click TARGET_TEXT"));
        assert!(PLAN_COMPILER_SYSTEM_PROMPT.contains("Do not add a key"));
    }

    #[test]
    fn decision_prompt_contains_state_schema_and_answer_prefix() {
        let options = vec![DecisionOption {
            value: "done".into(),
            text: "the goal is complete".into(),
            kind: rt_core::DecisionOptionKind::Done,
            element_index: None,
            element_token: None,
            element_label: None,
        }];
        let prompt = decision_prompt(&serde_json::json!({"goal":"finish"}), &options);
        assert!(prompt.contains("Actions:\nA=done: the goal is complete"));
        assert!(prompt.contains("State: step"));
        assert!(prompt.ends_with("\"action\": \""));
    }

    #[tokio::test]
    async fn aborted_llama_stream_closes_the_http_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (response_written, response_written_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut content_length = None;
            let mut header_end = None;
            while header_end.is_none() {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0, "client closed before sending request headers");
                request.extend_from_slice(&chunk[..read]);
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&request[..pos]).to_ascii_lowercase();
                    content_length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok());
                }
            }
            let content_length = content_length.expect("request omitted content-length");
            let header_end = header_end.unwrap();
            while request.len() < header_end + content_length {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0, "client closed before sending request body");
                request.extend_from_slice(&chunk[..read]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            let _ = response_written.send(());

            loop {
                match tokio::time::timeout(Duration::from_millis(500), socket.read(&mut chunk))
                    .await
                {
                    Ok(Ok(0)) | Ok(Err(_)) => return true,
                    Ok(Ok(_)) => {}
                    Err(_) => return false,
                }
            }
        });

        let planner = LlamaCppPlanner::new(format!("http://{address}"), "cancel-probe");
        let target = WindowTarget {
            pid: 1,
            window_id: 1,
            app_name: "probe".to_owned(),
            title: "probe".to_owned(),
            bounds: rt_core::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            z_index: None,
            is_on_screen: true,
            on_current_space: None,
        };
        let (updates, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let planner_task = tokio::spawn(async move {
            planner
                .plan_stream("click the target", "", &target, "AAAA", 1, updates)
                .await
        });
        response_written_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        planner_task.abort();

        let closed = tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task timed out")
            .expect("server task panicked");
        assert!(
            closed,
            "aborting the planner future did not close the SSE connection"
        );
    }
}
