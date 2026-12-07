//! Chooses the encoded picture size from the bitrate. Below a certain number of bits per pixel
//! the encoder cannot describe a full-size picture, so it falls to its coarsest quality and still
//! overshoots the target; a smaller picture scaled up by the player looks much better.

use std::time::{Duration, Instant};

/// Picture sizes as fractions of the display, largest first.
const LEVELS: [(u32, u32); 5] = [(1, 1), (3, 4), (1, 2), (3, 8), (1, 4)];

/// A size is left once its bits per pixel fall below this.
const LEAVE_BITS_PER_PIXEL: f64 = 0.035;

/// A larger size is chosen once it would get this many bits per pixel. The gap with
/// `LEAVE_BITS_PER_PIXEL` keeps a bitrate near one boundary from switching back and forth, since
/// each switch reopens the encoder and sends a keyframe.
const ENTER_BITS_PER_PIXEL: f64 = 0.06;

/// A larger size waits until the bitrate has allowed it this long.
const ENTER_HOLD: Duration = Duration::from_secs(2);

/// Skipped frames are counted over windows this long.
const SKIP_WINDOW: Duration = Duration::from_secs(1);

/// The host skips a frame when the encoder overshoots the bitrate, which happens only when the
/// encoder cannot make the picture any smaller. More skips than this share of a window mean the
/// picture is too large for this content at this bitrate, whatever its bits per pixel.
const SKIP_LIMIT_DIVISOR: u32 = 10;

/// A size left because of skipped frames needs this much more bitrate before it returns.
const SKIP_RETURN_NUMERATOR: u64 = 3;
const SKIP_RETURN_DENOMINATOR: u64 = 2;

pub struct ResolutionLadder {
    display: (u32, u32),
    frames_per_second: u16,
    level: usize,
    target_bits_per_second: u64,
    larger_allowed_since: Option<Instant>,
    /// For each size, the bitrate below which skipped frames ruled it out.
    skip_floor: [u64; LEVELS.len()],
    window_started: Option<Instant>,
    window_frames: u32,
    window_skips: u32,
    skip_limited: bool,
}

