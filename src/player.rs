//! The player the plugin's tools drive: a queue of tracks played one after another by a worker thread, with
//! pause, next / previous, stop and ducking while Jarvis talks. A queue for «something» (radio) goes on by itself
//! with tracks like the ones it played.
//!
//! Every `start` makes a new session with its own flags. An old session that is blocked in a network read cannot
//! be joined without waiting for the read, so it is retired (`Queue::retired`) and left to finish on its own: it
//! never starts another track.
//!
//! Requests to play are numbered (`begin`): a search is slow and runs on its own thread, so when it is done only
//! the newest request, and one that no stop has overtaken, may start the music.

use std::{
    io,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    audio::{Flags, Outcome, Sink},
    earcon::Earcon,
    playback::play_track,
    sc::{Client, Opened, Track},
};

/// Makes the output for a stream of `rate` Hz and `channels` channels; the flags are the session's own (the output
/// publishes its process id there).
pub type MakeSink = Arc<dyn Fn(u32, usize, Arc<Flags>) -> io::Result<Box<dyn Sink>> + Send + Sync>;

/// Tells the room something the plugin cannot say in words (see `earcon`).
pub type Notify = Arc<dyn Fn(Earcon) + Send + Sync>;

/// The music under Jarvis is at this level, per mille: its voice comes quiet and the microphone hears the music
/// through the speaker while Jarvis listens.
pub const DUCK_LEVEL: u32 = 80;
/// A conversation of Jarvis can be quiet for up to a minute (a long answer is being prepared); a missed end of it
/// releases the music after this.
const DUCK_HOLD: Duration = Duration::from_secs(120);
/// Alice's turn is short; a missed end of it releases the music after this.
const ALICE_HOLD: Duration = Duration::from_secs(30);
/// The core polls a source it follows about once a second.
const CORE_POLL_GAP: Duration = Duration::from_secs(3);
/// Tracks that fail one after another before the queue is given up.
const MAX_FAILS: u32 = 3;
/// A radio queue asks for more when this few tracks are left after the one starting now.
const REFILL_AT: usize = 2;
/// A queue that ran out while more tracks were on their way waits for them this long.
const FILL_WAIT: Duration = Duration::from_secs(8);
/// A queue never grows past this (a radio left on all day).
const MAX_QUEUE: usize = 500;
/// The queue kept on disk: this many tracks before the current one («назад» after a restart) and after it.
const KEPT_BEFORE: usize = 20;
const KEPT_AFTER: usize = 200;
/// While the music plays its place is written this often; a pause, another track or a stop at once.
const KEEP_EVERY_MS: u64 = 30_000;

/// The queue as it is kept on disk between runs of the plugin (an update, a restart of the core, a reboot): the
/// tracks around the current one by id, the place in it, and whether it goes on by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub ids: Vec<u64>,
    /// The current track in `ids`.
    pub index: usize,
    pub position_ms: u64,
    pub paused: bool,
    pub radio: bool,
    /// The current track's name, for the log.
    pub name: String,
    /// When it was written, seconds since 1970.
    pub at: u64,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Kept {
    /// How long ago it was written.
    pub fn age(&self) -> Duration {
        Duration::from_secs(unix_now().saturating_sub(self.at))
    }

    /// Where to go on in `tracks` (the kept ids that still play, in their order): the kept track at its place, or,
    /// when it does not play any more, the next of the kept ones from its start. `None` when none of them is left.
    pub fn place_in(&self, tracks: &[Track]) -> Option<(usize, u64)> {
        let current = *self.ids.get(self.index)?;
        if let Some(i) = tracks.iter().position(|t| t.id == current) {
            return Some((i, self.position_ms));
        }
        let after = &self.ids[self.index + 1..];
        tracks.iter().position(|t| after.contains(&t.id)).map(|i| (i, 0))
    }

    /// Worth writing over `self`: another queue or track, a pause or a resume, the place moved on by
    /// `KEEP_EVERY_MS`, or moved at all when the plugin is about to stop (`now`).
    fn outdated_by(&self, new: &Kept, now: bool) -> bool {
        let moved = self.position_ms.abs_diff(new.position_ms);
        self.ids != new.ids || self.index != new.index || self.paused != new.paused || self.radio != new.radio || moved >= KEEP_EVERY_MS || (now && moved > 0)
    }
}

/// What there is to keep of the player now.
enum ToKeep {
    /// Nothing plays (stopped: what was kept at the stop stays) or the queue is being replaced.
    Nothing,
    /// The queue played to its end: there is nothing to go on with.
    Ended,
    Queue(Kept),
}

/// Writes `kept` whole or not at all: into a file next to it, then over it.
fn write_kept(path: &Path, kept: &Kept) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(kept).map_err(io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

/// Whether a queue goes on by itself, and from where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Radio {
    /// An album, a playlist, a list from a link: it ends where it ends.
    Off,
    /// A request for «something» by its name: the tracks like the first one come right after it, the rest of the
    /// search after them, and then more like the last ones.
    AfterFirst,
    /// An artist's tracks: they play first, then tracks like the last ones.
    AtEnd,
}

/// Where tracks are added to a queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Insert {
    AfterCurrent,
    End,
}

struct Queue {
    tracks: Vec<Track>,
    index: usize,
    /// +1 / -1: `next` / `previous` asked, the worker moves on when its track has been stopped.
    advance: i32,
    error: Option<String>,
    running: bool,
    /// Ended by a stop or by a newer session. Its worker may be between two tracks when that happens, so the
    /// per-track `Flags::stop` is not enough: this never goes back to false, and the worker checks it before every
    /// track.
    retired: bool,
    /// The queue goes on by itself with tracks like the last ones.
    radio: bool,
    /// More tracks are on their way.
    filling: bool,
    /// The current track plays again and again («поставь на повтор»).
    repeat: bool,
    /// Where the first track starts (a queue kept from the last run goes on where it was), ms.
    start_ms: u64,
    /// The track the panel's «Убрать» took off last. A track tapped in the panel's queue is taken off first and
    /// asked for right after: it plays from here, without asking SoundCloud for it again.
    taken: Option<Track>,
}

struct Session {
    flags: Arc<Flags>,
    queue: Mutex<Queue>,
}

/// What is playing, for the tool's answer and the panel.
pub struct Status {
    pub running: bool,
    pub paused: bool,
    pub name: String,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub index: usize,
    pub total: usize,
    pub error: Option<String>,
    pub repeat: bool,
    /// More tracks like the last ones are on their way: «дальше» on the last track waits for them.
    pub filling: bool,
}

