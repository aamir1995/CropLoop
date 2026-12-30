//! Windows Graphics Capture backend (M3), from the Spike 3 probe.
//!
//! Captures the primary monitor as a source stream; the dynamic
//! crop is applied per frame with `CopySubresourceRegion` of just
//! the crop box into a staging texture (GPU-side crop), then a
//! measured CPU row copy out of the mapped staging texture.
//!
//! Timestamps come from the frame's `SystemRelativeTime`
//! (QueryPerformanceCounter-based, 100 ns units) relative to a
//! QPC origin taken at `start`, clamped non-decreasing.
//!
//! Display disconnect / resize: the capture item's `Closed` event
//! and any `ContentSize` change set `StopReason::DisplayChanged`
//! (or `SourceClosed`); `next_frame` then returns `SourceLost` so
//! the record flow stops cleanly and saves the take (plan §6).
//! We deliberately do not recreate the pool mid-take: a changed
//! display means the region mapping is no longer trustworthy.

use crate::{
    is_all_black, BorderPreference, BorderStatus, CaptureBackend, CaptureConfig, CaptureError,
    CaptureStats, Frame, FrameFlags, PtsTracker, SourceInfo, StopReason,
};
use croploop_core::Region;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{factory, Interface, HSTRING};
use windows::Foundation::{AsyncStatus, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, HMONITOR, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowDisplayAffinity, RegisterClassW,
    SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPED,
};

struct Session {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item_size: (u32, u32),
    closed: Arc<AtomicBool>,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    pts: PtsTracker,
}

pub struct WgcBackend {
    crop: Region,
    cursor_enabled: bool,
    border_status: BorderStatus,
    source: SourceInfo,
    /// Primary monitor rect in screen coordinates; M4 converts the
    /// frame's screen region to source-relative crop with this.
    pub monitor_rect: Region,
    stats: CaptureStats,
    stop_reason: Option<StopReason>,
    session: Option<Session>,
}

impl Default for WgcBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl WgcBackend {
    pub fn new() -> Self {
        Self {
            crop: Region::new(0, 0, 800, 450),
            cursor_enabled: true,
            border_status: BorderStatus::NotRequested,
            source: SourceInfo::default(),
            monitor_rect: Region::new(0, 0, 0, 0),
            stats: CaptureStats::default(),
            stop_reason: None,
            session: None,
        }
    }

    fn fail_lost(&mut self, reason: StopReason, msg: &str) -> CaptureError {
        self.stop_reason = Some(reason);
        self.teardown();
        CaptureError::SourceLost(msg.into())
    }

    fn teardown(&mut self) {
        if let Some(s) = self.session.take() {
            let _ = s.session.Close();
            let _ = s.pool.Close();
        }
    }

    /// Attempt border removal on the live session. Consent is
    /// polled with a cap so a prompt can never hang recording;
    /// any refusal leaves the border and recording continues.
    fn try_remove_border(&mut self) -> BorderStatus {
        let Some(s) = &self.session else {
            return BorderStatus::Unavailable;
        };
        if s.session.IsBorderRequired().is_err() {
            return BorderStatus::Unsupported;
        }
        let op = match GraphicsCaptureAccess::RequestAccessAsync(
            GraphicsCaptureAccessKind::Borderless,
        ) {
            Ok(op) => op,
            Err(_) => return BorderStatus::Unavailable,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match op.Status() {
                Ok(AsyncStatus::Completed) => break,
                Ok(AsyncStatus::Started) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => return BorderStatus::Unavailable,
            }
        }
        match op.GetResults() {
            Ok(AppCapabilityAccessStatus::Allowed) => match s.session.SetIsBorderRequired(false) {
                Ok(()) => BorderStatus::Removed,
                Err(_) => BorderStatus::Unavailable,
            },
            Ok(AppCapabilityAccessStatus::DeniedByUser) => BorderStatus::ConsentDenied,
            Ok(AppCapabilityAccessStatus::NotDeclaredByApp) => BorderStatus::NotDeclaredByApp,
            Ok(AppCapabilityAccessStatus::DeniedBySystem) => BorderStatus::DeniedBySystem,
            _ => BorderStatus::Unavailable,
        }
    }

