// SPDX-License-Identifier: MIT

//! Deterministic local-first voice reflex router.
//! Handles instant control utterances in <1 ms without calling Qwen4.

use rt_core::ActionSpeed;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReflexCommand {
    Stop,
    SetSpeed(ActionSpeed),
    EnterAutoMode,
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
        "auto mode" | "automatic mode" => Some(ReflexCommand::EnterAutoMode),
        "guide mode" | "just guide me" | "show me instead" => Some(ReflexCommand::EnterGuideMode),
        "act mode" | "take over" | "control computer" => Some(ReflexCommand::EnterActMode),
        "clear overlay" | "clear drawings" | "clear screen" | "hide overlay" | "clear annotations" => {
            Some(ReflexCommand::ClearOverlay)
        }
        _ => None,
    }
}

/// Automatically infers whether a natural-language user utterance asks for
/// non-destructive **Guide Mode** on-screen annotations (circle, highlight,
/// show where something is, explain without clicking) versus direct **Act Mode**
/// desktop execution — so users never have to click an Act/Guide toggle.
pub fn infer_guide_intent(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const GUIDE_PREFIXES: &[&str] = &[
        "show me ",
        "where is ",
        "where's ",
        "wheres ",
        "point to ",
        "point out ",
        "point at ",
        "circle ",
        "highlight ",
        "annotate ",
        "walk me through ",
        "teach me ",
        "guide me ",
        "explain where ",
        "label ",
        "outline ",
        "draw a ",
        "draw an ",
        "just show ",
        "only show ",
    ];
    if GUIDE_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    const GUIDE_PHRASES: &[&str] = &[
        "in guide mode",
        "without clicking",
        "don't click",
        "dont click",
        "do not click",
        "just guide",
        "circle the ",
        "highlight the ",
        "point out the ",
        "show me where",
    ];
    GUIDE_PHRASES.iter().any(|p| lower.contains(p))
}

/// Filters common ambient-noise / mic-blip ASR hallucinations (single filler
/// words, cough/sigh transcriptions, stray greetings) so background sounds
/// never pollute the planner context or trigger unwanted desktop actions.
/// Explicit reflex commands (`stop`, `cancel`, `pause`, etc.) are NEVER filtered.
pub fn is_ambient_noise_transcript(text: &str) -> bool {
    if route_reflex(text).is_some() {
        return false;
    }
    let cleaned: String = text
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '\'')
        .collect();
    let norm = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if norm.len() < 3 {
        return true;
    }
    const NOISE_FILLERS: &[&str] = &[
        "oh",
        "uh",
        "um",
        "uhh",
        "umm",
        "ah",
        "ahh",
        "hm",
        "hmm",
        "mm",
        "mmm",
        "mm hmm",
        "mmhmm",
        "mhm",
        "yeah",
        "yep",
        "yup",
        "yes",
        "no",
        "nah",
        "nope",
        "ok",
        "okay",
        "so",
        "well",
        "hey",
        "hi",
        "hello",
        "hallo",
        "allo",
        "du",
        "huh",
        "what",
        "bye",
        "thanks",
        "thank you",
        "sorry",
        "i'm sorry",
        "im sorry",
        "you",
        "the",
        "and",
        "but",
    ];
    NOISE_FILLERS.contains(&norm.as_str())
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
        assert_eq!(
            route_reflex("auto mode"),
            Some(ReflexCommand::EnterAutoMode)
        );
        assert_eq!(route_reflex("open safari and check flights"), None);
    }

    #[test]
    fn auto_guide_intent_distinguishes_showing_from_acting() {
        assert!(infer_guide_intent("Show me where the export button is"));
        assert!(infer_guide_intent("Circle the Save button without clicking"));
        assert!(infer_guide_intent("Where is settings?"));
        assert!(infer_guide_intent("Walk me through turning on dark mode"));
        assert!(infer_guide_intent("Highlight the search bar"));
        assert!(!infer_guide_intent("Click the Save button"));
        assert!(!infer_guide_intent("Open Chrome and go to github.com"));
        assert!(!infer_guide_intent("Type hello world and press enter"));
    }

    #[test]
    fn ambient_noise_filter_blocks_fillers_but_allows_commands_and_reflexes() {
        assert!(is_ambient_noise_transcript("Oh."));
        assert!(is_ambient_noise_transcript("Mm-hmm"));
        assert!(is_ambient_noise_transcript("Yeah."));
        assert!(is_ambient_noise_transcript("So."));
        assert!(is_ambient_noise_transcript("Thank you."));
        assert!(is_ambient_noise_transcript("Hallo?"));
        assert!(!is_ambient_noise_transcript("Stop"));
        assert!(!is_ambient_noise_transcript("Open Chrome."));
        assert!(!is_ambient_noise_transcript("Can you open Chrome?"));
        assert!(!is_ambient_noise_transcript("Scroll down"));
    }
}
