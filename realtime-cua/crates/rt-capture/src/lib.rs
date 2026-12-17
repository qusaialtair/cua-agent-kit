// SPDX-License-Identifier: MIT

use anyhow::Context;
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder};
use rt_core::{FramePacket, PixelRect};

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
            fps: 30,
            queue_depth: 4,
        }
    }
}

/// Initialize the process's Window Server connection before using
/// ScreenCaptureKit directly. Command-line processes do not get AppKit's
/// automatic registration; without this, macOS can abort inside CGS with
/// `CGS_REQUIRE_INIT`. This is process initialization only — no windows or
/// event-loop ownership are created here.
pub fn prepare_window_server() -> anyhow::Result<()> {
    platform_prepare_window_server()
}

#[cfg(target_os = "macos")]
fn platform_prepare_window_server() -> anyhow::Result<()> {
    macos::prepare_window_server()
}

#[cfg(not(target_os = "macos"))]
fn platform_prepare_window_server() -> anyhow::Result<()> {
    Ok(())
}

/// Encode the tightly packed BGRA frame held in memory. The result is also
/// memory-only; this crate deliberately exposes no screenshot-to-disk path.
pub fn encode_frame_jpeg(frame: &FramePacket, quality: u8) -> anyhow::Result<Vec<u8>> {
    // JPEG has no alpha channel and the image crate's encoder does not accept
    // BGRA directly. Convert once here rather than storing a second copy in
    // the observation ring; encoding already happens off the async hot path.
    let mut rgb = Vec::with_capacity(frame.width as usize * frame.height as usize * 3);
    for pixel in frame.bgra.chunks_exact(4) {
        rgb.push(pixel[2]); // R
        rgb.push(pixel[1]); // G
        rgb.push(pixel[0]); // B
    }
    let mut encoded = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut encoded, quality);
    encoder
        .write_image(&rgb, frame.width, frame.height, ExtendedColorType::Rgb8)
        .context("JPEG encode failed")?;
    Ok(encoded)
}

/// Copy a rectangle out of a frame for memory-only region-of-interest model
/// input. The crop is a real copy rather than a zero-cost view because the
/// observation ring may replace its parent frame while encoding is queued.
pub fn crop_frame(frame: &FramePacket, rect: PixelRect) -> Option<FramePacket> {
    if rect.width == 0
        || rect.height == 0
        || rect.x >= frame.width
        || rect.y >= frame.height
        || rect.x + rect.width > frame.width
        || rect.y + rect.height > frame.height
    {
        return None;
    }
    let row_bytes = rect.width as usize * 4;
    let mut bytes = Vec::with_capacity(row_bytes * rect.height as usize);
    let source_row_bytes = frame.width as usize * 4;
    for row in rect.y..rect.y + rect.height {
        let row_start = row as usize * source_row_bytes + rect.x as usize * 4;
        let range = row_start..row_start + row_bytes;
        bytes.extend_from_slice(frame.bgra.get(range)?);
    }
    let width_scale = rect.width as f64 / frame.width as f64;
    let height_scale = rect.height as f64 / frame.height as f64;
    Some(FramePacket {
        sequence: frame.sequence,
        captured_at: frame.captured_at,
        received_at: frame.received_at,
        width: rect.width,
        height: rect.height,
        geometry: rt_core::CaptureGeometry {
            output_width: rect.width,
            output_height: rect.height,
            native_width: frame.geometry.native_width * width_scale,
            native_height: frame.geometry.native_height * height_scale,
        },
        digest: rt_core::frame_digest(&bytes),
        bgra: std::sync::Arc::new(bytes),
    })
}

#[cfg(target_os = "macos")]
mod macos {
    use super::CaptureConfig;
    use rt_core::{frame_digest_chunks, CaptureGeometry, ObservationRing};
    use screencapturekit::prelude::{
        CMSampleBuffer, CMSampleBufferExt, CMSampleBufferSCExt, CMTime, ErrorHandler,
        SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamOutputType,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    type SecuritySessionId = i32;
    type SessionAttributeBits = u32;
    const CALLER_SECURITY_SESSION: SecuritySessionId = -1;
    const SESSION_HAS_GRAPHIC_ACCESS: SessionAttributeBits = 0x0010;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        fn SessionGetInfo(
            session: SecuritySessionId,
            session_id: *mut SecuritySessionId,
            attributes: *mut SessionAttributeBits,
        ) -> i32;
    }

