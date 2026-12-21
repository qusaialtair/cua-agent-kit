// SPDX-License-Identifier: MIT

pub mod freshness;
pub mod journal;
pub mod session;

pub use freshness::{check_command_freshness, FreshnessCheck};
pub use journal::{ActionJournal, JournalEntry, JournalStatus};
pub use session::{
    run_executor_actor, spawn_abort_watchdog, ActionAssembler, AgentState, BodyEventSink,
    OverlaySink, QueuedCommand, SessionConfig,
};

#[cfg(test)]
mod tests {
    use super::*;
    use rt_core::{
        ActionSpeed, ActionUpdate, ActionUpdateOp, BodyToBrain, DesktopCommand, Modifier,
        MouseButton, ObservationRing, OverlayCommand, Point2D,
    };
    use rt_input::{ActiveInputError, DesktopInput, InputMonitorState};
    use std::sync::{Arc, Mutex};
    use tokio::sync::{mpsc, watch};

    #[derive(Default)]
    struct MockInput {
        events: Mutex<Vec<String>>,
        releases: Mutex<usize>,
    }

    impl DesktopInput for MockInput {
        fn move_cursor(&self, x: f64, y: f64, _speed: ActionSpeed) -> Result<(), ActiveInputError> {
            self.events.lock().unwrap().push(format!("move:{x:.0},{y:.0}"));
            Ok(())
        }
        fn click(
            &self,
            x: f64,
            y: f64,
            _b: MouseButton,
            _c: u8,
            _s: ActionSpeed,
        ) -> Result<(), ActiveInputError> {
            self.events.lock().unwrap().push(format!("click:{x:.0},{y:.0}"));
            Ok(())
        }
        fn drag(
            &self,
            _fx: f64,
            _fy: f64,
            _tx: f64,
            _ty: f64,
            _b: MouseButton,
            _s: ActionSpeed,
        ) -> Result<(), ActiveInputError> {
            Ok(())
        }
        fn scroll(&self, _dx: i32, _dy: i32) -> Result<(), ActiveInputError> {
            Ok(())
        }
        fn key_press(&self, key: &str) -> Result<(), ActiveInputError> {
            self.events.lock().unwrap().push(format!("key:{key}"));
            Ok(())
        }
        fn key_hold(&self, _k: &str, _d: bool) -> Result<(), ActiveInputError> {
            Ok(())
        }
        fn hotkey(&self, _m: &[Modifier], key: &str) -> Result<(), ActiveInputError> {
            self.events.lock().unwrap().push(format!("hotkey:{key}"));
            Ok(())
        }
        fn type_text(&self, text: &str) -> Result<(), ActiveInputError> {
            self.events.lock().unwrap().push(format!("type:{text}"));
            Ok(())
        }
        fn release_all(&self) -> Result<(), ActiveInputError> {
            *self.releases.lock().unwrap() += 1;
            Ok(())
        }
        fn held_modifiers(&self) -> Vec<Modifier> {
            Vec::new()
        }
    }

    struct MockOverlay;
    impl OverlaySink for MockOverlay {
        fn apply_overlay(&self, _cmd: OverlayCommand) {}
    }

    #[derive(Default)]
    struct MockSink {
        events: Mutex<Vec<BodyToBrain>>,
        forced: Mutex<usize>,
    }
    impl BodyEventSink for MockSink {
        fn send_body_event(&self, event: BodyToBrain) {
            self.events.lock().unwrap().push(event);
        }
        fn force_next_frame(&self) {
            *self.forced.lock().unwrap() += 1;
        }
    }

    #[tokio::test]
    async fn speculative_action_executes_and_abort_releases_all() {
        let mut assembler = ActionAssembler::default();
        let begin = ActionUpdate::new(
            1,
            "c1",
            ActionUpdateOp::Begin,
            Some("click".into()),
            serde_json::json!({}),
            Some(1),
        );
        assert!(assembler.push(begin, 1).is_none());

        let ready = ActionUpdate::new(
            1,
            "c1",
            ActionUpdateOp::Ready,
            Some("click".into()),
            serde_json::json!({"kind":"click","at":{"x":0.5,"y":0.5},"button":"left","count":1}),
            Some(1),
        );
        let cmd1 = assembler.push(ready, 1).expect("ready command must emit");

        let input = Arc::new(MockInput::default());
        let sink = Arc::new(MockSink::default());
        let monitor = Arc::new(InputMonitorState::new());
        let ring = Arc::new(ObservationRing::new(4));
        let (tx, rx) = mpsc::channel(8);
        let (_obs_tx, obs_rx) = watch::channel(1u64);
        let (_int_tx, int_rx) = watch::channel(1u64);

        let handle = tokio::spawn(run_executor_actor(
            rx,
            obs_rx,
            int_rx,
            input.clone(),
            monitor.clone(),
            ring,
            Arc::new(MockOverlay),
            sink.clone(),
            SessionConfig::default(),
        ));

        tx.send(cmd1).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        monitor.request_abort();
        tx.send(QueuedCommand {
            batch_seq: 2,
            command_id: "c2".into(),
            observation_basis: Some(1),
            intent_epoch: 1,
            command: DesktopCommand::Move {
                to: Point2D::new(0.1, 0.1),
            },
        })
        .await
        .unwrap();
        drop(tx);
        handle.await.unwrap();

        assert!(*input.releases.lock().unwrap() >= 1);
    }
}
