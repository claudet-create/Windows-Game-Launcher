//! When frame generation runs, and how the game's frame rate is measured for it.

use std::time::{Duration, Instant};

use crate::db::settings::FgMode;

/// A longer gap than this is a stall (loading, alt-tab), not a frame rate.
const STALL: Duration = Duration::from_millis(100);

/// The average time between the game's frames.
#[derive(Default)]
pub struct Pacer {
    last: Option<Instant>,
    average: Option<Duration>,
    /// The time the game's last frame took (none after a stall).
    pub gap: Option<Duration>,
}

impl Pacer {
    /// Notes a frame; the average is known from the second one on, and starts again after a stall.
    /// `frames` counts what the game delivered since the last call. Without the ones we skipped, a
    /// helper running late would take its own pace for the game's, and never catch up.
    pub fn on_real(&mut self, now: Instant, frames: u32) -> Option<Duration> {
        self.gap = self.last.replace(now).map(|l| now.duration_since(l)).filter(|g| *g <= STALL).map(|g| g / frames.max(1));
        self.average = self.gap.map(|g| self.average.map_or(g, |a| a.mul_f32(0.8) + g.mul_f32(0.2)));
        self.average
    }
}

/// Whether to leave a game alone because it runs too slowly. Then the card has nothing to spare: added
/// frames come late and unevenly, and making them slows the game further.
#[derive(Default)]
pub struct Aside {
    on: bool,
    /// How many seconds in a row the game has been too slow (or, while aside, fast enough).
    streak: u32,
    /// Seconds since it came back.
    back: u32,
    /// How many seconds to stay aside at least, and how many are left.
    stay: u32,
    left: u32,
}

impl Aside {
    pub fn on(&self) -> bool {
        self.on
    }

    /// Takes the game's frame rate, once a second. True when `on` changed.
    pub fn second(&mut self, fps: u32) -> bool {
        self.left = self.left.saturating_sub(1);
        self.back += 1;
        if fps == 0 {
            return false; // a still picture or a loading screen says nothing
        }
        // Coming back needs a little more than staying, so a game near the limit doesn't flip.
        let counts = if self.on { fps >= 24 } else { fps < 20 };
        self.streak = if counts { self.streak + 1 } else { 0 };
        if self.streak < if self.on { 2 } else { 3 } || self.left > 0 {
            return false;
        }
        self.on = !self.on;
        if self.on {
            // Slow again soon after coming back: the added frames are what slows it.
            self.stay = if self.stay > 0 && self.back < 60 { (self.stay * 2).min(600) } else { 10 };
            self.left = self.stay;
        }
        (self.streak, self.back) = (0, 0);
        true
    }
}

/// Frames shown per real one (the fewest, for the modes where that varies).
fn multiplier(mode: FgMode) -> f32 {
    match mode {
        FgMode::X1_5 => 1.5,
        FgMode::X2 => 2.0,
        FgMode::X3 => 3.0,
        FgMode::X4 => 4.0,
        FgMode::Fidelity => 1.25,
        FgMode::Off | FgMode::Dynamic | FgMode::Hitch => 1.0,
    }
}

/// Decides which mode runs right now, and which moments between two real frames to show.
pub struct Chooser {
    wanted: FgMode,
    /// Seconds per screen refresh.
    refresh: f32,
    running: FgMode,
    changed: Option<Instant>,
    /// The game's frame time over about a second (in seconds) and when it was last updated. Single
    /// frames vary too much to choose a mode by.
    typical: Option<(f32, Instant)>,
    /// Dynamic only: until when to stay at 2× or less, after more filled the graphics card.
    eased_until: Option<Instant>,
    /// How long to do that next time.
    ease: Duration,
    /// 1.5× alternates between two lists.
    second: bool,
    /// Hitch filler: the time the game's last frame took, and how many usual ones that is.
    pub gap: Option<Duration>,
    stretch: f32,
    /// Fidelity generation: a generated frame comes after this many real ones, and how many have been.
    every: u32,
    since: u32,
}

