//! Direct3D 11 for the helper: a device, shader compiling, and the scaler that draws a captured
//! frame onto the screen-sized output with black bars.

use windows::core::PCSTR;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use super::Rect;

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl Gpu {
    /// The real graphics card.
    pub fn hardware() -> windows::core::Result<Gpu> {
        Self::create(D3D_DRIVER_TYPE_HARDWARE)
    }

    /// Windows' software renderer (tests).
    pub fn warp() -> windows::core::Result<Gpu> {
        Self::create(D3D_DRIVER_TYPE_WARP)
    }

    /// Waits until the card has done everything asked so far; false if it takes over 50 ms.
    pub fn finish(&self) -> bool {
        let mut query = None;
        let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
        if unsafe { self.device.CreateQuery(&desc, Some(&mut query)) }.is_err() {
            return false;
        }
        let Some(query) = query else { return false };
        let mut done = windows::core::BOOL(0);
        let start = std::time::Instant::now();
        unsafe { self.context.End(&query) };
        while !done.as_bool() && start.elapsed().as_millis() < 50 {
            let _ = unsafe { self.context.GetData(&query, Some(&mut done as *mut _ as *mut _), 4, 0) };
            std::thread::yield_now();
        }
        done.as_bool()
    }

    fn create(kind: D3D_DRIVER_TYPE) -> windows::core::Result<Gpu> {
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        Ok(Gpu { device: device.unwrap(), context: context.unwrap() })
    }
}

/// Compiles an HLSL compute shader (`cs_5_0`); the error is the compiler's message.
pub fn compile(src: &str, entry: &str) -> Result<Vec<u8>, String> {
    let entry = std::ffi::CString::new(entry).map_err(|e| e.to_string())?;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let result = unsafe {
        D3DCompile(
            src.as_ptr() as *const _,
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr() as *const u8),
            windows::core::s!("cs_5_0"),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    let bytes = |b: &ID3DBlob| unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec() };
    match (result, code) {
        (Ok(()), Some(c)) => Ok(bytes(&c)),
        (r, _) => Err(errors
            .map(|e| String::from_utf8_lossy(&bytes(&e)).trim_end_matches('\0').trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r.err().map(|e| e.to_string()).unwrap_or_else(|| "no shader code".into()))),
    }
}

/// The constant buffer of `scale.hlsl`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ScaleConsts {
    dst_off: [i32; 2],
    dst_size: [u32; 2],
    uv0: [f32; 2],
    uv_scale: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
}

/// The constant buffer of `easu.hlsl`.
#[repr(C)]
#[derive(Clone, Copy)]
struct EasuConsts {
    con: [[u32; 4]; 4],
    dst_off: [i32; 2],
    out_size: [u32; 2],
    p_min: [f32; 2],
    p_max: [f32; 2],
}

/// The constant buffer of `rcas.hlsl`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RcasConsts {
    con: [u32; 4],
    src_off: [i32; 2],
    dst_off: [i32; 2],
    size: [u32; 2],
    pad: [u32; 2],
}

/// Draws a captured frame onto the output: AMD FSR 1 EASU to upscale, RCAS to sharpen.
pub struct Scaler {
    scale: ID3D11ComputeShader,
    easu: ID3D11ComputeShader,
    rcas: ID3D11ComputeShader,
    sampler: ID3D11SamplerState,
    consts: ID3D11Buffer,
    easu_consts: ID3D11Buffer,
    rcas_consts: ID3D11Buffer,
    /// Between EASU and RCAS; remade when the output rectangle changes size.
    middle: Option<(u32, u32, ID3D11Texture2D)>,
}

pub(crate) fn texture_size(t: &ID3D11Texture2D) -> (u32, u32) {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { t.GetDesc(&mut d) };
    (d.Width, d.Height)
}

/// An FSR shader with AMD's headers put in place of its `//@FFX_A` and `//@FFX_FSR1` lines.
fn fsr_source(shader: &str) -> String {
    shader.replace("//@FFX_A", include_str!("shaders/ffx_a.h")).replace("//@FFX_FSR1", include_str!("shaders/ffx_fsr1.h"))
}

const BLACK: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

pub(crate) fn err(e: windows::core::Error) -> String {
    e.to_string()
}

