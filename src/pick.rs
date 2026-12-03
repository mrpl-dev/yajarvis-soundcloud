//! Whether a track is what was asked for, and whether a track SoundCloud calls related belongs with the rest.
//!
//! The search of SoundCloud finds something for any words, and Jarvis often mishears a name over music: a track is
//! played only when its title or author has at least half of the words asked for. A name is recognised in either
//! alphabet and a letter or two off, the way it is heard or spelt: «кино» is Kino, «рамштайн» Rammstein, «бульвар
//! депо» Boulevard Depo.
//!
//! Of what is found, the tracks with more of the words go first, and long recordings (mixes, sets, a five-hour
//! «Рамштайн») after the songs unless a mix is asked for.
//!
//! The tracks SoundCloud calls related are mostly the same circle of artists, with an odd one now and then (heard on
//! the speaker 02.12: «Fate Is a River» after «Кто ТАМ?»). Those in another alphabet than the seed and nearly all the
//! others are left out.

use crate::{sc::Track, voice::distance};

/// The share of the words asked for that a track must have.
const ENOUGH: f32 = 0.5;
/// Words of a request that name no track: «включи песню …», the model's «… song».
const NOT_A_NAME: &[&str] = &[
    "песня", "песню", "песни", "трек", "треки", "трека", "альбом", "альбома", "плейлист", "музыка", "музыку", "группы", "группу",
    "исполнителя", "артиста", "soundcloud", "саундклауд", "song", "track", "music", "the", "feat", "ft",
];
/// The related tracks are filtered by alphabet only when this share of them is in the seed's.
const MOSTLY: f32 = 0.75;
/// A recording longer than this is a mix, a set or a podcast, not a song.
const LONG_MS: u64 = 20 * 60 * 1000;
/// Words that ask for a long recording.
const ASKS_LONG: &[&str] = &["микс", "миксы", "сет", "сборник", "подкаст", "mix", "set", "podcast", "dj"];

/// Lowercase words of letters and digits.
fn words(s: &str) -> Vec<String> {
    let plain: String = s.to_lowercase().replace('ё', "е").chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    plain.split_whitespace().map(str::to_owned).collect()
}

/// A word in Latin letters, Cyrillic transliterated, and both folded the same way: what sounds alike is spelt
/// alike («rammstein» and «рамштайн» → «ramstein», «ramshtain»; one letter apart is left to `distance`).
fn latin(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        let t = match c {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'э' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' | 'ы' => "i",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "ts",
            'ч' => "ch",
            'ш' | 'щ' => "sh",
            'ъ' | 'ь' => "",
            'ю' => "iu",
            'я' => "ia",
            _ => {
                out.push(c);
                continue;
            }
        };
        out.push_str(t);
    }
    let folded = out
        .replace("ph", "f")
        .replace("kh", "h")
        .replace("ck", "k")
        .replace("ou", "u")
        .replace('c', "k")
        .replace('q', "k")
        .replace('w', "v")
        .replace('x', "ks")
        .replace('y', "i");
    // «rammstein» → «ramstein».
    let mut collapsed = String::with_capacity(folded.len());
    for c in folded.chars() {
        if !collapsed.ends_with(c) {
            collapsed.push(c);
        }
    }
    collapsed
}

/// A track's title and author as they are compared.
struct Hay {
    words: Vec<String>,
    plain: String,
    latin_words: Vec<String>,
    latin: String,
    /// Without the spaces: «ваупаша» is «Вау Паша».
    joined: String,
    latin_joined: String,
}

impl Hay {
    fn of(t: &Track) -> Hay {
        let author = t.user.as_ref().map(|u| u.username.as_str()).unwrap_or("");
        Hay::of_text(&format!("{} {author}", t.title))
    }

    fn of_text(text: &str) -> Hay {
        let words = words(text);
        let latin_words: Vec<String> = words.iter().map(|w| latin(w)).collect();
        Hay { plain: words.join(" "), latin: latin_words.join(" "), joined: words.concat(), latin_joined: latin_words.concat(), words, latin_words }
    }
}

/// A word asked for is in the title or the author: as it is, in the other alphabet, or a letter or two off.
fn hit(word: &str, hay: &Hay) -> bool {
    // Short words only whole: «на» is not in «нашла».
    if word.chars().count() < 3 {
        return hay.words.iter().any(|w| w == word);
    }
    if hay.plain.contains(word) {
        return true;
    }
    let l = latin(word);
    if l.chars().count() >= 3 && hay.latin.contains(&l) {
        return true;
    }
    // Two words heard as one: long enough not to be found by chance across the spaces.
    if word.chars().count() >= 5 && (hay.joined.contains(word) || hay.latin_joined.contains(&l)) {
        return true;
    }
    let n = l.chars().count();
    hay.latin_words.iter().any(|w| {
        let shorter = n.min(w.chars().count());
        // Short words are too alike: «фрея» is not «фея», «полёт» not «поёт».
        let allowed = match shorter {
            0..=4 => 0,
            5..=7 => 1,
            _ => 2,
        };
        allowed > 0 && distance(&l, w) <= allowed
    })
}

