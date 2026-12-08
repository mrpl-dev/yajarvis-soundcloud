//! Alice as a way to control the plugin's music. Alice hears her name through music when «Джарвис» often does not,
//! and she knows nothing of a player that is not hers. Her logs (`maind.log`, `mediad.log`, read the same way Jarvis's
//! core reads them) tell when she is called, what she heard, when she is done, when her own music plays and when the
//! pause button is pressed:
//! - called: the music goes down, the way she lowers her own music, so she hears the request; up when she is done;
//! - «стоп», «хватит», «выключи музыку», «пауза», «дальше», «назад», «продолжи»: done to the plugin's music;
//! - the pause button: pauses or resumes the plugin's music, unless the core follows it (then it is the core's);
//! - her own music starts: the plugin's music pauses, and hers is the last one played.
//!
//! The button and «продолжи» also work on Alice's own player, and it resumes whatever she has paused. When the
//! plugin's music was the last one played, her music started by them is paused again at once (a silent «пауза» over
//! her local channel), the way Jarvis's core does it for its own music.
//!
//! Phrases she heard after her name count. Her player commands (pause, continue, next, previous) also come as her
//! local «fast commands»; the ones Jarvis's core hands her count too: its own recognizer hears «продолжи», «пауза»
//! without a wake word, and it sends them to her player while it does not follow the plugin's music. Such a text
//! even takes the place of what she was listening to after her name (heard on the speaker 02.12: «Алиса,
//! продолжи» came to her only as Jarvis's text). The plugin's own «пауза» to her does not count.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Seek, SeekFrom, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    player::{Mover, Player},
    voice::{self, Voice},
};

/// Alice's logs on the Station: her requests and the button; her media player.
pub const MAIND_LOG: &str = "/data/quasar/daemons_logs/maind.log";
pub const MEDIAD_LOG: &str = "/data/quasar/daemons_logs/mediad.log";
/// Her local channel (Quasar IPC), the one Jarvis's core uses to hand her a text.
const ALICE_IPC: &str = "127.0.0.1:9875";
/// How often new lines are looked for.
const POLL: Duration = Duration::from_millis(150);
/// How often a missing log is looked for again.
const RETRY: Duration = Duration::from_secs(5);
/// Her music starting within this after the button or a request the plugin acted on was started by them.
const CAUSED: Duration = Duration::from_secs(4);
/// Her fast command follows the text it came from within this (milliseconds on the speaker).
const TEXT_FRESH: Duration = Duration::from_secs(2);
/// The same request heard twice (by her and by Jarvis's recognizer, which hands it to her) is done once.
const SAME_REQUEST: Duration = Duration::from_secs(3);
/// The plugin's texts to her: `vins=soundcloud-…`; Jarvis's core's: `vins=jarvis-…`.
const PLUGIN_VINS: &str = "soundcloud-";
const JARVIS_VINS: &str = "jarvis-";

/// Who handed Alice a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    /// The plugin itself (its «пауза» to her music).
    Plugin,
    /// Jarvis's core.
    Jarvis,
    /// Anyone else (the Yandex app, her own scenarios).
    Other,
}

/// One line of Alice's logs, as far as the plugin cares.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// «Алиса»: she listens now.
    Called,
    /// What she heard.
    Heard(String),
    /// Her turn is over.
    Idle,
    /// The pause button on the speaker.
    Button,
    /// Her own music started or resumed.
    AliceMusic,
    /// A text handed to her.
    Text(Sender),
    /// Her local fast command: a player one (pause, continue, next, previous) or another (`None`).
    Command(Option<Voice>),
}

/// Her player's fast commands, as her logs name them (the four in maind's own strings).
fn player_frame(frame: &str) -> Option<Voice> {
    match frame.trim().strip_prefix("personal_assistant.scenarios.player.")? {
        "pause" => Some(Voice::Pause),
        "continue" => Some(Voice::Resume),
        "next_track" => Some(Voice::Next),
        "previous_track" => Some(Voice::Previous),
        _ => None,
    }
}

pub fn event(line: &str) -> Option<Event> {
    if line.contains("onPhraseSpotted") && line.contains("alice_capability") {
        return Some(Event::Called);
    }
    if line.contains("Toggle play/pause") {
        return Some(Event::Button);
    }
    if line.contains("event=track_start,") {
        return Some(Event::AliceMusic);
    }
    // «[fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.continue]»
    if let Some((_, rest)) = line.split_once("fast_command_classifier") {
        let (_, frames) = rest.split_once("Parsed frames=[")?;
        let frames = frames.split(']').next().unwrap_or("");
        return Some(Event::Command(frames.split(',').find_map(player_frame)));
    }
    // «routeDirective (xxd47862f7)alice_request.TEXT_INPUT via AliceCapability, vins=jarvis-1796229377317648425»: the
    // text is on its way to her, its fast command comes next.
    if line.contains("routeDirective") && line.contains("alice_request.TEXT_INPUT") {
        let vins = line.split_once("vins=").map_or("", |(_, v)| v.trim());
        let from = if vins.starts_with(PLUGIN_VINS) {
            Sender::Plugin
        } else if vins.starts_with(JARVIS_VINS) {
            Sender::Jarvis
        } else {
            Sender::Other
        };
        return Some(Event::Text(from));
    }
    // mediad: «[audio stream=105055028 mark=…] Notification: Resumed». Only her music: its streams are numbered by
    // the track (digits, «:»), the way Jarvis's core tells them.
    if let Some((_, stream)) = line.split_once("[audio stream=") {
        let id: String = stream.chars().take_while(|c| c.is_ascii_digit() || *c == ':').collect();
        let started = stream.split_once("Notification: ").is_some_and(|(_, n)| n.starts_with("Start") || n.starts_with("Resumed") || n.starts_with("Playing"));
        return (started && !id.is_empty()).then_some(Event::AliceMusic);
    }
    if line.split_once("onAliceStateChanged: ").is_some_and(|(_, state)| state.starts_with("IDLE")) {
        return Some(Event::Idle);
    }
    let (_, rest) = line.split_once("recognizedPhrase='")?;
    let heard = rest.split('\'').next().unwrap_or("").trim();
    (!heard.is_empty()).then(|| Event::Heard(heard.to_owned()))
}

