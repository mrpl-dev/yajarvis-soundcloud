//! The plugin as a music source of the core (YaJarvis 0.10.28 and later, `provides: ["music"]`). The core's
//! `play_music` / `music_control`, its quick commands («пауза», «следующий»), the pause button, the mutual pause with
//! Alice, the ducking while Jarvis talks and the web player all drive the same player as the plugin's own phrases.
//!
//! The core learns what plays only from the answers to its own calls (a plugin of this kind cannot tell it by
//! itself): music started by the plugin's quick phrase «саундклауд …» stays unknown to it until the core asks.

use std::{sync::Arc, thread, time::Duration};

use serde_json::{Value, json};

use crate::{
    Res, pick,
    player::{Player, Radio},
    sc::{self, Client, MIN_ARTIST_TRACKS, Track},
    voice,
};

/// The plugin's id in `plugin.json`: what the core calls the source.
pub const SOURCE_ID: &str = "soundcloud";
pub const SOURCE_NAME: &str = "SoundCloud";
/// How many of the next tracks the web player shows.
const NEXT_SHOWN: usize = 5;
/// The model hears the plugin's quick phrase too and asks the core to play the same a few seconds later: within
/// this the running session is taken over, not started again.
const TAKE_OVER: Duration = Duration::from_secs(20);

/// What to play and how the queue goes on after it.
pub struct Found {
    pub tracks: Vec<Track>,
    pub radio: Radio,
}

/// What to play for a request: a link, an album, a playlist, an artist, a genre or a mood, tracks by their name,
/// the owner's likes (`kind` "liked" / "liked_shuffle"), or the newest tracks of the accounts the owner follows
/// ("fresh").
pub fn find(client: &Client, query: &str, kind: &str) -> Res<Found> {
    if kind == "fresh" {
        let (name, tracks) = client.my_fresh()?;
        eprintln!("soundcloud: новинки подписок {name}: {} треков", tracks.len());
        // When they run out, more like the last ones.
        return Ok(Found { tracks, radio: Radio::AtEnd });
    }
    if kind == "liked" || kind == "liked_shuffle" {
        let (name, mut tracks) = client.my_likes()?;
        eprintln!("soundcloud: любимое {name}: {} треков{}", tracks.len(), if kind == "liked_shuffle" { " вперемешку" } else { "" });
        if kind == "liked_shuffle" {
            pick::shuffle(&mut tracks);
        }
        // When the likes run out, more like the last ones.
        return Ok(Found { tracks, radio: Radio::AtEnd });
    }
    if query.starts_with("http") {
        let tracks = client.resolve(query)?;
        // A link to one track is a request for that track and what is like it; a playlist or an artist as listed.
        let radio = if tracks.len() == 1 { Radio::AfterFirst } else { Radio::Off };
        return Ok(Found { tracks, radio });
    }
    match kind {
        "album" => Ok(Found { tracks: client.search_album(query)?, radio: Radio::Off }),
        "playlist" => Ok(Found { tracks: playlist_named(client, query)?, radio: Radio::Off }),
        _ => {
            // «Включи техно», «что-нибудь спокойное»: SoundCloud's tag, not the words in titles.
            if let Some(tag) = pick::genre(query) {
                match client.tag_tracks(tag) {
                    Ok(tracks) if tracks.len() >= MIN_ARTIST_TRACKS => {
                        eprintln!("soundcloud: «{query}» — жанр или настроение «{tag}», {} треков", tracks.len());
                        return Ok(Found { tracks, radio: Radio::AtEnd });
                    }
                    Ok(tracks) => eprintln!("soundcloud: «{query}» — по тегу «{tag}» играется треков: {}, ищу как название", tracks.len()),
                    Err(e) => eprintln!("soundcloud: тег «{tag}»: {e}"),
                }
            }
            // A name said in Russian is often written in Latin letters on SoundCloud («линкин парк» is LINKIN PARK):
            // the query as said and in Latin letters, the artist and the tracks, are looked up at once.
            let latin = pick::latin_query(query);
            let joined = |r: thread::Result<Res<Option<(String, Vec<Track>)>>>| r.unwrap_or_else(|_| Err("artist lookup panicked".into()));
            let (artist, artist_latin, tracks, tracks_latin) = thread::scope(|scope| {
                let artist = scope.spawn(|| client.artist_tracks(query));
                let artist_latin = latin.as_deref().map(|l| scope.spawn(move || client.artist_tracks(l)));
                let tracks_latin = latin.as_deref().map(|l| scope.spawn(move || client.search_tracks(l)));
                let tracks = client.search_tracks(query);
                (
                    joined(artist.join()),
                    artist_latin.map(|j| joined(j.join())),
                    tracks,
                    tracks_latin.map(|j| j.join().unwrap_or_else(|_| Err("search panicked".into()))),
                )
            });
            // The artist named as said wins when they have enough to play; a few of theirs go first.
            let few = match artist_queue(query, artist) {
                Artist::Queue(top) => return Ok(Found { tracks: top, radio: Radio::AtEnd }),
                Artist::Few(top) => top,
                Artist::Nothing => Vec::new(),
            };
            // SoundCloud finds something for any words: only what has the words asked for is played.
            let said = pick::asked_for(query, tracks?);
            let latin_found = match tracks_latin {
                Some(Ok(found)) => pick::asked_for(query, found),
                Some(Err(e)) => {
                    eprintln!("soundcloud: поиск латиницей «{}»: {e}", latin.as_deref().unwrap_or(""));
                    Vec::new()
                }
                None => Vec::new(),
            };
            let (tracks, latin_won) = pick::cyrillic_or_latin(said, latin_found);
            if !latin_won {
                return Ok(Found { tracks: first(few, tracks), radio: Radio::AfterFirst });
            }
            // The Latin spelling is the one listened to: its artist, if any, then its tracks. Only then: «tbili» is
            // also an account of reuploads, while «тбили» finds Тбили himself.
            let how = latin.unwrap_or_default();
            eprintln!("soundcloud: «{query}» латиницей («{how}») слушают больше — беру эти треки");
            let few = match artist_latin.map(|found| artist_queue(&how, found)) {
                Some(Artist::Queue(top)) => return Ok(Found { tracks: top, radio: Radio::AtEnd }),
                Some(Artist::Few(top)) => top,
                _ => Vec::new(),
            };
            Ok(Found { tracks: first(few, tracks), radio: Radio::AfterFirst })
        }
    }
}

