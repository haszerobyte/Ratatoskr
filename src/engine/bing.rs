//! Bing's web results (`www.bing.com/search` and its Chinese deployment
//! `cn.bing.com/search`): a GET with the query, the country `cc` and the
//! options its own controls set, from a fresh [`super::browser`] client;
//! results in `li.b_algo`. Each link is a `bing.com/ck/a?…&u=a1<base64url>`
//! click-through whose `u` carries the destination, decoded here.
//!
//! The two deployments share their page structure. `www.bing.com` is often
//! unreachable from mainland China, where `cn.bing.com` answers instead (and
//! elsewhere `cn.bing.com` redirects to `www.bing.com`). The first search
//! asks both at once and remembers whichever answers; later searches go
//! straight to it and fall back to the other if it stops answering.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::stream::{FuturesUnordered, StreamExt};
use scraper::{Html, Selector};

use super::{Engine, EngineError, Hit, SafeSearch, SearchFuture, SearchRequest, TimeLimit, browser};
use crate::text::squash;

/// Bing's international deployment.
const INTL: &str = "https://www.bing.com/search";
/// Its deployment for mainland China, which answers where the international
/// one is blocked.
const CN: &str = "https://cn.bing.com/search";
/// No endpoint is known to answer yet.
const UNKNOWN: usize = usize::MAX;

/// The endpoint to ask, or the two of them while which one answers is still
/// unknown. A single endpoint (tests) is asked directly.
pub(crate) struct Endpoints {
    urls: Vec<String>,
    preferred: AtomicUsize,
}

impl Endpoints {
    pub(crate) fn single(url: String) -> Self {
        Self { urls: vec![url], preferred: AtomicUsize::new(0) }
    }

    /// The production pair: international first, China as the alternative.
    pub(crate) fn both() -> Self {
        Self { urls: vec![INTL.into(), CN.into()], preferred: AtomicUsize::new(UNKNOWN) }
    }

    pub(crate) fn from<I: IntoIterator<Item = String>>(urls: I) -> Self {
        let urls: Vec<String> = urls.into_iter().collect();
        assert!(!urls.is_empty(), "at least one endpoint");
        let preferred = if urls.len() == 1 { 0 } else { UNKNOWN };
        Self { urls, preferred: AtomicUsize::new(preferred) }
    }

    /// Ask the remembered endpoint, or race all of them when none is known
    /// yet; fall back to the others when the remembered one fails. The first
    /// endpoint to answer becomes the remembered one.
    pub(crate) async fn ask<'a, T, F, Fut>(&'a self, attempt: F) -> Result<T, EngineError>
    where
        T: 'a,
        F: Fn(&'a str) -> Fut + Copy + Sync,
        Fut: Future<Output = Result<T, EngineError>> + Send + 'a,
    {
        if self.urls.len() == 1 {
            return attempt(&self.urls[0]).await;
        }
        let preferred = self.preferred.load(Ordering::Relaxed);
        if preferred < self.urls.len() {
            match attempt(&self.urls[preferred]).await {
                Ok(value) => return Ok(value),
                Err(first) => {
                    let mut failure = first;
                    for (index, url) in self.urls.iter().enumerate().filter(|(i, _)| *i != preferred) {
                        match attempt(url).await {
                            Ok(value) => {
                                self.preferred.store(index, Ordering::Relaxed);
                                return Ok(value);
                            }
                            Err(error) => failure = combine(failure, error),
                        }
                    }
                    return Err(failure);
                }
            }
        }
        let mut attempts = FuturesUnordered::new();
        for (index, url) in self.urls.iter().enumerate() {
            attempts.push(async move { (index, attempt(url).await) });
        }
        let mut failure: Option<EngineError> = None;
        while let Some((index, result)) = attempts.next().await {
            match result {
                Ok(value) => {
                    self.preferred.store(index, Ordering::Relaxed);
                    return Ok(value);
                }
                Err(error) => {
                    failure = Some(match failure {
                        Some(seen) => combine(seen, error),
                        None => error,
                    })
                }
            }
        }
        Err(failure.expect("at least one endpoint"))
    }
}