/// What the watch can do to the speaker: the plugin's music and Alice's player.
pub trait Speaker {
    /// The plugin's music: `Some(true)` playing, `Some(false)` paused, `None` nothing on.
    fn ours(&self) -> Option<bool>;
    /// The core follows the plugin's music (it then handles the button and Alice's music itself).
    fn core_follows(&self) -> bool;
    fn duck(&self, on: bool);
    /// Stop, pause, resume, next, previous on the plugin's music; whether it was done.
    fn control(&self, voice: &Voice) -> bool;
    /// Puts Alice's own music back on pause.
    fn pause_alice(&self);
    /// For a few seconds a pause from the core is left undone: the plugin's music was just moved at Alice's request,
    /// and her player will start her own music too, which the core (0.10.29) takes for her music being asked for.
    fn hold_core_pause(&self);
    /// The pause button was pressed: the core's own handling of it is left undone.
    fn note_button(&self);
}

/// Alice's turns and whose music was played last, as her logs tell them.
#[derive(Debug, Default)]
pub struct Watch {
    /// From her name to her being idle.
    listening: bool,
    /// The first phrase of the turn has been acted on (it comes in several lines: LISTENING, BUSY, SPEAKING).
    heard: bool,
    /// When the button or a request moved the plugin's music: her music starting right after was started by them.
    acted_at: Option<Instant>,
    /// Her music was played after the plugin's: the button, «продолжи», «дальше», «назад» are hers.
    alice_last: bool,
    /// The last text handed to her, whose fast command comes next.
    text: Option<(Sender, Instant)>,
    /// The last request done to the plugin's music.
    last_act: Option<(Voice, Instant)>,
}

impl Watch {
    pub fn on(&mut self, event: Event, now: Instant, s: &dyn Speaker) {
        // The plugin's music playing is the last one played, whoever started it.
        if s.ours() == Some(true) {
            self.alice_last = false;
        }
        match event {
            Event::Called => {
                self.listening = true;
                self.heard = false;
                s.duck(true);
            }
            Event::Heard(text) if self.listening && !self.heard => {
                self.heard = true;
                if let Some(voice) = voice::alice_command(&text) {
                    self.act(voice, now, s, "Алиса");
                }
            }
            Event::Heard(_) => {}
            Event::Text(from) => self.text = Some((from, now)),
            Event::Command(voice) => {
                let from = self.text.take().filter(|(_, at)| now.duration_since(*at) < TEXT_FRESH).map(|(from, _)| from);
                let Some(voice) = voice else { return };
                match from {
                    // Her own voice, after her name.
                    None if self.listening && !self.heard => {
                        self.heard = true;
                        self.act(voice, now, s, "Алиса");
                    }
                    // Her command spotter on her own music (no name before it).
                    None => {}
                    // Jarvis's recognizer heard it (or the panel was used) and the core handed it to her player: it
                    // was meant for the music, and the core does not know the plugin's unless it follows it.
                    Some(Sender::Jarvis) => {
                        if self.listening {
                            self.heard = true;
                        }
                        if !s.core_follows() {
                            self.act(voice, now, s, "Джарвис передал Алисе");
                        }
                    }
                    // The plugin's own «пауза» to her music; someone else's text.
                    Some(Sender::Plugin | Sender::Other) => {}
                }
            }
            Event::Idle => {
                if self.listening {
                    self.listening = false;
                    s.duck(false);
                }
            }
            // The core follows this music: the button is its business (it pauses this source itself).
            // The plugin toggles its music itself, also when the core follows it: the core (0.10.29) handles one press
            // twice and loses track of whose music plays when Alice's track starts with the same press.
            Event::Button => match {
                s.note_button();
                s.ours()
            } {
                Some(true) => {
                    s.control(&Voice::Pause);
                    self.acted_at = Some(now);
                    eprintln!("soundcloud: кнопка: пауза");
                }
                Some(false) if !self.alice_last => {
                    s.control(&Voice::Resume);
                    self.acted_at = Some(now);
                    eprintln!("soundcloud: кнопка: продолжаю");
                }
                // Her music was the last one: the button resumes hers.
                Some(false) | None => {}
            },
            // The core follows the plugin's music and handles Alice's music starting, except when it was started by
            // the plugin's own «продолжи» at her request: the core would pause ours (YaJarvis 0.10.29), and hers
            // is put back on pause here as before (the core's pause is held, see `hold_core_pause`).
            Event::AliceMusic if s.core_follows() => {
                if s.ours().is_some() && self.acted_at.is_some_and(|at| now.duration_since(at) < CAUSED) {
                    s.pause_alice();
                    eprintln!("soundcloud: Алиса продолжила свою музыку вслед за нашей — ставлю её на паузу");
                }
            }
            Event::AliceMusic => {
                let ours = s.ours();
                let caused = self.acted_at.is_some_and(|at| now.duration_since(at) < CAUSED);
                if ours.is_some() && caused {
                    // The button or «продолжи» meant the plugin's music; her player resumed hers as well.
                    s.pause_alice();
                    eprintln!("soundcloud: Алиса продолжила свою музыку вслед за нашей — ставлю её на паузу");
                    return;
                }
                if ours == Some(true) {
                    s.control(&Voice::Pause);
                    eprintln!("soundcloud: Алиса включила свою музыку — наша на паузе");
                }
                if ours.is_some() {
                    self.alice_last = true;
                }
            }
        }
    }

