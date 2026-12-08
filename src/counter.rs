//! How many speakers have the plugin, counted the way YaJarvis counts its own: without a server, by GitHub's count of
//! downloads. The repository's service release «stats» (a pre-release, never the latest) holds tiny files, and the
//! plugin downloads
//! - `new` once on a speaker: how many speakers installed the plugin;
//! - `v<version>` once for each version: how many got to it.
//!
//! The downloads of the plugin's archive do not tell it: the core's catalog checks the archive of every community
//! plugin it shows, and the night update downloads it on every speaker that has the plugin, a new version or not.
//!
//! Nothing goes out but the request itself: no model, no profile, no settings (GitHub sees the request as any
//! download). What is counted is kept in `counter.json` in the plugin's own folder, which an update leaves as it is;
//! removing the plugin and installing it again counts the speaker again. Only on the speaker, not in tests on the
//! PC; off with the panel's «Счётчик установок».

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};

/// The service release's files.
pub const BASE: &str = "https://github.com/mrpl-dev/yajarvis-soundcloud/releases/download/stats";
/// The plugin's folder on the speaker (the core starts it there): the counter runs only in it.
pub const SPEAKER_DIR: &str = "/data/opt/jarvisd/plugins/soundcloud/data";
/// What is counted already.
pub const STATE: &str = "counter.json";
/// The first try waits for the network after a start of the speaker (its DNS is not up at once).
const FIRST: Duration = Duration::from_secs(180);
/// A failed try (no network, GitHub down, the file not there yet) is made again after this.
const AGAIN: Duration = Duration::from_secs(6 * 3600);

/// What `counter.json` keeps.
#[derive(Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct State {
    /// `new` was downloaded.
    #[serde(default)]
    pub new: bool,
    /// The version whose `v<version>` was downloaded.
    #[serde(default)]
    pub ver: String,
}

/// One download from the release.
#[derive(Debug, PartialEq, Eq)]
pub enum Ping {
    /// Downloaded: counted.
    Counted,
    /// No such file (404): not counted, tried again later.
    Missing,
    /// No answer, or another one.
    Failed(String),
}

/// A build of a released version, not of something in between (`0.0.35-dev`).
pub fn counts(version: &str) -> bool {
    !version.is_empty() && !version.contains('-')
}

fn load(path: &Path) -> State {
    std::fs::read(path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
}

fn save(path: &Path, state: &State) {
    let kept = serde_json::to_vec(state).map_err(io_error).and_then(|raw| {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, raw)?;
        std::fs::rename(&tmp, path)
    });
    if let Err(e) = kept {
        eprintln!("soundcloud: счётчик установок не сохранён: {e}");
    }
}

fn io_error(e: serde_json::Error) -> std::io::Error {
    std::io::Error::other(e)
}

/// One round: `new` if it is not counted yet, then this version's file. True when both are counted, and there is
/// nothing more to do while this version runs.
pub fn tick(path: &Path, version: &str, ping: impl Fn(&str) -> Ping) -> bool {
    let mut state = load(path);
    let mut changed = false;
    let mut failed = false;
    if !state.new {
        match ping("new") {
            Ping::Counted => {
                state.new = true;
                changed = true;
            }
            Ping::Missing => {}
            Ping::Failed(e) => {
                eprintln!("soundcloud: счётчик установок: {e}");
                failed = true;
            }
        }
    }
    if !failed && state.ver != version {
        match ping(&format!("v{version}")) {
            Ping::Counted => {
                state.ver = version.to_owned();
                changed = true;
                eprintln!("soundcloud: счётчик установок: учтена версия {version}");
            }
            Ping::Missing => {}
            Ping::Failed(e) => {
                eprintln!("soundcloud: счётчик установок: {e}");
                failed = true;
            }
        }
    }
    if changed {
        save(path, &state);
    }
    !failed && state.new && state.ver == version
}

/// Downloads one file of the service release, directly (the proxy is for SoundCloud).
pub fn ping(agent: &ureq::Agent, name: &str) -> Ping {
    match agent.get(&format!("{BASE}/{name}")).call() {
        Ok(response) => {
            let mut rest = Vec::new();
            let _ = response.into_reader().take(4096).read_to_end(&mut rest);
            Ping::Counted
        }
        Err(ureq::Error::Status(404, _)) => Ping::Missing,
        Err(ureq::Error::Status(code, _)) => Ping::Failed(format!("GitHub ответил {code}")),
        Err(ureq::Error::Transport(t)) => Ping::Failed(format!("нет связи с GitHub: {}", t.kind())),
    }
}

