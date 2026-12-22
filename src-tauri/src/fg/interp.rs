//! The frames between two real ones: finds how things moved on the graphics card, then draws them
//! part of the way.

use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8_UNORM};

use super::gpu::{buffer, dispatch, sampler, shader, srv, texture, texture_size, uav, Gpu};

/// The constant buffer shared by `halve`, `match` and `interp.hlsl`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Consts {
    size: [i32; 2],
    has_parent: i32,
    radius: i32,
    weights: [f32; 3],
    finest: i32,
    moment: f32,
    /// `match`: search further when things move fast.
    extra: i32,
    /// `interp`: how many picture pixels wide the squares are that share one motion.
    grain: i32,
    /// `match`: only the middle of the picture is searched, the rest keeps the coarser level's result.
    focus: i32,
}

/// The quality features, each on its own switch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quality {
    /// Areas one of the frames hides are drawn from the frame that shows them.
    pub occlusion: bool,
    /// Searches further when things move fast, and less when they don't.
    pub adaptive: bool,
    /// Text and menus that stay put are taken from real frames.
    pub text_guard: bool,
    /// The last and dearest step of the search is only done for the middle three fifths.
    pub focus: bool,
}

/// One step of the search: both frames' brightness at this size, and where a's blocks went in
/// b (forward) and b's were in a (backward).
struct Level {
    size: (u32, u32),
    a: ID3D11Texture2D,
    b: ID3D11Texture2D,
    forward: ID3D11Texture2D,
    backward: ID3D11Texture2D,
}

/// Everything that depends on the frame size. Levels go from half size down.
struct Sized {
    size: (u32, u32),
    levels: Vec<Level>,
    /// The level the search ends at. Larger ones are only halved.
    finest: usize,
    cut: ID3D11Texture2D,
    /// How what is behind moved; nothing is known unless filling in hidden areas is on.
    behind: ID3D11Texture2D,
    /// Where text is: the last pair's and this one's, swapped each time. Empty unless guarding it is on.
    guard: [ID3D11Texture2D; 2],
    out: ID3D11Texture2D,
}

pub struct Interpolator {
    halve: ID3D11ComputeShader,
    search: ID3D11ComputeShader,
    cut: ID3D11ComputeShader,
    behind: ID3D11ComputeShader,
    guard: ID3D11ComputeShader,
    interp: ID3D11ComputeShader,
    sampler: ID3D11SamplerState,
    consts: ID3D11Buffer,
    quality: Quality,
    /// Which level to end at for a picture this wide.
    finest: fn(u32) -> usize,
    sized: Option<Sized>,
}

/// Up to 1440p the search ends at half size. Larger pictures have the same things in them, drawn with
/// more pixels: ending at the size a smaller one would finds them as well, for a quarter of the work.
fn finest(width: u32) -> usize {
    (width.div_ceil(2560).next_power_of_two().ilog2() as usize).min(levels(width / 2) as usize)
}

/// How many times a picture `width` wide is halved again: until the next would be under 40.
fn levels(width: u32) -> u32 {
    (width / 40).checked_ilog2().unwrap_or(0)
}

fn of((w, h): (u32, u32)) -> [i32; 2] {
    [w as i32, h as i32]
}

fn tiles((w, h): (u32, u32), tile: u32) -> (u32, u32) {
    (w.div_ceil(tile), h.div_ceil(tile))
}

impl Sized {
    fn new(gpu: &Gpu, size: (u32, u32), finest: usize) -> Result<Sized, String> {
        let make = |w, h, format: DXGI_FORMAT| texture(gpu, w, h, format, D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0);
        let half = |(w, h): (u32, u32)| ((w / 2).max(1), (h / 2).max(1));
        let first = half(size);
        let levels = std::iter::successors(Some(first), |s| Some(half(*s)))
            .take(levels(first.0) as usize + 1)
            .map(|(w, h)| {
                let field = || make(w.div_ceil(8), h.div_ceil(8), DXGI_FORMAT_R32G32B32A32_FLOAT);
                Ok(Level {
                    size: (w, h),
                    a: make(w, h, DXGI_FORMAT_R32_FLOAT)?,
                    b: make(w, h, DXGI_FORMAT_R32_FLOAT)?,
                    forward: field()?,
                    backward: field()?,
                })
            })
            .collect::<Result<Vec<Level>, String>>()?;
        let (w, h) = levels[finest].size;
        let behind = make(w.div_ceil(8), h.div_ceil(8), DXGI_FORMAT_R32G32B32A32_FLOAT)?;
        let cut = make(1, 1, DXGI_FORMAT_R32G32_FLOAT)?;
        let guard = [make(size.0, size.1, DXGI_FORMAT_R8G8_UNORM)?, make(size.0, size.1, DXGI_FORMAT_R8G8_UNORM)?];
        // These are read before the first pass writes them.
        for t in [&behind, &cut, &guard[0], &guard[1]] {
            unsafe { gpu.context.ClearUnorderedAccessViewFloat(&uav(gpu, t)?, &[0.0; 4]) };
        }
        Ok(Sized { size, levels, finest, behind, guard, cut, out: make(size.0, size.1, DXGI_FORMAT_R8G8B8A8_UNORM)? })
    }
}

