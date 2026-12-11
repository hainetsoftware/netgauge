use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::RETRY_AFTER;
use reqwest::{Client, StatusCode};
use serde_json::Value;
use tokio::sync::{watch, Mutex};
use tokio::time::timeout;
use url::form_urlencoded;

use crate::domain::{
    canonicalize_provider_server_id, sanitize_display_text, AppError, DirectoryQueryStatus,
    ErrorCode, Server, MAX_LABEL_CHARS, MAX_SAFE_INTEGER,
};
use crate::provider::ookla::parse_server_id_value;

pub const CONFIG_SDK_BASE_URL: &str = "https://www.speedtest.net/api/js/config-sdk";
pub const MAX_DIRECTORY_RESPONSE_BYTES: usize = 524_288;
pub const MAX_DIRECTORY_RAW_ENTRIES: usize = 30;
pub const MAX_DIRECTORY_QUERY_SCALARS: usize = 128;
pub const DIRECTORY_TIMEOUT: Duration = Duration::from_secs(10);
pub const DIRECTORY_CACHE_CAPACITY: usize = 32;
pub const DIRECTORY_CACHE_TTL: Duration = Duration::from_secs(60);
pub const DIRECTORY_RETRY_BACKOFF: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
enum DirectoryOp {
    Search,
    Lookup,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    op: DirectoryOp,
    term: String,
    locale: String,
}

#[derive(Debug, Clone)]
pub struct DirectorySearchResult {
    pub servers: Vec<Server>,
    pub status: DirectoryQueryStatus,
}

#[derive(Debug, Clone)]
enum CachedEntry {
    Search(DirectorySearchResult),
    Lookup(Option<Server>),
}

struct CacheSlot {
    value: CachedEntry,
    expires_at: Instant,
}

struct InFlightSlot {
    result_rx: watch::Receiver<Option<Result<CachedEntry, AppError>>>,
    cancel_tx: watch::Sender<bool>,
    subscribers: Arc<AtomicUsize>,
    id: u64,
}

struct DirectoryState {
    cache: HashMap<CacheKey, CacheSlot>,
    lru: VecDeque<CacheKey>,
    in_flight: HashMap<CacheKey, InFlightSlot>,
    next_flight_id: u64,
    suppression: Option<(ErrorCode, Instant)>,
}

fn build_suppression_error(code: ErrorCode, until: Instant, now: Instant) -> AppError {
    let remaining_ms = (until.saturating_duration_since(now).as_millis() as u64).max(1);
    let msg = if code == ErrorCode::RateLimited {
        "directory requests are temporarily rate-limited"
    } else {
        "directory requests are temporarily suppressed after Retry-After"
    };
    AppError::new(code, true, Some(msg)).with_retry_after(Some(remaining_ms))
}

impl DirectoryState {
    fn new() -> Self {
        Self {
            cache: HashMap::new(),
            lru: VecDeque::new(),
            in_flight: HashMap::new(),
            next_flight_id: 1,
            suppression: None,
        }
    }

    fn active_suppression(&mut self, now: Instant) -> Option<(ErrorCode, Instant)> {
        if let Some((code, until)) = self.suppression {
            if now < until {
                return Some((code, until));
            }
            self.suppression = None;
        }
        None
    }

    fn publish_suppression(&mut self, code: ErrorCode, wait_ms: u64, now: Instant) -> Instant {
        let candidate_until = now
            .checked_add(Duration::from_millis(wait_ms.max(1)))
            .unwrap_or_else(|| now + Duration::from_secs(365 * 86_400));
        if let Some((_, existing_until)) = self.active_suppression(now) {
            if candidate_until <= existing_until {
                return existing_until;
            }
        }
        self.suppression = Some((code, candidate_until));
        candidate_until
    }

    fn get_cached(&mut self, key: &CacheKey, now: Instant) -> Option<CachedEntry> {
        if let Some(slot) = self.cache.get(key) {
            if now < slot.expires_at {
                return Some(slot.value.clone());
            }
        }
        self.cache.remove(key);
        self.lru.retain(|k| k != key);
        None
    }

