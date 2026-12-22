// SPDX-License-Identifier: MIT

pub mod damage_gate;
pub use damage_gate::AdaptiveDamageGate;

pub mod video_ring;
pub use video_ring::{RollingVideoRing, VideoClipConfig};

use anyhow::Context;
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder};
use rt_core::{FramePacket, PixelRect};

/// Capture target supporting both full-display (Skydive-style) and single-window modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTarget {
    PrimaryDisplay,
    Display(u32),
    Window(u32),
}

#[derive(Clone, Copy, Debug)]
pub struct CaptureConfig {
    pub max_width: u32,
    pub fps: u32,
    pub queue_depth: u32,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            max_width: 1280,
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

#[cfg(target_os = "windows")]
fn platform_prepare_window_server() -> anyhow::Result<()> {
    windows::prepare_window_server()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_prepare_window_server() -> anyhow::Result<()> {
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct OcrBox {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub confidence: f32,
}

impl OcrBox {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

/// Run native on-device OCR over a memory-only frame. No image is written to
/// disk. On non-macOS platforms this currently returns an empty result.
pub fn recognize_text(frame: &FramePacket) -> anyhow::Result<Vec<OcrBox>> {
    platform_recognize_text(frame)
}

#[cfg(target_os = "macos")]
fn platform_recognize_text(frame: &FramePacket) -> anyhow::Result<Vec<OcrBox>> {
    macos::recognize_text(frame)
}

#[cfg(not(target_os = "macos"))]
fn platform_recognize_text(_frame: &FramePacket) -> anyhow::Result<Vec<OcrBox>> {
    Ok(Vec::new())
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
/// Nearest-neighbor upscale for tiny OCR crops. The synthetic pixels are
/// memory-only and geometry still represents the same physical window region;
/// callers that need original crop coordinates must divide OCR boxes by the
/// same factor.
pub fn scale_frame_nearest(frame: &FramePacket, factor: u32) -> Option<FramePacket> {
    if factor == 0 || frame.width == 0 || frame.height == 0 {
        return None;
    }
    if factor == 1 {
        return Some(frame.clone());
    }
    let width = frame.width.checked_mul(factor)?;
    let height = frame.height.checked_mul(factor)?;
    let factor_usize = factor as usize;
    let source_row_bytes = frame.width as usize * 4;
    let scaled_row_bytes = width as usize * 4;
    let mut bytes = Vec::with_capacity(scaled_row_bytes * height as usize);
    for y in 0..frame.height as usize {
        let source_start = y * source_row_bytes;
        let source_row = frame
            .bgra
            .get(source_start..source_start + source_row_bytes)?;
        let mut scaled_row = Vec::with_capacity(scaled_row_bytes);
        for pixel in source_row.chunks_exact(4) {
            for _ in 0..factor_usize {
                scaled_row.extend_from_slice(pixel);
            }
        }
        for _ in 0..factor_usize {
            bytes.extend_from_slice(&scaled_row);
        }
    }
    Some(FramePacket {
        sequence: frame.sequence,
        captured_at: frame.captured_at,
        received_at: frame.received_at,
        width,
        height,
        geometry: rt_core::CaptureGeometry {
            output_width: width,
            output_height: height,
            native_width: frame.geometry.native_width,
            native_height: frame.geometry.native_height,
        },
        digest: rt_core::frame_digest(&bytes),
        bgra: std::sync::Arc::new(bytes),
    })
}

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

    unsafe extern "C-unwind" fn release_frame_bytes(
        info: *mut std::ffi::c_void,
        _data: std::ptr::NonNull<std::ffi::c_void>,
        _size: usize,
    ) {
        drop(unsafe { Arc::from_raw(info as *const Vec<u8>) });
    }

    /// Recognize text entirely on-device with Apple Vision. The input is the
    /// in-memory BGRA frame already produced by capture; the function creates
    /// no files and does not send pixels to a network service.
    pub fn recognize_text(frame: &rt_core::FramePacket) -> anyhow::Result<Vec<crate::OcrBox>> {
        use objc2::{AnyThread, ClassType};
        use objc2_core_graphics::{
            CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
            CGImageAlphaInfo, CGImageByteOrderInfo,
        };
        use objc2_foundation::{NSArray, NSDictionary};
        use objc2_vision::{
            VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
        };
        use std::ffi::c_void;
        use std::ptr;

        if frame.width == 0
            || frame.height == 0
            || frame.bgra.len() < frame.width as usize * frame.height as usize * 4
        {
            anyhow::bail!("invalid BGRA frame for OCR");
        }

        let pixels = Arc::clone(&frame.bgra);
        let data_ptr = pixels.as_ptr() as *const c_void;
        let data_len = pixels.len();
        let info = Arc::into_raw(pixels) as *mut c_void;
        let provider = match unsafe {
            CGDataProvider::with_data(info, data_ptr, data_len, Some(release_frame_bytes))
        } {
            Some(provider) => provider,
            None => {
                drop(unsafe { Arc::from_raw(info as *const Vec<u8>) });
                anyhow::bail!("CGDataProvider creation failed");
            }
        };
        let color_space = CGColorSpace::new_device_rgb()
            .ok_or_else(|| anyhow::anyhow!("CGColorSpace creation failed"))?;
        // ScreenCaptureKit supplies little-endian BGRA bytes. PremultipliedFirst
        // with Order32Little is Core Graphics' canonical representation for that layout.
        let bitmap_info = CGBitmapInfo(
            CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0,
        );
        let image = unsafe {
            CGImage::new(
                frame.width as usize,
                frame.height as usize,
                8,
                32,
                frame.width as usize * 4,
                Some(&color_space),
                bitmap_info,
                Some(&provider),
                ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
        .ok_or_else(|| anyhow::anyhow!("CGImage creation failed"))?;

        let request = VNRecognizeTextRequest::new();
        request.setRecognitionLevel(VNRequestTextRecognitionLevel::Fast);
        request.setUsesLanguageCorrection(false);
        let options = NSDictionary::dictionary();
        let handler = unsafe {
            VNImageRequestHandler::initWithCGImage_options(
                VNImageRequestHandler::alloc(),
                &image,
                &options,
            )
        };
        let requests = NSArray::<VNRequest>::arrayWithObject(request.as_super().as_super());
        handler
            .performRequests_error(&requests)
            .map_err(|error| anyhow::anyhow!("Vision OCR request failed: {error:?}"))?;

        let mut boxes = Vec::new();
        if let Some(results) = request.results() {
            for index in 0..results.count() {
                let observation = results.objectAtIndex(index);
                let candidates = observation.topCandidates(1);
                let Some(candidate) = candidates.firstObject() else {
                    continue;
                };
                let text = candidate.string().to_string();
                if text.trim().is_empty() {
                    continue;
                }
                let bbox = unsafe { observation.boundingBox() };
                let nx = bbox.origin.x;
                let ny = bbox.origin.y;
                let nw = bbox.size.width;
                let nh = bbox.size.height;
                if !nx.is_finite()
                    || !ny.is_finite()
                    || !nw.is_finite()
                    || !nh.is_finite()
                    || nw <= 0.0
                    || nh <= 0.0
                {
                    continue;
                }
                let frame_width = f64::from(frame.width);
                let frame_height = f64::from(frame.height);
                // Vision boxes are normalized with a bottom-left origin; convert
                // to the same top-left pixel coordinate space as FramePacket.
                boxes.push(crate::OcrBox {
                    text: text.trim().to_string(),
                    x: nx.clamp(0.0, 1.0) * frame_width,
                    y: (1.0 - (ny + nh).clamp(0.0, 1.0)) * frame_height,
                    width: (nw.clamp(0.0, 1.0) * frame_width).max(1.0),
                    height: (nh.clamp(0.0, 1.0) * frame_height).max(1.0),
                    confidence: candidate.confidence(),
                });
            }
        }
        boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
        boxes.truncate(240);
        Ok(boxes)
    }

    pub struct CaptureSession {
        stream: SCStream,
        ring: Arc<ObservationRing>,
        alive: Arc<AtomicBool>,
        pub geometry: CaptureGeometry,
        pub origin_x: i32,
        pub origin_y: i32,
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
        let frame = window.frame();
        start_filtered_stream(filter, frame.size.width, frame.size.height, config, ring)
    }

    /// Start a full-display ScreenCaptureKit stream (`CaptureTarget::PrimaryDisplay`
    /// or `CaptureTarget::Display(id)`). Our own `rt-hud` and `rt-overlay` windows
    /// use `NSWindowSharingNone`, so they are automatically excluded from capture.
    pub fn start_display_stream(
        display_id: Option<u32>,
        config: CaptureConfig,
        ring: Arc<ObservationRing>,
    ) -> anyhow::Result<CaptureSession> {
        let content = SCShareableContent::get()
            .map_err(|error| anyhow::anyhow!("SCShareableContent::get failed: {error}"))?;
        let display = match display_id {
            Some(id) => content
                .displays()
                .into_iter()
                .find(|d| d.display_id() == id)
                .ok_or_else(|| {
                    anyhow::anyhow!("display {id} is not in ScreenCaptureKit shareable content")
                })?,
            None => content
                .displays()
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("no displays available in ScreenCaptureKit"))?,
        };
        let filter = SCContentFilter::create()
            .with_display(&display)
            .with_excluding_windows(&[])
            .build();
        start_filtered_stream(
            filter,
            f64::from(display.width()),
            f64::from(display.height()),
            config,
            ring,
        )
    }

    fn start_filtered_stream(
        filter: SCContentFilter,
        fallback_width_points: f64,
        fallback_height_points: f64,
        config: CaptureConfig,
        ring: Arc<ObservationRing>,
    ) -> anyhow::Result<CaptureSession> {
        let scale = f64::from(filter.point_pixel_scale()).max(1.0);
        let rect = filter.content_rect();
        let (width_points, height_points) = if rect.size.width > 0.0 && rect.size.height > 0.0 {
            (rect.size.width, rect.size.height)
        } else {
            (fallback_width_points, fallback_height_points)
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
                tracing::warn!(%error, "capture stream stopped");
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
            origin_x: 0,
            origin_y: 0,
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
pub use macos::{start_display_stream, start_window_stream, CaptureSession};

#[cfg(target_os = "macos")]
pub fn start_capture(
    target: CaptureTarget,
    config: CaptureConfig,
    ring: std::sync::Arc<rt_core::ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    match target {
        CaptureTarget::Window(window_id) => start_window_stream(window_id, config, ring),
        CaptureTarget::PrimaryDisplay => start_display_stream(None, config, ring),
        CaptureTarget::Display(display_id) => start_display_stream(Some(display_id), config, ring),
    }
}

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
pub use windows::{start_capture, start_window_stream, CaptureSession};

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub struct CaptureSession {
    pub geometry: rt_core::CaptureGeometry,
    pub origin_x: i32,
    pub origin_y: i32,
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl CaptureSession {
    pub fn is_alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn alive_state(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.alive)
    }

    pub fn stop(self) {
        self.alive.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn start_window_stream(
    _window_id: u32,
    _config: CaptureConfig,
    _ring: std::sync::Arc<rt_core::ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    anyhow::bail!("continuous capture is currently implemented for macOS and Windows only")
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn start_capture(
    _target: CaptureTarget,
    _config: CaptureConfig,
    _ring: std::sync::Arc<rt_core::ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    anyhow::bail!("continuous capture is currently implemented for macOS and Windows only")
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

    #[test]
    fn nearest_scaling_duplicates_pixels_in_bgra_order() {
        let frame = FramePacket {
            sequence: 1,
            captured_at: Instant::now(),
            received_at: Instant::now(),
            width: 2,
            height: 1,
            geometry: CaptureGeometry {
                output_width: 2,
                output_height: 1,
                native_width: 2.0,
                native_height: 1.0,
            },
            digest: 0,
            bgra: Arc::new(vec![1, 2, 3, 4, 5, 6, 7, 8]),
        };
        let scaled = scale_frame_nearest(&frame, 2).unwrap();
        assert_eq!((scaled.width, scaled.height), (4, 2));
        assert_eq!(
            scaled.bgra.as_slice(),
            &[
                1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8, 5, 6, 7, 8, //
                1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8, 5, 6, 7, 8,
            ]
        );
    }
}
