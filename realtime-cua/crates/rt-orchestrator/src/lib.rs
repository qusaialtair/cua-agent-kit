// SPDX-License-Identifier: MIT

pub mod app_launcher;
pub mod fast_paths;
pub mod freshness;
pub mod journal;
pub mod session;

pub use app_launcher::{launch_app, normalize_app_key};
pub use fast_paths::{
    AgentBrowserCliController, BoxFuture, BrowserController, CuaDriverBrowserController,
    FastPathOutcome,
};
pub use freshness::{check_command_freshness, FreshnessCheck};
pub use journal::{ActionJournal, JournalEntry, JournalStatus};
pub use session::{
    run_executor_actor, run_executor_actor_with_state, spawn_abort_watchdog, ActionAssembler,
    AgentState, ApprovalReply, BodyEventSink, OverlaySink, QueuedCommand, SessionConfig,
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

    #[tokio::test]
    async fn approval_ledger_blocks_stale_screen_shift_and_journal_records_commit() {
        let input = Arc::new(MockInput::default());
        let sink = Arc::new(MockSink::default());
        let monitor = Arc::new(InputMonitorState::new());
        let ring = Arc::new(ObservationRing::new(4));
        let journal = Arc::new(ActionJournal::new());
        let (tx, rx) = mpsc::channel(8);
        let (obs_tx, obs_rx) = watch::channel(10u64);
        let (_int_tx, int_rx) = watch::channel(1u64);
        let (app_tx, app_rx) = mpsc::unbounded_channel();

        let handle = tokio::spawn(run_executor_actor_with_state(
            rx,
            obs_rx,
            int_rx,
            input.clone(),
            monitor.clone(),
            ring,
            Arc::new(MockOverlay),
            sink.clone(),
            journal.clone(),
            Some(app_rx),
            SessionConfig::default(),
        ));

        // 1) Destructive hotkey requires approval; advance screen epoch BEFORE approving -> MUST nack!
        tx.send(QueuedCommand {
            batch_seq: 1,
            command_id: "del-1".into(),
            observation_basis: Some(10),
            intent_epoch: 1,
            command: DesktopCommand::Hotkey {
                modifiers: vec![Modifier::Shift],
                key: "delete".into(),
            },
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let _ = obs_tx.send(11);
        app_tx
            .send(ApprovalReply {
                batch_seq: 1,
                command_id: "del-1".into(),
                approved: true,
            })
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(input.events.lock().unwrap().is_empty());

        // 2) Same hotkey approved while screen epoch stays at 11 -> executes once and journals Committed!
        tx.send(QueuedCommand {
            batch_seq: 2,
            command_id: "del-2".into(),
            observation_basis: Some(11),
            intent_epoch: 1,
            command: DesktopCommand::Hotkey {
                modifiers: vec![Modifier::Shift],
                key: "delete".into(),
            },
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        app_tx
            .send(ApprovalReply {
                batch_seq: 2,
                command_id: "del-2".into(),
                approved: true,
            })
            .unwrap();
        drop(tx);
        handle.await.unwrap();

        assert_eq!(input.events.lock().unwrap().as_slice(), &["hotkey:delete"]);
        let entries = journal.snapshot();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, JournalStatus::Committed);
    }

    #[derive(Default)]
    struct MockBrowser {
        calls: Mutex<Vec<(String, Option<String>, Option<String>)>>,
    }

    impl BrowserController for MockBrowser {
        fn execute_browser<'a>(
            &'a self,
            action: &'a str,
            selector: Option<&'a str>,
            value: Option<&'a str>,
        ) -> BoxFuture<'a, FastPathOutcome> {
            let record = (
                action.to_owned(),
                selector.map(str::to_owned),
                value.map(str::to_owned),
            );
            Box::pin(async move {
                self.calls.lock().unwrap().push(record);
                FastPathOutcome {
                    ok: true,
                    detail: format!("browser {action} done"),
                }
            })
        }
    }

    #[tokio::test]
    async fn browser_command_runs_through_injected_controller_behind_tier1_gate() {
        let input = Arc::new(MockInput::default());
        let sink = Arc::new(MockSink::default());
        let monitor = Arc::new(InputMonitorState::new());
        let ring = Arc::new(ObservationRing::new(4));
        let journal = Arc::new(ActionJournal::new());
        let browser = Arc::new(MockBrowser::default());
        let (tx, rx) = mpsc::channel(8);
        let (_obs_tx, obs_rx) = watch::channel(10u64);
        let (_int_tx, int_rx) = watch::channel(1u64);
        let (app_tx, app_rx) = mpsc::unbounded_channel();

        let config = SessionConfig {
            browser_controller: Some(Arc::clone(&browser) as Arc<dyn BrowserController>),
            ..SessionConfig::default()
        };

        let handle = tokio::spawn(run_executor_actor_with_state(
            rx,
            obs_rx,
            int_rx,
            input,
            monitor,
            ring,
            Arc::new(MockOverlay),
            sink.clone(),
            journal.clone(),
            Some(app_rx),
            config,
        ));

        // 1) `click send` contains the Tier-1 word "send": the actor must
        //    block on confirmation BEFORE the controller is ever invoked.
        tx.send(QueuedCommand {
            batch_seq: 1,
            command_id: "br-1".into(),
            observation_basis: Some(10),
            intent_epoch: 1,
            command: DesktopCommand::Browser {
                action: "click send".into(),
                selector: Some("#send".into()),
                value: None,
            },
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(
            browser.calls.lock().unwrap().is_empty(),
            "controller must not run before Tier-1 confirmation"
        );

        // Human declines -> confirm_required, still no controller call.
        app_tx
            .send(ApprovalReply {
                batch_seq: 1,
                command_id: "br-1".into(),
                approved: false,
            })
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert!(browser.calls.lock().unwrap().is_empty());

        // 2) Same command, this time approved -> controller executes once and
        //    the write-ahead journal records Committed.
        tx.send(QueuedCommand {
            batch_seq: 2,
            command_id: "br-2".into(),
            observation_basis: Some(10),
            intent_epoch: 1,
            command: DesktopCommand::Browser {
                action: "click send".into(),
                selector: Some("#send".into()),
                value: None,
            },
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        app_tx
            .send(ApprovalReply {
                batch_seq: 2,
                command_id: "br-2".into(),
                approved: true,
            })
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        drop(tx);
        handle.await.unwrap();

        let calls = browser.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "controller must run exactly once");
        assert_eq!(calls[0].0, "click send");
        assert_eq!(calls[0].1.as_deref(), Some("#send"));
        drop(calls);

        let saw_confirm_required = sink.events.lock().unwrap().iter().any(|e| {
            matches!(
                e,
                BodyToBrain::CommandResult { status, .. } if status == "confirm_required"
            )
        });
        assert!(
            saw_confirm_required,
            "declined confirmation must surface confirm_required"
        );

        let entries = journal.snapshot();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, JournalStatus::Committed);
    }

    #[tokio::test]
    async fn prior_mouse_movement_and_stop_do_not_drop_a_new_user_intent() {
        let input = Arc::new(MockInput::default());
        let sink = Arc::new(MockSink::default());
        let monitor = Arc::new(InputMonitorState::new());
        let ring = Arc::new(ObservationRing::new(4));
        let (tx, rx) = mpsc::channel(8);
        let (_obs_tx, obs_rx) = watch::channel(1u64);
        let (int_tx, int_rx) = watch::channel(0u64);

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

        // Simulate realistic human activity BEFORE speaking/typing a command:
        // mouse moves, keystrokes, AND a prior Stop press!
        monitor.note(rt_input::InputEventKind::Mouse);
        monitor.note(rt_input::InputEventKind::Mouse);
        monitor.note(rt_input::InputEventKind::Keyboard);
        monitor.request_abort();

        // Now user issues a brand-new command (intent_epoch = 1).
        monitor.begin_new_intent(0);
        let _ = int_tx.send(1);
        tx.send(QueuedCommand {
            batch_seq: 1,
            command_id: "cmd-1".into(),
            observation_basis: Some(1),
            intent_epoch: 1,
            command: DesktopCommand::TypeText {
                text: "hello".into(),
            },
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        // Command MUST have executed (NOT falsely dropped as takeover/abort!).
        assert_eq!(input.events.lock().unwrap().as_slice(), &["type:hello"]);

        // Now verify mid-task physical mouse takeover STILL immediately pauses!
        monitor.note(rt_input::InputEventKind::Mouse);
        tx.send(QueuedCommand {
            batch_seq: 2,
            command_id: "cmd-2".into(),
            observation_basis: Some(1),
            intent_epoch: 1,
            command: DesktopCommand::TypeText {
                text: "should-be-paused".into(),
            },
        })
        .await
        .unwrap();
        drop(tx);
        handle.await.unwrap();

        assert_eq!(input.events.lock().unwrap().as_slice(), &["type:hello"]);
    }
}
