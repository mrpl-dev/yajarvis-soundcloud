//! A command-line check of the SoundCloud client on the PC (scripts/probe.sh), nothing of Jarvis in it:
//!
//!   probe net                              does soundcloud.com / api-v2 answer (through SC_PROXY, when set)
//!   probe search <phrase>                  playable tracks for the phrase, originals first
//!   probe likes <profile link or name>     the liked tracks of an open profile
//!   probe fresh <profile link or name>     the newest tracks of the accounts it follows («новинки»)
//!   probe tag <genre or mood>              what «включи техно», «что-нибудь спокойное» play: the tracks of the tag
//!   probe playlists <profile> [name]       its open playlists, and the one a name picks
//!   probe related <phrase>                 the first hit of the search and the tracks SoundCloud calls related to it
//!   probe resolve <link>                   a track / playlist / user link
//!   probe api <path> [key=value ...]       an api-v2 answer as it is (PROBE_MAX characters of it, 6000)
//!   probe stream <phrase or link> [--bytes N] [--from-ms MS] [--save FILE]
//!                                          opens the first track's stream, reads N bytes (1 MB) and says what they are
//!   probe play <phrase or link> [--from-ms MS] [--secs N] [--wav FILE]
//!                                          decodes and plays the first track: into a WAV file, or (without --wav) through
//!                                          aplay. Lines on stdin steer it: pause, resume, seek MS, duck PERMILLE, vol PERMILLE, stop
//!
//! Environment: SC_PROXY (http:// or socks5://), SC_CLIENT_ID (to skip reading the site), SC_CACHE (client_id file).

