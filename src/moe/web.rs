//! `search_web`: Flux MoE looks something up on the internet with DuckDuckGo.
//!
//! Only the search words leave the computer, and they go through ZenTorrent's own
//! web client (`App::http`), which is the VPN tunnel when the VPN is on. When the
//! VPN is wanted but down, the app hands the model no web client at all, so a
//! search can never slip past the kill switch.
//!
//! DuckDuckGo's plain-HTML page (`html.duckduckgo.com/html/`) is used, not its
//! "lite" page (that one answered a robot check from Epsilon on 2026-12-19) and
//! not the Instant Answer API (it knows encyclopedia entries, not "the latest
//! album"). Results are web pages to read: a magnet or .torrent link is never
//! handed on, because downloads come only from the user's own feeds.

use std::sync::LazyLock;

use regex::Regex;

const ENDPOINT: &str = "https://html.duckduckgo.com/html/";
/// A results page is ~30 KB; anything far bigger is not one.
const MAX_PAGE: usize = 2 * 1024 * 1024;
/// Search words are a few words, not a paragraph.
pub const MAX_QUERY: usize = 200;

/// Web search is OFF in this version (0.10.31). Measured 2026-12-19: DuckDuckGo's results
/// page refuses programs — a robot check for ZenTorrent's own HTTP/2 client even from a
/// fresh address (Stockholm, where curl got results a minute before), and its robots.txt
/// says `Disallow: /html` and `/lite`. We do not get past that. The next version moves
/// the search to DuckDuckGo's official Instant Answer API (api.duckduckgo.com), the door
/// it made for programs (encyclopedia-style answers), and switches this on after a real
/// qwen test (Viktor: "Waveform now", 2026-12-19). While it is false, `client` gives no
/// client, so no model is offered `search_web` and the tab hides its checkbox.
pub const WEB_SEARCH: bool = false;

/// Tests point the search at a stand-in DuckDuckGo on 127.0.0.1.
#[cfg(test)]
pub static TEST_ENDPOINT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn endpoint() -> String {
    #[cfg(test)]
    if let Some(e) = TEST_ENDPOINT.lock().unwrap().clone() {
        return e;
    }
    ENDPOINT.to_string()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    /// The web site, e.g. en.wikipedia.org.
    pub site: String,
    pub snippet: String,
}

/// Why a search found nothing to show.
#[derive(Debug, PartialEq)]
pub enum Fail {
    /// DuckDuckGo answered with its "are you a robot?" page.
    RobotCheck,
    /// Network, status or size trouble, in words.
    Other(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::RobotCheck => f.write_str("DuckDuckGo asked for a robot check instead of answering; try again in a minute"),
            Fail::Other(s) => f.write_str(s),
        }
    }
}

/// The web search's own client (None while `WEB_SEARCH` is off). `proxy` = the VPN's
/// socks5h URL when the tunnel is up. None too when that proxy cannot be set up: then
/// there is no web search, never a direct one past the VPN.
pub fn client(proxy: Option<String>) -> Option<reqwest::Client> {
    if !WEB_SEARCH {
        return None;
    }
    let mut b = reqwest::Client::builder()
        .user_agent(crate::rss::UA)
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20));
    if let Some(p) = proxy {
        b = b.proxy(reqwest::Proxy::all(p).ok()?);
    }
    b.build().ok()
}

/// Search DuckDuckGo for `query` with `http`; at most `limit` results.
pub async fn search(http: &reqwest::Client, query: &str, limit: usize) -> Result<Vec<Hit>, Fail> {
    let body: String = url::form_urlencoded::Serializer::new(String::new()).append_pair("q", query).finish();
    let resp = http
        .post(endpoint())
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| Fail::Other(format!("could not reach DuckDuckGo: {}", without_url(&e))))?;
    let status = resp.status();
    // 202 is how DuckDuckGo says "robot check" (measured on the lite page).
    if status.as_u16() == 202 {
        return Err(Fail::RobotCheck);
    }
    if !status.is_success() {
        return Err(Fail::Other(format!("DuckDuckGo answered HTTP {}", status.as_u16())));
    }
    if resp.content_length().is_some_and(|n| n as usize > MAX_PAGE) {
        return Err(Fail::Other("DuckDuckGo's answer was too big to be a results page".into()));
    }
    let bytes = resp.bytes().await.map_err(|e| Fail::Other(format!("DuckDuckGo's answer broke off: {}", without_url(&e))))?;
    if bytes.len() > MAX_PAGE {
        return Err(Fail::Other("DuckDuckGo's answer was too big to be a results page".into()));
    }
    let mut hits = parse(&String::from_utf8_lossy(&bytes))?;
    hits.truncate(limit);
    Ok(hits)
}

