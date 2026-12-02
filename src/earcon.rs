//! Short sounds the plugin plays itself, because it cannot speak: Jarvis lets a plugin say something only as the
//! answer to a call, and an answer that comes later (a slow search that found nothing, a track that would not open)
//! has no call to ride on. Without these the speaker goes quiet after «Ищу…» and nobody knows why.

use std::thread;

use crate::audio::{AplaySink, Flags, Sink};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Earcon {
    /// A search that found nothing: two falling notes.
    NotFound,
    /// Something broke (the network, the stream, the output): a low buzz.
    Error,
}

/// Mono at the rate of Jarvis's own voice, which the speaker's default device is known to take.
const RATE: u32 = 48_000;
/// Peak level of a note, of full scale: the system volume does the rest.
const LEVEL: f32 = 0.30;
/// Fade in and out of a note, samples (10 ms): no clicks.
const FADE: usize = 480;

fn tone(out: &mut Vec<i16>, freq: f32, ms: u32, square: bool, level: f32) {
    let n = (RATE as usize * ms as usize) / 1000;
    for i in 0..n {
        let phase = (i as f32 * freq / RATE as f32).fract();
        let wave = if square { if phase < 0.5 { 1.0 } else { -1.0 } } else { (phase * std::f32::consts::TAU).sin() };
        let edge = i.min(n - 1 - i).min(FADE) as f32 / FADE as f32;
        out.push((wave * edge * level * f32::from(i16::MAX)) as i16);
    }
}

fn silence(out: &mut Vec<i16>, ms: u32) {
    out.extend(std::iter::repeat_n(0, (RATE as usize * ms as usize) / 1000));
}

/// The sound of an earcon, mono S16 at `RATE`.
pub fn samples(kind: Earcon) -> Vec<i16> {
    let mut out = Vec::new();
    match kind {
        Earcon::NotFound => {
            tone(&mut out, 660.0, 140, false, LEVEL);
            silence(&mut out, 40);
            tone(&mut out, 440.0, 240, false, LEVEL);
        }
        // A square wave is louder to the ear than a sine of the same peak.
        Earcon::Error => tone(&mut out, 150.0, 450, true, LEVEL * 0.5),
    }
    out
}

/// Plays it on a thread of its own (the caller may be a player that has just failed). A speaker that cannot play
/// it, a busy card for one, stays quiet; the log says so.
pub fn play(kind: Earcon) {
    let spawned = thread::Builder::new().name("sc-earcon".into()).spawn(move || {
        let mut sink = match AplaySink::open(RATE, 1, Flags::new()) {
            Ok(sink) => sink,
            Err(e) => return eprintln!("earcon: {kind:?}: нет вывода: {e}"),
        };
        if sink.write(&samples(kind)).is_ok() {
            sink.finish();
        }
    });
    if let Err(e) = spawned {
        eprintln!("earcon: {kind:?}: нет потока: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sounds_have_their_length_and_stay_below_the_level() {
        let not_found = samples(Earcon::NotFound);
        assert_eq!(not_found.len(), (140 + 40 + 240) * 48);
        let error = samples(Earcon::Error);
        assert_eq!(error.len(), 450 * 48);
        for pcm in [&not_found, &error] {
            let peak = pcm.iter().map(|s| i32::from(*s).abs()).max().unwrap();
            assert!(peak > 3000, "audible: {peak}");
            assert!(peak <= (LEVEL * 32767.0) as i32, "below the level: {peak}");
        }
    }

    #[test]
    fn a_note_starts_and_ends_at_silence() {
        let pcm = samples(Earcon::NotFound);
        assert_eq!(pcm[0], 0);
        assert_eq!(*pcm.last().unwrap(), 0);
        // The gap between the notes is silent.
        assert!(pcm[140 * 48 + 100..140 * 48 + 1800].iter().all(|s| *s == 0));
    }
}