pub(crate) fn srv(gpu: &Gpu, t: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView, String> {
    let mut v = None;
    unsafe { gpu.device.CreateShaderResourceView(t, None, Some(&mut v)) }.map_err(err)?;
    v.ok_or_else(|| "no view".into())
}

pub(crate) fn uav(gpu: &Gpu, t: &ID3D11Texture2D) -> Result<ID3D11UnorderedAccessView, String> {
    let mut v = None;
    unsafe { gpu.device.CreateUnorderedAccessView(t, None, Some(&mut v)) }.map_err(err)?;
    v.ok_or_else(|| "no view".into())
}

pub(crate) fn buffer(gpu: &Gpu, size: usize) -> Result<ID3D11Buffer, String> {
    let bd = D3D11_BUFFER_DESC { ByteWidth: size as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
    let mut b = None;
    unsafe { gpu.device.CreateBuffer(&bd, None, Some(&mut b)) }.map_err(err)?;
    b.ok_or_else(|| "no buffer".into())
}

/// A texture on the graphics card; `bind` is D3D11_BIND_* flags.
pub(crate) fn texture(gpu: &Gpu, w: u32, h: u32, format: DXGI_FORMAT, bind: i32) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut t)) }.map_err(err)?;
    t.ok_or_else(|| "no texture".into())
}

pub(crate) fn shader(gpu: &Gpu, src: &str) -> Result<ID3D11ComputeShader, String> {
    let code = compile(src, "main")?;
    let mut s = None;
    unsafe { gpu.device.CreateComputeShader(&code, None, Some(&mut s)) }.map_err(err)?;
    s.ok_or_else(|| "no shader".into())
}

/// Smooth sampling that repeats the edge pixels outside the picture.
pub(crate) fn sampler(gpu: &Gpu) -> Result<ID3D11SamplerState, String> {
    let sd = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut s = None;
    unsafe { gpu.device.CreateSamplerState(&sd, Some(&mut s)) }.map_err(err)?;
    s.ok_or_else(|| "no sampler".into())
}

/// Runs one compute pass, then unbinds so the textures can be presented or reused by capture.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch<T>(
    gpu: &Gpu,
    cs: &ID3D11ComputeShader,
    cb: &ID3D11Buffer,
    consts: &T,
    inputs: &[Option<ID3D11ShaderResourceView>],
    sampler: &ID3D11SamplerState,
    output: &ID3D11UnorderedAccessView,
    groups: (u32, u32),
) {
    let c = &gpu.context;
    unsafe {
        c.UpdateSubresource(cb, 0, None, consts as *const T as *const _, 0, 0);
        c.CSSetShader(cs, None);
        c.CSSetShaderResources(0, Some(inputs));
        c.CSSetSamplers(0, Some(&[Some(sampler.clone())]));
        c.CSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
        c.CSSetUnorderedAccessViews(0, 1, Some(&Some(output.clone())), None);
        c.Dispatch(groups.0, groups.1, 1);
        c.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
        c.CSSetShaderResources(0, Some(&vec![None; inputs.len()]));
    }
}

impl Scaler {
    pub fn new(gpu: &Gpu) -> Result<Scaler, String> {
        let scale = shader(gpu, include_str!("shaders/scale.hlsl"))?;
        let easu = shader(gpu, &fsr_source(include_str!("shaders/easu.hlsl")))?;
        let rcas = shader(gpu, &fsr_source(include_str!("shaders/rcas.hlsl")))?;
        Ok(Scaler {
            scale,
            easu,
            rcas,
            sampler: sampler(gpu)?,
            consts: buffer(gpu, std::mem::size_of::<ScaleConsts>())?,
            easu_consts: buffer(gpu, std::mem::size_of::<EasuConsts>())?,
            rcas_consts: buffer(gpu, std::mem::size_of::<RcasConsts>())?,
            middle: None,
        })
    }

    /// Clears `dst` to black, then fills `dst_rect` with `src_rect` of `src`: upscaled with EASU
    /// (bilinear when it shrinks or keeps the size), then sharpened with RCAS unless `sharpness`
    /// is 0. `src` is BGRA with a shader-resource bind; `dst` is RGBA with an unordered-access bind.
    pub fn draw(
        &mut self,
        gpu: &Gpu,
        src: &ID3D11Texture2D,
        src_rect: Rect,
        dst: &ID3D11Texture2D,
        dst_rect: Rect,
        sharpness: u32,
    ) -> Result<(), String> {
        let out = uav(gpu, dst)?;
        unsafe { gpu.context.ClearUnorderedAccessViewFloat(&out, &BLACK) };
        if src_rect.w == 0 || src_rect.h == 0 || dst_rect.w == 0 || dst_rect.h == 0 {
            return Ok(());
        }
        let stops = super::fsr::stops(sharpness);
        let same_size = (src_rect.w, src_rect.h) == (dst_rect.w, dst_rect.h);
        let grows = dst_rect.w > src_rect.w;
        match stops {
            None if same_size => self.bilinear(gpu, src, src_rect, &out, dst_rect),
            None if grows => self.easu_pass(gpu, src, src_rect, &out, dst_rect),
            None => self.bilinear(gpu, src, src_rect, &out, dst_rect),
            Some(s) if same_size => self.rcas_pass(gpu, srv(gpu, src)?, (src_rect.x, src_rect.y), &out, dst_rect, s),
            Some(s) => {
                let middle = self.middle(gpu, dst_rect.w, dst_rect.h)?;
                let at_origin = Rect { x: 0, y: 0, ..dst_rect };
                let mid_out = uav(gpu, &middle)?;
                if grows {
                    self.easu_pass(gpu, src, src_rect, &mid_out, at_origin)?;
                } else {
                    self.bilinear(gpu, src, src_rect, &mid_out, at_origin)?;
                }
                self.rcas_pass(gpu, srv(gpu, &middle)?, (0, 0), &out, dst_rect, s)
            }
        }
    }