/// A reqwest error without the request URL in it (the URL holds nothing secret
/// here, but every error in ZenTorrent is written this way).
fn without_url(e: &reqwest::Error) -> String {
    let mut s = e.to_string();
    if let Some(u) = e.url() {
        s = s.replace(u.as_str(), "DuckDuckGo");
    }
    s
}

/// The results on one DuckDuckGo HTML page, ads left out.
pub fn parse(html: &str) -> Result<Vec<Hit>, Fail> {
    static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)<a([^>]*?)class="result__a"([^>]*)>(.*?)</a>"#).unwrap());
    static HREF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"href="([^"]*)""#).unwrap());
    static SNIPPET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)class="result__snippet"[^>]*>(.*?)</(?:a|div|td)>"#).unwrap());
    if html.contains("anomaly-modal") || html.contains("anomaly.js") {
        return Err(Fail::RobotCheck);
    }
    let mut hits = Vec::new();
    // Each result is one `<div class="result …">`; the first piece is the page head.
    for block in html.split(r#"<div class="result "#).skip(1) {
        let class = block.split('"').next().unwrap_or("");
        if class.contains("result--ad") {
            continue;
        }
        let Some(t) = TITLE.captures(block) else { continue };
        let attrs = format!("{} {}", &t[1], &t[2]);
        let Some(href) = HREF.captures(&attrs).map(|c| decode_entities(&c[1])) else { continue };
        let Some(url) = real_url(&href) else { continue };
        let title = text(&t[3]);
        if title.is_empty() {
            continue;
        }
        let snippet = SNIPPET.captures(block).map(|c| text(&c[1])).unwrap_or_default();
        let site = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string())).unwrap_or_default();
        hits.push(Hit { title, url, site, snippet });
    }
    Ok(hits)
}

/// The page a result points at: DuckDuckGo's own redirect (`//duckduckgo.com/l/?uddg=…`)
/// unwrapped; ad clicks, non-web links, magnets and .torrent files dropped.
fn real_url(href: &str) -> Option<String> {
    let full = if href.starts_with("//") { format!("https:{href}") } else { href.to_string() };
    let mut u = url::Url::parse(&full).ok()?;
    if u.host_str().is_some_and(|h| h.ends_with("duckduckgo.com")) {
        if u.path().starts_with("/y.js") {
            return None; // an ad click
        }
        let target = u.query_pairs().find(|(k, _)| k == "uddg").map(|(_, v)| v.into_owned())?;
        u = url::Url::parse(&target).ok()?;
    }
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    if u.path().to_ascii_lowercase().ends_with(".torrent") {
        return None;
    }
    Some(u.to_string())
}

