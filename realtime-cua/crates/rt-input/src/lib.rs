// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InputEventKind {
    None = 0,
    Mouse = 1,
    Keyboard = 2,
    Scroll = 3,
    DoubleEscape = 4,
}

impl InputEventKind {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Mouse,
            2 => Self::Keyboard,
            3 => Self::Scroll,
            4 => Self::DoubleEscape,
            _ => Self::None,
        }
    }
}

/// Lock-free physical input state shared by the tap thread and the executor.
/// `physical_epoch` changes for user input; `abort_epoch` changes only for the
/// hard-abort gesture. Monotonic epochs avoid queue flooding from mouse motion.
#[derive(Debug)]
pub struct InputMonitorState {
    physical_epoch: AtomicU64,
    abort_epoch: AtomicU64,
    last_kind: AtomicU64,
}

impl InputMonitorState {
    pub fn new() -> Self {
        Self {
            physical_epoch: AtomicU64::new(0),
            abort_epoch: AtomicU64::new(0),
            last_kind: AtomicU64::new(InputEventKind::None as u64),
        }
    }

    pub fn note(&self, kind: InputEventKind) {
        self.last_kind.store(kind as u64, Ordering::Relaxed);
        self.physical_epoch.fetch_add(1, Ordering::Relaxed);
        if kind == InputEventKind::DoubleEscape {
            self.abort_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> InputSnapshot {
        InputSnapshot {
            physical_epoch: self.physical_epoch.load(Ordering::Relaxed),
            abort_epoch: self.abort_epoch.load(Ordering::Relaxed),
            last_kind: InputEventKind::from_u8(self.last_kind.load(Ordering::Relaxed) as u8),
        }
    }
}

impl Default for InputMonitorState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputSnapshot {
    pub physical_epoch: u64,
    pub abort_epoch: u64,
    pub last_kind: InputEventKind,
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{InputEventKind, InputMonitorState};
    use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
    use core_graphics::event::{
        CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
        EventField,
    };
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use thiserror::Error;

    const ESCAPE_KEYCODE: i64 = 0x35;
    const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_secs(1);

    #[derive(Debug, Error)]
    pub enum InputMonitorError {
        #[error("macOS refused the input event tap; grant Input Monitoring permission to rtd")]
        TapRejected,
        #[error("failed to create the event tap run-loop source")]
        RunLoopSource,
        #[error("input monitor thread failed to start")]
        Start,
    }

    pub struct InputMonitor {
        state: Arc<InputMonitorState>,
        run_loop: CFRunLoop,
        thread: Option<JoinHandle<()>>,
        stopped: Arc<AtomicBool>,
    }

    impl InputMonitor {
        pub fn state(&self) -> Arc<InputMonitorState> {
            Arc::clone(&self.state)
        }

        pub fn stop(mut self) {
            self.stopped.store(true, Ordering::Relaxed);
            self.run_loop.stop();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for InputMonitor {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
            self.run_loop.stop();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Start a passive global event tap on its own run-loop thread. This is
    /// deliberately independent of the planner and UI: a stalled model call
    /// must not disable physical-input or double-Esc detection.
    pub fn start_input_monitor() -> Result<InputMonitor, InputMonitorError> {
        let state = Arc::new(InputMonitorState::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_state = Arc::clone(&state);
        let thread_stopped = Arc::clone(&stopped);
        let thread = std::thread::Builder::new()
            .name("rt-input-tap".to_owned())
            .spawn(move || run_tap_thread(thread_state, thread_stopped, ready_tx))
            .map_err(|_| InputMonitorError::Start)?;
        let run_loop = ready_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| InputMonitorError::Start)??;
        Ok(InputMonitor {
            state,
            run_loop,
            thread: Some(thread),
            stopped,
        })
    }

    fn run_tap_thread(
        state: Arc<InputMonitorState>,
        stopped: Arc<AtomicBool>,
        ready: mpsc::Sender<Result<CFRunLoop, InputMonitorError>>,
    ) {
        let run_loop = CFRunLoop::get_current();
        let last_escape = Arc::new(Mutex::new(None::<Instant>));
        let callback_state = Arc::clone(&state);
        let callback_escape = Arc::clone(&last_escape);
        let tap = CGEventTap::new(
            CGEventTapLocation::HID,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            vec![
                CGEventType::KeyDown,
                CGEventType::LeftMouseDown,
                CGEventType::RightMouseDown,
                CGEventType::OtherMouseDown,
                CGEventType::MouseMoved,
                CGEventType::LeftMouseDragged,
                CGEventType::RightMouseDragged,
                CGEventType::OtherMouseDragged,
                CGEventType::ScrollWheel,
            ],
            move |_proxy, event_type, event| {
                match event_type {
                    CGEventType::KeyDown => {
                        let keycode =
                            event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                        if keycode == ESCAPE_KEYCODE {
                            let mut last =
                                callback_escape.lock().unwrap_or_else(|e| e.into_inner());
                            let now = Instant::now();
                            if last.is_some_and(|then| {
                                now.duration_since(then) <= DOUBLE_ESCAPE_WINDOW
                            }) {
                                *last = None;
                                callback_state.note(InputEventKind::DoubleEscape);
                            } else {
                                *last = Some(now);
                                callback_state.note(InputEventKind::Keyboard);
                            }
                        } else {
                            callback_state.note(InputEventKind::Keyboard);
                        }
                    }
                    CGEventType::ScrollWheel => callback_state.note(InputEventKind::Scroll),
                    CGEventType::MouseMoved
                    | CGEventType::LeftMouseDown
                    | CGEventType::RightMouseDown
                    | CGEventType::OtherMouseDown
                    | CGEventType::LeftMouseDragged
                    | CGEventType::RightMouseDragged
                    | CGEventType::OtherMouseDragged => callback_state.note(InputEventKind::Mouse),
                    _ => {}
                }
                None
            },
        );
        let Ok(tap) = tap else {
            let _ = ready.send(Err(InputMonitorError::TapRejected));
            return;
        };
        let source = tap.mach_port.create_runloop_source(0);
        let Ok(source) = source else {
            let _ = ready.send(Err(InputMonitorError::RunLoopSource));
            return;
        };
        run_loop.add_source(&source, unsafe { kCFRunLoopCommonModes });
        tap.enable();
        if ready.send(Ok(run_loop.clone())).is_err() {
            return;
        }
        while !stopped.load(Ordering::Relaxed) {
            // Run in bounded chunks so stop() cannot hang if CFRunLoopStop is
            // delivered before the tap thread enters CFRunLoopRun.
            CFRunLoop::run_in_mode(
                unsafe { kCFRunLoopCommonModes },
                Duration::from_millis(100),
                false,
            );
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::{start_input_monitor, InputMonitor, InputMonitorError};

#[cfg(not(target_os = "macos"))]
#[derive(Debug, thiserror::Error)]
pub enum InputMonitorError {
    #[error("input monitoring is currently implemented for macOS only")]
    Unsupported,
}

#[cfg(not(target_os = "macos"))]
pub struct InputMonitor;

#[cfg(not(target_os = "macos"))]
pub fn start_input_monitor() -> Result<InputMonitor, InputMonitorError> {
    Err(InputMonitorError::Unsupported)
}