impl Chooser {
    /// `refresh_hz` 0 (unknown) counts as 60.
    pub fn new(wanted: FgMode, refresh_hz: u32) -> Chooser {
        let refresh = 1.0 / if refresh_hz == 0 { 60.0 } else { refresh_hz as f32 };
        Chooser { wanted, refresh, running: FgMode::Off, changed: None, typical: None, eased_until: None, ease: Duration::from_secs(30), second: false, gap: None, stretch: 1.0, every: 2, since: 0 }
    }

    /// Like `new`, aiming for `target` frames a second (0: as many as the screen shows). The light modes
    /// don't add enough frames for that to matter.
    pub fn aiming(wanted: FgMode, refresh_hz: u32, target: u32) -> Chooser {
        let light = matches!(wanted, FgMode::Fidelity | FgMode::Hitch);
        let screen = if refresh_hz == 0 { 60 } else { refresh_hz };
        Chooser::new(wanted, if target == 0 || light { screen } else { target.min(screen) })
    }

    /// The mode in use (Off while paused).
    pub fn running(&self) -> FgMode {
        self.running
    }

    /// The running mode's earliest moment. A moment `t` is shown `t - lead` intervals after the real
    /// frame arrives, which spaces every mode's frames evenly.
    pub fn lead(&self) -> f32 {
        match self.running {
            FgMode::X2 | FgMode::Fidelity => 1.0 / 2.0,
            FgMode::X4 | FgMode::Hitch => 1.0 / 4.0,
            _ => 1.0 / 3.0,
        }
    }

    /// How long after the real frame arrives to show moment `t`.
    pub fn after(&self, t: f32, interval: Duration) -> Duration {
        // A frame that took too long is spread over the time it took, but waits only as long as any other.
        let interval = self.typical.filter(|_| self.running == FgMode::Hitch).map_or(interval, |(t, _)| Duration::from_secs_f32(t));
        interval.mul_f32(((t - 1.0) * self.stretch + 1.0 - self.lead()).max(0.0))
    }

    /// What to show for a real frame: moments from just after the previous one (0) to this one (1).
    /// Empty means only the real frame, because no mode's frames would fit the screen.
    pub fn choose(&mut self, now: Instant, interval: Option<Duration>, gpu_load: u32) -> &'static [f32] {
        let Some(interval) = interval.map(|i| i.as_secs_f32()) else {
            self.second = false;
            return &[]; // a stall: carry on where we were once frames come again
        };
        let typical = match self.typical {
            Some((t, at)) => t + (interval - t) * now.duration_since(at).as_secs_f32().min(1.0),
            None => interval,
        };
        self.typical = Some((typical, now));
        // Starting needs a little more room than staying, so a game near a limit doesn't flip.
        let fits = |m: FgMode| typical >= multiplier(m) * self.refresh * if m == self.running { 0.90 } else { 0.97 };
        let full = gpu_load >= 95;
        if full && multiplier(self.running) > 2.0 && self.wanted == FgMode::Dynamic {
            // The extra frames filled the card. Trying again straight away would go round in circles.
            self.eased_until = Some(now + self.ease);
            self.ease = (self.ease * 2).min(Duration::from_secs(600));
        }
        let most = match self.wanted {
            FgMode::Dynamic if full || self.eased_until.is_some_and(|u| now < u) => 2.0,
            FgMode::Dynamic => 4.0,
            picked => multiplier(picked), // the number you pick is the most it uses
        };
        let next = match self.wanted {
            own @ (FgMode::Fidelity | FgMode::Hitch) => Some(own).filter(|m| fits(*m)),
            _ => [FgMode::X4, FgMode::X3, FgMode::X2, FgMode::X1_5].into_iter().find(|m| multiplier(*m) <= most && fits(*m)),
        }
        .unwrap_or_default();
        let too_soon = multiplier(next) > multiplier(self.running) && self.changed.is_some_and(|c| now.duration_since(c) < Duration::from_secs(1));
        if next != self.running && !too_soon {
            self.running = next;
            self.changed = Some(now);
            self.second = false;
        }
        self.stretch = 1.0;
        match self.running {
            FgMode::Fidelity => {
                if self.since == 0 {
                    self.every = (2..4).find(|n| typical >= (1.0 + 1.0 / *n as f32) * self.refresh * 0.98).unwrap_or(4);
                }
                self.since = (self.since + 1) % self.every;
                // Every real frame is shown on time, so only the one in between is WGL's.
                if self.since == 0 { &[1.0 / 2.0, 1.0] } else { &[1.0] }
            }
            FgMode::Hitch => {
                let took = self.gap.map_or(1.0, |g| g.as_secs_f32() / typical);
                if took < 1.6 {
                    return &[1.0];
                }
                // Real frames wait three quarters of a frame, so the last one that should have come is
                // only a little late. Earlier ones are past helping.
                self.stretch = took;
                match took.round() as u32 {
                    ..=2 => &[1.0 / 2.0, 1.0],
                    3 => &[2.0 / 3.0, 1.0],
                    _ => &[3.0 / 4.0, 1.0],
                }
            }
            FgMode::X1_5 => {
                self.second = !self.second;
                // Every other real frame falls on time; the rest are replaced by generated ones.
                if self.second { &[2.0 / 3.0] } else { &[1.0 / 3.0, 1.0] }
            }
            FgMode::X2 => &[1.0 / 2.0, 1.0],
            FgMode::X3 => &[1.0 / 3.0, 2.0 / 3.0, 1.0],
            FgMode::X4 => &[1.0 / 4.0, 2.0 / 4.0, 3.0 / 4.0, 1.0],
            FgMode::Off | FgMode::Dynamic => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: f32) -> Duration {
        Duration::from_secs_f32(v / 1000.0)
    }

