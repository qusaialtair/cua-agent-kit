// SPDX-License-Identifier: MIT

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowTarget {
    pub pid: i32,
    pub window_id: u32,
    pub app_name: String,
    pub title: String,
    pub bounds: WindowBounds,
    pub z_index: Option<i64>,
    pub is_on_screen: bool,
    pub on_current_space: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ElementFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccessibilityElement {
    pub element_index: u32,
    pub element_token: String,
    pub role: String,
    pub label: Option<String>,
    pub title: Option<String>,
    pub value: Option<String>,
    pub help: Option<String>,
    pub enabled: bool,
    pub frame: Option<ElementFrame>,
    pub actions: Vec<String>,
    pub depth: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccessibilitySnapshot {
    pub snapshot_id: String,
    pub ui_tree_revision: u64,
    pub elements: Vec<AccessibilityElement>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SemanticClickMatch {
    pub element_index: u32,
    pub element_token: String,
    pub label: String,
    pub score: i32,
    pub candidate: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticCandidate {
    pub text: String,
    pub priority: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureGeometry {
    pub output_width: u32,
    pub output_height: u32,
    pub native_width: f64,
    pub native_height: f64,
}

impl CaptureGeometry {
    pub fn normalized_to_native(&self, x: f64, y: f64) -> (f64, f64) {
        (x * self.native_width, y * self.native_height)
    }
}

#[derive(Clone, Debug)]
pub struct FramePacket {
    pub sequence: u64,
    pub captured_at: Instant,
    pub received_at: Instant,
    pub width: u32,
    pub height: u32,
    pub geometry: CaptureGeometry,
    pub digest: u64,
    /// tightly packed BGRA bytes, four bytes per pixel, no row padding
    pub bgra: Arc<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameMeta {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub digest: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct FreshnessProof {
    pub generation: u64,
    pub latest_frame_at: Option<Instant>,
    pub verified_at: Option<Instant>,
    pub stream_alive: bool,
}

impl FreshnessProof {
    pub fn is_fresh(&self, window: Duration) -> bool {
        if !self.stream_alive {
            return false;
        }
        self.verified_at
            .is_some_and(|instant| instant.elapsed() <= window)
    }
}

#[derive(Debug)]
struct RingInner {
    next_sequence: u64,
    latest: Option<FramePacket>,
    recent: VecDeque<FrameMeta>,
    verified_at: Option<Instant>,
    stream_alive: bool,
    capacity: usize,
}

/// Bounded memory-only observation state. Raw frame history is deliberately
/// tiny: the executor needs the newest frame and proof that the screen has
/// been continuously observed, not a video recording.
#[derive(Debug)]
pub struct ObservationRing {
    inner: RwLock<RingInner>,
}

impl ObservationRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: RwLock::new(RingInner {
                next_sequence: 1,
                latest: None,
                recent: VecDeque::new(),
                verified_at: None,
                stream_alive: false,
                capacity: capacity.max(1),
            }),
        }
    }

    pub fn publish_frame(
        &self,
        width: u32,
        height: u32,
        geometry: CaptureGeometry,
        digest: u64,
        bgra: Arc<Vec<u8>>,
        captured_at: Instant,
    ) -> FrameMeta {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let sequence = inner.next_sequence;
        inner.next_sequence += 1;
        let received_at = Instant::now();
        let packet = FramePacket {
            sequence,
            captured_at,
            received_at,
            width,
            height,
            geometry,
            digest,
            bgra,
        };
        let meta = FrameMeta {
            sequence,
            width,
            height,
            digest,
        };
        inner.recent.push_back(meta);
        while inner.recent.len() > inner.capacity {
            inner.recent.pop_front();
        }
        inner.latest = Some(packet);
        inner.verified_at = Some(received_at);
        inner.stream_alive = true;
        meta
    }

    /// A live capture stream that has not emitted a changed frame is evidence
    /// that the screen is verified unchanged, not evidence that it is stale.
    pub fn note_verified_unchanged(&self) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if inner.stream_alive {
            inner.verified_at = Some(Instant::now());
        }
    }

    pub fn mark_stream_dead(&self) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.stream_alive = false;
    }

    pub fn latest(&self) -> Option<FramePacket> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .latest
            .clone()
    }

    pub fn proof(&self) -> FreshnessProof {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        FreshnessProof {
            generation: inner.latest.as_ref().map_or(0, |frame| frame.sequence),
            latest_frame_at: inner.latest.as_ref().map(|frame| frame.received_at),
            verified_at: inner.verified_at,
            stream_alive: inner.stream_alive,
        }
    }

    pub fn recent_len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .recent
            .len()
    }
}

