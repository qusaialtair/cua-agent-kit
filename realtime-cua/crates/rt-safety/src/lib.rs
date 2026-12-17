// SPDX-License-Identifier: MIT

use rt_core::{PlannedAction, WindowTarget};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum SafetyDecision {
    Allow,
    Confirm { reason: String },
    Deny { reason: String },
}

impl SafetyDecision {
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Tier 1 is deterministic and intentionally conservative. It is not a model
/// and must stay fast enough to run for every partial action update.
pub fn tier1_decision(action: &PlannedAction, target: &WindowTarget) -> SafetyDecision {
    match action {
        PlannedAction::Done { .. }
        | PlannedAction::Infeasible { .. }
        | PlannedAction::Noop { .. }
        | PlannedAction::Wait { .. } => SafetyDecision::Allow,
        PlannedAction::Type { text } => classify_text(text, target),
        PlannedAction::Key { key } => {
            let key = key.to_ascii_lowercase();
            if key == "delete" || key == "backspace" {
                SafetyDecision::Confirm {
                    reason: "delete/backspace can destroy existing text".to_owned(),
                }
            } else {
                SafetyDecision::Allow
            }
        }
        PlannedAction::Click { .. } | PlannedAction::Scroll { .. } => {
            classify_pointer_action(None, target)
        }
        PlannedAction::ElementPress { label, .. } => {
            classify_pointer_action(Some(label), target)
        }
    }
}

fn classify_pointer_action(label: Option<&str>, target: &WindowTarget) -> SafetyDecision {
    let app = target.app_name.to_ascii_lowercase();
    let title = target.title.to_ascii_lowercase();
    if app.contains("bank") || title.contains("bank") || title.contains("checkout") {
        return SafetyDecision::Confirm {
            reason: "target appears to involve banking or payment".to_owned(),
        };
    }
    if let Some(label) = label {
        let label = label.to_ascii_lowercase();
        for needle in [
            "send",
            "delete",
            "purchase",
            "pay",
            "buy",
            "transfer",
            "erase",
            "format",
            "publish",
        ] {
            if label.split_whitespace().any(|word| word == needle) {
                return SafetyDecision::Confirm {
                    reason: format!("semantic target `{label}` can commit or destroy data"),
                };
            }
        }
    }
    SafetyDecision::Allow
}

fn classify_text(text: &str, target: &WindowTarget) -> SafetyDecision {
    let lower = text.to_ascii_lowercase();
    let destructive = [
        "rm -rf",
        "sudo rm",
        "mkfs",
        "format disk",
        "delete all",
        "drop table",
    ];
    if destructive.iter().any(|needle| lower.contains(needle)) {
        return SafetyDecision::Deny {
            reason: "typed text contains a destructive command".to_owned(),
        };
    }

    let credential_context = target.title.to_ascii_lowercase().contains("password")
        || target.title.to_ascii_lowercase().contains("sign in")
        || target.title.to_ascii_lowercase().contains("login");
    if credential_context {
        return SafetyDecision::Confirm {
            reason: "target appears to be a credential or sign-in field".to_owned(),
        };
    }

    if lower.contains("password") || lower.contains("api_key") || lower.contains("secret") {
        return SafetyDecision::Confirm {
            reason: "typed text may contain a credential or secret".to_owned(),
        };
    }

    SafetyDecision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;
    use rt_core::WindowBounds;

    fn target() -> WindowTarget {
        WindowTarget {
            pid: 1,
            window_id: 1,
            app_name: "Editor".into(),
            title: "notes".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            z_index: None,
            is_on_screen: true,
            on_current_space: Some(true),
        }
    }

    #[test]
    fn destructive_typed_command_is_denied() {
        let action = PlannedAction::Type {
            text: "rm -rf /".into(),
        };
        assert!(matches!(
            tier1_decision(&action, &target()),
            SafetyDecision::Deny { .. }
        ));
    }

    #[test]
    fn ordinary_click_is_allowed() {
        let action = PlannedAction::Click { x: 0.5, y: 0.5 };
        assert!(tier1_decision(&action, &target()).is_allow());
    }

    #[test]
    fn destructive_semantic_press_requires_confirmation() {
        let action = PlannedAction::ElementPress {
            element_token: "s00000001:1".into(),
            label: "Delete".into(),
            ui_tree_revision: 1,
            center_x: None,
            center_y: None,
        };
        assert!(matches!(
            tier1_decision(&action, &target()),
            SafetyDecision::Confirm { .. }
        ));
    }
}
