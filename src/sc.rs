//! SoundCloud api-v2 client (the unofficial API the website uses).
//!
//! Taken from soundya (the same author, MIT) and cut to what a player needs: search, links, playlists and the
//! audio stream (progressive and HLS, resumed after a dropped connection). No login, likes, library or home page:
//! those come later, one by one.

use std::{
    collections::{HashMap, HashSet},
    io::{self, Read},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    Res,
    buffer::Buffered,
    net::{self, API, SITE},
};

/// Re-reading soundcloud.com for a client_id at most this often (a key that stopped working is replaced at once
/// otherwise; this only keeps a broken site from being read in a loop).
const MIN_SCRAPE_GAP: Duration = Duration::from_secs(60);
/// The first search: enough for a queue; the rest of the queue comes from the tracks like the first one.
const SEARCH_LIMIT: &str = "20";
/// The same, as a number: the offset of the next page.
const SEARCH_PAGE: usize = 20;
/// Fewer tracks than this that can be played on the first page: the next pages are read too.
const MIN_PLAYABLE: usize = 5;
/// How many more pages then.
const MORE_PAGES: usize = 3;
/// An artist's account is played only when it has at least this many tracks that can be played (the accounts of
/// big labels often have none: their streams are encrypted).
pub const MIN_ARTIST_TRACKS: usize = 3;

/// What went wrong talking to SoundCloud: `Display` for the log, `spoken` for the speaker.
#[derive(Debug)]
pub enum ScError {
    /// The API answered with this status.
    Http { status: u16, path: String },
    /// No connection, a timeout, a dropped connection.
    Network(String),
    /// No client_id on soundcloud.com.
    NoClientId,
    /// The track exists but cannot be played; why, in words.
    NotPlayable(String),
    /// The profile whose likes are asked for is not set, not found or not open; why, in words.
    Profile(String),
}

