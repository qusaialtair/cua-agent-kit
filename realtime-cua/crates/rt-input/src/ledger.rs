// SPDX-License-Identifier: MIT

use rt_core::{Modifier, MouseButton};
use std::collections::HashSet;
use std::sync::Mutex;

/// Snapshot of synthetic keys, modifiers, and mouse buttons currently held down
/// by the agent so an abort or disconnect can release every one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldState {
    pub keys: HashSet<String>,
    pub modifiers: HashSet<Modifier>,
    pub buttons: HashSet<MouseButton>,
}

impl HeldState {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.modifiers.is_empty() && self.buttons.is_empty()
    }
}

/// Thread-safe ledger tracking every synthetic down-event emitted by the input
/// backend. Every abort path (`DoubleEscape`, `HudStop`, physical takeover,
/// disconnect, or drop) must drain this ledger and emit matching up-events.
#[derive(Debug, Default)]
pub struct HeldInputLedger {
    state: Mutex<HeldState>,
}

impl HeldInputLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_key_down(&self, key: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.keys.insert(key.to_ascii_lowercase());
    }

    pub fn record_key_up(&self, key: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.keys.remove(&key.to_ascii_lowercase());
    }

    pub fn record_modifier_down(&self, modifier: Modifier) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.modifiers.insert(modifier);
    }

    pub fn record_modifier_up(&self, modifier: Modifier) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.modifiers.remove(&modifier);
    }

    pub fn record_button_down(&self, button: MouseButton) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.buttons.insert(button);
    }

    pub fn record_button_up(&self, button: MouseButton) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.buttons.remove(&button);
    }

    pub fn snapshot_modifiers(&self) -> Vec<Modifier> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut mods: Vec<Modifier> = guard.modifiers.iter().copied().collect();
        mods.sort_by_key(|m| match m {
            Modifier::Control => 0,
            Modifier::Alt => 1,
            Modifier::Shift => 2,
            Modifier::Meta => 3,
        });
        mods
    }

    pub fn drain_all(&self) -> HeldState {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_tracks_and_drains_modifiers_keys_and_buttons() {
        let ledger = HeldInputLedger::new();
        ledger.record_modifier_down(Modifier::Meta);
        ledger.record_modifier_down(Modifier::Shift);
        ledger.record_key_down("P");
        ledger.record_button_down(MouseButton::Left);

        assert_eq!(
            ledger.snapshot_modifiers(),
            vec![Modifier::Shift, Modifier::Meta]
        );

        ledger.record_key_up("p");
        ledger.record_modifier_up(Modifier::Shift);
        assert_eq!(ledger.snapshot_modifiers(), vec![Modifier::Meta]);

        let drained = ledger.drain_all();
        assert!(drained.keys.is_empty());
        assert!(drained.modifiers.contains(&Modifier::Meta));
        assert!(drained.buttons.contains(&MouseButton::Left));
        assert!(ledger.drain_all().is_empty());
    }
}