    /// Clears `dst` and scales with plain bilinear filtering (the comparison FSR is tested against).
    #[cfg(test)]
    pub(crate) fn draw_bilinear(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, src_rect: Rect, dst: &ID3D11Texture2D, dst_rect: Rect) -> Result<(), String> {
        let out = uav(gpu, dst)?;
        unsafe { gpu.context.ClearUnorderedAccessViewFloat(&out, &BLACK) };
        if src_rect.w == 0 || src_rect.h == 0 || dst_rect.w == 0 || dst_rect.h == 0 {
            return Ok(());
        }
        self.bilinear(gpu, src, src_rect, &out, dst_rect)
    }

    fn middle(&mut self, gpu: &Gpu, w: u32, h: u32) -> Result<ID3D11Texture2D, String> {
        if let Some((mw, mh, t)) = &self.middle {
            if (*mw, *mh) == (w, h) {
                return Ok(t.clone());
            }
        }
        let t = texture(gpu, w, h, DXGI_FORMAT_R8G8B8A8_UNORM, D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0)?;
        self.middle = Some((w, h, t.clone()));
        Ok(t)
    }

    fn bilinear(&self, gpu: &Gpu, src: &ID3D11Texture2D, r: Rect, out: &ID3D11UnorderedAccessView, dst_rect: Rect) -> Result<(), String> {
        let (tw, th) = texture_size(src);
        let (tw, th) = (tw as f32, th as f32);
        let consts = ScaleConsts {
            dst_off: [dst_rect.x, dst_rect.y],
            dst_size: [dst_rect.w, dst_rect.h],
            uv0: [r.x as f32 / tw, r.y as f32 / th],
            uv_scale: [r.w as f32 / tw, r.h as f32 / th],
            uv_min: [(r.x as f32 + 0.5) / tw, (r.y as f32 + 0.5) / th],
            uv_max: [((r.x + r.w as i32) as f32 - 0.5) / tw, ((r.y + r.h as i32) as f32 - 0.5) / th],
        };
        dispatch(gpu, &self.scale, &self.consts, &consts, &[Some(srv(gpu, src)?)], &self.sampler, out, (dst_rect.w.div_ceil(8), dst_rect.h.div_ceil(8)));
        Ok(())
    }

    fn easu_pass(&self, gpu: &Gpu, src: &ID3D11Texture2D, r: Rect, out: &ID3D11UnorderedAccessView, dst_rect: Rect) -> Result<(), String> {
        let (tw, th) = texture_size(src);
        let consts = EasuConsts {
            con: super::fsr::easu_con(r.w as f32, r.h as f32, tw as f32, th as f32, dst_rect.w as f32, dst_rect.h as f32, r.x as f32, r.y as f32),
            dst_off: [dst_rect.x, dst_rect.y],
            out_size: [dst_rect.w, dst_rect.h],
            // A gather at p reads the 2×2 texels around it: keep both inside the rectangle.
            p_min: [(r.x as f32 + 1.0) / tw as f32, (r.y as f32 + 1.0) / th as f32],
            p_max: [((r.x + r.w as i32) as f32 - 1.0).max(r.x as f32 + 1.0) / tw as f32, ((r.y + r.h as i32) as f32 - 1.0).max(r.y as f32 + 1.0) / th as f32],
        };
        dispatch(gpu, &self.easu, &self.easu_consts, &consts, &[Some(srv(gpu, src)?)], &self.sampler, out, (dst_rect.w.div_ceil(16), dst_rect.h.div_ceil(16)));
        Ok(())
    }