impl Interpolator {
    /// Gives back the graphics memory; the next `prepare` takes it again.
    pub fn release(&mut self) {
        self.sized = None;
    }

    pub fn new(gpu: &Gpu, quality: Quality) -> Result<Interpolator, String> {
        Ok(Interpolator {
            halve: shader(gpu, include_str!("shaders/halve.hlsl"))?,
            search: shader(gpu, include_str!("shaders/match.hlsl"))?,
            cut: shader(gpu, include_str!("shaders/cut.hlsl"))?,
            behind: shader(gpu, include_str!("shaders/behind.hlsl"))?,
            guard: shader(gpu, include_str!("shaders/guard.hlsl"))?,
            interp: shader(gpu, include_str!("shaders/interp.hlsl"))?,
            sampler: sampler(gpu)?,
            consts: buffer(gpu, std::mem::size_of::<Consts>())?,
            quality,
            finest,
            sized: None,
        })
    }

    /// Finds how things moved from `a` to the newer `b` (same size). Once per pair, before `at`.
    pub fn prepare(&mut self, gpu: &Gpu, a: &ID3D11Texture2D, b: &ID3D11Texture2D) -> Result<(), String> {
        let size = texture_size(b);
        if self.sized.as_ref().is_none_or(|s| s.size != size) {
            self.sized = Some(Sized::new(gpu, size, (self.finest)(size.0))?);
        }
        if let Some(s) = &mut self.sized {
            s.guard.swap(0, 1);
        }
        let s = self.sized.as_ref().ok_or("no textures")?;
        for (i, level) in s.levels.iter().enumerate() {
            let (from_a, from_b, weights) = match i.checked_sub(1) {
                None => (a, b, [0.299, 0.587, 0.114]),
                Some(finer) => (&s.levels[finer].a, &s.levels[finer].b, [1.0, 0.0, 0.0]),
            };
            let consts = Consts { size: of(level.size), weights, ..Default::default() };
            self.pass(gpu, &self.halve, consts, &[Some(from_a)], &level.a, tiles(level.size, 8))?;
            self.pass(gpu, &self.halve, consts, &[Some(from_b)], &level.b, tiles(level.size, 8))?;
        }
        for (i, level) in s.levels.iter().enumerate().skip(s.finest).rev() {
            let parent = s.levels.get(i + 1);
            let consts = Consts {
                size: of(level.size),
                has_parent: parent.is_some() as i32,
                radius: if parent.is_some() { 2 } else { 4 },
                finest: (i == s.finest) as i32,
                extra: self.quality.adaptive as i32,
                focus: (self.quality.focus && i == s.finest && parent.is_some()) as i32,
                ..Default::default()
            };
            // One thread per 8×8 block, 8×8 threads per group.
            let groups = tiles(level.size, 64);
            self.pass(gpu, &self.search, consts, &[Some(&level.a), Some(&level.b), parent.map(|p| &p.forward), Some(&s.cut)], &level.forward, groups)?;
            self.pass(gpu, &self.search, consts, &[Some(&level.b), Some(&level.a), parent.map(|p| &p.backward), Some(&s.cut)], &level.backward, groups)?;
        }
        let found = &s.levels[s.finest].forward;
        if self.quality.occlusion {
            let blocks = texture_size(&s.behind);
            self.pass(gpu, &self.behind, Consts::default(), &[Some(found)], &s.behind, tiles(blocks, 8))?;
        }
        let middle = Consts { focus: (self.quality.focus && s.finest + 1 < s.levels.len()) as i32, ..Default::default() };
        self.pass(gpu, &self.cut, middle, &[Some(found)], &s.cut, (1, 1))?;
        if self.quality.text_guard {
            let consts = Consts { size: of(size), ..Default::default() };
            self.pass(gpu, &self.guard, consts, &[Some(a), Some(b), Some(&s.guard[0]), Some(&s.cut)], &s.guard[1], tiles(size, 8))?;
        }
        Ok(())
    }

    /// The picture at `moment` between `a` (0) and `b` (1), or `b` on a scene cut. The next call
    /// draws over it.
    pub fn at(&self, gpu: &Gpu, a: &ID3D11Texture2D, b: &ID3D11Texture2D, moment: f32) -> Result<ID3D11Texture2D, String> {
        let s = self.sized.as_ref().ok_or("prepare comes first")?;
        let Level { forward, backward, .. } = &s.levels[s.finest];
        let grain = 1 << s.finest;
        let consts = Consts { size: of(s.size), moment, grain, ..Default::default() };
        self.pass(gpu, &self.interp, consts, &[Some(a), Some(b), Some(forward), Some(backward), Some(&s.cut), Some(&s.behind), Some(&s.guard[1])], &s.out, tiles(s.size, 8 * grain as u32))?;
        Ok(s.out.clone())
    }

