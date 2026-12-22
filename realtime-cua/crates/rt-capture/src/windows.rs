// SPDX-License-Identifier: MIT

use crate::{CaptureConfig, CaptureTarget};
use rt_core::{frame_digest, CaptureGeometry, ObservationRing};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

static DPI_INIT: Once = Once::new();

/// Ensures the current process uses Per-Monitor-V2 DPI awareness so Win32
/// `GetSystemMetrics`, DXGI Desktop Duplication, `SendInput`, and overlay HWNDs
/// all operate in identical physical screen coordinates across scaled displays.
pub fn prepare_window_server() -> anyhow::Result<()> {
    DPI_INIT.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl MonitorRect {
    pub fn primary_fallback() -> Self {
        let _ = prepare_window_server();
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN).max(1) as u32;
            let h = GetSystemMetrics(SM_CYSCREEN).max(1) as u32;
            Self {
                left: 0,
                top: 0,
                width: w,
                height: h,
            }
        }
    }
}

pub struct CaptureSession {
    ring: Arc<ObservationRing>,
    alive: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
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

fn compute_geometry(rect: MonitorRect, max_width: u32) -> CaptureGeometry {
    let output_width = rect.width.min(max_width.max(1)).max(1);
    let output_height = ((f64::from(rect.height) / f64::from(rect.width.max(1)))
        * f64::from(output_width))
    .max(1.0)
    .round() as u32;
    CaptureGeometry {
        output_width,
        output_height,
        native_width: f64::from(rect.width),
        native_height: f64::from(rect.height),
    }
}

pub fn start_capture(
    target: CaptureTarget,
    config: CaptureConfig,
    ring: Arc<ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    let _ = prepare_window_server();
    let requested_display = match target {
        CaptureTarget::PrimaryDisplay | CaptureTarget::Window(_) => None,
        CaptureTarget::Display(idx) => Some(idx),
    };

    match init_duplication(requested_display) {
        Ok(dup) => start_dxgi_thread(dup, requested_display, config, ring),
        Err(err) => {
            tracing::warn!(
                %err,
                "DXGI Desktop Duplication unavailable; falling back to GDI screen capture"
            );
            start_gdi_thread(MonitorRect::primary_fallback(), config, ring)
        }
    }
}

struct DxgiState {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    rect: MonitorRect,
}

fn start_dxgi_thread(
    mut state: DxgiState,
    requested_display: Option<u32>,
    config: CaptureConfig,
    ring: Arc<ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    let geometry = compute_geometry(state.rect, config.max_width);
    let origin_x = state.rect.left;
    let origin_y = state.rect.top;

    // Seed the ring immediately with a GDI snapshot so static desktops have a
    // valid observation_epoch on frame 0 without waiting for the next DWM present.
    if let Some(initial) = capture_gdi_rect(state.rect, geometry) {
        publish_packed(initial, geometry, &ring);
    }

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
            let mut consecutive_reacquires = 0u32;
            let mut published_dxgi_frame = false;

            while !thread_stopped.load(Ordering::Relaxed) {
                let tick = Instant::now();
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;
                let hr = unsafe {
                    state
                        .duplication
                        .AcquireNextFrame(16, &mut frame_info, &mut resource)
                };
                match hr {
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        thread_ring.note_verified_unchanged();
                        continue;
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST && consecutive_reacquires < 3 => {
                        consecutive_reacquires += 1;
                        tracing::warn!(
                            attempt = consecutive_reacquires,
                            "DXGI duplication access lost; re-acquiring device + duplication"
                        );
                        std::thread::sleep(Duration::from_millis(50));
                        match init_duplication(requested_display) {
                            Ok(fresh) => {
                                state = fresh;
                                staging = None;
                                published_dxgi_frame = false;
                                continue;
                            }
                            Err(re_err) => {
                                tracing::warn!(
                                    %re_err,
                                    "DXGI re-acquire failed; falling back to GDI loop"
                                );
                                run_gdi_loop(
                                    state.rect,
                                    geometry,
                                    frame_interval,
                                    &thread_ring,
                                    &thread_stopped,
                                );
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "DXGI AcquireNextFrame failed; falling back to GDI loop"
                        );
                        run_gdi_loop(
                            state.rect,
                            geometry,
                            frame_interval,
                            &thread_ring,
                            &thread_stopped,
                        );
                        break;
                    }
                    Ok(()) => {
                        consecutive_reacquires = 0;
                        // Skip metadata-only / cursor-only frames ONLY after at
                        // least one real DXGI frame has landed.
                        if published_dxgi_frame
                            && frame_info.LastPresentTime == 0
                            && frame_info.TotalMetadataBufferSize == 0
                        {
                            unsafe {
                                let _ = state.duplication.ReleaseFrame();
                            }
                            thread_ring.note_verified_unchanged();
                            continue;
                        }
                        let packed = resource.and_then(|res| {
                            res.cast::<ID3D11Texture2D>().ok().and_then(|tex| {
                                copy_downscaled_bgra(
                                    &state.device,
                                    &state.context,
                                    &tex,
                                    &mut staging,
                                    geometry,
                                )
                            })
                        });
                        // Release the DXGI frame immediately before hashing/publishing.
                        unsafe {
                            let _ = state.duplication.ReleaseFrame();
                        }
                        if let Some(bgra) = packed {
                            published_dxgi_frame = true;
                            publish_packed(bgra, geometry, &thread_ring);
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
        origin_x,
        origin_y,
    })
}

fn start_gdi_thread(
    rect: MonitorRect,
    config: CaptureConfig,
    ring: Arc<ObservationRing>,
) -> anyhow::Result<CaptureSession> {
    let geometry = compute_geometry(rect, config.max_width);
    if let Some(initial) = capture_gdi_rect(rect, geometry) {
        publish_packed(initial, geometry, &ring);
    }

    let alive = Arc::new(AtomicBool::new(true));
    let stopped = Arc::new(AtomicBool::new(false));
    let thread_ring = Arc::clone(&ring);
    let thread_alive = Arc::clone(&alive);
    let thread_stopped = Arc::clone(&stopped);
    let frame_interval = Duration::from_secs_f64(1.0 / f64::from(config.fps.max(1)));

    let thread = std::thread::Builder::new()
        .name("rt-capture-gdi".to_owned())
        .spawn(move || {
            run_gdi_loop(rect, geometry, frame_interval, &thread_ring, &thread_stopped);
            thread_alive.store(false, Ordering::Relaxed);
        })?;

    Ok(CaptureSession {
        ring,
        alive,
        stopped,
        thread: Some(thread),
        geometry,
        origin_x: rect.left,
        origin_y: rect.top,
    })
}

fn run_gdi_loop(
    rect: MonitorRect,
    geometry: CaptureGeometry,
    frame_interval: Duration,
    ring: &ObservationRing,
    stopped: &AtomicBool,
) {
    while !stopped.load(Ordering::Relaxed) {
        let tick = Instant::now();
        if let Some(bgra) = capture_gdi_rect(rect, geometry) {
            publish_packed(bgra, geometry, ring);
        }
        let elapsed = tick.elapsed();
        if elapsed < frame_interval {
            std::thread::sleep(frame_interval - elapsed);
        }
    }
}

/// Enumerates DXGI adapters and outputs to locate either the exact requested
/// display index or the true Windows primary monitor (`left == 0 && top == 0`),
/// which may NOT be output 0 on multi-monitor layouts where a secondary monitor
/// sits to the left of the primary.
fn init_duplication(requested_display: Option<u32>) -> anyhow::Result<DxgiState> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };

    let mut fallback_candidate: Option<(IDXGIAdapter1, u32, MonitorRect)> = None;
    let mut global_index = 0u32;

    let mut adapter_idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        adapter_idx += 1;
        let mut output_idx = 0u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            let desc = unsafe { output.GetDesc()? };
            let r = desc.DesktopCoordinates;
            let rect = MonitorRect {
                left: r.left,
                top: r.top,
                width: (r.right - r.left).max(1) as u32,
                height: (r.bottom - r.top).max(1) as u32,
            };
            let is_match = match requested_display {
                Some(idx) => global_index == idx,
                None => rect.left == 0 && rect.top == 0,
            };
            if is_match {
                return create_duplication_for(&adapter, output_idx, rect);
            }
            if fallback_candidate.is_none() {
                fallback_candidate = Some((adapter.clone(), output_idx, rect));
            }
            global_index += 1;
            output_idx += 1;
        }
    }

