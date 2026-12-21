// SPDX-License-Identifier: MIT

pub mod protocol;
pub use protocol::*;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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
    pub parent_index: Option<u32>,
    pub in_web_content: bool,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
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
    recent_packets: VecDeque<FramePacket>,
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
                recent_packets: VecDeque::new(),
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
        inner.recent_packets.push_back(packet.clone());
        while inner.recent_packets.len() > 4 {
            inner.recent_packets.pop_front();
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

    pub fn recent_frames(&self) -> Vec<FramePacket> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .recent_packets
            .iter()
            .cloned()
            .collect()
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

/// Locate the largest connected changed region between two equally sized BGRA
/// frames. The comparison is deliberately coarse: pixels are sampled on a
/// two-pixel grid and then grouped into block components. That is sufficient
/// for newly appeared controls while ignoring isolated compression/dithering
/// noise and small independent repaints such as tab-title text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameChangeRegion {
    pub rect: PixelRect,
    pub weight: usize,
    pub density: f64,
}

pub fn largest_frame_change_region(
    before: &FramePacket,
    after: &FramePacket,
    block_size: u32,
    channel_threshold: u8,
) -> Option<FrameChangeRegion> {
    if before.width != after.width
        || before.height != after.height
        || before.width == 0
        || before.height == 0
        || before.bgra.len() != after.bgra.len()
    {
        return None;
    }
    let width = before.width as usize;
    let height = before.height as usize;
    if before.bgra.len() != width * height * 4 {
        return None;
    }
    let block = block_size.max(4) as usize;
    let blocks_x = width.div_ceil(block);
    let blocks_y = height.div_ceil(block);
    let mut weights = vec![0u16; blocks_x * blocks_y];
    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(2) {
            let index = (y * width + x) * 4;
            let before_pixel = &before.bgra[index..index + 4];
            let after_pixel = &after.bgra[index..index + 4];
            let delta = before_pixel[..3]
                .iter()
                .zip(&after_pixel[..3])
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(0);
            if delta > channel_threshold {
                let block_index = (y / block) * blocks_x + (x / block);
                weights[block_index] = weights[block_index].saturating_add(1);
            }
        }
    }

    let mut visited = vec![false; weights.len()];
    let mut best_weight = 0usize;
    let mut best_bounds: Option<(usize, usize, usize, usize)> = None;
    for start in 0..weights.len() {
        if visited[start] || weights[start] < 2 {
            continue;
        }
        let mut stack = vec![start];
        let mut component_weight = 0usize;
        let (mut min_x, mut min_y) = (usize::MAX, usize::MAX);
        let (mut max_x, mut max_y) = (0usize, 0usize);
        visited[start] = true;
        while let Some(index) = stack.pop() {
            component_weight += weights[index] as usize;
            let bx = index % blocks_x;
            let by = index / blocks_x;
            min_x = min_x.min(bx);
            min_y = min_y.min(by);
            max_x = max_x.max(bx);
            max_y = max_y.max(by);
            let neighbours = [
                bx.checked_sub(1).map(|x| (x, by)),
                Some((bx + 1, by)).filter(|(x, _)| *x < blocks_x),
                by.checked_sub(1).map(|y| (bx, y)),
                Some((bx, by + 1)).filter(|(_, y)| *y < blocks_y),
            ];
            for (nx, ny) in neighbours.into_iter().flatten() {
                let next = ny * blocks_x + nx;
                if !visited[next] && weights[next] >= 2 {
                    visited[next] = true;
                    stack.push(next);
                }
            }
        }
        if component_weight > best_weight {
            best_weight = component_weight;
            best_bounds = Some((min_x, min_y, max_x, max_y));
        }
    }
    let (min_x, min_y, max_x, max_y) = best_bounds?;
    if best_weight < 8 {
        return None;
    }
    let x = (min_x * block) as u32;
    let y = (min_y * block) as u32;
    let right = ((max_x + 1) * block).min(width) as u32;
    let bottom = ((max_y + 1) * block).min(height) as u32;
    if right <= x || bottom <= y {
        return None;
    }
    let width_px = right - x;
    let height_px = bottom - y;
    let area = f64::from(width_px) * f64::from(height_px);
    let density = if area > 0.0 {
        ((best_weight as f64) * 4.0 / area).min(1.0)
    } else {
        0.0
    };
    Some(FrameChangeRegion {
        rect: PixelRect {
            x,
            y,
            width: width_px,
            height: height_px,
        },
        weight: best_weight,
        density,
    })
}

