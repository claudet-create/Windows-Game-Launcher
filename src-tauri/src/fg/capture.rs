//! Windows.Graphics.Capture of one window, as D3D11 textures (no CPU copy).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

use windows::core::{Interface, IInspectable};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use super::gpu::Gpu;

/// One captured frame. The texture belongs to the capture pool until this is dropped.
pub struct Frame {
    _frame: Direct3D11CaptureFrame,
    pub texture: ID3D11Texture2D,
    /// The window's size in this frame (the texture can be larger).
    pub w: u32,
    pub h: u32,
}

pub struct Capture {
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrived: Receiver<()>,
    /// Frames the game has delivered since `take_arrived` was last called.
    count: Arc<AtomicU32>,
    size: SizeInt32,
    cursor: bool,
}

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

/// How often Windows may hand over a frame. Left alone, it paces capture at about 50 fps whatever
/// the game runs at; exactly 1 ms lifts that (Windows 11 24H2 and later).
pub const MIN_UPDATE_INTERVAL: windows::Foundation::TimeSpan = windows::Foundation::TimeSpan { Duration: 10_000 };

impl Capture {
    pub fn new(gpu: &Gpu, hwnd: isize) -> Result<Capture, String> {
        let e = |e: windows::core::Error| e.to_string();
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(e)?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(hwnd as *mut _)) }.map_err(e)?;
        let dxgi: IDXGIDevice = gpu.device.cast().map_err(e)?;
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }.map_err(e)?.cast().map_err(e)?;
        let size = item.Size().map_err(e)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, FORMAT, 2, size).map_err(e)?;
        let (tx, arrived) = channel();
        let count = Arc::new(AtomicU32::new(0));
        let c2 = count.clone();
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
            c2.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(());
            Ok(())
        }))
        .map_err(e)?;
        let session = pool.CreateCaptureSession(&item).map_err(e)?;
        if let Err(err) = session.SetIsBorderRequired(false) {
            tracing::warn!(error = %err, "couldn't turn off the capture border");
        }
        let _ = session.SetIsCursorCaptureEnabled(false);
        if let Err(err) = session.SetMinUpdateInterval(MIN_UPDATE_INTERVAL) {
            tracing::warn!(error = %err, "couldn't lift the capture frame-rate pacing (needs Windows 11 24H2)");
        }
        session.StartCapture().map_err(e)?;
        Ok(Capture { device, pool, session, arrived, count, size, cursor: false })
    }

    /// How many frames the game delivered since the last call.
    pub fn take_arrived(&self) -> u32 {
        self.count.swap(0, Ordering::Relaxed)
    }

    /// Whether the mouse pointer is drawn into the frames (on while the picture is scaled).
    pub fn set_cursor(&mut self, on: bool) {
        if on != self.cursor {
            self.cursor = on;
            let _ = self.session.SetIsCursorCaptureEnabled(on);
        }
    }

    /// The newest frame, waiting up to `timeout` for one.
    pub fn next_frame(&mut self, timeout: Duration) -> Option<Frame> {
        let _ = self.arrived.recv_timeout(timeout);
        while self.arrived.try_recv().is_ok() {}
        // Skip to the newest frame the pool holds.
        let mut frame = self.pool.TryGetNextFrame().ok()?;
        while let Ok(newer) = self.pool.TryGetNextFrame() {
            frame = newer;
        }
        let size = frame.ContentSize().ok()?;
        if size.Width != self.size.Width || size.Height != self.size.Height {
            self.size = size;
            if let Err(err) = self.pool.Recreate(&self.device, FORMAT, 2, size) {
                tracing::warn!(error = %err, "couldn't resize the capture");
            }
        }
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface().ok()?.cast().ok()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.ok()?;
        // Just after the window grows, the texture is still the old size.
        let (tw, th) = super::gpu::texture_size(&texture);
        Some(Frame { _frame: frame, texture, w: tw.min(size.Width.max(0) as u32), h: th.min(size.Height.max(0) as u32) })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fg::gpu::{testutil::read_pixels, Gpu};
    use std::time::{Duration, Instant};
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;

    unsafe extern "system" fn proc_(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    fn pump() {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    #[test]
    fn capture_pacing_is_exactly_one_millisecond() {
        // 1 ms in 100 ns ticks. 0 or anything under 1 ms falls back to Windows' ~50 fps pacing;
        // more than 1 ms caps the rate again (17 ms ≈ 60 fps).
        assert_eq!(MIN_UPDATE_INTERVAL.Duration, 10_000);
    }

    #[test]
    #[ignore = "shows a window"]
    fn captures_a_window_of_our_own() {
        let hwnd = unsafe {
            let inst = GetModuleHandleW(None).unwrap();
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(proc_),
                hInstance: inst.into(),
                lpszClassName: w!("WglFgCaptureTest"),
                hbrBackground: HBRUSH(CreateSolidBrush(COLORREF(0x0000FF00)).0),
                ..Default::default()
            };
            RegisterClassExW(&class);
            let h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("WglFgCaptureTest"), w!("capture test"), WS_POPUP | WS_VISIBLE, 100, 100, 320, 240, None, None, Some(inst.into()), None).unwrap();
            let _ = ShowWindow(h, SW_SHOW);
            h
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(300) {
            pump();
        }
        let gpu = Gpu::hardware().unwrap();
        let mut cap = Capture::new(&gpu, hwnd.0 as isize).unwrap();
        let mut got = None;
        while got.is_none() && start.elapsed() < Duration::from_secs(5) {
            pump();
            got = cap.next_frame(Duration::from_millis(50));
        }
        let frame = got.expect("no frame within 5 s");
        // Physical pixels: 320×240 times the display scale (this test process isn't DPI aware).
        assert!(frame.w >= 320 && frame.w * 240 == frame.h * 320, "{}x{}", frame.w, frame.h);
        let (tw, _, px) = read_pixels(&gpu, &frame.texture);
        let centre = px[(frame.h / 2 * tw + frame.w / 2) as usize];
        assert_eq!(centre, [0, 255, 0, 255], "BGRA green");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