    fn put_cached(&mut self, key: CacheKey, value: CachedEntry, now: Instant) {
        self.cache.retain(|_, v| now < v.expires_at);
        self.lru.retain(|k| self.cache.contains_key(k) && k != &key);
        if self.cache.len() >= DIRECTORY_CACHE_CAPACITY {
            if let Some(oldest) = self.lru.pop_front() {
                self.cache.remove(&oldest);
            }
        }
        self.cache.insert(
            key.clone(),
            CacheSlot {
                value,
                expires_at: now + DIRECTORY_CACHE_TTL,
            },
        );
        self.lru.push_back(key);
    }
}

struct SubscriberGuard {
    state: Arc<Mutex<DirectoryState>>,
    key: CacheKey,
    flight_id: u64,
    subscribers: Arc<AtomicUsize>,
    cancel_tx: watch::Sender<bool>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        if self.subscribers.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Last waiter cancelled/dropped: abort the shared fetch and free the key.
            let _ = self.cancel_tx.send(true);
            if let Ok(mut guard) = self.state.try_lock() {
                if guard
                    .in_flight
                    .get(&self.key)
                    .is_some_and(|slot| slot.id == self.flight_id)
                {
                    guard.in_flight.remove(&self.key);
                }
            } else {
                let state = self.state.clone();
                let key = self.key.clone();
                let flight_id = self.flight_id;
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let mut guard = state.lock().await;
                        if guard
                            .in_flight
                            .get(&key)
                            .is_some_and(|slot| slot.id == flight_id)
                        {
                            guard.in_flight.remove(&key);
                        }
                    });
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct DirectoryClient {
    http: Client,
    base_url: String,
    state: Arc<Mutex<DirectoryState>>,
}

impl DirectoryClient {
    pub fn new(user_agent: String) -> Result<Self, AppError> {
        Self::with_base_url(CONFIG_SDK_BASE_URL.to_string(), user_agent)
    }