/// Exact equality of a normalized-coordinate patch in two equally sized BGRA
/// frames. This is the pixel-level fallback that lets an executor distinguish
/// "the whole window repainted" from "the click target itself moved or
/// changed." It is deliberately strict: a carets, hover state, or animation
/// inside the target patch counts as stale.
pub fn frame_region_unchanged(
    basis: &FramePacket,
    current: &FramePacket,
    normalized_x: f64,
    normalized_y: f64,
    radius_px: u32,
) -> bool {
    if basis.width != current.width
        || basis.height != current.height
        || basis.width == 0
        || basis.height == 0
        || !normalized_x.is_finite()
        || !normalized_y.is_finite()
    {
        return false;
    }
    let width = basis.width as i64;
    let height = basis.height as i64;
    let centre_x = (normalized_x.clamp(0.0, 1.0) * (width - 1) as f64).round() as i64;
    let centre_y = (normalized_y.clamp(0.0, 1.0) * (height - 1) as f64).round() as i64;
    let radius = i64::from(radius_px.max(1));
    let x0 = (centre_x - radius).clamp(0, width - 1);
    let x1 = (centre_x + radius).clamp(0, width - 1);
    let y0 = (centre_y - radius).clamp(0, height - 1);
    let y1 = (centre_y + radius).clamp(0, height - 1);
    if x1 < x0 || y1 < y0 {
        return false;
    }
    let row_len = basis.width as usize * 4;
    let start_byte = x0 as usize * 4;
    let end_byte = (x1 as usize + 1) * 4;
    for y in y0..=y1 {
        let row = y as usize * row_len;
        let range = row + start_byte..row + end_byte;
        if basis.bgra.get(range.clone()) != current.bgra.get(range) {
            return false;
        }
    }
    true
}

impl Default for ObservationRing {
    fn default() -> Self {
        Self::new(8)
    }
}

pub fn frame_digest(bytes: &[u8]) -> u64 {
    frame_digest_chunks([bytes])
}