impl std::fmt::Display for ScError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScError::Http { status, path } => write!(f, "HTTP {status} на {path}"),
            ScError::Network(e) => write!(f, "сеть: {e}"),
            ScError::NoClientId => write!(f, "client_id не найден на soundcloud.com"),
            ScError::NotPlayable(why) | ScError::Profile(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for ScError {}

/// A failure in words for the speaker: no addresses, no English, no internals (those go to the log).
pub fn spoken(e: &(dyn std::error::Error + 'static)) -> String {
    if let Some(e) = e.downcast_ref::<ScError>() {
        return match e {
            ScError::Http { status: 401 | 403, .. } => "SoundCloud не пустил: ключ доступа не подошёл".into(),
            ScError::Http { status: 404, .. } => "SoundCloud такого не нашёл".into(),
            ScError::Http { status: 429, .. } => "SoundCloud просит подождать".into(),
            ScError::Http { status, .. } if *status >= 500 => "SoundCloud сейчас не отвечает".into(),
            ScError::Http { .. } => "SoundCloud ответил ошибкой".into(),
            ScError::Network(_) => "нет связи с SoundCloud".into(),
            ScError::NoClientId => "не получилось войти в SoundCloud".into(),
            ScError::NotPlayable(why) | ScError::Profile(why) => why.clone(),
        };
    }
    if let Some(e) = e.downcast_ref::<io::Error>() {
        return if e.kind() == io::ErrorKind::InvalidData { "SoundCloud ответил непонятно" } else { "нет связи с SoundCloud" }.into();
    }
    if e.downcast_ref::<ureq::Error>().is_some() {
        return "нет связи с SoundCloud".into();
    }
    if e.downcast_ref::<serde_json::Error>().is_some() {
        return "SoundCloud ответил непонятно".into();
    }
    "что-то сломалось".into()
}

/// How many pages of a profile's likes are read (50 likes each).
const LIKE_PAGES: usize = 4;
/// How many of the owner's likes «моё любимое» plays (the newest first).
pub const LIKES_MAX: usize = 200;
/// How long the likes read are played again without asking SoundCloud: «моё любимое» starts at once, and a like
/// added a moment ago shows up within this.
const LIKES_FRESH: Duration = Duration::from_secs(10 * 60);

/// How many of the profile's followings «новинки» looks at (the last followed first).
const FOLLOWINGS_MAX: usize = 100;
/// The newest tracks taken of each of them, and the most of all of them together.
const FRESH_PER_ARTIST: usize = 5;
pub const FRESH_MAX: usize = 100;
/// The tracks of a genre or a mood: this many pages of 20 are read at once, the most played of those that fit are
/// played, at most this many of one author.
const TAG_PAGES: usize = 5;
const TAG_TAKE: usize = 40;
const TAG_PER_AUTHOR: usize = 3;

/// The likes last read: whose (the profile's link), when, the profile's name and the tracks.
struct LikesCache {
    link: String,
    at: Instant,
    name: String,
    tracks: Vec<Track>,
}

/// A profile as the link SoundCloud resolves, «https://soundcloud.com/name», whatever page of it was given; a bare
/// name too. `None` for nothing or for words that cannot be a name.
pub fn profile_link(profile: &str) -> Option<String> {
    let p = profile.trim();
    if p.is_empty() {
        return None;
    }
    let rest = p.strip_prefix("https://").or_else(|| p.strip_prefix("http://")).unwrap_or(p);
    let rest = rest.strip_prefix("www.").or_else(|| rest.strip_prefix("m.")).unwrap_or(rest);
    // A short link from the app («on.soundcloud.com/…») is resolved as it is.
    if rest.starts_with("on.soundcloud.com/") {
        return Some(format!("https://{}", rest.trim_end_matches('/')));
    }
    let path = rest.strip_prefix("soundcloud.com/").unwrap_or(rest);
    let name = path.split(['/', '?', '#']).next()?.trim();
    if name.is_empty() || name.contains(char::is_whitespace) || name.contains('.') {
        return None;
    }
    Some(format!("https://soundcloud.com/{name}"))
}

/// A track's stream as opened: the reader, its container, and where its sound starts (ms).
pub type Opened = (Box<dyn Read + Send + Sync>, Kind, u64);

/// A name as it is compared: lowercase letters and digits only («Кто ТАМ?» is «ктотам»).
fn plain_name(s: &str) -> String {
    s.to_lowercase().replace('ё', "е").chars().filter(|c| c.is_alphanumeric()).collect()
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Format {
    pub protocol: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Transcoding {
    pub url: String,
    #[serde(default)]
    pub snipped: bool,
    pub format: Format,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Media {
    #[serde(default)]
    pub transcodings: Vec<Transcoding>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Track {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub track_authorization: Option<String>,
    #[serde(default)]
    pub media: Option<Media>,
    /// Milliseconds.
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub permalink_url: Option<String>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    /// How many times it was played on SoundCloud: a song people listen to, not a joke about it.
    #[serde(default)]
    pub playback_count: Option<u64>,
    /// When it was uploaded, «2025-04-28T14:50:11Z»: «новинки» go newest first.
    #[serde(default)]
    pub created_at: Option<String>,
    /// The genre its author gave it, any words: «Ambient», «Hip-hop & Rap», «slowed».
    #[serde(default)]
    pub genre: Option<String>,
    /// Its tags, space-separated, a tag of several words in quotes: «chill "lo fi" study».
    #[serde(default)]
    pub tag_list: Option<String>,
}

impl Track {
    /// A track known only by id, filled in by `hydrate`.
    pub fn from_id(id: u64) -> Track {
        Track {
            id,
            title: String::new(),
            user: None,
            policy: None,
            track_authorization: None,
            media: None,
            duration: None,
            permalink_url: None,
            artwork_url: None,
            playback_count: None,
            created_at: None,
            genre: None,
            tag_list: None,
        }
    }

    /// "Author — Title".
    pub fn name(&self) -> String {
        match &self.user {
            Some(u) if !u.username.is_empty() => format!("{} — {}", u.username, self.title),
            _ => self.title.clone(),
        }
    }

    /// "Author — Title" and the genre: what tells a slowed version when its title does not («alone again», genre
    /// «slowed»).
    fn name_and_genre(&self) -> String {
        match self.genre.as_deref() {
            Some(g) if !g.is_empty() => format!("{} [{g}]", self.name()),
            _ => self.name(),
        }
    }

    /// The cover, 300×300 (the API gives the 100×100 "large" one): the track's own, or its author's picture.
    pub fn cover(&self) -> Option<String> {
        let url = self
            .artwork_url
            .clone()
            .filter(|u| !u.is_empty())
            .or_else(|| self.user.as_ref().and_then(|u| u.avatar_url.clone()).filter(|u| !u.is_empty()))?;
        Some(url.replace("-large.", "-t300x300."))
    }

    fn hydrated(&self) -> bool {
        self.media.is_some() && !self.title.is_empty()
    }

    /// Streams we can decode, best first: progressive MP3, HLS MP3, then AAC.
    /// SoundCloud still lists formats it no longer serves (404), so callers try them in turn.
    pub fn candidates(&self) -> Vec<(&Transcoding, Kind)> {
        if matches!(self.policy.as_deref(), Some("BLOCK" | "SNIP")) {
            return Vec::new();
        }
        let Some(media) = self.media.as_ref() else { return Vec::new() };
        let mut out: Vec<(u8, &Transcoding, Kind)> = Vec::new();
        for t in &media.transcodings {
            if t.snipped {
                continue;
            }
            let mime = t.format.mime_type.to_ascii_lowercase();
            let (rank, kind) = match t.format.protocol.as_str() {
                "progressive" if mime.contains("mpeg") => (0, Kind::Mp3),
                "hls" if mime.contains("mpeg") && !mime.contains("mpegurl") => (1, Kind::Mp3),
                "progressive" if mime.contains("mp4") => (2, Kind::Mp4),
                "hls" if mime.contains("mp4") => (3, Kind::Mp4),
                "hls" if mime.contains("aac") => (4, Kind::Adts),
                _ => continue, // opus and encrypted streams are not supported
            };
            out.push((rank, t, kind));
        }
        out.sort_by_key(|c| c.0);
        out.into_iter().map(|(_, t, k)| (t, k)).collect()
    }

    pub fn transcoding(&self) -> Option<(&Transcoding, Kind)> {
        self.candidates().into_iter().next()
    }

    /// Playing can start in the middle: MP3 / AAC by skipping bytes, HLS from the segment holding the moment.
    /// Only a progressive MP4 cannot.
    pub fn stream_seekable(&self) -> bool {
        self.transcoding().is_some_and(|(t, k)| t.format.protocol == "hls" || k != Kind::Mp4)
    }

    /// Why the track cannot be played, in words for the speaker's answer and the log.
    pub fn why_not_playable(&self) -> String {
        match self.policy.as_deref() {
            Some("BLOCK") => {
                return "SoundCloud не отдаёт этот трек в вашей стране (ограничение правообладателя): поможет прокси другой страны".into();
            }
            Some("SNIP") => return "SoundCloud отдаёт только 30-секундное превью: трек доступен лишь по подписке Go+".into(),
            _ => {}
        }
        if self.media.as_ref().is_none_or(|m| m.transcodings.is_empty()) {
            return "SoundCloud не прислал ни одного звукового потока".into();
        }
        format!("у трека только форматы, которые плагин пока не умеет: {}", self.formats())
    }

    /// All formats SoundCloud lists for the track, for error messages.
    pub fn formats(&self) -> String {
        let Some(media) = self.media.as_ref() else { return "нет данных".into() };
        media
            .transcodings
            .iter()
            .map(|t| format!("{} {}{}", t.format.protocol, t.format.mime_type, if t.snipped { " (превью)" } else { "" }))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// What the stream's bytes are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Mp3,
    Mp4,
    Adts,
}

impl Kind {
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Mp3 => "mp3",
            Kind::Mp4 => "mp4",
            Kind::Adts => "aac",
        }
    }
}

#[derive(Deserialize)]
struct Collection<T> {
    #[serde(default = "Vec::new")]
    collection: Vec<T>,
}

/// The text with styled letters written plainly: the bold, italic, script, fraktur, double-struck and monospace
/// letters and digits of Unicode («𝙨𝙡𝙤𝙬𝙚𝙙», «𝕾𝖐𝖎𝖊𝖘») and the full-width ones («＂Ｎｏ＂»), which titles on SoundCloud
/// use for looks.
pub fn plain_letters(text: &str) -> String {
    text.chars()
        .map(|c| {
            let code = c as u32;
            let plain = match code {
                // 13 alphabets of 52 letters, A to Z and a to z each.
                0x1D400..=0x1D6A3 => {
                    let i = (code - 0x1D400) % 52;
                    if i < 26 { 'A' as u32 + i } else { 'a' as u32 + i - 26 }
                }
                // 5 sets of 10 digits.
                0x1D7CE..=0x1D7FF => '0' as u32 + (code - 0x1D7CE) % 10,
                0xFF01..=0xFF5E => code - 0xFEE0,
                _ => code,
            };
            char::from_u32(plain).unwrap_or(c)
        })
        .collect()
}

/// What a title says the track is: 2 — a remade sound of someone's track (slowed, reverb, sped up, nightcore,
/// 8D, bass boosted); 1 — another take on it (remix, cover, edit, live, instrumental); 0 — nothing of the kind,
/// the original as far as a title can tell.
pub fn variant(title: &str) -> u8 {
    // Whole words: «Olive» is not «live», «Реверберация» is not «реверб».
    let t = plain_letters(title).to_lowercase().replace('ё', "е");
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let line = format!(" {} ", words.join(" "));
    let word = |list: &[&str]| words.iter().any(|w| list.contains(w));
    let phrase = |list: &[&str]| list.iter().any(|p| line.contains(&format!(" {p} ")));
    let starts = |list: &[&str]| words.iter().any(|w| list.iter().any(|p| w.starts_with(p)));
    if word(&["slowed", "reverb", "reverbed", "nightcore", "daycore", "pitched", "spedup", "speedup", "bassboosted", "реверб"])
        || phrase(&["sped up", "speed up", "slow version", "8d audio", "8d", "bass boosted", "bass boost", "tiktok version", "tik tok version"])
        || starts(&["замедлен", "ускорен"])
    {
        2
    } else if word(&[
        "remix", "rmx", "mix", "hardstyle", "cover", "edit", "mashup", "bootleg", "flip", "live", "instrumental", "karaoke", "rework", "ремикс",
        "кавер", "мэшап", "караоке", "минус", "минусовка",
    ]) || starts(&["инструментал"])
    {
        1
    } else {
        0
    }
}

/// The order to show `titles` in for the search `q` (indexes into `titles`): remade versions left out, other takes
/// after the originals, SoundCloud's own order kept within each. What the search itself asks for stays: «… slowed»
/// finds slowed ones, «… remix» keeps remixes where they were. Nothing but remade versions found: all of them,
/// rather than nothing.
pub fn originals_first(q: &str, titles: &[&str]) -> Vec<usize> {
    let asked = variant(q);
    let all: Vec<usize> = (0..titles.len()).collect();
    if asked == 2 {
        return all;
    }
    let kinds: Vec<u8> = titles.iter().map(|t| variant(t)).collect();
    let mut kept: Vec<usize> = all.iter().copied().filter(|i| kinds[*i] < 2).collect();
    if kept.is_empty() {
        return all;
    }
    if asked == 0 {
        kept.sort_by_key(|i| kinds[*i]);
    }
    kept
}

fn status_of(e: &ureq::Error) -> Option<u16> {
    match e {
        ureq::Error::Status(code, _) => Some(*code),
        _ => None,
    }
}

type Refresh = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub struct Client {
    agent: Arc<Mutex<ureq::Agent>>,
    client_id: Arc<Mutex<Option<String>>>,
    /// The site's build number (`window.__sc_version`), sent as `app_version` like the web player does.
    app_version: Arc<Mutex<Option<String>>>,
    last_scrape: Arc<Mutex<Option<Instant>>>,
    /// Held while the site is read: requests that got 401 together wait for one new key instead of each reading.
    scrape_lock: Arc<Mutex<()>>,
    /// api-v2 and the site; other servers only in tests.
    api_base: String,
    site: String,
    /// Where the client_id is kept between runs.
    cache: Option<PathBuf>,
    /// Formats that answered 404 this session; tried last from then on.
    dead: Arc<Mutex<HashSet<String>>>,
    /// Search without slowed / reverb versions, remixes and covers after the originals.
    originals: Arc<AtomicBool>,
    /// The owner's profile, whose likes «моё любимое» plays.
    profile: Arc<Mutex<String>>,
    /// Its likes, read in the background at the start and kept for `LIKES_FRESH`.
    likes_cache: Arc<Mutex<Option<LikesCache>>>,
    /// Its playlists (the profile's link, when, (id, title)), kept the same way.
    playlists_cache: Arc<Mutex<Option<(String, Instant, Vec<(u64, String)>)>>>,
    /// The newest tracks of the accounts it follows («новинки»), kept the same way.
    fresh_cache: Arc<Mutex<Option<LikesCache>>>,
}

impl Client {
    pub fn new(cache: Option<PathBuf>, proxy: &str) -> Self {
        let agent = net::build_agent(proxy).unwrap_or_else(|e| {
            eprintln!("soundcloud: proxy ignored: {e}");
            net::build_agent("").expect("a direct agent")
        });
        let cached = std::env::var("SC_CLIENT_ID")
            .ok()
            .or_else(|| cache.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).map(|s| s.trim().to_owned()))
            .filter(|s| s.len() >= 20);
        Self {
            agent: Arc::new(Mutex::new(agent)),
            client_id: Arc::new(Mutex::new(cached)),
            app_version: Arc::new(Mutex::new(None)),
            last_scrape: Arc::new(Mutex::new(None)),
            scrape_lock: Arc::new(Mutex::new(())),
            api_base: API.to_owned(),
            site: SITE.to_owned(),
            cache,
            dead: Arc::new(Mutex::new(HashSet::new())),
            originals: Arc::new(AtomicBool::new(true)),
            profile: Arc::new(Mutex::new(String::new())),
            likes_cache: Arc::new(Mutex::new(None)),
            playlists_cache: Arc::new(Mutex::new(None)),
            fresh_cache: Arc::new(Mutex::new(None)),
        }
    }

    pub fn agent(&self) -> ureq::Agent {
        self.agent.lock().unwrap().clone()
    }

    pub fn set_proxy(&self, proxy: &str) -> Res<()> {
        let agent = net::build_agent(proxy)?;
        *self.agent.lock().unwrap() = agent;
        Ok(())
    }

    pub fn set_originals(&self, on: bool) {
        self.originals.store(on, Ordering::Release);
    }

    /// The client_id to use. `failed`: the one a request was just refused with (401 / 403): a new one is read from
    /// the site, unless another request has already replaced it, or the site was read less than a minute ago.
    fn client_id(&self, failed: Option<&str>) -> Res<String> {
        let current = || self.client_id.lock().unwrap().clone();
        let usable = |id: &Option<String>| id.as_ref().is_some_and(|id| failed != Some(id.as_str()));
        let id = current();
        if usable(&id) {
            return Ok(id.unwrap());
        }
        // One reading of the site at a time; whoever waited gets the key the first one found.
        let _reading = self.scrape_lock.lock().unwrap();
        let id = current();
        if usable(&id) {
            return Ok(id.unwrap());
        }
        let read_lately = self.last_scrape.lock().unwrap().is_some_and(|t| t.elapsed() < MIN_SCRAPE_GAP);
        if let (true, Some(id)) = (read_lately, id) {
            return Ok(id);
        }
        *self.last_scrape.lock().unwrap() = Some(Instant::now());
        let id = self.scrape_client_id()?;
        self.keep_client_id(&id);
        Ok(id)
    }

    fn keep_client_id(&self, id: &str) {
        eprintln!("soundcloud: new client_id");
        if let Some(p) = &self.cache {
            let _ = std::fs::write(p, id);
        }
        *self.client_id.lock().unwrap() = Some(id.to_owned());
    }

    fn scrape_client_id(&self) -> Res<String> {
        let html = net::get_retry(&self.agent(), &self.site, Duration::from_secs(30))?.into_string()?;
        if let Some(v) = app_version(&html) {
            *self.app_version.lock().unwrap() = Some(v);
        }
        for url in script_urls(&html).iter().rev() {
            let Ok(resp) = net::get_retry(&self.agent(), url, Duration::from_secs(30)) else { continue };
            let mut js = String::new();
            if resp.into_reader().take(8 << 20).read_to_string(&mut js).is_err() {
                continue;
            }
            if let Some(id) = find_client_id(&js) {
                return Ok(id);
            }
        }
        Err(ScError::NoClientId.into())
    }

    /// GET an api-v2 endpoint as JSON, reading the site for a new client_id once on 401 / 403
    /// (SoundCloud changes it every day or two).
    fn api(&self, path_or_url: &str, query: &[(&str, &str)]) -> Res<Value> {
        let url = if path_or_url.starts_with("http") { path_or_url.to_owned() } else { format!("{}{path_or_url}", self.api_base) };
        let short = url.split('?').next().unwrap_or(&url).to_owned();
        let (mut refused, mut retried): (Option<String>, bool) = (None, false);
        loop {
            let id = self.client_id(refused.as_deref())?;
            let mut req = self.agent().get(&url).set("Accept", "application/json, text/javascript, */*; q=0.01").query("client_id", &id);
            for (k, v) in query {
                req = req.query(k, v);
            }
            if let Some(v) = self.app_version.lock().unwrap().as_ref() {
                req = req.query("app_version", v).query("app_locale", "ru");
            }
            match req.call() {
                Ok(resp) => return Ok(resp.into_json()?),
                // SoundCloud changes the key every day or two: a refused one is replaced once.
                Err(e) if refused.is_none() && matches!(status_of(&e), Some(401 | 403)) => refused = Some(id),
                Err(ureq::Error::Status(status, _)) => return Err(ScError::Http { status, path: short }.into()),
                Err(ureq::Error::Transport(t)) if !retried => {
                    // Proxies drop connections now and then: one quiet retry.
                    eprintln!("soundcloud: {}: {}; retrying", t.kind(), t.message().unwrap_or(""));
                    retried = true;
                    thread::sleep(Duration::from_millis(500));
                }
                Err(ureq::Error::Transport(t)) => return Err(ScError::Network(format!("{}: {}", t.kind(), t.message().unwrap_or(""))).into()),
            }
        }
    }

    /// GET an api-v2 endpoint as JSON (the probe looks at what SoundCloud answers).
    pub fn get(&self, path_or_url: &str, query: &[(&str, &str)]) -> Res<Value> {
        self.api(path_or_url, query)
    }

    /// Tracks for a search phrase: the ones that can be played, originals first.
    pub fn search_tracks(&self, q: &str) -> Res<Vec<Track>> {
        let (mut ok, skipped) = self.search_page(q, 0)?;
        for t in skipped.iter().take(3) {
            eprintln!("search: skipped {}: {}", t.name(), t.why_not_playable());
        }
        // A label's own tracks are encrypted and fill the first page («linkin park»: none of 20 plays, the
        // reuploads come after): a few more pages at once.
        if ok.len() < MIN_PLAYABLE {
            let first = ok.len();
            let pages: Vec<Res<(Vec<Track>, Vec<Track>)>> = thread::scope(|scope| {
                let jobs: Vec<_> = (1..=MORE_PAGES).map(|page| scope.spawn(move || self.search_page(q, page * SEARCH_PAGE))).collect();
                jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("a search page failed".into()))).collect()
            });
            let mut seen: HashSet<u64> = ok.iter().map(|t| t.id).collect();
            for page in pages.into_iter().flatten() {
                ok.extend(page.0.into_iter().filter(|t| seen.insert(t.id)));
            }
            eprintln!("search: «{q}»: на первой странице играются {first}, на следующих ещё {}", ok.len() - first);
        }
        Ok(self.by_originals(q, ok))
    }

    /// One page of a track search: the tracks that can be played and the ones that cannot.
    fn search_page(&self, q: &str, offset: usize) -> Res<(Vec<Track>, Vec<Track>)> {
        let offset = offset.to_string();
        let v = self.api("/search/tracks", &[("q", q), ("limit", SEARCH_LIMIT), ("offset", offset.as_str())])?;
        let c: Collection<Track> = serde_json::from_value(v)?;
        Ok(c.collection.into_iter().partition(|t| t.transcoding().is_some()))
    }

    /// The «оригиналы первыми» setting applied to `tracks` found for `q` (a related list has no query: "").
    fn by_originals(&self, q: &str, tracks: Vec<Track>) -> Vec<Track> {
        if !self.originals.load(Ordering::Acquire) {
            return tracks;
        }
        let named: Vec<(String, Track)> = tracks.into_iter().map(|t| (t.name_and_genre(), t)).collect();
        let order = originals_first(q, &named.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>());
        let mut slots: Vec<Option<Track>> = named.into_iter().map(|(_, t)| Some(t)).collect();
        order.into_iter().filter_map(|i| slots[i].take()).collect()
    }

    /// The artist the query names exactly («Skrillex», «boulevard depo»; case and punctuation aside) and their most
    /// popular tracks that can be played. The verified account wins, then the most followed one. `None` when no
    /// account has that name.
    pub fn artist_tracks(&self, q: &str) -> Res<Option<(String, Vec<Track>)>> {
        let v = self.api("/search/users", &[("q", q), ("limit", "10")])?;
        let want = plain_name(q);
        let users = v.get("collection").and_then(Value::as_array).cloned().unwrap_or_default();
        let best = users
            .iter()
            .filter(|u| u.get("username").and_then(Value::as_str).is_some_and(|n| !want.is_empty() && plain_name(n) == want))
            .max_by_key(|u| (u.get("verified").and_then(Value::as_bool).unwrap_or(false), u.get("followers_count").and_then(Value::as_u64).unwrap_or(0)));
        let Some(user) = best else { return Ok(None) };
        let (Some(id), Some(name)) = (user.get("id").and_then(Value::as_u64), user.get("username").and_then(Value::as_str)) else { return Ok(None) };
        let v = self.api(&format!("/users/{id}/toptracks"), &[("limit", "30")])?;
        let c: Collection<Track> = serde_json::from_value(v)?;
        let playable: Vec<Track> = c.collection.into_iter().filter(|t| t.transcoding().is_some()).collect();
        Ok(Some((name.to_owned(), playable)))
    }

    /// The tracks a profile liked, the newest first, the ones that can be played; up to `max`. `profile` is a link to
    /// the profile («https://soundcloud.com/name», with or without a page after it) or its name. SoundCloud shows
    /// the likes of an open profile to anyone; a closed one gives an error. The profile's name comes first.
    pub fn likes(&self, profile: &str, max: usize) -> Res<(String, Vec<Track>)> {
        let (id, name) = self.profile_user(profile)?;
        let mut tracks: Vec<Track> = Vec::new();
        let mut next = Some(format!("/users/{id}/track_likes"));
        // A page is 50 likes; a few pages are enough to play for hours, and each takes a moment.
        for _ in 0..LIKE_PAGES {
            let Some(page) = next.take() else { break };
            let params: &[(&str, &str)] = if page.starts_with("http") { &[] } else { &[("limit", "50"), ("linked_partitioning", "1")] };
            let v = match self.api(&page, params) {
                Ok(v) => v,
                Err(e) if e.downcast_ref::<ScError>().is_some_and(|e| matches!(e, ScError::Http { status: 401 | 403 | 404, .. })) => {
                    return Err(ScError::Profile("лайки этого профиля закрыты".into()).into());
                }
                Err(e) => return Err(e),
            };
            for item in v.get("collection").and_then(Value::as_array).into_iter().flatten() {
                if let Some(t) = item.get("track").and_then(|t| serde_json::from_value::<Track>(t.clone()).ok()) {
                    tracks.push(t);
                }
            }
            next = v.get("next_href").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            if tracks.len() >= max {
                break;
            }
        }
        let tracks = self.hydrate(tracks)?;
        let liked = tracks.len();
        let playable: Vec<Track> = tracks.into_iter().filter(|t| t.transcoding().is_some()).take(max).collect();
        eprintln!("soundcloud: лайки {name}: {liked}, играются {}", playable.len());
        if playable.is_empty() {
            let why = if liked == 0 { "в профиле нет лайков" } else { "из лайков профиля ничего не включить" };
            return Err(ScError::Profile(why.into()).into());
        }
        Ok((name, playable))
    }

    /// The account behind a profile link or name: its number and name. A missing or wrong profile is said in words.
    fn profile_user(&self, profile: &str) -> Res<(u64, String)> {
        let link = profile_link(profile).ok_or_else(|| ScError::Profile("в настройках плагина не указан профиль SoundCloud".into()))?;
        let user = match self.api("/resolve", &[("url", link.as_str())]) {
            Ok(user) => user,
            Err(e) if e.downcast_ref::<ScError>().is_some_and(|e| matches!(e, ScError::Http { status: 404, .. })) => {
                return Err(ScError::Profile("профиль из настроек плагина в SoundCloud не найден".into()).into());
            }
            Err(e) => return Err(e),
        };
        if user.get("kind").and_then(Value::as_str) != Some("user") {
            return Err(ScError::Profile("в настройках плагина ссылка не на профиль SoundCloud".into()).into());
        }
        let id = user.get("id").and_then(Value::as_u64).ok_or("профиль без номера")?;
        let name = user.get("username").and_then(Value::as_str).unwrap_or("").to_owned();
        Ok((id, name))
    }

    /// The open playlists and albums of the profile in the settings, (id, title), newest first; kept for
    /// `LIKES_FRESH` like the likes. Private ones are not shown without a login.
    pub fn my_playlists(&self) -> Res<Vec<(u64, String)>> {
        let profile = self.profile.lock().unwrap().clone();
        let link = profile_link(&profile).unwrap_or_default();
        if let Some((kept, at, list)) = self.playlists_cache.lock().unwrap().as_ref() {
            if *kept == link && at.elapsed() < LIKES_FRESH {
                return Ok(list.clone());
            }
        }
        let (id, name) = self.profile_user(&profile)?;
        let v = self.api(&format!("/users/{id}/playlists"), &[("limit", "50")])?;
        let list: Vec<(u64, String)> = v
            .get("collection")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| Some((p.get("id")?.as_u64()?, p.get("title")?.as_str()?.to_owned())))
            .collect();
        eprintln!("soundcloud: плейлисты {name}: {}", list.len());
        *self.playlists_cache.lock().unwrap() = Some((link, Instant::now(), list.clone()));
        Ok(list)
    }

    /// The tracks of the profile's own playlist `query` names (see `pick::named`), with its title; `None` when none
    /// of its playlists is named so.
    pub fn my_playlist(&self, query: &str) -> Res<Option<(String, Vec<Track>)>> {
        let list = self.my_playlists()?;
        let titles: Vec<&str> = list.iter().map(|(_, t)| t.as_str()).collect();
        let Some(i) = crate::pick::named(query, &titles) else { return Ok(None) };
        let (id, title) = &list[i];
        let tracks: Vec<Track> = self.playlist(*id)?.into_iter().filter(|t| t.transcoding().is_some()).collect();
        Ok(Some((title.clone(), tracks)))
    }

    /// «Новинки»: the newest tracks of the accounts a profile follows, newest first, the ones that can be played
    /// (`FRESH_PER_ARTIST` of each of the last `FOLLOWINGS_MAX` followed, up to `FRESH_MAX`); the profile's name
    /// comes first. SoundCloud shows whom an open profile follows to anyone. Not only recent ones: someone who
    /// follows a few quiet accounts still gets their latest.
    pub fn fresh(&self, profile: &str) -> Res<(String, Vec<Track>)> {
        let (id, name) = self.profile_user(profile)?;
        let v = match self.api(&format!("/users/{id}/followings"), &[("limit", "100")]) {
            Ok(v) => v,
            Err(e) if e.downcast_ref::<ScError>().is_some_and(|e| matches!(e, ScError::Http { status: 401 | 403 | 404, .. })) => {
                return Err(ScError::Profile("подписки этого профиля закрыты".into()).into());
            }
            Err(e) => return Err(e),
        };
        let followed: Vec<(u64, String)> = v
            .get("collection")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|u| Some((u.get("id")?.as_u64()?, u.get("username").and_then(Value::as_str).unwrap_or("").to_owned())))
            .take(FOLLOWINGS_MAX)
            .collect();
        if followed.is_empty() {
            return Err(ScError::Profile("профиль ни на кого не подписан".into()).into());
        }
        // Each account's newest tracks, a few accounts at a time.
        let mut tracks: Vec<Track> = Vec::new();
        let mut last_err = None;
        for group in followed.chunks(8) {
            let pages: Vec<Res<Vec<Track>>> = thread::scope(|scope| {
                let jobs: Vec<_> = group
                    .iter()
                    .map(|(uid, _)| {
                        scope.spawn(move || -> Res<Vec<Track>> {
                            let v = self.api(&format!("/users/{uid}/tracks"), &[("limit", "10")])?;
                            Ok(serde_json::from_value::<Collection<Track>>(v)?.collection)
                        })
                    })
                    .collect();
                jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("a followed account failed".into()))).collect()
            });
            for ((_, who), page) in group.iter().zip(pages) {
                match page {
                    Ok(list) => tracks.extend(list.into_iter().filter(|t| t.transcoding().is_some()).take(FRESH_PER_ARTIST)),
                    Err(e) => {
                        eprintln!("soundcloud: новинки {who}: {e}");
                        last_err = Some(e);
                    }
                }
            }
        }
        if let (true, Some(e)) = (tracks.is_empty(), last_err) {
            return Err(e);
        }
        tracks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        tracks.truncate(FRESH_MAX);
        eprintln!(
            "soundcloud: новинки подписок {name}: подписок {}, треков {}{}",
            followed.len(),
            tracks.len(),
            tracks.first().and_then(|t| t.created_at.as_deref()).map(|d| format!(", новейший от {}", d.get(..10).unwrap_or(d))).unwrap_or_default()
        );
        if tracks.is_empty() {
            return Err(ScError::Profile("у подписок профиля нет треков, которые можно включить".into()).into());
        }
        Ok((name, tracks))
    }

    /// The «новинки» of the profile in the plugin's settings (see `fresh`), kept for `LIKES_FRESH` like the likes.
    pub fn my_fresh(&self) -> Res<(String, Vec<Track>)> {
        let profile = self.profile.lock().unwrap().clone();
        let link = profile_link(&profile).unwrap_or_default();
        if let Some(c) = self.fresh_cache.lock().unwrap().as_ref().filter(|c| c.link == link && c.at.elapsed() < LIKES_FRESH) {
            return Ok((c.name.clone(), c.tracks.clone()));
        }
        let (name, tracks) = self.fresh(&profile)?;
        *self.fresh_cache.lock().unwrap() = Some(LikesCache { link, at: Instant::now(), name: name.clone(), tracks: tracks.clone() });
        Ok((name, tracks))
    }

    /// The tracks of a genre or a mood by its SoundCloud tag («techno», «chill»): the most played of the first pages
    /// that can be played and fit it (`pick::unfit`), a few of an author at most, in a random order (a second
    /// «включи техно» is not the same list), originals first when that is the setting.
    pub fn tag_tracks(&self, tag: &str) -> Res<Vec<Track>> {
        let pages: Vec<Res<Vec<Track>>> = thread::scope(|scope| {
            let jobs: Vec<_> = (0..TAG_PAGES)
                .map(|page| {
                    scope.spawn(move || -> Res<Vec<Track>> {
                        let offset = (page * SEARCH_PAGE).to_string();
                        let query = [("q", "*"), ("filter.genre_or_tag", tag), ("limit", SEARCH_LIMIT), ("offset", offset.as_str())];
                        let v = self.api("/search/tracks", &query)?;
                        Ok(serde_json::from_value::<Collection<Track>>(v)?.collection)
                    })
                })
                .collect();
            jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("a tag page failed".into()))).collect()
        });
        let mut seen = HashSet::new();
        let mut tracks: Vec<Track> = Vec::new();
        let mut last_err = None;
        for page in pages {
            match page {
                Ok(list) => tracks.extend(list.into_iter().filter(|t| t.transcoding().is_some() && seen.insert(t.id))),
                Err(e) => last_err = Some(e),
            }
        }
        if let (true, Some(e)) = (tracks.is_empty(), last_err) {
            return Err(e);
        }
        let found = tracks.len();
        let mut unfit: Vec<(&str, usize)> = Vec::new();
        tracks.retain(|t| match crate::pick::unfit(tag, t) {
            Some(why) => {
                match unfit.iter_mut().find(|(w, _)| *w == why) {
                    Some((_, n)) => *n += 1,
                    None => unfit.push((why, 1)),
                }
                false
            }
            None => true,
        });
        if !unfit.is_empty() {
            unfit.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            let why: Vec<String> = unfit.iter().map(|(w, n)| format!("{w} {n}")).collect();
            eprintln!("soundcloud: тег «{tag}»: из {found} не подходят {}: {}", found - tracks.len(), why.join(", "));
        }
        let (tracks, other_genre) = crate::pick::of_its_genre(tag, tracks);
        if other_genre > 0 {
            eprintln!("soundcloud: тег «{tag}»: другого жанра {other_genre}, своего {}", tracks.len());
        }
        // The remade versions go before the most played are counted, so that they do not take the places.
        let mut tracks = self.by_originals("", tracks);
        tracks.sort_by_key(|t| std::cmp::Reverse(t.playback_count.unwrap_or(0)));
        let mut per_author: HashMap<String, usize> = HashMap::new();
        tracks.retain(|t| {
            let n = per_author.entry(t.user.as_ref().map(|u| u.username.clone()).unwrap_or_default()).or_default();
            *n += 1;
            *n <= TAG_PER_AUTHOR
        });
        tracks.truncate(TAG_TAKE);
        crate::pick::shuffle(&mut tracks);
        Ok(self.by_originals("", tracks))
    }

    /// The likes of the profile in the plugin's settings (see `likes`), up to `LIKES_MAX`: the ones read less than
    /// `LIKES_FRESH` ago if there are, else read anew and kept.
    pub fn my_likes(&self) -> Res<(String, Vec<Track>)> {
        let profile = self.profile.lock().unwrap().clone();
        let link = profile_link(&profile).unwrap_or_default();
        if let Some(c) = self.likes_cache.lock().unwrap().as_ref().filter(|c| c.link == link && c.at.elapsed() < LIKES_FRESH) {
            return Ok((c.name.clone(), c.tracks.clone()));
        }
        let (name, tracks) = self.likes(&profile, LIKES_MAX)?;
        *self.likes_cache.lock().unwrap() = Some(LikesCache { link, at: Instant::now(), name: name.clone(), tracks: tracks.clone() });
        Ok((name, tracks))
    }

    /// The profile «моё любимое» plays the likes of; "" for none. Another profile (not another spelling of the same
    /// one) forgets the likes read.
    pub fn set_profile(&self, profile: &str) {
        let profile = profile.trim().to_owned();
        let mut current = self.profile.lock().unwrap();
        if profile_link(&current) != profile_link(&profile) {
            *self.likes_cache.lock().unwrap() = None;
            *self.playlists_cache.lock().unwrap() = None;
            *self.fresh_cache.lock().unwrap() = None;
        }
        *current = profile;
    }

    /// Gets ready before the first request, so it does not wait: the client_id (read from the site, seconds on a slow
    /// network: the first «включи» after an install waited 11 s) and the profile's likes. Blocks; run it on a thread
    /// of its own. Failures only go to the log: the first request tries again.
    pub fn warm_up(&self) {
        let started = Instant::now();
        match self.client_id(None) {
            Ok(_) => eprintln!("soundcloud: ключ доступа готов за {} мс", started.elapsed().as_millis()),
            Err(e) => {
                eprintln!("soundcloud: ключ доступа заранее не получен: {e}");
                return;
            }
        }
        if self.has_profile() {
            let started = Instant::now();
            match self.my_likes() {
                Ok((name, tracks)) => eprintln!("soundcloud: лайки {name} готовы заранее: {} за {} мс", tracks.len(), started.elapsed().as_millis()),
                Err(e) => eprintln!("soundcloud: лайки заранее не получены: {e}"),
            }
            if let Err(e) = self.my_playlists() {
                eprintln!("soundcloud: плейлисты заранее не получены: {e}");
            }
            let started = Instant::now();
            match self.my_fresh() {
                Ok((_, tracks)) => eprintln!("soundcloud: новинки подписок готовы заранее: {} за {} мс", tracks.len(), started.elapsed().as_millis()),
                Err(e) => eprintln!("soundcloud: новинки подписок заранее не получены: {e}"),
            }
        }
    }

    /// A profile is set in the settings.
    pub fn has_profile(&self) -> bool {
        profile_link(&self.profile.lock().unwrap()).is_some()
    }

    /// «Включи альбом …»: the best matching album; a playlist if no album has tracks.
    pub fn search_album(&self, q: &str) -> Res<Vec<Track>> {
        let v = self.api("/search/albums", &[("q", q), ("limit", "5")])?;
        let c: Collection<Value> = serde_json::from_value(v)?;
        for p in c.collection {
            let Some(id) = p.get("id").and_then(Value::as_u64) else { continue };
            let tracks = self.playlist(id)?;
            if !tracks.is_empty() {
                return Ok(tracks);
            }
        }
        self.search_playlist(q)
    }

    pub fn search_playlist(&self, q: &str) -> Res<Vec<Track>> {
        let v = self.api("/search/playlists", &[("q", q), ("limit", "5")])?;
        let c: Collection<Value> = serde_json::from_value(v)?;
        for p in c.collection {
            let Some(id) = p.get("id").and_then(Value::as_u64) else { continue };
            let tracks = self.playlist(id)?;
            if !tracks.is_empty() {
                return Ok(tracks);
            }
        }
        Ok(Vec::new())
    }

    fn playlist(&self, id: u64) -> Res<Vec<Track>> {
        let v = self.api(&format!("/playlists/{id}"), &[])?;
        self.tracks_of(&v)
    }

    fn tracks_of(&self, playlist: &Value) -> Res<Vec<Track>> {
        let raw = playlist.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default();
        let tracks: Vec<Track> = raw.into_iter().filter_map(|t| serde_json::from_value(t).ok()).collect();
        self.hydrate(tracks)
    }

    /// Tracks by their ids, in that order (unavailable ones left out).
    pub fn by_ids(&self, ids: &[u64]) -> Res<Vec<Track>> {
        self.hydrate(ids.iter().map(|id| Track::from_id(*id)).collect())
    }

    /// Playlists return full objects only for the first few tracks; the rest is fetched by id.
    fn hydrate(&self, tracks: Vec<Track>) -> Res<Vec<Track>> {
        let missing: Vec<u64> = tracks.iter().filter(|t| !t.hydrated()).map(|t| t.id).collect();
        let mut full = HashMap::new();
        // All the chunks, a few at a time: one by one a 336-track playlist took 35 s to start.
        // A chunk that fails is left out, not the playlist.
        let chunks: Vec<&[u64]> = missing.chunks(50).collect();
        let mut last_err = None;
        let mut fetched = 0;
        for group in chunks.chunks(4) {
            let results: Vec<Res<Vec<Track>>> = thread::scope(|scope| {
                let jobs: Vec<_> = group
                    .iter()
                    .map(|chunk| {
                        let ids = chunk.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
                        scope.spawn(move || -> Res<Vec<Track>> {
                            let v = self.api("/tracks", &[("ids", ids.as_str())])?;
                            Ok(serde_json::from_value(v)?)
                        })
                    })
                    .collect();
                jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("a track chunk failed".into()))).collect()
            });
            for r in results {
                match r {
                    Ok(got) => {
                        fetched += 1;
                        for t in got {
                            full.insert(t.id, t);
                        }
                    }
                    Err(e) => last_err = Some(e),
                }
            }
        }
        if fetched == 0 {
            if let Some(e) = last_err {
                return Err(e);
            }
        }
        Ok(tracks
            .into_iter()
            .filter_map(|t| if t.hydrated() { Some(t) } else { full.remove(&t.id) })
            .filter(|t| t.transcoding().is_some())
            .collect())
    }

    /// Tracks like the given one, originals first when that is the setting.
    pub fn related(&self, seed: &Track) -> Res<Vec<Track>> {
        let v = self.api(&format!("/tracks/{}/related", seed.id), &[("limit", "20")])?;
        let c: Collection<Track> = serde_json::from_value(v)?;
        let playable = c.collection.into_iter().filter(|t| t.transcoding().is_some()).collect();
        // The odd one out (another alphabet than the seed and nearly all the rest) is not played.
        Ok(self.by_originals("", crate::pick::like_seed(seed, playable)))
    }

    /// A soundcloud.com link to a track, playlist or user.
    pub fn resolve(&self, link: &str) -> Res<Vec<Track>> {
        let v = self.api("/resolve", &[("url", link)])?;
        match v.get("kind").and_then(Value::as_str) {
            Some("track") => {
                let t = serde_json::from_value::<Track>(v)?;
                if t.transcoding().is_none() {
                    // Say why instead of «nothing found».
                    return Err(ScError::NotPlayable(format!("«{}» не включить: {}", t.name(), t.why_not_playable())).into());
                }
                Ok(vec![t])
            }
            Some("playlist" | "system-playlist") => self.tracks_of(&v),
            Some("user") => {
                let id = v.get("id").and_then(Value::as_u64).ok_or("user without id")?;
                let t = self.api(&format!("/users/{id}/tracks"), &[("limit", "50")])?;
                let c: Collection<Track> = serde_json::from_value(t)?;
                Ok(c.collection.into_iter().filter(|t| t.transcoding().is_some()).collect())
            }
            other => Err(format!("unsupported link kind {other:?}").into()),
        }
    }

    /// Signed media URL (a progressive file or an HLS playlist) for a transcoding.
    pub fn media_url(&self, track: &Track, t: &Transcoding) -> Res<String> {
        let auth = track.track_authorization.clone().unwrap_or_default();
        let v = self.api(&t.url, &[("track_authorization", auth.as_str())])?;
        Ok(v.get("url").and_then(Value::as_str).ok_or("no url in stream response")?.to_owned())
    }

    /// Opens a streaming reader for the track's audio.
    pub fn open(&self, track: &Track) -> Res<(Box<dyn Read + Send + Sync>, Kind)> {
        self.open_from(track, 0).map(|(r, k, _)| (r, k))
    }

    /// The track opened from its start with its download begun at once: the next track of a queue, made ready while
    /// the current one plays, so it starts without a pause.
    pub fn open_ahead(&self, track: &Track) -> Res<Opened> {
        self.open_inner(track, 0, true)
    }

    /// Like `open`, but an HLS stream starts at the segment holding `start_ms` (not downloaded from the
    /// beginning); the third value is where its sound starts (ms; 0 for a progressive file, which starts at 0).
    pub fn open_from(&self, track: &Track, start_ms: u64) -> Res<Opened> {
        self.open_inner(track, start_ms, false)
    }

    /// `open_from`; `eager`: the download starts now, not on the first read.
    fn open_inner(&self, track: &Track, start_ms: u64, eager: bool) -> Res<Opened> {
        let mut errors = Vec::new();
        let label = |t: &Transcoding| format!("{} {}", t.format.protocol, t.format.mime_type);
        let mut candidates = track.candidates();
        {
            // Skip straight to formats that worked: each 404 costs a round trip through the proxy.
            let dead = self.dead.lock().unwrap();
            candidates.sort_by_key(|c| dead.contains(&label(c.0)));
        }
        for (t, kind) in candidates {
            let name = label(t);
            match self.open_one(track, t, start_ms) {
                Ok((reader, started)) => {
                    eprintln!("stream: {name}{}", if eager { " (заранее)" } else { "" });
                    let mut buffered = Buffered::new(reader);
                    if eager {
                        buffered.begin();
                    }
                    return Ok((Box::new(buffered), kind, started));
                }
                Err(e) => {
                    let e = e.to_string();
                    if e.contains("HTTP 404") {
                        self.dead.lock().unwrap().insert(name.clone());
                    }
                    errors.push(format!("{name}: {e}"));
                }
            }
        }
        Err(format!("нет рабочего потока. Форматы: [{}]. Ошибки: [{}]", track.formats(), errors.join("; ")).into())
    }

    fn open_one(&self, track: &Track, t: &Transcoding, start_ms: u64) -> Res<(Box<dyn Read + Send + Sync>, u64)> {
        let url = self.media_url(track, t)?;
        let refresh: Refresh = {
            let client = self.clone();
            let track = track.clone();
            let t = t.clone();
            Arc::new(move || client.media_url(&track, &t).ok())
        };
        if t.format.protocol == "progressive" {
            Ok((Box::new(Http::new(self.agent(), url, Some(refresh))), 0))
        } else {
            let (hls, started) = Hls::new(self.agent(), &url, refresh, start_ms)?;
            Ok((Box::new(hls), started))
        }
    }
}