    pub fn with_base_url(base_url: String, user_agent: String) -> Result<Self, AppError> {
        let http = Client::builder()
            .user_agent(user_agent)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DIRECTORY_TIMEOUT)
            .build()
            .map_err(|e| {
                AppError::new(
                    ErrorCode::DirectoryUnavailable,
                    true,
                    Some(&format!("failed to construct HTTPS client: {e}")),
                )
            })?;
        Ok(Self {
            http,
            base_url,
            state: Arc::new(Mutex::new(DirectoryState::new())),
        })
    }

    pub async fn search(
        &self,
        raw_query: &str,
        locale: &str,
    ) -> Result<DirectorySearchResult, AppError> {
        let trimmed = raw_query.trim();
        let scalar_len = trimmed.chars().count();
        if !(3..=MAX_DIRECTORY_QUERY_SCALARS).contains(&scalar_len) {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("search query must be between 3 and 128 characters"),
            ));
        }
        if trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("digits-only queries must use exact server ID lookup"),
            ));
        }

        let key = CacheKey {
            op: DirectoryOp::Search,
            term: trimmed.to_string(),
            locale: locale.to_string(),
        };

        match self.execute_coalesced(key).await? {
            CachedEntry::Search(res) => Ok(res),
            CachedEntry::Lookup(_) => unreachable!(),
        }
    }

    pub async fn lookup(&self, raw_id: &str, locale: &str) -> Result<Option<Server>, AppError> {
        let canonical_id = canonicalize_provider_server_id(raw_id).ok_or_else(|| {
            AppError::new(
                ErrorCode::InvalidInput,
                false,
                Some("server ID must be positive ASCII digits"),
            )
        })?;

        let key = CacheKey {
            op: DirectoryOp::Lookup,
            term: canonical_id,
            locale: locale.to_string(),
        };

        match self.execute_coalesced(key).await? {
            CachedEntry::Lookup(res) => Ok(res),
            CachedEntry::Search(_) => unreachable!(),
        }
    }

    async fn execute_coalesced(&self, key: CacheKey) -> Result<CachedEntry, AppError> {
        let (mut result_rx, _sub_guard) = {
            let mut guard = self.state.lock().await;
            let now = Instant::now();
            if let Some(cached) = guard.get_cached(&key, now) {
                return Ok(cached);
            }
            if let Some((code, until)) = guard.active_suppression(now) {
                return Err(build_suppression_error(code, until, now));
            }

            if let Some(existing) = guard.in_flight.get(&key) {
                existing.subscribers.fetch_add(1, Ordering::AcqRel);
                let sub_guard = SubscriberGuard {
                    state: self.state.clone(),
                    key: key.clone(),
                    flight_id: existing.id,
                    subscribers: existing.subscribers.clone(),
                    cancel_tx: existing.cancel_tx.clone(),
                };
                (existing.result_rx.clone(), sub_guard)
            } else {
                let flight_id = guard.next_flight_id;
                guard.next_flight_id += 1;
                let (result_tx, result_rx) = watch::channel(None);
                let (cancel_tx, cancel_rx) = watch::channel(false);
                let subscribers = Arc::new(AtomicUsize::new(1));

                guard.in_flight.insert(
                    key.clone(),
                    InFlightSlot {
                        result_rx: result_rx.clone(),
                        cancel_tx: cancel_tx.clone(),
                        subscribers: subscribers.clone(),
                        id: flight_id,
                    },
                );

                let client = self.clone();
                let key_owned = key.clone();
                tokio::spawn(async move {
                    let res = client.run_owned_flight(&key_owned, cancel_rx).await;
                    let mut guard = client.state.lock().await;
                    if let Ok(ref entry) = res {
                        guard.put_cached(key_owned.clone(), entry.clone(), Instant::now());
                    }
                    if guard
                        .in_flight
                        .get(&key_owned)
                        .is_some_and(|slot| slot.id == flight_id)
                    {
                        guard.in_flight.remove(&key_owned);
                    }
                    let _ = result_tx.send(Some(res));
                });

                let sub_guard = SubscriberGuard {
                    state: self.state.clone(),
                    key: key.clone(),
                    flight_id,
                    subscribers,
                    cancel_tx,
                };
                (result_rx, sub_guard)
            }
        };

        // Waiter enforces its own independent operation deadline.
        let wait_outcome = timeout(DIRECTORY_TIMEOUT, async move {
            loop {
                if let Some(res) = result_rx.borrow().clone() {
                    return res;
                }
                if result_rx.changed().await.is_err() {
                    return Err(AppError::new(
                        ErrorCode::DirectoryUnavailable,
                        true,
                        Some("directory request cancelled before completion"),
                    ));
                }
            }
        })
        .await;

        match wait_outcome {
            Ok(res) => res,
            Err(_) => Err(AppError::new(
                ErrorCode::DirectoryUnavailable,
                true,
                Some("directory request timed out"),
            )),
        }
    }

    async fn check_suppression(&self) -> Result<(), AppError> {
        let mut guard = self.state.lock().await;
        let now = Instant::now();
        if let Some((code, until)) = guard.active_suppression(now) {
            return Err(build_suppression_error(code, until, now));
        }
        Ok(())
    }

    async fn publish_suppression(&self, code: ErrorCode, wait_ms: u64) {
        let mut guard = self.state.lock().await;
        guard.publish_suppression(code, wait_ms, Instant::now());
    }

    async fn active_suppression_window(&self) -> Option<(ErrorCode, Instant)> {
        let mut guard = self.state.lock().await;
        guard.active_suppression(Instant::now())
    }

    async fn run_owned_flight(
        &self,
        key: &CacheKey,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<CachedEntry, AppError> {
        if *cancel_rx.borrow() {
            return Err(AppError::new(
                ErrorCode::DirectoryUnavailable,
                true,
                Some("directory request cancelled before dispatch"),
            ));
        }
        self.check_suppression().await?;

        let deadline = Instant::now() + DIRECTORY_TIMEOUT;
        let url = match key.op {
            DirectoryOp::Search => build_search_url(&self.base_url, &key.term),
            DirectoryOp::Lookup => build_lookup_url(&self.base_url, &key.term),
        };

        let first = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                Err(AppError::new(
                    ErrorCode::DirectoryUnavailable,
                    true,
                    Some("directory request cancelled"),
                ))
            }
            r = timeout(DIRECTORY_TIMEOUT, self.fetch_once(&url, key)) => {
                match r {
                    Ok(res) => res,
                    Err(_) => Err(AppError::new(
                        ErrorCode::DirectoryUnavailable,
                        true,
                        Some("directory request timed out"),
                    )),
                }
            }
        };

        match first {
            Ok(entry) => Ok(entry),
            Err(err) if is_retryable_transient(&err) && !*cancel_rx.borrow() => {
                let now = Instant::now();
                let backoff_ms = err
                    .retry_after_ms
                    .unwrap_or(DIRECTORY_RETRY_BACKOFF.as_millis() as u64);
                let own_wake = now + Duration::from_millis(backoff_ms.max(1));
                let mut wake_at = own_wake;
                if let Some((sup_code, sup_until)) = self.active_suppression_window().await {
                    if sup_until > wake_at {
                        wake_at = sup_until;
                        if wake_at + Duration::from_millis(500) >= deadline {
                            return Err(build_suppression_error(sup_code, sup_until, now));
                        }
                    }
                }
                if wake_at + Duration::from_millis(500) >= deadline {
                    return Err(err);
                }
                if *cancel_rx.borrow() {
                    return Err(AppError::new(
                        ErrorCode::DirectoryUnavailable,
                        true,
                        Some("directory retry cancelled before backoff"),
                    ));
                }
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => {
                        return Err(AppError::new(
                            ErrorCode::DirectoryUnavailable,
                            true,
                            Some("directory retry cancelled during backoff"),
                        ));
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at)) => {}
                }
                if *cancel_rx.borrow() {
                    return Err(AppError::new(
                        ErrorCode::DirectoryUnavailable,
                        true,
                        Some("directory retry cancelled before dispatch"),
                    ));
                }
                self.check_suppression().await?;
                let attempt_budget = deadline.saturating_duration_since(Instant::now());
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => {
                        Err(AppError::new(
                            ErrorCode::DirectoryUnavailable,
                            true,
                            Some("directory retry cancelled"),
                        ))
                    }
                    r = timeout(attempt_budget, self.fetch_once(&url, key)) => {
                        match r {
                            Ok(res) => res,
                            Err(_) => Err(AppError::new(
                                ErrorCode::DirectoryUnavailable,
                                true,
                                Some("directory request timed out after retry"),
                            )),
                        }
                    }
                }
            }
            Err(err) => Err(err),
        }
    }

    async fn fetch_once(&self, url: &str, key: &CacheKey) -> Result<CachedEntry, AppError> {
        self.check_suppression().await?;
        let mut resp = self.http.get(url).send().await.map_err(|e| {
            let msg = if e.is_timeout() {
                "directory request timed out"
            } else if e.is_connect() {
                "unable to connect to server directory"
            } else {
                "directory transport failure"
            };
            AppError::new(ErrorCode::DirectoryUnavailable, true, Some(msg))
        })?;

        let status = resp.status();
        let retry_after_ms = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after_ms)
            .map(|ms| ms.min(MAX_SAFE_INTEGER));

        if status.is_redirection() {
            return Err(AppError::new(
                ErrorCode::DirectoryUnavailable,
                false,
                Some("directory redirect rejected by security policy"),
            ));
        }
        if status == StatusCode::FORBIDDEN {
            return Err(AppError::new(
                ErrorCode::DirectoryForbidden,
                false,
                Some("directory access forbidden (HTTP 403)"),
            ));
        }
        if status == StatusCode::NOT_FOUND {
            return Err(AppError::new(
                ErrorCode::DirectoryUnavailable,
                false,
                Some("directory endpoint not found (HTTP 404)"),
            ));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            let effective = retry_after_ms.unwrap_or(DIRECTORY_RETRY_BACKOFF.as_millis() as u64);
            self.publish_suppression(ErrorCode::RateLimited, effective.max(1))
                .await;
            return Err(AppError::new(
                ErrorCode::RateLimited,
                true,
                Some("directory rate limit exceeded (HTTP 429)"),
            )
            .with_retry_after(Some(effective)));
        }
        if status.is_server_error() {
            if let Some(wait_ms) = retry_after_ms {
                self.publish_suppression(ErrorCode::DirectoryUnavailable, wait_ms.max(1))
                    .await;
            }
            return Err(AppError::new(
                ErrorCode::DirectoryUnavailable,
                true,
                Some(&format!(
                    "directory server error (HTTP {})",
                    status.as_u16()
                )),
            )
            .with_retry_after(retry_after_ms));
        }
        if status != StatusCode::OK {
            return Err(AppError::new(
                ErrorCode::DirectoryUnavailable,
                false,
                Some(&format!(
                    "unexpected directory HTTP status {}",
                    status.as_u16()
                )),
            ));
        }

        if let Some(len) = resp.content_length() {
            if len as usize > MAX_DIRECTORY_RESPONSE_BYTES {
                return Err(AppError::new(
                    ErrorCode::DirectoryInvalidResponse,
                    false,
                    Some("directory response exceeds 512 KiB limit"),
                ));
            }
        }

        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| {
            AppError::new(
                ErrorCode::DirectoryUnavailable,
                true,
                Some("interrupted reading directory response"),
            )
        })? {
            if body.len().saturating_add(chunk.len()) > MAX_DIRECTORY_RESPONSE_BYTES {
                return Err(AppError::new(
                    ErrorCode::DirectoryInvalidResponse,
                    false,
                    Some("directory response exceeded 512 KiB stream cap"),
                ));
            }
            body.extend_from_slice(&chunk);
        }

        match key.op {
            DirectoryOp::Search => {
                let servers = parse_directory_search_response(&body)?;
                let status = if servers.is_empty() {
                    DirectoryQueryStatus::Empty
                } else {
                    DirectoryQueryStatus::Ok
                };
                Ok(CachedEntry::Search(DirectorySearchResult {
                    servers,
                    status,
                }))
            }
            DirectoryOp::Lookup => {
                let server = parse_directory_lookup_response(&body, &key.term)?;
                Ok(CachedEntry::Lookup(server))
            }
        }
    }
}