    /// A request to the music, from her voice or handed to her, done to the plugin's music when it is the last one.
    fn act(&mut self, voice: Voice, now: Instant, s: &dyn Speaker, who: &str) {
        if s.ours().is_none() {
            return;
        }
        // «Алиса, стоп», «хватит», «выключи музыку» pause, the way they pause her own music: «продолжи» brings it
        // back. Stopped, the queue was gone, and «продолжи» resumed her track instead (heard on the speaker 02.12).
        let voice = if voice == Voice::Stop { Voice::Pause } else { voice };
        // After her music was played, «продолжи», «дальше», «назад» are hers.
        let moves = matches!(voice, Voice::Resume | Voice::Next | Voice::Previous);
        if moves && self.alice_last {
            return;
        }
        // Heard by her and by Jarvis's recognizer, which hands it to her: «дальше» must not skip two tracks.
        if self.last_act.as_ref().is_some_and(|(last, at)| *last == voice && now.duration_since(*at) < SAME_REQUEST) {
            return;
        }
        let done = s.control(&voice);
        eprintln!("soundcloud: {who}: {voice:?} → {}", if done { "сделано" } else { "нечего делать" });
        if moves {
            self.acted_at = Some(now);
            s.hold_core_pause();
        }
        self.last_act = Some((voice, now));
    }
}

/// The plugin's player and Alice's local channel.
struct Station(Arc<Player>);

impl Speaker for Station {
    fn ours(&self) -> Option<bool> {
        self.0.playing_state()
    }

    fn core_follows(&self) -> bool {
        self.0.core_follows()
    }

    fn duck(&self, on: bool) {
        self.0.duck_for_alice(on);
    }

    fn control(&self, voice: &Voice) -> bool {
        match voice {
            Voice::Stop => self.0.stop(),
            Voice::Pause => self.0.pause(),
            Voice::Resume => self.0.resume(),
            Voice::Next | Voice::Previous => {
                let by = if *voice == Voice::Next { 1 } else { -1 };
                self.0.skip_once(by, Mover::Alice).unwrap_or_else(|| {
                    eprintln!("soundcloud: Алиса: {voice:?} уже выполнило ядро: оно тоже читает её журнал (YaJarvis 0.10.35+)");
                    true
                })
            }
            _ => false,
        }
    }

    fn hold_core_pause(&self) {
        self.0.hold_core_pause(CAUSED + Duration::from_secs(1));
    }

    fn note_button(&self) {
        self.0.note_button();
    }

    fn pause_alice(&self) {
        // Off the thread that reads the logs: a connection may take a moment.
        thread::spawn(|| {
            if let Err(e) = alice_text("пауза", true) {
                eprintln!("soundcloud: Алисе «пауза» не передана: {e}");
            }
        });
    }
}

/// Follows Alice's logs on threads of their own for as long as the plugin lives. Nothing happens where there are
/// no logs (on the PC).
pub fn watch(player: Arc<Player>) {
    let watch = Arc::new(Mutex::new(Watch::default()));
    let station = Arc::new(Station(player));
    for (name, path) in [("sc-alice", MAIND_LOG), ("sc-alice-media", MEDIAD_LOG)] {
        let (watch, station) = (watch.clone(), station.clone());
        let spawned = thread::Builder::new().name(name.into()).spawn(move || {
            follow(Path::new(path), |line| {
                if let Some(event) = event(line) {
                    watch.lock().unwrap().on(event, Instant::now(), station.as_ref());
                }
            });
        });
        if let Err(e) = spawned {
            eprintln!("soundcloud: журнал Алисы {path} не читается: нет потока ({e})");
        }
    }
}

