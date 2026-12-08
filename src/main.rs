//! SoundCloud for YaJarvis as a Rust package: the speaker plays SoundCloud itself, without soundya.
//!
//! The core talks to the plugin over stdin / stdout in framed JSON, one call at a time (see `docs/NATIVE-PLUGINS.md`
//! and `docs/PLUGINS.md` 5.6b of YaJarvis). stdout belongs to the protocol: diagnostics go to stderr only (they land
//! in Jarvis's log). A call that runs over its time gets the plugin killed, and while a call is on the core sends
//! nothing else: anything slow (the stream) runs on its own threads.
//!
//! Two ways in: the core's music player (`music`, `volume`: the model's `play_music`, «пауза», the button, the web
//! player; see `provider`) and the plugin's own quick phrases (`command`: «саундклауд тбили», «саундклауд пауза»).
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use jarvis_plugin_sdk::{Map, Plugin, Response, Value, process};
use soundcloud_plugin::{
    alice, buffer,
    core_volume::{self, CoreVolume},
    counter,
    audio::{AplaySink, Flags, Sink},
    earcon::{self, Earcon},
    player::{MakeSink, Notify, Player, Ticket},
    provider::{self, Found},
    sc::{self, Client},
    voice::{self, Memory, Voice},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// A fast command has 2 s, counted by the core from when it was queued and ending the plugin when it runs out: the
/// answer is given within this, and a search that is not done yet goes on in the background and starts the music when
/// it is.
const COMMAND_SEARCH_WAIT: Duration = Duration::from_millis(1100);
/// The core's requests to play (`provider::searches`) are answered within this; a slower search goes on after the
/// answer. The core serves the plugin's calls one at a time: meanwhile its «стоп» and the state it asks for wait.
const CALL_WAIT: Duration = Duration::from_millis(1500);
/// Values of the proxy setting that mean «no proxy»: the panel keeps a password field when it is left empty.
const NO_PROXY: &[&str] = &["нет", "-", "без прокси", "direct", "none", "off"];
/// The queue is kept in the plugin's own folder (the core starts it in `plugins/soundcloud/data`, which an update of
/// the plugin leaves as it is), next to the client_id.
const KEPT_QUEUE: &str = "queue.json";
/// Is there while the panel's «Радио» is off, in the same folder.
const RADIO_OFF: &str = "radio-off";
/// A queue kept this recently (a stop, an update of the plugin) makes a bare «продолжи» the plugin's.
const KEPT_RECENT: Duration = Duration::from_secs(10 * 60);

/// A yes / no setting: the panel sends a boolean, an older one or a hand-made settings file may have text.
fn flag(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(on)) => *on,
        Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "да" | "true" | "1" | "вкл" => true,
            "нет" | "false" | "0" | "выкл" => false,
            _ => default,
        },
        _ => default,
    }
}

fn proxy_of(settings: &Map<String, Value>) -> String {
    let proxy = settings.get("proxy").and_then(Value::as_str).unwrap_or("").trim();
    if NO_PROXY.contains(&proxy.to_lowercase().as_str()) { String::new() } else { proxy.to_owned() }
}

struct SoundCloud {
    player: Arc<Player>,
    info: Value,
    events: AtomicU64,
    last_event: Mutex<String>,
    proxy_set: Mutex<bool>,
    /// When the plugin was last used and asked what to play: phrases without the service's name depend on it.
    memory: Mutex<Memory>,
    /// «Подробный журнал»: every phrase the core hands over and every dialog event go to the log, not only the
    /// phrases the plugin takes. Off by default: the log is attached to bug reports, and what is said to Jarvis
    /// about other things is none of the plugin's business.
    verbose: AtomicBool,
    /// «Счётчик установок» (see `counter`): on unless turned off in the panel.
    counting: Arc<AtomicBool>,
    /// What the core's `volume` numbers mean (see `core_volume`).
    core_volume: Mutex<CoreVolume>,
}

