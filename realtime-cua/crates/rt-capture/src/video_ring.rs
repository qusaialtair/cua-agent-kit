// SPDX-License-Identifier: MIT

//! In-memory rolling video micro-clip buffer.
//!
//! The realtime shell needs short visual evidence clips for the planner
//! without ever touching disk: buffered JPEG frames are muxed straight into a
//! fragmented H.264 MP4 through an `ffmpeg` stdin->stdout pipe. Every stage is
//! memory-only — no temp files, no scratch directories, no cleanup races.

use anyhow::Context;
use std::collections::VecDeque;
use std::io::Write;
use std::process::Stdio;

/// Tuning for the rolling micro-clip window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoClipConfig {
    /// Maximum number of JPEG frames retained in the rolling window.
    pub max_frames: usize,
    /// Frame rate assigned to the encoded clip (frames per second).
    pub encode_fps: u32,
    /// Capture/refresh rate the window tracks against.
    pub target_fps: f64,
}

impl Default for VideoClipConfig {
    fn default() -> Self {
        Self {
            max_frames: 6,
            encode_fps: 2,
            target_fps: 1.0,
        }
    }
}

/// Bounded memory-only rolling buffer of JPEG frames that can be muxed into a
/// fragmented MP4 on demand. Oldest frames fall off the front once
/// `max_frames` is exceeded; nothing is ever written to disk.
#[derive(Clone, Debug)]
pub struct RollingVideoRing {
    config: VideoClipConfig,
    frames: VecDeque<Vec<u8>>,
}

impl Default for RollingVideoRing {
    fn default() -> Self {
        Self::new(VideoClipConfig::default())
    }
}

impl RollingVideoRing {
    pub fn new(config: VideoClipConfig) -> Self {
        Self {
            config,
            frames: VecDeque::new(),
        }
    }

    pub fn config(&self) -> &VideoClipConfig {
        &self.config
    }

    /// Buffer one JPEG frame, dropping the oldest frame when the window is
    /// already full. The cap is the `max_frames` configured at construction.
    pub fn push_jpeg(&mut self, jpeg: Vec<u8>) {
        let capacity = self.config.max_frames.max(1);
        self.frames.push_back(jpeg);
        while self.frames.len() > capacity {
            self.frames.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    pub fn latest_jpeg(&self) -> Option<&[u8]> {
        self.frames.back().map(Vec::as_slice)
    }

    /// Mux the buffered JPEG frames into a fragmented H.264 MP4 in memory.
    /// At least two frames are required so the clip has real motion.
    pub fn encode_mp4(&self) -> anyhow::Result<Vec<u8>> {
        if self.frames.len() < 2 {
            anyhow::bail!(
                "encode_mp4 requires at least 2 buffered frames, got {}",
                self.frames.len()
            );
        }
        let jpegs: Vec<Vec<u8>> = self.frames.iter().cloned().collect();
        Self::encode_mp4_from_jpegs(&jpegs, self.config.encode_fps)
    }

    /// Encode decoded JPEG frames into a fragmented MP4 entirely in memory by
    /// piping them through `ffmpeg` (stdin -> stdout). The writer runs on its
    /// own thread so a payload larger than the OS pipe buffer can never
    /// deadlock against ffmpeg's encoder.
    pub fn encode_mp4_from_jpegs(
        jpegs: &[Vec<u8>],
        encode_fps: u32,
    ) -> anyhow::Result<Vec<u8>> {
        if jpegs.is_empty() {
            anyhow::bail!("encode_mp4_from_jpegs requires at least one frame");
        }
        let payload: Vec<u8> = jpegs.iter().flatten().copied().collect();
        let fps = encode_fps.max(1).to_string();
        let args = [
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-framerate",
            fps.as_str(),
            "-i",
            "pipe:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-crf",
            "28",
            "-threads",
            "4",
            "-pix_fmt",
            "yuv420p",
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ];
        let mp4 = run_ffmpeg_pipe(&args, payload)?;
        validate_fragmented_mp4(&mp4)?;
        Ok(mp4)
    }

    /// Encode raw tightly packed BGRA frames into a fragmented MP4 in memory
    /// using the same stdin->stdout pipe pattern as the JPEG path. All frames
    /// must share one `width x height` geometry. Zero disk writes.
    pub fn encode_mp4_from_bgra(
        frames: &[&rt_core::FramePacket],
        encode_fps: u32,
    ) -> anyhow::Result<Vec<u8>> {
        let Some(first) = frames.first() else {
            anyhow::bail!("encode_mp4_from_bgra requires at least one frame");
        };
        let (width, height) = (first.width, first.height);
        if width == 0 || height == 0 {
            anyhow::bail!("encode_mp4_from_bgra received an empty frame");
        }
        for frame in frames {
            if frame.width != width || frame.height != height {
                anyhow::bail!(
                    "encode_mp4_from_bgra requires identical frame geometry, got {}x{} and {}x{}",
                    first.width,
                    first.height,
                    frame.width,
                    frame.height
                );
            }
            let expected = width as usize * height as usize * 4;
            if frame.bgra.len() != expected {
                anyhow::bail!(
                    "encode_mp4_from_bgra frame {} has {} bytes, expected {}",
                    frame.sequence,
                    frame.bgra.len(),
                    expected
                );
            }
        }
        let payload: Vec<u8> = frames
            .iter()
            .flat_map(|frame| frame.bgra.iter().copied())
            .collect();
        let fps = encode_fps.max(1).to_string();
        let size = format!("{width}x{height}");
        let args = [
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-s",
            size.as_str(),
            "-r",
            fps.as_str(),
            "-i",
            "pipe:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-crf",
            "28",
            "-threads",
            "4",
            "-pix_fmt",
            "yuv420p",
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ];
        let mp4 = run_ffmpeg_pipe(&args, payload)?;
        validate_fragmented_mp4(&mp4)?;
        Ok(mp4)
    }

    /// Probe whether an `ffmpeg` binary is usable, without touching stdin,
    /// stdout, or stderr streams.
    pub fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// Feed `payload` into `ffmpeg`'s stdin from a dedicated writer thread, drain
/// stdout and stderr via `wait_with_output`, and return the raw MP4 bytes.
fn run_ffmpeg_pipe(args: &[&str], payload: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    let mut child = std::process::Command::new("ffmpeg")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn ffmpeg (is it installed and on PATH?)")?;
    let mut stdin = child
        .stdin
        .take()
        .context("ffmpeg stdin pipe was not available")?;
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&payload)?;
        // Closing stdin is the EOF signal that lets ffmpeg finish muxing.
        stdin.flush()?;
        drop(stdin);
        Ok(())
    });