pub fn script_urls(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("src=\"") {
        rest = &rest[i + 5..];
        let Some(end) = rest.find('"') else { break };
        let url = &rest[..end];
        if url.contains("sndcdn.com/assets/") && url.ends_with(".js") {
            out.push(url.to_owned());
        }
        rest = &rest[end..];
    }
    out
}

/// `window.__sc_version="1761234567"` from the site's HTML.
fn app_version(html: &str) -> Option<String> {
    let i = html.find("__sc_version")?;
    let v: String = html[i..].chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
    (v.len() >= 6 && v.len() <= 16).then_some(v)
}

pub fn find_client_id(js: &str) -> Option<String> {
    for pat in ["client_id:\"", "client_id=\"", "client_id=", "\"client_id\":\""] {
        let mut rest = js;
        while let Some(i) = rest.find(pat) {
            rest = &rest[i + pat.len()..];
            let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            if id.len() == 32 {
                return Some(id);
            }
        }
    }
    None
}

/// HTTP body reader that resumes with a Range request after a dropped connection and asks for a fresh signed URL
/// if the old one has expired.
pub struct Http {
    agent: ureq::Agent,
    url: String,
    pos: u64,
    inner: Option<Box<dyn Read + Send + Sync>>,
    refresh: Option<Refresh>,
    finished: bool,
}