    if let Some((adapter, output_idx, rect)) = fallback_candidate {
        return create_duplication_for(&adapter, output_idx, rect);
    }
    anyhow::bail!("no DXGI display outputs found")
}

fn create_duplication_for(
    adapter: &IDXGIAdapter1,
    output_idx: u32,
    rect: MonitorRect,
) -> anyhow::Result<DxgiState> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    unsafe {
        // When specifying an explicit IDXGIAdapter1, DriverType must be D3D_DRIVER_TYPE_UNKNOWN.
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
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
    let output = unsafe { adapter.EnumOutputs(output_idx)? };
    let output1: IDXGIOutput1 = output.cast()?;
    let duplication = unsafe { output1.DuplicateOutput(&device)? };
    tracing::info!(
        left = rect.left,
        top = rect.top,
        width = rect.width,
        height = rect.height,
        "DXGI Desktop Duplication initialized"
    );
    Ok(DxgiState {
        device,
        context,
        duplication,
        rect,
    })
}

fn copy_downscaled_bgra(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    staging_slot: &mut Option<ID3D11Texture2D>,
    geometry: CaptureGeometry,
) -> Option<Vec<u8>> {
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
            return None;
        }
        *staging_slot = created;
    }
    let staging = staging_slot.as_ref()?;
    unsafe { context.CopyResource(staging, src) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    if unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.is_err() {
        return None;
    }

    let packed = downscale_bgra_strided(
        mapped.pData as *const u8,
        src_desc.Width as usize,
        src_desc.Height as usize,
        mapped.RowPitch as usize,
        geometry.output_width as usize,
        geometry.output_height as usize,
    );
    unsafe { context.Unmap(staging, 0) };
    Some(packed)
}