/// The failure to report when every endpoint failed: a refusal if there was
/// one (the engine said no, so rest it), otherwise the latest failure.
fn combine(first: EngineError, next: EngineError) -> EngineError {
    if next.is_refusal() {
        next
    } else if first.is_refusal() {
        first
    } else {
        next
    }
}

pub struct Bing {
    sessions: browser::Sessions,
    endpoints: Endpoints,
}

impl Bing {
    /// A fresh browser for every search ([`browser::Sessions`]). Asks both of
    /// Bing's deployments: `www.bing.com` and, for mainland China, `cn.bing.com`.
    pub fn new(timeout: std::time::Duration) -> Self {
        Self { sessions: browser::Sessions::Fresh(timeout), endpoints: Endpoints::both() }
    }

    /// Tests point this at a fake.
    pub fn with_endpoint(http: wreq::Client, endpoint: &str) -> Self {
        Self {
            sessions: browser::Sessions::Fixed(http, browser::Family::Chromium),
            endpoints: Endpoints::single(endpoint.to_string()),
        }
    }

    /// Tests race and fall back between several fakes.
    pub fn with_endpoints(http: wreq::Client, endpoints: &[&str]) -> Self {
        Self {
            sessions: browser::Sessions::Fixed(http, browser::Family::Chromium),
            endpoints: Endpoints::from(endpoints.iter().map(|e| e.to_string())),
        }
    }
}

impl Engine for Bing {
    fn name(&self) -> &'static str {
        "bing"
    }

    fn search<'a>(&'a self, query: &'a str, limit: usize) -> SearchFuture<'a> {
        Box::pin(async move { self.search_request(&SearchRequest::new(query, limit)).await })
    }

    fn search_in<'a>(&'a self, query: &'a str, limit: usize, country: Option<&'a str>) -> SearchFuture<'a> {
        Box::pin(async move { self.search_request(&SearchRequest::new(query, limit).country(country)).await })
    }

    fn search_request<'a>(&'a self, req: &'a SearchRequest) -> SearchFuture<'a> {
        Box::pin(async move { self.endpoints.ask(|endpoint| async move { self.ask(endpoint, req).await }).await })
    }
}

impl Bing {
    async fn ask(&self, endpoint: &str, req: &SearchRequest) -> Result<Vec<Hit>, EngineError> {
        let (http, family) = self.sessions.open();
        let mut request = http.get(endpoint).query(&params(req, today()));
        if let Some(language) = req.country.as_deref().and_then(|c| browser::accept_language(c, family)) {
            request = request.header("accept-language", language);
        }
        let body = browser::read_page(request, "b_algo").await?;
        parse(&body, req.limit)
    }
}

/// Days since the Unix epoch: Bing's year filter is a range of days.
fn today() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() / 86_400).unwrap_or(0)
}

/// The query string Bing's own search box and filters send: the query `q`
/// (and `pq`), the country `cc`, safe search `adlt`, a date filter `filters`
/// (`ez1` past day, `ez2` week, `ez3` month, `ez5_<from>_<to>` a range of
/// days), and the next page's first result `first`. Bing personalises results
/// by location and shifts them between any two cookieless requests, so
/// whether it honours the date filter and the page from a fresh session could
/// not be confirmed; they are what its own page sends.
pub fn params(req: &SearchRequest, today: u64) -> Vec<(&'static str, String)> {
    let mut params = vec![("q", req.query.clone()), ("pq", req.query.clone())];
    if let Some(country) = &req.country {
        params.push(("cc", country.to_ascii_lowercase()));
    }
    params.push((
        "adlt",
        match req.safesearch {
            SafeSearch::On => "strict",
            SafeSearch::Moderate => "moderate",
            SafeSearch::Off => "off",
        }
        .into(),
    ));
    if let Some(time) = req.time {
        let code = match time {
            TimeLimit::Day => "ez1".to_string(),
            TimeLimit::Week => "ez2".to_string(),
            TimeLimit::Month => "ez3".to_string(),
            TimeLimit::Year => format!("ez5_{}_{today}", today.saturating_sub(365)),
        };
        params.push(("filters", format!("ex1:\"{code}\"")));
    }
    if req.page > 1 {
        params.push(("first", ((req.page - 1) * 10 + 1).to_string()));
    }
    params
}