impl Http {
    fn new(agent: ureq::Agent, url: String, refresh: Option<Refresh>) -> Self {
        Self { agent, url, pos: 0, inner: None, refresh, finished: false }
    }

    fn connect(&mut self) -> io::Result<()> {
        let mut req = self.agent.get(&self.url);
        if self.pos > 0 {
            req = req.set("Range", &format!("bytes={}-", self.pos));
        }
        match req.call() {
            Ok(resp) => {
                if self.pos > 0 && resp.status() == 200 {
                    // The server ignored Range: skip what we already have.
                    let mut r = resp.into_reader();
                    io::copy(&mut (&mut r).take(self.pos), &mut io::sink())?;
                    self.inner = Some(r);
                } else {
                    self.inner = Some(resp.into_reader());
                }
                Ok(())
            }
            Err(ureq::Error::Status(416, _)) => {
                self.finished = true;
                Ok(())
            }
            Err(ureq::Error::Status(code @ (401 | 403 | 404 | 410), _)) => {
                if let Some(url) = self.refresh.as_ref().and_then(|f| f()) {
                    self.url = url;
                }
                Err(io::Error::other(format!("HTTP {code}")))
            }
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    }
}

/// Attempts per read before an error is passed up: a flaky proxy drops connections now and then, and a dropped
/// download should not end the track.
const ATTEMPTS: u32 = 6;

fn backoff(failures: u32) {
    thread::sleep(Duration::from_millis(500 * u64::from(failures.min(6))));
}

impl Read for Http {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut failures = 0;
        loop {
            if self.finished {
                return Ok(0);
            }
            if self.inner.is_none() {
                if let Err(e) = self.connect() {
                    failures += 1;
                    if failures >= ATTEMPTS {
                        return Err(e);
                    }
                    eprintln!("download: {e}; retry {failures}");
                    backoff(failures);
                }
                continue;
            }
            match self.inner.as_mut().unwrap().read(buf) {
                Ok(n) => {
                    self.pos += n as u64;
                    if n == 0 {
                        self.finished = true;
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    // Resumes from the same byte with a Range request.
                    self.inner = None;
                    failures += 1;
                    if failures >= ATTEMPTS {
                        return Err(e);
                    }
                    eprintln!("download: {e}; retry {failures}");
                    backoff(failures);
                }
            }
        }
    }
}

/// Concatenates the segments of an HLS media playlist into one byte stream.
pub struct Hls {
    agent: ureq::Agent,
    urls: Vec<String>,
    /// Which of `urls` to read, in turn (all of them, or the init segment and those from a moment on).
    plan: Vec<usize>,
    next: usize,
    current: Option<Http>,
    refresh: Refresh,
}

pub fn parse_m3u8(base: &str, text: &str) -> Res<Vec<String>> {
    let join = |u: &str| -> String {
        if u.starts_with("http://") || u.starts_with("https://") {
            u.to_owned()
        } else if let Some(stripped) = u.strip_prefix('/') {
            let origin_end = base.find("://").map(|i| i + 3).unwrap_or(0);
            let host_end = base[origin_end..].find('/').map(|i| origin_end + i).unwrap_or(base.len());
            format!("{}/{}", &base[..host_end], stripped)
        } else {
            let dir = base.split('?').next().unwrap_or(base);
            let dir = &dir[..dir.rfind('/').map(|i| i + 1).unwrap_or(dir.len())];
            format!("{dir}{u}")
        }
    };
    let mut urls = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            if !attrs.contains("METHOD=NONE") {
                return Err("encrypted HLS is not supported".into());
            }
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(i) = attrs.find("URI=\"") {
                let rest = &attrs[i + 5..];
                if let Some(end) = rest.find('"') {
                    urls.insert(0, join(&rest[..end]));
                }
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            urls.push(join(line));
        }
    }
    if urls.is_empty() {
        return Err("empty HLS playlist".into());
    }
    Ok(urls)
}

