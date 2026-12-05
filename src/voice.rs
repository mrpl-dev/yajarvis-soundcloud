//! Voice phrases the plugin takes without the model: «включи на саундклауд …», «пауза», «дальше».
//!
//! The core hands over the phrase lowercased and without «Джарвис», but with the recognizer's habits: «Sound Cloud»,
//! «саунд-клауд», «саундклаут», «саундклауде», «саунд кла уд», commas and full stops. A phrase that is not ours must
//! come back as `None`, so the core goes on with its own handlers (Alice, YouTube, the model). The plugin is asked
//! before Alice and the model, so every phrase it takes by mistake is lost to them: when in doubt, `None`.

use std::time::{Duration, Instant};

/// What a phrase asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Voice {
    /// Find and play: `kind` is "any", "artist", "album" or "playlist".
    Play { query: String, kind: &'static str },
    /// «Моё любимое»: the likes of the owner's profile, in order or shuffled.
    PlayLiked { shuffle: bool },
    /// «Новинки подписок»: the newest tracks of the accounts the owner's profile follows.
    PlayFresh,
    /// «Включи саундклауд» with nothing to play: go on if paused, else ask what.
    PlayWhat,
    Pause,
    Resume,
    Next,
    Previous,
    Stop,
    /// «Перемотай на минуту вперёд»: `secs` from where it plays (back when negative), or from the start.
    Seek { secs: i64, from_start: bool },
    /// «Повтори этот трек» (`true`), «выключи повтор» (`false`).
    Repeat(bool),
    /// «Включи похожее»: the tracks like the current one.
    Related,
    /// «Перемешай»: the tracks still to come in a random order.
    Shuffle,
    /// «Что играет».
    Status,
    /// «Саундклауд тест» in any spelling: the plugin's state, a check that it is there.
    SelfTest,
}

/// The service's name as the recognizer writes it, in Cyrillic and in Latin.
const SERVICE: [&str; 2] = ["саундклауд", "soundcloud"];

/// Levenshtein distance over characters.
pub(crate) fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// One word (or two written together) is the service's name: up to two letters off («саундклаут», «саунклауд»,
/// «soundclown»), with a case ending of up to three letters («саундклауде», «саундклаудом»).
fn is_service(word: &str) -> bool {
    let chars: Vec<char> = word.chars().collect();
    SERVICE.iter().any(|target| {
        let len = target.chars().count();
        if chars.first() != target.chars().next().as_ref() {
            return false;
        }
        (len - 1..=len + 1).filter(|&n| n <= chars.len() && chars.len() - n <= 3).any(|n| {
            let head: String = chars[..n].iter().collect();
            distance(&head, target) <= 2
        })
    })
}

/// The start of the service's name: «саунд», «sound», «саундкла». The core asks the plugin again and again while a
/// phrase is being said, so such a word is the name still on its way, not a title.
fn service_start(word: &str) -> bool {
    word.chars().count() >= 3 && SERVICE.iter().any(|name| name.starts_with(word))
}

/// Lowercase words without punctuation; the ways the recognizer writes SoundCloud become one word, «soundcloud».
fn words(phrase: &str) -> Vec<String> {
    let lowered = phrase.to_lowercase().replace('ё', "е");
    let plain: String = lowered.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { ' ' }).collect();
    let tokens: Vec<String> = plain.split_whitespace().map(|w| w.trim_matches('-').to_owned()).filter(|w| !w.is_empty()).collect();
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let w = tokens[i].as_str();
        // «Саунд-клауд», «sound-cloud»: one word with a hyphen.
        if w.contains('-') && is_service(&w.replace('-', "")) {
            out.push("soundcloud".to_owned());
            i += 1;
            continue;
        }
        // «Саунд клауд», «сауд клауд», «sound cloud»: two words. Not «саундклауд тест»: a name that is whole already
        // does not swallow the next word as its case ending.
        if let Some(next) = tokens.get(i + 1) {
            if !is_service(w) && !is_service(next) && is_service(&format!("{w}{next}")) {
                out.push("soundcloud".to_owned());
                i += 2;
                continue;
            }
            // «Саунд кла уд», «сау нд клауд»: three pieces, the first two the start of the name. Heard on the speaker
            // 04.12 with core 0.10.30, which glues ChatGPT's pieces as they come, so the spaces are ChatGPT's own:
            // «включи русский рэп на саунд кла уд» was a search for «русский рэп кла уд».
            let start = format!("{w}{next}");
            if !is_service(w) && service_start(&start) {
                match tokens.get(i + 2) {
                    Some(third) if !is_service(third) && is_service(&format!("{start}{third}")) => {
                        out.push("soundcloud".to_owned());
                        i += 3;
                        continue;
                    }
                    // «…на саунд кла»: the rest of the name is still on its way, not a word of the title.
                    None => {
                        out.push("soundcloud".to_owned());
                        i += 2;
                        continue;
                    }
                    Some(_) => {}
                }
            }
        }
        // «Что -нибудь», «что то»: the recognizer splits «что-нибудь» at its hyphen (heard on the speaker 03.12:
        // «включи что -нибудь» of «…спокойное на саундклауд» was searched as a title).
        if matches!(w, "нибудь" | "либо" | "то") && out.last().is_some_and(|p| INDEFINITE_STEMS.contains(&p.as_str())) {
            let joined = format!("{}-{w}", out.pop().unwrap_or_default());
            out.push(joined);
            i += 1;
            continue;
        }
        let after_preposition = out.last().is_some_and(|p| PREPOSITIONS.contains(&p.as_str()));
        // «На sound», «на клауде»: the recognizer cut the name short, or heard only its half.
        let half = after_preposition
            && (matches!(w, "sound" | "саунд" | "саун" | "сауд") || w.starts_with("клауд") || w.starts_with("cloud"));
        out.push(if half || is_service(w) { "soundcloud".to_owned() } else { w.to_owned() });
        i += 1;
    }
    out
}

/// Verbs of a request to play, when the service is named: then even «найди» and «давай» are about SoundCloud.
const PLAY_VERBS: &[&str] = &[
    "включи", "включай", "поставь", "запусти", "играй", "врубай", "вруби", "найди", "давай", "сыграй", "заведи", "хочу", "открой",
    // The recognizer splits words: «включ и», «постав ь».
    "включ", "постав", "запуст", "найд", "завед",
];
/// Without the service's name only these: «давай поговорим», «хочу спать», «найди телефон» are not music.
const STRONG_VERBS: &[&str] = &["включи", "включай", "поставь", "запусти", "врубай", "вруби", "сыграй", "заведи", "включ", "постав", "запуст", "завед"];
/// Words in front of the title that are not part of it (swearing and the single letters of a split word included).
/// Inside a title they stay: «Песня про …», «… и …».
const FILLER: &[&str] = &[
    "пожалуйста", "мне", "ка", "музыку", "песню", "песни", "трек", "что-нибудь", "что-то", "что-либо", "какую-нибудь", "какое-нибудь", "какой-нибудь",
    "какие-нибудь", "какую-то", "какое-то", "какой-то", "какие-то", "свою", "свои", "мою", "мои", "мой", "свой", "любую",
    "блядь", "бляд", "блин", "ну", "короче", "слушай", "эй", "ладно", "щас", "ща", "быстро", "и", "ь", "а",
];
const PREPOSITIONS: &[&str] = &["на", "в", "из", "с", "со", "через", "по"];
/// A phrase that starts with one of these is a question, not a title.
const QUESTION_STARTS: &[&str] = &["который", "которое", "сколько", "почему", "зачем", "можешь", "можно", "умеешь"];
/// These start a question only before one of `QUESTION_PAIRS`: «что ты умеешь», «что это», but «Кто ТАМ?» and «Как на
/// войне» are titles.
const QUESTION_WORDS: &[&str] = &["что", "как", "кто", "где", "когда", "какой", "какая", "какое", "какие", "чем"];
const QUESTION_PAIRS: &[&str] = &["ты", "вы", "тебя", "вас", "это", "такое", "дела", "сегодня", "завтра", "сейчас", "у"];

