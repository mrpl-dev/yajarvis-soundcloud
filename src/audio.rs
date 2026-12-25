//! Decodes one track (symphonia: MP3, AAC in ADTS or in fragmented MP4) and writes it to a sink, honouring pause,
//! stop, seek and ducking. The sink on the speaker is `aplay` into ALSA's shared mixer, the way Jarvis's own core
//! and its YouTube module play; on the PC a WAV file or nothing.
//!
//! The loop is soundya's player.rs (the same author, MIT) without its card handling, equalizer and visualizer.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, DecoderOptions},
    errors::Error as SymError,
    formats::FormatOptions,
    io::{MediaSourceStream, MediaSourceStreamOptions, ReadOnlySource},
    meta::MetadataOptions,
    probe::Hint,
};

use crate::sc::Kind;

/// How far written sound runs ahead of the clock on a real-time sink: what waits in the pipe and in ALSA is
/// what a pause or a duck cannot take back, so it is kept short.
const LEAD_MS: u64 = 300;

/// A jump forward further than this is a new stream at the target, where the stream allows it: decoding the whole
/// way there downloads and decodes everything in between. Nearer than this the audio is mostly downloaded already.
const FAR_JUMP_MS: u64 = 20_000;

/// Shared between the player thread and whoever controls it.
pub struct Flags {
    pub stop: AtomicBool,
    pub paused: AtomicBool,
    pub position_ms: AtomicU64,
    /// Requested jump: target position + 1 (0 = none). See `Flags::seek`.
    seek: AtomicU64,
    /// The stream can be opened in the middle (HLS, by its segments).
    pub seekable: AtomicBool,
    /// Where this stream starts in the track, ms (opened in the middle): positions count from it.
    pub start_ms: AtomicU64,
    /// The plugin's own volume, per mille (1000 = as decoded).
    pub volume: AtomicU32,
    /// Ducking while Jarvis or Alice talks, per mille (1000 = none).
    pub duck: AtomicU32,
    /// The output process, so that a stop or a pause cuts what is queued at once.
    pub sink_pid: AtomicI32,
}

impl Flags {
    pub fn new() -> Arc<Flags> {
        Arc::new(Flags {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            position_ms: AtomicU64::new(0),
            seek: AtomicU64::new(0),
            seekable: AtomicBool::new(false),
            start_ms: AtomicU64::new(0),
            volume: AtomicU32::new(1000),
            duck: AtomicU32::new(1000),
            sink_pid: AtomicI32::new(0),
        })
    }

    /// Jumps to `ms`. A near jump forward continues the same download (the audio in between is decoded silently);
    /// a jump back or far forward ends the track with `Outcome::Seek`, so it is opened again at the target.
    pub fn seek(&self, ms: u64) {
        self.seek.store(ms + 1, Ordering::Release);
        self.cut_sink();
    }

    /// Throws away what is queued in the output (a pause, a stop, a jump): SIGINT, which lets `aplay` detach from
    /// ALSA's mixer cleanly. The write that was waiting fails and the loop sees why.
    pub fn cut_sink(&self) {
        let pid = self.sink_pid.load(Ordering::Acquire);
        if pid > 0 {
            unsafe { libc::kill(pid, libc::SIGINT) };
        }
    }

    pub fn level(&self) -> f32 {
        (self.volume.load(Ordering::Acquire) as f32 / 1000.0) * (self.duck.load(Ordering::Acquire) as f32 / 1000.0)
    }
}

pub enum Outcome {
    Finished,
    Stopped,
    Failed(String),
    /// Jump back (or far forward) to this position: open the track again there.
    Seek(u64),
}

/// Where decoded sound goes.
pub trait Sink: Send {
    fn write(&mut self, pcm: &[i16]) -> io::Result<()>;
    /// What waits in the card is thrown away (a pause, a stop, a jump).
    fn stop_now(&mut self);
    /// The track ended: what is queued plays out.
    fn finish(&mut self);
    /// Writes are paced to the clock (a speaker), not as fast as possible (a file).
    fn realtime(&self) -> bool;
}

/// Opens a sink for a stream of `rate` Hz and `channels` channels.
pub type OpenSink<'a> = &'a dyn Fn(u32, usize) -> io::Result<Box<dyn Sink>>;

/// Volume ramp for ducking: 80 ms down, 300 ms back up.
pub struct Gain(f32);

impl Gain {
    pub fn new(level: f32) -> Self {
        Self(level)
    }