fn is_retryable_transient(err: &AppError) -> bool {
    err.retryable && err.code == ErrorCode::DirectoryUnavailable
}

pub fn build_search_url(base_url: &str, trimmed_query: &str) -> String {
    let encoded: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("engine", "js")
        .append_pair("search", trimmed_query)
        .append_pair("https_functional", "true")
        .append_pair("limit", "30")
        .finish();
    format!("{base_url}?{encoded}")
}

pub fn build_lookup_url(base_url: &str, canonical_id: &str) -> String {
    let encoded: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("engine", "js")
        .append_pair("server_ids", canonical_id)
        .append_pair("https_functional", "true")
        .append_pair("limit", "1")
        .finish();
    format!("{base_url}?{encoded}")
}

pub fn parse_directory_search_response(body: &[u8]) -> Result<Vec<Server>, AppError> {
    let text = std::str::from_utf8(body).map_err(|_| {
        AppError::new(
            ErrorCode::DirectoryInvalidResponse,
            false,
            Some("directory response is not valid UTF-8"),
        )
    })?;
    let root: Value = serde_json::from_str(text).map_err(|_| {
        AppError::new(
            ErrorCode::DirectoryInvalidResponse,
            false,
            Some("directory response is not valid JSON"),
        )
    })?;
    let servers = root
        .as_object()
        .and_then(|o| o.get("servers"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::DirectoryInvalidResponse,
                false,
                Some("directory response missing servers array"),
            )
        })?;

    let mut out = Vec::new();
    for entry in servers.iter().take(MAX_DIRECTORY_RAW_ENTRIES) {
        if let Some(server) = project_directory_server(entry) {
            out.push(server);
        }
    }
    Ok(out)
}