fn question(words: &[&str]) -> bool {
    match words {
        [first, second, ..] if QUESTION_WORDS.contains(first) => QUESTION_PAIRS.contains(second),
        [first, ..] => QUESTION_STARTS.contains(first),
        [] => false,
    }
}
/// A phrase that ends on one of these is still being said: the core hands over every version of it that has stood
/// still for a moment, and over music the recognizer lags. Heard on the speaker 02.12: «включи кто» of «включи кто
/// там на саундклауд» played Zemfira's «Кто?». A title ending on one of them needs the service named after it.
const UNFINISHED: &[&str] = &[
    "что", "как", "кто", "где", "когда", "куда", "откуда", "какой", "какая", "какое", "какие", "какую", "чей", "чья", "чем", "почему", "зачем",
    "на", "в", "во", "из", "с", "со", "через", "по", "к", "ко", "о", "об", "про", "для", "от", "до", "под", "над", "за", "у", "без", "при",
    "и", "а", "но", "или", "ли", "эту", "этот", "эти", "ту", "тот", "те", "еще", "самую", "самый",
    // «Включи моё…» of «включи моё любимое» played «трогай моё сердце» (heard on the speaker 02.12, 0.0.17).
    "мое", "мой", "моя", "мою", "мои", "моих", "твое", "твой", "твоя", "твою", "твои", "свое", "свой", "своя", "свою", "свои", "наше", "наш",
    "наша", "нашу", "наши", "ваше", "ваш", "ваша", "вашу", "ваши",
];

/// Also unfinished: the start of a genre's name of more words («включи русский» of «…русский рэп»).
fn unfinished(query: &[&str]) -> bool {
    query.last().is_some_and(|w| UNFINISHED.contains(w)) || crate::pick::genre_begun(&query.join(" "))
}

/// The words that «-нибудь», «-то», «-либо» are split off of.
const INDEFINITE_STEMS: &[&str] = &["что", "кто", "чего", "кого", "какую", "какой", "какое", "какая", "какие", "где", "куда", "когда", "как"];

/// «Что-нибудь», «какую-то»: a phrase that ends on one of these goes on («…спокойное», «…грустную»).
fn indefinite(word: &str) -> bool {
    word.split_once('-').is_some_and(|(stem, end)| INDEFINITE_STEMS.contains(&stem) && matches!(end, "нибудь" | "то" | "либо"))
}

/// Words that answer «Что включить?» with «nothing».
const NEVER_MIND: &[&str] = &["нет", "ничего", "отмена", "отмени", "забудь", "неважно", "не", "стоп", "хватит", "отбой", "замолчи", "тихо", "спасибо"];
/// Asking for the volume is not asking for a track: the core, Alice or the panel handle it.
const VOLUME_WORDS: &[&str] = &["громче", "погромче", "тише", "потише", "громкость", "громкости", "звук"];

/// The longest title taken without the service's name: a longer one is a command in disguise.
const MAX_LOOSE_WORDS: usize = 8;
/// The longest answer to «Что включить?».
const MAX_ANSWER_WORDS: usize = 6;

/// After the plugin was used, a bare «включи X» is ours this long.
const RECENT: Duration = Duration::from_secs(90);
/// After «Что включить в SoundCloud?» the next phrase is its answer this long, even without «включи».
const AWAIT: Duration = Duration::from_secs(60);

/// What the plugin knows about itself when a phrase comes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Context {
    /// Its own music is on (playing, paused, or a search for it is on its way): the short words «пауза» and
    /// «дальше» are ours, and so is a bare «включи X».
    pub playing: bool,
    /// It was used a moment ago: a bare «включи X» is ours. The recognizer often cuts the phrase before «на
    /// саундклауд», and the next request is often from the same place.
    pub recent: bool,
    /// It has just asked «Что включить?»: a bare title is the answer.
    pub awaiting: bool,
    /// A profile is set in the settings: «моё любимое» is the plugin's even before it is used.
    pub likes: bool,
    /// Its queue was kept a moment ago (stopped, or the plugin restarted by an update): a bare «продолжи» is ours.
    pub kept: bool,
}

/// When the plugin was last used and last asked what to play; the source of `Context::recent` and `awaiting`.
#[derive(Debug, Default)]
pub struct Memory {
    used: Option<Instant>,
    asked: Option<Instant>,
}

impl Memory {
    pub fn context(&self, playing: bool) -> Context {
        let within = |at: Option<Instant>, span: Duration| at.is_some_and(|t| t.elapsed() < span);
        Context { playing, recent: within(self.used, RECENT), awaiting: within(self.asked, AWAIT), likes: false, kept: false }
    }

    /// A request was handled (played, paused, stopped...): the question «Что включить?» is answered.
    pub fn used(&mut self) {
        self.used = Some(Instant::now());
        self.asked = None;
    }

    /// «Что включить в SoundCloud?» was asked.
    pub fn asked(&mut self) {
        self.used = Some(Instant::now());
        self.asked = Some(Instant::now());
    }
}

/// What a phrase said to Alice asks of the plugin's music while it plays: Alice hears through music when «Джарвис»
/// does not. «Стоп» and «хватит» alone stop it, the way they stop Alice's own music; «выключи свет» is not about it.
pub fn alice_command(phrase: &str) -> Option<Voice> {
    const STOP_ALONE: &[&str] = &["стоп", "stop", "хватит", "выключи", "выключись", "останови", "остановись", "отключи", "замолчи", "тихо", "отбой", "довольно"];
    let words = words(phrase);
    let meant: Vec<&str> = words.iter().map(String::as_str).filter(|w| !FILLER.contains(w) && *w != "алиса").collect();
    if !meant.is_empty() && meant.len() <= 2 && meant.iter().all(|w| STOP_ALONE.contains(w)) {
        return Some(Voice::Stop);
    }
    // Seeking, repeat, «похожее», «перемешай» said to Alice are hers: her player has them too.
    match control(&words) {
        Some(Voice::Status | Voice::Seek { .. } | Voice::Repeat(_) | Voice::Related | Voice::Shuffle) | None => None,
        some => some,
    }
}

/// The phrase names SoundCloud (in any spelling): whoever hears it knows the source.
pub fn names_service(phrase: &str) -> bool {
    words(phrase).iter().any(|w| w == "soundcloud")
}