/// Calls `on_line` with every line added to the file at `path` from now on; survives the log being rotated
/// (renamed and started anew) or cut. Never returns.
pub fn follow(path: &Path, mut on_line: impl FnMut(&str)) {
    let path: PathBuf = path.to_owned();
    let mut open: Option<(BufReader<File>, u64)> = None;
    let mut first = true;
    let mut line = Vec::new();
    loop {
        if open.is_none() {
            match File::open(&path) {
                Ok(file) => {
                    let id = identity(&file);
                    let mut reader = BufReader::new(file);
                    // At the start only what comes next counts; a log started anew is read from its start.
                    if first {
                        let _ = reader.seek(SeekFrom::End(0));
                    }
                    first = false;
                    open = Some((reader, id));
                }
                Err(_) => {
                    first = false;
                    thread::sleep(RETRY);
                    continue;
                }
            }
        }
        let mut broken = false;
        if let Some((reader, _)) = open.as_mut() {
            loop {
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => break,
                    Ok(_) if line.ends_with(b"\n") => {
                        on_line(String::from_utf8_lossy(&line).trim_end());
                        line.clear();
                    }
                    // A line still being written: the rest comes with the next read.
                    Ok(_) => break,
                    Err(_) => {
                        broken = true;
                        break;
                    }
                }
            }
        }
        if broken {
            open = None;
            line.clear();
            continue;
        }
        let Some((reader, id)) = open.as_mut() else { continue };
        // Rotated: the path is another file now. Cut: the file is shorter than what was read.
        let rotated = std::fs::metadata(&path).ok().map(|m| meta_identity(&m)) != Some(*id);
        let cut = reader.stream_position().ok().zip(std::fs::metadata(&path).ok().map(|m| m.len())).is_some_and(|(pos, len)| len < pos);
        if rotated || cut {
            open = None;
            line.clear();
            continue;
        }
        thread::sleep(POLL);
    }
}

#[cfg(unix)]
fn meta_identity(m: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.ino()
}

#[cfg(not(unix))]
fn meta_identity(_: &std::fs::Metadata) -> u64 {
    0
}

fn identity(file: &File) -> u64 {
    file.metadata().map(|m| meta_identity(&m)).unwrap_or(0)
}

// --- Alice's local channel: the frame Jarvis's core sends her (YaJarvis core/src/alice.rs, MIT). Length u32 LE +
// protobuf: Remoting{7: "AliceCapability", 8: AliceCapabilityMethod{1: START_REQUEST, 2: VinsRequest{1: id, 2: event
// json, 4: is_silent, 18: TEXT_INPUT}}}, 253 = 210.

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn pb_int(field: u64, v: u64, out: &mut Vec<u8>) {
    varint(field << 3, out);
    varint(v, out);
}

fn pb_bytes(field: u64, v: &[u8], out: &mut Vec<u8>) {
    varint((field << 3) | 2, out);
    varint(v.len() as u64, out);
    out.extend_from_slice(v);
}

/// A text request to Alice, as if said to her; `silent`: she does it without answering aloud.
fn text_frame(text: &str, silent: bool) -> Vec<u8> {
    let event = serde_json::json!({"type": "text_input", "text": text}).to_string();
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut vins = Vec::new();
    pb_bytes(1, format!("{PLUGIN_VINS}{ns}").as_bytes(), &mut vins);
    pb_bytes(2, event.as_bytes(), &mut vins);
    pb_int(4, u64::from(silent), &mut vins);
    pb_int(18, 1, &mut vins);
    let mut method = Vec::new();
    pb_int(1, 0, &mut method);
    pb_bytes(2, &vins, &mut method);
    let mut remote = Vec::new();
    pb_bytes(7, b"AliceCapability", &mut remote);
    pb_bytes(8, &method, &mut remote);
    let mut envelope = Vec::new();
    pb_bytes(252, &remote, &mut envelope);
    pb_int(253, 210, &mut envelope);
    let mut out = (envelope.len() as u32).to_le_bytes().to_vec();
    out.extend(envelope);
    out
}