/// A playlist by its name: the owner's own one first, when a profile is set («мой плейлист Дорога»), then
/// SoundCloud's search.
fn playlist_named(client: &Client, query: &str) -> Res<Vec<Track>> {
    if client.has_profile() {
        match client.my_playlist(query) {
            Ok(Some((title, tracks))) if !tracks.is_empty() => {
                eprintln!("soundcloud: «{query}» — плейлист профиля «{title}», {} треков", tracks.len());
                return Ok(tracks);
            }
            Ok(Some((title, _))) => eprintln!("soundcloud: в плейлисте профиля «{title}» ничего не включить, ищу в SoundCloud"),
            Ok(None) => {}
            Err(e) => eprintln!("soundcloud: плейлисты профиля: {e}"),
        }
    }
    client.search_playlist(query)
}

/// The artist's popular tracks when the lookup for `how` found an account with enough of them to play.
/// What the lookup of an artist gave.
enum Artist {
    /// Enough of their own tracks to play for a queue.
    Queue(Vec<Track>),
    /// Only a few play (a label's account: the rest is encrypted, LINKIN PARK has one): they go before the search.
    Few(Vec<Track>),
    Nothing,
}

fn artist_queue(how: &str, found: Res<Option<(String, Vec<Track>)>>) -> Artist {
    match found {
        Ok(Some((name, top))) if top.len() >= MIN_ARTIST_TRACKS => {
            eprintln!("soundcloud: «{how}» — исполнитель {name}, {} треков", top.len());
            Artist::Queue(top)
        }
        Ok(Some((name, top))) if !top.is_empty() => {
            eprintln!("soundcloud: «{how}» — у исполнителя {name} играется треков: {}, они первыми, дальше поиск", top.len());
            Artist::Few(top)
        }
        Ok(Some((name, _))) => {
            eprintln!("soundcloud: «{how}» — у исполнителя {name} ничего не играется, беру поиск");
            Artist::Nothing
        }
        Ok(None) => Artist::Nothing,
        Err(e) => {
            eprintln!("soundcloud: исполнитель «{how}»: {e}");
            Artist::Nothing
        }
    }
}