/// The share of the words of `query` found in the track's title or author; `None` when the query names nothing
/// («включи песню»).
pub fn relevance(query: &str, t: &Track) -> Option<f32> {
    let asked: Vec<String> = words(query).into_iter().filter(|w| !NOT_A_NAME.contains(&w.as_str())).collect();
    if asked.is_empty() {
        return None;
    }
    let hay = Hay::of(t);
    Some(asked.iter().filter(|w| hit(w, &hay)).count() as f32 / asked.len() as f32)
}

/// Of `names` (a profile's playlists), the index of the one `query` names: the most of its words, at least half of
/// them, recognised the same way as in a track's title; of equals the one with the fewest words besides («Palaces»,
/// not «Palaces (The Remixes, Pt. 3)»), then the first. `None` when none is named.
pub fn named(query: &str, names: &[&str]) -> Option<usize> {
    let asked: Vec<String> = words(query).into_iter().filter(|w| !NOT_A_NAME.contains(&w.as_str())).collect();
    if asked.is_empty() {
        return None;
    }
    let score = |name: &str| {
        let hay = Hay::of_text(name);
        asked.iter().filter(|w| hit(w, &hay)).count() as f32 / asked.len() as f32
    };
    let mut best: Option<(usize, f32, usize)> = None;
    for (i, name) in names.iter().enumerate() {
        let s = score(name);
        let length = words(name).len();
        if s >= ENOUGH && best.is_none_or(|(_, b, l)| s > b || (s == b && length < l)) {
            best = Some((i, s, length));
        }
    }
    best.map(|(i, _, _)| i)
}

/// The tracks found for `query` that are what was asked for: those with more of the words first, songs before long
/// recordings, SoundCloud's order otherwise.
pub fn asked_for(query: &str, tracks: Vec<Track>) -> Vec<Track> {
    let total = tracks.len();
    let mut rated: Vec<(f32, Track)> = Vec::with_capacity(total);
    let mut dropped: Vec<String> = Vec::new();
    for t in tracks {
        match relevance(query, &t) {
            Some(r) if r < ENOUGH => dropped.push(t.name()),
            r => rated.push((r.unwrap_or(1.0), t)),
        }
    }
    if !dropped.is_empty() {
        eprintln!("search: «{query}»: не похожи на запрос {} из {total}: {}", dropped.len(), dropped.iter().take(3).cloned().collect::<Vec<_>>().join("; "));
    }
    let long_asked = words(query).iter().any(|w| ASKS_LONG.contains(&w.as_str()));
    let long = |t: &Track| !long_asked && t.duration.is_some_and(|ms| ms > LONG_MS);
    // Stable: SoundCloud's order (originals first) stays among equals.
    rated.sort_by(|(a, x), (b, y)| b.total_cmp(a).then_with(|| long(x).cmp(&long(y))));
    rated.into_iter().map(|(_, t)| t).collect()
}

/// How many times more the Latin search's best track must be played to win over the Cyrillic one: «линкин парк»
/// finds songs about the band (hundreds of plays) and «linkin park» the band (millions); «тбили» finds Тбили himself
/// (11,9 M) and «tbili» his reuploads (0,9 M).
const LATIN_WINS: u64 = 5;
/// The first tracks of a search compared by their plays.
const COMPARED: usize = 5;

/// The query in Latin letters, the way names are written on SoundCloud («линкин парк» → «linkin park»); `None` for a
/// query with no Cyrillic in it.
pub fn latin_query(query: &str) -> Option<String> {
    let lowered = query.to_lowercase();
    if !lowered.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
        return None;
    }
    let mut out = String::with_capacity(lowered.len());
    for c in lowered.chars() {
        let t = match c {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'э' => "e",
            'ё' => "yo",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' | 'ы' => "y",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ъ' | 'ь' => "",
            'ю' => "yu",
            'я' => "ya",
            _ => {
                out.push(c);
                continue;
            }
        };
        out.push_str(t);
    }
    Some(out)
}

/// How much the first tracks of a search are listened to: the most played of them.
fn strength(tracks: &[Track]) -> u64 {
    tracks.iter().take(COMPARED).filter_map(|t| t.playback_count).max().unwrap_or(0)
}

/// Of the tracks found for the query as said and in Latin letters (both already `asked_for`), the ones to play: the
/// Latin ones when they are listened to far more, the ones as said otherwise. Whether the Latin ones won.
pub fn cyrillic_or_latin(said: Vec<Track>, latin: Vec<Track>) -> (Vec<Track>, bool) {
    if latin.is_empty() {
        return (said, false);
    }
    if said.is_empty() || strength(&latin) >= LATIN_WINS.saturating_mul(strength(&said).max(1)) {
        return (latin, true);
    }
    (said, false)
}

/// The tracks in a random order («моё любимое вперемешку»): Fisher–Yates on a xorshift seeded by the clock.
pub fn shuffle<T>(items: &mut [T]) {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let mut x = nanos | 1;
    for i in (1..items.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        items.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    Cyrillic,
    Latin,
    /// Digits, symbols, other alphabets: nothing to tell by.
    Other,
}

fn script(t: &Track) -> Script {
    let author = t.user.as_ref().map(|u| u.username.as_str()).unwrap_or("");
    let text = format!("{} {author}", t.title);
    if text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
        Script::Cyrillic
    } else if text.chars().any(|c| c.is_ascii_alphabetic()) {
        Script::Latin
    } else {
        Script::Other
    }
}

