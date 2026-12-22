//! Our own copies of the game's last two frames (capture takes its textures back).

use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

use super::gpu::{texture, Gpu};
use super::Rect;

#[derive(Default)]
pub struct History {
    size: (u32, u32),
    window: (u32, u32),
    /// Two textures used in turn; `count` frames have been copied in so far.
    frames: Vec<ID3D11Texture2D>,
    count: usize,
}

impl History {
    /// Copies `src_rect` of a captured frame. A new size, of it or of the captured window, starts the
    /// history again: the two can change a frame apart.
    pub fn push(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, src_rect: Rect, window: (u32, u32)) -> Result<(), String> {
        let size = (src_rect.w, src_rect.h);
        if self.frames.is_empty() || self.size != size || self.window != window {
            let make = || texture(gpu, size.0, size.1, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE.0);
            *self = History { size, window, frames: vec![make()?, make()?], count: 0 };
        }
        let (x, y) = (src_rect.x as u32, src_rect.y as u32);
        let area = D3D11_BOX { left: x, top: y, front: 0, right: x + size.0, bottom: y + size.1, back: 1 };
        unsafe { gpu.context.CopySubresourceRegion(&self.frames[self.count % 2], 0, 0, 0, 0, src, 0, Some(&area)) };
        self.count += 1;
        Ok(())
    }

    /// The last two frames, older first.
    pub fn pair(&self) -> Option<(&ID3D11Texture2D, &ID3D11Texture2D)> {
        (self.count >= 2).then(|| (&self.frames[self.count % 2], &self.frames[(self.count + 1) % 2]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fg::gpu::testutil::*;

    const RED: u32 = 0xFFFF0000;
    const GREEN: u32 = 0xFF00FF00;

    /// An 8×8 blue frame with a 4×4 square of `colour` at (2, 2).
    fn framed(colour: u32) -> Vec<u32> {
        (0..64).map(|i| if (2..6).contains(&(i % 8)) && (2..6).contains(&(i / 8)) { colour } else { 0xFF0000FF }).collect()
    }

    fn all(gpu: &Gpu, t: &ID3D11Texture2D, bgra: [u8; 4]) -> bool {
        read_pixels(gpu, t).2.iter().all(|p| *p == bgra)
    }

    #[test]
    fn holds_the_last_two_frames_cropped() {
        let gpu = Gpu::warp().unwrap();
        let mut h = History::default();
        let crop = Rect { x: 2, y: 2, w: 4, h: 4 };
        h.push(&gpu, &upload_bgra(&gpu, 8, 8, &framed(0xFFFFFFFF)), crop, (8, 8)).unwrap();
        assert!(h.pair().is_none(), "one frame isn't a pair");
        h.push(&gpu, &upload_bgra(&gpu, 8, 8, &framed(RED)), crop, (8, 8)).unwrap();
        h.push(&gpu, &upload_bgra(&gpu, 8, 8, &framed(GREEN)), crop, (8, 8)).unwrap();
        let (a, b) = h.pair().unwrap();
        assert!(all(&gpu, a, [0, 0, 255, 255]), "older is red");
        assert!(all(&gpu, b, [0, 255, 0, 255]), "newer is green");
        assert_eq!(read_pixels(&gpu, a).0, 4);
    }

    #[test]
    fn history_resets_on_size_change() {
        let gpu = Gpu::warp().unwrap();
        let mut h = History::default();
        let src = upload_bgra(&gpu, 8, 8, &framed(RED));
        let r = |w| Rect { x: 0, y: 0, w, h: w };
        h.push(&gpu, &src, r(4), (8, 8)).unwrap();
        h.push(&gpu, &src, r(4), (8, 8)).unwrap();
        h.push(&gpu, &src, r(6), (8, 8)).unwrap();
        assert!(h.pair().is_none());
        h.push(&gpu, &src, r(6), (8, 8)).unwrap();
        assert_eq!(read_pixels(&gpu, h.pair().unwrap().1).0, 6);
        h.push(&gpu, &src, r(6), (7, 8)).unwrap();
        assert!(h.pair().is_none(), "the window changed size, even if the crop didn't yet");
    }
}