/// Hands Alice a text request over her local channel.
pub fn alice_text(text: &str, silent: bool) -> io::Result<()> {
    let addr: SocketAddr = ALICE_IPC.parse().map_err(io::Error::other)?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(&text_frame(text, silent))?;
    // Gives her a moment to read the frame before the connection closes, as the core does.
    thread::sleep(Duration::from_millis(150));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, sync::mpsc};

    // Lines from the speaker's logs, 02.12.
    const CALLED: &str = "[1597:1632] [2026-12-02 15:58:13.569] [sdk] [info] [alice_capability.cpp:604] onPhraseSpotted: алиса {\"version\": \"ru-RU\"}";
    const LISTENING: &str = "[1597:1632] [2026-12-02 15:58:13.571] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: LISTENING";
    const HEARD: &str = "[1597:1632] [2026-12-02 15:58:20.517] [sdk] [info] [alice_state_machine.cpp:416] onRequestStateChanged: LISTENING, recognizedPhrase='Музыку останови'";
    const BUSY: &str = "[1597:1632] [2026-12-02 15:58:20.533] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: BUSY, recognizedPhrase='Музыку останови'";
    const IDLE: &str = "[1597:1632] [2026-12-02 15:58:20.982] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: IDLE";
    const RESUMED: &str = "[1772:8788] [2026-12-02 16:21:24.388] [media] [info] [gstreamer_audio_player2.cpp:2104] [audio stream=105055028 mark=wT86Gg] Notification: Resumed";
    const PAUSED: &str = "[1772:8788] [2026-12-02 16:21:27.353] [media] [info] [gstreamer_audio_player2.cpp:2114] [audio stream=105055028 mark=wT86Gg] Notification: Paused";

    #[test]
    fn lines_of_alices_logs() {
        assert_eq!(event(CALLED), Some(Event::Called));
        assert_eq!(event(LISTENING), None);
        assert_eq!(event(HEARD), Some(Event::Heard("Музыку останови".into())));
        assert_eq!(event(BUSY), Some(Event::Heard("Музыку останови".into())));
        assert_eq!(event(IDLE), Some(Event::Idle));
        assert_eq!(event(RESUMED), Some(Event::AliceMusic));
        assert_eq!(event(PAUSED), None);
        assert_eq!(event("[x] [audio stream=tts-5 mark=a] Notification: Start"), None, "not her music");
        assert_eq!(event("[x] [media] event=track_start, payload={\"id\":\"1:2\"}"), Some(Event::AliceMusic));
        assert_eq!(event("[x] [sdk] Toggle play/pause"), Some(Event::Button));
        assert_eq!(event("[x] onAliceStateChanged: BUSY, recognizedPhrase=''"), None);
    }

    /// A speaker for the tests: what the plugin's music is, and what was done.
    #[derive(Default)]
    struct Fake {
        ours: RefCell<Option<bool>>,
        follows: bool,
        done: RefCell<Vec<String>>,
    }

    impl Speaker for Fake {
        fn ours(&self) -> Option<bool> {
            *self.ours.borrow()
        }
        fn core_follows(&self) -> bool {
            self.follows
        }
        fn duck(&self, on: bool) {
            self.done.borrow_mut().push(if on { "down" } else { "up" }.into());
        }
        fn control(&self, voice: &Voice) -> bool {
            let mut ours = self.ours.borrow_mut();
            match voice {
                Voice::Stop => *ours = None,
                Voice::Pause => *ours = ours.map(|_| false),
                Voice::Resume => *ours = ours.map(|_| true),
                _ => {}
            }
            self.done.borrow_mut().push(format!("{voice:?}"));
            true
        }
        fn pause_alice(&self) {
            self.done.borrow_mut().push("pause Alice".into());
        }
        fn hold_core_pause(&self) {
            self.done.borrow_mut().push("hold".into());
        }
        fn note_button(&self) {}
    }

    fn playing() -> Fake {
        Fake { ours: RefCell::new(Some(true)), ..Fake::default() }
    }

    fn feed(w: &mut Watch, s: &Fake, at: Instant, lines: &[&str]) {
        for line in lines {
            if let Some(e) = event(line) {
                w.on(e, at, s);
            }
        }
    }

    fn done(s: &Fake) -> Vec<String> {
        s.done.borrow_mut().drain(..).collect()
    }

    #[test]
    fn a_turn_of_alice() {
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        feed(&mut w, &s, t, &[CALLED, LISTENING, HEARD, BUSY, IDLE]);
        assert_eq!(done(&s), ["down", "Pause", "up"], "down while she listens, the phrase acted on once, up after; «стоп» pauses");
        // Something else asked of her: down and up, nothing else.
        let s = playing();
        w.on(Event::Called, t, &s);
        w.on(Event::Heard("Какая погода".into()), t, &s);
        w.on(Event::Idle, t, &s);
        assert_eq!(done(&s), ["down", "up"]);
        // A text Jarvis handed her (no name before it) is not a request of the owner's.
        w.on(Event::Heard("Стоп".into()), t, &s);
        assert!(done(&s).is_empty());
    }

    #[test]
    fn the_button_works_on_ours_and_puts_alices_back_on_pause() {
        // Heard on the speaker 02.12: the button paused ours and resumed hers, and the other way round.
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        w.on(Event::Button, t, &s);
        w.on(Event::AliceMusic, t + Duration::from_millis(400), &s);
        assert_eq!(done(&s), ["Pause", "pause Alice"]);
        assert_eq!(s.ours(), Some(false));
        w.on(Event::Button, t + Duration::from_secs(10), &s);
        w.on(Event::AliceMusic, t + Duration::from_secs(10) + Duration::from_millis(400), &s);
        assert_eq!(done(&s), ["Resume", "pause Alice"]);
        assert_eq!(s.ours(), Some(true));
    }

    #[test]
    fn resume_to_alice_means_ours_when_ours_was_last() {
        // Heard on the speaker 02.12: «Алиса, продолжи» resumed ours, then hers, which paused ours again.
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        w.on(Event::Button, t, &s); // ours paused by the owner
        done(&s);
        w.on(Event::Called, t + Duration::from_secs(20), &s);
        w.on(Event::Heard("Продолжи".into()), t + Duration::from_secs(21), &s);
        w.on(Event::AliceMusic, t + Duration::from_secs(22), &s);
        w.on(Event::Idle, t + Duration::from_secs(22), &s);
        assert_eq!(done(&s), ["down", "Resume", "hold", "pause Alice", "up"]);
        assert_eq!(s.ours(), Some(true));
    }

    #[test]
    fn when_alice_played_last_her_music_is_hers() {
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        // «Алиса, включи музыку»: hers starts, ours pauses.
        w.on(Event::AliceMusic, t, &s);
        assert_eq!(done(&s), ["Pause"]);
        // The button and «продолжи» now are hers: ours stays paused.
        w.on(Event::Button, t + Duration::from_secs(30), &s);
        w.on(Event::Called, t + Duration::from_secs(40), &s);
        w.on(Event::Heard("продолжи".into()), t + Duration::from_secs(41), &s);
        assert_eq!(done(&s), ["down"]);
        assert_eq!(s.ours(), Some(false));
        // «Саундклауд …» / a request that moves ours makes ours the last again.
        w.on(Event::Heard("дальше".into()), t + Duration::from_secs(42), &s);
        assert!(done(&s).is_empty(), "one phrase per turn");
    }

    // «Алиса, пауза», then «Алиса, продолжи», 02.12 16:36: the second came to her only as Jarvis's text (its own
    // recognizer heard «продолжи», the core handed it to her player), and her track came back instead of ours.
    const CALLED_2: &str = "[1597:1632] [2026-12-02 16:36:12.606] [sdk] [info] [alice_capability.cpp:604] onPhraseSpotted: алиса {\"version\": \"ru-RU\"}";
    const LOCAL_PAUSE: &str = "[1597:1619] [2026-12-02 16:36:13.669] [info] [local_recognizer.cpp:197] LocalRecognizedPhrase: [пауза]";
    const FRAME_PAUSE: &str = "[1597:1619] [2026-12-02 16:36:13.670] [info] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.pause]";
    const HEARD_PAUSE: &str = "[1597:1632] [2026-12-02 16:36:14.048] [sdk] [info] [alice_state_machine.cpp:416] onRequestStateChanged: LISTENING, recognizedPhrase='Пауза'";
    const IDLE_2: &str = "[1597:1632] [2026-12-02 16:36:14.260] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: IDLE";
    const CALLED_3: &str = "[1597:1632] [2026-12-02 16:36:16.063] [sdk] [info] [alice_capability.cpp:604] onPhraseSpotted: алиса {\"version\": \"ru-RU\"}";
    const ADDED_TEXT: &str = "[1597:1632] [2026-12-02 16:36:17.319] [sdk] [info] [directive_sequencer.cpp:663] addDirectives  [(xxd47862f7)alice_request.TEXT_INPUT] DIALOG_CHANNEL=[(xx7082d14f)listen.VOICE_INPUT]";
    const JARVIS_TEXT: &str = "[1597:1632] [2026-12-02 16:36:17.333] [sdk] [info] [directive_sequencer.cpp:758] routeDirective (xxd47862f7)alice_request.TEXT_INPUT via AliceCapability, vins=jarvis-1796229377317648425";
    const FRAME_CONTINUE: &str = "[1597:1615] [2026-12-02 16:36:17.341] [info] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.continue]";
    const TEXT_DONE: &str = "[1597:1632] [2026-12-02 16:36:18.075] [sdk] [info] [directive_sequencer.cpp:663] onHandleDirectiveCompleted (xxd47862f7)alice_request.TEXT_INPUT,vins=jarvis-1796229377317648425 [(xx237cefd3)alice_response]";
    const TRACK_START: &str = "[1597:1632] [2026-12-02 16:36:18.090] [media] [info] [media_stats.cpp:190] event=track_start, payload={\"codec\":\"AacMp4\",\"id\":\"105055028\"}";
    const IDLE_3: &str = "[1597:1632] [2026-12-02 16:36:18.094] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: IDLE";
    // The plugin's own silent «пауза» to her, 16:35:56.
    const OUR_TEXT: &str = "[1597:1632] [2026-12-02 16:35:56.776] [sdk] [info] [directive_sequencer.cpp:758] routeDirective (xxe6b6f23b)alice_request.TEXT_INPUT via AliceCapability, vins=soundcloud-1796229356774568329";

    #[test]
    fn her_fast_commands_and_who_handed_her_the_text() {
        assert_eq!(event(FRAME_PAUSE), Some(Event::Command(Some(Voice::Pause))));
        assert_eq!(event(FRAME_CONTINUE), Some(Event::Command(Some(Voice::Resume))));
        assert_eq!(event("[x] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.next_track]"), Some(Event::Command(Some(Voice::Next))));
        assert_eq!(event("[x] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.previous_track]"), Some(Event::Command(Some(Voice::Previous))));
        assert_eq!(event("[x] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.sound.louder]"), Some(Event::Command(None)));
        assert_eq!(event(LOCAL_PAUSE), None);
        assert_eq!(event(JARVIS_TEXT), Some(Event::Text(Sender::Jarvis)));
        assert_eq!(event(OUR_TEXT), Some(Event::Text(Sender::Plugin)));
        assert_eq!(event("[x] routeDirective (xx1)alice_request.TEXT_INPUT via AliceCapability, vins=2e9c8ce7-c4a0"), Some(Event::Text(Sender::Other)));
        assert_eq!(event(ADDED_TEXT), None);
        assert_eq!(event(TEXT_DONE), None, "the end of a text is not a new one");
        assert_eq!(event(TRACK_START), Some(Event::AliceMusic));
        assert!(text_frame("пауза", true).windows(PLUGIN_VINS.len()).any(|w| w == PLUGIN_VINS.as_bytes()), "the plugin's texts are known by their id");
    }

    #[test]
    fn continue_handed_to_her_by_jarvis_resumes_ours() {
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        // «Алиса, пауза»: her fast command and then the phrase; done once.
        feed(&mut w, &s, t, &[CALLED_2, LOCAL_PAUSE, FRAME_PAUSE, HEARD_PAUSE, IDLE_2]);
        assert_eq!(done(&s), ["down", "Pause", "up"]);
        // «Алиса, продолжи», taken over by Jarvis's text: ours plays, hers is put back on pause.
        let later = t + Duration::from_secs(4);
        feed(&mut w, &s, later, &[CALLED_3, ADDED_TEXT, JARVIS_TEXT, FRAME_CONTINUE, TEXT_DONE, TRACK_START, IDLE_3]);
        assert_eq!(done(&s), ["down", "Resume", "hold", "pause Alice", "up"]);
        assert_eq!(s.ours(), Some(true));
    }

    #[test]
    fn continue_from_jarvis_without_her_name() {
        // Jarvis's recognizer hears «продолжи» on its own (no wake word): the same text to her, no turn of hers.
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        w.on(Event::Button, t, &s);
        done(&s);
        feed(&mut w, &s, t + Duration::from_secs(30), &[JARVIS_TEXT, FRAME_CONTINUE, TRACK_START]);
        assert_eq!(done(&s), ["Resume", "hold", "pause Alice"]);
    }

    #[test]
    fn the_plugins_own_pause_to_her_is_not_a_request() {
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        feed(&mut w, &s, t, &[OUR_TEXT, FRAME_PAUSE]);
        assert!(done(&s).is_empty());
        assert_eq!(s.ours(), Some(true));
        // Someone else's text (the Yandex app) is not the owner's request to the plugin either.
        feed(&mut w, &s, t, &["[x] routeDirective (xx1)alice_request.TEXT_INPUT via AliceCapability, vins=2e9c8ce7", FRAME_PAUSE]);
        assert!(done(&s).is_empty());
        // Her command spotter without her name (her music): not ours.
        feed(&mut w, &s, t, &[FRAME_PAUSE]);
        assert!(done(&s).is_empty());
        // A text whose fast command never came is forgotten: her voice later is hers again.
        feed(&mut w, &s, t, &[OUR_TEXT]);
        feed(&mut w, &s, t + Duration::from_secs(10), &[CALLED_2, FRAME_PAUSE]);
        assert_eq!(done(&s), ["down", "Pause"]);
    }

    #[test]
    fn when_alice_played_last_jarvis_continue_is_hers() {
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        w.on(Event::AliceMusic, t, &s); // «Алиса, включи музыку»: ours pauses
        done(&s);
        feed(&mut w, &s, t + Duration::from_secs(60), &[JARVIS_TEXT, FRAME_CONTINUE, TRACK_START]);
        assert!(done(&s).is_empty(), "her music resumes, ours stays paused");
        assert_eq!(s.ours(), Some(false));
        // Once ours plays again (resumed any way), it is the last one.
        *s.ours.borrow_mut() = Some(true);
        w.on(Event::Button, t + Duration::from_secs(90), &s);
        w.on(Event::Button, t + Duration::from_secs(95), &s);
        assert_eq!(done(&s), ["Pause", "Resume"]);
    }

    #[test]
    fn next_heard_by_both_skips_once() {
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        w.on(Event::Called, t, &s);
        w.on(Event::Heard("дальше".into()), t + Duration::from_secs(1), &s);
        feed(&mut w, &s, t + Duration::from_secs(2), &[JARVIS_TEXT, "[x] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.next_track]"]);
        assert_eq!(done(&s), ["down", "Next", "hold"]);
    }

    #[test]
    fn jarvis_texts_are_the_cores_when_it_follows_ours() {
        // The core pauses her music itself when the plugin's starts (it has just asked the plugin's state).
        let (mut w, t) = (Watch::default(), Instant::now());
        let s = Fake { follows: true, ..playing() };
        feed(&mut w, &s, t, &[JARVIS_TEXT, FRAME_PAUSE]);
        assert!(done(&s).is_empty());
        assert_eq!(s.ours(), Some(true));
    }

    #[test]
    fn stop_then_continue_to_alice_brings_ours_back() {
        // Heard on the speaker 02.12 18:13: «Алиса, стоп» stopped ours, and «Алиса, продолжай» resumed her track.
        const STOP: &str = "[1597:1632] [2026-12-02 18:13:15.664] [sdk] [info] [alice_state_machine.cpp:416] onRequestStateChanged: LISTENING, recognizedPhrase='Стоп'";
        const CONTINUE: &str = "[1597:1632] [2026-12-02 18:13:19.209] [sdk] [info] [alice_state_machine.cpp:416] onRequestStateChanged: LISTENING, recognizedPhrase='Продолжай'";
        const HER_TRACK: &str = "[1597:1632] [2026-12-02 18:13:19.973] [media] [info] [media_stats.cpp:190] event=track_start, payload={\"codec\":\"HeAacMp4\"}";
        let (mut w, s, t) = (Watch::default(), playing(), Instant::now());
        feed(&mut w, &s, t, &[CALLED, STOP, IDLE]);
        assert_eq!(s.ours(), Some(false), "paused, not stopped");
        feed(&mut w, &s, t + Duration::from_secs(4), &[CALLED, CONTINUE, HER_TRACK, IDLE]);
        assert_eq!(done(&s), ["down", "Pause", "up", "down", "Resume", "hold", "pause Alice", "up"]);
        assert_eq!(s.ours(), Some(true));
    }

    #[test]
    fn continue_to_alice_when_the_core_follows_ours() {
        // YaJarvis 0.10.29, 03.12: «Алиса, продолжи» resumed ours and her player resumed her track; the core took that
        // for her music being asked for and paused ours. The core's pause is held, hers is paused here.
        let (mut w, t) = (Watch::default(), Instant::now());
        let s = Fake { follows: true, ..playing() };
        *s.ours.borrow_mut() = Some(false);
        w.on(Event::Called, t, &s);
        w.on(Event::Heard("Продолжи".into()), t + Duration::from_secs(1), &s);
        w.on(Event::AliceMusic, t + Duration::from_secs(2), &s);
        w.on(Event::Idle, t + Duration::from_secs(2), &s);
        assert_eq!(done(&s), ["down", "Resume", "hold", "pause Alice", "up"]);
        // Her music started on its own («Алиса, включи музыку»): the core's business.
        w.on(Event::AliceMusic, t + Duration::from_secs(30), &s);
        assert!(done(&s).is_empty());
    }

    #[test]
    fn the_button_is_the_plugins_also_when_the_core_follows() {
        // YaJarvis 0.10.29 on the speaker 03.12: the core handled one press twice and lost track of whose music
        // played. The plugin toggles its music on each press itself and puts Alice's track back on pause.
        let (mut w, t) = (Watch::default(), Instant::now());
        let s = Fake { follows: true, ..playing() };
        w.on(Event::Button, t, &s);
        w.on(Event::AliceMusic, t + Duration::from_millis(600), &s);
        assert_eq!(done(&s), ["Pause", "pause Alice"]);
        w.on(Event::Button, t + Duration::from_secs(3), &s);
        w.on(Event::AliceMusic, t + Duration::from_secs(3) + Duration::from_millis(600), &s);
        assert_eq!(done(&s), ["Resume", "pause Alice"]);
        // Alice's music started on its own, long after: the core's business.
        w.on(Event::AliceMusic, t + Duration::from_secs(60), &s);
        assert!(done(&s).is_empty());
    }

    #[test]
    fn nothing_of_ours_on_nothing_to_do() {
        let (mut w, t) = (Watch::default(), Instant::now());
        let s = Fake::default();
        w.on(Event::Button, t, &s);
        w.on(Event::AliceMusic, t, &s);
        feed(&mut w, &s, t, &[CALLED, HEARD, IDLE]);
        assert_eq!(done(&s), ["down", "up"]);
    }

    #[test]
    fn the_frame_alice_reads() {
        let frame = text_frame("пауза", true);
        let len = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(len, frame.len() - 4, "length prefix");
        let body = &frame[4..];
        let has = |needle: &[u8]| body.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"AliceCapability") && has("\"text\":\"пауза\"".as_bytes()) && has(b"text_input"));
        assert_eq!(&body[body.len() - 4..], &[0xe8, 0x0f, 0xd2, 0x01], "field 253 = 210 at the end");
    }

    #[test]
    fn follows_a_log_that_grows_and_is_rotated() {
        let dir = std::env::temp_dir().join(format!("sc-alice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("maind.log");
        std::fs::write(&path, "old line\n").unwrap();
        let (tx, rx) = mpsc::channel::<String>();
        let watched = path.clone();
        thread::spawn(move || follow(&watched, |l| tx.send(l.to_owned()).unwrap()));
        thread::sleep(Duration::from_millis(400));
        let append = |text: &str| {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(text.as_bytes()).unwrap();
        };
        append("first\nsecond ha");
        thread::sleep(Duration::from_millis(400));
        append("lf\n");
        // Rotated: the old file is renamed, a new one starts.
        thread::sleep(Duration::from_millis(400));
        std::fs::rename(&path, dir.join("maind.log.1")).unwrap();
        std::fs::write(&path, "after rotation\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got = Vec::new();
        while got.len() < 3 && Instant::now() < deadline {
            if let Ok(l) = rx.recv_timeout(Duration::from_millis(200)) {
                got.push(l);
            }
        }
        assert_eq!(got, ["first", "second half", "after rotation"], "old lines are skipped, a split line comes whole");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