/// The tracks related to `seed`, without the odd ones out: those in another alphabet than the seed when nearly all
/// the others are in the seed's. A mixed list is kept whole.
pub fn like_seed(seed: &Track, related: Vec<Track>) -> Vec<Track> {
    let own = script(seed);
    if own == Script::Other || related.is_empty() {
        return related;
    }
    let same = related.iter().filter(|t| script(t) == own).count();
    if (same as f32) < MOSTLY * related.len() as f32 {
        return related;
    }
    let (kept, dropped): (Vec<Track>, Vec<Track>) = related.into_iter().partition(|t| matches!(script(t), s if s == own || s == Script::Other));
    if !dropped.is_empty() {
        let names: Vec<String> = dropped.iter().take(3).map(Track::name).collect();
        eprintln!("radio: к «{}» не подходят {}: {}", seed.name(), dropped.len(), names.join("; "));
    }
    kept
}

/// Genres and moods as they are said, and their SoundCloud tags (`Client::tag_tracks`).
const GENRES: &[(&[&str], &str)] = &[
    (&["техно", "techno"], "techno"),
    (&["хаус", "house"], "house"),
    (&["дип хаус", "deep house"], "deep house"),
    (&["транс", "trance"], "trance"),
    (&["драм н бейс", "драм н бэйс", "драм энд бейс", "драмнбейс", "днб", "dnb", "drum and bass"], "drum & bass"),
    (&["дабстеп", "dubstep"], "dubstep"),
    (&["электроника", "электронику", "электронная", "электронную", "electronic"], "electronic"),
    (&["эмбиент", "амбиент", "ambient"], "ambient"),
    (&["лоуфай", "лофай", "лоу фай", "lofi", "lo fi"], "lofi"),
    (&["фонк", "phonk"], "phonk"),
    (&["рок", "rock"], "rock"),
    (&["метал", "металл", "metal"], "metal"),
    (&["панк", "punk"], "punk"),
    (&["инди", "indie"], "indie"),
    (&["поп", "попсу", "попса", "pop"], "pop"),
    (&["рэп", "реп", "rap"], "rap"),
    (&["хип хоп", "хипхоп", "hip hop"], "hip-hop"),
    // SoundCloud finds nothing for a tag of two Russian words.
    (&["русский рэп", "русский реп", "русский хип хоп"], "russian rap"),
    (&["русский рок"], "russian rock"),
    (&["джаз", "jazz"], "jazz"),
    (&["блюз", "blues"], "blues"),
    // The most played of «classical» are songs of every kind marked so; «classical music» is Liszt, Mozart, Chopin.
    (&["классика", "классику", "классическая", "классическую"], "classical music"),
    (&["регги", "reggae"], "reggae"),
    (&["соул", "soul"], "soul"),
    (&["фанк", "funk"], "funk"),
    (&["диско", "disco"], "disco"),
    (&["кантри", "country"], "country"),
    (&["трэп", "треп", "trap"], "trap"),
    (&["синтвейв", "синтвэйв", "synthwave"], "synthwave"),
    (&["хардстайл", "hardstyle"], "hardstyle"),
    (&["шансон"], "шансон"),
    // Moods.
    (&["спокойное", "спокойную", "спокойная", "спокойные", "чилл", "чил", "chill"], "chill"),
    (&["расслабляющее", "расслабляющую", "релакс", "для релакса", "для отдыха"], "relax"),
    (&["для сна", "перед сном"], "sleep"),
    (&["колыбельную", "колыбельные"], "lullaby"),
    (&["для учебы", "для работы", "для концентрации", "для фокуса"], "study"),
    (&["для тренировки", "для спорта", "для бега", "для зала", "для качалки"], "workout"),
    (&["для вечеринки", "для тусовки", "тусовочное", "тусовочную"], "party"),
    (&["танцевальное", "танцевальную", "танцевальная", "танцевальные"], "dance"),
    (&["грустное", "грустную", "грустная", "грустные", "печальное", "печальную"], "sad"),
    (&["веселое", "веселую", "веселая", "веселые", "бодрое", "бодрую", "позитивное", "позитивную"], "happy"),
    (&["романтичное", "романтичную", "романтическое", "романтическую", "для романтики"], "romantic"),
    (&["энергичное", "энергичную"], "energetic"),
    (&["для медитации", "медитативное", "медитативную"], "meditation"),
    (&["новогоднее", "новогоднюю", "новогодние"], "christmas"),
];
/// Words around a genre that are not part of it: «включи что-нибудь спокойное», «музыку в стиле техно».
const GENRE_FILLER: &[&str] = &[
    "музыку", "музыка", "музыки", "музычку", "музон", "жанр", "жанра", "жанре", "стиле", "стиль", "в", "трек", "треки", "песни", "песню", "что", "нибудь", "то",
    "какую", "какое", "немного", "чуть", "пожалуйста", "мне", "ну", "давай",
];