impl SoundCloud {
    fn new(settings: &Map<String, Value>, info: Value) -> Self {
        let proxy = proxy_of(settings);
        let client = Client::new(Some(PathBuf::from("client_id.txt")), &proxy);
        let make_sink: MakeSink = Arc::new(|rate: u32, channels: usize, flags: Arc<Flags>| -> std::io::Result<Box<dyn Sink>> {
            Ok(Box::new(AplaySink::open(rate, channels, flags)?))
        });
        let notify: Notify = Arc::new(earcon::play);
        let player = Player::new(client, make_sink, notify);
        // «Продолжи» goes on where the music was, also after an update of the plugin or a reboot.
        player.keep_in(PathBuf::from(KEPT_QUEUE));
        player.radio_in(PathBuf::from(RADIO_OFF));
        // Alice hears through the music when «Джарвис» does not: her requests and the pause button reach the music.
        alice::watch(player.clone());
        let this = Self {
            player,
            info,
            events: AtomicU64::new(0),
            last_event: Mutex::new(String::new()),
            proxy_set: Mutex::new(!proxy.is_empty()),
            memory: Mutex::new(Memory::default()),
            verbose: AtomicBool::new(false),
            counting: Arc::new(AtomicBool::new(true)),
            core_volume: Mutex::new(CoreVolume::default()),
        };
        this.apply(settings, false);
        // The core starts the plugin in its own folder: on the speaker that is `counter::SPEAKER_DIR`.
        counter::start(std::env::current_dir().ok(), VERSION, this.counting.clone());
        this
    }