pub fn parse_directory_lookup_response(
    body: &[u8],
    requested_canonical_id: &str,
) -> Result<Option<Server>, AppError> {
    let text = std::str::from_utf8(body).map_err(|_| {
        AppError::new(
            ErrorCode::DirectoryInvalidResponse,
            false,
            Some("directory lookup response is not valid UTF-8"),
        )
    })?;
    let root: Value = serde_json::from_str(text).map_err(|_| {
        AppError::new(
            ErrorCode::DirectoryInvalidResponse,
            false,
            Some("directory lookup response is not valid JSON"),
        )
    })?;
    let servers = root
        .as_object()
        .and_then(|o| o.get("servers"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::DirectoryInvalidResponse,
                false,
                Some("directory lookup response missing servers array"),
            )
        })?;

    for entry in servers.iter().take(MAX_DIRECTORY_RAW_ENTRIES) {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(raw_id_matches) = exact_returned_id_matches(obj.get("id"), requested_canonical_id)
        else {
            continue;
        };
        if raw_id_matches {
            if let Some(server) = project_directory_server(entry) {
                return Ok(Some(server));
            }
        }
    }

    Ok(None)
}

fn exact_returned_id_matches(val: Option<&Value>, requested_canonical_id: &str) -> Option<bool> {
    match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(trimmed == requested_canonical_id)
        }
        Value::Number(n) => n
            .as_u64()
            .map(|u| u > 0 && u.to_string() == requested_canonical_id),
        _ => None,
    }
}

