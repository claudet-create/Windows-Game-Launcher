//! The full-screen copy: a click-through, topmost, never-focused window covering the game's
//! monitor, presented through a flip-model swap chain.

use windows::core::{w, Interface, BOOL};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::gpu::Gpu;

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

pub struct Output {
    hwnd: HWND,
    swap: IDXGISwapChain1,
    /// What the scaler draws into; copied to the back buffer on present (not every driver lets a
    /// flip-model back buffer be written by a compute shader).
    canvas: ID3D11Texture2D,
    tearing: bool,
    pub w: u32,
    pub h: u32,
}

impl Output {
    /// `area` is `(left, top, right, bottom)` in screen pixels. The window starts hidden.
    pub fn new(gpu: &Gpu, area: (i32, i32, i32, i32)) -> Result<Output, String> {
        let e = |e: windows::core::Error| e.to_string();
        let (l, t, r, b) = area;
        let (w, h) = ((r - l).max(1) as u32, (b - t).max(1) as u32);
        unsafe {
            let inst = GetModuleHandleW(None).map_err(e)?;
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: w!("WglFgOutput"),
                ..Default::default()
            };
            RegisterClassExW(&class); // 0 when already registered, which is fine
            let ex = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP;
            let hwnd = CreateWindowExW(ex, w!("WglFgOutput"), w!("WGL Upscaling"), WS_POPUP, l, t, w as i32, h as i32, None, None, Some(inst.into()), None)
                .map_err(e)?;
            let made = (|| -> Result<Output, String> {
                SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).map_err(e)?;
                let dxgi: IDXGIDevice = gpu.device.cast().map_err(e)?;
                let factory: IDXGIFactory2 = dxgi.GetAdapter().map_err(e)?.GetParent().map_err(e)?;
                let tearing = factory
                    .cast::<IDXGIFactory5>()
                    .map(|f| {
                        let mut allow = BOOL(0);
                        f.CheckFeatureSupport(DXGI_FEATURE_PRESENT_ALLOW_TEARING, &mut allow as *mut BOOL as *mut _, std::mem::size_of::<BOOL>() as u32)
                            .is_ok()
                            && allow.as_bool()
                    })
                    .unwrap_or(false);
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w,
                    Height: h,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    Flags: if tearing { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32 } else { 0 },
                    ..Default::default()
                };
                let swap = factory.CreateSwapChainForHwnd(&gpu.device, hwnd, &desc, None, None).map_err(e)?;
                let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                let cd = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut canvas = None;
                gpu.device.CreateTexture2D(&cd, None, Some(&mut canvas)).map_err(e)?;
                Ok(Output { hwnd, swap, canvas: canvas.unwrap(), tearing, w, h })
            })();
            if made.is_err() {
                let _ = DestroyWindow(hwnd);
            }
            made
        }
    }

    /// Moves the picture without changing its size.
    pub fn move_to(&self, x: i32, y: i32) {
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    pub fn canvas(&self) -> &ID3D11Texture2D {
        &self.canvas
    }

    /// Puts the canvas on screen.
    pub fn present(&self, gpu: &Gpu) -> Result<(), String> {
        unsafe {
            let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(|e| e.to_string())?;
            gpu.context.CopyResource(&back, &self.canvas);
            let flags = if self.tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
            self.swap.Present(0, flags).ok().map_err(|e| e.to_string())
        }
    }

    pub fn show(&self, on: bool) {
        unsafe {
            if on {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