    fn pass(&self, gpu: &Gpu, cs: &ID3D11ComputeShader, consts: Consts, inputs: &[Option<&ID3D11Texture2D>], out: &ID3D11Texture2D, groups: (u32, u32)) -> Result<(), String> {
        let views = inputs.iter().map(|t| t.map(|t| srv(gpu, t)).transpose()).collect::<Result<Vec<_>, _>>()?;
        dispatch(gpu, cs, &self.consts, &consts, &views, &self.sampler, &uav(gpu, out)?, groups);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fg::gpu::testutil::*;

    const N: u32 = 512;

    fn grey(v: u32) -> u32 {
        0xFF00_0000 | v << 16 | v << 8 | v
    }

    /// Repeatable noise, 128–255.
    fn noise(x: i32, y: i32) -> u32 {
        let h = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77);
        128 + ((h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D) >> 25)
    }

    /// A dark picture with a 32×32 noisy square at (x, y).
    fn square(x: i32, y: i32) -> Vec<u32> {
        picture(|px, py| if (0..32).contains(&(px - x)) && (0..32).contains(&(py - y)) { noise(px - x, py - y) } else { 64 })
    }

    fn picture(f: impl Fn(i32, i32) -> u32) -> Vec<u32> {
        (0..(N * N) as i32).map(|i| grey(f(i % N as i32, i / N as i32))).collect()
    }

    /// The halfway frame's brightness, row by row.
    fn between(a: &[u32], b: &[u32]) -> Vec<i32> {
        at(a, b, 0.5)
    }

    fn at(a: &[u32], b: &[u32], t: f32) -> Vec<i32> {
        with(a, b, t, Quality::default())
    }

    fn with(a: &[u32], b: &[u32], t: f32, quality: Quality) -> Vec<i32> {
        let gpu = Gpu::warp().unwrap();
        let (a, b) = (upload_bgra(&gpu, N, N, a), upload_bgra(&gpu, N, N, b));
        let mut i = Interpolator::new(&gpu, quality).unwrap();
        i.prepare(&gpu, &a, &b).unwrap();
        let m = i.at(&gpu, &a, &b, t).unwrap();
        read_pixels(&gpu, &m).2.iter().map(|p| p[0] as i32).collect()
    }

    /// The average and worst difference from `want`, ignoring `edge` pixels around the picture.
    fn off_by(got: &[i32], want: &[u32], edge: usize) -> (f32, i32) {
        let n = N as usize;
        let d: Vec<i32> = (edge..n - edge)
            .flat_map(|y| (edge..n - edge).map(move |x| y * n + x))
            .map(|i| (got[i] - (want[i] & 0xFF) as i32).abs())
            .collect();
        (d.iter().sum::<i32>() as f32 / d.len() as f32, *d.iter().max().unwrap())
    }

    #[test]
    fn a_focus_area_keeps_the_middle_the_same_and_the_edges_close() {
        let mut changed = false;
        for (thing, scene) in [(0, 16), (16, 0), (-24, 40), (0, 6), (6, -10)] {
            let (a, b) = (over(0, 0), over(thing, scene));
            let focus = |focus| with(&a, &b, 0.5, Quality { occlusion: true, focus, ..Default::default() });
            let (all, some) = (focus(false), focus(true));
            let at = |x: usize, y: usize| y * N as usize + x;
            assert!((144..368).all(|y| (144..368).all(|x| all[at(x, y)] == some[at(x, y)])), "the middle changed");
            let want = over(thing / 2, scene / 2);
            let (before, after) = (off_by(&all, &want, 32).0, off_by(&some, &want, 32).0);
            println!("thing {thing}, scene {scene}: off by {before:.2} without, {after:.2} with a focus area");
            changed |= all != some;
            assert!(after < before + 1.0, "{before} -> {after}");
        }
        assert!(changed, "the edges are searched just as far");
    }

    #[test]
    fn a_focus_area_still_sees_the_scene_change() {
        let other: Vec<u32> = (0..(N * N) as i32).map(|i| grey(255 - noise(i % N as i32 / 8 + 900, i / N as i32 / 8 + 700))).collect();
        let a = over(0, 0);
        assert_eq!(with(&a, &other, 0.5, Quality { focus: true, ..Default::default() }), with(&other, &other, 0.5, Quality::default()));
    }

    #[test]
    fn larger_pictures_are_searched_at_the_size_of_smaller_ones() {
        assert_eq!([1280, 1920, 2560, 3440, 3840, 5120, 7680].map(finest), [0, 0, 0, 1, 1, 1, 2]);
        assert_eq!(finest(1), 0);
    }

    /// The halfway frame after seeing `frames`, with the search ending one level earlier or not.
    fn coarser(frames: &[Vec<u32>], one_earlier: bool) -> Vec<i32> {
        let gpu = Gpu::warp().unwrap();
        let frames: Vec<_> = frames.iter().map(|f| upload_bgra(&gpu, N, N, f)).collect();
        let mut i = Interpolator::new(&gpu, Quality { occlusion: true, adaptive: true, text_guard: true, ..Default::default() }).unwrap();
        i.finest = if one_earlier { |_| 1 } else { |_| 0 };
        for pair in frames.windows(2) {
            i.prepare(&gpu, &pair[0], &pair[1]).unwrap();
        }
        let m = i.at(&gpu, &frames[frames.len() - 2], &frames[frames.len() - 1], 0.5).unwrap();
        read_pixels(&gpu, &m).2.iter().map(|p| p[0] as i32).collect()
    }

