// SPDX-License-Identifier: MIT

//! Deterministic local-first voice reflex router.
//! Handles instant control utterances in <1 ms without calling Qwen4.

use rt_core::ActionSpeed;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReflexCommand {
    Stop,
    SetSpeed(ActionSpeed),
    EnterGuideMode,
    EnterActMode,
    ClearOverlay,
}

pub fn route_reflex(transcript: &str) -> Option<ReflexCommand> {
    let normalized = transcript
        .trim()
        .to_ascii_lowercase()
        .trim_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
        .to_owned();

    match normalized.as_str() {
        "stop" | "halt" | "cancel" | "abort" | "freeze" | "pause" | "wait stop" => {
            Some(ReflexCommand::Stop)
        }
        "slow down" | "deliberate" | "go slow" | "speed slow" => {
            Some(ReflexCommand::SetSpeed(ActionSpeed::Deliberate))
        }
        "balanced" | "normal speed" | "speed normal" => {
            Some(ReflexCommand::SetSpeed(ActionSpeed::Balanced))
        }
        "go fast" | "faster" | "fast mode" | "speed fast" => {
            Some(ReflexCommand::SetSpeed(ActionSpeed::Fast))
        }
        "guide mode" | "just guide me" | "show me instead" => Some(ReflexCommand::EnterGuideMode),
        "act mode" | "take over" | "control computer" => Some(ReflexCommand::EnterActMode),
        "clear overlay" | "clear drawings" | "clear screen" | "hide overlay" => {
            Some(ReflexCommand::ClearOverlay)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflex_routes_stop_and_mode_switches() {
        assert_eq!(route_reflex("Stop!"), Some(ReflexCommand::Stop));
        assert_eq!(
            route_reflex("  go fast. "),
            Some(ReflexCommand::SetSpeed(ActionSpeed::Fast))
        );
        assert_eq!(
            route_reflex("guide mode"),
            Some(ReflexCommand::EnterGuideMode)
        );
        assert_eq!(route_reflex("open safari and check flights"), None);
    }
}
