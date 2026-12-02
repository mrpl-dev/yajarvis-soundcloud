//! The HTTP agent: SoundCloud is spoken to the way its web player in Chrome does (same User-Agent and client
//! hints, Origin / Referer, Accept), through an http / socks5 proxy when one is set.
//! Taken from soundya (the same author, MIT) without its DNS and TLS bypass parts: the plugin uses the proxy.

use std::time::Duration;

use crate::Res;

pub const API: &str = "https://api-v2.soundcloud.com";
pub const SITE: &str = "https://soundcloud.com/";

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36";
const SEC_CH_UA: &str = "\"Not)A;Brand\";v=\"8\", \"Chromium\";v=\"138\", \"Google Chrome\";v=\"138\"";

/// Adds the headers Chrome sends to SoundCloud's site, API and CDN; other hosts are left alone.
fn browser_headers(req: ureq::Request, next: ureq::MiddlewareNext) -> Result<ureq::Response, ureq::Error> {
    let url = req.url().to_owned();
    let host = url.split("://").nth(1).and_then(|r| r.split(['/', '?', ':']).next()).unwrap_or("").to_owned();
    if !(host.ends_with("soundcloud.com") || host.ends_with("sndcdn.com") || host.ends_with("soundcloud.cloud")) {
        return next.handle(req);
    }
    let mut req = req
        .set("Accept-Language", "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7")
        .set("sec-ch-ua", SEC_CH_UA)
        .set("sec-ch-ua-mobile", "?0")
        .set("sec-ch-ua-platform", "\"Windows\"");
    if host == "soundcloud.com" {
        // Opening the site itself, as a tab would.
        if req.header("Accept").is_none() {
            req = req.set("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8");
        }
        req = req.set("Sec-Fetch-Site", "none").set("Sec-Fetch-Mode", "navigate").set("Sec-Fetch-Dest", "document");
    } else {
        // Everything else is fetched by the player page.
        if req.header("Origin").is_none() {
            req = req.set("Origin", "https://soundcloud.com");
        }
        if req.header("Referer").is_none() {
            req = req.set("Referer", "https://soundcloud.com/");
        }
        if req.header("Accept").is_none() {
            req = req.set("Accept", "*/*");
        }
        req = req.set("Sec-Fetch-Site", "same-site").set("Sec-Fetch-Mode", "cors").set("Sec-Fetch-Dest", "empty");
    }
    next.handle(req)
}

/// Builds an HTTP agent; `proxy` is "" (direct), "http://[user:pass@]host:port",
/// "socks5://[user:pass@]host:port" or a bare "host:port" (treated as http).
pub fn build_agent(proxy: &str) -> Res<ureq::Agent> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        // Reuse connections: every new one costs several round trips through a proxy.
        .max_idle_connections_per_host(8)
        .user_agent(UA)
        .middleware(browser_headers);
    let proxy = proxy.trim();
    if !proxy.is_empty() {
        let full = if proxy.contains("://") { proxy.to_owned() } else { format!("http://{proxy}") };
        // The error text is not shown with the address: it may carry a login and a password.
        builder = builder.proxy(ureq::Proxy::new(&full).map_err(|e| format!("bad proxy address: {e}"))?);
    }
    Ok(builder.build())
}

/// GET with one more try on a network error (a dropped connection through a proxy).
pub fn get_retry(agent: &ureq::Agent, url: &str, timeout: Duration) -> Result<ureq::Response, ureq::Error> {
    match agent.get(url).timeout(timeout).call() {
        Err(ureq::Error::Transport(t)) => {
            eprintln!("net: {}: {}; one more try", url.split('?').next().unwrap_or(url), t.kind());
            agent.get(url).timeout(timeout).call()
        }
        r => r,
    }
}

/// Checks that soundcloud.com and its API answer (through the proxy, when one is given).
pub fn test_proxy(proxy: &str) -> Res<String> {
    let agent = build_agent(proxy)?;
    let started = std::time::Instant::now();
    let site = agent.get(SITE).call()?.status();
    let api = match agent.get(&format!("{API}/search/tracks?q=test")).call() {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(code, _)) => code, // 401 without a client_id: the API is reachable
        Err(e) => return Err(format!("api-v2 is not reachable: {e}").into()),
    };
    Ok(format!("soundcloud.com: HTTP {site}, api-v2: HTTP {api}, {} ms", started.elapsed().as_millis()))
}