    /// The mode running after a second of steady frames at `fps`.
    fn settles_on(c: &mut Chooser, t: &mut Instant, fps: f32, load: u32) -> FgMode {
        for _ in 0..3 {
            *t += ms(600.0);
            c.choose(*t, Some(ms(1000.0 / fps)), load);
        }
        c.running()
    }

    fn fresh(wanted: FgMode, fps: f32) -> FgMode {
        settles_on(&mut Chooser::new(wanted, 144), &mut Instant::now(), fps, 0)
    }

    /// How many seconds at `fps` until it steps aside or comes back (none within 1000).
    fn seconds_until_it_changes(a: &mut Aside, fps: u32) -> Option<u32> {
        (1..=1000).find(|_| a.second(fps))
    }

    #[test]
    fn a_game_that_runs_too_slowly_is_left_alone_until_it_recovers() {
        let mut a = Aside::default();
        for fps in [144, 60, 30, 24, 20, 0] {
            assert_eq!(seconds_until_it_changes(&mut a, fps), None, "{fps} fps");
        }
        a.second(8);
        a.second(8);
        assert!(!a.second(60) && !a.on(), "a short dip doesn't count");
        assert_eq!(seconds_until_it_changes(&mut a, 8), Some(3));
        assert!(a.on());
        assert_eq!(seconds_until_it_changes(&mut a, 21), None, "hardly better");
        assert_eq!(seconds_until_it_changes(&mut a, 24), Some(2));
        assert!(!a.on());
    }

    #[test]
    fn stays_away_longer_each_time_coming_back_slows_the_game_again() {
        let mut a = Aside::default();
        let mut away = vec![];
        for _ in 0..8 {
            assert_eq!(seconds_until_it_changes(&mut a, 8), Some(3));
            away.push(seconds_until_it_changes(&mut a, 60).unwrap());
        }
        assert_eq!(away, [10, 20, 40, 80, 160, 320, 600, 600]);
        for _ in 0..60 {
            a.second(40); // it went well for a minute
        }
        seconds_until_it_changes(&mut a, 8);
        assert_eq!(seconds_until_it_changes(&mut a, 60), Some(10));
    }

    #[test]
    fn a_picked_number_is_the_most_it_uses() {
        use FgMode::*;
        for (picked, fps, runs) in [
            (X2, 72.0, X2), (X2, 36.0, X2), (X2, 96.0, X1_5), (X3, 48.0, X3), (X3, 72.0, X2), (X4, 36.0, X4), (X4, 48.0, X3),
            (X4, 80.0, X1_5), (X4, 144.0, Off), (X1_5, 96.0, X1_5), (X1_5, 36.0, X1_5),
        ] {
            assert_eq!(fresh(picked, fps), runs, "{picked:?} at {fps}");
        }
        assert!(Chooser::new(X2, 144).choose(Instant::now(), None, 0).is_empty(), "no frame rate yet");
        assert_eq!(settles_on(&mut Chooser::new(X2, 0), &mut Instant::now(), 30.0, 0), X2, "an unknown screen counts as 60 Hz");
        assert_eq!(settles_on(&mut Chooser::new(X2, 0), &mut Instant::now(), 60.0, 0), Off);
        assert_eq!(fresh(Off, 30.0), Off);
    }