    pub fn prepare_window_server() -> anyhow::Result<()> {
        let mut session_id = 0;
        let mut attributes = 0;
        let status =
            unsafe { SessionGetInfo(CALLER_SECURITY_SESSION, &mut session_id, &mut attributes) };
        if status != 0 || (attributes & SESSION_HAS_GRAPHIC_ACCESS) == 0 {
            anyhow::bail!("this security session has no Window Server graphic access");
        }
        // Force AppKit linkage and process registration. Raw runtime messages
        // avoid making rt-capture an application UI owner.
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        use objc2_app_kit as _;
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if app.is_null() {
                anyhow::bail!("NSApplication sharedApplication was null");
            }
            // NSApplicationActivationPolicyProhibited = 2.
            let _: bool = msg_send![app, setActivationPolicy: 2i64];
            let _: () = msg_send![app, finishLaunching];
        }
        Ok(())
    }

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

        pub fn alive_state(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.alive)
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

    static SAMPLE_COUNT: AtomicUsize = AtomicUsize::new(0);

    fn record_frame(ring: &ObservationRing, geometry: CaptureGeometry, sample: &CMSampleBuffer) {
        let sample_index = SAMPLE_COUNT.fetch_add(1, Ordering::Relaxed);
        if sample_index < 3 {
            tracing::debug!(sample_index, status = ?sample.frame_status(), has_image = sample.image_buffer().is_some(), "capture sample arrived");
        }
        if let Some(status) = sample.frame_status() {
            if !status.has_content() {
                return;
            }
        }
        // macOS 26 can deliver image-bearing samples whose SCStreamFrameInfo
        // status attachment does not bridge through screencapturekit 8.0.1's
        // Swift enum cast. Treat an unknown status as unknown metadata, not as
        // a failed frame; samples with no image are still dropped below.
        let Some(buffer) = sample.image_buffer() else {
            if sample_index < 3 {
                tracing::debug!(sample_index, "capture sample had no image buffer");
            }
            return;
        };
        let Ok(pixels) = buffer.lock_read_only() else {
            if sample_index < 3 {
                tracing::debug!(sample_index, "capture pixel buffer lock failed");
            }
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

        // Hash every visible pixel before copying. Identical frames update the
        // freshness proof and are dropped immediately; changed frames are the
        // only ones that allocate and enter the bounded ring.
        let digest = frame_digest_chunks((0..height).map(|row| {
            let start = row * bytes_per_row;
            &source[start..start + row_len]
        }));
        let unchanged = ring.latest().is_some_and(|latest| {
            latest.digest == digest
                && latest.width == width as u32
                && latest.height == height as u32
        });
        if unchanged {
            ring.note_verified_unchanged();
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
        if sample_index < 3 {
            tracing::debug!(
                sample_index,
                width,
                height,
                "publishing changed capture frame"
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use rt_core::{CaptureGeometry, FramePacket};
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn jpeg_encoding_accepts_bgra_frames() {
        let frame = FramePacket {
            sequence: 1,
            captured_at: Instant::now(),
            received_at: Instant::now(),
            width: 2,
            height: 2,
            geometry: CaptureGeometry {
                output_width: 2,
                output_height: 2,
                native_width: 2.0,
                native_height: 2.0,
            },
            digest: 0,
            bgra: Arc::new(vec![
                0, 0, 255, 255, // red in BGRA
                0, 255, 0, 255, // green
                255, 0, 0, 255, // blue
                255, 255, 255, 255, // white
            ]),
        };
        let jpeg = encode_frame_jpeg(&frame, 80).unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert!(jpeg.len() > 100);
    }
}