/// `few` first, then `rest` without the tracks already there.
fn first(few: Vec<Track>, rest: Vec<Track>) -> Vec<Track> {
    let ids: std::collections::HashSet<u64> = few.iter().map(|t| t.id).collect();
    few.into_iter().chain(rest.into_iter().filter(|t| !ids.contains(&t.id))).collect()
}

/// The core's `Track`.
pub fn track_json(t: &Track) -> Value {
    json!({
        "ID": format!("sc:{}", t.id),
        "Title": t.title,
        "Author": t.user.as_ref().map(|u| u.username.as_str()).unwrap_or(""),
        "Art": t.cover().unwrap_or_default(),
        "Url": t.permalink_url.clone().unwrap_or_default(),
    })
}

/// The core's `Remote`. `active` while a queue is on (playing or paused) or a search is on its way: the core asks for
/// it about once a second while it is, and forgets the source when it is not.
pub fn remote(player: &Player) -> Value {
    let cur = player.current_track().as_ref().map(track_json).unwrap_or(Value::Null);
    match player.status() {
        Some(s) if s.running => json!({
            "playing": !s.paused,
            "active": true,
            "paused": s.paused,
            "repeat": s.repeat,
            "cur": cur,
            "pos": s.position_ms as f64 / 1000.0,
            "status": format!("{} «{}» (SoundCloud)", if s.paused { "На паузе" } else { "Играет" }, s.name),
        }),
        _ => {
            let searching = player.searching();
            json!({
                "playing": false,
                "active": searching,
                "paused": false,
                "repeat": false,
                "cur": cur,
                "pos": 0.0,
                "status": if searching { "Ищу в SoundCloud" } else { "SoundCloud: ничего не играет" },
            })
        }
    }
}

/// The core's `Snapshot`, for the web player.
pub fn snapshot(player: &Player) -> Value {
    let track = player.current_track();
    let status = player.status();
    let running = status.as_ref().is_some_and(|s| s.running);
    let paused = status.as_ref().is_some_and(|s| s.running && s.paused);
    let next: Vec<Value> = player.upcoming(NEXT_SHOWN).iter().map(track_json).collect();
    let left = status.as_ref().filter(|s| s.running).map_or(0, |s| s.total.saturating_sub(s.index + 1));
    json!({
        "source": SOURCE_ID,
        "source_name": SOURCE_NAME,
        "playing": running && !paused,
        "paused": paused,
        "loading": player.searching(),
        "track": track.as_ref().map(track_json).unwrap_or(Value::Null),
        "pos": status.as_ref().filter(|s| s.running).map_or(0.0, |s| s.position_ms as f64 / 1000.0),
        "dur": status.as_ref().map_or(0.0, |s| s.duration_ms as f64 / 1000.0),
        "next": next,
        "queue": left,
        "can_next": left > 0,
        "can_like": false,
        "liked": false,
        "repeat": status.as_ref().is_some_and(|s| s.repeat),
        "cover": track.as_ref().and_then(Track::cover).unwrap_or_default(),
        "link": track.as_ref().and_then(|t| t.permalink_url.clone()).unwrap_or_default(),
        "error": if status.as_ref().is_some_and(|s| !s.running && s.error.is_some()) { "треки не открылись" } else { "" },
    })
}