    #[test]
    fn a_4k_picture_looks_as_good_with_the_cheaper_search() {
        // As much of the scene as a 1080p picture would have here, drawn with 4K's pixels.
        let big = |thing: i32, scene: i32| {
            picture(move |x, y| if (0..192).contains(&(x - 100 - thing)) && (160..352).contains(&y) { 255 - detail((x - thing) / 2 + 900, y / 2) / 2 } else { detail((x - scene).div_euclid(2), y / 2) })
        };
        for (thing, scene) in [(16, 0), (0, 16), (32, 8), (-24, 40)] {
            let frames: Vec<_> = (0..4).map(|i| big(thing * i, scene * i)).collect();
            let want = big(thing * 5 / 2, scene * 5 / 2);
            let edge = 64;
            let (fine, cheap) = (coarser(&frames, false), coarser(&frames, true));
            let (bad, bad_cheap) = (wrong(&fine, &want, edge..512 - edge), wrong(&cheap, &want, edge..512 - edge));
            println!("thing {thing}, scene {scene}: {bad} wrong pixels, {bad_cheap} with the cheaper search; mean {:.2} and {:.2}", off_by(&fine, &want, edge).0, off_by(&cheap, &want, edge).0);
            assert!(bad_cheap <= bad + 384 * 384 / 100, "thing {thing}, scene {scene}: {bad} -> {bad_cheap}");
        }
    }

    #[test]
    fn a_quick_turn_in_4k_is_followed_with_the_cheaper_search() {
        let gpu = Gpu::warp().unwrap();
        let (w, h) = (3840, 384);
        for turn in [80, 240] {
            let scene = |m: i32| -> Vec<u32> { (0..w * h).map(|i| grey(detail((i % w - m).div_euclid(2), i / w / 2))).collect() };
            let frames: Vec<_> = (0..3).map(|i| upload_bgra(&gpu, w as u32, h as u32, &scene(turn * i))).collect();
            let want = scene(turn * 3 / 2);
            let bad = |finest: fn(u32) -> usize| {
                let mut i = Interpolator::new(&gpu, Quality { occlusion: true, adaptive: true, text_guard: true, ..Default::default() }).unwrap();
                i.finest = finest;
                i.prepare(&gpu, &frames[0], &frames[1]).unwrap();
                i.prepare(&gpu, &frames[1], &frames[2]).unwrap();
                let got = read_pixels(&gpu, &i.at(&gpu, &frames[1], &frames[2], 0.5).unwrap()).2;
                let middle = (0..(w * h) as usize).filter(|i| (320..3520).contains(&(i % w as usize)));
                middle.filter(|&i| (got[i][0] as i32 - (want[i] & 0xFF) as i32).abs() > 12).count() as f32 / (3200 * h) as f32
            };
            let (fine, cheap) = (bad(|_| 0), bad(finest));
            println!("a turn of {turn}: {:.2}% wrong, {:.2}% with the cheaper search", fine * 100.0, cheap * 100.0);
            assert!(cheap < fine + 0.01, "a turn of {turn}: {fine} -> {cheap}");
        }
    }

    #[test]
    fn the_cheaper_search_leaves_still_pictures_and_text_alone() {
        let still = picture(noise);
        assert_eq!(off_by(&coarser(&vec![still.clone(); 3], true), &still, 0), (0.0, 0));
        let text = |x: i32, y: i32| is_text(x, y);
        let frame = |m: i32| picture(move |x, y| if text(x, y) { 250 } else { detail(x - m, y) });
        let frames: Vec<_> = (0..7).map(|i| frame(i * 24)).collect();
        let (got, want) = (coarser(&frames, true), frame(5 * 24 + 12));
        let bad = (0..(N * N) as usize).filter(|&i| text((i % N as usize) as i32, (i / N as usize) as i32) && (got[i] - (want[i] & 0xFF) as i32).abs() > 12).count();
        assert!(bad < 100, "{bad} wrong text pixels");
    }

    #[test]
    fn a_moving_square_lands_halfway() {
        let (mean, worst) = off_by(&between(&square(200, 200), &square(208, 200)), &square(204, 200), 0);
        assert!(mean < 0.02 && worst < 40, "mean {mean}, worst {worst}");
    }

    #[test]
    fn a_moving_square_is_where_it_should_be_at_every_moment() {
        for (t, moved) in [(0.25, 6), (1.0 / 3.0, 8), (2.0 / 3.0, 16), (0.75, 18)] {
            let (mean, worst) = off_by(&at(&square(200, 200), &square(224, 200), t), &square(200 + moved, 200), 0);
            assert!(mean < 0.02 && worst < 40, "at {t}: mean {mean}, worst {worst}");
        }
    }

    #[test]
    fn a_far_diagonal_move_lands_halfway() {
        let (mean, worst) = off_by(&between(&square(200, 200), &square(224, 184)), &square(212, 192), 0);
        assert!(mean < 0.02 && worst < 40, "mean {mean}, worst {worst}");
    }