    // wait_with_output drains both stdout and stderr concurrently, so the
    // child can never block on a full pipe while the writer feeds stdin.
    let output = child
        .wait_with_output()
        .context("failed to wait for ffmpeg")?;
    let write_result = writer
        .join()
        .map_err(|_| anyhow::anyhow!("ffmpeg stdin writer thread panicked"))?;
    if !output.status.success() {
        anyhow::bail!(
            "ffmpeg exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if let Err(error) = write_result {
        anyhow::bail!("failed to write frames into ffmpeg stdin: {error}");
    }
    Ok(output.stdout)
}

/// A fragmented MP4 always opens with an `ftyp` box; accept `moov` too so
/// non-fragmented encoders still validate.
fn validate_fragmented_mp4(mp4: &[u8]) -> anyhow::Result<()> {
    if mp4.is_empty() {
        anyhow::bail!("ffmpeg produced an empty MP4");
    }
    if !mp4.windows(4).any(|window| window == b"ftyp")
        && !mp4.windows(4).any(|window| window == b"moov")
    {
        anyhow::bail!("ffmpeg output is not a valid MP4 (no ftyp or moov box)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rt_core::{CaptureGeometry, FramePacket};
    use std::sync::Arc;
    use std::time::Instant;

    fn tiny_frame(sequence: u64, color: [u8; 4]) -> FramePacket {
        let mut bgra = vec![0u8; 8 * 8 * 4];
        for pixel in bgra.chunks_mut(4) {
            pixel.copy_from_slice(&color);
        }
        FramePacket {
            sequence,
            captured_at: Instant::now(),
            received_at: Instant::now(),
            width: 8,
            height: 8,
            geometry: CaptureGeometry {
                output_width: 8,
                output_height: 8,
                native_width: 8.0,
                native_height: 8.0,
            },
            digest: sequence,
            bgra: Arc::new(bgra),
        }
    }

    #[test]
    fn rolling_ring_caps_capacity_and_tracks_latest() {
        let config = VideoClipConfig {
            max_frames: 3,
            encode_fps: 2,
            target_fps: 1.0,
        };
        let mut ring = RollingVideoRing::new(config);
        assert!(ring.is_empty());
        ring.push_jpeg(vec![1]);
        ring.push_jpeg(vec![2]);
        ring.push_jpeg(vec![3]);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.latest_jpeg(), Some(&[3][..]));
        // A fourth frame must evict the oldest one, keeping the window bounded.
        ring.push_jpeg(vec![4]);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.latest_jpeg(), Some(&[4][..]));
        ring.push_jpeg(vec![5]);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.latest_jpeg(), Some(&[5][..]));
        ring.clear();
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.latest_jpeg(), None);
    }

    #[test]
    fn encode_mp4_rejects_fewer_than_two_frames() {
        let mut ring = RollingVideoRing::new(VideoClipConfig::default());
        let error = ring.encode_mp4().unwrap_err();
        assert!(error.to_string().contains("at least 2"));
        ring.push_jpeg(vec![0xff, 0xd8]);
        let error = ring.encode_mp4().unwrap_err();
        assert!(error.to_string().contains("at least 2"));
    }

    #[test]
    fn encode_mp4_from_jpegs_produces_valid_mp4_when_ffmpeg_installed() {
        if !RollingVideoRing::ffmpeg_available() {
            eprintln!("skipping: ffmpeg is not installed");
            return;
        }
        let frames = [
            tiny_frame(1, [255, 0, 0, 255]),
            tiny_frame(2, [0, 255, 0, 255]),
            tiny_frame(3, [0, 0, 255, 255]),
        ];
        let jpegs: Vec<Vec<u8>> = frames
            .iter()
            .map(|frame| crate::encode_frame_jpeg(frame, 80).unwrap())
            .collect();
        let mp4 = RollingVideoRing::encode_mp4_from_jpegs(&jpegs, 2).unwrap();
        assert!(mp4.len() > 500, "MP4 too small: {} bytes", mp4.len());
        assert!(
            mp4.windows(4).any(|window| window == b"ftyp"),
            "MP4 lacks an ftyp box"
        );
    }

    #[test]
    fn encode_mp4_from_bgra_rejects_mixed_geometry() {
        let a = tiny_frame(1, [1, 2, 3, 255]);
        let b = tiny_frame(2, [4, 5, 6, 255]);
        let mut mismatched = tiny_frame(3, [7, 8, 9, 255]);
        mismatched.width = 9;
        let error = RollingVideoRing::encode_mp4_from_bgra(&[&a, &b, &mismatched], 2).unwrap_err();
        assert!(error.to_string().contains("geometry"));
    }
}