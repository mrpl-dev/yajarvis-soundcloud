//! Read-ahead buffer: a background thread keeps downloading the stream so that slow HLS segment requests (each
//! one a round trip through the proxy) never leave the decoder waiting and the sound card running dry.
//! Taken from soundya (the same author, MIT) without its speed statistics.

use std::{
    collections::VecDeque,
    io::{self, Read},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// How far ahead to download: ~3 minutes of 160 kbit/s AAC.
const AHEAD: usize = 4 << 20;
const CHUNK: usize = 32 << 10;
/// A full buffer is topped up again only when it is down to this: a burst every minute and a half and silence
/// between, so a long track is not downloaded a little all the time it plays (Wi-Fi and Bluetooth share one radio
/// on the Station).
const REFILL: usize = AHEAD / 2;

/// While a conversation of Jarvis is open the buffer is not topped up (see `quiet`) unless it is down to this:
/// ~25 s of 160 kbit/s AAC, enough that the sound never runs dry.
const QUIET_RESERVE: usize = 512 << 10;
/// A missed end of the conversation lets the downloads go on by themselves after this.
const QUIET_HOLD_MS: u64 = 120_000;

static ORIGIN: OnceLock<Instant> = OnceLock::new();
static QUIET_UNTIL: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    ORIGIN.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// A conversation of Jarvis is open (`true`, repeated while it goes on) or over (`false`). Its voice comes to the
/// speaker as a stream of small packets over Wi-Fi, and a burst of the next minute and a half of music (3-8 Mbit/s)
/// on a weak link makes it lose packets (the voice breaks, the cloud model does not hear the owner). So while it is
/// open the download waits, down to a small reserve.
pub fn quiet(on: bool) {
    QUIET_UNTIL.store(if on { now_ms() + QUIET_HOLD_MS } else { 0 }, Ordering::Release);
}

fn is_quiet() -> bool {
    QUIET_UNTIL.load(Ordering::Acquire) > now_ms()
}

struct State {
    data: VecDeque<u8>,
    done: bool,
    error: Option<io::Error>,
    closed: bool,
}

struct Inner {
    state: Mutex<State>,
    changed: Condvar,
}

pub struct Buffered {
    inner: Arc<Inner>,
    /// Not downloading yet: the download starts on the first read.
    pending: Option<Box<dyn Read + Send + Sync>>,
}

impl Buffered {
    pub fn new(source: Box<dyn Read + Send + Sync>) -> Self {
        let inner = Arc::new(Inner {
            state: Mutex::new(State { data: VecDeque::new(), done: false, error: None, closed: false }),
            changed: Condvar::new(),
        });
        Self { inner, pending: Some(source) }
    }

    /// Starts the download now, not on the first read: the next track is fetched while the current one plays.
    pub fn begin(&mut self) {
        self.start();
    }

    fn start(&mut self) {
        let Some(mut source) = self.pending.take() else { return };
        let filler = self.inner.clone();
        thread::spawn(move || {
            let mut chunk = vec![0u8; CHUNK];
            loop {
                // Wait while the buffer is full; stop when the reader is gone.
                {
                    let mut st = filler.state.lock().unwrap();
                    if st.data.len() >= AHEAD {
                        while st.data.len() > REFILL && !st.closed {
                            st = filler.changed.wait(st).unwrap();
                        }
                    }
                    while is_quiet() && st.data.len() > QUIET_RESERVE && !st.closed {
                        st = filler.changed.wait_timeout(st, Duration::from_millis(500)).unwrap().0;
                    }
                    if st.closed {
                        return;
                    }
                }
                let result = source.read(&mut chunk);
                let mut st = filler.state.lock().unwrap();
                match result {
                    Ok(0) => {
                        st.done = true;
                        filler.changed.notify_all();
                        return;
                    }
                    Ok(n) => st.data.extend(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        st.error = Some(e);
                        st.done = true;
                        filler.changed.notify_all();
                        return;
                    }
                }
                filler.changed.notify_all();
            }
        });
    }
}

impl Read for Buffered {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.start();
        let mut st = self.inner.state.lock().unwrap();
        while st.data.is_empty() && !st.done {
            st = self.inner.changed.wait(st).unwrap();
        }
        if st.data.is_empty() {
            return match st.error.take() {
                Some(e) => Err(e),
                None => Ok(0),
            };
        }
        let n = buf.len().min(st.data.len());
        let (a, b) = st.data.as_slices();
        if n <= a.len() {
            buf[..n].copy_from_slice(&a[..n]);
        } else {
            buf[..a.len()].copy_from_slice(a);
            buf[a.len()..n].copy_from_slice(&b[..n - a.len()]);
        }
        st.data.drain(..n);
        self.inner.changed.notify_all();
        Ok(n)
    }
}

impl Drop for Buffered {
    fn drop(&mut self) {
        // Lets the download thread exit when the track is skipped or stopped.
        let mut st = self.inner.state.lock().unwrap();
        st.closed = true;
        st.data = VecDeque::new();
        self.inner.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that hands out data in small, uneven pieces.
    struct Slow(Vec<u8>, usize);
    impl Read for Slow {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.1 >= self.0.len() {
                return Ok(0);
            }
            thread::sleep(Duration::from_millis(1));
            let n = buf.len().min(777).min(self.0.len() - self.1);
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        }
    }

    #[test]
    fn delivers_everything_in_order() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut r = Buffered::new(Box::new(Slow(data.clone(), 0)));
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = r.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(out, data);
    }

    #[test]
    fn passes_errors_after_data() {
        struct Fail(bool);
        impl Read for Fail {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::other("boom"));
                }
                self.0 = true;
                buf[0] = 42;
                Ok(1)
            }
        }
        let mut r = Buffered::new(Box::new(Fail(false)));
        let mut buf = [0u8; 8];
        assert_eq!(r.read(&mut buf).unwrap(), 1);
        assert!(r.read(&mut buf).is_err());
    }

    // Sets the process-wide `quiet` flag; the other tests hold less than QUIET_RESERVE, so it does not touch them.
    #[test]
    fn download_waits_while_jarvis_talks() {
        struct Endless;
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                thread::sleep(Duration::from_millis(1));
                buf.fill(7);
                Ok(buf.len())
            }
        }
        quiet(true);
        let mut r = Buffered::new(Box::new(Endless));
        let mut one = [0u8; 16];
        assert_eq!(r.read(&mut one).unwrap(), 16);
        thread::sleep(Duration::from_millis(1500));
        let held = r.inner.state.lock().unwrap().data.len();
        assert!(held <= QUIET_RESERVE + CHUNK, "the download must wait, buffered {held}");
        assert!(held > 0);
        // The conversation is over: the buffer fills up again.
        quiet(false);
        thread::sleep(Duration::from_millis(1500));
        let filled = r.inner.state.lock().unwrap().data.len();
        assert!(filled > QUIET_RESERVE + CHUNK, "the download must go on, buffered {filled}");
    }
}