pub fn parse(phrase: &str, ctx: Context) -> Option<Voice> {
    let words = words(phrase);
    if words.is_empty() {
        return None;
    }
    if words.iter().any(|w| w == "soundcloud") {
        return liked(&words, LIKED).or_else(|| fresh(&words, FRESH)).or_else(|| with_service(&words));
    }
    // Without the service's name: the short controls while the plugin's own music is on, «моё любимое», then a
    // request to play while it is the one in use, then the answer to «Что включить?».
    if ctx.playing {
        if let Some(control) = control(&words) {
            return Some(control);
        }
    }
    // The queue was kept a moment ago: «(Джарвис,) продолжи (музыку)» goes on with it, «продолжи рассказ» is not ours.
    if ctx.kept && !ctx.playing && control(&words) == Some(Voice::Resume) && words.iter().all(|w| FILLER.contains(&w.as_str()) || CONTROL_WORDS.contains(&w.as_str())) {
        return Some(Voice::Resume);
    }
    // «Мои лайки» may be YouTube's: without the service's name only the plugin's own phrase, unless it is in use.
    if ctx.playing || ctx.recent {
        if let Some(liked) = liked(&words, LIKED).or_else(|| fresh(&words, FRESH)) {
            return Some(liked);
        }
    } else if ctx.likes {
        if let Some(liked) = liked(&words, LIKED_OWN).or_else(|| fresh(&words, FRESH_OWN)) {
            return Some(liked);
        }
    }
    if ctx.playing || ctx.recent || ctx.awaiting {
        if let Some(play) = loose_play(&words) {
            return Some(play);
        }
    }
    if ctx.awaiting { answer(&words) } else { None }
}

/// Words that make a «включи …» Alice's (or YouTube's, or the home's): a lamp, a channel, a room. A title that holds
/// one of them is lost to SoundCloud without the service's name; naming it fixes that.
const ALICE_STEMS: &[&str] = &[
    "ламп", "люстр", "торшер", "розетк", "кондицион", "кондей", "кондер", "телевиз", "телик", "радио", "новост", "погод", "будильник", "таймер",
    "напомин", "громкост", "яркост", "режим", "увлажнит", "очистит", "пылесос", "пылик", "робот", "чайник", "кофеварк", "холодильник", "обогрев",
    "отоплен", "вентилятор", "вытяжк", "водонагрев", "бойлер", "стиральн", "посудомо", "духовк", "мультиварк", "термостат", "датчик", "температур",
    "влажност", "подсветк", "гирлянд", "ночник", "лент", "сценари", "штор", "занавес", "приставк", "фильм", "сериал", "мульт", "кино", "канал",
    "комнат", "кухн", "спальн", "гостин", "детск", "коридор", "прихож", "колонк", "станци", "микрофон", "блютуз", "bluetooth", "яндекс", "алис",
    "подкаст", "аудиокниг", "сказк", "ютуб", "ютьюб", "youtube",
];
/// The same for short words, which must match whole («тв», but not «твои»).
const ALICE_WORDS: &[&str] = &["тв", "фм", "fm", "эфир", "свет", "света", "свету", "светом", "бра", "звук", "вайфай", "wifi"];

fn alices(words: &[&str]) -> bool {
    words.iter().any(|w| ALICE_WORDS.contains(w) || ALICE_STEMS.iter().any(|stem| w.starts_with(stem)))
}

/// «Моё любимое», «мои лайки», «любимое вперемешку» once the verbs, «мне», «мои», «песни» and the service's name are
/// left out.
const LIKED: &[&str] = &[
    "мое любимое", "любимое", "любимые", "любимые треки", "любимую", "мое избранное", "избранное", "лайки", "лайкнутые", "понравившиеся",
    "понравившиеся треки",
];
/// The phrases that are the plugin's even when it is not in use (a profile is set): the core takes «мои лайки» for
/// YouTube's.
const LIKED_OWN: &[&str] = &["мое любимое", "мое избранное"];
/// Words that ask for a random order: «вперемешку», «в случайном порядке».
const SHUFFLE: &[&str] = &["вперемешку", "перемешай", "перемешать", "рандом", "рандомно", "шафл", "shuffle", "случайном", "случайно"];

/// «(Включи) моё любимое (вперемешку) (на саундклауд)»: one of `phrases` once the rest is left out.
fn liked(words: &[String], phrases: &[&str]) -> Option<Voice> {
    let mut shuffle = false;
    let mut rest: Vec<&str> = Vec::new();
    // «Включи-ка»: the parts of a word with a hyphen one by one.
    for w in words.iter().flat_map(|w| w.split('-')).filter(|w| !w.is_empty()) {
        if SHUFFLE.contains(&w) {
            shuffle = true;
        } else if !(PLAY_VERBS.contains(&w) || FILLER.contains(&w) || PREPOSITIONS.contains(&w) || matches!(w, "soundcloud" | "порядке" | "порядок")) {
            rest.push(w);
        }
    }
    phrases.contains(&rest.join(" ").as_str()).then_some(Voice::PlayLiked { shuffle })
}

/// «Новинки», «новинки моих подписок», «новое от подписок» once the verbs, «мои», «от», «из» and the service's name
/// are left out.
const FRESH: &[&str] = &[
    "новинки", "новинки подписок", "новое подписок", "новые треки", "новые треки подписок", "свежее", "свежее подписок", "подписки", "новинки подписки",
];
/// The ones that are the plugin's even when it is not in use (a profile is set): «включи новинки» alone may be
/// Alice's or YouTube's, «подписки» too.
const FRESH_OWN: &[&str] = &["новинки подписок", "новое подписок", "новые треки подписок", "свежее подписок"];

/// «(Включи) новинки (моих) подписок (на саундклауд)»: one of `phrases` once the rest is left out.
fn fresh(words: &[String], phrases: &[&str]) -> Option<Voice> {
    let rest: Vec<&str> = words
        .iter()
        .flat_map(|w| w.split('-'))
        .filter(|w| !w.is_empty() && !(PLAY_VERBS.contains(w) || FILLER.contains(w) || PREPOSITIONS.contains(w)))
        .filter(|w| !matches!(*w, "soundcloud" | "от" | "моих" | "у"))
        .collect();
    phrases.contains(&rest.join(" ").as_str()).then_some(Voice::PlayFresh)
}

/// The core's request to play (`play_music`) asks for «новинки» of the subscriptions.
pub fn fresh_query(query: &str) -> bool {
    fresh(&words(query), FRESH).is_some()
}

/// Words of a request for music of the plugin's own choice that do not say which: «подбери сам», «что-нибудь
/// интересное из моих рекомендаций», «на свой вкус», «что-то послушать» (`FILLER` and the verbs are left out too).
const WISH_WORDS: &[&str] = &[
    "подбери", "выбери", "предложи", "порекомендуй", "посоветуй", "сам", "сама", "сами", "самому", "послушать", "интересное", "интересненькое",
    "хорошее", "рекомендации", "рекомендаций", "рекомендациях", "рекомендацию", "рекомендованное", "рекомендуемое", "моих", "моей", "моя", "вкус",
    "усмотрение", "свое", "твое", "ваше", "твой", "ваш", "чтобы", "болтало", "фоне", "треки", "музыка", "музыки", "музычку", "soundcloud",
];

/// What a request for music of the plugin's own choice (YaJarvis's `propose`) says about it: «спокойное» of
/// «что-нибудь спокойное», «linkin park» of «включи что-нибудь из Linkin Park»; empty for «подбери сам», «мои
/// рекомендации», «что-то интересное». Lowercase.
pub fn wish(query: &str) -> String {
    let words = words(query);
    let rest: Vec<&str> =
        words.iter().map(String::as_str).filter(|w| !(PLAY_VERBS.contains(w) || FILLER.contains(w) || WISH_WORDS.contains(w))).collect();
    // «Из» of «из моих рекомендаций», «на» of «на свой вкус» are left at the edges; inside they belong to the wish.
    let edge = |w: &&str| PREPOSITIONS.contains(w) || *w == "от";
    let start = rest.iter().position(|w| !edge(w)).unwrap_or(rest.len());
    let end = rest.iter().rposition(|w| !edge(w)).map_or(start, |i| i + 1);
    rest[start..end.max(start)].join(" ")
}