pub fn frame_digest_chunks<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> u64 {
    // FNV-1a over the complete tightly packed frame. This is not
    // cryptographic, but every pixel participates because a sparse sampled
    // digest could miss a small UI change and make a stale action look fresh.
    let mut hash = 0xcbf29ce484222325u64;
    let mut len = 0u64;
    for chunk in chunks {
        len = len.wrapping_add(chunk.len() as u64);
        for byte in chunk {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash ^ len
}

pub fn is_single_click_instruction(instruction: &str) -> bool {
    if semantic_click_candidates(instruction).is_empty() {
        return false;
    }
    let lower = instruction.to_ascii_lowercase();
    ![
        " and then ",
        " and ",
        " then ",
        ", ",
        "; ",
        " after that",
        " next ",
        " type ",
        " enter ",
        " press ",
        " scroll ",
        " swipe ",
        " drag ",
        " navigate ",
        " open ",
        " wait ",
    ]
    .iter()
    .any(|token| lower.contains(token))
}

pub fn semantic_click_candidates(instruction: &str) -> Vec<SemanticCandidate> {
    let mut candidates = Vec::new();
    for (open, close) in [('"', '"'), ('\'', '\''), ('“', '”')] {
        let mut rest = instruction;
        while let Some(start) = rest.find(open) {
            let after_open = &rest[start + open.len_utf8()..];
            if let Some(end) = after_open.find(close) {
                push_semantic_candidate(&mut candidates, &after_open[..end], 140);
                rest = &after_open[end + close.len_utf8()..];
            } else {
                break;
            }
        }
    }

    let tokens = instruction_tokens(instruction);
    for (index, token) in tokens.iter().enumerate() {
        if !is_role_word(token) || index == 0 {
            continue;
        }
        let mut parts = Vec::new();
        for previous in tokens[..index].iter().rev() {
            if is_target_stopword(previous) || is_click_verb(previous) {
                break;
            }
            parts.push(previous.as_str());
            if parts.len() == 3 {
                break;
            }
        }
        if !parts.is_empty() {
            parts.reverse();
            push_semantic_candidate(&mut candidates, &parts.join(" "), 110);
            if parts.len() > 1 {
                push_semantic_candidate(&mut candidates, parts[parts.len() - 1], 100);
            }
        }
    }
    for token in &tokens {
        let letters: Vec<char> = token.chars().filter(|ch| ch.is_alphabetic()).collect();
        if letters.len() >= 2
            && letters.iter().all(|ch| ch.is_uppercase())
            && !is_target_stopword(token)
        {
            push_semantic_candidate(&mut candidates, token, 90);
        }
    }
    candidates
}

pub fn find_semantic_click_match(
    instruction: &str,
    elements: &[AccessibilityElement],
) -> Option<SemanticClickMatch> {
    let instruction_lower = instruction.to_ascii_lowercase();
    if !["click", "press", "tap", "choose", "select", "activate"]
        .iter()
        .any(|verb| instruction_lower.contains(verb))
    {
        return None;
    }
    let candidates = semantic_click_candidates(instruction);
    if candidates.is_empty() {
        return None;
    }
    let instruction_tokens = instruction_tokens(instruction);
    let mut best: Option<SemanticClickMatch> = None;
    let mut ambiguous = false;
    for element in elements {
        if !element.enabled || !is_actionable_role(&element.role) {
            continue;
        }
        let mut element_best = 0;
        let mut best_candidate = String::new();
        for candidate in &candidates {
            for (text, label_bonus) in element_texts(element) {
                let normalized_text = normalize_words(&text);
                let normalized_candidate = normalize_words(&candidate.text);
                if normalized_candidate.is_empty() || normalized_text.is_empty() {
                    continue;
                }
                let mut score = if normalized_text == normalized_candidate {
                    150 + candidate.priority
                } else if contains_word_sequence(&normalized_text, &normalized_candidate) {
                    85 + candidate.priority
                } else if normalized_candidate
                    .split_whitespace()
                    .all(|word| contains_word_sequence(&normalized_text, word))
                {
                    65 + candidate.priority
                } else {
                    continue;
                };
                score += label_bonus;
                if has_press_action(element) {
                    score += 10;
                }
                if element
                    .frame
                    .is_some_and(|frame| frame.width > 1.0 && frame.height > 1.0)
                {
                    score += 5;
                }
                if instruction_tokens
                    .iter()
                    .any(|token| is_role_word(token) && role_matches(&element.role, token))
                {
                    score += 15;
                }
                if score > element_best {
                    element_best = score;
                    best_candidate = candidate.text.clone();
                }
            }
        }
        if element_best == 0 {
            continue;
        }
        let label = element
            .label
            .clone()
            .or_else(|| element.title.clone())
            .or_else(|| element.value.clone())
            .or_else(|| element.help.clone())
            .unwrap_or_else(|| element.role.clone());
        let candidate = SemanticClickMatch {
            element_index: element.element_index,
            element_token: element.element_token.clone(),
            label,
            score: element_best,
            candidate: best_candidate,
        };
        match &best {
            None => {
                best = Some(candidate);
                ambiguous = false;
            }
            Some(current) if candidate.score > current.score => {
                best = Some(candidate);
                ambiguous = false;
            }
            Some(current) if candidate.score >= current.score.saturating_sub(8) => {
                ambiguous = true;
            }
            Some(_) => {}
        }
    }
    let best = best?;
    (best.score >= 180 && !ambiguous).then_some(best)
}

fn push_semantic_candidate(
    candidates: &mut Vec<SemanticCandidate>,
    text: &str,
    priority: i32,
) {
    let cleaned = text
        .trim_matches(|ch: char| !ch.is_alphanumeric() && !ch.is_whitespace() && ch != '-' && ch != '_')
        .trim();
    if cleaned.chars().count() < 2 {
        return;
    }
    let normalized = normalize_words(cleaned);
    if normalized.len() < 2
        || candidates
            .iter()
            .any(|candidate| normalize_words(&candidate.text) == normalized)
    {
        return;
    }
    candidates.push(SemanticCandidate {
        text: cleaned.to_owned(),
        priority,
    });
}

fn instruction_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn normalize_words(text: &str) -> String {
    let mut out = String::new();
    let mut spacing = false;
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if spacing && !out.is_empty() {
                out.push(' ');
            }
            spacing = false;
            out.push(ch);
        } else {
            spacing = true;
        }
    }
    out
}

