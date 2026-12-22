//! AMD FidelityFX Super Resolution 1 (MIT, see shaders/LICENSE-FSR.txt): the CPU-side constants for
//! its two passes, EASU (upscale) and RCAS (sharpen), ported from `ffx_fsr1.h`.

/// WGL's sharpness (0–100) as RCAS "stops": 0 is the sharpest, each stop halves it.
/// 0 means no sharpening pass at all.
pub fn stops(sharpness: u32) -> Option<f32> {
    (sharpness > 0).then(|| 2.0 * (1.0 - sharpness.min(100) as f32 / 100.0))
}

/// `FsrEasuConOffset`: `viewport` is the part of the texture being upscaled, starting at `offset`
/// inside a texture of size `input`; `output` is the size it is upscaled to.
#[allow(clippy::too_many_arguments)]
pub fn easu_con(vp_w: f32, vp_h: f32, in_w: f32, in_h: f32, out_w: f32, out_h: f32, off_x: f32, off_y: f32) -> [[u32; 4]; 4] {
    let b = f32::to_bits;
    [
        [b(vp_w / out_w), b(vp_h / out_h), b(0.5 * vp_w / out_w - 0.5 + off_x), b(0.5 * vp_h / out_h - 0.5 + off_y)],
        [b(1.0 / in_w), b(1.0 / in_h), b(1.0 / in_w), b(-1.0 / in_h)],
        [b(-1.0 / in_w), b(2.0 / in_h), b(1.0 / in_w), b(2.0 / in_h)],
        [b(0.0 / in_w), b(4.0 / in_h), 0, 0],
    ]
}

/// `FsrRcasCon`. Word 1 (the packed half-precision copy) is only read by the 16-bit shader
/// path, which WGL doesn't use, so it stays 0.
pub fn rcas_con(stops: f32) -> [u32; 4] {
    [(-stops).exp2().to_bits(), 0, 0, 0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_maps_the_slider() {
        assert_eq!(stops(0), None);
        assert_eq!(stops(50), Some(1.0));
        assert_eq!(stops(100), Some(0.0));
        assert_eq!(stops(25), Some(1.5));
    }

    #[test]
    fn easu_con_matches_the_header_formula_for_720p_to_1440p() {
        let c = easu_con(1280.0, 720.0, 1280.0, 720.0, 2560.0, 1440.0, 0.0, 0.0);
        let f = |v: f32| v.to_bits();
        assert_eq!(c[0], [f(0.5), f(0.5), f(0.5 * 0.5 - 0.5), f(0.5 * 0.5 - 0.5)]);
        assert_eq!(c[1], [f(1.0 / 1280.0), f(1.0 / 720.0), f(1.0 / 1280.0), f(-1.0 / 720.0)]);
        assert_eq!(c[2], [f(-1.0 / 1280.0), f(2.0 / 720.0), f(1.0 / 1280.0), f(2.0 / 720.0)]);
        assert_eq!(c[3], [f(0.0), f(4.0 / 720.0), 0, 0]);
    }

    #[test]
    fn easu_con_offset_moves_the_source_origin() {
        // A 1280×720 client area 8 px right and 31 px down inside a 1296×759 captured frame.
        let c = easu_con(1280.0, 720.0, 1296.0, 759.0, 2560.0, 1440.0, 8.0, 31.0);
        assert_eq!(c[0][2], (0.5f32 * 1280.0 / 2560.0 - 0.5 + 8.0).to_bits());
        assert_eq!(c[0][3], (0.5f32 * 720.0 / 1440.0 - 0.5 + 31.0).to_bits());
        assert_eq!(c[1][0], (1.0f32 / 1296.0).to_bits(), "texel size is of the whole frame");
    }

    #[test]
    fn rcas_con_turns_stops_into_a_linear_amount() {
        assert_eq!(rcas_con(0.0)[0], 1.0f32.to_bits());
        assert_eq!(rcas_con(1.0)[0], 0.5f32.to_bits());
        assert_eq!(rcas_con(2.0)[0], 0.25f32.to_bits());
    }
}
