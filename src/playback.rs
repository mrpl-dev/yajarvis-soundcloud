//! One track from the first byte to the last: opens the stream, plays it, and opens it again where it must go on
//! (a jump back or far forward, a download that broke off).

use std::sync::atomic::Ordering;

use crate::{
    audio::{self, Flags, OpenSink, Outcome},
    sc::{Client, Opened, Track},
};

/// A broken download is resumed this many times in a row (the count starts over when the sound goes on).
const RESUMES: u32 = 3;

/// Plays `track` from `start_ms` until it ends, is stopped, or fails for good. `ready`: its stream opened ahead
/// (`Client::open_ahead`), used when the track starts from the beginning.
pub fn play_track(client: &Client, track: &Track, flags: &Flags, open: OpenSink, start_ms: u64, mut ready: Option<Opened>) -> Outcome {
    let duration = track.duration.unwrap_or(0);
    let (mut target, mut resumes) = (start_ms, 0u32);
    loop {
        if flags.stop.load(Ordering::Acquire) {
            return Outcome::Stopped;
        }
        let opened = match ready.take().filter(|_| target == 0) {
            Some(opened) => Ok(opened),
            None => client.open_from(track, target),
        };
        let (reader, kind, started) = match opened {
            Ok(opened) => opened,
            Err(e) => return Outcome::Failed(e.to_string()),
        };
        flags.start_ms.store(started, Ordering::Release);
        flags.seekable.store(track.stream_seekable(), Ordering::Release);
        flags.position_ms.store(started.max(target), Ordering::Release);
        // The stream may begin earlier than asked (an HLS segment starts where it starts): decoded silently up to
        // the target.
        let before = flags.position_ms.load(Ordering::Acquire);
        match audio::play(reader, kind, open, flags, target, duration) {
            Outcome::Seek(to) => {
                target = to;
                resumes = 0;
            }
            Outcome::Failed(e) => {
                let at = flags.position_ms.load(Ordering::Acquire);
                if flags.stop.load(Ordering::Acquire) || resumes >= RESUMES {
                    return Outcome::Failed(e);
                }
                // Went on since the last open: a new break, not the same one again.
                resumes = if at > before + 2_000 { 1 } else { resumes + 1 };
                eprintln!("playback: {e}; resuming at {}:{:02} ({resumes}/{RESUMES})", at / 60_000, at / 1000 % 60);
                target = at;
            }
            done => return done,
        }
    }
}
