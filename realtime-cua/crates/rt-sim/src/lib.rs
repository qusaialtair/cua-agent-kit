// SPDX-License-Identifier: MIT

//! Full end-to-end Open Skydive simulation harness for Linux (and CI).
//!
//! Renders a real in-memory BGRA virtual desktop with interactive widgets and
//! software-rasterized `OverlayScene` annotations, exposes a `DesktopInput`
//! implementation backed by `HeldInputLedger`, and provides local HTTP mock
//! servers for Qwen4-35B-A3B SSE streaming, Cohere Transcribe 2 Nano ASR, and
//! Kyutai Pocket TTS streaming so the complete Brain <-> Body loop executes
//! over real WebSockets and HTTP without requiring macOS/Windows or a GPU.

pub mod desktop;
pub mod harness;
pub mod mock_qwen;
pub mod mock_voice;

pub use desktop::{VirtualDesktop, VirtualDesktopInput, VirtualOverlaySink, Widget, WidgetKind};
pub use harness::{run_all_scenarios, ScenarioReport};
pub use mock_qwen::{MockQwenServer, RecordedQwenRequest, ScriptedAction};
pub use mock_voice::{MockAsrServer, MockTtsServer};