    /// Settings from the panel: the proxy, «оригиналы первыми», the profile, the plugin's own volume, «подробный
    /// журнал» and «счётчик установок».
    fn apply(&self, settings: &Map<String, Value>, proxy_too: bool) {
        if proxy_too {
            let proxy = proxy_of(settings);
            match self.player.client().set_proxy(&proxy) {
                Ok(()) => *self.proxy_set.lock().unwrap() = !proxy.is_empty(),
                Err(e) => eprintln!("soundcloud: прокси не принят: {e}"),
            }
        }
        let originals = settings.get("originals").and_then(Value::as_str).is_none_or(|v| v != "нет");
        self.player.client().set_originals(originals);
        if let Some(profile) = settings.get("profile").and_then(Value::as_str) {
            self.player.client().set_profile(profile);
        }
        let volume = settings.get("volume").and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))).unwrap_or(100);
        self.player.set_volume(volume.clamp(5, 100) as u32);
        self.verbose.store(flag(settings.get("verbose_log"), false), Ordering::Release);
        self.counting.store(flag(settings.get("stats"), true), Ordering::Release);
        // The client_id and the likes are fetched now, not by the first request: after a start or new settings.
        let client = self.player.client().clone();
        if let Err(e) = std::thread::Builder::new().name("sc-warm-up".into()).spawn(move || client.warm_up()) {
            eprintln!("soundcloud: нет потока для подготовки: {e}");
        }
    }

    fn status_text(&self) -> String {
        let model = self.info["model"].as_str().unwrap_or("неизвестна");
        format!(
            "Версия {VERSION}, модель колонки {model}. Событий разговора получено {}, последнее: {}. Прокси {}. {}",
            self.events.load(Ordering::Relaxed),
            self.last_event.lock().unwrap().as_str(),
            if *self.proxy_set.lock().unwrap() { "задан" } else { "не задан" },
            playing_text(&self.player),
        )
    }

    fn event(&self, payload: &Value) {
        let kind = payload["type"].as_str().unwrap_or("?");
        if self.verbose.load(Ordering::Acquire) {
            eprintln!("soundcloud: событие {payload}");
        }
        self.events.fetch_add(1, Ordering::Relaxed);
        *self.last_event.lock().unwrap() = kind.to_owned();
        match kind {
            // The music goes down while Jarvis listens, thinks and speaks, and the download waits (its voice
            // comes over Wi-Fi in small packets and a burst of music breaks it).
            "dialog.listening" | "dialog.thinking" | "dialog.speaking_start" => {
                self.player.duck(true);
                buffer::quiet(true);
            }
            "dialog.ended" => {
                self.player.duck(false);
                buffer::quiet(false);
            }
            _ => {}
        }
    }

    /// A phrase the core handed over (it has 2 s): `None` when it is not about SoundCloud.
    async fn command(&self, phrase: String) -> Result<Value, String> {
        let mut ctx = self.memory.lock().unwrap().context(self.player.busy());
        ctx.likes = self.player.client().has_profile();
        ctx.kept = self.player.kept().is_some_and(|k| k.age() < KEPT_RECENT);
        let parsed = voice::parse(&phrase, ctx);
        // The phrases the plugin takes; with «Подробный журнал» every phrase, taken or not: whether a phrase reached
        // the plugin at all is the first question when it fails.
        if parsed.is_some() || self.verbose.load(Ordering::Acquire) {
            eprintln!(
                "soundcloud: фраза «{phrase}» (играет: {}, недавно: {}, ждёт название: {}, очередь сохранена: {}) → {}",
                ctx.playing,
                ctx.recent,
                ctx.awaiting,
                ctx.kept,
                parsed.as_ref().map_or_else(|| "не моя".to_owned(), |v| format!("{v:?}"))
            );
        }
        let Some(voice) = parsed else { return Ok(Value::Null) };
        let text = match voice {
            Voice::SelfTest => {
                // The plugin is the one in use: a bare «включи X» right after this is SoundCloud too.
                self.memory.lock().unwrap().used();
                format!("Rust-плагин SoundCloud на связи. {}", self.status_text())
            }
            Voice::PlayWhat if !self.player.resume() => {
                // The next short phrase is the answer to this question, with or without «включи».
                self.memory.lock().unwrap().asked();
                "Что включить в SoundCloud?".to_owned()
            }
            Voice::PlayWhat => {
                self.memory.lock().unwrap().used();
                "Продолжаю.".to_owned()
            }
            Voice::Play { query, kind } => {
                self.memory.lock().unwrap().used();
                let slow = format!("Ищу в SoundCloud: {query}.");
                // Answered here, and the core closes the conversation. Handing the phrase on to the model (0.0.9) kept
                // the conversation and the ducking open for half a minute, and the model called `play_music` in one try
                // of three. When it does in time, the plugin takes the running session over (`provider`).
                search_and_play(self.player.clone(), query, kind.to_owned(), COMMAND_SEARCH_WAIT, &slow).await
            }
            Voice::Related => {
                self.memory.lock().unwrap().used();
                related(self.player.clone()).await
            }
            Voice::PlayLiked { shuffle } => {
                self.memory.lock().unwrap().used();
                let kind = if shuffle { "liked_shuffle" } else { "liked" };
                search_and_play(self.player.clone(), "моё любимое".to_owned(), kind.to_owned(), COMMAND_SEARCH_WAIT, "Включаю ваше любимое.").await
            }
            Voice::PlayFresh => {
                self.memory.lock().unwrap().used();
                search_and_play(self.player.clone(), "новинки подписок".to_owned(), "fresh".to_owned(), COMMAND_SEARCH_WAIT, "Собираю новинки ваших подписок.").await
            }
            // Nothing on to go on with: the queue kept at a stop or by the last run.
            Voice::Resume if !self.player.busy() => {
                self.memory.lock().unwrap().used();
                restore(self.player.clone()).await
            }
            other => {
                self.memory.lock().unwrap().used();
                control(&self.player, &other)
            }
        };
        // With the music's state in the answer the core (0.10.29+) follows it at once, as after its own `play`: the
        // web player's card, «пауза» without «Джарвис», the button, the ducking. Older cores read only the answer.
        let state = provider::remote(&self.player);
        if state["active"] == true || state["playing"] == true {
            return Ok(serde_json::json!({"handled": true, "answer": text, "state": state}));
        }
        Ok(Value::String(text))
    }

    /// A call of the core's music player (`docs/PLUGINS.md` 5.6b), on the blocking pool. A request to play whose
    /// search takes longer than `CALL_WAIT` is answered with what was asked for, and the music starts when the search
    /// is done; a search that then finds nothing, or fails, says so with a sound.
    async fn music(&self, params: Value) -> Result<Value, String> {
        let op = params["op"].as_str().unwrap_or("").to_owned();
        let args = params["args"].clone();
        if !matches!(op.as_str(), "state" | "snapshot") {
            eprintln!("soundcloud: ядро: music {op} {args}");
            self.memory.lock().unwrap().used();
        }
        let broke = |_| "сбой плагина".to_owned();
        let player = self.player.clone();
        if !provider::searches(&op) {
            return tokio::task::spawn_blocking(move || provider::handle(&player, &op, &args)).await.map_err(broke)?;
        }
        let state = Arc::new(AtomicU8::new(WAITING));
        let (job_state, job_op, job_args) = (state.clone(), op.clone(), args.clone());
        let mut job = tokio::task::spawn_blocking(move || {
            let result = provider::handle(&player, &job_op, &job_args);
            if job_state.swap(DONE, Ordering::AcqRel) == ANSWERED {
                match &result {
                    Ok(_) => eprintln!("soundcloud: ядро: {job_op} — найдено после ответа"),
                    Err(why) => {
                        eprintln!("soundcloud: ядро: {job_op} после ответа не удалось: {why}");
                        if let Some(sound) = provider::late_sound(why) {
                            player.notify(sound);
                        }
                    }
                }
            }
            result
        });
        match tokio::time::timeout(CALL_WAIT, &mut job).await {
            Ok(result) => result.map_err(broke)?,
            // The search may have finished in this very moment: then its own answer is given.
            Err(_) if state.compare_exchange(WAITING, ANSWERED, Ordering::AcqRel, Ordering::Acquire).is_ok() => {
                eprintln!("soundcloud: ядро: {op} ещё ищется, отвечаю сразу");
                Ok(provider::early(&self.player, &op, &args))
            }
            Err(_) => job.await.map_err(broke)?,
        }
    }

    /// The core's `volume`: the level of the music («Громкость музыки», YaJarvis 0.10.35+) and the ducking while
    /// Jarvis talks, in one number (see `core_volume`).
    fn volume(&self, params: &Value) {
        let v = params["v"].as_f64().unwrap_or(core_volume::FULL);
        let heard = self.core_volume.lock().unwrap().hear(v);
        if self.player.set_core_level(heard.level) {
            eprintln!("soundcloud: громкость музыки от ядра: {}%", (heard.level + 5) / 10);
        }
        self.player.duck(heard.duck);
    }
}