fn capture_gdi_rect(rect: MonitorRect, geometry: CaptureGeometry) -> Option<Vec<u8>> {
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: rect.width as i32,
                biHeight: -(rect.height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        };
        let old_obj = SelectObject(mem_dc, dib);
        let blt_ok = BitBlt(
            mem_dc,
            0,
            0,
            rect.width as i32,
            rect.height as i32,
            screen_dc,
            rect.left,
            rect.top,
            SRCCOPY,
        )
        .is_ok();

        let packed = if blt_ok && !bits_ptr.is_null() {
            Some(downscale_bgra_strided(
                bits_ptr as *const u8,
                rect.width as usize,
                rect.height as usize,
                (rect.width as usize) * 4,
                geometry.output_width as usize,
                geometry.output_height as usize,
            ))
        } else {
            None
        };

        SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        packed
    }
}

fn downscale_bgra_strided(
    base: *const u8,
    src_w: usize,
    src_h: usize,
    row_pitch: usize,
    out_w: usize,
    out_h: usize,
) -> Vec<u8> {
    let mut packed = vec![0u8; out_w * out_h * 4];
    if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
        return packed;
    }
    // Precompute source X offsets once instead of dividing inside the inner pixel loop.
    let sx_offsets: Vec<usize> = (0..out_w).map(|ox| ((ox * src_w) / out_w) * 4).collect();
    for oy in 0..out_h {
        let sy = (oy * src_h) / out_h;
        let src_row = sy * row_pitch;
        let dst_row = oy * out_w * 4;
        for (ox, &sx_off) in sx_offsets.iter().enumerate() {
            let dst_off = dst_row + ox * 4;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    base.add(src_row + sx_off),
                    packed.as_mut_ptr().add(dst_off),
                    4,
                );
            }
        }
    }
    packed
}

fn publish_packed(packed: Vec<u8>, geometry: CaptureGeometry, ring: &ObservationRing) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_geometry_preserves_aspect_and_caps_width() {
        let rect = MonitorRect {
            left: 0,
            top: 0,
            width: 2560,
            height: 1440,
        };
        let geom = compute_geometry(rect, 1280);
        assert_eq!(geom.output_width, 1280);
        assert_eq!(geom.output_height, 720);
        assert_eq!(geom.native_width, 2560.0);
        assert_eq!(geom.native_height, 1440.0);
    }

    #[test]
    fn downscale_bgra_strided_handles_row_padding() {
        // 4x2 source with 20-byte row pitch (4 bytes padding per row)
        let mut src = vec![0u8; 40];
        // pixel (0,0) = red, (2,0) = green
        src[0..4].copy_from_slice(&[0, 0, 255, 255]);
        src[8..12].copy_from_slice(&[0, 255, 0, 255]);
        // row 1 starts at offset 20: (0,1) = blue, (2,1) = white
        src[20..24].copy_from_slice(&[255, 0, 0, 255]);
        src[28..32].copy_from_slice(&[255, 255, 255, 255]);

        let out = downscale_bgra_strided(src.as_ptr(), 4, 2, 20, 2, 2);
        assert_eq!(&out[0..4], &[0, 0, 255, 255]);
        assert_eq!(&out[4..8], &[0, 255, 0, 255]);
        assert_eq!(&out[8..12], &[255, 0, 0, 255]);
        assert_eq!(&out[12..16], &[255, 255, 255, 255]);
    }
}