/// «Включи тбили» with no service name, while the plugin is the one in use.
fn loose_play(words: &[String]) -> Option<Voice> {
    let start = words.iter().position(|w| !FILLER.contains(&w.as_str()))?;
    if !STRONG_VERBS.contains(&words[start].as_str()) {
        return None;
    }
    let query: Vec<&str> = words[start..].iter().map(String::as_str).skip_while(|w| STRONG_VERBS.contains(w) || FILLER.contains(w)).collect();
    // «Включи саунд…»: the service's name is still being said; «включи кто…»: the title is.
    if query.is_empty() || query.len() > MAX_LOOSE_WORDS || alices(&query) || query.iter().any(|w| service_start(w)) || unfinished(&query) {
        return None;
    }
    Some(Voice::Play { query: query.join(" "), kind: "any" })
}

/// «Тбили» in answer to «Что включить в SoundCloud?»: a short phrase that is neither a command nor a question.
fn answer(words: &[String]) -> Option<Voice> {
    let query: Vec<&str> = words.iter().map(String::as_str).skip_while(|w| FILLER.contains(w)).collect();
    let first = *query.first()?;
    if query.len() > MAX_ANSWER_WORDS
        || question(&query)
        || unfinished(&query)
        || NEVER_MIND.contains(&first)
        || PLAY_VERBS.contains(&first)
        || control(words).is_some()
        || alices(&query)
        || query.iter().any(|w| VOLUME_WORDS.contains(w) || service_start(w))
    {
        return None;
    }
    Some(Voice::Play { query: query.join(" "), kind: "any" })
}

/// A phrase that names SoundCloud: «включи на саундклауд тбили», «включи тбили на саундклауде», «саундклауд тбили»,
/// «поставь саундклауд на паузу». Only a request to play or a control: «что такое саундклауд» or «сделай саундклауд
/// погромче» are the core's.
fn with_service(words: &[String]) -> Option<Voice> {
    if words.iter().any(|w| VOLUME_WORDS.contains(&w.as_str())) {
        return None;
    }
    // «Саундклауд, перемотай на минуту вперёд»: the words of a queue command are not a title.
    if let Some(queue) = queue_control(words) {
        return Some(queue);
    }
    let mut kind = "any";
    let mut verb = false;
    let mut query: Vec<&str> = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let w = w.as_str();
        if w == "soundcloud" {
            continue;
        }
        if query.is_empty() && (PLAY_VERBS.contains(&w) || FILLER.contains(&w)) {
            verb |= PLAY_VERBS.contains(&w);
            continue;
        }
        match w {
            "альбом" | "альбома" => {
                kind = "album";
                continue;
            }
            "плейлист" | "плейлиста" => {
                kind = "playlist";
                continue;
            }
            "исполнителя" | "артиста" | "группу" => {
                kind = "artist";
                continue;
            }
            _ => {}
        }
        // A preposition right before or right after the service name belongs to it: «на саундклауд».
        let near_service = words.get(i + 1).is_some_and(|n| n == "soundcloud") || (i > 0 && words[i - 1] == "soundcloud");
        if PREPOSITIONS.contains(&w) && near_service {
            continue;
        }
        query.push(w);
    }
    while query.last() == Some(&"пожалуйста") {
        query.pop();
    }
    // «Следующий трек на саундклауд»: only control words left, no title.
    let title = query.iter().filter(|w| !CONTROL_WORDS.contains(w)).count();
    if title == 0 {
        if let Some(c) = control(words) {
            return Some(c);
        }
    }
    // «Саундклауд тбили», «на саундклауде тбили»: the service first, then the title.
    let first = words.iter().position(|w| !FILLER.contains(&w.as_str()) && !PREPOSITIONS.contains(&w.as_str()));
    let service_first = first.is_some_and(|i| words[i] == "soundcloud");
    if !verb && !service_first {
        return None;
    }
    // «Саундклауд, включи что-нибудь…»: what kind of «something» is still being said.
    if words.last().is_some_and(|w| indefinite(w)) {
        return None;
    }
    // The service's name alone is the start of a command («саундклауд, дальше»): ChatGPT sends its pieces about
    // every 200 ms, and taking «саунд клауд» at once closes the conversation before «дальше» arrives. Only with a
    // verb («включи саундклауд») nothing else is to come.
    if query.is_empty() {
        return verb.then_some(Voice::PlayWhat);
    }
    if query == ["тест"] {
        return Some(Voice::SelfTest);
    }
    if question(&query) {
        return None;
    }
    // «Саундклауд, включи кто…»: the title after the service's name is still being said. «Включи кто на
    // саундклауд» is whole.
    if words.last().is_some_and(|w| w != "soundcloud") && unfinished(&query) {
        return None;
    }
    Some(Voice::Play { query: query.join(" "), kind })
}

const CONTROL_WORDS: &[&str] = &[
    "пауза", "паузу", "паузе", "продолжи", "продолжай", "продолжить", "возобнови", "дальше", "следующий", "следующая", "следующее", "предыдущий",
    "предыдущая", "предыдущее", "назад", "стоп", "останови", "остановить", "выключи", "отключи", "заглуши", "трек", "песню", "музыку", "музыка",
    "песня", "плеер", "что", "играет", "сейчас", "скип", "пропусти", "переключи", "приостанови",
];

/// How far «перемотай вперёд» goes when no time is said.
const SEEK_SECS: i64 = 30;

/// Seconds in «на минуту», «на 30 секунд», «на полторы минуты», «двадцать пять секунд»; `None` when no time is said.
fn amount(words: &[String]) -> Option<i64> {
    let number = |w: &str| -> Option<f64> {
        Some(match w {
            "одну" | "один" | "одна" => 1.0,
            "две" | "два" => 2.0,
            "три" => 3.0,
            "четыре" => 4.0,
            "пять" => 5.0,
            "десять" => 10.0,
            "пятнадцать" => 15.0,
            "двадцать" => 20.0,
            "тридцать" => 30.0,
            "сорок" => 40.0,
            "пятьдесят" => 50.0,
            "полторы" => 1.5,
            _ => w.parse().ok()?,
        })
    };
    let mut count: Option<f64> = None;
    for w in words.iter().map(String::as_str) {
        if w == "полминуты" {
            return Some(30);
        }
        if let Some(n) = number(w) {
            count = Some(count.unwrap_or(0.0) + n);
            continue;
        }
        let unit = if w.starts_with("сек") {
            1.0
        } else if w.starts_with("мин") {
            60.0
        } else {
            count = None;
            continue;
        };
        return Some((count.unwrap_or(1.0) * unit).round() as i64);
    }
    None
}

