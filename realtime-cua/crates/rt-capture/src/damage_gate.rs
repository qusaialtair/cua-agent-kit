// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Adaptive damage gate that keeps the continuous video stream at 0 fps on a
/// static screen, caps motion updates to `max_motion_fps` (default 10 fps), and
/// allows the executor to force an immediate post-action frame with zero sleep.
#[derive(Debug)]
pub struct AdaptiveDamageGate {
    min_interval: Duration,
    last_sent_digest: AtomicU64,
    has_sent_any: AtomicBool,
    force_next_frame: AtomicBool,
    last_sent_at: Mutex<Option<Instant>>,
}

impl AdaptiveDamageGate {
    pub fn new(max_motion_fps: u32) -> Self {
        let fps = max_motion_fps.max(1);
        Self {
            min_interval: Duration::from_secs_f64(1.0 / f64::from(fps)),
            last_sent_digest: AtomicU64::new(0),
            has_sent_any: AtomicBool::new(false),
            force_next_frame: AtomicBool::new(false),
            last_sent_at: Mutex::new(None),
        }
    }

    /// Force the very next captured frame to be forwarded immediately,
    /// bypassing the rate limit. Called by the executor after an action settles.
    pub fn force_next(&self) {
        self.force_next_frame.store(true, Ordering::Release);
    }

    /// Decide whether a frame with `digest` captured at `now` should be sent
    /// to the brain stream.
    pub fn should_emit(&self, digest: u64, now: Instant) -> bool {
        if self.force_next_frame.swap(false, Ordering::AcqRel) {
            self.record_emit(digest, now);
            return true;
        }
        if !self.has_sent_any.load(Ordering::Acquire) {
            self.record_emit(digest, now);
            return true;
        }
        if self.last_sent_digest.load(Ordering::Acquire) == digest {
            return false;
        }
        let elapsed_ok = {
            let guard = self.last_sent_at.lock().unwrap_or_else(|e| e.into_inner());
            guard.is_none_or(|prev| now.duration_since(prev) >= self.min_interval)
        };
        if elapsed_ok {
            self.record_emit(digest, now);
            true
        } else {
            false
        }
    }

    fn record_emit(&self, digest: u64, now: Instant) {
        self.last_sent_digest.store(digest, Ordering::Release);
        self.has_sent_any.store(true, Ordering::Release);
        *self.last_sent_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_frames_are_dropped_and_motion_is_rate_limited() {
        let gate = AdaptiveDamageGate::new(10); // 100ms min interval
        let t0 = Instant::now();

        assert!(gate.should_emit(111, t0));
        // Same digest at +50ms or +200ms -> dropped (0 fps static)
        assert!(!gate.should_emit(111, t0 + Duration::from_millis(50)));
        assert!(!gate.should_emit(111, t0 + Duration::from_millis(200)));

        // Changed digest at +50ms -> rate-limited
        assert!(!gate.should_emit(222, t0 + Duration::from_millis(50)));
        // Changed digest at +110ms -> emitted
        assert!(gate.should_emit(222, t0 + Duration::from_millis(110)));

        // Forced frame bypasses both digest and rate limit
        gate.force_next();
        assert!(gate.should_emit(222, t0 + Duration::from_millis(115)));
    }
}