/// The SoundCloud tag of a request that names only a genre or a mood: «техно», «что-нибудь спокойное», «музыку для
/// сна». `None` for anything else: a title, an artist, a genre with more words to it («техно 90-х»).
pub fn genre(query: &str) -> Option<&'static str> {
    let said = genre_words(query);
    // The recognizer splits a word now and then: «русский рэ п» (heard on the speaker 03.12), «перемеш ай».
    let joined = said.replace(' ', "");
    GENRES
        .iter()
        .find(|(names, _)| names.iter().any(|name| *name == said || (!joined.is_empty() && name.replace(' ', "") == joined)))
        .map(|(_, tag)| *tag)
}

/// The words of a request as `GENRES` names them: lowercase, «ё» as «е», no hyphens, no `GENRE_FILLER`.
fn genre_words(query: &str) -> String {
    let plain = query.to_lowercase().replace('ё', "е").replace('-', " ");
    let words: Vec<&str> = plain.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty() && !GENRE_FILLER.contains(w)).collect();
    words.join(" ")
}

/// Whether the request is the start of a genre's name and nothing else: «русский» of «русский рэп», «дип» of «дип
/// хаус», a word cut short too: «русский рэ». Such a phrase is still being said: on 03.12 «включи русский» and then
/// «включи русский рэ» reached the plugin before «рэп» and played a search.
pub fn genre_begun(query: &str) -> bool {
    let said = genre_words(query);
    let joined = said.replace(' ', "");
    !said.is_empty()
        && genre(query).is_none()
        && GENRES.iter().flat_map(|(names, _)| names.iter()).any(|name| {
            name.strip_prefix(said.as_str()).is_some_and(|rest| rest.starts_with(' '))
                || (joined.chars().count() >= 2 && name.replace(' ', "").starts_with(joined.as_str()))
        })
}

// A tag on SoundCloud is whatever an uploader added, and the most played tracks of a mood are mostly hits with every
// popular tag on them: «chill» was a Russian rap hit, Vietnamese pop, Jason Derulo and slowed versions among
// ambient (heard on the speaker 03.12). What goes against a mood is told by the track's own genre and tags.

/// Sounds rather than music: noise, rain, recitations, sounds for babies.
const NOT_MUSIC: &[&str] = &[
    "noise", "asmr", "quran", "surah", "religion", "rain sounds", "rain sound", "thunderstorm", "nature sounds", "naturesounds", "sound effect",
    "binaural", "lullaby", "lullabies", "baby", "kids",
];
/// Styles too loud for a calm mood.
const LOUD: &[&str] = &[
    "rap", "hip hop", "hiphop", "trap", "drill", "phonk", "edm", "dance", "dubstep", "house", "techno", "hardstyle", "metal", "punk", "pop",
    "dnb", "drum bass", "drum and bass", "drumnbass", "jungle", "breakcore", "hardcore", "workout", "gym", "party", "club", "banger",
];
/// Styles too quiet for a lively mood.
const QUIET: &[&str] = &["sleep", "sleeping", "lullaby", "meditation", "relax", "relaxing", "ambient", "calm"];
/// The genres a calm mood is made of, as words of a track's own genre. A track of another genre or of none is not
/// played for it: «спокойное» of 03.12 began with jungle that had no genre and «chill» among its tags.
const CALM: &[&str] = &[
    "ambient", "chill", "chillout", "chillwave", "lofi", "lo fi", "downtempo", "trip hop", "lounge", "piano", "classical", "neoclassical",
    "instrumental", "jazz", "blues", "soul", "r b", "rnb", "indie", "acoustic", "folk", "singer songwriter", "soundtrack", "electronic",
    "soultronica", "new age", "relax", "relaxing", "relaxation", "sleep", "study", "meditation", "easy listening",
];
/// The moods among the tags of `GENRES`: the words of a track's genre or tags that go against each, and the genres
/// it is made of (none: any).
const MOODS: &[(&str, &[&[&str]], &[&str])] = &[
    ("chill", &[LOUD, NOT_MUSIC], CALM),
    ("relax", &[LOUD, NOT_MUSIC], CALM),
    ("sleep", &[LOUD, NOT_MUSIC], CALM),
    ("study", &[LOUD, NOT_MUSIC], CALM),
    ("meditation", &[LOUD], CALM),
    ("sad", &[&["party", "happy", "workout", "gym", "club", "banger"], NOT_MUSIC], &[]),
    ("happy", &[QUIET, &["sad"], NOT_MUSIC], &[]),
    ("workout", &[QUIET, NOT_MUSIC], &[]),
    ("party", &[QUIET, NOT_MUSIC], &[]),
    ("dance", &[QUIET, NOT_MUSIC], &[]),
    ("energetic", &[QUIET, NOT_MUSIC], &[]),
    ("romantic", &[NOT_MUSIC], &[]),
    ("christmas", &[NOT_MUSIC], &[]),
];