/// «Перемотай на минуту вперёд / назад / в начало», «повтори этот трек», «выключи повтор», «включи похожее»,
/// «перемешай»: the queue of the plugin's music.
fn queue_control(words: &[String]) -> Option<Voice> {
    let has = |w: &str| words.iter().any(|x| x == w);
    let any = |list: &[&str]| list.iter().any(|w| has(w));
    let starts = |p: &str| words.iter().any(|x| x.starts_with(p));
    let joined = words.join(" ");
    // Seeking; «перемотай на следующий трек» is «дальше».
    let seek = ["перемота", "перемоти", "промота", "промоти", "отмота", "отмоти", "мотани", "мотни"].iter().any(|p| starts(p));
    if seek && !starts("следующ") && !starts("предыдущ") {
        if any(&["начало", "начала", "сначала"]) {
            return Some(Voice::Seek { secs: 0, from_start: true });
        }
        let back = has("назад") || starts("отмот");
        let secs = amount(words).unwrap_or(SEEK_SECS);
        return Some(Voice::Seek { secs: if back { -secs } else { secs }, from_start: false });
    }
    if ["трек сначала", "песню сначала", "трек с начала", "песню с начала", "с начала трека", "с начала песни"].iter().any(|p| joined.contains(p)) {
        return Some(Voice::Seek { secs: 0, from_start: true });
    }
    // Repeat: «повтори» alone may be «повтори, что сказал» — the model's.
    let repeat_noun = any(&["повтор", "повтора", "повтору", "повторе"]);
    if (repeat_noun || starts("повторя")) && any(&["выключи", "отключи", "убери", "без", "хватит", "не", "отмени"]) {
        return Some(Voice::Repeat(false));
    }
    if repeat_noun || (any(&["повтори", "повторяй"]) && any(&["трек", "песню", "эту", "этот", "его", "ее"])) {
        return Some(Voice::Repeat(true));
    }
    if starts("похож") {
        return Some(Voice::Related);
    }
    // «Перемешай (очередь)», «включи вперемешку»; not «моё любимое вперемешку». The recognizer splits a long word
    // («Перемеш ай», heard on the speaker 03.12): what is left besides the queue's words is joined before comparing.
    let rest: String = words
        .iter()
        .map(String::as_str)
        .filter(|w| {
            !(PLAY_VERBS.contains(w) || FILLER.contains(w) || PREPOSITIONS.contains(w))
                && !matches!(*w, "очередь" | "треки" | "песни" | "все" | "soundcloud" | "порядке" | "порядок" | "сделай")
        })
        .collect();
    if SHUFFLE.contains(&rest.as_str()) {
        return Some(Voice::Shuffle);
    }
    None
}

