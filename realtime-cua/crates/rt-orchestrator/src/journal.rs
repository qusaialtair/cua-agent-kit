// SPDX-License-Identifier: MIT

//! Pre-dispatch write-ahead action journal (inspired by NVIDIA NOCA's
//! "reconciliation instead of replay" safeguard).
//!
//! Records every mutating command right *before* dispatch into a bounded
//! in-memory ring (zero disk I/O on the hot path). If the WebSocket link drops
//! or a command times out mid-flight, `reconcile_on_disconnect()` marks those
//! entries `UncertainDisconnect` and returns them so the brain inspects the
//! live screen state instead of blindly replaying a click or form submit.

use std::collections::VecDeque;
use std::sync::Mutex;

const MAX_JOURNAL_ENTRIES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalStatus {
    Pending,
    Committed,
    Aborted,
    UncertainDisconnect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalEntry {
    pub batch_seq: u64,
    pub command_id: String,
    pub command_digest: u64,
    pub observation_epoch: u64,
    pub status: JournalStatus,
}

#[derive(Debug, Default)]
pub struct ActionJournal {
    entries: Mutex<VecDeque<JournalEntry>>,
}

impl ActionJournal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Logs a command immediately *before* OS input or tool dispatch.
    pub fn record_pending(
        &self,
        batch_seq: u64,
        command_id: impl Into<String>,
        command_digest: u64,
        observation_epoch: u64,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.push_back(JournalEntry {
            batch_seq,
            command_id: command_id.into(),
            command_digest,
            observation_epoch,
            status: JournalStatus::Pending,
        });
        while entries.len() > MAX_JOURNAL_ENTRIES {
            entries.pop_front();
        }
    }

    /// Marks an in-flight entry as cleanly committed after dispatch returns.
    pub fn mark_committed(&self, batch_seq: u64, command_id: &str) {
        self.update_status(batch_seq, command_id, JournalStatus::Committed);
    }

    /// Marks an entry as aborted before or during dispatch.
    pub fn mark_aborted(&self, batch_seq: u64, command_id: &str) {
        self.update_status(batch_seq, command_id, JournalStatus::Aborted);
    }

    fn update_status(&self, batch_seq: u64, command_id: &str, status: JournalStatus) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries
            .iter_mut()
            .rev()
            .find(|e| e.batch_seq == batch_seq && e.command_id == command_id)
        {
            entry.status = status;
        }
    }

    /// Transitions any still-`Pending` entries to `UncertainDisconnect` and
    /// returns them so the caller can force a fresh screen observation and
    /// reconcile state rather than replaying potentially committed side effects.
    pub fn reconcile_on_disconnect(&self) -> Vec<JournalEntry> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut uncertain = Vec::new();
        for entry in entries.iter_mut() {
            if entry.status == JournalStatus::Pending {
                entry.status = JournalStatus::UncertainDisconnect;
                uncertain.push(entry.clone());
            }
        }
        uncertain
    }

    pub fn snapshot(&self) -> Vec<JournalEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_commits_and_reconciles_inflight_on_disconnect() {
        let journal = ActionJournal::new();
        journal.record_pending(1, "c1", 0xabc1, 10);
        journal.mark_committed(1, "c1");

        // Second action left pending when transport drops mid-flight
        journal.record_pending(2, "c2", 0xdef2, 11);

        let uncertain = journal.reconcile_on_disconnect();
        assert_eq!(uncertain.len(), 1);
        assert_eq!(uncertain[0].batch_seq, 2);
        assert_eq!(uncertain[0].command_id, "c2");
        assert_eq!(uncertain[0].status, JournalStatus::UncertainDisconnect);

        // Second call returns empty because it was already marked uncertain
        assert!(journal.reconcile_on_disconnect().is_empty());
    }
}