fn project_directory_server(entry: &Value) -> Option<Server> {
    let obj = entry.as_object()?;
    let id = parse_server_id_value(obj.get("id"))?;
    let name = obj
        .get("sponsor")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    let city = obj
        .get("name")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    let country = obj
        .get("country")
        .and_then(|v| v.as_str())
        .and_then(|s| sanitize_display_text(s, MAX_LABEL_CHARS));
    let distance_km = match obj.get("distance") {
        Some(Value::Number(n)) => n.as_f64().filter(|d| d.is_finite() && *d >= 0.0),
        _ => None,
    };

    Some(Server {
        id,
        name,
        city,
        country,
        distance_km,
    })
}

pub fn parse_retry_after_ms(raw: &str) -> Option<u64> {
    parse_retry_after_ms_at(raw, time::OffsetDateTime::now_utc())
}

pub fn parse_retry_after_ms_at(raw: &str, now: time::OffsetDateTime) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.saturating_mul(1000).max(1));
    }
    let dt = parse_http_date(trimmed)?;
    let diff = dt - now;
    let ms = diff.whole_milliseconds();
    if ms <= 0 {
        Some(1)
    } else {
        Some((ms as u64).min(MAX_SAFE_INTEGER))
    }
}

fn parse_http_date(raw: &str) -> Option<time::OffsetDateTime> {
    let fmt_rfc2822 = time::format_description::well_known::Rfc2822;
    if let Ok(dt) = time::OffsetDateTime::parse(raw, &fmt_rfc2822) {
        return Some(dt);
    }
    // IMF-fixdate with "GMT" suffix: "Wed, 21 Oct 2015 07:28:00 GMT"
    if let Some(without_gmt) = raw.strip_suffix("GMT") {
        let replaced = format!("{without_gmt}+0000");
        if let Ok(dt) = time::OffsetDateTime::parse(&replaced, &fmt_rfc2822) {
            return Some(dt);
        }
    }
    None
}