/// Results from a Bing results page; an unrecognised page is a Parse error.
pub fn parse(page: &str, limit: usize) -> Result<Vec<Hit>, EngineError> {
    let document = Html::parse_document(page);
    let item = Selector::parse("li.b_algo").expect("selector");
    let link = Selector::parse("h2 a[href]").expect("selector");
    let snippet = Selector::parse("p").expect("selector");
    let mut hits = Vec::new();
    for block in document.select(&item) {
        let Some(anchor) = block.select(&link).next() else { continue };
        let Some(url) = anchor.value().attr("href").and_then(real_url) else { continue };
        hits.push(Hit {
            title: squash(&anchor.text().collect::<String>()),
            url,
            snippet: block.select(&snippet).next().map(|p| squash(&p.text().collect::<String>())).unwrap_or_default(),
        });
        if hits.len() >= limit {
            break;
        }
    }
    if hits.is_empty() && !page.contains("b_no") && !page.contains("There are no results") {
        return Err(EngineError::Parse("no result items".into()));
    }
    Ok(hits)
}

/// A result's destination: Bing's `ck/a` click-through unwrapped (its `u` is
/// `a1` and the URL in base64url), ads dropped, anything not http(s) dropped.
fn real_url(href: &str) -> Option<String> {
    let parsed = url::Url::parse(href).ok()?;
    let host = parsed.host_str().unwrap_or("");
    if host.ends_with("bing.com") && parsed.path().starts_with("/aclick") {
        return None;
    }
    let target = if host.ends_with("bing.com") && parsed.path().starts_with("/ck/a") {
        let u = parsed.query_pairs().find(|(k, _)| k == "u").map(|(_, v)| v.into_owned())?;
        String::from_utf8(base64url(u.strip_prefix("a1")?)?).ok()?
    } else {
        href.to_string()
    };
    let target = url::Url::parse(&target).ok()?;
    matches!(target.scheme(), "http" | "https").then(|| target.to_string())
}