/// A genre's tracks whose own genre names it are taken, when there are at least this many of them: «jazz» finds pop
/// as often as jazz, «rock» pop and dance.
const OWN_GENRE_ENOUGH: usize = 10;
/// The words of a track's own genre that name a genre, where they are not the words of its tag.
const GENRE_NAMES: &[(&str, &[&str])] = &[
    ("classical music", &["classical", "piano", "baroque", "orchestral"]),
    ("russian rap", &["rap", "hip hop", "рэп"]),
    ("russian rock", &["rock", "рок"]),
    ("drum & bass", &["drum bass", "drum and bass", "drum n bass", "dnb"]),
    ("lofi", &["lofi", "lo fi"]),
    ("hip-hop", &["hip hop", "rap"]),
    ("rap", &["rap", "hip hop"]),
    ("шансон", &["шансон", "chanson"]),
];

/// Whether the tag is a mood («chill»), not a genre («techno»).
fn is_mood(tag: &str) -> bool {
    MOODS.iter().any(|(mood, ..)| *mood == tag)
}

/// Whether the track's own genre names the genre of the tag: «Hip-hop & Rap» names «russian rap», «Pop» does not
/// name «jazz».
fn names_genre(tag: &str, t: &Track) -> bool {
    let own = format!(" {} ", words(t.genre.as_deref().unwrap_or("")).join(" "));
    let says = |name: &str| own.contains(&format!(" {name} "));
    match GENRE_NAMES.iter().find(|(genre, _)| *genre == tag) {
        Some((_, names)) => names.iter().any(|n| says(n)),
        None => says(&words(tag).join(" ")),
    }
}

/// The tracks found by a genre's tag whose own genre names it, when there are enough of them; all of them
/// otherwise, and for a mood. How many were left out.
pub fn of_its_genre(tag: &str, tracks: Vec<Track>) -> (Vec<Track>, usize) {
    if is_mood(tag) || tracks.iter().filter(|t| names_genre(tag, t)).count() < OWN_GENRE_ENOUGH {
        return (tracks, 0);
    }
    let all = tracks.len();
    let own: Vec<Track> = tracks.into_iter().filter(|t| names_genre(tag, t)).collect();
    let left = all - own.len();
    (own, left)
}

/// Letters of an alphabet the owner most likely does not read, Vietnamese among them: not Latin, not Cyrillic.
fn other_alphabet(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c as u32,
            0x0590..=0x08FF        // Hebrew, Arabic, Syriac
            | 0x0900..=0x0EFF      // Indian alphabets, Thai, Lao
            | 0x1100..=0x11FF      // Hangul
            | 0x3040..=0x9FFF      // Japanese, Chinese
            | 0xAC00..=0xD7AF      // Hangul
            | 0x1EA0..=0x1EF9)     // Vietnamese
            || matches!(c, 'ơ' | 'ư' | 'Ơ' | 'Ư' | 'đ' | 'Đ')
    })
}