/// What to read of a media playlist (indices as `parse_m3u8` returns its URLs) to start at `start_ms`, and where
/// that really starts: the beginning of the segment holding the moment (MP4 can only start on a segment; its init
/// segment always comes first). Without one duration per segment: everything, from 0.
pub fn segment_plan(text: &str, start_ms: u64) -> (Vec<usize>, u64) {
    let mut durations = Vec::new();
    let mut segments = 0;
    let mut map = false;
    for line in text.lines().map(str::trim) {
        if let Some(d) = line.strip_prefix("#EXTINF:") {
            let secs: f64 = d.split(',').next().unwrap_or("").trim().parse().unwrap_or(-1.0);
            durations.push(if secs >= 0.0 { (secs * 1000.0).round() as u64 } else { u64::MAX });
        } else if line.starts_with("#EXT-X-MAP:") {
            map = true;
        } else if !line.is_empty() && !line.starts_with('#') {
            segments += 1;
        }
    }
    let first = usize::from(map);
    let all = (0..first + segments).collect();
    if segments == 0 || durations.len() != segments || durations.contains(&u64::MAX) {
        return (all, 0);
    }
    let (mut k, mut at) = (0, 0u64);
    for (i, d) in durations.iter().enumerate() {
        k = i;
        if at + d > start_ms || i + 1 == segments {
            break;
        }
        at += d;
    }
    if k == 0 {
        return (all, 0);
    }
    let mut plan: Vec<usize> = if map { vec![0] } else { Vec::new() };
    plan.extend(first + k..first + segments);
    (plan, at)
}