    #[test]
    fn a_camera_turn_moves_everything_half_as_far() {
        let scene = |shift: i32| {
            picture(move |x, y| {
                let (x, y) = ((x + shift) as f32, y as f32);
                (128.0 + 60.0 * (x * 0.11 + y * 0.05).sin() + 50.0 * (y * 0.13 - x * 0.023).cos()) as u32
            })
        };
        let (mean, _) = off_by(&between(&scene(0), &scene(14)), &scene(7), 16);
        assert!(mean < 2.0, "mean {mean}");
    }

    #[test]
    fn still_text_stays_put_over_a_moving_scene() {
        let scene = |shift: i32| {
            picture(move |x, y| if (240..272).contains(&x) && (240..272).contains(&y) { if (x / 4 + y / 4) % 2 == 0 { 255 } else { 0 } } else { noise((x + shift) / 4, y / 4) })
        };
        let got = between(&scene(0), &scene(16));
        let want = scene(8);
        let wrong = (244..268).flat_map(|y| (244..268).map(move |x| y * N as usize + x)).filter(|&i| (got[i] - (want[i] & 0xFF) as i32).abs() > 16).count();
        assert!(wrong < 24 * 24 / 50, "{wrong} of 576 text pixels changed");
    }

    #[test]
    fn a_still_picture_stays_exactly_still() {
        let p = picture(noise);
        assert_eq!(off_by(&between(&p, &p), &p, 0), (0.0, 0));
    }

    #[test]
    fn a_scene_cut_shows_the_new_scene() {
        let b = picture(noise);
        for t in [0.25, 0.5, 0.75] {
            assert_eq!(off_by(&at(&picture(|_, _| 0), &b, t), &b, 0), (0.0, 0), "at {t}");
        }
    }

    /// How many of the pixels in `range` × `range` are off by more than 12.
    fn wrong(got: &[i32], want: &[u32], range: std::ops::Range<usize>) -> usize {
        range.clone().flat_map(|y| range.clone().map(move |x| y * N as usize + x)).filter(|&i| (got[i] - (want[i] & 0xFF) as i32).abs() > 12).count()
    }

    #[test]
    fn a_dark_scene_cutting_to_black_leaves_no_ghost() {
        // Too dark for the whole-picture check: a few lights in the night.
        let night = picture(|x, y| if (x / 32 + y / 32) % 4 == 0 && x % 32 < 12 && y % 32 < 12 { noise(x, y) } else { 6 });
        let black = picture(|_, _| 0);
        let bad = wrong(&between(&night, &black), &black, 0..512);
        assert!(bad < 512 * 512 / 1000, "{bad} ghosted pixels");
    }

    #[test]
    fn a_menu_opening_over_the_game_is_not_see_through() {
        let game = picture(|x, y| noise(x / 4, y / 4));
        let menu = picture(|x, y| if (128..384).contains(&x) && (128..384).contains(&y) { 50 } else { noise(x / 4, y / 4) });
        let bad = wrong(&between(&game, &menu), &menu, 144..368);
        assert!(bad < 224 * 224 / 100, "{bad} ghosted pixels");
    }

    /// Detail like a game's: soft noise at three sizes, 60-220.
    fn detail(x: i32, y: i32) -> u32 {
        let soft = |s: i32| {
            let (cx, cy, fx, fy) = (x.div_euclid(s), y.div_euclid(s), x.rem_euclid(s) as f32 / s as f32, y.rem_euclid(s) as f32 / s as f32);
            let n = |i, j| (noise(cx + i + s * 77, cy + j) - 128) as f32 / 127.0;
            (n(0, 0) * (1.0 - fx) + n(1, 0) * fx) * (1.0 - fy) + (n(0, 1) * (1.0 - fx) + n(1, 1) * fx) * fy
        };
        (60.0 + 80.0 * soft(16) + 50.0 * soft(6) + 30.0 * soft(3)) as u32
    }

    /// A detailed 96x96 thing at x = 208 + `thing`, over a detailed scene shifted by `scene`.
    fn over(thing: i32, scene: i32) -> Vec<u32> {
        picture(move |x, y| if (0..96).contains(&(x - 208 - thing)) && (208..304).contains(&y) { 255 - detail(x - thing + 900, y) / 2 } else { detail(x - scene, y) })
    }

    /// The halfway frame of the second of two alike pairs, so the search knows how fast it goes.
    fn once_moving(a: &[u32], b: &[u32], adaptive: bool) -> Vec<i32> {
        let gpu = Gpu::warp().unwrap();
        let (a, b) = (upload_bgra(&gpu, N, N, a), upload_bgra(&gpu, N, N, b));
        let mut i = Interpolator::new(&gpu, Quality { adaptive, ..Default::default() }).unwrap();
        i.prepare(&gpu, &a, &b).unwrap();
        i.prepare(&gpu, &a, &b).unwrap();
        let m = i.at(&gpu, &a, &b, 0.5).unwrap();
        read_pixels(&gpu, &m).2.iter().map(|p| p[0] as i32).collect()
    }