fn clock(ms: u64) -> String {
    format!("{}:{:02}", ms / 60_000, ms / 1000 % 60)
}

fn playing_text(player: &Player) -> String {
    match player.status() {
        Some(s) if s.running => {
            let state = if s.paused { "На паузе" } else { "Играет" };
            format!("{state}: {} ({} из {}), трек {} из {}.", s.name, clock(s.position_ms), clock(s.duration_ms), s.index + 1, s.total)
        }
        // The reason is in the log: in words it would be addresses and English.
        Some(s) if s.error.is_some() => "Не играет: треки не открылись.".to_owned(),
        Some(_) => "Очередь закончилась.".to_owned(),
        None => "Ничего не играет.".to_owned(),
    }
}

/// Why a request to play did not start anything.
enum Fail {
    Nothing,
    /// What went wrong, in words for the speaker (the details are in the log).
    Error(String),
    /// A newer request or a stop came while the search was on its way.
    Superseded,
}

/// The state of a call that waits for its search: still waiting, answered «Ищу…» already, search done.
const WAITING: u8 = 0;
const ANSWERED: u8 = 1;
const DONE: u8 = 2;

/// Searches and starts the music (on the thread of the search). The name of the first track.
fn find_and_start(player: &Arc<Player>, ticket: &Ticket, query: &str, kind: &str) -> Result<String, Fail> {
    let began = Instant::now();
    let found = provider::find(player.client(), query, kind);
    match &found {
        Ok(f) => eprintln!("soundcloud: поиск «{query}» ({kind}): {} треков за {} мс", f.tracks.len(), began.elapsed().as_millis()),
        Err(e) => eprintln!("soundcloud: поиск «{query}» ({kind}) не удался: {e}"),
    }
    let Found { tracks, radio } = found.map_err(|e| Fail::Error(sc::spoken(e.as_ref())))?;
    let Some(first) = tracks.first() else { return Err(Fail::Nothing) };
    let name = first.name();
    player.start(tracks, ticket, radio).ok_or(Fail::Superseded)?;
    // The model hears the phrase too and may ask the core for the same a moment later: that takes this over.
    player.note_quick(query);
    Ok(name)
}