impl Hls {
    /// The playlist at `url`, read from the segment holding `start_ms`; also where the sound really starts (ms).
    fn new(agent: ureq::Agent, url: &str, refresh: Refresh, start_ms: u64) -> Res<(Self, u64)> {
        let text = agent.get(url).call()?.into_string()?;
        let urls = parse_m3u8(url, &text)?;
        let (plan, started) = segment_plan(&text, start_ms);
        if plan.iter().any(|&i| i >= urls.len()) {
            let plan = (0..urls.len()).collect();
            return Ok((Self { agent, urls, plan, next: 0, current: None, refresh }, 0));
        }
        Ok((Self { agent, urls, plan, next: 0, current: None, refresh }, started))
    }

    fn reload(&mut self) -> bool {
        let Some(url) = (self.refresh)() else { return false };
        let Ok(resp) = self.agent.get(&url).call() else { return false };
        let Ok(text) = resp.into_string() else { return false };
        match parse_m3u8(&url, &text) {
            Ok(urls) if urls.len() == self.urls.len() => {
                self.urls = urls;
                true
            }
            _ => false,
        }
    }
}

impl Read for Hls {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.current.is_none() {
                if self.next >= self.plan.len() {
                    return Ok(0);
                }
                self.current = Some(Http::new(self.agent.clone(), self.urls[self.plan[self.next]].clone(), None));
                self.next += 1;
            }
            let seg = self.current.as_mut().unwrap();
            match seg.read(buf) {
                Ok(0) => self.current = None,
                Ok(n) => return Ok(n),
                Err(e) => {
                    // Segment URLs are signed and expire: get fresh ones and continue the same segment from
                    // the same byte, a few times over.
                    let pos = seg.pos;
                    let mut last = e;
                    let mut resumed = false;
                    for attempt in 1..=3u32 {
                        eprintln!("download: segment {}: {last}; fresh links, attempt {attempt}", self.next);
                        backoff(attempt);
                        self.reload();
                        let mut fresh = Http::new(self.agent.clone(), self.urls[self.plan[self.next - 1]].clone(), None);
                        fresh.pos = pos;
                        match fresh.read(buf) {
                            Ok(n) => {
                                self.current = if n == 0 { None } else { Some(fresh) };
                                if n > 0 {
                                    return Ok(n);
                                }
                                resumed = true;
                                break;
                            }
                            Err(e) => last = e,
                        }
                    }
                    if !resumed {
                        return Err(last);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_client_id_and_scripts() {
        let html = r#"<script crossorigin src="https://a-v2.sndcdn.com/assets/0-abc.js"></script>
            <script src="https://a-v2.sndcdn.com/assets/50-def.js"></script><img src="x.png">"#;
        assert_eq!(script_urls(html).len(), 2);
        let js = r#"foo({client_id:"AbCdEfGhIjKlMnOpQrStUvWxYz012345",env:"production"})"#;
        assert_eq!(find_client_id(js).as_deref(), Some("AbCdEfGhIjKlMnOpQrStUvWxYz012345"));
        assert_eq!(find_client_id("client_id:\"short\""), None);
        assert_eq!(app_version("<script>window.__sc_version=\"1761234567\";</script>").as_deref(), Some("1761234567"));
    }

    #[test]
    fn the_likes_read_are_kept_for_their_profile() {
        let c = Client::new(None, "");
        c.set_profile("https://soundcloud.com/name/likes");
        let kept = LikesCache { link: "https://soundcloud.com/name".into(), at: Instant::now(), name: "Name".into(), tracks: vec![Track::from_id(7)] };
        *c.likes_cache.lock().unwrap() = Some(kept);
        // Fresh and the same profile: no network asked (none in this test).
        let (name, tracks) = c.my_likes().unwrap();
        assert_eq!((name.as_str(), tracks.len()), ("Name", 1));
        c.set_profile("name");
        assert!(c.likes_cache.lock().unwrap().is_some(), "another spelling of the same profile keeps them");
        c.set_profile("other");
        assert!(c.likes_cache.lock().unwrap().is_none(), "another profile: read again");
    }

    #[test]
    fn a_profile_whatever_page_of_it_is_given() {
        for given in [
            "https://soundcloud.com/name",
            "https://soundcloud.com/name/",
            "https://soundcloud.com/name/likes",
            "http://www.soundcloud.com/name/sets/x?utm=1",
            "https://m.soundcloud.com/name",
            "soundcloud.com/name",
            "name",
            "  name  ",
        ] {
            assert_eq!(profile_link(given).as_deref(), Some("https://soundcloud.com/name"), "{given}");
        }
        assert_eq!(profile_link("https://on.soundcloud.com/AbC12/").as_deref(), Some("https://on.soundcloud.com/AbC12"));
        for nothing in ["", "   ", "мой профиль", "https://example.com/name"] {
            assert_eq!(profile_link(nothing), None, "{nothing}");
        }
    }

    #[test]
    fn a_refused_key_is_replaced_once_and_not_in_a_loop() {
        let c = Client::new(None, "");
        let (old, new) = ("a".repeat(32), "b".repeat(32));
        *c.client_id.lock().unwrap() = Some(new.clone());
        assert_eq!(c.client_id(None).unwrap(), new, "the key in hand");
        assert_eq!(c.client_id(Some(&old)).unwrap(), new, "another request has replaced the refused key already");
        // Refused, but the site was read a moment ago: no second reading (no network in this test).
        *c.last_scrape.lock().unwrap() = Some(Instant::now());
        assert_eq!(c.client_id(Some(&new)).unwrap(), new);
    }

    #[test]
    fn failures_are_said_without_internals() {
        let said = |e: Box<dyn std::error::Error + Send + Sync>| spoken(e.as_ref());
        assert_eq!(said(ScError::Http { status: 403, path: "https://api-v2.soundcloud.com/search/tracks".into() }.into()), "SoundCloud не пустил: ключ доступа не подошёл");
        assert_eq!(said(ScError::Http { status: 503, path: "x".into() }.into()), "SoundCloud сейчас не отвечает");
        assert_eq!(said(ScError::Network("Connection Failed: Connect error".into()).into()), "нет связи с SoundCloud");
        assert_eq!(said(Box::new(io::Error::new(io::ErrorKind::InvalidData, "expected value"))), "SoundCloud ответил непонятно");
        assert_eq!(said("no url in stream response".into()), "что-то сломалось");
        for e in [ScError::Http { status: 500, path: "https://api-v2.soundcloud.com/x".into() }] {
            assert!(!spoken(&e).contains("http"), "no address in words: {}", spoken(&e));
        }
        assert_eq!(plain_name("Кто ТАМ?"), plain_name("кто там"));
        assert_eq!(plain_name("Boulevard Depo"), "boulevarddepo");
    }

    #[test]
    fn picks_mp3_over_opus_and_skips_previews() {
        let t: Track = serde_json::from_value(serde_json::json!({
            "id": 1, "title": "x", "policy": "ALLOW",
            "media": {"transcodings": [
                {"url": "a", "snipped": false, "format": {"protocol": "hls", "mime_type": "audio/ogg; codecs=\"opus\""}},
                {"url": "b", "snipped": false, "format": {"protocol": "hls", "mime_type": "audio/mpeg"}},
                {"url": "c", "snipped": true, "format": {"protocol": "progressive", "mime_type": "audio/mpeg"}},
                {"url": "d", "snipped": false, "format": {"protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""}}
            ]}
        }))
        .unwrap();
        let (tr, kind) = t.transcoding().unwrap();
        assert_eq!((tr.url.as_str(), kind), ("b", Kind::Mp3));
        let mut snip = t.clone();
        snip.policy = Some("SNIP".into());
        assert!(snip.transcoding().is_none());
    }

    #[test]
    fn originals_come_first() {
        let found = [
            "Habits (slowed + reverb)",
            "Tove Lo — Habits (Stay High)",
            "Habits (Hippie Sabotage Remix)",
            "habits sped up",
            "Habits — live at x",
            "Tove Lo - Habits",
        ];
        let names = |q: &str| originals_first(q, &found).into_iter().map(|i| found[i]).collect::<Vec<_>>();
        assert_eq!(names("habits"), ["Tove Lo — Habits (Stay High)", "Tove Lo - Habits", "Habits (Hippie Sabotage Remix)", "Habits — live at x"]);
        // Asked for by name: as SoundCloud gave them.
        assert_eq!(names("habits slowed").len(), 6);
        assert_eq!(names("habits remix"), ["Tove Lo — Habits (Stay High)", "Habits (Hippie Sabotage Remix)", "Habits — live at x", "Tove Lo - Habits"]);
        // Only remade ones exist: better them than nothing.
        assert_eq!(originals_first("x", &["x slowed", "x (reverb)"]), [0, 1]);
        assert_eq!((variant("Реверберация души"), variant("Ремикс на хит"), variant("Olive — You're Not Alone")), (0, 1, 0), "whole words only");
        assert_eq!((variant("track (Slowed+Reverb)"), variant("песня (замедленная версия)"), variant("song [8D AUDIO]"), variant("Alive (Live)")), (2, 2, 2, 1));
    }

    #[test]
    fn a_slowed_version_in_styled_letters_or_by_its_genre() {
        // Both were in the «спокойное» of 03.12.
        assert_eq!(variant("𝙘𝙤𝙥𝙚𝙮𝙡𝙞𝙣𝙣 氷 — 𝙡𝙞𝙡 𝙥𝙚𝙚𝙥 - 𝙣𝙪𝙩𝙨 (𝙨𝙡𝙤𝙬𝙚𝙙)"), 2);
        let mut t = Track::from_id(1);
        t.title = "alone again".into();
        t.user = Some(User { username: "starlight".into(), avatar_url: None });
        assert_eq!(variant(&t.name_and_genre()), 0);
        t.genre = Some("slowed".into());
        assert_eq!(variant(&t.name_and_genre()), 2);
        assert_eq!(plain_letters("𝕾𝖐𝖎𝖊𝖘 𝐑𝐀𝐙𝐙𝐎𝐑 ＂Ｎｏ＂ 𝟐𝟎𝟐𝟓"), "Skies RAZZOR \"No\" 2025");
        assert_eq!(plain_letters("Реверб ё ✨"), "Реверб ё ✨");
    }

    #[test]
    fn hls_mp4_can_start_in_the_middle() {
        let only = |protocol: &str, mime: &str| -> Track {
            serde_json::from_value(serde_json::json!({"id": 1, "title": "x", "policy": "ALLOW",
                "media": {"transcodings": [{"url": "u", "snipped": false, "format": {"protocol": protocol, "mime_type": mime}}]}}))
            .unwrap()
        };
        assert!(only("hls", "audio/mp4; codecs=\"mp4a.40.2\"").stream_seekable());
        assert!(only("hls", "audio/mpeg").stream_seekable());
        assert!(only("progressive", "audio/mpeg").stream_seekable());
        assert!(!only("progressive", "audio/mp4").stream_seekable());
    }

    #[test]
    fn starts_at_the_segment_with_the_asked_moment() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:10,\ns0\n#EXTINF:10.5,\ns1\n#EXTINF:9.5,\ns2\n#EXT-X-ENDLIST\n";
        // The init segment always first (MP4 needs it), then the segment that holds the moment.
        assert_eq!(segment_plan(text, 0), (vec![0, 1, 2, 3], 0));
        assert_eq!(segment_plan(text, 9_999), (vec![0, 1, 2, 3], 0));
        assert_eq!(segment_plan(text, 10_000), (vec![0, 2, 3], 10_000));
        assert_eq!(segment_plan(text, 25_000), (vec![0, 3], 20_500));
        // Past the end: the last segment, not nothing.
        assert_eq!(segment_plan(text, 99_000), (vec![0, 3], 20_500));
        // MP3 / AAC segments stand alone: no init.
        let plain = "#EXTINF:5,\na\n#EXTINF:5,\nb\n";
        assert_eq!(segment_plan(plain, 6_000), (vec![1], 5_000));
        // Durations missing or not one per segment: from the start.
        assert_eq!(segment_plan("#EXTINF:5,\na\nb\n", 6_000), (vec![0, 1], 0));
    }

    #[test]
    fn m3u8_with_map_and_relative_segments() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:10,\nseg1.m4s?x=1\n#EXTINF:10,\nhttps://cdn/seg2\n#EXT-X-ENDLIST\n";
        let urls = parse_m3u8("https://host/a/b/playlist.m3u8?sig=1", text).unwrap();
        assert_eq!(urls, ["https://host/a/b/init.mp4", "https://host/a/b/seg1.m4s?x=1", "https://cdn/seg2"]);
        assert!(parse_m3u8("https://h/p", "#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\nseg").is_err());
    }
}