    #[test]
    fn searching_further_follows_a_fast_turn_and_never_hurts_a_slow_one() {
        for s in [1, 4, 32, 64] {
            let scene = |m: i32| picture(move |x, y| detail(x - m, y));
            let bad = wrong(&once_moving(&scene(0), &scene(s), true), &scene(s / 2), 100..412);
            assert_eq!(bad, 0, "turning by {s}");
        }
        let (scene, lost) = (|m: i32| picture(move |x, y| detail(x - m, y)), 312 * 312 / 4);
        assert!(wrong(&once_moving(&scene(0), &scene(64), false), &scene(32), 100..412) > lost, "or there's nothing to gain");
    }

    #[test]
    fn filling_in_hidden_areas_leaves_far_fewer_wrong_pixels() {
        for (name, thing, scene) in [("still thing, scene moves", 0, 1), ("thing moves, still scene", 1, 0), ("both, opposite ways", 1, -1)] {
            for s in [16, 32] {
                let (a, b, want) = (over(0, 0), over(thing * s, scene * s), over(thing * s / 2, scene * s / 2));
                let count = |occlusion| wrong(&with(&a, &b, 0.5, Quality { occlusion, ..Default::default() }), &want, 64..448);
                let (off, on) = (count(false), count(true));
                assert!(on * 10 < off * 7, "{name}, {s}: {off} -> {on}");
            }
        }
    }

    /// The halfway frame between the last two of `frames`, having seen them all.
    fn after_seeing(frames: &[Vec<u32>], text_guard: bool) -> Vec<i32> {
        let gpu = Gpu::warp().unwrap();
        let frames: Vec<_> = frames.iter().map(|f| upload_bgra(&gpu, N, N, f)).collect();
        let mut i = Interpolator::new(&gpu, Quality { occlusion: true, adaptive: true, text_guard, focus: false }).unwrap();
        for pair in frames.windows(2) {
            i.prepare(&gpu, &pair[0], &pair[1]).unwrap();
        }
        let m = i.at(&gpu, &frames[frames.len() - 2], &frames[frames.len() - 1], 0.5).unwrap();
        read_pixels(&gpu, &m).2.iter().map(|p| p[0] as i32).collect()
    }

    /// Lines of small "letters": strokes 1 or 2 pixels wide in cells of 8 × 12.
    fn is_text(x: i32, y: i32) -> bool {
        let (cx, cy, px, py) = (x.div_euclid(8), y.div_euclid(12), x.rem_euclid(8), y.rem_euclid(12));
        let shape = noise(cx * 31, cy * 17);
        (160..352).contains(&x) && (208..304).contains(&y) && py < 9 && px < 6
            && (px == (shape % 5) as i32 || py == (shape / 5 % 8) as i32 || (shape % 2 == 0 && px == 5) || (shape % 3 == 0 && py == 8))
    }

    #[test]
    fn text_over_a_moving_scene_is_taken_from_real_frames() {
        for s in [6, 16, 40] {
            let frame = |m: i32| picture(move |x, y| if is_text(x, y) { 250 } else { detail(x - m, y) });
            let frames: Vec<_> = (0..7).map(|i| frame(i * s)).collect();
            let want = frame(5 * s + s / 2);
            let bad = |guard| {
                let got = after_seeing(&frames, guard);
                (0..(N * N) as usize).filter(|&i| is_text((i % N as usize) as i32, (i / N as usize) as i32) && (got[i] - (want[i] & 0xFF) as i32).abs() > 12).count()
            };
            let (off, on) = (bad(false), bad(true));
            println!("moving by {s}: {off} wrong text pixels without, {on} with");
            assert!(on * 10 <= off, "moving by {s}: {off} -> {on}");
        }
    }

    #[test]
    fn guarding_text_doesnt_hide_things_crossing_a_still_sharp_scene() {
        // A small bright thing over still text: at the halfway moment it covers pixels that show text in
        // both real frames.
        let frame = |m: i32| picture(move |x, y| if (0..20).contains(&(x - 140 - m)) && (240..260).contains(&y) { noise(x - m, y) } else if is_text(x, y) { 20 } else { 90 });
        let frames: Vec<_> = (0..7).map(|i| frame(i * 24)).collect();
        let want = frame(5 * 24 + 12);
        let bad = |guard| wrong(&after_seeing(&frames, guard), &want, 100..400);
        assert!(bad(true) <= bad(false), "{} -> {}", bad(false), bad(true));
    }

    #[test]
    fn the_search_starts_from_a_picture_at_least_40_wide() {
        assert_eq!([640, 320, 256, 64, 50].map(levels), [4, 3, 2, 0, 0]);
    }

