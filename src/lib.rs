//! The SoundCloud side of the plugin: an HTTP agent (browser-like headers, an optional proxy) and the api-v2 client.

pub mod alice;
pub mod audio;
pub mod buffer;
pub mod core_volume;
pub mod counter;
pub mod earcon;
pub mod net;
pub mod playback;
pub mod pick;
pub mod player;
pub mod provider;
pub mod sc;
pub mod voice;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