    #[test]
    fn a_target_gets_as_close_as_it_can_without_going_over() {
        use FgMode::*;
        for (wanted, target, fps, runs) in [
            (Dynamic, 0, 36.0, X4), (Dynamic, 120, 38.0, X3), (Dynamic, 120, 30.0, X4), (Dynamic, 120, 55.0, X2), (Dynamic, 60, 38.0, X1_5), (Dynamic, 60, 60.0, Off),
            (X2, 120, 38.0, X2), (Dynamic, 240, 36.0, X4), (Hitch, 60, 100.0, Hitch),
        ] {
            let mut c = Chooser::aiming(wanted, 144, target);
            assert_eq!(settles_on(&mut c, &mut Instant::now(), fps, 0), runs, "{wanted:?}, {target} from {fps}");
        }
    }

    #[test]
    fn a_mode_that_runs_keeps_running_a_little_past_its_limit() {
        assert_eq!(fresh(FgMode::X2, 78.0), FgMode::X1_5, "too fast to start 2×");
        let (mut c, mut t) = (Chooser::new(FgMode::X2, 144), Instant::now());
        assert_eq!(settles_on(&mut c, &mut t, 72.0, 0), FgMode::X2);
        assert_eq!(settles_on(&mut c, &mut t, 78.0, 0), FgMode::X2, "still close enough");
        assert_eq!(settles_on(&mut c, &mut t, 82.0, 0), FgMode::X1_5);
    }

    /// When pictures are shown (ms) and what moment of the game each shows (ms), for a game whose
    /// frames arrive at `at`.
    fn shown(mode: FgMode, at: &[f32]) -> Vec<(f32, f32)> {
        let (mut c, mut pacer, start) = (Chooser::new(mode, 144), Pacer::default(), Instant::now());
        let (mut out, mut before) = (Vec::new(), 0.0);
        for &now in at {
            let interval = pacer.on_real(start + ms(now), 1);
            c.gap = pacer.gap;
            let moments = c.choose(start + ms(now), interval, 0);
            match interval {
                Some(i) if !moments.is_empty() => out.extend(moments.iter().map(|&t| (now + c.after(t, i).as_secs_f32() * 1000.0, before + t * (now - before)))),
                _ => out.push((now, now)),
            }
            before = now;
        }
        out
    }

    #[test]
    fn hitch_filler_only_adds_a_frame_where_the_game_missed_one() {
        let (frame, usual) = (1000.0 / 60.0, 60);
        let steady: Vec<f32> = (0..usual).map(|i| i as f32 * frame).collect();
        assert_eq!(shown(FgMode::Hitch, &steady).len(), usual, "a steady game is left alone");
        for missed in [1, 2, 3] {
            let at: Vec<f32> = (0..usual).filter(|i| !(30..30 + missed).contains(i)).map(|i| i as f32 * frame).collect();
            let got = shown(FgMode::Hitch, &at);
            assert_eq!(got.len(), at.len() + 1, "{missed} missed");
            let longest = |v: &[f32]| v.windows(2).skip(3).map(|w| w[1] - w[0]).fold(0.0, f32::max);
            let (pictures, real) = (longest(&got.iter().map(|p| p.0).collect::<Vec<_>>()), longest(&at));
            assert!(pictures < real - 0.7 * frame, "{missed} missed: {real} ms without, {pictures} ms with");
            assert!(got.windows(2).all(|w| w[1].0 > w[0].0 && w[1].1 > w[0].1), "in order");
        }
        assert_eq!(fresh(FgMode::Hitch, 60.0), FgMode::Hitch);
        assert_eq!(fresh(FgMode::Hitch, 200.0), FgMode::Off, "the screen can't show all of them anyway");
    }