/// What is said of how a request for `query` ended.
fn said(result: Result<Result<String, Fail>, tokio::task::JoinError>, query: &str) -> String {
    match result {
        // «Включаю», not «включил»: the first sound is still on its way, and what goes wrong from here on is said
        // by a sound. Short: in the live mode the model hears the phrase too and names the track itself.
        Ok(Ok(_)) => "Включаю.".to_owned(),
        // The words searched for are said back: a name misheard over the music is heard as such.
        Ok(Err(Fail::Nothing)) => format!("В SoundCloud не нашёл «{query}»."),
        Ok(Err(Fail::Error(why))) => format!("В SoundCloud не получилось: {why}."),
        Ok(Err(Fail::Superseded)) => "Отменено: пришёл другой запрос.".to_owned(),
        Err(_) => "В SoundCloud не получилось: что-то сломалось.".to_owned(),
    }
}

/// Finds and plays in a thread of its own, so a slow search still starts the music when it is done, after the call
/// has been answered. `slow` is what is answered if the search takes longer than `wait`; a search that then finds
/// nothing, or fails, says so with a sound, because the call that could carry the words is over.
async fn search_and_play(player: Arc<Player>, query: String, kind: String, wait: Duration, slow: &str) -> String {
    // Numbered here, in the order the requests came, not when the thread gets to work.
    let ticket = player.begin();
    let asked = query.clone();
    let state = Arc::new(AtomicU8::new(WAITING));
    let (job_state, job_player) = (state.clone(), player.clone());
    let mut job = tokio::task::spawn_blocking(move || {
        let result = find_and_start(&job_player, &ticket, &query, &kind);
        if job_state.swap(DONE, Ordering::AcqRel) == ANSWERED {
            match &result {
                Err(Fail::Nothing) => job_player.notify(Earcon::NotFound),
                Err(Fail::Error(_)) => job_player.notify(Earcon::Error),
                _ => {}
            }
        }
        result
    });
    match tokio::time::timeout(wait, &mut job).await {
        Ok(result) => said(result, &asked),
        // The search may have finished in this very moment: then its result is there to be said.
        Err(_) if state.compare_exchange(WAITING, ANSWERED, Ordering::AcqRel, Ordering::Acquire).is_ok() => slow.to_owned(),
        Err(_) => said(job.await, &asked),
    }
}

const NOTHING_PLAYS: &str = "Сейчас ничего не играет.";

/// `text` with a capital first letter.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// «Включи похожее»: the tracks like the current one, the way the core's `related` starts them. A slow answer says
/// so and the music starts when they are found.
async fn related(player: Arc<Player>) -> String {
    let job = tokio::task::spawn_blocking(move || provider::related(&player));
    match tokio::time::timeout(COMMAND_SEARCH_WAIT, job).await {
        Ok(Ok(Ok(reply))) => reply["value"].as_str().unwrap_or("Включаю похожее.").to_owned(),
        // «сейчас ничего не играет», «похожих в SoundCloud не нашлось»: said as a sentence.
        Ok(Ok(Err(why))) => format!("{}.", sentence(&why)),
        Ok(Err(_)) => "В SoundCloud не получилось: что-то сломалось.".to_owned(),
        Err(_) => "Ищу похожее в SoundCloud.".to_owned(),
    }
}