    pub fn apply(&mut self, samples: &mut [i16], channels: usize, rate: u32, target: f32) {
        let target = target.clamp(0.0, 1.0);
        if self.0 == 1.0 && target == 1.0 {
            return;
        }
        let span = if target < self.0 { 0.08 } else { 0.3 };
        let step = 1.0 / (rate as f32 * span);
        for frame in samples.chunks_exact_mut(channels.max(1)) {
            self.0 = if target < self.0 { (self.0 - step).max(target) } else { (self.0 + step).min(target) };
            for s in frame {
                *s = (*s as f32 * self.0) as i16;
            }
        }
    }
}

/// `skip_ms`: decode silently up to here (resuming a track that broke off, or a near jump forward).
/// `duration_ms`: the track's length, to tell a broken download from the real end.
pub fn play(source: Box<dyn Read + Send + Sync>, kind: Kind, open: OpenSink, flags: &Flags, skip_ms: u64, duration_ms: u64) -> Outcome {
    match run(source, kind, open, flags, skip_ms, duration_ms) {
        Ok(o) => o,
        Err(e) => Outcome::Failed(e),
    }
}

fn run(source: Box<dyn Read + Send + Sync>, kind: Kind, open: OpenSink, flags: &Flags, skip_ms: u64, duration_ms: u64) -> Result<Outcome, String> {
    let mss = MediaSourceStream::new(Box::new(ReadOnlySource::new(source)), MediaSourceStreamOptions { buffer_len: 256 * 1024 });
    let mut hint = Hint::new();
    hint.with_extension(kind.extension());
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?;
    let mut format = probed.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or("no audio track")?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|e| format!("decoder: {e}"))?;

    let mut out: Option<Box<dyn Sink>> = None;
    let mut buf: Option<SampleBuffer<i16>> = None;
    let mut buf_frames = 0usize;
    let mut pcm: Vec<i16> = Vec::new();
    // From the level it should be at now, not full: a new track started loud under a duck would fade down.
    let mut gain = Gain::new(flags.level());
    let mut frames_played: u64 = 0;
    // Since the sink was opened: (when, track position then). Sound never runs more than `LEAD_MS` ahead of it.
    let mut clock: Option<(Instant, u64)> = None;
    let mut decode_errors = 0;
    let mut skip_until = skip_ms;
    let mut rate: u64 = 0;

    loop {
        if flags.stop.load(Ordering::Acquire) {
            if let Some(o) = out.as_mut() {
                o.stop_now();
            }
            return Ok(Outcome::Stopped);
        }
        let seek = flags.seek.swap(0, Ordering::AcqRel);
        if seek > 0 {
            let target = seek - 1;
            // Before the first packet the stream's own start is where it plays: «в начало» right after a jump to
            // 1:00 (the stream opened at 1:00, nothing decoded yet) was taken for no jump at all.
            let now = if rate > 0 { frames_played * 1000 / rate } else { flags.start_ms.load(Ordering::Acquire) };
            if target < now || (flags.seekable.load(Ordering::Acquire) && target > now + FAR_JUMP_MS) {
                if let Some(o) = out.as_mut() {
                    o.stop_now();
                }
                return Ok(Outcome::Seek(target));
            }
            skip_until = target;
            // What is queued is dropped, so the jump is heard at once.
            if let Some(mut o) = out.take() {
                o.stop_now();
            }
        }
        if flags.paused.load(Ordering::Acquire) {
            // The sound card is released while paused, so Alice can use the speaker freely; it is opened again
            // with the next packet.
            if let Some(mut o) = out.take() {
                o.stop_now();
            }
            while flags.paused.load(Ordering::Acquire) && !flags.stop.load(Ordering::Acquire) && flags.seek.load(Ordering::Acquire) == 0 {
                thread::sleep(Duration::from_millis(50));
            }
            clock = None;
            continue;
        }

        let position = flags.position_ms.load(Ordering::Acquire);
        // Stopping more than 5 s before the known length is a broken download, not the end.
        let cut_short = duration_ms > 0 && position + 5_000 < duration_ms;
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof && !cut_short => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => {
                if !cut_short && frames_played > 0 {
                    break;
                }
                return Err(format!("stream interrupted at {}:{:02}: {e}", position / 60_000, position / 1000 % 60));
            }
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(e)) => {
                decode_errors += 1;
                if decode_errors > 50 {
                    return Err(format!("decode: {e}"));
                }
                continue;
            }
            Err(e) => return Err(format!("decode: {e}")),
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count();
        // The stream was opened in the middle: its first frame is not the track's first.
        if rate == 0 {
            frames_played = flags.start_ms.load(Ordering::Acquire) * u64::from(spec.rate.max(1)) / 1000;
        }
        rate = u64::from(spec.rate.max(1));
        if skip_until > 0 && (frames_played * 1000 / rate) < skip_until {
            // Catching up to where the track broke off: decoded without sound.
            frames_played += decoded.frames() as u64;
            flags.position_ms.store(frames_played * 1000 / rate, Ordering::Release);
            continue;
        }
        if out.is_none() {
            clock = None;
            out = Some(open(spec.rate, channels).map_err(|e| format!("output: {e}"))?);
        }
        let need = decoded.capacity();
        if buf_frames < need {
            buf = Some(SampleBuffer::new(need as u64, spec));
            buf_frames = need;
        }
        let sb = buf.as_mut().unwrap();
        sb.copy_interleaved_ref(decoded);
        pcm.clear();
        pcm.extend_from_slice(sb.samples());
        let samples = pcm.as_mut_slice();
        gain.apply(samples, channels, spec.rate, flags.level());
        if let Err(e) = out.as_mut().unwrap().write(samples) {
            // A stop, a pause or a jump cut the output while this write waited: not an error.
            if flags.stop.load(Ordering::Acquire) || flags.paused.load(Ordering::Acquire) || flags.seek.load(Ordering::Acquire) > 0 {
                if let Some(mut o) = out.take() {
                    o.stop_now();
                }
                continue;
            }
            return Err(format!("output write: {e}"));
        }
        let written_from = frames_played * 1000 / rate;
        frames_played += (samples.len() / channels.max(1)) as u64;
        let written = frames_played * 1000 / rate;
        let realtime = out.as_ref().is_some_and(|o| o.realtime());
        if realtime {
            let (since, from) = *clock.get_or_insert((Instant::now(), written_from));
            let elapsed = since.elapsed().as_millis() as u64;
            let ahead = (written - from).saturating_sub(elapsed);
            if ahead > LEAD_MS {
                thread::sleep(Duration::from_millis(ahead - LEAD_MS));
            }
            // Where the listener is: the clock, never ahead of what was written.
            flags.position_ms.store(written.min(from + elapsed), Ordering::Release);
        } else {
            flags.position_ms.store(written, Ordering::Release);
        }
    }
    if let Some(o) = out.as_mut() {
        o.finish();
    }
    Ok(Outcome::Finished)
}