/// A failure of a request to play, in the words the core says.
fn failed(e: &(dyn std::error::Error + 'static)) -> String {
    format!("В SoundCloud не получилось: {}", sc::spoken(e))
}

/// Finds and starts; the answer the core expects from a request to play.
fn play(player: &Arc<Player>, query: &str, kind: &str) -> Result<Value, String> {
    let ticket = player.begin();
    let Found { tracks, radio } = find(player.client(), query, kind).map_err(|e| failed(e.as_ref()))?;
    let first = tracks.first().cloned().ok_or("в SoundCloud ничего не нашлось")?;
    eprintln!("soundcloud: ядро: включить «{query}» → {}", first.name());
    player.start(tracks, &ticket, radio).ok_or("отменено: пришёл другой запрос")?;
    Ok(json!({"value": track_json(&first), "state": remote(player)}))
}

/// Goes on with the queue kept on disk (`Player::kept`) where it was: «продолжи» after a stop, an update of the
/// plugin, a restart of the core or a reboot. The track it goes on with; `None` when nothing is kept or none of the
/// kept tracks plays any more. Blocks for the network (the tracks are read again by their ids, a second or two).
pub fn restore(player: &Arc<Player>) -> Result<Option<Track>, String> {
    let Some(kept) = player.kept() else { return Ok(None) };
    let ticket = player.begin();
    let tracks = player.client().by_ids(&kept.ids).map_err(|e| failed(e.as_ref()))?;
    let Some((index, from_ms)) = kept.place_in(&tracks) else {
        eprintln!("soundcloud: из сохранённой очереди ничего не играется");
        return Ok(None);
    };
    let track = tracks[index].clone();
    eprintln!("soundcloud: продолжаю сохранённую очередь: {}, {}:{:02}, трек {} из {}", track.name(), from_ms / 60_000, from_ms / 1000 % 60, index + 1, tracks.len());
    let radio = if kept.radio { Radio::AtEnd } else { Radio::Off };
    player.start_at(tracks, &ticket, radio, index, from_ms).ok_or("отменено: пришёл другой запрос")?;
    Ok(Some(track))
}

/// An answer with a yes / no and the state after it.
fn done(player: &Player, value: bool) -> Result<Value, String> {
    Ok(json!({"value": value, "state": remote(player)}))
}

/// One call of the core's RPC `music`: `op` and its `args`. Blocks for the network on the requests to play (the
/// core gives them 70 s; a search takes about a second).
pub fn handle(player: &Arc<Player>, op: &str, args: &Value) -> Result<Value, String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("").to_owned();
    match op {
        "state" => {
            // The core polls a source it follows: the pause button and Alice's mutual pause are its business now.
            player.note_core_poll();
            Ok(json!({"state": remote(player)}))
        }
        "snapshot" => Ok(json!({"value": snapshot(player)})),
        "play" => {
            let query = text("query");
            if query.is_empty() {
                return Err("не сказано, что включить".into());
            }
            // The same request the plugin's quick phrase has just started: from now on the core knows it plays.
            if player.takes_over_quick(&query, TAKE_OVER) {
                let current = player.current_track().ok_or("сейчас ничего не играет")?;
                eprintln!("soundcloud: ядро: «{query}» уже играет ({}), подхватываю", current.name());
                return Ok(json!({"value": track_json(&current), "state": remote(player)}));
            }
            // The model asks for «новинки» of the subscriptions in words: the profile's, when one is set.
            let kind = if player.client().has_profile() && voice::fresh_query(&query) { "fresh" } else { "any" };
            play(player, &query, kind)
        }
        "play_id" => {
            let id = text("id");
            let Ok(id) = id.trim_start_matches("sc:").parse::<u64>() else { return Err(format!("неизвестный трек {id}")) };
            // A track tapped in the panel's queue: it plays now, and the queue goes on after it as it was.
            if let Some(track) = player.queued_track(id) {
                if player.play_now(track.clone()) {
                    eprintln!("soundcloud: панель: включаю из очереди {}", track.name());
                    return Ok(json!({"value": track_json(&track), "state": remote(player)}));
                }
            }
            let ticket = player.begin();
            let tracks = player.client().by_ids(&[id]).map_err(|e| failed(e.as_ref()))?;
            let first = tracks.first().cloned().ok_or("этот трек в SoundCloud не играется")?;
            player.start(tracks, &ticket, Radio::AfterFirst).ok_or("отменено: пришёл другой запрос")?;
            Ok(json!({"value": track_json(&first), "state": remote(player)}))
        }
        // «Включи мой плейлист Дорога (вперемешку)» through the core: the owner's playlist first, then a search.
        "play_playlist" => {
            let query = text("query");
            let ticket = player.begin();
            let mut tracks = playlist_named(player.client(), &query).map_err(|e| failed(e.as_ref()))?;
            let first = tracks.first().cloned().ok_or("такого плейлиста в SoundCloud нет")?;
            if args.get("shuffle").and_then(Value::as_bool) == Some(true) {
                pick::shuffle(&mut tracks);
            }
            let first = tracks.first().cloned().unwrap_or(first);
            if args.get("queue").and_then(Value::as_bool) == Some(true) && player.enqueue(tracks.clone()).is_some() {
                return Ok(json!({"value": track_json(&first), "state": remote(player)}));
            }
            eprintln!("soundcloud: ядро: плейлист «{query}» → {}", first.name());
            player.start(tracks, &ticket, Radio::Off).ok_or("отменено: пришёл другой запрос")?;
            Ok(json!({"value": track_json(&first), "state": remote(player)}))
        }
        // «Включи моё любимое» through the core (the model's `play_music`, a text in the panel): the profile's likes.
        "play_liked" => {
            let kind = if args.get("shuffle").and_then(Value::as_bool) == Some(true) { "liked_shuffle" } else { "liked" };
            if args.get("queue").and_then(Value::as_bool) == Some(true) {
                let Found { tracks, .. } = find(player.client(), "", kind).map_err(|e| failed(e.as_ref()))?;
                let first = tracks.first().cloned().ok_or("в лайках нечего включить")?;
                if player.enqueue(tracks).is_some() {
                    return Ok(json!({"value": track_json(&first), "state": remote(player)}));
                }
            }
            play(player, "", kind)
        }
        "enqueue" => {
            let query = text("query");
            let Found { tracks, .. } = find(player.client(), &query, "any").map_err(|e| failed(e.as_ref()))?;
            let first = tracks.first().cloned().ok_or("в SoundCloud ничего не нашлось")?;
            match player.enqueue(vec![first.clone()]) {
                Some(_) => Ok(json!({"value": track_json(&first), "state": remote(player)})),
                // Nothing plays: a track for the queue is a track to play.
                None => play(player, &query, "any"),
            }
        }
        "related" => {
            let current = player.current_track().ok_or("сейчас ничего не играет")?;
            let like = player.client().related(&current).map_err(|e| failed(e.as_ref()))?;
            let first = like.first().cloned().ok_or("похожих в SoundCloud не нашлось")?;
            let ticket = player.begin();
            player.start(like, &ticket, Radio::AtEnd).ok_or("отменено: пришёл другой запрос")?;
            Ok(json!({"value": format!("Включаю похожее: {}.", first.name()), "state": remote(player)}))
        }
        // YaJarvis 0.10.29: one press of the button comes twice (a pause and a resume at once) and Alice's track
        // started by the same press confuses the core; and Alice's own music, started by her player when the
        // plugin's music was resumed at her «продолжи», makes the core pause ours.
        "pause" if player.core_pause_held() => {
            eprintln!("soundcloud: пауза от ядра не выполнена: музыку Алисы включило наше «продолжи», её музыка встаёт на паузу");
            done(player, false)
        }
        // The pause button is the plugin's: it sees each press in Alice's log once and toggles the music itself.
        "pause" | "resume" if player.button_near() => {
            eprintln!("soundcloud: кнопка: {op} от ядра не выполнен — нажатие обрабатывает плагин");
            done(player, false)
        }
        "pause" => done(player, player.pause()),
        // Nothing paused to go on with: the queue kept at a stop or by the last run of the plugin (the panel's play
        // button on its card, «продолжи» the core heard).
        "resume" if player.resume() => done(player, true),
        "resume" => {
            let restored = restore(player)?;
            done(player, restored.is_some())
        }
        "stop" => done(player, player.stop()),
        "next" => done(player, player.skip(1)),
        // The panel's «Убрать» (and the first half of a tap on a track of its queue): `index` counts from the track
        // after the current one. Nothing at it is no failure: the panel's look may be a moment old, and after this it
        // asks to play the tapped track by its id.
        "unqueue" => {
            let at = args.get("index").and_then(Value::as_u64).ok_or("не сказано, какой трек убрать")?;
            done(player, player.unqueue(usize::try_from(at).unwrap_or(usize::MAX)))
        }
        "prev" => done(player, player.skip(-1)),
        "repeat" => done(player, player.set_repeat(args.get("on").and_then(Value::as_bool).unwrap_or(true))),
        "seek" => {
            let delta = args.get("delta").and_then(Value::as_f64).unwrap_or(0.0);
            let absolute = args.get("abs").and_then(Value::as_bool).unwrap_or(false);
            let from = if absolute { 0.0 } else { player.position_ms() as f64 };
            done(player, player.seek((from + delta * 1000.0).max(0.0) as u64))
        }
        // No login to SoundCloud: no likes, no library. The words «неизвестная команда» tell the core to fall back
        // (from «propose» to «play») or to stop asking.
        _ => Err(format!("неизвестная команда: {op}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::MakeSink;

    fn player() -> Arc<Player> {
        let make_sink: MakeSink = Arc::new(|_, _, _| Err(std::io::Error::other("no sink in tests")));
        Player::new(Client::new(None, ""), make_sink, Arc::new(|_| {}))
    }

    #[test]
    fn an_idle_source_is_not_active() {
        let p = player();
        let state = handle(&p, "state", &Value::Null).unwrap();
        assert_eq!(state["state"]["active"], false, "the core stops asking and forgets the source");
        assert_eq!(state["state"]["playing"], false);
        let snap = handle(&p, "snapshot", &Value::Null).unwrap();
        assert_eq!(snap["value"]["source"], SOURCE_ID);
        assert_eq!(snap["value"]["source_name"], "SoundCloud");
        assert_eq!(snap["value"]["track"], Value::Null);
    }

    #[test]
    fn a_search_on_its_way_keeps_the_source_active() {
        let p = player();
        let ticket = p.begin();
        assert_eq!(remote(&p)["active"], true);
        assert_eq!(remote(&p)["status"], "Ищу в SoundCloud");
        drop(ticket);
        assert_eq!(remote(&p)["active"], false);
    }

    #[test]
    fn transport_on_an_idle_source_says_no() {
        let p = player();
        for op in ["pause", "resume", "next", "prev", "stop", "repeat"] {
            let out = handle(&p, op, &Value::Null).unwrap();
            assert_eq!(out["value"], false, "{op}");
            assert_eq!(out["state"]["active"], false, "{op}");
        }
        // The panel's «Убрать» with nothing playing: nothing to take off, and no failure that would stop its tap.
        assert_eq!(handle(&p, "unqueue", &json!({"index": 0})).unwrap()["value"], false);
        assert!(handle(&p, "unqueue", &Value::Null).unwrap_err().contains("какой трек"));
    }

    #[test]
    fn what_cannot_be_done_is_unknown_to_the_core() {
        let p = player();
        for op in ["like", "propose", "respond", "whatever"] {
            let err = handle(&p, op, &json!({"query": "x"})).unwrap_err();
            assert!(err.contains("неизвестная"), "{op}: {err}");
        }
        // «Моё любимое» without a profile in the settings: the reason in words, no network asked.
        let err = handle(&p, "play_liked", &json!({"shuffle": true})).unwrap_err();
        assert!(err.contains("не указан профиль"), "{err}");
        assert!(handle(&p, "play", &json!({"query": "  "})).is_err());
        assert!(handle(&p, "play_id", &json!({"id": "yt:abc"})).unwrap_err().contains("неизвестный трек"));
    }

    #[test]
    fn a_track_in_the_cores_words() {
        let mut t = Track::from_id(42);
        t.title = "Не уходи".into();
        t.permalink_url = Some("https://soundcloud.com/x/y".into());
        let j = track_json(&t);
        assert_eq!(j["ID"], "sc:42");
        assert_eq!(j["Title"], "Не уходи");
        assert_eq!(j["Author"], "");
        assert_eq!(j["Url"], "https://soundcloud.com/x/y");
    }
}