/// «Пауза», «продолжи», «дальше», «назад», «останови музыку», «что играет», and the queue commands.
fn control(words: &[String]) -> Option<Voice> {
    if let Some(queue) = queue_control(words) {
        return Some(queue);
    }
    let has = |w: &str| words.iter().any(|x| x == w);
    let any = |list: &[&str]| list.iter().any(|w| has(w));
    let joined = words.join(" ");
    if any(&["пауза", "паузу", "паузе", "пауз"]) || joined.contains("приостанови") {
        return Some(Voice::Pause);
    }
    if any(&["продолжи", "продолжай", "продолжить", "возобнови", "возобновить", "продолжение"]) {
        return Some(Voice::Resume);
    }
    if any(&["следующий", "следующая", "следующее", "дальше", "скип", "пропусти", "переключи"]) || joined.contains("другую песню") || joined.contains("другой трек") {
        return Some(Voice::Next);
    }
    if any(&["предыдущий", "предыдущая", "предыдущее", "назад", "прошлый", "прошлую"]) {
        return Some(Voice::Previous);
    }
    if joined.contains("что играет") || joined.contains("что сейчас играет") || joined.contains("как называется") || joined.contains("что это за песня") || joined.contains("что за песня") {
        return Some(Voice::Status);
    }
    // «Стоп» alone ends the conversation, it is the core's; the music stops only when it is named.
    if any(&["останови", "остановить", "выключи", "отключи", "заглуши", "стоп"]) && any(&["музыку", "музыка", "песню", "трек", "саундклауд", "soundcloud", "плеер"]) {
        return Some(Voice::Stop);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `playing`: the plugin's music is on, and so it has been used just now.
    fn parse(phrase: &str, playing: bool) -> Option<Voice> {
        super::parse(phrase, Context { playing, recent: playing, ..Context::default() })
    }

    /// Used a moment ago, nothing plays now.
    fn parse_recent(phrase: &str) -> Option<Voice> {
        super::parse(phrase, Context { recent: true, ..Context::default() })
    }

    /// Just asked «Что включить в SoundCloud?».
    fn parse_answer(phrase: &str) -> Option<Voice> {
        super::parse(phrase, Context { recent: true, awaiting: true, ..Context::default() })
    }

    fn play(query: &str) -> Option<Voice> {
        Some(Voice::Play { query: query.into(), kind: "any" })
    }

    #[test]
    fn what_a_request_for_the_plugins_own_choice_says() {
        for nothing in [
            "что-нибудь интересное из моих рекомендаций",
            "Включи что-нибудь интересное из моих рекомендаций",
            "мои рекомендации",
            "рекомендации",
            "подбери сам",
            "включи на свой вкус",
            "что-то интересное",
            "включи что-нибудь послушать",
            "что -нибудь на SoundCloud",
            "включи что-нибудь, чтобы болтало на фоне",
            "подбери мне музыку на твой вкус",
        ] {
            assert_eq!(wish(nothing), "", "{nothing}");
        }
        assert_eq!(wish("что-нибудь спокойное"), "спокойное");
        assert_eq!(wish("Включи что-нибудь из Linkin Park"), "linkin park");
        assert_eq!(wish("подбери музыку для сна"), "для сна");
        assert_eq!(wish("подбери рок на русском"), "рок на русском", "a preposition inside stays");
        assert_eq!(wish("что-нибудь из моих рекомендаций в стиле техно"), "стиле техно");
    }

    #[test]
    fn the_name_of_the_service_in_any_spelling() {
        for phrase in [
            "включи на саундклауд тбили",
            "Включи на Sound Cloud Тбили",
            "включи на саунд клауд тбили.",
            "включи на саунд-клауд тбили",
            "включи на sound-cloud тбили",
            "включи тбили на саундклауде",
            "включи тбили на саундклаут",
            "включи тбили на саунклауде",
            "включи тбили на сауд клауд",
            "включи тбили на soundclown",
            "включи тбили на SoundCloud",
            "включи на клауде тбили",
            "саундклауд тбили",
            "поставь в саундклауде тбили пожалуйста",
            "включи мне на саунд клауд песню тбили",
        ] {
            assert_eq!(parse(phrase, false), play("тбили"), "{phrase}");
        }
    }

    #[test]
    fn words_near_the_name_are_not_it() {
        for word in ["саундтрек", "скаут", "сандалии", "клаустрофобия", "sound", "cloud", "клауд"] {
            assert!(!is_service(word), "{word}");
        }
        // «Sound» without a preposition is not the service.
        assert_eq!(parse("включи sound of silence", false), None);
    }

    #[test]
    fn titles_with_several_words_and_prepositions_of_their_own() {
        assert_eq!(parse("включи на саундклауд ленинград в питере пить", false), play("ленинград в питере пить"));
        assert_eq!(parse("включи с саундклауда кино группа крови", false), play("кино группа крови"));
    }

    #[test]
    fn albums_playlists_and_artists() {
        assert_eq!(parse("включи на саундклауд альбом нирвана", false), Some(Voice::Play { query: "нирвана".into(), kind: "album" }));
        assert_eq!(parse("включи плейлист ночной драйв на саундклауд", false), Some(Voice::Play { query: "ночной драйв".into(), kind: "playlist" }));
        assert_eq!(parse("включи на саундклауд исполнителя тбили", false), Some(Voice::Play { query: "тбили".into(), kind: "artist" }));
    }

    #[test]
    fn a_recognizer_that_splits_and_cuts_words() {
        // Heard on the speaker: «Бляд ь, включ и SoundCloud» and «включи на sound».
        assert_eq!(parse("бляд ь, включ и soundcloud", false), Some(Voice::PlayWhat));
        assert_eq!(parse("включи на sound", false), Some(Voice::PlayWhat));
        assert_eq!(parse("включ и на саунд клауд тбили", false), play("тбили"));
        assert_eq!(parse("включи тбили на саунд", false), play("тбили"));
    }

    #[test]
    fn no_title_asks_what() {
        assert_eq!(parse("включи саундклауд", false), Some(Voice::PlayWhat));
        assert_eq!(parse("включи на саунд клауд", false), Some(Voice::PlayWhat));
    }

    #[test]
    fn the_services_name_alone_waits_for_the_command() {
        // Heard on the speaker 03.12 (raw pieces of ChatGPT: «Саунд», «клауд» 200 ms apart): «Джарвис, саундклауд,
        // дальше» three times ended as «саунд клауд» → «Продолжаю.», and «дальше» never came.
        for phrase in ["саундклауд", "саунд клауд", "soundcloud,", "саундкла уд", "ну саундклауд"] {
            assert_eq!(parse(phrase, true), None, "{phrase}");
            assert_eq!(parse(phrase, false), None, "{phrase}");
        }
        assert_eq!(parse("саунд клауд дальше", true), Some(Voice::Next));
        assert_eq!(parse("саундкла уд продолжи", false), Some(Voice::Resume));
        assert_eq!(parse("саундклауд тбили", false), play("тбили"));
    }

    #[test]
    fn talk_about_the_service_is_not_a_request() {
        for phrase in [
            "что такое саундклауд",
            "сделай саундклауд погромче",
            "саундклауд потише",
            "у саундклауда есть подписка",
            "расскажи про саундклауд",
            "саундклауд что это",
            "мне нравится саундклауд",
        ] {
            assert_eq!(parse(phrase, false), None, "{phrase}");
        }
    }

    #[test]
    fn controls_only_while_the_plugins_music_is_on() {
        assert_eq!(parse("пауза", true), Some(Voice::Pause));
        assert_eq!(parse("поставь на паузу", true), Some(Voice::Pause));
        assert_eq!(parse("продолжи", true), Some(Voice::Resume));
        assert_eq!(parse("дальше", true), Some(Voice::Next));
        assert_eq!(parse("следующий трек", true), Some(Voice::Next));
        assert_eq!(parse("назад", true), Some(Voice::Previous));
        assert_eq!(parse("что сейчас играет", true), Some(Voice::Status));
        assert_eq!(parse("останови музыку", true), Some(Voice::Stop));
        assert_eq!(parse("выключи музыку", true), Some(Voice::Stop));
        // Not playing: not ours (YouTube's or Alice's «дальше»).
        for phrase in ["пауза", "дальше", "продолжи", "назад", "что сейчас играет", "останови музыку"] {
            assert_eq!(parse(phrase, false), None, "{phrase}");
            assert_eq!(parse_recent(phrase), None, "{phrase}");
        }
    }

    #[test]
    fn controls_with_the_service_name_work_any_time() {
        assert_eq!(parse("поставь саундклауд на паузу", false), Some(Voice::Pause));
        assert_eq!(parse("саундклауд пауза", false), Some(Voice::Pause));
        assert_eq!(parse("саундклауд дальше", false), Some(Voice::Next));
        assert_eq!(parse("следующий трек на саундклауд", false), Some(Voice::Next));
        assert_eq!(parse("что играет на саундклауде", false), Some(Voice::Status));
        assert_eq!(parse("выключи саундклауд", false), Some(Voice::Stop));
    }

    #[test]
    fn other_phrases_are_left_to_the_core() {
        for phrase in ["включи свет", "который час", "включи музыку на ютубе", "стоп", "", "   ", "расскажи анекдот"] {
            assert_eq!(parse(phrase, true), None, "{phrase}");
        }
    }

    #[test]
    fn a_bare_request_is_ours_only_while_the_plugin_is_in_use() {
        // Never used (or long ago): «включи тбили» is Alice's.
        assert_eq!(super::parse("включи тбили", Context::default()), None);
        // Used just now: the next «включи X» is the same place, even when the recognizer cut the service's name.
        assert_eq!(parse_recent("включи тбили"), play("тбили"));
        assert_eq!(parse_recent("поставь ленинград в питере пить"), play("ленинград в питере пить"));
        assert_eq!(parse_recent("ну блин включи тбили"), play("тбили"));
        assert_eq!(parse("включи тбили", true), play("тбили"));
        assert_eq!(parse("включи твои глаза", true), play("твои глаза"), "«тв» is a word of Alice's only whole");
    }

    #[test]
    fn conversation_is_not_taken_for_music() {
        for phrase in ["давай поговорим", "хочу спать", "найди мой телефон", "давай сыграем в города", "найди рецепт борща"] {
            assert_eq!(parse(phrase, true), None, "{phrase}");
            assert_eq!(parse_recent(phrase), None, "{phrase}");
        }
    }

    #[test]
    fn what_could_be_alices_stays_with_the_core_even_in_use() {
        for phrase in [
            "включи свет",
            "включи свет на кухне",
            "включи музыку на ютубе",
            "включи ютуб",
            "включи радио",
            "включи кондиционер",
            "включи вентилятор",
            "включи подсветку",
            "включи гирлянду",
            "включи телевизор",
            "включи тв",
            "включи первый канал",
            "включи режим кино",
            "включи звук",
            "включи музыку",
            "включи свою музыку",
            "включи что-нибудь",
            "включи",
            "расскажи анекдот",
            "дальше",
            "стоп",
            "сделай погромче",
        ] {
            assert_eq!(parse_recent(phrase), None, "{phrase}");
        }
        // A title that long is a command in disguise.
        assert_eq!(parse_recent("включи один два три четыре пять шесть семь восемь девять"), None);
    }

    #[test]
    fn the_answer_to_what_to_play() {
        assert_eq!(parse_answer("тбили"), play("тбили"));
        assert_eq!(parse_answer("ну кто там"), play("кто там"), "«Кто ТАМ?» is a band, not a question");
        assert_eq!(parse_answer("как на войне"), play("как на войне"));
        assert_eq!(parse("саундклауд кто там", false), play("кто там"));
        assert_eq!(parse_answer("ленинград в питере пить"), play("ленинград в питере пить"));
        assert_eq!(parse_answer("включи тбили"), play("тбили"));
        for phrase in ["нет", "ничего не надо", "отмена", "который час", "что ты умеешь", "включи свет", "свет", "погромче", "стоп"] {
            assert_eq!(parse_answer(phrase), None, "{phrase}");
        }
        // The question is not asked: a bare title is nobody's.
        assert_eq!(parse_recent("тбили"), None);
    }

    #[test]
    fn a_phrase_still_being_said_waits() {
        // Heard on the speaker 02.12 over the plugin's music: «включи кто» (and «включ и кто») of «включи кто там на
        // саундклауд» played Zemfira's «Кто?»; the rest never came.
        for phrase in ["включи кто", "включ и кто", "включи песню из", "поставь тбили и", "включи эту", "включи моё", "включи мое", "поставь свой"] {
            assert_eq!(parse(phrase, true), None, "{phrase}");
            assert_eq!(parse_recent(phrase), None, "{phrase}");
        }
        assert_eq!(parse_answer("кто"), None, "an answer to «Что включить?» can be cut too");
        assert_eq!(parse("саундклауд включи кто", false), None, "the title after the service's name");
        // The next versions of the phrase are taken.
        assert_eq!(parse("включи кто там", true), play("кто там"));
        assert_eq!(parse("включи кто там на саундклауд", true), play("кто там"));
        assert_eq!(parse("саундклауд включи кто там", false), play("кто там"));
        // The service's name after the title closes it.
        assert_eq!(parse("включи кто на саундклауд", false), play("кто"));
        // «Включи моё» waits for «любимое» (0.0.17 on the speaker played «трогай моё сердце»).
        assert_eq!(parse("включи моё любимое", true), Some(Voice::PlayLiked { shuffle: false }));
        assert_eq!(parse("включи моё сердце", true), play("мое сердце"));
    }

    #[test]
    fn my_playlist_by_name() {
        let playlist = |q: &str| Some(Voice::Play { query: q.into(), kind: "playlist" });
        assert_eq!(parse("саундклауд мой плейлист дорога", false), playlist("дорога"));
        assert_eq!(parse("включи на саундклауд мой плейлист дорога домой", false), playlist("дорога домой"));
        assert_eq!(parse("включи плейлист ночной драйв на саундклауд", false), playlist("ночной драйв"));
    }

    #[test]
    fn queue_commands() {
        let seek = |secs, from_start| Some(Voice::Seek { secs, from_start });
        // While the plugin's music plays, without the service's name.
        assert_eq!(parse("перемотай на минуту вперёд", true), seek(60, false));
        assert_eq!(parse("перемотай вперёд", true), seek(30, false), "no time said: 30 s");
        assert_eq!(parse("перемотай назад на 10 секунд", true), seek(-10, false));
        assert_eq!(parse("отмотай на полминуты", true), seek(-30, false));
        assert_eq!(parse("перемотай на полторы минуты", true), seek(90, false));
        assert_eq!(parse("промотай двадцать пять секунд", true), seek(25, false));
        assert_eq!(parse("перемотай в начало", true), seek(0, true));
        assert_eq!(parse("включи трек сначала", true), seek(0, true));
        assert_eq!(parse("перемотай на следующий трек", true), Some(Voice::Next));
        assert_eq!(parse("назад", true), Some(Voice::Previous), "«назад» alone is still the previous track");
        assert_eq!(parse("повтори этот трек", true), Some(Voice::Repeat(true)));
        assert_eq!(parse("поставь на повтор", true), Some(Voice::Repeat(true)));
        assert_eq!(parse("выключи повтор", true), Some(Voice::Repeat(false)));
        assert_eq!(parse("хватит повторять", true), Some(Voice::Repeat(false)));
        assert_eq!(parse("повтори", true), None, "«повтори» alone is the model's: what it said");
        assert_eq!(parse("включи похожее", true), Some(Voice::Related));
        assert_eq!(parse("перемешай очередь", true), Some(Voice::Shuffle));
        assert_eq!(parse("перемешай", true), Some(Voice::Shuffle));
        assert_eq!(parse("Перемеш ай", true), Some(Voice::Shuffle), "a word the recognizer split (heard on the speaker 03.12)");
        assert_eq!(parse("пере мешай очередь", true), Some(Voice::Shuffle));
        // With the service's name: queue commands, not titles.
        assert_eq!(parse("саундклауд перемотай на минуту вперёд", false), seek(60, false));
        assert_eq!(parse("включи на саундклауд похожее", false), Some(Voice::Related));
        assert_eq!(parse("саундклауд перемешай", false), Some(Voice::Shuffle));
        // Not the queue: the likes shuffled; Alice's own player has these.
        assert_eq!(parse("включи моё любимое вперемешку", true), Some(Voice::PlayLiked { shuffle: true }));
        assert_eq!(alice_command("Алиса, перемотай вперёд"), None);
        assert_eq!(alice_command("Алиса, включи похожее"), None);
        assert_eq!(alice_command("Алиса, перемешай"), None);
        assert_eq!(alice_command("Алиса, пауза"), Some(Voice::Pause), "her pause still pauses ours");
    }

    #[test]
    fn controls_come_before_a_bare_request() {
        assert_eq!(parse("включи дальше", true), Some(Voice::Next));
        assert_eq!(parse("поставь на паузу", true), Some(Voice::Pause));
    }

    #[test]
    fn the_test_phrase_in_any_spelling() {
        // Heard on the speaker 02.12: «Саунд клауд тест» was a search for «тест».
        for phrase in ["саундклауд тест", "Саунд клауд тест", "саунд-клауд тест", "sound cloud тест"] {
            assert_eq!(parse(phrase, false), Some(Voice::SelfTest), "{phrase}");
        }
        assert_eq!(parse("включи на саундклауд тест драйв", false), play("тест драйв"));
    }

    #[test]
    fn the_start_of_the_name_is_not_a_title() {
        // Heard on the speaker 02.12: after «Что включить?» the core handed over «саунд» of «саунд клауд тест»,
        // and the plugin played a track called «саунд».
        for phrase in ["саунд", "sound", "саундкла", "ну саунд"] {
            assert_eq!(parse_answer(phrase), None, "{phrase}");
        }
        assert_eq!(parse("включи саунд", true), None, "the name is still being said");
        assert_eq!(parse_answer("саундтрек к матрице"), play("саундтрек к матрице"), "a real word that starts alike");
    }

    #[test]
    fn the_name_in_three_pieces() {
        // Heard on the speaker 04.12 with core 0.10.30: «Включи русский рэп на Саунд кла уд» was a search for
        // «русский рэп кла уд».
        assert_eq!(parse("Включи русский рэп на Саунд кла уд", true), play("русский рэп"));
        assert_eq!(parse("включи тбили на сау нд клауд", false), play("тбили"));
        assert_eq!(parse("включи на саунд кла уде тбили", false), play("тбили"));
        assert_eq!(parse("саунд кла уд дальше", true), Some(Voice::Next));
        assert_eq!(parse("sound clo ud тест", false), Some(Voice::SelfTest));
        // The rest of the name is still on its way: the title before it is whole, the name alone waits.
        assert_eq!(parse("включи русский рэп на саунд кла", false), play("русский рэп"));
        for phrase in ["саунд кла уд", "саунд кла", "ну сау нд клауд"] {
            assert_eq!(parse(phrase, true), None, "{phrase}");
        }
        // Words that only start alike stay words of the title.
        assert_eq!(parse("включи на саундклауд саунд кино", false), play("саунд кино"));
    }

    #[test]
    fn what_said_to_alice_means_for_the_music() {
        // Heard by Alice on the speaker 02.12 while the plugin played: «Стоп», «Музыку останови».
        for phrase in ["Стоп", "Музыку останови", "хватит", "ну хватит", "выключи музыку", "стоп стоп", "останови"] {
            assert_eq!(alice_command(phrase), Some(Voice::Stop), "{phrase}");
        }
        assert_eq!(alice_command("Пауза"), Some(Voice::Pause));
        assert_eq!(alice_command("поставь на паузу"), Some(Voice::Pause));
        assert_eq!(alice_command("продолжи"), Some(Voice::Resume));
        assert_eq!(alice_command("Дальше"), Some(Voice::Next));
        assert_eq!(alice_command("включи следующий трек"), Some(Voice::Next));
        assert_eq!(alice_command("назад"), Some(Voice::Previous));
        for phrase in ["Выключи свет", "какая погода", "сделай тише", "что играет", "включи тбили", "таймер на пять минут", "выключи телевизор в спальне"] {
            assert_eq!(alice_command(phrase), None, "{phrase}");
        }
    }

    #[test]
    fn whether_the_phrase_names_the_service() {
        for phrase in ["включи тбили на SoundCloud", "включи тбили на sound", "саунд клауд тбили", "Саундкла уд"] {
            assert!(names_service(phrase), "{phrase}");
        }
        for phrase in ["включи тбили", "тбили", "включи саундтрек"] {
            assert!(!names_service(phrase), "{phrase}");
        }
    }

    #[test]
    fn my_favourites() {
        let liked = |shuffle| Some(Voice::PlayLiked { shuffle });
        let with_profile = |phrase: &str| super::parse(phrase, Context { likes: true, ..Context::default() });
        // With the service's name: any of the ways to say it.
        assert_eq!(parse("включи моё любимое на саундклауд", false), liked(false));
        assert_eq!(parse("саундклауд мои лайки", false), liked(false));
        assert_eq!(parse("включи на саундклауде любимое вперемешку", false), liked(true));
        assert_eq!(parse("поставь мои любимые треки с саундклауда в случайном порядке", false), liked(true));
        // A profile is set: the plugin's own phrase without the name, with or without «включи».
        assert_eq!(with_profile("включи моё любимое"), liked(false));
        assert_eq!(with_profile("моё любимое вперемешку"), liked(true));
        assert_eq!(with_profile("включи-ка мне моё избранное"), liked(false));
        // «Мои лайки» without the name may be YouTube's; without a profile the phrase is nobody's here.
        assert_eq!(with_profile("включи мои лайки"), None);
        assert_eq!(super::parse("включи моё любимое", Context::default()), None);
        // In use: the short forms too.
        assert_eq!(parse_recent("включи любимое"), liked(false));
        assert_eq!(parse("включи мои лайки вперемешку", true), liked(true));
        // Not a request for the likes.
        assert_eq!(with_profile("что моё любимое"), None);
        assert_eq!(parse("включи моё любимое кино на саундклауд", false), play("мое любимое кино"));
    }

    #[test]
    fn something_of_a_kind_is_said_to_the_end() {
        // Heard on the speaker 03.12: «включи что -нибудь» of «включи что-нибудь спокойное на саундклауд», twice,
        // while the music played; it was searched as a title and played «Когда-нибудь что-нибудь будет как я хочу».
        for phrase in ["включи что -нибудь", "включи что нибудь", "включи что-нибудь", "включи какую то", "саундклауд включи что-нибудь", "поставь на саундклауд что -нибудь"] {
            assert_eq!(parse(phrase, true), None, "{phrase}");
        }
        assert_eq!(parse("включи что -нибудь спокойное", true), play("спокойное"));
        assert_eq!(parse("включи что -нибудь спокойное на саундклауд", false), play("спокойное"));
        assert_eq!(parse("саундклауд включи какую-нибудь грустную музыку", false), play("грустную музыку"));
        // The service's name at the end: the phrase is whole, «something» there is a request for anything.
        assert_eq!(parse("включи что-нибудь на саундклауд", false), Some(Voice::PlayWhat));
    }

    #[test]
    fn the_start_of_a_genres_name_is_still_being_said() {
        // Heard on the speaker 03.12: «включи русский» of «включи русский рэп» while the music played, searched as a
        // title: «Русский размер».
        for phrase in ["включи русский", "саундклауд включи русский", "включи дип", "поставь драм н", "включи хип"] {
            assert_eq!(parse(phrase, true), None, "{phrase}");
        }
        assert_eq!(parse("включи русский рэп", true), play("русский рэп"));
        // The second try of 03.12: «рэп» was split, «включи русский рэ» came first.
        assert_eq!(parse("включи русский рэ", true), None);
        assert_eq!(parse("включи русский рэ п", true), play("русский рэ п"));
        assert_eq!(parse("включи русский рок", true), play("русский рок"));
        assert_eq!(parse("включи дип хаус", true), play("дип хаус"));
        // Not the start of a genre: a title.
        assert_eq!(parse("включи русский размер", true), play("русский размер"));
        assert_eq!(parse("включи deep purple", true), play("deep purple"));
    }

    #[test]
    fn the_newest_of_the_subscriptions() {
        let with_profile = |phrase: &str| super::parse(phrase, Context { likes: true, ..Context::default() });
        for phrase in ["включи новинки на саундклауд", "саундклауд новинки моих подписок", "поставь новое от подписок на soundcloud", "включи мои подписки на саундклауде"] {
            assert_eq!(parse(phrase, false), Some(Voice::PlayFresh), "{phrase}");
        }
        // A profile is set: the long phrase without the name; «включи новинки» alone may be Alice's.
        assert_eq!(with_profile("включи новинки моих подписок"), Some(Voice::PlayFresh));
        assert_eq!(with_profile("включи новое из подписок"), Some(Voice::PlayFresh));
        assert_eq!(with_profile("включи новинки"), None);
        assert_eq!(with_profile("включи подписки"), None);
        // In use: the short forms too.
        assert_eq!(parse_recent("включи новинки"), Some(Voice::PlayFresh));
        // A title with the words in it is a title.
        assert_eq!(parse("саундклауд новые треки linkin park", false), play("новые треки linkin park"));
        assert!(fresh_query("новинки подписок") && fresh_query("новинки") && !fresh_query("новинки кино"));
    }

    #[test]
    fn a_kept_queue_goes_on_with_a_bare_resume() {
        let kept = |phrase: &str| super::parse(phrase, Context { kept: true, ..Context::default() });
        for phrase in ["продолжи", "продолжи музыку", "ну продолжай", "продолжи песню"] {
            assert_eq!(kept(phrase), Some(Voice::Resume), "{phrase}");
        }
        // Not the music's.
        for phrase in ["продолжи рассказ", "продолжи мысль", "пауза", "дальше"] {
            assert_eq!(kept(phrase), None, "{phrase}");
        }
        // Nothing kept: «продолжи» is the core's or Alice's.
        assert_eq!(super::parse("продолжи", Context::default()), None);
        // The service named: always ours, kept or not (the plugin then says whether there is anything to go on with).
        assert_eq!(super::parse("саундклауд продолжи", Context::default()), Some(Voice::Resume));
    }

    #[test]
    fn memory_ages() {
        let mut m = Memory::default();
        assert_eq!(m.context(false), Context::default());
        m.asked();
        assert_eq!(m.context(false), Context { playing: false, recent: true, awaiting: true, likes: false, kept: false });
        m.used();
        assert_eq!(m.context(true), Context { playing: true, recent: true, awaiting: false, likes: false, kept: false }, "a request answers the question");
        m.used = Some(Instant::now() - RECENT - Duration::from_secs(1));
        m.asked = Some(Instant::now() - AWAIT - Duration::from_secs(1));
        assert_eq!(m.context(false), Context::default(), "long ago is not recent");
    }
}