    /// Live border toggle for settings UI; returns the status.
    pub fn set_border_removed(&mut self, removed: bool) -> BorderStatus {
        if !removed {
            if let Some(s) = &self.session {
                let _ = s.session.SetIsBorderRequired(true);
            }
            self.border_status = BorderStatus::NotRequested;
        } else {
            self.border_status = self.try_remove_border();
        }
        self.border_status
    }
}

impl CaptureBackend for WgcBackend {
    fn name(&self) -> &'static str {
        "Windows Graphics Capture"
    }

    fn supports_cursor_toggle(&self) -> bool {
        true // IsCursorCaptureEnabled, Windows 10 2004+ (plan floor)
    }

    fn start(&mut self, config: CaptureConfig) -> Result<(), CaptureError> {
        self.stop();
        self.crop = config.crop;
        self.cursor_enabled = config.cursor_enabled;
        self.stats = CaptureStats::default();
        self.stop_reason = None;
        self.border_status = BorderStatus::NotRequested;

        unsafe {
            // MTA; ignore "already initialized" style failures.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        match GraphicsCaptureSession::IsSupported() {
            Ok(true) => {}
            Ok(false) => {
                return Err(CaptureError::Unsupported(
                    "Windows Graphics Capture not supported on this system".into(),
                ))
            }
            Err(e) => return Err(CaptureError::Backend(format!("IsSupported: {e}"))),
        }

        let hmonitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        self.monitor_rect = monitor_rect(hmonitor);

        let (device, context) =
            create_d3d11().map_err(|e| CaptureError::Backend(format!("D3D11CreateDevice: {e}")))?;
        self.source = source_info(&device, hmonitor);

        let dxgi: IDXGIDevice = device
            .cast()
            .map_err(|e| CaptureError::Backend(format!("IDXGIDevice: {e}")))?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .map_err(|e| CaptureError::Backend(format!("Direct3D device: {e}")))?;
        let direct3d_device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| CaptureError::Backend(format!("IDirect3DDevice: {e}")))?;

        let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()
            .map_err(|e| CaptureError::Backend(format!("capture interop factory: {e}")))?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmonitor) }
            .map_err(|e| CaptureError::SourceLost(format!("CreateForMonitor: {e}")))?;
        let size = item
            .Size()
            .map_err(|e| CaptureError::Backend(format!("item Size: {e}")))?;
        let item_size = (size.Width.max(0) as u32, size.Height.max(0) as u32);
        if self.source.width == 0 {
            self.source.width = item_size.0;
            self.source.height = item_size.1;
        }

        let closed = Arc::new(AtomicBool::new(false));
        {
            let flag = closed.clone();
            let handler =
                TypedEventHandler::<GraphicsCaptureItem, windows::core::IInspectable>::new(
                    move |_, _| {
                        flag.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                );
            // Best-effort: ContentSize change detection below is
            // the backstop if event registration fails.
            let _ = item.Closed(&handler);
        }

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &direct3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| CaptureError::Backend(format!("CreateFreeThreaded: {e}")))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| CaptureError::Backend(format!("CreateCaptureSession: {e}")))?;

        self.session = Some(Session {
            device,
            context,
            pool,
            session,
            item_size,
            closed,
            staging: None,
            pts: PtsTracker::new(qpc_now_100ns()),
        });

        if let Some(s) = &self.session {
            // Cursor toggle before first frame so frame 1 honours it.
            let _ = s.session.SetIsCursorCaptureEnabled(config.cursor_enabled);
        }
        if config.border == BorderPreference::RemoveIfConsented {
            self.border_status = self.try_remove_border();
        }
        let s = self.session.as_ref().unwrap();
        s.session
            .StartCapture()
            .map_err(|e| CaptureError::Backend(format!("StartCapture: {e}")))?;
        // Origin at capture start, not session setup.
        if let Some(s) = &mut self.session {
            s.pts = PtsTracker::new(qpc_now_100ns());
        }
        Ok(())
    }

    fn stop(&mut self) {
        if self.session.is_some() && self.stop_reason.is_none() {
            self.stop_reason = Some(StopReason::User);
        }
        self.teardown();
    }

    fn set_crop(&mut self, crop: Region) {
        self.crop = crop;
    }

    fn set_cursor_enabled(&mut self, enabled: bool) -> Result<(), CaptureError> {
        self.cursor_enabled = enabled;
        if let Some(s) = &self.session {
            s.session
                .SetIsCursorCaptureEnabled(enabled)
                .map_err(|e| CaptureError::Backend(format!("SetIsCursorCaptureEnabled: {e}")))?;
        }
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, CaptureError> {
        if self.session.is_none() {
            return Err(match self.stop_reason {
                Some(StopReason::DisplayChanged) => {
                    CaptureError::SourceLost("display changed".into())
                }
                Some(StopReason::SourceClosed) => {
                    CaptureError::SourceLost("capture session closed".into())
                }
                _ => CaptureError::Backend("not started".into()),
            });
        }
        let deadline = Instant::now() + timeout;
        loop {
            let closed = self
                .session
                .as_ref()
                .map(|s| s.closed.load(Ordering::SeqCst))
                .unwrap_or(false);
            if closed {
                return Err(self.fail_lost(
                    StopReason::SourceClosed,
                    "capture item closed (display disconnect or session ended)",
                ));
            }
            let frame = {
                let s = self.session.as_ref().unwrap();
                s.pool.TryGetNextFrame()
            };
            match frame {
                Ok(frame) => {
                    self.stats.frames_received += 1;
                    return self.deliver(frame).map(Some);
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Ok(None); // static-screen tick
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    fn stats(&self) -> CaptureStats {
        self.stats
    }

    fn stop_reason(&self) -> Option<StopReason> {
        self.stop_reason
    }

    fn source_info(&self) -> SourceInfo {
        self.source.clone()
    }

    fn border_status(&self) -> BorderStatus {
        self.border_status
    }
}

impl WgcBackend {
    fn deliver(
        &mut self,
        frame: windows::Graphics::Capture::Direct3D11CaptureFrame,
    ) -> Result<Frame, CaptureError> {
        let content = frame
            .ContentSize()
            .map_err(|e| CaptureError::Backend(format!("ContentSize: {e}")))?;
        let content_size = (content.Width.max(0) as u32, content.Height.max(0) as u32);
        let item_size = self.session.as_ref().unwrap().item_size;
        if content_size != item_size {
            self.stats.frames_dropped += 1;
            return Err(self.fail_lost(
                StopReason::DisplayChanged,
                "capture content size changed (display resize/scale/disconnect)",
            ));
        }
        let raw_ts = frame.SystemRelativeTime().map(|t| t.Duration).unwrap_or(0);
        let surface = frame
            .Surface()
            .map_err(|e| CaptureError::Backend(format!("Surface: {e}")))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| CaptureError::Backend(format!("DxgiInterfaceAccess: {e}")))?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| CaptureError::Backend(format!("frame texture: {e}")))?;

        let crop = self
            .crop
            .clamped_to(Region::new(0, 0, content_size.0, content_size.1))
            .ok_or_else(|| CaptureError::Backend("crop outside capture source".into()))?;

        let started = Instant::now();
        let bgra = self.readback_crop(&texture, crop)?;
        let crop_us = started.elapsed().as_micros() as u64;
        self.stats.crop_total_us += crop_us;
        self.stats.crop_count += 1;
        self.stats.frames_delivered += 1;

        let pts = self.session.as_mut().unwrap().pts.pts(raw_ts);
        Ok(Frame {
            region: crop,
            pts,
            flags: FrameFlags {
                all_black: is_all_black(&bgra),
                hdr_source: self.source.hdr,
            },
            bgra,
        })
    }

    /// GPU crop box → staging texture → mapped CPU row copy.
    fn readback_crop(
        &mut self,
        texture: &ID3D11Texture2D,
        crop: Region,
    ) -> Result<Vec<u8>, CaptureError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let s = self.session.as_mut().unwrap();
        let needs_new = match &s.staging {
            Some((w, h, _)) => *w != crop.width || *h != crop.height,
            None => true,
        };
        if needs_new {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: crop.width,
                Height: crop.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: desc.SampleDesc,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe {
                s.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            }
            .map_err(|e| CaptureError::Backend(format!("staging texture: {e}")))?;
            s.staging = Some((crop.width, crop.height, staging.unwrap()));
        }
        let staging = &s.staging.as_ref().unwrap().2;
        let src_box = D3D11_BOX {
            left: crop.x as u32,
            top: crop.y as u32,
            front: 0,
            right: crop.x as u32 + crop.width,
            bottom: crop.y as u32 + crop.height,
            back: 1,
        };
        unsafe {
            s.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, texture, 0, Some(&src_box));
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            s.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| CaptureError::Backend(format!("Map staging: {e}")))?;
        let stride = mapped.RowPitch as usize;
        let row_bytes = crop.width as usize * 4;
        let mut bgra = vec![0u8; row_bytes * crop.height as usize];
        for row in 0..crop.height as usize {
            let src = unsafe {
                std::slice::from_raw_parts((mapped.pData as *const u8).add(row * stride), row_bytes)
            };
            bgra[row * row_bytes..(row + 1) * row_bytes].copy_from_slice(src);
        }
        unsafe { s.context.Unmap(staging, 0) };
        Ok(bgra)
    }
}

