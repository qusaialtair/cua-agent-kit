// SPDX-License-Identifier: MIT

use crate::{CaptureConfig, CaptureTarget};
use rt_core::{frame_digest, CaptureGeometry, ObservationRing};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

pub struct CaptureSession {
    ring: Arc<ObservationRing>,
    alive: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub geometry: CaptureGeometry,
}

impl CaptureSession {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn alive_state(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.alive)
    }

    pub fn stop(mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.alive.store(false, Ordering::Relaxed);
        self.ring.mark_stream_dead();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.alive.store(false, Ordering::Relaxed);
        self.ring.mark_stream_dead();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn start_window_stream(
    _window_id: u32,
    config: CaptureConfig,
    ring: Arc<ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    start_capture(CaptureTarget::PrimaryDisplay, config, ring)
}

pub fn start_capture(
    target: CaptureTarget,
    config: CaptureConfig,
    ring: Arc<ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    let display_index = match target {
        CaptureTarget::PrimaryDisplay => 0u32,
        CaptureTarget::Display(idx) => idx,
        CaptureTarget::Window(_) => 0u32,
    };

    let (device, context, mut duplication, native_width, native_height) =
        init_duplication(display_index)?;

    let output_width = native_width.min(config.max_width.max(1));
    let output_height = ((f64::from(native_height) / f64::from(native_width.max(1)))
        * f64::from(output_width))
    .max(1.0)
    .round() as u32;
    let geometry = CaptureGeometry {
        output_width,
        output_height,
        native_width: f64::from(native_width),
        native_height: f64::from(native_height),
    };

    let alive = Arc::new(AtomicBool::new(true));
    let stopped = Arc::new(AtomicBool::new(false));
    let thread_ring = Arc::clone(&ring);
    let thread_alive = Arc::clone(&alive);
    let thread_stopped = Arc::clone(&stopped);
    let frame_interval = Duration::from_secs_f64(1.0 / f64::from(config.fps.max(1)));

    let thread = std::thread::Builder::new()
        .name("rt-capture-dxgi".to_owned())
        .spawn(move || {
            let mut staging: Option<ID3D11Texture2D> = None;
            let mut reacquired = false;
            while !thread_stopped.load(Ordering::Relaxed) {
                let tick = Instant::now();
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;
                let hr = unsafe { duplication.AcquireNextFrame(50, &mut frame_info, &mut resource) };
                match hr {
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        thread_ring.note_verified_unchanged();
                        continue;
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST && !reacquired => {
                        reacquired = true;
                        tracing::warn!("DXGI duplication access lost; re-acquiring once");
                        if let Ok((_d, _c, new_dup, _w, _h)) = init_duplication(display_index) {
                            duplication = new_dup;
                            staging = None;
                            continue;
                        }
                        thread_alive.store(false, Ordering::Relaxed);
                        thread_ring.mark_stream_dead();
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "DXGI AcquireNextFrame failed");
                        thread_alive.store(false, Ordering::Relaxed);
                        thread_ring.mark_stream_dead();
                        break;
                    }
                    Ok(()) => {
                        reacquired = false;
                        // GPU dirty-rect / present gate: skip unchanged frames
                        if frame_info.LastPresentTime == 0
                            && frame_info.TotalMetadataBufferSize == 0
                        {
                            unsafe {
                                let _ = duplication.ReleaseFrame();
                            }
                            thread_ring.note_verified_unchanged();
                            continue;
                        }
                        if let Some(res) = resource {
                            if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                                copy_and_publish(
                                    &device,
                                    &context,
                                    &tex,
                                    &mut staging,
                                    geometry,
                                    &thread_ring,
                                );
                            }
                        }
                        unsafe {
                            let _ = duplication.ReleaseFrame();
                        }
                    }
                }
                let elapsed = tick.elapsed();
                if elapsed < frame_interval {
                    std::thread::sleep(frame_interval - elapsed);
                }
            }
            thread_alive.store(false, Ordering::Relaxed);
        })?;

    Ok(CaptureSession {
        ring,
        alive,
        stopped,
        thread: Some(thread),
        geometry,
    })
}

fn init_duplication(
    display_index: u32,
) -> anyhow::Result<(
    ID3D11Device,
    ID3D11DeviceContext,
    IDXGIOutputDuplication,
    u32,
    u32,
)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device = device.ok_or_else(|| anyhow::anyhow!("D3D11CreateDevice returned null device"))?;
    let context =
        context.ok_or_else(|| anyhow::anyhow!("D3D11CreateDevice returned null context"))?;
    let dxgi_device: IDXGIDevice = device.cast()?;
    let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter()? };
    let output = unsafe { adapter.EnumOutputs(display_index)? };
    let desc = unsafe { output.GetDesc()? };
    let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(1) as u32;
    let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(1) as u32;
    let output1: IDXGIOutput1 = output.cast()?;
    let duplication = unsafe { output1.DuplicateOutput(&device)? };
    Ok((device, context, duplication, width, height))
}

fn copy_and_publish(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    staging_slot: &mut Option<ID3D11Texture2D>,
    geometry: CaptureGeometry,
    ring: &ObservationRing,
) {
    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src.GetDesc(&mut src_desc) };
    let needs_staging = staging_slot.as_ref().is_none_or(|s| {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { s.GetDesc(&mut d) };
        d.Width != src_desc.Width || d.Height != src_desc.Height
    });
    if needs_staging {
        let mut desc = src_desc;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut created: Option<ID3D11Texture2D> = None;
        if unsafe { device.CreateTexture2D(&desc, None, Some(&mut created)) }.is_err() {
            return;
        }
        *staging_slot = created;
    }
    let Some(staging) = staging_slot.as_ref() else {
        return;
    };
    unsafe { context.CopyResource(staging, src) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    if unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.is_err() {
        return;
    }
    let out_w = geometry.output_width as usize;
    let out_h = geometry.output_height as usize;
    let src_w = src_desc.Width as usize;
    let src_h = src_desc.Height as usize;
    let row_pitch = mapped.RowPitch as usize;
    let base = mapped.pData as *const u8;
    let mut packed = vec![0u8; out_w * out_h * 4];
    for oy in 0..out_h {
        let sy = (oy * src_h) / out_h.max(1);
        for ox in 0..out_w {
            let sx = (ox * src_w) / out_w.max(1);
            let src_off = sy * row_pitch + sx * 4;
            let dst_off = (oy * out_w + ox) * 4;
            unsafe {
                std::ptr::copy_nonoverlapping(base.add(src_off), packed.as_mut_ptr().add(dst_off), 4);
            }
        }
    }
    unsafe { context.Unmap(staging, 0) };

    let digest = frame_digest(&packed);
    let unchanged = ring.latest().is_some_and(|latest| {
        latest.digest == digest
            && latest.width == geometry.output_width
            && latest.height == geometry.output_height
    });
    if unchanged {
        ring.note_verified_unchanged();
        return;
    }
    ring.publish_frame(
        geometry.output_width,
        geometry.output_height,
        geometry,
        digest,
        Arc::new(packed),
        Instant::now(),
    );
}
