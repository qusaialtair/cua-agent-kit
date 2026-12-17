// SPDX-License-Identifier: MIT

use anyhow::Context;
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder};
use rt_core::FramePacket;

#[derive(Clone, Copy, Debug)]
pub struct CaptureConfig {
    pub max_width: u32,
    pub fps: u32,
    pub queue_depth: u32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            max_width: 1024,
            fps: 15,
            queue_depth: 4,
        }
    }
}

/// Encode the tightly packed BGRA frame held in memory. The result is also
/// memory-only; this crate deliberately exposes no screenshot-to-disk path.
pub fn encode_frame_jpeg(frame: &FramePacket, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut encoded = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut encoded, quality);
    encoder
        .write_image(
            frame.bgra.as_slice(),
            frame.width,
            frame.height,
            ExtendedColorType::Bgra8,
        )
        .context("JPEG encode failed")?;
    Ok(encoded)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::CaptureConfig;
    use rt_core::{frame_digest, CaptureGeometry, ObservationRing};
    use screencapturekit::cm::SCFrameStatus;
    use screencapturekit::prelude::{
        CMSampleBuffer, CMSampleBufferExt, CMSampleBufferSCExt, CMTime, ErrorHandler,
        SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutputType,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    pub struct CaptureSession {
        stream: SCStream,
        ring: Arc<ObservationRing>,
        alive: Arc<AtomicBool>,
        pub geometry: CaptureGeometry,
    }

    impl CaptureSession {
        pub fn is_alive(&self) -> bool {
            self.alive.load(Ordering::Relaxed)
        }

        pub fn stop(self) {
            self.alive.store(false, Ordering::Relaxed);
            self.ring.mark_stream_dead();
            if let Err(error) = self.stream.stop_capture() {
                tracing::warn!(%error, "ScreenCaptureKit stream did not confirm stop");
            }
        }
    }

    /// Start a continuous desktop-independent window stream. ScreenCaptureKit
    /// emits complete frames on change, which is the continuous-observation
    /// primitive the realtime shell needs.
    pub fn start_window_stream(
        window_id: u32,
        config: CaptureConfig,
        ring: Arc<ObservationRing>,
    ) -> anyhow::Result<CaptureSession> {
        let content = SCShareableContent::get()
            .map_err(|error| anyhow::anyhow!("SCShareableContent::get failed: {error}"))?;
        let window = content
            .windows()
            .into_iter()
            .find(|window| window.window_id() == window_id)
            .ok_or_else(|| {
                anyhow::anyhow!("window {window_id} is not in ScreenCaptureKit shareable content")
            })?;
        let filter = SCContentFilter::create().with_window(&window).build();

        let scale = f64::from(filter.point_pixel_scale());
        let frame = window.frame();
        let rect = filter.content_rect();
        let (width_points, height_points) = if rect.size.width > 0.0 && rect.size.height > 0.0 {
            (rect.size.width, rect.size.height)
        } else {
            (frame.size.width, frame.size.height)
        };
        let native_width = (width_points * scale).max(1.0);
        let native_height = (height_points * scale).max(1.0);
        let output_width = native_width.min(f64::from(config.max_width)).max(1.0) as u32;
        let output_height = ((native_height / native_width) * f64::from(output_width))
            .max(1.0)
            .round() as u32;
        let geometry = CaptureGeometry {
            output_width,
            output_height,
            native_width,
            native_height,
        };

        let stream_config = SCStreamConfiguration::new()
            .with_width(output_width)
            .with_height(output_height)
            .with_scales_to_fit(true)
            .with_shows_cursor(false)
            .with_captures_audio(false)
            .with_queue_depth(config.queue_depth)
            .with_minimum_frame_interval(&CMTime::new(1, config.fps.max(1) as i32));

        let alive = Arc::new(AtomicBool::new(true));
        let error_ring = Arc::clone(&ring);
        let error_alive = Arc::clone(&alive);
        let mut stream = SCStream::new_with_delegate(
            &filter,
            &stream_config,
            ErrorHandler::new(move |error| {
                tracing::warn!(%error, "window capture stream stopped");
                error_alive.store(false, Ordering::Relaxed);
                error_ring.mark_stream_dead();
            }),
        );

        let frame_ring = Arc::clone(&ring);
        stream
            .add_output_handler(
                move |sample: CMSampleBuffer, _: SCStreamOutputType| {
                    record_frame(&frame_ring, geometry, &sample);
                },
                SCStreamOutputType::Screen,
            )
            .ok_or_else(|| anyhow::anyhow!("SCStream rejected the screen output handler"))?;
        stream
            .start_capture()
            .map_err(|error| anyhow::anyhow!("SCStream::start_capture failed: {error}"))?;

        Ok(CaptureSession {
            stream,
            ring,
            alive,
            geometry,
        })
    }

    fn record_frame(ring: &ObservationRing, geometry: CaptureGeometry, sample: &CMSampleBuffer) {
        if sample.frame_status() != Some(SCFrameStatus::Complete) {
            return;
        }
        let Some(buffer) = sample.image_buffer() else {
            return;
        };
        let Ok(pixels) = buffer.lock_read_only() else {
            return;
        };
        let width = pixels.width();
        let height = pixels.height();
        let bytes_per_row = pixels.bytes_per_row();
        let row_len = width.saturating_mul(4);
        let source = pixels.as_slice();
        if width == 0
            || height == 0
            || row_len > bytes_per_row
            || source.len() < bytes_per_row * height
        {
            return;
        }

        // Copy out rows without padding before dropping the CoreVideo lock.
        // This is the one raw-frame copy in the hot path. Keeping the newest
        // frame in memory lets the planner encode on demand without another
        // capture round trip or any disk write.
        let mut packed = Vec::with_capacity(row_len * height);
        for row in 0..height {
            let start = row * bytes_per_row;
            packed.extend_from_slice(&source[start..start + row_len]);
        }
        let digest = frame_digest(&packed);
        ring.publish_frame(
            width as u32,
            height as u32,
            geometry,
            digest,
            Arc::new(packed),
            Instant::now(),
        );
    }
}

#[cfg(target_os = "macos")]
pub use macos::{start_window_stream, CaptureSession};

#[cfg(not(target_os = "macos"))]
pub struct CaptureSession;

#[cfg(not(target_os = "macos"))]
pub fn start_window_stream(
    _window_id: u32,
    _config: CaptureConfig,
    _ring: std::sync::Arc<rt_core::ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    anyhow::bail!("continuous capture is currently implemented for macOS only")
}