impl Drop for WgcBackend {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn qpc_now_100ns() -> i64 {
    let mut counter = 0i64;
    let mut freq = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    if freq <= 0 {
        return 0;
    }
    ((counter as i128 * 10_000_000) / freq as i128) as i64
}

fn monitor_rect(hmonitor: HMONITOR) -> Region {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        let r = info.rcMonitor;
        Region::new(
            r.left,
            r.top,
            (r.right - r.left) as u32,
            (r.bottom - r.top) as u32,
        )
    } else {
        Region::new(0, 0, 0, 0)
    }
}

fn create_d3d11() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    Ok((device.unwrap(), context.unwrap()))
}

/// HDR/colour info from the DXGI output matching `hmonitor`
/// (falls back to output 0). HDR = PQ (G2084) or HLG colour
/// space; frames still arrive BGRA8 (OS tone-maps), flagged only.
fn source_info(device: &ID3D11Device, hmonitor: HMONITOR) -> SourceInfo {
    let result = (|| -> windows::core::Result<SourceInfo> {
        let dxgi: IDXGIDevice = device.cast()?;
        let adapter = unsafe { dxgi.GetAdapter()? };
        let mut fallback = None;
        for i in 0..16 {
            let Ok(output) = (unsafe { adapter.EnumOutputs(i) }) else {
                break;
            };
            let Ok(output6) = output.cast::<IDXGIOutput6>() else {
                continue;
            };
            let desc = unsafe { output6.GetDesc1()? };
            let hdr = matches!(
                desc.ColorSpace,
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                    | DXGI_COLOR_SPACE_RGB_STUDIO_G2084_NONE_P2020
                    | DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020
                    | DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020
            );
            let info = SourceInfo {
                width: (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32,
                height: (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32,
                hdr,
                color_space: Some(format!("{:?}", desc.ColorSpace)),
                bits_per_color: Some(desc.BitsPerColor),
            };
            if desc.Monitor == hmonitor {
                return Ok(info);
            }
            fallback.get_or_insert(info);
        }
        Ok(fallback.unwrap_or_default())
    })();
    result.unwrap_or_default()
}

/// Exclude one of our windows from capture (frame toolbar, result
/// window) via `WDA_EXCLUDEFROMCAPTURE`. Returns the affinity read
/// back (17 when exclusion is active).
///
/// # Safety
/// `hwnd` must be a valid window handle owned by this process.
pub unsafe fn exclude_window_from_capture(
    hwnd: *mut std::ffi::c_void,
) -> Result<u32, CaptureError> {
    let hwnd = HWND(hwnd);
    SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
        .map_err(|e| CaptureError::Backend(format!("SetWindowDisplayAffinity: {e}")))?;
    let mut affinity = 0u32;
    GetWindowDisplayAffinity(hwnd, &mut affinity)
        .map_err(|e| CaptureError::Backend(format!("GetWindowDisplayAffinity: {e}")))?;
    Ok(affinity)
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Diagnostic: create a throwaway window, exclude it from capture,
/// read the affinity back, destroy it. Used by the CI self-test.
pub fn verify_own_window_exclusion() -> Result<u32, CaptureError> {
    unsafe {
        let instance = GetModuleHandleW(None)
            .map_err(|e| CaptureError::Backend(format!("GetModuleHandleW: {e}")))?;
        let class_name = HSTRING::from("CropLoopCaptureProbe");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: windows::core::PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hinstance: HINSTANCE = instance.into();
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            &class_name,
            &HSTRING::from("CropLoop capture probe"),
            WS_OVERLAPPED,
            0,
            0,
            200,
            100,
            None,
            None,
            hinstance,
            None,
        )
        .map_err(|e| CaptureError::Backend(format!("CreateWindowExW: {e}")))?;
        let result = exclude_window_from_capture(hwnd.0);
        let _ = DestroyWindow(hwnd);
        result
    }
}