pub struct Player {
    client: Client,
    make_sink: MakeSink,
    notify: Notify,
    current: Mutex<Option<Arc<Session>>>,
    /// Numbers the requests to play; a stop takes a number too, so it overtakes every search still on its way.
    epoch: AtomicU64,
    /// Requests that have not finished (searching or about to start).
    pending: AtomicU32,
    /// The plugin's own volume and the core's level of the music (`core_volume`), per mille.
    own_volume: AtomicU32,
    core_level: AtomicU32,
    /// The two together and the ducking, per mille; new sessions start from them.
    volume: AtomicU32,
    duck: AtomicU32,
    duck_until: Mutex<Option<Instant>>,
    alice_until: Mutex<Option<Instant>>,
    /// When the core last asked for the state.
    core_poll: Mutex<Option<Instant>>,
    /// Whether the core followed the music at the last look, and whether it stopped while the music played.
    core_watch: Mutex<CoreWatch>,
    /// What the plugin's own quick phrase started last, and when: the core's request for the same music a moment
    /// later (the model hears the phrase too) takes this session over instead of starting the track again.
    quick: Mutex<Option<(String, Instant)>>,
    /// When the pause button was last pressed (its line in Alice's log): the plugin toggles its music itself, and the
    /// core's «pause» / «resume» around a press are left undone (YaJarvis 0.10.29 sends one press twice, and with
    /// Alice's track started by the same press it loses track of whose music plays).
    button_at: Mutex<Option<Instant>>,
    /// Until then a «pause» from the core is not done: Alice's player started her music because of the plugin's own
    /// «продолжи», and the core takes that for her music being asked for.
    core_pause_hold: Mutex<Option<Instant>>,
    /// The last move along the queue from Alice's log or from the core, and when (`skip_once`).
    moved: Mutex<Option<(i32, Mover, Instant)>>,
    /// Where the queue is kept between runs (`keep_in`); nothing is written without it (tests).
    keep_path: Mutex<Option<PathBuf>>,
    /// What was last written there, or read from there at the start.
    kept: Mutex<Option<Kept>>,
    /// The panel's «Радио»: a queue goes on with tracks like its last ones when it ends. Off when the owner turned it
    /// off; a file in `radio_path` keeps that between runs.
    radio_on: AtomicBool,
    radio_path: Mutex<Option<PathBuf>>,
}

/// What `Player::watch_core` saw last.
#[derive(Default)]
struct CoreWatch {
    followed: bool,
    lost: bool,
}

/// The core asks for the state of the music it follows about once a second: no question for this long while the
/// music plays means it has stopped following it.
const CORE_LOST: Duration = Duration::from_secs(10);

/// Who asked to move along the queue (`Player::skip_once`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mover {
    /// The plugin, at a player command in Alice's log («Алиса, дальше»).
    Alice,
    /// The core's `next` / `prev`: since YaJarvis 0.10.35 also at her player commands, read in the same log.
    Core,
}

/// The same move from the other one within this is the same request: the core reads Alice's log as the plugin does.
const SAME_MOVE: Duration = Duration::from_secs(3);

/// A «pause» / «resume» from the core this close to a press of the button is the core's handling of that press.
const BUTTON_WINDOW: Duration = Duration::from_secs(2);
/// The core's key reader is quicker than Alice's log: a «pause» / «resume» from the core waits this long for the
/// press to show in the log.
const BUTTON_WAIT: Duration = Duration::from_millis(400);

/// A query as it is compared: lowercase letters and digits only.
fn plain(query: &str) -> String {
    query.to_lowercase().replace('ё', "е").chars().filter(|c| c.is_alphanumeric()).collect()
}