use std::{
    io::{BufRead, Read, Write},
    path::PathBuf,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

use soundcloud_plugin::{
    audio::{AplaySink, Flags, Outcome, Sink, WavSink},
    net,
    playback::play_track,
    sc::{Client, Track},
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let proxy = std::env::var("SC_PROXY").unwrap_or_default();
    let cache = std::env::var("SC_CACHE").ok().map(PathBuf::from);
    let result = match args.first().map(String::as_str) {
        Some("net") => net::test_proxy(&proxy).map(|s| println!("{s}")),
        Some("search") if args.len() > 1 => search(&Client::new(cache, &proxy), &args[1..].join(" ")),
        Some("resolve") if args.len() > 1 => resolve(&Client::new(cache, &proxy), &args[1]),
        Some("related") if args.len() > 1 => related(&Client::new(cache, &proxy), &args[1..].join(" ")),
        Some("likes") if args.len() > 1 => likes(&Client::new(cache, &proxy), &args[1]),
        Some("fresh") if args.len() > 1 => fresh(&Client::new(cache, &proxy), &args[1]),
        Some("tag") if args.len() > 1 => tag(&Client::new(cache, &proxy), &args[1..].join(" ")),
        Some("playlists") if args.len() > 1 => playlists(&Client::new(cache, &proxy), &args[1], &args[2..].join(" ")),
        Some("stream") if args.len() > 1 => stream(&Client::new(cache, &proxy), &args[1..]),
        Some("play") if args.len() > 1 => play(&Client::new(cache, &proxy), &args[1..]),
        Some("api") if args.len() > 1 => api(&Client::new(cache, &proxy), &args[1], &args[2..]),
        _ => {
            eprintln!("usage: probe net | search <phrase> | related <phrase> | resolve <link> | stream <phrase or link> [--bytes N] [--from-ms MS] [--save FILE] | play <phrase or link> [--from-ms MS] [--secs N] [--wav FILE]");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("probe: {e}");
        std::process::exit(1);
    }
}

fn show(tracks: &[Track], limit: usize) {
    for (i, t) in tracks.iter().take(limit).enumerate() {
        let secs = t.duration.unwrap_or(0) / 1000;
        let (format, kind) = t.transcoding().map(|(tr, k)| (format!("{} {}", tr.format.protocol, tr.format.mime_type), format!("{k:?}"))).unwrap_or_default();
        println!("{:>2}. {}  [{}:{:02}]  plays {}  id {}  {kind}  ({format})", i + 1, t.name(), secs / 60, secs % 60, t.playback_count.unwrap_or(0), t.id);
        println!("    {}", t.permalink_url.as_deref().unwrap_or(""));
    }
    println!("{} track(s)", tracks.len());
}

fn search(client: &Client, phrase: &str) -> soundcloud_plugin::Res<()> {
    let started = Instant::now();
    let tracks = client.search_tracks(phrase)?;
    println!("search {phrase:?}: {} ms", started.elapsed().as_millis());
    show(&tracks, 15);
    // What the plugin would play of them: the ones with enough of the words asked for.
    let kept = soundcloud_plugin::pick::asked_for(phrase, tracks);
    println!("asked for: {} track(s){}", kept.len(), kept.first().map(|t| format!(", the first: {}", t.name())).unwrap_or_default());
    // What a request to play would start: the artist, the search as said or in Latin letters.
    let found = soundcloud_plugin::provider::find(client, phrase, "any")?;
    println!("plays: {} ({} in the queue)", found.tracks.first().map(Track::name).unwrap_or_default(), found.tracks.len());
    Ok(())
}

/// An api-v2 path as SoundCloud answers it: `key=value` arguments go to the query; a long answer is cut.
fn api(client: &Client, path: &str, params: &[String]) -> soundcloud_plugin::Res<()> {
    let pairs: Vec<(&str, &str)> = params.iter().filter_map(|p| p.split_once('=')).collect();
    let started = Instant::now();
    let v = client.get(path, &pairs)?;
    let text = serde_json::to_string_pretty(&v)?;
    let max = std::env::var("PROBE_MAX").ok().and_then(|m| m.parse().ok()).unwrap_or(6000);
    println!("{path}: {} ms, {} bytes", started.elapsed().as_millis(), text.len());
    println!("{}", text.chars().take(max).collect::<String>());
    Ok(())
}

/// The tracks a profile liked that the plugin would play for «моё любимое».
fn likes(client: &Client, profile: &str) -> soundcloud_plugin::Res<()> {
    let started = Instant::now();
    let (name, tracks) = client.likes(profile, 200)?;
    println!("likes of {name}: {} ms", started.elapsed().as_millis());
    show(&tracks, 10);
    Ok(())
}

/// What «новинки» would play for a profile: the newest tracks of the accounts it follows.
fn fresh(client: &Client, profile: &str) -> soundcloud_plugin::Res<()> {
    let started = Instant::now();
    let (name, tracks) = client.fresh(profile)?;
    println!("fresh of {name}: {} ms", started.elapsed().as_millis());
    for t in tracks.iter().take(10) {
        println!("  {}  {}", t.created_at.as_deref().unwrap_or("?"), t.name());
    }
    println!("{} track(s)", tracks.len());
    Ok(())
}

/// What a genre or a mood would play: the tracks of its SoundCloud tag that fit it, in the order they would go.
fn tag(client: &Client, phrase: &str) -> soundcloud_plugin::Res<()> {
    let tag = soundcloud_plugin::pick::genre(phrase).ok_or("not a genre or a mood the plugin knows")?;
    let started = Instant::now();
    let tracks = client.tag_tracks(tag)?;
    println!("tag {tag:?}: {} ms", started.elapsed().as_millis());
    show(&tracks, 40);
    Ok(())
}

/// The open playlists of a profile and, for a name, the one «мой плейлист …» would play.
fn playlists(client: &Client, profile: &str, name: &str) -> soundcloud_plugin::Res<()> {
    client.set_profile(profile);
    let started = Instant::now();
    let list = client.my_playlists()?;
    println!("playlists: {} in {} ms", list.len(), started.elapsed().as_millis());
    for (id, title) in list.iter().take(15) {
        println!("  {id}  {title}");
    }
    if !name.is_empty() {
        match client.my_playlist(name)? {
            Some((title, tracks)) => {
                println!("«{name}» → «{title}»");
                show(&tracks, 5);
            }
            None => println!("«{name}» → no playlist of the profile"),
        }
    }
    Ok(())
}

/// What the queue after the first hit of a search would be: the tracks SoundCloud calls related to it.
fn related(client: &Client, phrase: &str) -> soundcloud_plugin::Res<()> {
    let tracks = client.search_tracks(phrase)?;
    let seed = tracks.first().ok_or("nothing found")?;
    println!("seed: {}  id {}", seed.name(), seed.id);
    let started = Instant::now();
    let like = client.related(&seed)?;
    println!("related: {} ms", started.elapsed().as_millis());
    show(&like, 20);
    Ok(())
}

fn resolve(client: &Client, link: &str) -> soundcloud_plugin::Res<()> {
    let started = Instant::now();
    let tracks = client.resolve(link)?;
    println!("resolve: {} ms", started.elapsed().as_millis());
    show(&tracks, 15);
    Ok(())
}

/// What the first bytes of an audio stream are.
fn sniff(b: &[u8]) -> &'static str {
    if b.starts_with(b"ID3") {
        "MP3 (ID3 tag)"
    } else if b.len() >= 2 && b[0] == 0xFF && b[1] & 0xE0 == 0xE0 {
        if b[1] & 0x06 == 0 { "AAC (ADTS)" } else { "MP3 (frame)" }
    } else if b.len() >= 8 && (&b[4..8] == b"ftyp" || &b[4..8] == b"styp" || &b[4..8] == b"moof") {
        "MP4 (fragmented / ISO)"
    } else {
        "unknown"
    }
}

fn stream(client: &Client, args: &[String]) -> soundcloud_plugin::Res<()> {
    let target = &args[0];
    let (mut limit, mut from_ms, mut save) = (1_000_000usize, 0u64, None::<String>);
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bytes" => limit = it.next().and_then(|v| v.parse().ok()).ok_or("--bytes N")?,
            "--from-ms" => from_ms = it.next().and_then(|v| v.parse().ok()).ok_or("--from-ms MS")?,
            "--save" => save = Some(it.next().ok_or("--save FILE")?.clone()),
            other => return Err(format!("unknown option {other}").into()),
        }
    }
    let tracks = if target.starts_with("http") { client.resolve(target)? } else { client.search_tracks(target)? };
    let track = tracks.first().ok_or("nothing found")?;
    println!("track: {}  id {}  {} s", track.name(), track.id, track.duration.unwrap_or(0) / 1000);
    println!("formats: {}", track.formats());

    let started = Instant::now();
    let (mut reader, kind, begins) = client.open_from(track, from_ms)?;
    println!("opened in {} ms: {kind:?}, the sound starts at {begins} ms", started.elapsed().as_millis());

    let mut out = save.as_ref().map(std::fs::File::create).transpose()?;
    let (mut total, mut first) = (0usize, Vec::new());
    let mut buf = vec![0u8; 16 * 1024];
    let read_started = Instant::now();
    while total < limit {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if first.len() < 16 {
            first.extend_from_slice(&buf[..n.min(16 - first.len())]);
        }
        if let Some(f) = out.as_mut() {
            f.write_all(&buf[..n])?;
        }
        total += n;
    }
    let secs = read_started.elapsed().as_secs_f64().max(0.001);
    println!("read {total} bytes in {secs:.1} s ({:.0} KB/s): {}", total as f64 / 1024.0 / secs, sniff(&first));
    if let Some(path) = save {
        println!("saved to {path}");
    }
    Ok(())
}