    #[test]
    fn fidelity_shows_every_real_frame_and_few_others() {
        for (fps, every) in [(48.0, 2), (72.0, 2), (105.0, 3), (112.0, 4)] {
            let at: Vec<f32> = (0..121).map(|i| i as f32 * 1000.0 / fps).collect();
            let got = shown(FgMode::Fidelity, &at);
            let real = got.iter().filter(|p| at.iter().any(|a| (a - p.1).abs() < 0.01)).count();
            assert_eq!(real, at.len(), "every real frame at {fps}");
            let made = got.len() - real;
            assert!(made.abs_diff(120 / every) <= 1, "{made} made at {fps}");
            // Each picture is shown the same time after its moment, so motion stays even.
            let late: Vec<f32> = got.iter().skip(2).map(|p| p.0 - p.1).collect();
            assert!(late.iter().all(|l| (l - late[0]).abs() < 0.1), "{late:?}");
        }
        assert_eq!(fresh(FgMode::Fidelity, 144.0), FgMode::Off);
    }

    #[test]
    fn dynamic_picks_the_largest_that_fits() {
        use FgMode::*;
        for (fps, want) in [(30.0, X4), (36.0, X4), (48.0, X3), (60.0, X2), (72.0, X2), (96.0, X1_5), (144.0, Off)] {
            assert_eq!(fresh(Dynamic, fps), want, "at {fps}");
        }
    }

    #[test]
    fn dynamic_moves_down_at_once_but_up_only_after_a_second() {
        let (mut c, t) = (Chooser::new(FgMode::Dynamic, 144), Instant::now());
        let mut at = |after: f32, fps: f32| {
            c.choose(t + ms(after), Some(ms(1000.0 / fps)), 0);
            c.running()
        };
        assert_eq!(at(0.0, 48.0), FgMode::X3);
        assert_eq!(at(1500.0, 72.0), FgMode::X2, "down at once");
        assert_eq!(at(2400.0, 30.0), FgMode::X2, "not up yet");
        assert_eq!(at(2600.0, 30.0), FgMode::X4);
    }