/// Decode unpadded base64url; None on a character outside its alphabet.
fn base64url(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0);
    for c in text.bytes().filter(|&c| c != b'=') {
        buffer = (buffer << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESULTS: &str = include_str!("../../tests/fixtures/meta/bing_results.html");

    #[test]
    fn a_real_results_page_parses_with_unwrapped_links() {
        let hits = parse(RESULTS, 10).unwrap();
        assert!(hits.len() >= 5, "{}", hits.len());
        assert!(hits.iter().all(|h| h.url.starts_with("http") && !h.url.contains("bing.com/ck/")), "{hits:?}");
        assert_eq!(hits[0].url, "https://www.raspberrypi.com/");
        assert!(!hits[0].title.is_empty() && !hits[0].snippet.is_empty(), "{:?}", hits[0]);
        assert_eq!(parse(RESULTS, 2).unwrap().len(), 2);
        assert!(matches!(parse("<html><body>new layout</body></html>", 5), Err(EngineError::Parse(_))));
    }

    #[test]
    fn links_unwrap_and_ads_drop() {
        assert_eq!(
            real_url("https://www.bing.com/ck/a?!&p=x&u=a1aHR0cHM6Ly90b2tpby5ycy8&ntb=1").as_deref(),
            Some("https://tokio.rs/")
        );
        assert_eq!(real_url("https://www.bing.com/aclick?ld=x"), None);
        assert_eq!(real_url("https://www.bing.com/ck/a?u=a1amF2YXNjcmlwdDp4"), None, "javascript: is dropped");
        assert_eq!(real_url("https://example.com/direct").as_deref(), Some("https://example.com/direct"));
        assert_eq!(base64url("aGk").as_deref(), Some(&b"hi"[..]));
    }

    #[test]
    fn options_become_bings_own_parameters() {
        let req = SearchRequest::new("rust", 5)
            .country(Some("in"))
            .time(Some(TimeLimit::Year))
            .page(3)
            .safesearch(SafeSearch::On);
        let params = params(&req, 20_000);
        let get = |key: &str| params.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("cc"), Some("in"));
        assert_eq!(get("adlt"), Some("strict"));
        assert_eq!(get("filters"), Some("ex1:\"ez5_19635_20000\""));
        assert_eq!(get("first"), Some("21"));
        let plain = params_of_plain();
        assert!(!plain.iter().any(|(k, _)| *k == "filters" || *k == "first" || *k == "cc"), "{plain:?}");
    }

    fn params_of_plain() -> Vec<(&'static str, String)> {
        params(&SearchRequest::new("rust", 5), 1)
    }

    async fn only_fast(endpoint: &str) -> Result<i32, EngineError> {
        if endpoint.contains("fast") { Ok(1) } else { std::future::pending().await }
    }

    async fn only_a(endpoint: &str) -> Result<i32, EngineError> {
        if endpoint.contains("a.") { Ok(1) } else { Err(EngineError::Transport("down".into())) }
    }

    async fn only_b(endpoint: &str) -> Result<i32, EngineError> {
        if endpoint.contains("b.") { Ok(1) } else { Err(EngineError::Transport("down".into())) }
    }

    async fn b_is_a_refusal(endpoint: &str) -> Result<i32, EngineError> {
        if endpoint.contains("a.") {
            Err(EngineError::Transport("unreachable".into()))
        } else {
            Err(EngineError::Refused("bot challenge".into()))
        }
    }

    #[tokio::test]
    async fn the_first_search_races_the_endpoints_and_remembers_the_first_to_answer() {
        let endpoints =
            Endpoints::from(["https://slow.example/search", "https://fast.example/search"].map(String::from));
        // The slow endpoint never answers: the fast one's result comes back.
        let got =
            tokio::time::timeout(std::time::Duration::from_secs(1), endpoints.ask(only_fast)).await.expect("answered");
        assert_eq!(got, Ok(1));
        assert_eq!(endpoints.preferred.load(Ordering::Relaxed), 1, "the answering endpoint is remembered");
    }

    #[tokio::test]
    async fn a_remembered_endpoint_is_asked_alone_and_the_other_is_a_fallback() {
        let endpoints = Endpoints::from(["https://a.example/search", "https://b.example/search"].map(String::from));
        endpoints.preferred.store(0, Ordering::Relaxed);
        let got = endpoints.ask(only_a).await.unwrap();
        assert_eq!(got, 1);
        assert_eq!(endpoints.preferred.load(Ordering::Relaxed), 0, "the remembered endpoint answered");

        // The remembered one fails: the other is tried and remembered.
        let _: i32 = endpoints.ask(only_b).await.unwrap();
        assert_eq!(endpoints.preferred.load(Ordering::Relaxed), 1, "the fallback is remembered");
    }

    #[tokio::test]
    async fn a_refusal_from_the_last_endpoint_is_reported_as_one() {
        let endpoints = Endpoints::from(["https://a.example/search", "https://b.example/search"].map(String::from));
        let result: Result<i32, EngineError> = endpoints.ask(b_is_a_refusal).await;
        assert!(matches!(result, Err(EngineError::Refused(_))), "a refusal trips the breaker: {result:?}");
    }
}