    #[test]
    #[ignore = "measures this PC's graphics card"]
    fn speed_on_this_pc() {
        let gpu = Gpu::hardware().unwrap();
        for (w, h) in [(1280, 720), (1920, 1080), (3840, 2160)] {
            let px = |s: i32| -> Vec<u32> { (0..(w * h) as i32).map(|i| grey(noise((i % w as i32 + s) / 8, i / w as i32 / 8))).collect() };
            let (a, b) = (upload_bgra(&gpu, w, h, &px(0)), upload_bgra(&gpu, w, h, &px(12)));
            for quality in [Quality::default(), Quality { adaptive: true, occlusion: true, ..Default::default() }, Quality { adaptive: true, occlusion: true, text_guard: true, focus: false }] {
            let mut it = Interpolator::new(&gpu, quality).unwrap();
            let set = |moments: &[f32], it: &mut Interpolator| {
                it.prepare(&gpu, &a, &b).unwrap();
                moments.iter().map(|t| it.at(&gpu, &a, &b, *t).unwrap()).last().unwrap()
            };
            read_pixels(&gpu, &set(&[0.5], &mut it));
            let run = |n: u32, moments: &[f32], it: &mut Interpolator| {
                let t = std::time::Instant::now();
                let mut m = None;
                for _ in 0..n {
                    m = Some(set(moments, it));
                }
                read_pixels(&gpu, &m.unwrap()); // waits for the card to finish
                t.elapsed().as_secs_f32() * 1000.0
            };
            for (name, moments) in [("2x", &[0.5][..]), ("4x", &[0.25, 0.5, 0.75])] {
                let (few, many) = (run(20, moments, &mut it), run(120, moments, &mut it));
                println!("{w}x{h} {name} {quality:?}: {:.2} ms per real frame", (many - few) / 100.0);
            }
            }
        }
    }

