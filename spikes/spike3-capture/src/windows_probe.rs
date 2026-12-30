//! Windows: Windows Graphics Capture (WGC) of the primary monitor.
//!
//! Findings are data: every step records success or the verbatim error
//! and the probe keeps going where it can. Capture blocked in CI
//! (headless session, no interactive desktop) is
//! "blocked_by_environment", not a crash. Hard internal deadline:
//! frame polling stops after ~3 s regardless.

use crate::common;
use std::time::{Duration, Instant};
use windows::core::{factory, Interface, HSTRING};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetSystemMetrics,
    GetWindowDisplayAffinity, RegisterClassW, SetWindowDisplayAffinity, SM_CMONITORS,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW, WS_OVERLAPPED,
};

const CAPTURE_SECS: u64 = 3;

pub fn run() -> i32 {
    let mut report = common::Report::new("windows", "windows_graphics_capture");
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(&mut report))) {
        Ok(()) => {}
        Err(_) => {
            report.error("probe panicked (see stderr); treating as probe failure");
            report.verdict = "failed";
        }
    }
    common::emit(&report)
}

fn probe(report: &mut common::Report) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    // --- API surface -------------------------------------------------
    match GraphicsCaptureSession::IsSupported() {
        Ok(v) => report.finding_bool("wgc_is_supported", v),
        Err(e) => report.error(format!("GraphicsCaptureSession::IsSupported: {e}")),
    }
    report.finding_num("monitor_count", unsafe { GetSystemMetrics(SM_CMONITORS) });

    let hmonitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        let r: RECT = info.rcMonitor;
        report.finding_str(
            "primary_monitor_rect",
            &format!("{}x{} at ({},{})", r.right - r.left, r.bottom - r.top, r.left, r.top),
        );
    } else {
        report.error("GetMonitorInfoW(primary) failed");
    }

    // --- Own-window exclusion mechanism ------------------------------
    // Monitor capture includes our own windows; the product excludes
    // them with WDA_EXCLUDEFROMCAPTURE display affinity. Verify the
    // call is accepted on a real window of ours.
    match own_window_affinity() {
        Ok(affinity) => {
            report.finding_bool("own_window_exclude_from_capture_set", true);
            report.finding_num("own_window_display_affinity", affinity);
        }
        Err(e) => {
            report.finding_bool("own_window_exclude_from_capture_set", false);
            report.error(format!("SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE): {e}"));
        }
    }

    // --- D3D11 device --------------------------------------------------
    let (device, context) = match create_d3d11() {
        Ok(pair) => pair,
        Err(e) => {
            report.error(format!("D3D11CreateDevice: {e}"));
            report.verdict = "blocked_by_environment";
            report.note("no D3D11 device in this environment; capture not attempted");
            return;
        }
    };
    report_hdr(report, &device);

    let direct3d_device = match to_direct3d_device(&device) {
        Ok(d) => d,
        Err(e) => {
            report.error(format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"));
            report.verdict = "failed";
            return;
        }
    };

    // --- Capture item for primary monitor ------------------------------
    let item: GraphicsCaptureItem = match capture_item_for_monitor(hmonitor) {
        Ok(item) => item,
        Err(e) => {
            report.error(format!("IGraphicsCaptureItemInterop::CreateForMonitor: {e}"));
            report.verdict = "blocked_by_environment";
            report.note("could not create a capture item; likely no interactive desktop in CI");
            return;
        }
    };
    if let Ok(size) = item.Size() {
        report.finding_str("capture_item_size", &format!("{}x{}", size.Width, size.Height));
    }
    if let Ok(name) = item.DisplayName() {
        report.finding_str("capture_item_display_name", &name.to_string());
    }
    let item_size = item.Size().unwrap_or(SizeInt32 { Width: 1280, Height: 720 });

    // --- Frame pool + session -------------------------------------------
    let pool = match Direct3D11CaptureFramePool::CreateFreeThreaded(
        &direct3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        item_size,
    ) {
        Ok(pool) => pool,
        Err(e) => {
            report.error(format!("Direct3D11CaptureFramePool::CreateFreeThreaded: {e}"));
            report.verdict = "blocked_by_environment";
            return;
        }
    };
    let session = match pool.CreateCaptureSession(&item) {
        Ok(s) => s,
        Err(e) => {
            report.error(format!("CreateCaptureSession: {e}"));
            report.verdict = "blocked_by_environment";
            return;
        }
    };

    // Cursor capture toggle (Windows 10 2004+; the plan's floor).
    match session.SetIsCursorCaptureEnabled(false) {
        Ok(()) => {
            report.finding_bool("is_cursor_capture_enabled_settable", true);
            if let Ok(v) = session.IsCursorCaptureEnabled() {
                report.finding_bool("is_cursor_capture_enabled_after_set_false", v);
            }
            let _ = session.SetIsCursorCaptureEnabled(true);
        }
        Err(e) => {
            report.finding_bool("is_cursor_capture_enabled_settable", false);
            report.error(format!("SetIsCursorCaptureEnabled(false): {e}"));
        }
    }

    // Yellow capture border: property exists on build 20348+; removing
    // it also needs consent + package capability (plan §6). We only
    // probe presence/setability here, never request consent in CI.
    match session.IsBorderRequired() {
        Ok(v) => {
            report.finding_bool("is_border_required_present", true);
            report.finding_bool("is_border_required_value", v);
            match session.SetIsBorderRequired(false) {
                Ok(()) => report.finding_bool("is_border_required_set_false_ok", true),
                Err(e) => {
                    report.finding_bool("is_border_required_set_false_ok", false);
                    report.error(format!("SetIsBorderRequired(false): {e}"));
                }
            }
        }
        Err(e) => {
            report.finding_bool("is_border_required_present", false);
            report.error(format!("IsBorderRequired: {e}"));
        }
    }
    report.note(
        "border-removal consent (GraphicsCaptureAccess) not requested in CI; \
         unpackaged feasibility remains open (plan §6)",
    );

    if let Err(e) = session.StartCapture() {
        report.error(format!("StartCapture: {e}"));
        report.verdict = "blocked_by_environment";
        return;
    }

    // --- Poll frames for ~3 s, crop a moving 800x450 region ------------
    let deadline = Instant::now() + Duration::from_secs(CAPTURE_SECS);
    let mut frames = 0u32;
    let mut timestamps: Vec<i64> = Vec::new();
    let mut crop_micros_total: u128 = 0;
    let mut crop_count = 0u32;
    let mut frame_size = String::new();
    let mut last_checksum = 0u64;
    while Instant::now() < deadline {
        match pool.TryGetNextFrame() {
            Ok(frame) => {
                frames += 1;
                if let Ok(ts) = frame.SystemRelativeTime() {
                    let ts: TimeSpan = ts;
                    timestamps.push(ts.Duration);
                }
                if let Ok(size) = frame.ContentSize() {
                    frame_size = format!("{}x{}", size.Width, size.Height);
                    if let Ok(surface) = frame.Surface() {
                        match readback_crop(&device, &context, &surface, size, frames) {
                            Ok((micros, checksum)) => {
                                crop_micros_total += micros;
                                crop_count += 1;
                                last_checksum = checksum;
                            }
                            Err(e) => report.error(format!("frame readback/crop: {e}")),
                        }
                    }
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    let _ = session.Close();
    let _ = pool.Close();

    report.finding_num("frames_received", frames);
    report.finding_str("frame_content_size", &frame_size);
    report.finding_str("frame_pixel_format", "B8G8R8A8UIntNormalized (requested)");
    let monotonic = timestamps.windows(2).all(|w| w[1] >= w[0]);
    report.finding_bool("frame_timestamps_monotonic", monotonic);
    if timestamps.len() >= 2 {
        let span_ms = (timestamps[timestamps.len() - 1] - timestamps[0]) / 10_000;
        report.finding_num("frame_timestamp_span_ms", span_ms);
    }
    if crop_count > 0 {
        report.finding_num("cpu_crop_800x450_avg_us", crop_micros_total / crop_count as u128);
        report.finding_num("cpu_crop_count", crop_count);
        report.finding_num("last_crop_checksum", last_checksum);
    }

    if frames > 0 && crop_count > 0 {
        report.verdict = "proven";
    } else if frames > 0 {
        report.verdict = "failed";
        report.note("frames arrived but none could be read back/cropped");
    } else {
        report.verdict = "blocked_by_environment";
        report.note(
            "session started but no frames in 3 s; headless CI desktop may not \
             composite, or capture is blocked. Static screen also delivers \
             few/no frames on WGC.",
        );
    }
}

fn create_d3d11() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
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

fn to_direct3d_device(
    device: &ID3D11Device,
) -> windows::core::Result<windows::Graphics::DirectX::Direct3D11::IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
    inspectable.cast()
}

fn capture_item_for_monitor(
    hmonitor: windows::Win32::Graphics::Gdi::HMONITOR,
) -> windows::core::Result<GraphicsCaptureItem> {
    let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()?;
    unsafe { interop.CreateForMonitor(hmonitor) }
}

/// HDR/colour info for output 0, if cheaply available (plan §6).
fn report_hdr(report: &mut common::Report, device: &ID3D11Device) {
    let result = (|| -> windows::core::Result<(String, u32)> {
        let dxgi: IDXGIDevice = device.cast()?;
        let adapter = unsafe { dxgi.GetAdapter()? };
        let output = unsafe { adapter.EnumOutputs(0)? };
        let output6: IDXGIOutput6 = output.cast()?;
        let desc = unsafe { output6.GetDesc1()? };
        Ok((format!("{:?}", desc.ColorSpace), desc.BitsPerColor))
    })();
    match result {
        Ok((color_space, bits)) => {
            report.finding_str("dxgi_output_color_space", &color_space);
            report.finding_num("dxgi_output_bits_per_color", bits);
        }
        Err(e) => report.error(format!("DXGI output desc (HDR info): {e}")),
    }
}

/// Copy the frame surface to a staging texture, map it, and time a
/// moving 800x450 CPU crop (dynamic crop cost, plan §6).
fn readback_crop(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    surface: &windows::Graphics::DirectX::Direct3D11::IDirect3DSurface,
    size: SizeInt32,
    frame_index: u32,
) -> windows::core::Result<(u128, u64)> {
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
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
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
    let staging = staging.unwrap();
    unsafe { context.CopyResource(&staging, &texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
    let stride = mapped.RowPitch as usize;
    let bytes = unsafe {
        std::slice::from_raw_parts(mapped.pData as *const u8, stride * desc.Height as usize)
    };
    let (x, y) = common::moving_origin(frame_index, desc.Width, desc.Height, 800, 450);
    let result = common::crop_timed(bytes, desc.Width, desc.Height, stride, x, y, 800, 450);
    let _ = size;
    unsafe { context.Unmap(&staging, 0) };
    Ok(result)
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Create a throwaway window and exclude it from capture; returns the
/// affinity read back afterwards.
fn own_window_affinity() -> windows::core::Result<u32> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class_name = HSTRING::from("CropLoopSpike3Probe");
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
            &HSTRING::from("CropLoop Spike 3"),
            WS_OVERLAPPED,
            0,
            0,
            200,
            100,
            None,
            None,
            hinstance,
            None,
        )?;
        let set_result = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let mut affinity = 0u32;
        let get_result = GetWindowDisplayAffinity(hwnd, &mut affinity);
        let _ = DestroyWindow(hwnd);
        set_result?;
        get_result?;
        let _ = WINDOW_STYLE::default();
        Ok(affinity)
    }
}