/// «Продолжи» with nothing on: the queue kept at a stop or by the last run of the plugin goes on where it was. A slow
/// answer says so and the music starts when the tracks are read.
async fn restore(player: Arc<Player>) -> String {
    if player.kept().is_none() {
        return NOTHING_PLAYS.to_owned();
    }
    let job = tokio::task::spawn_blocking(move || provider::restore(&player));
    match tokio::time::timeout(COMMAND_SEARCH_WAIT, job).await {
        Ok(Ok(Ok(Some(track)))) => format!("Продолжаю: {}.", track.name()),
        Ok(Ok(Ok(None))) => "Продолжать нечего: сохранённые треки больше не играются.".to_owned(),
        Ok(Ok(Err(why))) => format!("{}.", sentence(&why)),
        Ok(Err(_)) => "В SoundCloud не получилось: что-то сломалось.".to_owned(),
        Err(_) => "Продолжаю SoundCloud.".to_owned(),
    }
}

/// A control (pause, next, ...) and the words that answer it.
fn control(player: &Player, voice: &Voice) -> String {
    let answer = |done: bool, text: &str| if done { text.to_owned() } else { NOTHING_PLAYS.to_owned() };
    match voice {
        Voice::Pause => answer(player.pause(), "Пауза."),
        Voice::Resume => answer(player.resume(), "Продолжаю."),
        Voice::Next => answer(player.skip(1), "Следующий трек."),
        Voice::Previous => answer(player.skip(-1), "Предыдущий трек."),
        Voice::Stop => answer(player.stop(), "Остановил."),
        Voice::Seek { secs, from_start } => {
            let Some(status) = player.status().filter(|s| s.running) else { return NOTHING_PLAYS.to_owned() };
            let from = if *from_start { 0 } else { status.position_ms as i64 };
            // Not past the end: a second before it, the track ends on its own.
            let end = if status.duration_ms > 0 { status.duration_ms as i64 - 1000 } else { i64::MAX };
            let to = (from + secs * 1000).clamp(0, end.max(0)) as u64;
            answer(player.seek(to), &format!("Перематываю на {}.", clock(to)))
        }
        Voice::Repeat(true) => answer(player.set_repeat(true), "Повторяю этот трек."),
        Voice::Repeat(false) => answer(player.set_repeat(false), "Повтор выключен."),
        Voice::Shuffle if player.status().is_some_and(|s| s.running) => {
            if player.shuffle_upcoming() { "Перемешал очередь.".to_owned() } else { "Перемешивать нечего: дальше в очереди пусто.".to_owned() }
        }
        Voice::Shuffle => NOTHING_PLAYS.to_owned(),
        _ => playing_text(player),
    }
}

impl Plugin for SoundCloud {
    /// No tools of its own: the model plays SoundCloud with the core's `play_music` (source «SoundCloud») and
    /// controls it with `music_control`; two tools of one kind make the model pick the wrong one.
    fn tools(&self) -> Vec<Value> {
        Vec::new()
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.apply(&settings, true);
    }

    fn stop(&self) {
        self.player.stop();
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        match method {
            // The core hands over the phrase lowercased, without «Джарвис».
            "command" => Box::pin(self.command(params.as_str().unwrap_or("").to_owned())),
            "music" => Box::pin(self.music(params)),
            "volume" => {
                self.volume(&params);
                Box::pin(async { Ok(Value::Null) })
            }
            "event" => {
                self.event(&params);
                Box::pin(async { Ok(Value::Null) })
            }
            _ => Box::pin(async { Ok(Value::Null) }),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    process::serve(|init| {
        eprintln!("soundcloud {VERSION}: запуск");
        Ok(Box::new(SoundCloud::new(&init.settings, init.info)))
    })
    .await
}