fn contains_word_sequence(text: &str, needle: &str) -> bool {
    format!(" {text} ").contains(&format!(" {needle} "))
}

fn is_click_verb(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "click" | "press" | "tap" | "choose" | "select" | "activate" | "open"
    )
}

fn is_role_word(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "button" | "menu" | "link" | "tab" | "field" | "icon" | "item" | "checkbox" | "switch"
    )
}

fn is_target_stopword(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "the"
            | "a"
            | "an"
            | "red"
            | "blue"
            | "green"
            | "black"
            | "white"
            | "gray"
            | "grey"
            | "primary"
            | "secondary"
            | "main"
            | "large"
            | "small"
            | "big"
            | "little"
            | "once"
            | "twice"
            | "please"
            | "now"
            | "then"
            | "on"
            | "in"
            | "with"
            | "named"
            | "labeled"
            | "labelled"
    )
}

fn is_actionable_role(role: &str) -> bool {
    matches!(
        role.to_ascii_lowercase().as_str(),
        "axbutton"
            | "button"
            | "axmenuitem"
            | "menuitem"
            | "axmenubaritem"
            | "menubaritem"
            | "axradiobutton"
            | "radiobutton"
            | "axtab"
            | "tab"
            | "axlink"
            | "link"
            | "axtextfield"
            | "textfield"
            | "axtextarea"
            | "textarea"
            | "axcombobox"
            | "combobox"
            | "axpopupbutton"
            | "popupbutton"
            | "axcheckbox"
            | "checkbox"
            | "axswitch"
            | "switch"
            | "axcell"
            | "cell"
            | "axrow"
            | "row"
    )
}

fn role_matches(element_role: &str, role_word: &str) -> bool {
    let lowercase = element_role.to_ascii_lowercase();
    let role = lowercase.strip_prefix("ax").unwrap_or(&lowercase);
    let word = role_word.to_ascii_lowercase();
    role == word
        || (word == "button" && matches!(role, "button" | "radiobutton" | "popupbutton" | "menubaritem"))
        || (word == "field" && matches!(role, "textfield" | "textarea" | "combobox"))
        || (word == "item" && matches!(role, "menuitem" | "menubaritem" | "row" | "cell"))
}

fn has_press_action(element: &AccessibilityElement) -> bool {
    element.actions.iter().any(|action| {
        let action = action.to_ascii_lowercase();
        action == "axpress" || action == "press" || action.ends_with("press")
    })
}

