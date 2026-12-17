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

impl Default for ObservationRing {
    fn default() -> Self {
        Self::new(8)
    }
}

pub fn frame_digest(bytes: &[u8]) -> u64 {
    // FNV-1a over a deterministic byte stride. This is a change detector, not
    // a cryptographic hash; exact identity is not required and speed matters.
    let mut hash = 0xcbf29ce484222325u64;
    let stride = (bytes.len() / 4096).max(1);
    for index in (0..bytes.len()).step_by(stride) {
        hash ^= bytes[index] as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^ bytes.len() as u64
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PlannedAction {
    Click { x: f64, y: f64 },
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
    let action = value_string(&value, "action")?.to_ascii_lowercase();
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn rejects_bad_coordinates() {
        assert!(parse_planned_action(r#"{"action":"click","x":1200,"y":2}"#).is_err());
    }

    #[test]
    fn digest_changes_with_bytes() {
        assert_ne!(frame_digest(b"abc"), frame_digest(b"abd"));
    }
}