impl ResolutionLadder {
    /// Starts at the largest size the starting bitrate supports.
    #[must_use]
    pub fn new(display: (u32, u32), frames_per_second: u16, target_bits_per_second: u64) -> Self {
        let mut ladder = Self {
            display,
            frames_per_second,
            level: 0,
            target_bits_per_second,
            larger_allowed_since: None,
            skip_floor: [0; LEVELS.len()],
            window_started: None,
            window_frames: 0,
            window_skips: 0,
            skip_limited: false,
        };
        while ladder.level + 1 < LEVELS.len()
            && ladder.bits_per_pixel(ladder.level) < ENTER_BITS_PER_PIXEL
        {
            ladder.level += 1;
        }
        ladder
    }

    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        self.size_at(self.level)
    }

    pub fn set_target(&mut self, target_bits_per_second: u64) {
        self.target_bits_per_second = target_bits_per_second;
    }

    /// Records whether the frame of one tick was encoded or skipped to stay within the bitrate.
    pub fn observe_frame(&mut self, skipped: bool, now: Instant) {
        let started = *self.window_started.get_or_insert(now);
        self.window_frames += 1;
        self.window_skips += u32::from(skipped);
        if now.saturating_duration_since(started) < SKIP_WINDOW {
            return;
        }
        if self.window_skips * SKIP_LIMIT_DIVISOR > self.window_frames {
            self.skip_limited = true;
        }
        self.window_started = Some(now);
        self.window_frames = 0;
        self.window_skips = 0;
    }

    /// Returns the new size when the picture should change size now.
    pub fn update(&mut self, now: Instant) -> Option<(u32, u32)> {
        if std::mem::take(&mut self.skip_limited) && self.level + 1 < LEVELS.len() {
            self.skip_floor[self.level] =
                self.target_bits_per_second * SKIP_RETURN_NUMERATOR / SKIP_RETURN_DENOMINATOR;
            self.level += 1;
            self.changed();
            return Some(self.size());
        }
        let previous = self.level;
        while self.level + 1 < LEVELS.len()
            && self.bits_per_pixel(self.level) < LEAVE_BITS_PER_PIXEL
        {
            self.level += 1;
        }
        if self.level != previous {
            self.changed();
            return Some(self.size());
        }
        if self.level == 0 || !self.can_enter(self.level - 1) {
            self.larger_allowed_since = None;
            return None;
        }
        let since = *self.larger_allowed_since.get_or_insert(now);
        if now.saturating_duration_since(since) < ENTER_HOLD {
            return None;
        }
        while self.level > 0 && self.can_enter(self.level - 1) {
            self.level -= 1;
        }
        self.changed();
        Some(self.size())
    }

    fn can_enter(&self, level: usize) -> bool {
        self.bits_per_pixel(level) >= ENTER_BITS_PER_PIXEL
            && self.target_bits_per_second >= self.skip_floor[level]
    }

    /// A new encoder starts with a keyframe, whose size makes the host skip a few frames, so
    /// counting starts over.
    fn changed(&mut self) {
        self.larger_allowed_since = None;
        self.window_started = None;
        self.window_frames = 0;
        self.window_skips = 0;
        self.skip_limited = false;
    }

    fn size_at(&self, level: usize) -> (u32, u32) {
        let (numerator, denominator) = LEVELS[level];
        // Encoders and chroma subsampling want even sizes; multiples of 8 also keep AV1 blocks whole.
        let scale = |length: u32| (length * numerator / denominator / 8 * 8).max(8);
        (scale(self.display.0), scale(self.display.1))
    }

    fn bits_per_pixel(&self, level: usize) -> f64 {
        let (width, height) = self.size_at(level);
        self.target_bits_per_second as f64
            / (f64::from(width) * f64::from(height) * f64::from(self.frames_per_second))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: (u32, u32) = (2560, 1440);

    #[test]
    fn starts_at_the_largest_size_the_bitrate_supports() {
        assert_eq!(
            ResolutionLadder::new(DISPLAY, 120, 60_000_000).size(),
            DISPLAY
        );
        assert_eq!(
            ResolutionLadder::new(DISPLAY, 120, 20_000_000).size(),
            (1920, 1080)
        );
        assert_eq!(
            ResolutionLadder::new(DISPLAY, 120, 5_000_000).size(),
            (960, 536)
        );
        assert_eq!(
            ResolutionLadder::new(DISPLAY, 120, 500_000).size(),
            (640, 360)
        );
    }

    #[test]
    fn shrinks_at_once_when_the_bitrate_falls() {
        let now = Instant::now();
        let mut ladder = ResolutionLadder::new(DISPLAY, 120, 60_000_000);
        ladder.set_target(8_000_000);
        assert_eq!(ladder.update(now), Some((1280, 720)));
        assert_eq!(ladder.update(now), None);
    }

    #[test]
    fn grows_only_after_the_bitrate_has_allowed_it_for_a_while() {
        let now = Instant::now();
        let mut ladder = ResolutionLadder::new(DISPLAY, 120, 5_000_000);
        ladder.set_target(60_000_000);
        assert_eq!(ladder.update(now), None);
        assert_eq!(ladder.update(now + Duration::from_secs(1)), None);
        assert_eq!(ladder.update(now + ENTER_HOLD), Some(DISPLAY));
    }

    #[test]
    fn a_bitrate_between_the_thresholds_keeps_the_current_size() {
        let now = Instant::now();
        let mut ladder = ResolutionLadder::new(DISPLAY, 120, 60_000_000);
        // 20 Mbit/s gives the full size 0.038 bits per pixel: above the leave threshold.
        ladder.set_target(20_000_000);
        assert_eq!(ladder.update(now), None);
        assert_eq!(ladder.update(now + Duration::from_secs(10)), None);
        assert_eq!(ladder.size(), DISPLAY);
    }

    #[test]
    fn skipped_frames_shrink_the_picture_until_the_bitrate_rises_enough() {
        let now = Instant::now();
        let mut ladder = ResolutionLadder::new(DISPLAY, 120, 60_000_000);
        for tick in 0..=120 {
            ladder.observe_frame(tick % 4 == 0, now + Duration::from_millis(tick * 9));
        }
        assert_eq!(ladder.update(now), Some((1920, 1080)));
        let later = now + Duration::from_secs(5);
        assert_eq!(ladder.update(later), None);
        assert_eq!(ladder.update(later + ENTER_HOLD), None);
        ladder.set_target(90_000_000);
        assert_eq!(ladder.update(later), None);
        assert_eq!(ladder.update(later + ENTER_HOLD), Some(DISPLAY));
    }

    #[test]
    fn a_few_skipped_frames_keep_the_size() {
        let now = Instant::now();
        let mut ladder = ResolutionLadder::new(DISPLAY, 120, 60_000_000);
        for tick in 0..=120 {
            ladder.observe_frame(tick % 20 == 0, now + Duration::from_millis(tick * 9));
        }
        assert_eq!(ladder.update(now), None);
    }

    #[test]
    fn a_short_rise_does_not_grow_the_picture() {
        let now = Instant::now();
        let mut ladder = ResolutionLadder::new(DISPLAY, 120, 5_000_000);
        ladder.set_target(60_000_000);
        assert_eq!(ladder.update(now), None);
        ladder.set_target(5_000_000);
        assert_eq!(ladder.update(now + Duration::from_secs(1)), None);
        ladder.set_target(60_000_000);
        assert_eq!(ladder.update(now + ENTER_HOLD), None);
    }
}