/// One request to play. Only the newest may start the music; it counts as pending until it is dropped.
pub struct Ticket {
    id: u64,
    player: Arc<Player>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.player.pending.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Player {
    pub fn new(client: Client, make_sink: MakeSink, notify: Notify) -> Arc<Self> {
        let player = Arc::new(Self {
            client,
            make_sink,
            notify,
            current: Mutex::new(None),
            epoch: AtomicU64::new(0),
            pending: AtomicU32::new(0),
            own_volume: AtomicU32::new(1000),
            core_level: AtomicU32::new(1000),
            volume: AtomicU32::new(1000),
            duck: AtomicU32::new(1000),
            duck_until: Mutex::new(None),
            alice_until: Mutex::new(None),
            core_poll: Mutex::new(None),
            core_watch: Mutex::new(CoreWatch::default()),
            quick: Mutex::new(None),
            button_at: Mutex::new(None),
            core_pause_hold: Mutex::new(None),
            moved: Mutex::new(None),
            keep_path: Mutex::new(None),
            kept: Mutex::new(None),
            radio_on: AtomicBool::new(true),
            radio_path: Mutex::new(None),
        });
        // Lets the music go back up when an end of conversation was missed, and keeps the queue on disk.
        let watch = Arc::downgrade(&player);
        thread::spawn(move || {
            while let Some(player) = watch.upgrade() {
                player.release_stale_duck();
                player.keep(false);
                player.watch_core();
                drop(player);
                thread::sleep(Duration::from_secs(1));
            }
        });
        player
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn notify(&self, earcon: Earcon) {
        (self.notify)(earcon);
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.current.lock().unwrap().clone()
    }

    /// Its own music is on (playing or paused) or a search for it is on its way.
    pub fn busy(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0 || self.session().is_some_and(|s| s.queue.lock().unwrap().running)
    }

    /// A new request to play: it overtakes every earlier one, whose searches will not start anything any more.
    pub fn begin(self: &Arc<Self>) -> Ticket {
        self.pending.fetch_add(1, Ordering::AcqRel);
        let id = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        Ticket { id, player: self.clone() }
    }

    /// Plays `tracks` from the first one; whatever played before is stopped. `None`, and nothing started, when a
    /// newer request or a stop has come since `ticket` was taken; otherwise the number of the session.
    pub fn start(&self, tracks: Vec<Track>, ticket: &Ticket, radio: Radio) -> Option<u64> {
        self.start_at(tracks, ticket, radio, 0, 0)
    }

    /// `start` from the track at `index`, `from_ms` into it: a queue kept from the last run goes on where it was.
    pub fn start_at(&self, tracks: Vec<Track>, ticket: &Ticket, radio: Radio, index: usize, from_ms: u64) -> Option<u64> {
        // The check and the swap are one step: a request that begins after the check is the newer one and swaps
        // after this one.
        let mut current = self.current.lock().unwrap();
        if self.epoch.load(Ordering::Acquire) != ticket.id {
            return None;
        }
        if let Some(old) = current.take() {
            retire(&old);
        }
        // The radio off in the panel: what was found plays, and nothing like it after.
        let radio = if self.radio_on() { radio } else { Radio::Off };
        let flags = Flags::new();
        // Until the first sound the place is where the queue goes on, not 0 (it is kept on disk meanwhile).
        flags.position_ms.store(from_ms, Ordering::Release);
        flags.volume.store(self.volume.load(Ordering::Acquire), Ordering::Release);
        flags.duck.store(self.duck.load(Ordering::Acquire), Ordering::Release);
        let index = index.min(tracks.len().saturating_sub(1));
        let seed = tracks.get(index).cloned();
        let fill_now = radio == Radio::AfterFirst && seed.is_some();
        let queue = Queue {
            tracks,
            index,
            advance: 0,
            error: None,
            running: true,
            retired: false,
            radio: radio != Radio::Off,
            filling: fill_now,
            repeat: false,
            start_ms: from_ms,
            taken: None,
        };
        let session = Arc::new(Session { flags, queue: Mutex::new(queue) });
        *current = Some(session.clone());
        drop(current);
        if let (true, Some(seed)) = (fill_now, seed) {
            spawn_fill(&self.client, &session, seed, Insert::AfterCurrent);
        }
        let (client, make_sink, notify) = (self.client.clone(), self.make_sink.clone(), self.notify.clone());
        thread::Builder::new()
            .name("sc-player".into())
            .spawn(move || run_queue(&client, &make_sink, &notify, &session))
            .expect("the player thread");
        Some(ticket.id)
    }

    /// Adds tracks after the ones queued (doubles left out); how many were added. `None` when nothing plays.
    pub fn enqueue(&self, tracks: Vec<Track>) -> Option<usize> {
        let s = self.session()?;
        let mut q = s.queue.lock().unwrap();
        if !q.running || q.retired {
            return None;
        }
        Some(merge(&mut q, tracks, Insert::End))
    }

    /// The current track plays again and again (`true`) or the queue goes on (`false`); false if nothing plays.
    pub fn set_repeat(&self, on: bool) -> bool {
        let Some(s) = self.session() else { return false };
        let mut q = s.queue.lock().unwrap();
        if !q.running {
            return false;
        }
        q.repeat = on;
        true
    }

    /// Keeps the panel's «Радио» in `path` from now on (the file is there while the radio is off), and reads it.
    pub fn radio_in(&self, path: PathBuf) {
        let off = path.exists();
        if off {
            eprintln!("player: радио выключено в «Плеере» панели: после очереди тишина");
        }
        self.radio_on.store(!off, Ordering::Release);
        *self.radio_path.lock().unwrap() = Some(path);
    }

    /// The radio for the queues to come: on unless the owner turned it off.
    pub fn radio_on(&self) -> bool {
        self.radio_on.load(Ordering::Acquire)
    }

    /// Whether the music on now goes on with tracks like its last ones when its queue ends (an album or a playlist does
    /// not, nor a radio that has gone round); with nothing on, `radio_on`. What the panel's «Радио» shows.
    pub fn radio_now(&self) -> bool {
        if let Some(s) = self.session() {
            let q = s.queue.lock().unwrap();
            if q.running && !q.retired {
                return q.radio;
            }
        }
        self.radio_on()
    }

    /// The panel's «Радио»: on or off for the queue playing and the ones after it, kept on disk.
    pub fn set_radio(&self, on: bool) {
        self.radio_on.store(on, Ordering::Release);
        if let Some(path) = self.radio_path.lock().unwrap().clone() {
            let kept = if on {
                std::fs::remove_file(&path).or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
            } else {
                std::fs::write(&path, b"off\n")
            };
            if let Err(e) = kept {
                eprintln!("player: радио не сохранено: {e}");
            }
        }
        let Some(s) = self.session() else { return };
        let mut q = s.queue.lock().unwrap();
        if !q.running || q.retired {
            return;
        }
        q.radio = on;
        // Turned on near the end: the queue has passed the place where a radio asks for more.
        if on && !q.filling && q.tracks.len().saturating_sub(q.index) <= REFILL_AT + 1 {
            if let Some(last) = q.tracks.last().cloned() {
                q.filling = true;
                drop(q);
                spawn_fill(&self.client, &s, last, Insert::End);
            }
        }
    }

    /// The tracks after the current one in a random order («перемешай»); false if nothing plays or nothing comes next.
    pub fn shuffle_upcoming(&self) -> bool {
        let Some(s) = self.session() else { return false };
        let mut q = s.queue.lock().unwrap();
        if !q.running || q.retired || q.index + 1 >= q.tracks.len() {
            return false;
        }
        let from = q.index + 1;
        crate::pick::shuffle(&mut q.tracks[from..]);
        true
    }

    /// The plugin's own quick phrase has just started music for `query`.
    pub fn note_quick(&self, query: &str) {
        *self.quick.lock().unwrap() = Some((plain(query), Instant::now()));
    }

    /// The music asked for `query` is what a quick phrase started less than `within` ago and it still plays: the
    /// core's request is the same request, heard by the model. Answered once.
    pub fn takes_over_quick(&self, query: &str, within: Duration) -> bool {
        let mut quick = self.quick.lock().unwrap();
        let asked = plain(query);
        let same = quick.as_ref().is_some_and(|(started, at)| {
            at.elapsed() < within && !asked.is_empty() && !started.is_empty() && (asked.contains(started.as_str()) || started.contains(asked.as_str()))
        });
        let playing = self.session().is_some_and(|s| {
            let q = s.queue.lock().unwrap();
            q.running && !q.retired
        });
        if same && playing {
            *quick = None;
            return true;
        }
        false
    }

    /// A search for music is on its way.
    pub fn searching(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0
    }

    /// The track playing (or paused, or the last one of an ended queue).
    pub fn current_track(&self) -> Option<Track> {
        let s = self.session()?;
        let q = s.queue.lock().unwrap();
        q.tracks.get(q.index).or_else(|| q.tracks.last()).cloned()
    }

    /// Up to `n` tracks after the current one.
    pub fn upcoming(&self, n: usize) -> Vec<Track> {
        let Some(s) = self.session() else { return Vec::new() };
        let q = s.queue.lock().unwrap();
        if !q.running {
            return Vec::new();
        }
        q.tracks.iter().skip(q.index + 1).take(n).cloned().collect()
    }

    /// Stops the music and cancels the searches still on their way; false if there was neither. The queue is kept
    /// where it stopped: «продолжи» goes on with it, also after a restart.
    pub fn stop(&self) -> bool {
        self.keep(true);
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let searching = self.pending.load(Ordering::Acquire) > 0;
        let was_playing = self.current.lock().unwrap().take().is_some_and(|s| retire(&s));
        was_playing || searching
    }

    pub fn pause(&self) -> bool {
        let Some(s) = self.session().filter(|s| s.queue.lock().unwrap().running) else { return false };
        s.flags.paused.store(true, Ordering::Release);
        s.flags.cut_sink();
        true
    }

    pub fn resume(&self) -> bool {
        let Some(s) = self.session().filter(|s| s.queue.lock().unwrap().running) else { return false };
        s.flags.paused.store(false, Ordering::Release);
        true
    }

    /// `skip` at the request of `from`, done once: «Алиса, дальше» comes to the plugin from her log and, since YaJarvis
    /// 0.10.35, from the core too, which reads the same log while it follows the plugin's music. The same move from the
    /// other one within `SAME_MOVE` is that request again: `None`, nothing done. Otherwise whether anything played.
    /// The plugin's own move counts only while the core follows the music: only then does the core ask for it too.
    pub fn skip_once(&self, by: i32, from: Mover) -> Option<bool> {
        let now = Instant::now();
        let mut moved = self.moved.lock().unwrap();
        if moved.is_some_and(|(b, who, at)| b == by && who != from && now.duration_since(at) < SAME_MOVE) {
            // Taken: a third one is a new request.
            *moved = None;
            return None;
        }
        *moved = (from == Mover::Core || self.core_follows()).then_some((by, from, now));
        drop(moved);
        Some(self.skip(by))
    }

    /// Moves `by` tracks along the queue (+1 next, -1 previous); false if nothing plays.
    pub fn skip(&self, by: i32) -> bool {
        let Some(s) = self.session().filter(|s| s.queue.lock().unwrap().running) else { return false };
        s.queue.lock().unwrap().advance = by;
        s.flags.paused.store(false, Ordering::Release);
        s.flags.stop.store(true, Ordering::Release);
        s.flags.cut_sink();
        true
    }

    /// A queue of `tracks` playing the first one, with no worker and no sound: for the tests of the other modules.
    #[cfg(test)]
    pub(crate) fn test_queue(&self, tracks: Vec<Track>) {
        let queue = Queue {
            tracks,
            index: 0,
            advance: 0,
            error: None,
            running: true,
            retired: false,
            radio: true,
            filling: false,
            repeat: false,
            start_ms: 0,
            taken: None,
        };
        *self.current.lock().unwrap() = Some(Arc::new(Session { flags: Flags::new(), queue: Mutex::new(queue) }));
    }

    /// The panel's «Убрать»: takes the track `at` places after the current one off the queue; false if there is none.
    pub fn unqueue(&self, at: usize) -> bool {
        self.session().is_some_and(|s| take_upcoming(&mut s.queue.lock().unwrap(), at))
    }

    /// The track with `id` the playing queue has, or has just had taken off by the panel.
    pub fn queued_track(&self, id: u64) -> Option<Track> {
        let s = self.session()?;
        let q = s.queue.lock().unwrap();
        if !q.running || q.retired {
            return None;
        }
        q.tracks.iter().chain(q.taken.iter()).find(|t| t.id == id).cloned()
    }

    /// Plays `track` now, and the queue goes on after it as it was (a track tapped in the panel's queue); false if no
    /// queue plays.
    pub fn play_now(&self, track: Track) -> bool {
        let Some(s) = self.session() else { return false };
        let mut q = s.queue.lock().unwrap();
        if !put_next(&mut q, track) {
            return false;
        }
        q.advance = 1;
        drop(q);
        s.flags.paused.store(false, Ordering::Release);
        s.flags.stop.store(true, Ordering::Release);
        s.flags.cut_sink();
        true
    }

    /// A jump inside the track, to `ms` from its start.
    pub fn seek(&self, ms: u64) -> bool {
        let Some(s) = self.session().filter(|s| s.queue.lock().unwrap().running) else { return false };
        s.flags.seek(ms);
        true
    }

    pub fn position_ms(&self) -> u64 {
        self.session().map_or(0, |s| s.flags.position_ms.load(Ordering::Acquire))
    }

    pub fn status(&self) -> Option<Status> {
        let s = self.session()?;
        let q = s.queue.lock().unwrap();
        let track = q.tracks.get(q.index);
        Some(Status {
            running: q.running,
            paused: s.flags.paused.load(Ordering::Acquire),
            name: track.map(Track::name).unwrap_or_default(),
            position_ms: s.flags.position_ms.load(Ordering::Acquire),
            duration_ms: track.and_then(|t| t.duration).unwrap_or(0),
            index: q.index,
            total: q.tracks.len(),
            error: q.error.clone(),
            repeat: q.repeat,
            filling: q.filling,
        })
    }

    /// The plugin's own volume, 0..=100 percent.
    pub fn set_volume(&self, percent: u32) {
        self.own_volume.store(percent.min(100) * 10, Ordering::Release);
        self.apply_volume();
    }

    /// The core's level of the music, per mille (`core_volume`); whether it changed.
    pub fn set_core_level(&self, per_mille: u32) -> bool {
        let per_mille = per_mille.min(1000);
        let changed = self.core_level.swap(per_mille, Ordering::AcqRel) != per_mille;
        self.apply_volume();
        changed
    }

    fn apply_volume(&self) {
        let own = self.own_volume.load(Ordering::Acquire);
        let level = self.core_level.load(Ordering::Acquire);
        let per_mille = own * level / 1000;
        self.volume.store(per_mille, Ordering::Release);
        if let Some(s) = self.session() {
            s.flags.volume.store(per_mille, Ordering::Release);
        }
    }

    /// Music down while Jarvis talks (`true`, repeated while the conversation goes on) and back up after it.
    pub fn duck(&self, on: bool) {
        *self.duck_until.lock().unwrap() = on.then(|| Instant::now() + DUCK_HOLD);
        self.apply_duck();
    }

    /// Music down while Alice listens and answers, the way she lowers her own music, and back up after it.
    pub fn duck_for_alice(&self, on: bool) {
        *self.alice_until.lock().unwrap() = on.then(|| Instant::now() + ALICE_HOLD);
        self.apply_duck();
    }

    /// The level from both: down while either of the two talks.
    fn apply_duck(&self) {
        let now = Instant::now();
        let down = [&self.duck_until, &self.alice_until].iter().any(|until| until.lock().unwrap().is_some_and(|t| t > now));
        let level = if down { DUCK_LEVEL } else { 1000 };
        self.duck.store(level, Ordering::Release);
        if let Some(s) = self.session() {
            s.flags.duck.store(level, Ordering::Release);
        }
    }

    fn release_stale_duck(&self) {
        let now = Instant::now();
        let mut stale = false;
        for until in [&self.duck_until, &self.alice_until] {
            let mut until = until.lock().unwrap();
            if until.is_some_and(|t| now > t) {
                *until = None;
                stale = true;
            }
        }
        if stale {
            self.apply_duck();
        }
    }

    /// Keeps the queue in `path` from now on, and reads what was kept there by the last run.
    pub fn keep_in(&self, path: PathBuf) {
        let kept = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Kept>(&bytes).ok());
        if let Some(k) = &kept {
            let ago = k.age().as_secs();
            eprintln!("player: сохранённая очередь: «{}», трек {} из {}, {}:{:02}, записана {} мин назад", k.name, k.index + 1, k.ids.len(), k.position_ms / 60_000, k.position_ms / 1000 % 60, ago / 60);
        }
        *self.kept.lock().unwrap() = kept;
        *self.keep_path.lock().unwrap() = Some(path);
    }

    /// The queue kept on disk, if there is one to go on with.
    pub fn kept(&self) -> Option<Kept> {
        self.kept.lock().unwrap().clone()
    }

    fn to_keep(&self) -> ToKeep {
        let Some(s) = self.session() else { return ToKeep::Nothing };
        let q = s.queue.lock().unwrap();
        if q.retired {
            return ToKeep::Nothing;
        }
        if !q.running {
            // A queue given up after failures is kept as it was: «продолжи» tries it again.
            return if q.index >= q.tracks.len() { ToKeep::Ended } else { ToKeep::Nothing };
        }
        let Some(current) = q.tracks.get(q.index) else { return ToKeep::Nothing };
        let from = q.index.saturating_sub(KEPT_BEFORE);
        let to = (q.index + 1 + KEPT_AFTER).min(q.tracks.len());
        ToKeep::Queue(Kept {
            ids: q.tracks[from..to].iter().map(|t| t.id).collect(),
            index: q.index - from,
            position_ms: s.flags.position_ms.load(Ordering::Acquire),
            paused: s.flags.paused.load(Ordering::Acquire),
            radio: q.radio,
            name: current.name(),
            at: unix_now(),
        })
    }

    /// Writes the queue to disk when it changed enough (see `Kept::outdated_by`); `now`: the plugin may stop next.
    /// A queue that played to its end is taken off.
    fn keep(&self, now: bool) {
        let Some(path) = self.keep_path.lock().unwrap().clone() else { return };
        match self.to_keep() {
            ToKeep::Nothing => {}
            ToKeep::Ended => {
                // Taken off under the lock, as a write is: the once-a-second thread and a call of the core may both
                // get here, and the one that finds nothing to take must find the file gone too.
                let mut kept = self.kept.lock().unwrap();
                if kept.take().is_some() {
                    let _ = std::fs::remove_file(&path);
                }
            }
            ToKeep::Queue(new) => {
                let mut kept = self.kept.lock().unwrap();
                if kept.as_ref().is_some_and(|old| !old.outdated_by(&new, now)) {
                    return;
                }
                match write_kept(&path, &new) {
                    Ok(()) => *kept = Some(new),
                    Err(e) => eprintln!("player: очередь не сохранена: {e}"),
                }
            }
        }
    }

    /// The pause button was pressed now (seen in Alice's log).
    pub fn note_button(&self) {
        *self.button_at.lock().unwrap() = Some(Instant::now());
    }

    /// A «pause» / «resume» from the core belongs to a press of the button: one within `BUTTON_WINDOW` of now, or
    /// one that shows in the log within `BUTTON_WAIT` (the core's key reader comes first). Blocks up to `BUTTON_WAIT`.
    pub fn button_near(&self) -> bool {
        let started = Instant::now();
        loop {
            if self.button_at.lock().unwrap().is_some_and(|at| at.elapsed() < BUTTON_WINDOW) {
                return true;
            }
            if started.elapsed() >= BUTTON_WAIT {
                return false;
            }
            thread::sleep(Duration::from_millis(40));
        }
    }

    /// For `for_` from now a «pause» from the core is not done (see `core_pause_hold`).
    pub fn hold_core_pause(&self, for_: Duration) {
        *self.core_pause_hold.lock().unwrap() = Some(Instant::now() + for_);
    }

    /// A «pause» from the core now is to be left undone.
    pub fn core_pause_held(&self) -> bool {
        self.core_pause_hold.lock().unwrap().is_some_and(|until| Instant::now() < until)
    }

    /// The core asked for the state just now: it follows this music (it polls about once a second while it does).
    pub fn note_core_poll(&self) {
        *self.core_poll.lock().unwrap() = Some(Instant::now());
    }

    pub fn core_follows(&self) -> bool {
        self.core_poll.lock().unwrap().is_some_and(|t| t.elapsed() < CORE_POLL_GAP)
    }

    /// Says in the log when the core stops asking what plays while the plugin's music is on, and when it asks again.
    /// The card of the web panel shows «Тишина» while the core does not follow: on 03.12 it did so in the middle of
    /// «Тбили», and neither log told which side lost the music.
    fn watch_core(&self) {
        let on = self.playing_state().is_some();
        let last = *self.core_poll.lock().unwrap();
        let follows = last.is_some_and(|t| t.elapsed() < CORE_LOST);
        let mut w = self.core_watch.lock().unwrap();
        if on && w.followed && !follows {
            let ago = last.map_or(0, |t| t.elapsed().as_secs());
            let name = self.status().map(|s| s.name).unwrap_or_default();
            eprintln!("player: ядро перестало спрашивать, что играет (последний раз {ago} с назад, играет «{name}»): карточка в панели покажет тишину");
            w.lost = true;
        } else if on && follows && w.lost {
            eprintln!("player: ядро снова следит за музыкой");
            w.lost = false;
        }
        if !on {
            w.lost = false;
        }
        w.followed = follows;
    }

    /// Playing, paused, or nothing on.
    pub fn playing_state(&self) -> Option<bool> {
        let s = self.session()?;
        let q = s.queue.lock().unwrap();
        (q.running && !q.retired).then(|| !s.flags.paused.load(Ordering::Acquire))
    }
}

/// Ends a session: its worker starts no other track and the output is cut. Whether it was still running.
fn retire(session: &Session) -> bool {
    let mut q = session.queue.lock().unwrap();
    let was_running = q.running && !q.retired;
    q.retired = true;
    q.advance = 0;
    drop(q);
    session.flags.stop.store(true, Ordering::Release);
    session.flags.cut_sink();
    was_running
}

/// A title as it is compared for doubles: one song uploaded by several people is one song.
fn title_key(track: &Track) -> String {
    track.title.to_lowercase().replace('ё', "е").chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Adds the tracks the queue does not have yet (the same id or the same title), after the current track or at the
/// end; how many were added. Nothing to a queue that has ended.
fn merge(queue: &mut Queue, tracks: Vec<Track>, at: Insert) -> usize {
    if !queue.running || queue.retired {
        return 0;
    }
    let mut position = match at {
        Insert::AfterCurrent => (queue.index + 1).min(queue.tracks.len()),
        Insert::End => queue.tracks.len(),
    };
    let mut added = 0;
    for t in tracks {
        if queue.tracks.len() >= MAX_QUEUE {
            break;
        }
        let key = title_key(&t);
        if queue.tracks.iter().any(|q| q.id == t.id || (!key.is_empty() && title_key(q) == key)) {
            continue;
        }
        queue.tracks.insert(position, t);
        position += 1;
        added += 1;
    }
    added
}

/// Takes the track `at` places after the current one off the queue, into `taken`; false if there is none (the
/// panel's look at the queue may be a moment old).
fn take_upcoming(queue: &mut Queue, at: usize) -> bool {
    let i = (queue.index + 1).saturating_add(at);
    if !queue.running || queue.retired || i >= queue.tracks.len() {
        return false;
    }
    queue.taken = Some(queue.tracks.remove(i));
    true
}

/// Puts `track` right after the current one (from further on in the queue it moves there, not doubles), for `next`
/// to play; the rest of the queue stays as it was. False if the queue does not play.
fn put_next(queue: &mut Queue, track: Track) -> bool {
    if !queue.running || queue.retired || queue.index >= queue.tracks.len() {
        return false;
    }
    let at = queue.index + 1;
    if let Some(i) = queue.tracks.iter().skip(at).position(|t| t.id == track.id) {
        queue.tracks.remove(at + i);
    }
    queue.tracks.insert(at, track);
    queue.tracks.truncate(MAX_QUEUE.max(at + 1));
    true
}

/// Fetches the tracks like `seed` on a thread of its own and adds them to the session's queue.
fn spawn_fill(client: &Client, session: &Arc<Session>, seed: Track, at: Insert) {
    let (client, filled) = (client.clone(), session.clone());
    let spawned = thread::Builder::new().name("sc-radio".into()).spawn(move || {
        let found = client.related(&seed);
        let mut q = filled.queue.lock().unwrap();
        q.filling = false;
        // The radio turned off in the panel while they were on their way.
        if !q.radio {
            eprintln!("player: like «{}»: радио выключено, не добавлены", seed.name());
            return;
        }
        match found {
            Ok(more) => {
                let added = merge(&mut q, more, at);
                eprintln!("player: like «{}»: +{added}, {} in the queue", seed.name(), q.tracks.len());
                // Nothing new any more: the radio has gone round; the queue ends where it ends.
                if added == 0 && at == Insert::End {
                    q.radio = false;
                }
            }
            Err(e) => eprintln!("player: like «{}»: {e}", seed.name()),
        }
    });
    if let Err(e) = spawned {
        session.queue.lock().unwrap().filling = false;
        eprintln!("player: no thread for the radio: {e}");
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload.downcast_ref::<&str>().map(|s| (*s).to_owned()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown".to_owned())
}

/// The next track is opened this long before the current one ends, so it starts without a pause.
const AHEAD_MS: u64 = 20_000;

/// The next track's stream opened ahead: the track's id and the stream.
type Ahead = Arc<Mutex<Option<(u64, Opened)>>>;

/// While the track at `index` plays, opens the one after it once the current one is within `AHEAD_MS` of its end
/// (at once for a short one), into `ahead` for `run_queue` to take when it gets there. Gives up when the queue
/// moves elsewhere, ends, or repeats the track. Between tracks there was a second or more of silence: the stream's
/// address, its list of segments and the first of them were fetched only when the next track was due.
fn spawn_ahead(client: &Client, session: &Arc<Session>, ahead: &Ahead, index: usize, duration_ms: u64) {
    if duration_ms == 0 {
        return;
    }
    let (client, watched, ahead) = (client.clone(), session.clone(), ahead.clone());
    let spawned = thread::Builder::new().name("sc-ahead".into()).spawn(move || loop {
        thread::sleep(Duration::from_millis(500));
        let next = {
            let q = watched.queue.lock().unwrap();
            if q.retired || !q.running || q.index != index || q.repeat {
                return;
            }
            if watched.flags.position_ms.load(Ordering::Acquire) + AHEAD_MS < duration_ms {
                continue;
            }
            match q.tracks.get(index + 1) {
                Some(t) => t.clone(),
                // The radio is bringing more: wait for them.
                None if q.filling => continue,
                None => return,
            }
        };
        match client.open_ahead(&next) {
            Ok(opened) => *ahead.lock().unwrap() = Some((next.id, opened)),
            Err(e) => eprintln!("player: «{}» заранее не открылся: {e}", next.name()),
        }
        return;
    });
    if let Err(e) = spawned {
        eprintln!("player: no thread to open the next track ahead: {e}");
    }
}

fn run_queue(client: &Client, make_sink: &MakeSink, notify: &Notify, session: &Arc<Session>) {
    let flags = &session.flags;
    // When the current track began: the first sound of it is logged with how long it took (the pause between
    // tracks).
    let began: Mutex<Option<Instant>> = Mutex::new(None);
    let open = |rate: u32, channels: usize| {
        if let Some(at) = began.lock().unwrap().take() {
            eprintln!("player: звук через {} мс", at.elapsed().as_millis());
        }
        make_sink(rate, channels, flags.clone())
    };
    let ahead: Ahead = Arc::new(Mutex::new(None));
    let mut fails = 0;
    loop {
        let (track, index, from_ms) = {
            let mut q = session.queue.lock().unwrap();
            if q.retired {
                break;
            }
            let from_ms = std::mem::take(&mut q.start_ms);
            match q.tracks.get(q.index) {
                Some(t) => (t.clone(), q.index, from_ms),
                None => break,
            }
        };
        // The stream opened ahead, if it is this track's; another one (the queue moved) is dropped and its
        // download stops.
        let ready = ahead.lock().unwrap().take().filter(|(id, _)| *id == track.id).map(|(_, opened)| opened);
        eprintln!("player: {}{}", track.name(), if ready.is_some() { " (открыт заранее)" } else { "" });
        spawn_ahead(client, session, &ahead, index, track.duration.unwrap_or(0));
        *began.lock().unwrap() = Some(Instant::now());
        // A bad stretch of a stream can break the decoder: that is one failed track, not the end of the plugin.
        let (playing, opening) = (&track, &open);
        let outcome = panic::catch_unwind(AssertUnwindSafe(move || play_track(client, playing, flags, opening, from_ms, ready)))
            .unwrap_or_else(|payload| Outcome::Failed(format!("сбой декодера: {}", panic_text(payload.as_ref()))));
        let mut q = session.queue.lock().unwrap();
        // A stop or a newer request came while the track played, or while it was being opened or played out.
        if q.retired {
            break;
        }
        let asked = std::mem::take(&mut q.advance);
        let step = match outcome {
            Outcome::Finished => {
                fails = 0;
                match (asked, q.repeat) {
                    (0, true) => 0,
                    (0, false) => 1,
                    (asked, _) => asked,
                }
            }
            // A stop ends the queue; a `next` / `previous` is a stop with a direction.
            Outcome::Stopped | Outcome::Seek(_) => {
                if asked == 0 {
                    break;
                }
                fails = 0;
                asked
            }
            Outcome::Failed(e) => {
                eprintln!("player: {}: {e}", track.name());
                q.error = Some(e);
                fails += 1;
                if fails >= MAX_FAILS {
                    // Nobody asked for this silence: it is said with a sound.
                    notify(Earcon::Error);
                    break;
                }
                if asked != 0 { asked } else { 1 }
            }
        };
        let mut next = q.index as i64 + i64::from(step);
        // The end of the queue while more tracks are on their way («дальше» right after the start): wait for them.
        if next >= q.tracks.len() as i64 && q.filling {
            drop(q);
            let waited = Instant::now();
            loop {
                thread::sleep(Duration::from_millis(100));
                let q = session.queue.lock().unwrap();
                if !q.filling || q.retired || waited.elapsed() > FILL_WAIT {
                    break;
                }
            }
            q = session.queue.lock().unwrap();
            if q.retired {
                break;
            }
            next = q.index as i64 + i64::from(step);
        }
        if next < 0 {
            q.index = 0;
        } else if next as usize >= q.tracks.len() {
            q.index = q.tracks.len();
            break;
        } else {
            q.index = next as usize;
        }
        // A radio asks for more while a few tracks are still left.
        if q.radio && !q.filling && q.tracks.len() - q.index <= REFILL_AT + 1 {
            if let Some(last) = q.tracks.last().cloned() {
                q.filling = true;
                spawn_fill(client, session, last, Insert::End);
            }
        }
        drop(q);
        flags.stop.store(false, Ordering::Release);
        flags.position_ms.store(0, Ordering::Release);
    }
    session.queue.lock().unwrap().running = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cores_toggles_around_a_button_press() {
        let p = player();
        // No press: the core's pause is its own (said, or from the panel), after a short wait.
        let waited = Instant::now();
        assert!(!p.button_near());
        assert!(waited.elapsed() >= BUTTON_WAIT);
        // A press seen in Alice's log: the core's toggles around it are its handling of that press.
        p.note_button();
        assert!(p.button_near());
        // A press that shows in the log a moment after the core's call (its key reader is quicker).
        let q = player();
        let late = q.clone();
        let pressing = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            late.note_button();
        });
        assert!(q.button_near());
        pressing.join().unwrap();
        // A pause held for a moment.
        p.hold_core_pause(Duration::from_millis(200));
        assert!(p.core_pause_held());
        thread::sleep(Duration::from_millis(250));
        assert!(!p.core_pause_held());
    }

    fn player() -> Arc<Player> {
        let make_sink: MakeSink = Arc::new(|_, _, _| Err(io::Error::other("no sink in tests")));
        Player::new(Client::new(None, ""), make_sink, Arc::new(|_| {}))
    }

    fn track(id: u64, title: &str) -> Track {
        let mut t = Track::from_id(id);
        t.title = title.into();
        t
    }

    fn queue(tracks: Vec<Track>) -> Queue {
        Queue { tracks, index: 0, advance: 0, error: None, running: true, retired: false, radio: true, filling: false, repeat: false, start_ms: 0, taken: None }
    }

    #[test]
    fn the_panels_radio_is_kept_and_reaches_the_queue_playing() {
        let dir = std::env::temp_dir().join(format!("sc-radio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("radio-off");
        let _ = std::fs::remove_file(&path);
        let p = player();
        p.radio_in(path.clone());
        assert!(p.radio_on() && p.radio_now(), "on unless the owner turned it off");
        // A queue playing far from its end: it stops going on by itself (nothing is fetched for it).
        p.test_queue((1..=10).map(|i| track(i, &format!("t{i}"))).collect());
        p.set_radio(false);
        assert!(!p.radio_on() && !p.radio_now());
        assert!(path.exists(), "kept on disk");
        let next_run = player();
        next_run.radio_in(path.clone());
        assert!(!next_run.radio_on() && !next_run.radio_now(), "the next run of the plugin reads it");
        p.set_radio(true);
        assert!(p.radio_now() && !path.exists());
        // An album plays: it ends where it ends, whatever the owner's choice for the queues to come.
        p.current.lock().unwrap().as_ref().unwrap().queue.lock().unwrap().radio = false;
        assert!(p.radio_on() && !p.radio_now());
        p.stop();
        assert!(p.radio_now(), "nothing on: the owner's choice");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_kept_queue_goes_on_where_it_was() {
        let kept = Kept { ids: vec![1, 2, 3, 4], index: 1, position_ms: 61_000, paused: false, radio: true, name: "b".into(), at: 0 };
        // The ids that still play, in their order.
        assert_eq!(kept.place_in(&[track(1, "a"), track(2, "b"), track(3, "c")]), Some((1, 61_000)));
        // The track itself does not play any more: the next of the kept ones, from its start.
        assert_eq!(kept.place_in(&[track(1, "a"), track(3, "c"), track(4, "d")]), Some((1, 0)));
        // Only the ones before it are left: nothing to go on with.
        assert_eq!(kept.place_in(&[track(1, "a")]), None);
        assert_eq!(kept.place_in(&[]), None);
    }

    #[test]
    fn the_queue_is_kept_on_disk_and_read_back() {
        let dir = std::env::temp_dir().join(format!("sc-keep-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("queue.json");
        let _ = std::fs::remove_file(&path);
        let p = player();
        p.keep_in(path.clone());
        assert!(p.kept().is_none(), "nothing kept yet");
        let mut q = queue((1..=30).map(|i| track(i, &format!("t{i}"))).collect());
        q.index = 25;
        let session = Arc::new(Session { flags: Flags::new(), queue: Mutex::new(q) });
        session.flags.position_ms.store(61_000, Ordering::Release);
        *p.current.lock().unwrap() = Some(session.clone());
        p.keep(false);
        let k = p.kept().unwrap();
        assert_eq!((k.ids.first(), k.ids.len()), (Some(&6), 25), "twenty tracks before the current one and the rest after it");
        assert_eq!((k.ids[k.index], k.position_ms, k.paused, k.radio), (26, 61_000, false, true));
        // A few seconds on: not written again. A pause is written at once, with its place.
        session.flags.position_ms.store(70_000, Ordering::Release);
        p.keep(false);
        assert_eq!(p.kept().unwrap().position_ms, 61_000);
        session.flags.paused.store(true, Ordering::Release);
        p.keep(false);
        assert_eq!((p.kept().unwrap().paused, p.kept().unwrap().position_ms), (true, 70_000));
        // A stop writes the exact place, and the next run reads it.
        session.flags.position_ms.store(71_500, Ordering::Release);
        assert!(p.stop());
        let next = player();
        next.keep_in(path.clone());
        let k = next.kept().expect("the next run reads the kept queue");
        assert_eq!((k.ids[k.index], k.position_ms, k.name.as_str()), (26, 71_500, "t26"));
        // A queue that played to its end leaves nothing to go on with.
        let mut done = queue(vec![track(1, "a")]);
        done.index = 1;
        done.running = false;
        *next.current.lock().unwrap() = Some(Arc::new(Session { flags: Flags::new(), queue: Mutex::new(done) }));
        next.keep(false);
        assert!(next.kept().is_none() && !path.exists(), "the kept queue is taken off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ids(q: &Queue) -> Vec<u64> {
        q.tracks.iter().map(|t| t.id).collect()
    }

    #[test]
    fn a_track_tapped_in_the_panel_plays_next_and_the_queue_goes_on() {
        // Heard on the speaker 05.12: a tap on a track of the panel's queue did nothing. The panel takes the track
        // off («Убрать», by its place after the current one), then asks to play it by its id.
        let mut q = queue((1..=6).map(|i| track(i, &format!("t{i}"))).collect());
        q.index = 1;
        assert!(take_upcoming(&mut q, 2));
        assert_eq!(ids(&q), [1, 2, 3, 4, 6]);
        assert_eq!(q.taken.as_ref().map(|t| t.id), Some(5));
        assert!(put_next(&mut q, track(5, "t5")));
        assert_eq!(ids(&q), [1, 2, 5, 3, 4, 6], "right after the current one, the rest as it was");
        // One further on that was not taken off moves there, it does not double.
        assert!(put_next(&mut q, track(6, "t6")));
        assert_eq!(ids(&q), [1, 2, 6, 5, 3, 4]);
        // Nothing at the place (the panel's look was a moment old); a queue that has ended.
        assert!(!take_upcoming(&mut q, 9));
        assert_eq!(ids(&q).len(), 6);
        q.running = false;
        assert!(!take_upcoming(&mut q, 0) && !put_next(&mut q, track(7, "t7")));
    }

    #[test]
    fn the_player_plays_a_queued_track_now() {
        let p = player();
        assert!(!p.unqueue(0) && p.queued_track(3).is_none() && !p.play_now(track(3, "t3")), "nothing plays");
        let mut q = queue((1..=4).map(|i| track(i, &format!("t{i}"))).collect());
        q.index = 0;
        let session = Arc::new(Session { flags: Flags::new(), queue: Mutex::new(q) });
        *p.current.lock().unwrap() = Some(session.clone());
        assert!(p.unqueue(1), "«Убрать» of the second one after the current one");
        let tapped = p.queued_track(3).expect("the track just taken off is still known");
        assert!(p.queued_track(99).is_none());
        assert!(p.play_now(tapped));
        let q = session.queue.lock().unwrap();
        assert_eq!((ids(&q), q.advance), (vec![1, 3, 2, 4], 1));
        assert!(session.flags.stop.load(Ordering::Acquire), "the current track is stopped for the worker to move on");
    }

    #[test]
    fn only_the_newest_request_may_start() {
        let p = player();
        let older = p.begin();
        let newer = p.begin();
        assert!(p.start(Vec::new(), &older, Radio::Off).is_none(), "an older search that finishes late must not start anything");
        assert!(p.start(Vec::new(), &newer, Radio::Off).is_some());
    }

    #[test]
    fn a_stop_overtakes_a_search_on_its_way() {
        let p = player();
        let search = p.begin();
        assert!(p.busy(), "a search on its way is busy");
        assert!(p.stop(), "stopping a search is something done");
        assert!(p.start(Vec::new(), &search, Radio::Off).is_none());
        drop(search);
        assert!(!p.busy());
        assert!(!p.stop(), "nothing to stop now");
    }

    #[test]
    fn tracks_like_the_first_come_right_after_it() {
        let mut q = queue(vec![track(1, "seed"), track(2, "found b"), track(3, "found c")]);
        let added = merge(&mut q, vec![track(4, "like d"), track(2, "found b"), track(5, "like e")], Insert::AfterCurrent);
        assert_eq!(added, 2);
        assert_eq!(ids(&q), [1, 4, 5, 2, 3], "the rest of the search after the tracks like the first one");
        merge(&mut q, vec![track(6, "more f")], Insert::End);
        assert_eq!(ids(&q), [1, 4, 5, 2, 3, 6]);
    }

    #[test]
    fn one_song_uploaded_twice_is_played_once() {
        let mut q = queue(vec![track(1, "Тбили - Катя")]);
        let added = merge(&mut q, vec![track(2, "тбили – Катя"), track(3, "Тбили - Катя (часть 2)"), track(4, "ТБИЛИ КАТЯ")], Insert::End);
        assert_eq!(added, 1, "only the second part is another song");
        assert_eq!(ids(&q), [1, 3]);
    }

    #[test]
    fn an_ended_or_retired_queue_takes_nothing() {
        let mut q = queue(vec![track(1, "a")]);
        q.retired = true;
        assert_eq!(merge(&mut q, vec![track(2, "b")], Insert::End), 0);
        q.retired = false;
        q.running = false;
        assert_eq!(merge(&mut q, vec![track(2, "b")], Insert::End), 0);
    }

    #[test]
    fn the_cores_request_takes_over_what_a_quick_phrase_started() {
        let p = player();
        // A session that plays, without a worker (the worker would fail these tracks at once).
        *p.current.lock().unwrap() = Some(Arc::new(Session { flags: Flags::new(), queue: Mutex::new(queue(vec![track(1, "Не уходи")])) }));
        p.note_quick("тбили");
        assert!(!p.takes_over_quick("кто там", Duration::from_secs(20)), "another request is another request");
        assert!(p.takes_over_quick("Тбили Тёплый", Duration::from_secs(20)), "the model names it a little otherwise");
        assert!(!p.takes_over_quick("тбили", Duration::from_secs(20)), "answered once");
        p.note_quick("тбили");
        *p.quick.lock().unwrap() = Some(("тбили".into(), Instant::now() - Duration::from_secs(30)));
        assert!(!p.takes_over_quick("тбили", Duration::from_secs(20)), "too long ago");
        p.note_quick("тбили");
        p.stop();
        assert!(!p.takes_over_quick("тбили", Duration::from_secs(20)), "nothing plays any more");
    }

    #[test]
    fn a_core_that_stops_asking_what_plays_is_noted() {
        let p = player();
        let lost = |p: &Player| p.core_watch.lock().unwrap().lost;
        *p.current.lock().unwrap() = Some(Arc::new(Session { flags: Flags::new(), queue: Mutex::new(queue(vec![track(1, "Не уходи")])) }));
        // Not asked yet: nothing is lost.
        p.watch_core();
        assert!(!lost(&p));
        p.note_core_poll();
        p.watch_core();
        *p.core_poll.lock().unwrap() = Some(Instant::now() - Duration::from_secs(5));
        p.watch_core();
        assert!(!lost(&p), "a slow question or two is not a lost core");
        *p.core_poll.lock().unwrap() = Some(Instant::now() - Duration::from_secs(11));
        p.watch_core();
        assert!(lost(&p));
        p.note_core_poll();
        p.watch_core();
        assert!(!lost(&p), "asks again");
    }

    #[test]
    fn jarvis_and_alice_lower_the_music_each_on_their_own() {
        let p = player();
        let level = |p: &Player| p.duck.load(Ordering::Acquire);
        p.duck(true);
        p.duck_for_alice(true);
        assert_eq!(level(&p), DUCK_LEVEL);
        p.duck(false);
        assert_eq!(level(&p), DUCK_LEVEL, "Alice still talks");
        p.duck_for_alice(false);
        assert_eq!(level(&p), 1000);
        p.duck_for_alice(true);
        *p.alice_until.lock().unwrap() = Some(Instant::now() - Duration::from_secs(1));
        p.release_stale_duck();
        assert_eq!(level(&p), 1000, "a missed end of Alice's turn lets the music up");
        assert!(!p.core_follows());
        p.note_core_poll();
        assert!(p.core_follows());
    }

    #[test]
    fn the_plugins_volume_and_the_cores_level_make_the_level_of_the_music() {
        let p = player();
        let volume = |p: &Player| p.volume.load(Ordering::Acquire);
        p.test_queue(vec![track(1, "a")]);
        assert_eq!(volume(&p), 1000);
        assert!(p.set_core_level(500));
        assert!(!p.set_core_level(500), "the same again");
        assert_eq!(volume(&p), 500);
        p.set_volume(80);
        assert_eq!(volume(&p), 400);
        assert_eq!(p.session().unwrap().flags.volume.load(Ordering::Acquire), 400, "the music playing follows at once");
        p.set_core_level(1000);
        assert_eq!(volume(&p), 800);
        assert_eq!(p.duck.load(Ordering::Acquire), 1000, "the ducking is apart");
    }

    #[test]
    fn alices_next_heard_by_the_plugin_and_by_the_core_moves_once() {
        let p = player();
        p.test_queue((1..=5).map(|i| track(i, &format!("t{i}"))).collect());
        let moved = |p: &Player| std::mem::take(&mut p.session().unwrap().queue.lock().unwrap().advance);
        // The core does not follow the music: it does not ask for the move, and its own «дальше» is a new one.
        assert_eq!(p.skip_once(1, Mover::Alice), Some(true));
        assert_eq!(moved(&p), 1);
        assert_eq!(p.skip_once(1, Mover::Core), Some(true));
        assert_eq!(moved(&p), 1);
        // It follows: the plugin's move, then the core's for the same line of her log.
        *p.moved.lock().unwrap() = None;
        p.note_core_poll();
        assert_eq!(p.skip_once(1, Mover::Alice), Some(true));
        assert_eq!(p.skip_once(1, Mover::Core), None);
        assert_eq!(moved(&p), 1);
        // The core first, then the plugin.
        assert_eq!(p.skip_once(-1, Mover::Core), Some(true));
        assert_eq!(p.skip_once(-1, Mover::Alice), None);
        assert_eq!(moved(&p), -1);
        // A third one is a new request; so is the other way, and one from the same side.
        assert_eq!(p.skip_once(1, Mover::Alice), Some(true));
        assert_eq!(p.skip_once(1, Mover::Core), None);
        assert_eq!(p.skip_once(1, Mover::Alice), Some(true));
        assert_eq!(p.skip_once(-1, Mover::Core), Some(true));
        assert_eq!(p.skip_once(-1, Mover::Core), Some(true));
        // Long ago: a new request.
        *p.moved.lock().unwrap() = Some((1, Mover::Alice, Instant::now() - SAME_MOVE));
        assert_eq!(p.skip_once(1, Mover::Core), Some(true));
    }

    #[test]
    fn a_retired_session_starts_no_track() {
        let p = player();
        let session = Arc::new(Session { flags: Flags::new(), queue: Mutex::new(queue(vec![track(1, "a"), track(2, "b")])) });
        retire(&session);
        run_queue(&p.client, &p.make_sink, &p.notify, &session);
        let q = session.queue.lock().unwrap();
        assert_eq!((q.index, q.error.is_none(), q.running), (0, true, false), "not even the first track was tried");
    }
}