/// S16_LE bytes of `pcm`, every `merge` samples mixed into one.
fn encode(pcm: &[i16], merge: usize, out: &mut Vec<u8>) {
    out.clear();
    for frame in pcm.chunks_exact(merge) {
        let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
        out.extend_from_slice(&((sum / merge as i32) as i16).to_le_bytes());
    }
}

#[cfg(not(target_os = "android"))]
fn output(rate: u32, channels: usize) -> (Command, usize) {
    let path = if Path::new("/usr/bin/aplay").exists() { "/usr/bin/aplay" } else { "aplay" };
    let mut cmd = Command::new(path);
    cmd.args(["-q", "-D", "default", "-t", "raw", "-f", "S16_LE", "-r", &rate.to_string(), "-c", &channels.to_string()]);
    (cmd, 1)
}

/// Android Stations have neither aplay nor ALSA. The core installs `mini1-pcm` next to itself (mono S16_LE on
/// stdin, played through AudioFlinger); the plugin's folder lies inside the core's, so it is looked for upwards.
#[cfg(target_os = "android")]
fn output(rate: u32, channels: usize) -> (Command, usize) {
    let helper = std::env::current_dir()
        .ok()
        .and_then(|dir| dir.ancestors().map(|d| d.join("mini1-pcm")).find(|p| p.is_file()))
        .unwrap_or_else(|| "/data/opt/jarvisd/mini1-pcm".into());
    let mut cmd = Command::new(helper);
    cmd.env("LD_LIBRARY_PATH", "/system/vendor/quasar/libs").arg(rate.to_string());
    (cmd, channels.max(1))
}

/// `aplay` into ALSA's shared mixer, as Jarvis's core and its YouTube module play: raw S16_LE on its stdin.
pub struct AplaySink {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    /// Where the process id is published for `Flags::cut_sink`.
    flags: Arc<Flags>,
    /// How many samples of a frame are mixed into one (1: the output takes the stream as it is).
    merge: usize,
    bytes: Vec<u8>,
}