pub fn material_frame_change(before: &FramePacket, after: &FramePacket) -> bool {
    if before.sequence == after.sequence && before.digest == after.digest {
        return false;
    }
    if before.width != after.width || before.height != after.height {
        return true;
    }
    let Some(region) = largest_frame_change_region(before, after, 8, 24) else {
        return false;
    };
    let thin_caret_like_region = region.rect.width <= 10 || region.rect.height <= 10;
    !thin_caret_like_region && region.weight >= 32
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
    if !instruction_tokens(instruction)
        .iter()
        .any(|token| is_click_verb(token))
    {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecisionOptionKind {
    Element,
    TypeText,
    Eyes,
    Enter,
    ScrollDown,
    ScrollUp,
    Wait,
    Done,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionOption {
    pub value: String,
    pub text: String,
    pub kind: DecisionOptionKind,
    pub element_index: Option<u32>,
    pub element_token: Option<String>,
    pub element_label: Option<String>,
}

impl DecisionOption {
    fn simple(value: &str, text: &str, kind: DecisionOptionKind) -> Self {
        Self {
            value: value.to_owned(),
            text: text.to_owned(),
            kind,
            element_index: None,
            element_token: None,
            element_label: None,
        }
    }
}

pub fn extract_text_to_type(instruction: &str) -> Option<String> {
    for (open, close) in [('"', '"'), ('\'', '\''), ('“', '”')] {
        if let Some(start) = instruction.find(open) {
            let after = &instruction[start + open.len_utf8()..];
            if let Some(end) = after.find(close) {
                let text = after[..end].trim();
                if !text.is_empty() {
                    return Some(text.to_owned());
                }
            }
        }
    }
    let lower = instruction.to_ascii_lowercase();
    for verb in ["type ", "write ", "input "] {
        if let Some(start) = lower.find(verb).map(|pos| pos + verb.len()) {
            let mut end = instruction.len();
            for delimiter in [
                ", and then",
                ", and",
                " and then",
                " and press",
                ";",
                "\n",
                ".",
            ] {
                if let Some(pos) = lower[start..].find(delimiter).map(|pos| start + pos) {
                    end = end.min(pos);
                }
            }
            let text = instruction[start..end].trim();
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        }
    }
    None
}

pub fn instruction_requests_enter(instruction: &str) -> bool {
    let lower = instruction.to_ascii_lowercase();
    [
        "press enter",
        "press return",
        "hit enter",
        "hit return",
        "then enter",
        "and enter",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExplicitPlanStep {
    Click { target: String },
    Type { text: String },
    Key { key: String },
    Scroll { delta_x: f64, delta_y: f64 },
    Wait { ms: u64 },
}

pub fn parse_explicit_plan(instruction: &str) -> Option<Vec<ExplicitPlanStep>> {
    let trimmed = instruction.trim();
    if trimmed.is_empty() || trimmed.contains('?') {
        return None;
    }
    let lower = format!(
        " {} ",
        trimmed.to_ascii_lowercase().replace(['\n', '\t'], " ")
    );
    if [
        " if ",
        " unless ",
        " until ",
        " when ",
        " whenever ",
        " after you ",
        " once you ",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return None;
    }
    if let Some(steps) = parse_natural_form_plan(trimmed) {
        return Some(steps);
    }
    let mut steps = Vec::new();
    for segment in split_explicit_segments(trimmed) {
        steps.push(parse_explicit_segment(&segment)?);
    }
    (!steps.is_empty()).then_some(steps)
}

fn split_explicit_segments(instruction: &str) -> Vec<String> {
    let mut punctuation_parts = Vec::new();
    let mut current = String::new();
    let mut quote_close = None;
    for ch in instruction.chars() {
        if let Some(close) = quote_close {
            if ch == close {
                quote_close = None;
            }
            current.push(ch);
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote_close = Some(ch);
                current.push(ch);
            }
            '“' => {
                quote_close = Some('”');
                current.push(ch);
            }
            ',' | ';' | '.' => {
                let part = current.trim();
                if !part.is_empty() {
                    punctuation_parts.push(part.to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let part = current.trim();
    if !part.is_empty() {
        punctuation_parts.push(part.to_owned());
    }

    let mut segments = Vec::new();
    for part in punctuation_parts {
        segments.extend(split_action_conjunctions(&part));
    }
    segments
}

fn split_action_conjunctions(segment: &str) -> Vec<String> {
    let mut segment = segment.trim();
    for prefix in ["and then ", "then ", "and "] {
        if segment.len() > prefix.len() && segment[..prefix.len()].eq_ignore_ascii_case(prefix) {
            segment = segment[prefix.len()..].trim_start();
            break;
        }
    }
    let lower = segment.to_ascii_lowercase();
    let mut quote_close = None;
    let mut splits = Vec::new();
    for (index, ch) in segment.char_indices() {
        if let Some(close) = quote_close {
            if ch == close {
                quote_close = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote_close = Some(ch);
            continue;
        }
        if ch == '“' {
            quote_close = Some('”');
            continue;
        }
        for conjunction in [" and then ", " then ", " and "] {
            if lower[index..].starts_with(conjunction) {
                let after = lower[index + conjunction.len()..].trim_start();
                if starts_explicit_action(after) {
                    splits.push((index, index + conjunction.len()));
                }
                break;
            }
        }
    }
    if splits.is_empty() {
        return segment
            .trim()
            .is_empty()
            .then(Vec::new)
            .unwrap_or_else(|| vec![segment.trim().to_owned()]);
    }
    let mut parts = Vec::new();
    let mut start = 0;
    for (split_start, split_end) in splits {
        let piece = segment[start..split_start].trim();
        if !piece.is_empty() {
            parts.push(piece.to_owned());
        }
        start = split_end;
    }
    let piece = segment[start..].trim();
    if !piece.is_empty() {
        parts.push(piece.to_owned());
    }
    parts
}

fn starts_explicit_action(text: &str) -> bool {
    [
        "click", "press", "tap", "choose", "select", "activate", "type", "write", "input",
        "scroll", "wait",
    ]
    .iter()
    .any(|verb| text.starts_with(verb))
}

fn parse_explicit_segment(segment: &str) -> Option<ExplicitPlanStep> {
    let mut segment = segment.trim();
    for prefix in ["and then", "then", "and", "please", "now"] {
        if segment.len() > prefix.len() && segment[..prefix.len()].eq_ignore_ascii_case(prefix) {
            segment = segment[prefix.len()..].trim_start();
        }
    }
    if segment.is_empty() {
        return None;
    }
    let lower = segment.to_ascii_lowercase();
    if let Some(key) = parse_explicit_key(&lower) {
        return Some(ExplicitPlanStep::Key { key });
    }
    if ["type ", "write ", "input "]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        let text = extract_text_to_type(segment)?;
        return (!text.is_empty()).then_some(ExplicitPlanStep::Type { text });
    }
    if lower.starts_with("scroll") {
        return parse_explicit_scroll(&lower);
    }
    if lower.starts_with("wait") {
        return parse_explicit_wait(&lower);
    }
    for verb in ["click", "press", "tap", "choose", "select", "activate"] {
        if lower == verb || lower.starts_with(&format!("{verb} ")) {
            let mut target = segment[verb.len()..].trim().to_ascii_lowercase();
            for filler in ["the ", "a ", "an "] {
                if let Some(rest) = target.strip_prefix(filler) {
                    target = rest.to_owned();
                    break;
                }
            }
            for suffix in [" once", " please", " now"] {
                if let Some(rest) = target.strip_suffix(suffix) {
                    target = rest.trim().to_owned();
                }
            }
            if target.contains(" or ") {
                return None;
            }
            return (!target.is_empty()).then_some(ExplicitPlanStep::Click { target });
        }
    }
    None
}

pub fn parse_compiled_plan_lines(instruction: &str, output: &str) -> Option<Vec<ExplicitPlanStep>> {
    let instruction_lower = instruction.to_ascii_lowercase();
    let query_tokens = instruction_tokens(&instruction_lower)
        .into_iter()
        .filter(|token| {
            !is_click_verb(token)
                && !is_target_stopword(token)
                && !matches!(
                    token.as_str(),
                    "type" | "write" | "input" | "enter" | "press" | "into" | "it" | "once"
                )
        })
        .collect::<Vec<_>>();
    let mut steps = Vec::new();
    for piece in output
        .lines()
        .flat_map(|line| line.split(';'))
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if steps.len() >= 12 {
            return None;
        }
        let line = piece.trim_start_matches('-').trim_start_matches('*').trim();
        let line = if line.len() > 2
            && line.as_bytes()[0].is_ascii_digit()
            && line.as_bytes()[1] == b'.'
        {
            line[2..].trim()
        } else {
            line
        };
        let lower = line.to_ascii_lowercase();
        if let Some(target) = lower.strip_prefix("click ") {
            let target = target.trim();
            if target.is_empty() || target.len() > 80 || target.contains(" or ") {
                return None;
            }
            let target_tokens = instruction_tokens(target);
            let grounded = target_tokens.iter().any(|token| {
                token.len() >= 3 && query_tokens.iter().any(|candidate| candidate == token)
            });
            if !grounded {
                return None;
            }
            steps.push(ExplicitPlanStep::Click {
                target: target.to_owned(),
            });
        } else if let Some(text) = line.strip_prefix("type ") {
            let mut text = text.trim().to_owned();
            for (open, close) in [('"', '"'), ('\'', '\''), ('“', '”')] {
                if text.starts_with(open) && text.ends_with(close) && text.len() >= 2 {
                    text = text[open.len_utf8()..text.len() - close.len_utf8()].to_owned();
                    break;
                }
            }
            if text.is_empty()
                || text.len() > 500
                || !instruction_lower.contains(&text.to_ascii_lowercase())
            {
                return None;
            }
            steps.push(ExplicitPlanStep::Type { text });
        } else if let Some(key) = lower.strip_prefix("key ") {
            let key = match key.trim() {
                "enter" | "return" => "enter",
                "tab" => "tab",
                "escape" | "esc" => "escape",
                "space" | "spacebar" => "space",
                "backspace" | "delete" => "backspace",
                _ => return None,
            };
            if key == "enter"
                && !["enter", "return", "submit", "send", "confirm", "post"]
                    .iter()
                    .any(|needle| instruction_lower.contains(needle))
            {
                return None;
            }
            steps.push(ExplicitPlanStep::Key {
                key: key.to_owned(),
            });
        } else if let Some(direction) = lower.strip_prefix("scroll ") {
            if !instruction_lower.contains("scroll") {
                return None;
            }
            let (delta_x, delta_y) = match direction.trim() {
                "down" => (0.0, 1.0),
                "up" => (0.0, -1.0),
                "right" => (1.0, 0.0),
                "left" => (-1.0, 0.0),
                _ => return None,
            };
            steps.push(ExplicitPlanStep::Scroll { delta_x, delta_y });
        } else if let Some(wait) = lower.strip_prefix("wait ") {
            if !instruction_lower.contains("wait") {
                return None;
            }
            let digits = wait
                .trim()
                .strip_suffix("ms")
                .unwrap_or_else(|| wait.trim())
                .trim();
            let ms = digits.parse::<u64>().ok()?.clamp(1, 10_000);
            steps.push(ExplicitPlanStep::Wait { ms });
        } else {
            return None;
        }
    }
    (!steps.is_empty()).then_some(steps)
}

fn parse_natural_form_plan(instruction: &str) -> Option<Vec<ExplicitPlanStep>> {
    parse_fill_with_plan(instruction).or_else(|| parse_type_into_plan(instruction))
}

fn parse_fill_with_plan(instruction: &str) -> Option<Vec<ExplicitPlanStep>> {
    let lower = instruction.to_ascii_lowercase();
    let rest_lower = lower.strip_prefix("fill ")?;
    let rest = &instruction[5..];
    let with_pos = rest_lower.find(" with ")?;
    let target = clean_explicit_target(&rest[..with_pos])?;
    let after = &rest[with_pos + 6..];
    let (text, submit) = split_submit_tail(after)?;
    let mut steps = vec![
        ExplicitPlanStep::Click { target },
        ExplicitPlanStep::Type { text },
    ];
    if submit {
        steps.push(ExplicitPlanStep::Key {
            key: "enter".to_owned(),
        });
    }
    Some(steps)
}

fn parse_type_into_plan(instruction: &str) -> Option<Vec<ExplicitPlanStep>> {
    let lower = instruction.to_ascii_lowercase();
    for verb in ["enter", "type", "write", "input"] {
        let prefix = format!("{verb} ");
        let Some(body_lower) = lower.strip_prefix(&prefix) else {
            continue;
        };
        let body = &instruction[prefix.len()..];
        let (preposition, position) = [" into ", " in "]
            .iter()
            .filter_map(|preposition| {
                body_lower
                    .find(preposition)
                    .map(|position| (*preposition, position))
            })
            .min_by_key(|(_, position)| *position)?;
        let text = clean_typed_text(&body[..position])?;
        let after = &body[position + preposition.len()..];
        let (target_text, submit) = split_submit_tail(after)?;
        let target = clean_explicit_target(&target_text)?;
        let mut steps = vec![
            ExplicitPlanStep::Click { target },
            ExplicitPlanStep::Type { text },
        ];
        if submit {
            steps.push(ExplicitPlanStep::Key {
                key: "enter".to_owned(),
            });
        }
        return Some(steps);
    }
    None
}

fn split_submit_tail(text: &str) -> Option<(String, bool)> {
    let lower = text.to_ascii_lowercase();
    for delimiter in [
        " and then press enter",
        " and then press return",
        " and press enter",
        " and press return",
        " and hit enter",
        " and hit return",
        " then press enter",
        " then press return",
        " and then submit",
        " and submit",
        " then submit",
    ] {
        if let Some(position) = lower.find(delimiter) {
            let tail = lower[position + delimiter.len()..]
                .trim()
                .trim_end_matches(['.', ',', ';'])
                .trim();
            if matches!(tail, "" | "it" | "now" | "please" | "the form" | "form") {
                return Some((text[..position].trim().to_owned(), true));
            }
            return None;
        }
    }
    Some((
        text.trim()
            .trim_end_matches(['.', ',', ';'])
            .trim()
            .to_owned(),
        false,
    ))
}

fn clean_explicit_target(text: &str) -> Option<String> {
    let mut target = text
        .trim()
        .trim_end_matches(['.', ',', ';'])
        .trim()
        .to_ascii_lowercase();
    for filler in ["the ", "a ", "an "] {
        if let Some(rest) = target.strip_prefix(filler) {
            target = rest.to_owned();
            break;
        }
    }
    for suffix in [" once", " please", " now"] {
        if let Some(rest) = target.strip_suffix(suffix) {
            target = rest.trim().to_owned();
        }
    }
    if target.is_empty() || target.contains(" or ") {
        return None;
    }
    Some(target)
}

fn clean_typed_text(text: &str) -> Option<String> {
    let mut text = text.trim().to_owned();
    for (open, close) in [('"', '"'), ('\'', '\''), ('“', '”')] {
        if text.starts_with(open) && text.ends_with(close) && text.len() >= 2 {
            text = text[open.len_utf8()..text.len() - close.len_utf8()].to_owned();
            break;
        }
    }
    (!text.is_empty() && text.len() <= 500).then_some(text)
}

fn parse_explicit_key(lower: &str) -> Option<String> {
    let mut tokens = instruction_tokens(lower);
    if tokens.len() < 2
        || !matches!(
            tokens.first().map(String::as_str),
            Some("press" | "hit" | "tap")
        )
    {
        return None;
    }
    tokens.remove(0);
    while matches!(
        tokens.last().map(String::as_str),
        Some("key" | "once" | "please" | "now")
    ) {
        tokens.pop();
    }
    if tokens.len() != 1 {
        return None;
    }
    match tokens[0].as_str() {
        "enter" | "return" => Some("enter".to_owned()),
        "tab" => Some("tab".to_owned()),
        "escape" | "esc" => Some("escape".to_owned()),
        "space" | "spacebar" => Some("space".to_owned()),
        "backspace" | "delete" => Some("backspace".to_owned()),
        "up" => Some("up".to_owned()),
        "down" => Some("down".to_owned()),
        "left" => Some("left".to_owned()),
        "right" => Some("right".to_owned()),
        _ => None,
    }
}

fn parse_explicit_scroll(lower: &str) -> Option<ExplicitPlanStep> {
    let tokens = instruction_tokens(lower);
    if tokens.first().map(String::as_str) != Some("scroll") {
        return None;
    }
    let mut multiplier: f64 = 1.0;
    for token in tokens.iter().skip(1) {
        match token.as_str() {
            "twice" => multiplier = 2.0,
            "thrice" => multiplier = 3.0,
            "page" | "pages" => multiplier = multiplier.max(2.0),
            _ => {
                if let Ok(value) = token.parse::<f64>() {
                    multiplier = value.clamp(1.0, 10.0);
                }
            }
        }
    }
    let (mut delta_x, mut delta_y) = (0.0, 0.0);
    if tokens.iter().any(|token| token == "down") {
        delta_y = multiplier;
    } else if tokens.iter().any(|token| token == "up") {
        delta_y = -multiplier;
    } else if tokens.iter().any(|token| token == "right") {
        delta_x = multiplier;
    } else if tokens.iter().any(|token| token == "left") {
        delta_x = -multiplier;
    } else {
        return None;
    }
    Some(ExplicitPlanStep::Scroll { delta_x, delta_y })
}

fn parse_explicit_wait(lower: &str) -> Option<ExplicitPlanStep> {
    let tokens = instruction_tokens(lower);
    if tokens.first().map(String::as_str) != Some("wait") {
        return None;
    }
    let mut amount = None;
    for token in tokens.iter().skip(1) {
        if let Ok(value) = token.parse::<f64>() {
            amount = Some(value);
            break;
        }
        if matches!(token.as_str(), "a" | "an" | "one") {
            amount = Some(1.0);
            break;
        }
    }
    let seconds = tokens
        .iter()
        .any(|token| matches!(token.as_str(), "s" | "sec" | "secs" | "second" | "seconds"));
    let ms = if let Some(amount) = amount {
        if seconds {
            (amount * 1000.0).round() as u64
        } else {
            amount.round() as u64
        }
    } else {
        500
    };
    (ms > 0).then_some(ExplicitPlanStep::Wait { ms: ms.min(10_000) })
}

fn decision_relevance(
    instruction: &str,
    text_to_type: Option<&str>,
    element: &AccessibilityElement,
) -> f64 {
    let mut query = instruction.to_ascii_lowercase();
    if let Some(text) = text_to_type {
        query.push(' ');
        query.push_str(&text.to_ascii_lowercase());
    }
    let query_tokens = instruction_tokens(&query);
    let label = element
        .label
        .as_deref()
        .or(element.title.as_deref())
        .or(element.value.as_deref())
        .or(element.help.as_deref())
        .unwrap_or(&element.role);
    let searchable = format!("{} {}", element.role, label).to_ascii_lowercase();
    let searchable_tokens = instruction_tokens(&searchable);
    let mut score = 0.0;
    for token in &query_tokens {
        if is_click_verb(token) || is_target_stopword(token) || token == "type" || token == "write"
        {
            continue;
        }
        if searchable_tokens.iter().any(|candidate| candidate == token) {
            score += 1.0;
        }
    }
    if query_tokens
        .iter()
        .any(|token| is_role_word(token) && role_matches(&element.role, token))
    {
        score += 1.5;
    }
    if has_press_action(element) {
        score += 0.2;
    }
    score
}

pub fn build_decision_options(
    instruction: &str,
    elements: &[AccessibilityElement],
    include_eyes: bool,
) -> Vec<DecisionOption> {
    build_decision_options_with_controls(instruction, elements, include_eyes, true, true, true)
}

pub fn build_decision_options_with_controls(
    instruction: &str,
    elements: &[AccessibilityElement],
    include_eyes: bool,
    include_type: bool,
    include_done: bool,
    include_enter: bool,
) -> Vec<DecisionOption> {
    let text_to_type = extract_text_to_type(instruction);
    let mut ranked = elements
        .iter()
        .filter(|element| {
            element.enabled
                && is_actionable_role(&element.role)
                && (has_press_action(element)
                    || matches!(
                        element.role.as_str(),
                        "AXTextField" | "AXTextArea" | "AXComboBox"
                    ))
        })
        .map(|element| {
            let label = element
                .label
                .clone()
                .or_else(|| element.title.clone())
                .or_else(|| element.value.clone())
                .or_else(|| element.help.clone())
                .unwrap_or_else(|| element.role.clone());
            (
                decision_relevance(instruction, text_to_type.as_deref(), element),
                element.in_web_content,
                element.depth,
                element.element_index,
                element,
                label,
            )
        })
        .collect::<Vec<_>>();
    ranked.sort_by(
        |(score_a, web_a, depth_a, index_a, _, _), (score_b, web_b, depth_b, index_b, _, _)| {
            score_b
                .partial_cmp(score_a)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(web_b.cmp(web_a))
                .then(depth_b.cmp(depth_a))
                .then(index_a.cmp(index_b))
        },
    );
    let positive_count = ranked
        .iter()
        .filter(|(score, _, _, _, _, _)| *score > 0.0)
        .count();
    let candidate_count = if positive_count > 0 {
        positive_count.clamp(2, 6)
    } else {
        9.min(ranked.len())
    };
    let mut options = Vec::new();
    for (_, _, _, _, element, label) in ranked.into_iter().take(candidate_count) {
        let role = element
            .role
            .strip_prefix("AX")
            .unwrap_or(&element.role)
            .to_ascii_lowercase();
        let context = if element.in_web_content {
            "page "
        } else if element.role == "AXMenuBarItem" {
            "menu bar "
        } else if element
            .parent_index
            .and_then(|parent| {
                elements
                    .iter()
                    .find(|candidate| candidate.element_index == parent)
            })
            .is_some_and(|parent| parent.role == "AXToolbar")
        {
            "toolbar "
        } else {
            ""
        };
        let text = if matches!(
            element.role.as_str(),
            "AXTextField" | "AXTextArea" | "AXComboBox"
        ) {
            format!("{context}{role} '{label}'")
        } else {
            format!("{context}{role} '{label}'")
        };
        options.push(DecisionOption {
            value: format!("e{}", element.element_index),
            text,
            kind: DecisionOptionKind::Element,
            element_index: Some(element.element_index),
            element_token: Some(element.element_token.clone()),
            element_label: Some(label),
        });
    }
    if include_type {
        if let Some(text) = text_to_type {
            options.push(DecisionOption::simple(
                "type",
                &format!("type '{text}'"),
                DecisionOptionKind::TypeText,
            ));
        }
    }
    if include_eyes {
        options.push(DecisionOption::simple(
            "eyes",
            "click what the vision grounding model points to for the goal",
            DecisionOptionKind::Eyes,
        ));
    }
    if include_enter {
        options.push(DecisionOption::simple(
            "enter",
            "press enter",
            DecisionOptionKind::Enter,
        ));
    }
    options.extend([
        DecisionOption::simple("scroll_down", "scroll down", DecisionOptionKind::ScrollDown),
        DecisionOption::simple("scroll_up", "scroll up", DecisionOptionKind::ScrollUp),
        DecisionOption::simple(
            "wait",
            "wait for the screen to update",
            DecisionOptionKind::Wait,
        ),
    ]);
    if include_done {
        options.push(DecisionOption::simple(
            "done",
            "the goal is complete",
            DecisionOptionKind::Done,
        ));
    }
    options.push(DecisionOption::simple(
        "unknown",
        "the state does not contain enough information to decide",
        DecisionOptionKind::Unknown,
    ));
    options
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
                let text_words = normalized_text.split_whitespace().count();
                let candidate_words = normalized_candidate.split_whitespace().count();
                let extra_words = text_words.saturating_sub(candidate_words) as i32;
                let mut score = if normalized_text == normalized_candidate {
                    150 + candidate.priority
                } else if contains_word_sequence(&normalized_text, &normalized_candidate) {
                    85 + candidate.priority - 20 * extra_words
                } else if normalized_candidate
                    .split_whitespace()
                    .all(|word| contains_word_sequence(&normalized_text, word))
                {
                    65 + candidate.priority - 15 * extra_words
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
    if best.as_ref().map_or(true, |current| current.score < 180) {
        // Generic instructions such as "click the text field" often have no
        // useful label at all. Match the requested accessibility role directly,
        // preferring web-page content over browser/menu chrome when the role
        // itself is otherwise ambiguous.
        for element in elements {
            if !element.enabled || !is_actionable_role(&element.role) {
                continue;
            }
            if !instruction_tokens
                .iter()
                .any(|token| is_role_word(token) && role_matches(&element.role, token))
            {
                continue;
            }
            let mut score = 150;
            if has_press_action(element) {
                score += 10;
            }
            if element
                .frame
                .is_some_and(|frame| frame.width > 1.0 && frame.height > 1.0)
            {
                score += 5;
            }
            if element.in_web_content {
                score += 35;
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
                score,
                candidate: element.role.clone(),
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
    }
    let best = best?;
    (best.score >= 180 && !ambiguous).then_some(best)
}

fn push_semantic_candidate(candidates: &mut Vec<SemanticCandidate>, text: &str, priority: i32) {
    let cleaned = text
        .trim_matches(|ch: char| {
            !ch.is_alphanumeric() && !ch.is_whitespace() && ch != '-' && ch != '_'
        })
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
        || (word == "button"
            && matches!(
                role,
                "button" | "radiobutton" | "popupbutton" | "menubaritem"
            ))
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
    Click {
        x: f64,
        y: f64,
    },
    ElementPress {
        element_token: String,
        label: String,
        ui_tree_revision: u64,
        #[serde(default)]
        center_x: Option<f64>,
        #[serde(default)]
        center_y: Option<f64>,
    },
    Type {
        text: String,
    },
    Key {
        key: String,
    },
    Scroll {
        delta_x: f64,
        delta_y: f64,
    },
    Wait {
        ms: u64,
    },
    Done {
        reason: Option<String>,
    },
    Infeasible {
        reason: Option<String>,
    },
    Noop {
        reason: Option<String>,
    },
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

pub fn extract_tool_call_json(text: &str) -> Option<&str> {
    let start = text.find("<tool_call>")? + "<tool_call>".len();
    let end = text[start..]
        .find("</tool_call>")
        .map(|offset| start + offset)
        .unwrap_or(text.len());
    extract_json_object(&text[start..end])
}

fn coordinate_pair(value: &Value, key: &str) -> Option<(f64, f64)> {
    let pair = value.get(key)?.as_array()?;
    Some((pair.first()?.as_f64()?, pair.get(1)?.as_f64()?))
}

pub fn canonical_action_value(value: &Value) -> Option<Value> {
    let action_type = value.get("action_type")?.as_str()?.to_ascii_lowercase();
    match action_type.as_str() {
        "click" | "tap" => {
            let (x, y) = coordinate_pair(value, "coordinate")?;
            Some(json!({"action":"click","x":x,"y":y}))
        }
        "input_text" => Some(json!({
            "action":"type",
            "text":value.get("text")?.as_str()?
        })),
        "keyboard_enter" => Some(json!({"action":"key","key":"enter"})),
        "scroll" => {
            let direction = value.get("direction")?.as_str()?.to_ascii_lowercase();
            let (delta_x, delta_y) = match direction.as_str() {
                "down" => (0.0, 1.0),
                "up" => (0.0, -1.0),
                "right" => (1.0, 0.0),
                "left" => (-1.0, 0.0),
                _ => return None,
            };
            Some(json!({"action":"scroll","delta_x":delta_x,"delta_y":delta_y}))
        }
        "wait" => Some(json!({"action":"wait","ms":500})),
        "answer" => Some(json!({
            "action":"done",
            "reason":value.get("text")?.as_str()?
        })),
        "status" => {
            let status = value.get("goal_status")?.as_str()?.to_ascii_lowercase();
            let action = match status.as_str() {
                "complete" => "done",
                "infeasible" => "infeasible",
                _ => return None,
            };
            Some(json!({
                "action":action,
                "reason":format!("planner status: {status}")
            }))
        }
        _ => None,
    }
}

pub fn parse_planned_action(text: &str) -> Result<PlannedAction, PlannerParseError> {
    let json = extract_tool_call_json(text)
        .or_else(|| extract_json_object(text))
        .ok_or(PlannerParseError::MissingJson)?;
    let value: Value = serde_json::from_str(json)?;
    let value = if value.get("action_type").is_some() {
        canonical_action_value(&value).ok_or_else(|| {
            PlannerParseError::UnsupportedAction(
                value
                    .get("action_type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
            )
        })?
    } else {
        value
    };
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
        "infeasible" | "impossible" | "failed" => Ok(PlannedAction::Infeasible {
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
            parent_index: None,
            in_web_content: false,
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
        assert!(is_single_click_instruction(
            "Click the red TARGET button once."
        ));
        assert!(is_single_click_instruction("Click the Save button."));
        assert!(is_single_click_instruction("Click the red button once."));
        assert!(!is_single_click_instruction(
            "Click Save, then type the filename"
        ));
        assert!(!is_single_click_instruction(
            "Click Save and close the dialog"
        ));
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
    fn semantic_role_match_prefers_web_content_over_toolbar_chrome() {
        let mut page_field = ax_element(4, "AXTextField", "type here");
        page_field.in_web_content = true;
        let toolbar_field = ax_element(12, "AXTextField", "smart search field");
        let found = find_semantic_click_match(
            "Click the text field, type hello world, and press enter.",
            &[toolbar_field, page_field],
        )
        .expect("web text field should win the generic role match");
        assert_eq!(found.element_index, 4);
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
    fn semantic_match_rejects_long_metadata_label_containing_target() {
        let tab = ax_element(
            19,
            "AXRadioButton",
            "rt-cua-target-259-hidden-1797483338113",
        );
        assert!(find_semantic_click_match("Click the red TARGET button once.", &[tab]).is_none());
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
    fn parses_sico_tool_call_click() {
        let action = parse_planned_action(
            r#"<summary>Click the target.</summary>
<tool_call>{"action_type":"click","coordinate":[500,250]}</tool_call>"#,
        )
        .unwrap();
        assert_eq!(action, PlannedAction::Click { x: 0.5, y: 0.25 });
    }

    #[test]
    fn parses_sico_action_types() {
        let typed = parse_planned_action(
            r#"<tool_call>{"action_type":"input_text","text":"hello"}</tool_call>"#,
        )
        .unwrap();
        assert_eq!(
            typed,
            PlannedAction::Type {
                text: "hello".into()
            }
        );
        let scroll = parse_planned_action(
            r#"<tool_call>{"action_type":"scroll","direction":"down"}</tool_call>"#,
        )
        .unwrap();
        assert_eq!(
            scroll,
            PlannedAction::Scroll {
                delta_x: 0.0,
                delta_y: 1.0
            }
        );
        let done = parse_planned_action(
            r#"<tool_call>{"action_type":"status","goal_status":"complete"}</tool_call>"#,
        )
        .unwrap();
        assert!(matches!(done, PlannedAction::Done { .. }));
        let infeasible = parse_planned_action(
            r#"<tool_call>{"action_type":"status","goal_status":"infeasible"}</tool_call>"#,
        )
        .unwrap();
        assert!(matches!(infeasible, PlannedAction::Infeasible { .. }));
    }

    #[test]
    fn extracts_text_to_type_from_quotes_and_plain_instructions() {
        assert_eq!(
            extract_text_to_type("Type \"Hello World\" into the field"),
            Some("Hello World".to_owned())
        );
        assert_eq!(
            extract_text_to_type("Click the field, type hello world, and press enter"),
            Some("hello world".to_owned())
        );
        assert_eq!(extract_text_to_type("Click the button"), None);
        assert!(instruction_requests_enter(
            "Click the field, type hello world, and press enter"
        ));
        assert!(!instruction_requests_enter("Click the button"));
    }

    #[test]
    fn explicit_plan_parses_natural_fill_and_type_into_forms() {
        let fill = parse_explicit_plan("Fill the text field with hello world and submit it.")
            .expect("fill form should parse");
        assert_eq!(
            fill,
            vec![
                ExplicitPlanStep::Click {
                    target: "text field".to_owned(),
                },
                ExplicitPlanStep::Type {
                    text: "hello world".to_owned(),
                },
                ExplicitPlanStep::Key {
                    key: "enter".to_owned(),
                },
            ]
        );
        let typed = parse_explicit_plan("Type hello world into the text field and press enter.")
            .expect("type-into form should parse");
        assert_eq!(typed.len(), 3);
        let search = parse_explicit_plan("Enter oranges in the search box.")
            .expect("enter-text form should parse");
        assert_eq!(search.len(), 2);
    }

    #[test]
    fn compiled_plan_lines_are_strictly_grounded() {
        let plan = parse_compiled_plan_lines(
            "Fill the text field with hello world and submit it.",
            "click text field\ntype hello world\nkey enter\n",
        )
        .expect("grounded compiler output should parse");
        assert_eq!(plan.len(), 3);
        assert!(parse_compiled_plan_lines(
            "Click the red TARGET button once.",
            "click red TARGET button\ntype Click\nkey enter\n",
        )
        .is_none());
        assert!(parse_compiled_plan_lines(
            "Fill the text field with hello world and submit it.",
            "click #text-input\ntype hello world\nkey enter\n",
        )
        .is_none());
        assert!(parse_compiled_plan_lines(
            "Scroll down twice then click the save button.",
            "scroll down\nscroll down\nclick save button\n",
        )
        .is_some());
    }

    #[test]
    fn explicit_plan_parses_click_type_enter_sequence() {
        let plan = parse_explicit_plan("Click the text field, type hello world, and press enter.")
            .expect("explicit sequence should parse");
        assert_eq!(
            plan,
            vec![
                ExplicitPlanStep::Click {
                    target: "text field".to_owned(),
                },
                ExplicitPlanStep::Type {
                    text: "hello world".to_owned(),
                },
                ExplicitPlanStep::Key {
                    key: "enter".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn explicit_plan_preserves_conjunctions_inside_quoted_text() {
        let plan = parse_explicit_plan(
            "Click the text field, type \"save and close\", and then press return.",
        )
        .expect("quoted explicit sequence should parse");
        assert_eq!(
            plan[1],
            ExplicitPlanStep::Type {
                text: "save and close".to_owned(),
            }
        );
        assert_eq!(
            plan[2],
            ExplicitPlanStep::Key {
                key: "enter".to_owned(),
            }
        );
    }

    #[test]
    fn explicit_plan_parses_scroll_and_wait_steps() {
        let plan = parse_explicit_plan("Scroll down twice, wait 250 ms, then press tab.")
            .expect("scroll/wait sequence should parse");
        assert_eq!(
            plan,
            vec![
                ExplicitPlanStep::Scroll {
                    delta_x: 0.0,
                    delta_y: 2.0,
                },
                ExplicitPlanStep::Wait { ms: 250 },
                ExplicitPlanStep::Key {
                    key: "tab".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn explicit_plan_rejects_conditional_or_ambiguous_instructions() {
        assert!(parse_explicit_plan("Scroll down until you see the save button.").is_none());
        assert!(parse_explicit_plan("Click the save or close button.").is_none());
        assert!(parse_explicit_plan("Should I click save?").is_none());
    }

    #[test]
    fn decision_options_include_ranked_elements_and_control_actions() {
        let elements = vec![
            AccessibilityElement {
                element_index: 4,
                element_token: "token-target".into(),
                role: "AXButton".into(),
                label: Some("TARGET".into()),
                title: None,
                value: None,
                help: None,
                enabled: true,
                frame: None,
                actions: vec!["AXPress".into()],
                depth: 4,
                parent_index: None,
                in_web_content: false,
            },
            AccessibilityElement {
                element_index: 12,
                element_token: "token-field".into(),
                role: "AXTextField".into(),
                label: Some("smart search field".into()),
                title: None,
                value: None,
                help: None,
                enabled: true,
                frame: None,
                actions: vec!["AXConfirm".into()],
                depth: 2,
                parent_index: None,
                in_web_content: false,
            },
        ];
        let options = build_decision_options("Click the TARGET button once.", &elements, true);
        assert_eq!(options[0].value, "e4");
        assert!(options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::Eyes));
        assert!(options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::Done));
        assert!(options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::Unknown));
    }

    #[test]
    fn decision_controls_can_hide_type_and_done_until_unlocked() {
        let elements = vec![AccessibilityElement {
            element_index: 4,
            element_token: "token-field".into(),
            role: "AXTextField".into(),
            label: Some("type here".into()),
            title: None,
            value: None,
            help: None,
            enabled: true,
            frame: None,
            actions: vec!["AXPress".into()],
            depth: 4,
            parent_index: None,
            in_web_content: false,
        }];
        let options = build_decision_options_with_controls(
            "Click the field, type hello world, and press enter",
            &elements,
            true,
            false,
            false,
            false,
        );
        assert!(!options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::TypeText));
        assert!(!options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::Done));
        assert!(!options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::Enter));
        assert!(options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::Element));
        assert!(options
            .iter()
            .any(|option| option.kind == DecisionOptionKind::Unknown));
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

    #[test]
    fn largest_change_region_prefers_solid_control_over_noise() {
        use std::time::Instant;
        let geometry = CaptureGeometry {
            output_width: 64,
            output_height: 64,
            native_width: 64.0,
            native_height: 64.0,
        };
        let make = |bytes: Vec<u8>| FramePacket {
            sequence: 1,
            captured_at: Instant::now(),
            received_at: Instant::now(),
            width: 64,
            height: 64,
            geometry,
            digest: 0,
            bgra: std::sync::Arc::new(bytes),
        };
        let before = make(vec![20; 64 * 64 * 4]);
        let mut changed = vec![20; 64 * 64 * 4];
        for y in 30..46 {
            for x in 8..40 {
                let index = (y * 64 + x) * 4;
                changed[index] = 200;
                changed[index + 1] = 10;
                changed[index + 2] = 10;
            }
        }
        changed[4] = 240;
        let after = make(changed);
        let region = largest_frame_change_region(&before, &after, 8, 24)
            .expect("solid control should produce a change region");
        assert!(region.rect.x <= 8);
        assert!(region.rect.y <= 30);
        assert!(region.rect.x + region.rect.width >= 40);
        assert!(region.rect.y + region.rect.height >= 46);
        assert!(region.rect.width >= 24);
        assert!(region.density > 0.5);
    }

    fn synthetic_frame(width: u32, height: u32, paint: &[(u32, u32, u32, u32)]) -> FramePacket {
        let mut bgra = vec![240, 240, 240, 255].repeat((width * height) as usize);
        for &(x, y, w, h) in paint {
            for py in y..(y + h).min(height) {
                for px in x..(x + w).min(width) {
                    let index = ((py * width + px) * 4) as usize;
                    bgra[index..index + 4].copy_from_slice(&[20, 20, 220, 255]);
                }
            }
        }
        FramePacket {
            sequence: 1,
            captured_at: std::time::Instant::now(),
            received_at: std::time::Instant::now(),
            width,
            height,
            geometry: CaptureGeometry {
                output_width: width,
                output_height: height,
                native_width: f64::from(width),
                native_height: f64::from(height),
            },
            digest: frame_digest(&bgra),
            bgra: std::sync::Arc::new(bgra),
        }
    }

    #[test]
    fn material_change_ignores_thin_caret_blinks() {
        let before = synthetic_frame(128, 96, &[]);
        let mut after = synthetic_frame(128, 96, &[(40, 30, 2, 36)]);
        after.sequence = 2;
        assert!(!material_frame_change(&before, &after));
    }

    #[test]
    fn material_change_detects_compact_control_changes() {
        let before = synthetic_frame(128, 96, &[]);
        let mut after = synthetic_frame(128, 96, &[(40, 30, 24, 18)]);
        after.sequence = 2;
        assert!(material_frame_change(&before, &after));
    }
}