    #[test]
    fn dynamic_stays_at_two_while_the_graphics_card_is_full() {
        let (mut c, mut t) = (Chooser::new(FgMode::Dynamic, 144), Instant::now());
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 95), FgMode::X2, "full from the start");
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 60), FgMode::X4);
        // 4× itself filled the card: don't climb straight back into it, and wait longer each time.
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 95), FgMode::X2);
        t += ms(20_000.0);
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 60), FgMode::X2);
        t += ms(10_000.0);
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 60), FgMode::X4);
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 95), FgMode::X2);
        t += ms(40_000.0);
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 60), FgMode::X2, "longer the second time");
        t += ms(20_000.0);
        assert_eq!(settles_on(&mut c, &mut t, 36.0, 60), FgMode::X4);
        assert_eq!(settles_on(&mut Chooser::new(FgMode::X4, 144), &mut t, 36.0, 100), FgMode::X4, "a mode you picked stays");
    }

    #[test]
    fn uneven_frame_times_near_a_limit_dont_flip_the_mode() {
        // A minute of play whose frame times vary by about 10%, plus a 25 ms hitch every second.
        for (mode, fps) in [(FgMode::X2, 72.0), (FgMode::X2, 77.0), (FgMode::X2, 85.0), (FgMode::Dynamic, 52.0), (FgMode::Dynamic, 76.0)] {
            let (mut c, mut pacer, mut t) = (Chooser::new(mode, 144), Pacer::default(), Instant::now());
            let (mut random, mut changes, mut last) = (1u32, 0, None);
            for n in 0..(fps * 60.0) as u32 {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let jitter = 1.0 + 0.17 * ((random >> 8) as f32 / (1 << 23) as f32 - 1.0);
                t += if n % fps as u32 == 0 { ms(25.0) } else { ms(1000.0 / fps * jitter) };
                c.choose(t, pacer.on_real(t, 1), 0);
                changes += (last.replace(c.running()) != Some(c.running())) as u32;
            }
            assert!(changes <= 4, "{mode:?} at {fps}: {changes} changes in a minute");
        }
    }

    #[test]
    fn a_busy_helper_doesnt_mistake_itself_for_a_slow_game() {
        // 3× shows its last picture 87% of the way through a frame, and then needs 3 ms more.
        let (start, game) = (Instant::now(), 1000.0 / 52.0);
        let (mut p, mut now, mut seen) = (Pacer::default(), 0.0f32, 0u32);
        let mut interval = Some(ms(23.0)); // already behind
        for _ in 0..200 {
            now += interval.map_or(0.0, |i| i.as_secs_f32() * 1000.0) * 0.867 + 3.0;
            let newest = ((now / game).floor() as u32).max(seen + 1); // skips to it, or waits for the next
            now = now.max(newest as f32 * game);
            interval = p.on_real(start + ms(now), newest - seen);
            seen = newest;
        }
        let got = interval.unwrap().as_secs_f32() * 1000.0;
        assert!((got - game).abs() < 0.8, "the game takes {game} ms a frame, measured {got}");
    }

    #[test]
    fn a_stall_only_pauses() {
        let (mut c, mut t) = (Chooser::new(FgMode::X3, 144), Instant::now());
        assert_eq!(settles_on(&mut c, &mut t, 48.0, 0), FgMode::X3);
        assert!(c.choose(t, None, 0).is_empty());
        assert_eq!(c.choose(t + ms(21.0), Some(ms(20.8)), 0).len(), 3, "carries on without a wait");
    }

    #[test]
    fn one_and_a_half_alternates_and_restarts() {
        let (mut c, t) = (Chooser::new(FgMode::X1_5, 144), Instant::now());
        let gap = Some(ms(1000.0 / 96.0));
        assert_eq!(c.choose(t, gap, 0), [2.0 / 3.0]);
        assert_eq!(c.choose(t, gap, 0), [1.0 / 3.0, 1.0]);
        assert_eq!(c.choose(t, gap, 0), [2.0 / 3.0]);
        assert!(c.choose(t, None, 0).is_empty());
        assert_eq!(c.choose(t, gap, 0), [2.0 / 3.0], "starts over after a pause");
    }

    #[test]
    fn shown_frames_are_evenly_spaced() {
        for (mode, per_frame, fps) in [(FgMode::X1_5, 1.5, 96.0), (FgMode::X2, 2.0, 72.0), (FgMode::X3, 3.0, 48.0), (FgMode::X4, 4.0, 36.0)] {
            let mut c = Chooser::new(mode, 144);
            let mut shown = Vec::new();
            for n in 0..4 {
                let moments = c.choose(Instant::now(), Some(ms(1000.0 / fps)), 0);
                shown.extend(moments.iter().map(|t| n as f32 + t));
                assert!(moments[0] >= c.lead(), "{mode:?} would have to show a frame before it exists");
            }
            assert_eq!(shown.len(), (per_frame * 4.0) as usize, "{mode:?}");
            assert!(shown.windows(2).all(|w| (w[1] - w[0] - 1.0 / per_frame).abs() < 1e-5), "{mode:?}: {shown:?}");
        }
    }

    #[test]
    fn pacer_averages_the_gaps_between_frames() {
        let t = Instant::now();
        let mut p = Pacer::default();
        assert_eq!(p.on_real(t, 1), None, "one frame has no gap yet");
        let near = |got: Option<Duration>, want: f32| assert!((got.unwrap().as_secs_f32() * 1000.0 - want).abs() < 0.01, "{got:?} vs {want}");
        near(p.on_real(t + ms(10.0), 1), 10.0);
        near(p.on_real(t + ms(20.0), 1), 10.0);
        near(p.on_real(t + ms(40.0), 1), 12.0);
    }

    #[test]
    fn a_stall_starts_the_average_again() {
        // A loading screen must not leave a huge average that then delays every real frame.
        let t = Instant::now();
        let mut p = Pacer::default();
        p.on_real(t, 1);
        p.on_real(t + ms(16.0), 1);
        assert_eq!(p.on_real(t + ms(516.0), 1), None);
        assert_eq!(p.on_real(t + ms(532.0), 1).map(|d| d.as_millis()), Some(16));
    }
}