/// Tags out, entities decoded, white space folded.
fn text(fragment: &str) -> String {
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
    let plain = decode_entities(&TAG.replace_all(fragment, ""));
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The HTML entities a results page uses (named ones DuckDuckGo writes, and numeric ones).
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        // Look for the `;` in the next few BYTES; it is ASCII, so where it sits is always a
        // character boundary (slicing a fixed byte count could split an "æ" in half).
        let Some(end) = rest.as_bytes().iter().take(12).position(|&b| b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let ch = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if name.starts_with("#x") || name.starts_with("#X") => u32::from_str_radix(&name[2..], 16).ok().and_then(char::from_u32),
            _ if name.starts_with('#') => name[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The shape of a real results page (2026-12-19), with invented results.
    pub fn page(results: &[&str]) -> String {
        format!(
            r#"<html><head><title>q at DuckDuckGo</title></head><body><div class="serp__results"><div id="links" class="results">{}</div></div></body></html>"#,
            results.join("\n")
        )
    }

    pub fn result(class_extra: &str, href: &str, title: &str, snippet: &str) -> String {
        format!(
            r#"<div class="result results_links results_links_deep web-result {class_extra}">
  <div class="links_main links_deep result__body"> <!-- This is the visible part -->
    <h2 class="result__title">
      <a rel="nofollow" class="result__a" href="{href}">{title}</a>
    </h2>
    <div class="result__extras"><div class="result__extras__url">
      <a class="result__url" href="{href}">example</a></div></div>
    <a class="result__snippet" href="{href}">{snippet}</a>
    <div class="clear"></div>
  </div>
</div>"#
        )
    }

    #[test]
    fn results_are_read_with_title_site_and_snippet() {
        let html = page(&[
            &result("", "https://en.wikipedia.org/wiki/Example_Album", "Example Album - Wikipedia",
                "Example Album is the twelfth studio <b>album</b> by the band. It was released on July 12, 2024."),
            &result("", "https://www.example.com/news", "News &amp; more", "Fish &#x27;n&#39; chips&nbsp;today"),
        ]);
        let hits = parse(&html).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Example Album - Wikipedia");
        assert_eq!(hits[0].site, "en.wikipedia.org");
        assert_eq!(hits[0].snippet, "Example Album is the twelfth studio album by the band. It was released on July 12, 2024.");
        assert_eq!(hits[1].title, "News & more");
        assert_eq!(hits[1].site, "example.com");
        assert_eq!(hits[1].snippet, "Fish 'n' chips today");
    }

    #[test]
    fn duckduckgo_redirects_are_unwrapped_and_ads_left_out() {
        let html = page(&[
            &result("result--ad", "https://duckduckgo.com/y.js?ad_domain=shop.example&amp;u3=x", "Buy now", "an ad"),
            &result("", "//duckduckgo.com/l/?uddg=https%3A%2F%2Fgenius.com%2Falbums%2FX%3Fa%3D1&amp;rut=abc", "X on Genius", "lyrics"),
        ]);
        let hits = parse(&html).unwrap();
        assert_eq!(hits.len(), 1, "the ad is skipped: {hits:?}");
        assert_eq!(hits[0].url, "https://genius.com/albums/X?a=1");
        assert_eq!(hits[0].site, "genius.com");
    }

    #[test]
    fn magnets_and_torrent_files_are_never_handed_on() {
        let html = page(&[
            &result("", "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567", "a magnet", ""),
            &result("", "https://files.example/thing.TORRENT", "a torrent file", ""),
            &result("", "https://www.example.org/review", "A review", "words"),
        ]);
        let hits = parse(&html).unwrap();
        assert_eq!(hits.iter().map(|h| h.title.as_str()).collect::<Vec<_>>(), vec!["A review"]);
    }

    #[test]
    fn the_robot_check_page_is_named_not_read_as_no_results() {
        let html = r#"<html><script src="/dist/anomaly.js?sv=lite&cc=botnet"></script><div class="anomaly-modal__mask"></div></html>"#;
        assert_eq!(parse(html), Err(Fail::RobotCheck));
        assert_eq!(parse(&page(&[])), Ok(vec![]));
    }

    /// Should reqwest's http2 feature be turned on for the web search (it was, briefly, on
    /// 2026-12-19, and Cargo then turns it on for every client), every other client that can
    /// reach an outside server (trackers, feeds, log-in, VPN, updater, player engine, OMDb,
    /// Claude, librqbit's tracker client) must say `http1_only()`, so trackers and the
    /// update channel see exactly what they saw before 0.10.31. Loopback-only clients
    /// (`no_proxy`: Ollama, MCP) never negotiate HTTP/2 and are left as they are.
    #[test]
    fn only_the_web_search_may_speak_http2() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = vec![root.join("vendor/librqbit/src/session.rs")];
        let mut dirs = vec![root.join("src")];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("moe/web.rs") {
                    files.push(p);
                }
            }
        }
        let mut unpinned = Vec::new();
        for f in &files {
            let src = std::fs::read_to_string(f).unwrap();
            // Test code builds plain-http clients against local stand-ins.
            let code = src.split("#[cfg(test)]").next().unwrap();
            let lines: Vec<&str> = code.lines().collect();
            for (i, l) in lines.iter().enumerate() {
                if !(l.contains("Client::builder()") || l.contains("ClientBuilder::new()")) {
                    continue;
                }
                let stmt = lines[i..lines.len().min(i + 14)].join("\n");
                let stmt = stmt.split(".build()").next().unwrap_or("");
                // librqbit's builder is picked in one place and finished a few lines on.
                let finish = if f.ends_with("session.rs") { lines[i..lines.len().min(i + 24)].join("\n") } else { stmt.to_string() };
                if !(stmt.contains("http1_only") || finish.contains("http1_only") || stmt.contains("no_proxy")) {
                    unpinned.push(format!("{}:{}", f.strip_prefix(root).unwrap().display(), i + 1));
                }
            }
        }
        // librqbit's unused API client (http_api_client.rs) is not compiled into ZenTorrent.
        assert!(unpinned.is_empty(), "clients that could start speaking HTTP/2: {unpinned:?}");
    }

    #[test]
    fn web_search_is_off_in_this_version() {
        assert!(!WEB_SEARCH, "switch it on only with the official API and a real qwen test");
        assert!(client(None).is_none() && client(Some("socks5h://127.0.0.1:1".into())).is_none());
        assert!(crate::vpn::Vpn::Off.web_client().is_none());
    }

    #[test]
    fn entities_decode_and_stray_ampersands_stay() {
        assert_eq!(decode_entities("R&amp;B &lt;3 &#246;l &#xE6;bler &copy; AT&T &"), "R&B <3 öl æbler &copy; AT&T &");
        // An ampersand right before letters that take several bytes each must not panic.
        assert_eq!(decode_entities("&æøåæøåæøå;"), "&æøåæøåæøå;");
    }
}