    fn rcas_pass(&self, gpu: &Gpu, input: ID3D11ShaderResourceView, src_off: (i32, i32), out: &ID3D11UnorderedAccessView, dst_rect: Rect, stops: f32) -> Result<(), String> {
        let consts = RcasConsts {
            con: super::fsr::rcas_con(stops),
            src_off: [src_off.0, src_off.1],
            dst_off: [dst_rect.x, dst_rect.y],
            size: [dst_rect.w, dst_rect.h],
            pad: [0, 0],
        };
        dispatch(gpu, &self.rcas, &self.rcas_consts, &consts, &[Some(input)], &self.sampler, out, (dst_rect.w.div_ceil(16), dst_rect.h.div_ceil(16)));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    /// A BGRA texture (what capture gives) filled with `pixels`, row by row.
    pub fn upload_bgra(gpu: &Gpu, w: u32, h: u32, pixels: &[u32]) -> ID3D11Texture2D {
        assert_eq!(pixels.len(), (w * h) as usize);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: pixels.as_ptr() as *const _, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
        let mut tex = None;
        unsafe { gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.unwrap();
        tex.unwrap()
    }

    /// An output texture like the swap chain's back buffer.
    pub fn output(gpu: &Gpu, w: u32, h: u32) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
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
        let mut tex = None;
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.unwrap();
        tex.unwrap()
    }

    /// Every pixel of `tex` as 4 bytes in the texture's own channel order, row by row.
    pub fn read_pixels(gpu: &Gpu, tex: &ID3D11Texture2D) -> (u32, u32, Vec<[u8; 4]>) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging = None;
        unsafe { gpu.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }.unwrap();
        let staging = staging.unwrap();
        let mut out = Vec::with_capacity((desc.Width * desc.Height) as usize);
        unsafe {
            gpu.context.CopyResource(&staging, tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
            for y in 0..desc.Height {
                let row = (mapped.pData as *const u8).add((y * mapped.RowPitch) as usize);
                for x in 0..desc.Width {
                    let p = row.add((x * 4) as usize);
                    out.push([*p, *p.add(1), *p.add(2), *p.add(3)]);
                }
            }
            gpu.context.Unmap(&staging, 0);
        }
        (desc.Width, desc.Height, out)
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;
    use crate::fg::{fit, Rect};

    fn near(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).all(|(x, y)| (*x as i32 - y as i32).abs() <= 1)
    }

    #[test]
    fn solid_colour_scales_to_the_same_colour_inside_the_rect_and_black_outside() {
        let gpu = Gpu::warp().unwrap();
        let src = upload_bgra(&gpu, 4, 4, &[0xFF336699; 16]);
        let dst = output(&gpu, 16, 8);
        let rect = fit(4, 4, 16, 8);
        assert_eq!(rect, Rect { x: 4, y: 0, w: 8, h: 8 });
        let mut s = Scaler::new(&gpu).unwrap();
        s.draw(&gpu, &src, Rect { x: 0, y: 0, w: 4, h: 4 }, &dst, rect, 0).unwrap();
        let (w, _, px) = read_pixels(&gpu, &dst);
        let at = |x: u32, y: u32| px[(y * w + x) as usize];
        for (x, y) in [(4, 0), (8, 4), (11, 7)] {
            assert!(near(at(x, y), [0x33, 0x66, 0x99, 0xFF]), "inside ({x},{y}) = {:?}", at(x, y));
        }
        for (x, y) in [(0, 0), (3, 4), (12, 4), (15, 7)] {
            assert_eq!(at(x, y), [0, 0, 0, 255], "outside ({x},{y})");
        }
    }

    #[test]
    fn bgra_source_keeps_red_red() {
        let gpu = Gpu::warp().unwrap();
        let src = upload_bgra(&gpu, 2, 2, &[0xFFFF0000; 4]);
        let dst = output(&gpu, 2, 2);
        let full = Rect { x: 0, y: 0, w: 2, h: 2 };
        Scaler::new(&gpu).unwrap().draw(&gpu, &src, full, &dst, full, 0).unwrap();
        let (_, _, px) = read_pixels(&gpu, &dst);
        assert!(px.iter().all(|p| near(*p, [255, 0, 0, 255])), "{px:?}");
    }

    #[test]
    fn src_rect_crops_the_source() {
        let gpu = Gpu::warp().unwrap();
        let (r, g) = (0xFFFF0000u32, 0xFF00FF00u32);
        let src = upload_bgra(&gpu, 4, 4, &[r, r, g, g, r, r, g, g, r, r, g, g, r, r, g, g]);
        let dst = output(&gpu, 8, 8);
        Scaler::new(&gpu)
            .unwrap()
            .draw(&gpu, &src, Rect { x: 2, y: 0, w: 2, h: 4 }, &dst, Rect { x: 0, y: 0, w: 8, h: 8 }, 0)
            .unwrap();
        let (_, _, px) = read_pixels(&gpu, &dst);
        assert!(px.iter().all(|p| near(*p, [0, 255, 0, 255])), "{px:?}");
    }

    /// A grey ramp image `w`×`h` whose columns follow `row` (0–255), as BGRA.
    fn columns(w: u32, h: u32, row: &[u8]) -> Vec<u32> {
        (0..h).flat_map(|_| row.iter().map(|&v| 0xFF00_0000 | (v as u32) << 16 | (v as u32) << 8 | v as u32)).take((w * h) as usize).collect()
    }

    /// The biggest jump between neighbouring pixels along the middle row (red channel).
    fn steepest(w: u32, h: u32, px: &[[u8; 4]]) -> i32 {
        let y = h / 2;
        (1..w).map(|x| (px[(y * w + x) as usize][0] as i32 - px[(y * w + x - 1) as usize][0] as i32).abs()).max().unwrap()
    }

    #[test]
    fn fsr_keeps_a_solid_colour_solid() {
        let gpu = Gpu::warp().unwrap();
        let src = upload_bgra(&gpu, 8, 8, &[0xFF336699; 64]);
        let dst = output(&gpu, 16, 16);
        let r = |w, h| Rect { x: 0, y: 0, w, h };
        Scaler::new(&gpu).unwrap().draw(&gpu, &src, r(8, 8), &dst, r(16, 16), 50).unwrap();
        let (_, _, px) = read_pixels(&gpu, &dst);
        assert!(px.iter().all(|p| p.iter().zip([0x33u8, 0x66, 0x99, 0xFF]).all(|(a, b)| (*a as i32 - b as i32).abs() <= 2)), "{px:?}");
    }

    #[test]
    fn easu_edge_is_steeper_than_bilinear() {
        let gpu = Gpu::warp().unwrap();
        let src = upload_bgra(&gpu, 8, 8, &columns(8, 8, &[0, 0, 0, 0, 255, 255, 255, 255]));
        let r = |w, h| Rect { x: 0, y: 0, w, h };
        let mut s = Scaler::new(&gpu).unwrap();
        let easu = output(&gpu, 32, 32);
        s.draw(&gpu, &src, r(8, 8), &easu, r(32, 32), 0).unwrap();
        let bilinear = output(&gpu, 32, 32);
        s.draw_bilinear(&gpu, &src, r(8, 8), &bilinear, r(32, 32)).unwrap();
        let (e, b) = (steepest(32, 32, &read_pixels(&gpu, &easu).2), steepest(32, 32, &read_pixels(&gpu, &bilinear).2));
        assert!(e > b, "EASU step {e} should beat bilinear {b}");
    }

    #[test]
    fn more_sharpness_more_contrast() {
        let gpu = Gpu::warp().unwrap();
        // A soft grey edge. A straight ramp has nothing to sharpen, and RCAS won't push next to
        // pure black or white (it avoids clipping), so neither would show a change.
        let src = upload_bgra(&gpu, 8, 8, &columns(8, 8, &[60, 60, 60, 90, 170, 200, 200, 200]));
        let r = Rect { x: 0, y: 0, w: 8, h: 8 };
        let mut s = Scaler::new(&gpu).unwrap();
        let mut step = |sharpness| {
            let dst = output(&gpu, 8, 8);
            s.draw(&gpu, &src, r, &dst, r, sharpness).unwrap();
            steepest(8, 8, &read_pixels(&gpu, &dst).2)
        };
        let (none, low, max) = (step(0), step(25), step(100));
        assert!(low > none, "sharpening at 25 ({low}) should beat none ({none})");
        assert!(max >= low, "100 ({max}) should be at least 25 ({low})");
    }

    #[test]
    fn waits_until_the_card_has_finished() {
        let gpu = Gpu::warp().unwrap();
        let (src, dst) = (upload_bgra(&gpu, 8, 8, &[0xFF336699; 64]), output(&gpu, 512, 512));
        let r = |w| Rect { x: 0, y: 0, w, h: w };
        Scaler::new(&gpu).unwrap().draw(&gpu, &src, r(8), &dst, r(512), 50).unwrap();
        // It gives up after 50 ms, which a busy PC can need for this.
        assert!((0..40).any(|_| gpu.finish()));
    }

    #[test]
    fn a_broken_shader_reports_the_compiler_error() {
        let e = compile("this is not hlsl", "main").unwrap_err();
        assert!(!e.is_empty());
    }
}