fn play(client: &Client, args: &[String]) -> soundcloud_plugin::Res<()> {
    let target = &args[0];
    let (mut from_ms, mut secs, mut wav) = (0u64, 0u64, None::<PathBuf>);
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--from-ms" => from_ms = it.next().and_then(|v| v.parse().ok()).ok_or("--from-ms MS")?,
            "--secs" => secs = it.next().and_then(|v| v.parse().ok()).ok_or("--secs N")?,
            "--wav" => wav = Some(PathBuf::from(it.next().ok_or("--wav FILE")?)),
            other => return Err(format!("unknown option {other}").into()),
        }
    }
    let tracks = if target.starts_with("http") { client.resolve(target)? } else { client.search_tracks(target)? };
    let track = tracks.first().ok_or("nothing found")?;
    println!("track: {}  id {}  {} s", track.name(), track.id, track.duration.unwrap_or(0) / 1000);

    let flags = Flags::new();
    // Lines on stdin steer the player.
    let steer = flags.clone();
    thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let mut words = line.split_whitespace();
            let number = |w: Option<&str>| w.and_then(|v| v.parse::<u64>().ok());
            match words.next() {
                Some("pause") => {
                    steer.paused.store(true, Ordering::Release);
                    steer.cut_sink();
                }
                Some("resume") => steer.paused.store(false, Ordering::Release),
                Some("seek") => {
                    if let Some(ms) = number(words.next()) {
                        steer.seek(ms);
                    }
                }
                Some("duck") => {
                    if let Some(v) = number(words.next()) {
                        steer.duck.store(v.min(1000) as u32, Ordering::Release);
                    }
                }
                Some("vol") => {
                    if let Some(v) = number(words.next()) {
                        steer.volume.store(v.min(1000) as u32, Ordering::Release);
                    }
                }
                Some("stop") => {
                    steer.stop.store(true, Ordering::Release);
                    steer.cut_sink();
                }
                _ => {}
            }
        }
    });
    if secs > 0 {
        let watch = flags.clone();
        thread::spawn(move || {
            while !watch.stop.load(Ordering::Acquire) {
                if watch.position_ms.load(Ordering::Acquire) >= secs * 1000 {
                    watch.stop.store(true, Ordering::Release);
                    watch.cut_sink();
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
    }

    let sink_flags = flags.clone();
    let open = move |rate: u32, channels: usize| -> std::io::Result<Box<dyn Sink>> {
        println!("sink open: {rate} Hz, {channels} ch");
        match &wav {
            Some(path) => Ok(Box::new(WavSink::create(path, rate, channels)?)),
            None => Ok(Box::new(AplaySink::open(rate, channels, sink_flags.clone())?)),
        }
    };
    let started = Instant::now();
    let outcome = play_track(client, track, &flags, &open, from_ms, None);
    let at = flags.position_ms.load(Ordering::Acquire);
    let how = match outcome {
        Outcome::Finished => "finished".to_owned(),
        Outcome::Stopped => "stopped".to_owned(),
        Outcome::Failed(e) => format!("FAILED: {e}"),
        Outcome::Seek(ms) => format!("seek to {ms} (unexpected)"),
    };
    println!("{how} at {}:{:02} after {:.1} s", at / 60_000, at / 1000 % 60, started.elapsed().as_secs_f64());
    Ok(())
}
