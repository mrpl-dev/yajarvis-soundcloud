//! What the core's `volume` call means. The core sends it while the music plays: when it changes, and again at each
//! start or resume of the music. It is one number for two things, the level of the music and its ducking while Jarvis
//! talks:
//! - up to YaJarvis 0.10.34: 0.95 when the speaker is quiet, 0.18 while Jarvis talks;
//! - from 0.10.35: 0.95 × «Громкость музыки (YouTube и плагины)» (10–100 %, 50 by default) when quiet, and
//!   min(0.22 × that, 0.18) while Jarvis talks.
//!
//! Up to 0.0.35 the plugin took anything under 0.5 for the ducking: with the core's 50 % the music then stayed down
//! for two minutes after each start and each conversation.
//!
//! The two overlap (0.1045 is the ducking at 50 % and the level at 11 %), so a number is told by the one before it:
//! the ducking is exactly min(0.22 × level, 0.18) of the level, a rise is never the ducking, and the first number of a
//! run of the plugin is the ducking when it is that low (the music mostly starts while Jarvis answers, and a level
//! under 19 % is rare; the next number sets it right).
//!
//! The level becomes the plugin's volume (0.95 is all of it). The ducking stays the plugin's own, deeper than the
//! core's: see `player::DUCK_LEVEL`.

/// The core's level at 100 %, and the only one up to 0.10.34.
pub const FULL: f64 = 0.95;
/// The core's ducking: this share of the level, at most `DUCK_MAX`.
const DUCK_SHARE: f64 = 0.22;
const DUCK_MAX: f64 = 0.18;
/// Numbers closer than this are the same (the core sends a new one only from this difference on).
const SAME: f64 = 1e-4;

/// One number from the core, understood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heard {
    /// The level of the music, per mille of all of it.
    pub level: u32,
    /// Jarvis talks: the music goes down.
    pub duck: bool,
}

/// The numbers the core sent, as far as the next one depends on them.
#[derive(Debug, Default)]
pub struct CoreVolume {
    last: Option<f64>,
    level: Option<f64>,
    ducked: bool,
}

/// The core's ducking of `level`.
fn ducking(level: f64) -> f64 {
    (level * DUCK_SHARE).min(DUCK_MAX)
}

fn per_mille(level: f64) -> u32 {
    ((level / FULL).clamp(0.0, 1.0) * 1000.0).round() as u32
}

impl CoreVolume {
    pub fn hear(&mut self, v: f64) -> Heard {
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { FULL };
        let is_ducking_of = |level: f64| (v - ducking(level)).abs() < SAME;
        let duck = match self.last {
            // Above anything the ducking can be.
            _ if v > DUCK_MAX + SAME => false,
            None => true,
            Some(last) if (v - last).abs() < SAME => self.ducked,
            Some(last) if v > last => false,
            Some(last) => is_ducking_of(last) || self.level.is_some_and(is_ducking_of),
        };
        if duck {
            // The number before was the level this is the ducking of (also when it was taken for the ducking, being
            // the first one).
            if let Some(last) = self.last.filter(|last| *last > v && is_ducking_of(*last)) {
                self.level = Some(last);
            }
            // The first number: the level it is the ducking of. At the cap of 0.18 the level is 82–100 %: all of it.
            if self.level.is_none() {
                self.level = Some(if v < DUCK_MAX - SAME { v / DUCK_SHARE } else { FULL });
            }
        } else {
            self.level = Some(v);
        }
        self.last = Some(v);
        self.ducked = duck;
        Heard { level: per_mille(self.level.unwrap_or(FULL)), duck }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The core's numbers (YaJarvis 0.10.35 `music::music_gain`).
    fn core(percent: i64, duck: bool) -> f64 {
        let base = 0.95 * (percent.clamp(10, 100) as f64 / 100.0);
        if duck { (base * 0.22).min(0.18) } else { base }
    }

    fn heard(level: u32, duck: bool) -> Heard {
        Heard { level, duck }
    }

    #[test]
    fn the_older_core_is_understood_as_before() {
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(0.18), heard(1000, true), "the music starts while Jarvis answers");
        assert_eq!(c.hear(0.95), heard(1000, false));
        assert_eq!(c.hear(0.18), heard(1000, true));
        assert_eq!(c.hear(0.95), heard(1000, false));
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(0.95), heard(1000, false), "started from the panel");
        assert_eq!(c.hear(0.95), heard(1000, false), "sent again at a resume");
    }

    #[test]
    fn the_core_s_music_volume_is_the_level_and_its_ducking_is_told_from_it() {
        // 50 % by default: 0.475 was taken for the ducking up to 0.0.35.
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(core(50, false)), heard(500, false));
        assert_eq!(c.hear(core(50, true)), heard(500, true));
        assert_eq!(c.hear(core(50, false)), heard(500, false));
        assert_eq!(c.hear(core(50, false)), heard(500, false), "the same again at a resume");
        // The music starts while Jarvis answers: the first number is the ducking, and its level is known from it.
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(core(50, true)), heard(500, true));
        assert_eq!(c.hear(core(50, true)), heard(500, true), "the same again at a start under the ducking");
        assert_eq!(c.hear(core(50, false)), heard(500, false));
        // At the cap (82 % and up) the first ducking tells only that the level is high.
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(core(90, true)), heard(1000, true));
        assert_eq!(c.hear(core(90, false)), heard(900, false));
        assert_eq!(c.hear(core(90, true)), heard(900, true));
    }

    #[test]
    fn a_low_level_is_not_the_ducking() {
        // 11 % sends what 50 % sends for the ducking.
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(core(15, true)), heard(150, true));
        assert_eq!(c.hear(core(11, false)), heard(110, false), "moved in the panel: a rise");
        assert_eq!(c.hear(core(11, true)), heard(110, true));
        assert_eq!(c.hear(core(11, false)), heard(110, false));
        // Moved down below the ducking's cap while the music plays: no ducking of the level before.
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(core(100, false)), heard(1000, false));
        assert_eq!(c.hear(core(15, false)), heard(150, false));
        assert_eq!(c.hear(core(18, false)), heard(180, false));
        assert_eq!(c.hear(core(18, true)), heard(180, true));
        assert_eq!(c.hear(core(50, false)), heard(500, false));
        assert_eq!(c.hear(core(40, false)), heard(400, false));
    }

    #[test]
    fn a_low_first_level_is_set_right_by_the_next_conversation() {
        // Started from the panel at 15 %, right after a start of the plugin: taken for the ducking.
        let mut c = CoreVolume::default();
        assert!(c.hear(core(15, false)).duck);
        // The ducking of it shows what it was.
        assert_eq!(c.hear(core(15, true)), heard(150, true));
        assert_eq!(c.hear(core(15, false)), heard(150, false));
    }

    #[test]
    fn odd_numbers_do_not_break_it() {
        let mut c = CoreVolume::default();
        assert_eq!(c.hear(f64::NAN), heard(1000, false));
        assert_eq!(c.hear(2.0), heard(1000, false));
        assert_eq!(c.hear(-1.0), heard(0, false), "a fall that is no ducking of 1.0: the level");
    }
}