impl AplaySink {
    pub fn open(rate: u32, channels: usize, flags: Arc<Flags>) -> io::Result<Self> {
        let (mut cmd, merge) = output(rate, channels);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null());
        // aplay's complaints (a busy card) reach Jarvis's log only when asked for.
        cmd.stderr(if std::env::var_os("SC_DEBUG").is_some() { Stdio::inherit() } else { Stdio::null() });
        unsafe {
            use std::os::unix::process::CommandExt;
            let parent = std::process::id() as libc::pid_t;
            // The speaker must not go on playing when the plugin is gone.
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no aplay input"))?;
        flags.sink_pid.store(child.id() as i32, Ordering::Release);
        Ok(Self { child: Some(child), stdin: Some(stdin), flags, merge, bytes: Vec::new() })
    }

    /// Ends the output process: with SIGINT (what is queued is dropped) or by closing its input (it plays out).
    fn reap(&mut self, interrupt: bool) {
        let Some(mut child) = self.child.take() else { return };
        if interrupt {
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        }
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(if interrupt { 1 } else { 5 });
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        self.flags.sink_pid.store(0, Ordering::Release);
    }
}

impl Sink for AplaySink {
    fn write(&mut self, pcm: &[i16]) -> io::Result<()> {
        encode(pcm, self.merge, &mut self.bytes);
        self.stdin.as_mut().ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?.write_all(&self.bytes)
    }

    fn stop_now(&mut self) {
        self.reap(true);
    }

    fn finish(&mut self) {
        self.reap(false);
    }

    fn realtime(&self) -> bool {
        true
    }
}

impl Drop for AplaySink {
    fn drop(&mut self) {
        self.reap(true);
    }
}

/// A 16-bit WAV file: the PC's way to hear (or compare) what the decoder gives.
pub struct WavSink {
    file: File,
    data_bytes: u64,
    finished: bool,
}

impl WavSink {
    pub fn create(path: &Path, rate: u32, channels: usize) -> io::Result<Self> {
        let mut file = File::create(path)?;
        file.write_all(&wav_header(rate, channels as u16, 0))?;
        Ok(Self { file, data_bytes: 0, finished: false })
    }

    fn patch_header(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        // The sizes of the RIFF chunk and of the data chunk.
        let _ = self.file.seek(SeekFrom::Start(4)).and_then(|_| self.file.write_all(&((36 + self.data_bytes) as u32).to_le_bytes()));
        let _ = self.file.seek(SeekFrom::Start(40)).and_then(|_| self.file.write_all(&(self.data_bytes as u32).to_le_bytes()));
    }
}

fn wav_header(rate: u32, channels: u16, data_bytes: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    h[32..34].copy_from_slice(&(channels * 2).to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

impl Sink for WavSink {
    fn write(&mut self, pcm: &[i16]) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for s in pcm {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.data_bytes += bytes.len() as u64;
        self.file.write_all(&bytes)
    }

    fn stop_now(&mut self) {
        self.patch_header();
    }

    fn finish(&mut self) {
        self.patch_header();
    }

    fn realtime(&self) -> bool {
        false
    }
}

impl Drop for WavSink {
    fn drop(&mut self) {
        self.patch_header();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_mixed_for_a_mono_output() {
        let mut out = Vec::new();
        encode(&[100, 300, -32768, -32768, 32767, 32767], 2, &mut out);
        assert_eq!(out, [200i16, -32768, 32767].iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>());
        encode(&[1, -2, 3], 1, &mut out);
        assert_eq!(out, [1i16, -2, 3].iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>());
    }

    #[test]
    fn ducking_goes_down_fast_and_up_slowly() {
        let rate = 44_100;
        let mut gain = Gain::new(1.0);
        let mut loud = vec![10_000i16; 2 * rate as usize / 10];
        gain.apply(&mut loud, 2, rate, 0.2);
        // 80 ms down for the whole range: after 100 ms of sound it is at the target, the first samples are not.
        assert!(loud[0] > 9_000, "the fade starts from full level");
        assert_eq!(*loud.last().unwrap(), 2_000);
        // Back up over 300 ms: after 100 ms it is only a third of the way.
        let mut again = vec![10_000i16; 2 * rate as usize / 10];
        gain.apply(&mut again, 2, rate, 1.0);
        let end = *again.last().unwrap();
        assert!(end > 2_000 && end < 6_000, "up slowly, got {end}");
    }

    #[test]
    fn the_level_is_volume_times_duck() {
        let flags = Flags::new();
        assert_eq!(flags.level(), 1.0);
        flags.volume.store(500, Ordering::Release);
        flags.duck.store(200, Ordering::Release);
        assert!((flags.level() - 0.1).abs() < 1e-6);
    }

    #[test]
    fn a_wav_header_says_what_was_written() {
        let h = wav_header(44_100, 2, 1000);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 44_100);
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 176_400);
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 1000);
    }
}