/// Counts this speaker in the background, when the plugin runs on a speaker: `dir` is the folder it was started in,
/// `on` the panel's «Счётчик установок».
pub fn start(dir: Option<PathBuf>, version: &'static str, on: Arc<AtomicBool>) {
    let Some(dir) = dir.filter(|d| d == Path::new(SPEAKER_DIR)) else { return };
    if !counts(version) {
        return;
    }
    let path = dir.join(STATE);
    let spawned = thread::Builder::new().name("sc-counter".into()).spawn(move || {
        thread::sleep(FIRST);
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .user_agent(&format!("yajarvis-soundcloud/{version}"))
            .build();
        loop {
            if on.load(Ordering::Acquire) && tick(&path, version, |name| ping(&agent, name)) {
                return;
            }
            thread::sleep(AGAIN);
        }
    });
    if let Err(e) = spawned {
        eprintln!("soundcloud: нет потока для счётчика установок: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("sc-counter-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn state(&self) -> PathBuf {
            self.0.join(STATE)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A release whose answers are given in advance; the names asked for are kept.
    fn release<'a>(asked: &'a RefCell<Vec<String>>, answer: impl Fn(&str) -> Ping + 'a) -> impl Fn(&str) -> Ping + 'a {
        move |name| {
            asked.borrow_mut().push(name.to_owned());
            answer(name)
        }
    }

    #[test]
    fn a_speaker_is_counted_once_and_each_version_once() {
        let dir = Dir::new("once");
        let asked = RefCell::new(Vec::new());
        assert!(tick(&dir.state(), "0.0.35", release(&asked, |_| Ping::Counted)));
        assert_eq!(*asked.borrow(), ["new", "v0.0.35"]);
        assert_eq!(load(&dir.state()), State { new: true, ver: "0.0.35".into() });

        // A start of the same version asks for nothing; a new version only for its own file.
        asked.borrow_mut().clear();
        assert!(tick(&dir.state(), "0.0.35", release(&asked, |_| Ping::Counted)));
        assert!(asked.borrow().is_empty());
        assert!(tick(&dir.state(), "0.0.36", release(&asked, |_| Ping::Counted)));
        assert_eq!(*asked.borrow(), ["v0.0.36"]);
        assert_eq!(load(&dir.state()), State { new: true, ver: "0.0.36".into() });
    }

    #[test]
    fn what_failed_or_is_missing_is_tried_again() {
        let dir = Dir::new("again");
        let asked = RefCell::new(Vec::new());
        // No network: nothing is counted, nothing is written, and the version is not asked for either.
        assert!(!tick(&dir.state(), "0.0.35", release(&asked, |_| Ping::Failed("нет связи".into()))));
        assert_eq!(*asked.borrow(), ["new"]);
        assert!(!dir.state().exists());

        // The version's file is not in the release yet: `new` is kept, the version is asked for next time.
        asked.borrow_mut().clear();
        let answer = |name: &str| if name == "new" { Ping::Counted } else { Ping::Missing };
        assert!(!tick(&dir.state(), "0.0.35", release(&asked, answer)));
        assert_eq!(load(&dir.state()), State { new: true, ver: String::new() });
        asked.borrow_mut().clear();
        assert!(tick(&dir.state(), "0.0.35", release(&asked, |_| Ping::Counted)));
        assert_eq!(*asked.borrow(), ["v0.0.35"]);
    }

    #[test]
    fn a_broken_state_file_counts_again_and_only_releases_count() {
        let dir = Dir::new("broken");
        std::fs::write(dir.state(), b"{not json").unwrap();
        let asked = RefCell::new(Vec::new());
        assert!(tick(&dir.state(), "0.0.35", release(&asked, |_| Ping::Counted)));
        assert_eq!(*asked.borrow(), ["new", "v0.0.35"]);

        assert!(counts("0.0.35"));
        assert!(!counts("0.0.35-dev"));
        assert!(!counts(""));
    }

    #[test]
    fn off_the_speaker_nothing_starts() {
        // Not the speaker's folder: no thread, so no file either.
        let dir = Dir::new("pc");
        start(Some(dir.0.clone()), "0.0.35", Arc::new(AtomicBool::new(true)));
        start(None, "0.0.35", Arc::new(AtomicBool::new(true)));
        assert!(!dir.state().exists());
    }
}