/// Why the track found by the tag of a genre or a mood is not played for it, `None` when it fits: its title is in
/// another alphabet; or (a mood) its own genre is not one the mood is made of, its genre or tags name what goes
/// against the mood, or it is longer than a song.
pub fn unfit(tag: &str, t: &Track) -> Option<&'static str> {
    if other_alphabet(&t.name()) {
        return Some("другой алфавит");
    }
    let (_, against, made_of) = MOODS.iter().find(|(mood, ..)| *mood == tag)?;
    let genre = crate::sc::plain_letters(t.genre.as_deref().unwrap_or(""));
    let about = crate::sc::plain_letters(&format!("{genre} {}", t.tag_list.as_deref().unwrap_or("")));
    let line = format!(" {} ", words(&about).join(" "));
    if let Some(word) = against.iter().flat_map(|list| list.iter()).find(|w| line.contains(&format!(" {w} "))) {
        return Some(*word);
    }
    let own = format!(" {} ", words(&genre).join(" "));
    if !made_of.is_empty() && !made_of.iter().any(|g| own.contains(&format!(" {g} "))) {
        return Some(if own.trim().is_empty() { "без жанра" } else { "другой жанр" });
    }
    if t.duration.is_some_and(|d| d > LONG_MS) {
        return Some("длинная запись");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sc::User;

    #[test]
    fn a_genre_or_a_mood_said_alone() {
        for (said, tag) in [
            ("техно", "techno"),
            ("в стиле техно", "techno"),
            ("что-нибудь спокойное", "chill"),
            ("музыку для сна", "sleep"),
            ("хип-хоп", "hip-hop"),
            ("русский рэп", "russian rap"),
            ("драм-н-бейс", "drum & bass"),
            ("грустную музыку", "sad"),
            ("Классику", "classical music"),
            ("колыбельную", "lullaby"),
        ] {
            assert_eq!(genre(said), Some(tag), "{said}");
        }
        // A title, an artist, a genre with more to it: searched as said.
        for said in ["тбили", "кто там", "linkin park", "техно 90-х", "рок н ролл", "спокойной ночи", "музыку"] {
            assert_eq!(genre(said), None, "{said}");
        }
        assert_eq!(genre("русский рок"), Some("russian rock"));
        // The start of a genre's name: still being said. A word cut short too (on the speaker 03.12: «включи русский
        // рэ», then «включи русский рэ п»).
        for said in ["русский", "русский хип", "дип", "драм н", "хип", "русский рэ", "русский р", "техн"] {
            assert!(genre_begun(said), "{said}");
        }
        for said in ["русский рэп", "русский рэ п", "русский размер", "техно", "deep purple", "тбили", "музыку", "т", ""] {
            assert!(!genre_begun(said), "{said}");
        }
        // A word the recognizer split is joined back.
        assert_eq!((genre("русский рэ п"), genre("хип хо п"), genre("тех но")), (Some("russian rap"), Some("hip-hop"), Some("techno")));
        assert_eq!(genre("русский размер"), None);
    }

    fn track(author: &str, title: &str) -> Track {
        let mut t = Track::from_id(1);
        t.title = title.to_owned();
        t.user = Some(User { username: author.to_owned(), avatar_url: None });
        t
    }

    fn tagged(author: &str, title: &str, genre: &str, tags: &str, minutes: u64) -> Track {
        let mut t = track(author, title);
        t.genre = Some(genre.to_owned());
        t.tag_list = Some(tags.to_owned());
        t.duration = Some(minutes * 60_000);
        t
    }

    #[test]
    fn a_mood_keeps_what_fits_it() {
        // The most played of «chill» and «sleep» on 03.12.
        let rap = tagged("⚡NMT⚡", "Джаро,Ханза,Kavabanga Depo Kolibri - Таблетка", "Hip-hop & Rap", "UK Urban Sad EDM relax Chill", 3);
        let derulo = tagged("The Music Studio", "Jason Derulo - Savage Love", "Chill", "\"Jason Derulo\" Chill Relax Gym Workout Summer Study", 3);
        let berlin = tagged("Khoi Vu", "Berlin", "Pop", "Berlin \"khoi vu\" Chill \"Hip Hop\" indie", 3);
        let fan = tagged("Relaxing White Noise", "Box Fan Sleep Sounds (75 Minutes)", "Ambient", "fan \"fan noise\" \"white noise\" sleep", 75);
        let viet = tagged("denvau", "Đen x JustaTee - Đi Về Nhà", "Hip-hop & Rap", "Chill", 4);
        let long = tagged("Soothing Relaxation", "Relaxing Sleep Music - Soft Piano Music", "Ambient", "\"sleep music\" sleep", 180);
        assert_eq!(unfit("chill", &rap), Some("rap"));
        assert_eq!(unfit("chill", &derulo), Some("workout"));
        assert!(unfit("chill", &berlin).is_some());
        assert_eq!(unfit("sleep", &fan), Some("noise"));
        assert_eq!(unfit("sleep", &long), Some("длинная запись"));
        assert_eq!(unfit("techno", &viet), Some("другой алфавит"));
        let antent = tagged("Antent", "Your Eyes", "Electronic", "Antent ambient dreamscape Chill sad depression vibe", 2);
        let moby = tagged("Moby", "Porcelain", "Electronic", "", 4);
        let piano = tagged("Virginio Aiello", "Van Gogh", "Piano", "neoclassical Classical Sad study sleep Relax", 3);
        assert_eq!((unfit("chill", &antent), unfit("chill", &moby), unfit("sleep", &piano)), (None, None, None));
        // The first track of «спокойное» on the speaker with 0.0.27: jungle without a genre. And a rapper's genre.
        let jungle = tagged("BLKSMIITH", "7.SR20DET", "", "jungle chill depressive smootth dnb drumnbass too vapourtrap", 4);
        assert_eq!(unfit("chill", &jungle), Some("dnb"));
        assert_eq!(unfit("chill", &tagged("BLKSMIITH", "7.SR20DET", "", "chill depressive", 4)), Some("без жанра"));
        assert_eq!(unfit("chill", &tagged("Уриил", "парень все (prod glossalia)", "jugg", "xaviersobased \"jugg \" chill", 2)), Some("другой жанр"));
        assert_eq!(unfit("chill", &tagged("Ark Patrol", "Let Go", "Soultronica", "Future Chill Down-tempo", 4)), None);
        // A genre is its tag: rap is not against it, and a long set is a set.
        assert_eq!((unfit("hip-hop", &rap), unfit("ambient", &long)), (None, None));
        // Sad songs come in any style; a party is not one of them.
        assert_eq!(unfit("sad", &rap), None);
        assert_eq!(unfit("sad", &tagged("Sheff G", "We Getting Money", "Hip-hop & Rap", "Drill Rap Trap Sad Happy Party", 3)), Some("party"));
    }

    #[test]
    fn a_genre_keeps_the_tracks_of_its_own_genre_when_there_are_enough() {
        let of = |genre: &str| tagged("x", "y", genre, "", 3);
        let names = |tag: &str, genres: &[&str]| {
            let (kept, left) = of_its_genre(tag, genres.iter().map(|g| of(g)).collect());
            (kept.iter().map(|t| t.genre.clone().unwrap_or_default()).collect::<Vec<_>>(), left)
        };
        let mut jazz = vec!["Jazz & Blues"; 10];
        jazz.extend(["Pop", "Hip-hop & Rap"]);
        assert_eq!(names("jazz", &jazz), (vec!["Jazz & Blues".to_owned(); 10], 2));
        // Too few of its own: all of them rather than a handful.
        assert_eq!(names("jazz", &["Jazz", "Pop", "Pop"]).1, 0);
        let mut rap = vec!["Hip-hop & Rap"; 6];
        rap.extend(["russian rap"; 4]);
        rap.push("Pop");
        assert_eq!(names("russian rap", &rap).1, 1, "«Hip-hop & Rap» is Russian rap's own");
        let mut dnb = vec!["Drum & Bass"; 10];
        dnb.push("Lolicore");
        assert_eq!(names("drum & bass", &dnb).1, 1);
        // A mood is not a genre.
        assert_eq!(names("chill", &["Pop"; 12]).1, 0);
    }

    fn ok(query: &str, author: &str, title: &str) -> bool {
        relevance(query, &track(author, title)).is_none_or(|r| r >= ENOUGH)
    }

    #[test]
    fn found_on_soundcloud_for_real_requests() {
        // The searches of 02.12 on the speaker: every first hit and the rest of the list are what was asked for.
        assert!(ok("кто там", "XTO TAM?", "Кто ТАМ? - I Want You"));
        assert!(ok("кто там", "Alexandra  Grigorenko", "Тбили & Жека Кто ТАМ - Не Любит"));
        assert!(ok("тбили", "ХТБ", "ХТБ & Тбили Тёплый - Не уходи"));
        assert!(ok("тбили", "ky.ch", "Бывшая-Тбили"));
        assert!(ok("жека", "fgfff", "Жека - Кукушка"));
        assert!(ok("кто", "goriinyamv", "кто?-земфира"));
    }

    #[test]
    fn a_name_in_the_other_alphabet_or_a_letter_off() {
        assert!(ok("кино", "Kino", "Gruppa krovi"));
        assert!(ok("kino", "Кино", "Группа крови"));
        assert!(ok("рамштайн", "Rammstein", "Du Hast"));
        assert!(ok("скриптонит", "Scriptonite", "Положение"));
        assert!(ok("моргенштерн", "MORGENSHTERN", "Cadillac"));
        assert!(ok("бульвар депо", "Boulevard Depo", "Friendly Fire"));
        assert!(ok("линкин парк", "Linkin Park", "Numb"));
        assert!(ok("группа крови", "Кино", "Группа крови"), "«группа» is a word of the title here");
        assert!(ok("песню кино", "Kino", "Звезда по имени Солнце"), "the words that name no track are left out");
    }

    #[test]
    fn what_was_not_asked_for() {
        assert!(!ok("рамштайн", "DeDuOle", "Fate Is a River"));
        assert!(!ok("кто там", "YNLF Twaine", "AllNightWitUu"));
        assert!(!ok("ксилофонщик", "Тбили", "Катя"), "a misheard word finds nothing like it");
        assert!(ok("ваупаша", "Shuvee", "Вау Паша ти шо куриш?"), "two words heard as one (found on SoundCloud 02.12)");
        assert!(!ok("фрея полёт", "Paul Belasky", "Фея (поёт Павел Белявский)"), "short words a letter off are other words");
        assert!(!ok("на", "Любэ", "Конь"), "a short word only whole");
        assert!(ok("как на войне", "Агата Кристи", "Как на войне"));
        assert_eq!(relevance("песню", &track("a", "b")), None, "nothing named: nothing to compare");
    }

    #[test]
    fn the_found_tracks_keep_their_order() {
        let found = vec![track("Random", "Fate Is a River"), track("XTO TAM?", "Кто ТАМ? - I Want You"), track("sla1mY", "Кто там - Наизусть")];
        let kept: Vec<String> = asked_for("кто там", found).iter().map(Track::name).collect();
        assert_eq!(kept, ["XTO TAM? — Кто ТАМ? - I Want You", "sla1mY — Кто там - Наизусть"]);
    }

    #[test]
    fn more_of_the_words_first_and_songs_before_mixes() {
        let timed = |author: &str, title: &str, mins: u64| {
            let mut t = track(author, title);
            t.duration = Some(mins * 60 * 1000);
            t
        };
        // «рамштайн» on SoundCloud 02.12: a five-and-a-half-hour recording came first.
        let found = vec![timed("Zaichos", "Рамштайн", 335), timed("Best Real Trap", "Rammstein - Sonne Рамштайн", 3), timed("SOGEKING", "Рамштайн", 2)];
        let order: Vec<String> = asked_for("рамштайн", found.clone()).iter().map(Track::name).collect();
        assert_eq!(order, ["Best Real Trap — Rammstein - Sonne Рамштайн", "SOGEKING — Рамштайн", "Zaichos — Рамштайн"]);
        assert_eq!(asked_for("рамштайн микс", found)[0].name(), "Zaichos — Рамштайн", "a mix asked for keeps its place");
        // «жека кто там нежная»: the track with all four words before those with three.
        let found = vec![track("Alexandra Grigorenko", "Тбили & Жека Кто ТАМ - Не Любит"), track("Жека Расту", "Кто ТАМ - Нежная")];
        assert_eq!(asked_for("жека кто там нежная", found)[0].title, "Кто ТАМ - Нежная");
    }

    #[test]
    fn a_playlist_by_its_name() {
        let names = ["Дорога домой", "Workout 2024", "Chill evening", "Дорожный"];
        assert_eq!(named("дорога", &names), Some(0));
        assert_eq!(named("воркаут", &names), Some(1), "said in Russian, written in Latin");
        assert_eq!(named("чил", &names), Some(2), "«чил» is «Chill» in Latin letters");
        assert_eq!(named("chill evening", &names), Some(2));
        assert_eq!(named("дорога домой", &names), Some(0), "all the words beat a part of them");
        assert_eq!(named("утро", &names), None);
        assert_eq!(named("плейлист", &names), None, "nothing named");
        // Flume's playlists, newest first: the album itself, not its remixes.
        let flume = ["Palaces (The Remixes, Pt. 3)", "Palaces (The Remixes, Pt. 2)", "Palaces", "ESCAPE / Palaces"];
        assert_eq!(named("паласес", &flume), Some(2));
    }

    #[test]
    fn the_query_in_latin_letters() {
        assert_eq!(latin_query("линкин парк").as_deref(), Some("linkin park"));
        assert_eq!(latin_query("рамштайн").as_deref(), Some("ramshtayn"));
        assert_eq!(latin_query("Тбили Тёплый").as_deref(), Some("tbili tyoplyy"));
        assert_eq!(latin_query("linkin park"), None, "nothing to transliterate");
        assert_eq!(latin_query("5 утра").as_deref(), Some("5 utra"));
    }

    #[test]
    fn the_latin_search_wins_only_by_far() {
        let played = |author: &str, title: &str, plays: u64| {
            let mut t = track(author, title);
            t.playback_count = Some(plays);
            t
        };
        // SoundCloud 02.12: «линкин парк» finds songs about the band, «linkin park» the band.
        let said = vec![played("DJ КРАСАВИЧК", "Трек про яйца X Линкин парк", 2), played("Vansodyny", "Тайлер фитанул с линкин парк", 383)];
        let latin = vec![played("LINKIN PARK", "Lost", 3_937_942)];
        let (chosen, won) = cyrillic_or_latin(said, latin);
        assert!(won);
        assert_eq!(chosen[0].title, "Lost");
        // «тбили»: Тбили himself in Cyrillic, reuploads in Latin.
        let said = vec![played("ХТБ", "ХТБ & Тбили Тёплый - Не уходи", 11_897_709)];
        let latin = vec![played("uuu73", "Tbili - 3 Метра Над Уровнем Фена", 857_816)];
        let (chosen, won) = cyrillic_or_latin(said, latin);
        assert!(!won);
        assert_eq!(chosen[0].title, "ХТБ & Тбили Тёплый - Не уходи");
        // Nothing as said: the Latin ones; nothing in Latin: as said.
        assert!(cyrillic_or_latin(Vec::new(), vec![played("A", "B", 1)]).1);
        assert!(!cyrillic_or_latin(vec![played("A", "B", 1)], Vec::new()).1);
        // No plays known at all: as said.
        assert!(!cyrillic_or_latin(vec![track("A", "B")], vec![track("C", "D")]).1);
    }

    #[test]
    fn shuffled_is_the_same_tracks() {
        let mut v: Vec<u32> = (0..200).collect();
        shuffle(&mut v);
        assert_ne!(v, (0..200).collect::<Vec<_>>(), "200 in their own order by chance: practically never");
        v.sort_unstable();
        assert_eq!(v, (0..200).collect::<Vec<_>>());
        shuffle(&mut Vec::<u32>::new());
        shuffle(&mut [1]);
    }

    #[test]
    fn the_odd_one_out_of_the_radio() {
        // SoundCloud's related tracks to «Кто ТАМ? - I Want You», 02.12: one in Latin letters among Russian rap.
        let seed = track("XTO TAM?", "Кто ТАМ? - I Want You");
        let mut related: Vec<Track> = (0..10).map(|i| track("Raion Tepliy", &format!("Жека кто там - газетная {i}"))).collect();
        related.insert(1, track("YNLF Twaine", "AllNightWitUu"));
        related.push(track("★", "21"));
        let kept = like_seed(&seed, related);
        assert_eq!(kept.len(), 11, "the Latin one is left out, digits only stay");
        assert!(kept.iter().all(|t| t.title != "AllNightWitUu"));
        // A mixed list is kept whole; so is an English seed's English radio.
        let mixed = vec![track("A", "Кино"), track("B", "Numb"), track("C", "Numb 2")];
        assert_eq!(like_seed(&track("Кино", "Звезда"), mixed).len(), 3);
        let english = vec![track("Linkin Park", "In The End"), track("Rammstein", "Sonne"), track("Kino", "Gruppa krovi"), track("Muse", "Uprising")];
        assert_eq!(like_seed(&track("Linkin Park", "Numb"), english).len(), 4);
    }
}