fn element_texts(element: &AccessibilityElement) -> Vec<(String, i32)> {
    [
        (&element.label, 10),
        (&element.title, 10),
        (&element.value, 2),
        (&element.help, 0),
    ]
    .into_iter()
    .filter_map(|(value, bonus)| value.as_ref().map(|text| (text.clone(), bonus)))
    .collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PlannedAction {
    Click { x: f64, y: f64 },
    ElementPress {
        element_token: String,
        label: String,
        ui_tree_revision: u64,
    },
    Type { text: String },
    Key { key: String },
    Scroll { delta_x: f64, delta_y: f64 },
    Wait { ms: u64 },
    Done { reason: Option<String> },
    Noop { reason: Option<String> },
}

#[derive(Debug, Error)]
pub enum PlannerParseError {
    #[error("planner response did not contain a JSON object")]
    MissingJson,
    #[error("planner JSON is invalid: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("planner action is missing required field `{0}`")]
    MissingField(&'static str),
    #[error("planner action `{0}` is unsupported")]
    UnsupportedAction(String),
    #[error("planner coordinate is outside normalized range")]
    BadCoordinate,
}

fn value_string(object: &Value, key: &'static str) -> Result<String, PlannerParseError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(PlannerParseError::MissingField(key))
}

fn value_f64(object: &Value, key: &'static str) -> Result<f64, PlannerParseError> {
    let value = object
        .get(key)
        .ok_or(PlannerParseError::MissingField(key))?;
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        .ok_or(PlannerParseError::MissingField(key))
}

fn normalized(value: f64) -> Result<f64, PlannerParseError> {
    if (0.0..=1.0).contains(&value) {
        Ok(value)
    } else if (1.0..=1000.0).contains(&value) {
        Ok(value / 1000.0)
    } else {
        Err(PlannerParseError::BadCoordinate)
    }
}

pub fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then_some(&text[start..=end])
}

pub fn parse_planned_action(text: &str) -> Result<PlannedAction, PlannerParseError> {
    let json = extract_json_object(text).ok_or(PlannerParseError::MissingJson)?;
    let value: Value = serde_json::from_str(json)?;
    if value
        .get("not_found")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(PlannedAction::Noop {
            reason: Some("target not found".to_owned()),
        });
    }
    let action = match value_string(&value, "action") {
        Ok(action) => action.to_ascii_lowercase(),
        Err(PlannerParseError::MissingField("action"))
            if value.get("x").is_some() && value.get("y").is_some() =>
        {
            "click".to_owned()
        }
        Err(error) => return Err(error),
    };
    match action.as_str() {
        "click" | "left_click" => Ok(PlannedAction::Click {
            x: normalized(value_f64(&value, "x")?)?,
            y: normalized(value_f64(&value, "y")?)?,
        }),
        "type" | "type_text" | "text" => Ok(PlannedAction::Type {
            text: value_string(&value, "text")?,
        }),
        "key" | "press_key" => Ok(PlannedAction::Key {
            key: value_string(&value, "key")?,
        }),
        "scroll" => Ok(PlannedAction::Scroll {
            delta_x: value.get("delta_x").and_then(Value::as_f64).unwrap_or(0.0),
            delta_y: value.get("delta_y").and_then(Value::as_f64).unwrap_or(0.0),
        }),
        "wait" | "sleep" => Ok(PlannedAction::Wait {
            ms: value.get("ms").and_then(Value::as_u64).unwrap_or(250),
        }),
        "done" | "finish" | "finished" => Ok(PlannedAction::Done {
            reason: value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        "noop" | "none" | "observe" => Ok(PlannedAction::Noop {
            reason: value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        _ => Err(PlannerParseError::UnsupportedAction(action)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionUpdateOp {
    Begin,
    Delta,
    Ready,
    Cancelled,
}

/// Streaming action assembly contract used between a planner adapter and the
/// executor. `fields` is deliberately JSON so model backends can evolve
/// independently, while `command_kind` and `observation_basis` stay explicit
/// for safety and freshness checks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionUpdate {
    pub batch_seq: u64,
    pub command_id: String,
    pub op: ActionUpdateOp,
    pub command_kind: Option<String>,
    pub fields: serde_json::Value,
    pub observation_basis: Option<u64>,
    pub risk_hint: Option<String>,
}

impl ActionUpdate {
    pub fn new(
        batch_seq: u64,
        command_id: impl Into<String>,
        op: ActionUpdateOp,
        command_kind: Option<String>,
        fields: serde_json::Value,
        observation_basis: Option<u64>,
    ) -> Self {
        Self {
            batch_seq,
            command_id: command_id.into(),
            op,
            command_kind,
            fields,
            observation_basis,
            risk_hint: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ax_element(index: u32, role: &str, label: &str) -> AccessibilityElement {
        AccessibilityElement {
            element_index: index,
            element_token: format!("s00000001:{index}"),
            role: role.to_owned(),
            label: Some(label.to_owned()),
            title: None,
            value: None,
            help: None,
            enabled: true,
            frame: Some(ElementFrame {
                x: 10.0,
                y: 10.0,
                width: 80.0,
                height: 24.0,
            }),
            actions: vec!["AXPress".to_owned()],
            depth: 3,
        }
    }

    #[test]
    fn semantic_candidates_extract_role_phrase() {
        let candidates = semantic_click_candidates("Click the red TARGET button once.");
        assert!(candidates
            .iter()
            .any(|candidate| candidate.text == "TARGET"));
    }

    #[test]
    fn single_click_instruction_is_conservative() {
        assert!(is_single_click_instruction("Click the red TARGET button once."));
        assert!(is_single_click_instruction("Click the Save button."));
        assert!(!is_single_click_instruction("Click Save, then type the filename"));
        assert!(!is_single_click_instruction("Click Save and close the dialog"));
        assert!(!is_single_click_instruction("Type hello"));
    }

    #[test]
    fn semantic_match_requires_unique_actionable_element() {
        let elements = vec![
            ax_element(1, "AXStaticText", "TARGET"),
            ax_element(2, "AXButton", "TARGET"),
        ];
        let found = find_semantic_click_match("Click the red TARGET button once.", &elements)
            .expect("unique button should match");
        assert_eq!(found.element_index, 2);
    }

    #[test]
    fn semantic_match_rejects_ambiguous_duplicates() {
        let elements = vec![
            ax_element(1, "AXButton", "Save"),
            ax_element(2, "AXButton", "Save"),
        ];
        assert!(find_semantic_click_match("Click the Save button.", &elements).is_none());
    }

    #[test]
    fn semantic_match_ignores_disabled_elements() {
        let mut disabled = ax_element(1, "AXButton", "Save");
        disabled.enabled = false;
        assert!(find_semantic_click_match("Click the Save button.", &[disabled]).is_none());
    }

    #[test]
    fn parses_zero_to_one_coordinates() {
        let action = parse_planned_action(r#"{"action":"click","x":0.5,"y":0.25}"#).unwrap();
        assert_eq!(action, PlannedAction::Click { x: 0.5, y: 0.25 });
    }

    #[test]
    fn parses_zero_to_thousand_coordinates() {
        let action =
            parse_planned_action(r#"prefix {"action":"click","x":500,"y":250} suffix"#).unwrap();
        assert_eq!(action, PlannedAction::Click { x: 0.5, y: 0.25 });
    }

    #[test]
    fn parses_bare_grounding_point_as_click() {
        let action = parse_planned_action(r#"{"x":716,"y":584}"#).unwrap();
        assert_eq!(action, PlannedAction::Click { x: 0.716, y: 0.584 });
    }

    #[test]
    fn parses_grounding_not_found_as_noop() {
        let action = parse_planned_action(r#"{"not_found":true}"#).unwrap();
        assert!(matches!(action, PlannedAction::Noop { .. }));
    }

    #[test]
    fn rejects_bad_coordinates() {
        assert!(parse_planned_action(r#"{"action":"click","x":1200,"y":2}"#).is_err());
    }

    #[test]
    fn digest_changes_with_bytes() {
        assert_ne!(frame_digest(b"abc"), frame_digest(b"abd"));
    }

    #[test]
    fn chunked_digest_matches_contiguous_digest() {
        let bytes = b"abcdefgh";
        assert_eq!(
            frame_digest(bytes),
            frame_digest_chunks([&bytes[0..3], &bytes[3..8]])
        );
    }

    #[test]
    fn frame_region_detects_local_and_distant_changes() {
        use std::time::Instant;
        let geometry = CaptureGeometry {
            output_width: 4,
            output_height: 4,
            native_width: 4.0,
            native_height: 4.0,
        };
        let make = |bytes: Vec<u8>| FramePacket {
            sequence: 1,
            captured_at: Instant::now(),
            received_at: Instant::now(),
            width: 4,
            height: 4,
            geometry,
            digest: 0,
            bgra: std::sync::Arc::new(bytes),
        };
        let basis = make(vec![7; 4 * 4 * 4]);
        let mut distant = vec![7; 4 * 4 * 4];
        distant[0] = 9;
        assert!(frame_region_unchanged(&basis, &make(distant), 1.0, 1.0, 1));
        let mut local = vec![7; 4 * 4 * 4];
        let last_pixel = local.len() - 4;
        local[last_pixel] = 9;
        assert!(!frame_region_unchanged(&basis, &make(local), 1.0, 1.0, 1));
    }
}