    /// Marks the end of the work asked for so far; `wait` returns once the card got there.
    fn mark(gpu: &Gpu) -> ID3D11Query {
        let mut q = None;
        unsafe {
            gpu.device.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q)).unwrap();
            gpu.context.End(q.as_ref().unwrap());
            gpu.context.Flush();
        }
        q.unwrap()
    }

    fn wait(gpu: &Gpu, q: &ID3D11Query) {
        let mut done = windows::core::BOOL(0);
        while !done.as_bool() {
            let _ = unsafe { gpu.context.GetData(q, Some(&mut done as *mut _ as *mut _), 4, 0) };
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
    }

    #[test]
    #[ignore = "uses the graphics card for half a minute"]
    fn what_a_focus_area_saves() {
        let gpu = Gpu::hardware().unwrap();
        for (w, h) in [(1920u32, 1080u32), (2560, 1440), (3840, 2160)] {
            let px = |s: i32| -> Vec<u32> { (0..(w * h) as i32).map(|i| grey(noise((i % w as i32 + s) / 8, i / w as i32 / 8))).collect() };
            let (a, b) = (upload_bgra(&gpu, w, h, &px(0)), upload_bgra(&gpu, w, h, &px(12)));
            let mut both = [false, true].map(|focus| Interpolator::new(&gpu, Quality { adaptive: true, occlusion: true, text_guard: true, focus }).unwrap());
            let mut least = [f32::MAX; 2];
            for round in 0..8 {
                for (it, least) in both.iter_mut().zip(&mut least) {
                    let t = std::time::Instant::now();
                    for _ in 0..300 {
                        it.prepare(&gpu, &a, &b).unwrap();
                    }
                    wait(&gpu, &mark(&gpu));
                    // The first rounds bring the card up to speed.
                    if round > 1 {
                        *least = least.min(t.elapsed().as_secs_f32() * 1000.0 / 300.0);
                    }
                }
            }
            println!("{w}x{h}: {:.2} ms without, {:.2} ms with a focus area", least[0], least[1]);
        }
    }

    #[test]
    #[ignore = "uses the graphics card for half a minute"]
    fn cost_of_each_step_at_4k() {
        use crate::fg::gpu::Scaler;
        use crate::fg::Rect;
        let gpu = Gpu::hardware().unwrap();
        let (w, h) = (3840u32, 2160u32);
        let px = |s: i32| -> Vec<u32> { (0..(w * h) as i32).map(|i| grey(noise((i % w as i32 + s) / 8, i / w as i32 / 8))).collect() };
        let (a, b) = (upload_bgra(&gpu, w, h, &px(0)), upload_bgra(&gpu, w, h, &px(12)));
        let canvas = output(&gpu, w, h);
        let mut it = Interpolator::new(&gpu, Quality { adaptive: true, occlusion: true, text_guard: true, focus: false }).unwrap();
        it.prepare(&gpu, &a, &b).unwrap();
        let time = |name: &str, f: &mut dyn FnMut()| {
            let mut run = |n: u32| {
                let t = std::time::Instant::now();
                (0..n).for_each(|_| f());
                wait(&gpu, &mark(&gpu));
                t.elapsed().as_secs_f32() * 1000.0
            };
            run(20);
            let (few, many) = (run(20), run(220));
            println!("{name}: {:.2} ms", (many - few) / 200.0);
        };
        time("prepare", &mut || it.prepare(&gpu, &a, &b).unwrap());
        let it = it;
        let s = it.sized.as_ref().unwrap();
        for (i, l) in s.levels.iter().enumerate().take(3) {
            let from = if i == 0 { &a } else { &s.levels[i - 1].a };
            time(&format!("  halve to {:?}", l.size), &mut || it.pass(&gpu, &it.halve, Consts { size: of(l.size), weights: [0.3, 0.6, 0.1], ..Default::default() }, &[Some(from)], &l.a, tiles(l.size, 8)).unwrap());
            let c = Consts { size: of(l.size), has_parent: 1, radius: 2, finest: (i == 0) as i32, extra: 1, ..Default::default() };
            time(&format!("  search at {:?}", l.size), &mut || it.pass(&gpu, &it.search, c, &[Some(&l.a), Some(&l.b), s.levels.get(i + 1).map(|p| &p.forward), Some(&s.cut)], &l.forward, tiles(l.size, 64)).unwrap());
        }
        time("  text guard", &mut || it.pass(&gpu, &it.guard, Consts { size: of(s.size), ..Default::default() }, &[Some(&a), Some(&b), Some(&s.guard[0]), Some(&s.cut)], &s.guard[1], tiles(s.size, 8)).unwrap());
        time("draw a made picture", &mut || drop(it.at(&gpu, &a, &b, 0.5).unwrap()));
        let mut scaler = Scaler::new(&gpu).unwrap();
        let all = Rect { x: 0, y: 0, w, h };
        time("put a picture on the canvas", &mut || scaler.draw(&gpu, &b, all, &canvas, all, 0).unwrap());
        let other = output(&gpu, w, h);
        time("copy a picture", &mut || unsafe { gpu.context.CopyResource(&other, &canvas) });
    }

    #[test]
    #[ignore = "keeps the graphics card full for a minute"]
    fn what_a_full_graphics_card_loses() {
        use crate::fg::gpu::Scaler;
        use crate::fg::Rect;
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};
        let (w, h) = (3840u32, 2160u32);
        let all = Rect { x: 0, y: 0, w, h };
        let px = move |s: i32| -> Vec<u32> { (0..(w * h) as i32).map(|i| grey(noise((i % w as i32 + s) / 8, i / w as i32 / 8))).collect() };
        // The stand-in game draws as fast as it can, two frames ahead like real ones.
        let game = move |work: u32, secs: f32, told: Option<std::sync::mpsc::Sender<()>>| {
            let gpu = Gpu::hardware().unwrap();
            let (a, b) = (upload_bgra(&gpu, w, h, &px(0)), upload_bgra(&gpu, w, h, &px(12)));
            let mut it = Interpolator::new(&gpu, Quality::default()).unwrap();
            it.finest = |_| 0; // the same work whatever is done to the helper's
            it.prepare(&gpu, &a, &b).unwrap();
            let (mut ahead, mut n, start) = (std::collections::VecDeque::new(), 0, Instant::now());
            while start.elapsed().as_secs_f32() < secs {
                for _ in 0..work {
                    it.at(&gpu, &a, &b, 0.5).unwrap();
                }
                ahead.push_back(mark(&gpu));
                if ahead.len() > 2 {
                    wait(&gpu, &ahead.pop_front().unwrap());
                    n += 1;
                    if let Some(t) = &told {
                        let _ = t.send(());
                    }
                }
            }
            n as f32 / start.elapsed().as_secs_f32()
        };
        for work in [12, 24, 56] {
            let alone = game(work, 4.0, None);
            println!("the game alone: {alone:.1} fps");
            let (tx, rx) = channel();
            let helper = std::thread::spawn(move || {
                let gpu = Gpu::hardware().unwrap();
                let (a, b) = (upload_bgra(&gpu, w, h, &px(0)), upload_bgra(&gpu, w, h, &px(12)));
                let (canvas, back) = (output(&gpu, w, h), output(&gpu, w, h));
                let mut it = Interpolator::new(&gpu, Quality { adaptive: true, occlusion: true, text_guard: true, ..Default::default() }).unwrap();
                let mut scaler = Scaler::new(&gpu).unwrap();
                let (mut n, mut late) = (0, Duration::ZERO);
                while rx.recv().is_ok() {
                    while rx.try_recv().is_ok() {}
                    let t = Instant::now();
                    it.prepare(&gpu, &a, &b).unwrap();
                    let m = it.at(&gpu, &a, &b, 0.5).unwrap();
                    scaler.draw(&gpu, &m, all, &canvas, all, 0).unwrap();
                    unsafe { gpu.context.CopyResource(&back, &canvas) };
                    wait(&gpu, &mark(&gpu));
                    late += t.elapsed();
                    scaler.draw(&gpu, &b, all, &canvas, all, 0).unwrap();
                    unsafe { gpu.context.CopyResource(&back, &canvas) };
                    wait(&gpu, &mark(&gpu));
                    n += 1;
                }
                (n, late.as_secs_f32() * 1000.0 / n.max(1) as f32)
            });
            let with = game(work, 6.0, Some(tx));
            let (n, late) = helper.join().unwrap();
            println!("  with frame generation: {with:.1} fps ({:.0}% lost), {:.1} pairs a second, first picture after {late:.1} ms", 100.0 * (1.0 - with / alone), n as f32 / 6.0);
        }
    }
}
