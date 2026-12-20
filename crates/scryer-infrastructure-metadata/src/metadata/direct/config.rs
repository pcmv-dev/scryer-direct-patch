use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use scryer_domain::CanonicalMediaTag;

pub const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
pub const DEFAULT_TVDB_BASE_URL: &str = "https://api4.thetvdb.com/v4";
pub const DEFAULT_ANIME_LISTS_URL: &str =
    "https://raw.githubusercontent.com/Fribb/anime-lists/master/anime-list-full.json";
pub const DEFAULT_TMDB_IMAGE_BASE: &str = "https://image.tmdb.org/t/p";
pub const DEFAULT_TVDB_IMAGE_BASE: &str = "https://artworks.thetvdb.com";

pub const ENV_TMDB_READ_ACCESS_TOKEN: &str = "TMDB_READ_ACCESS_TOKEN";
pub const ENV_TMDB_API_KEY: &str = "TMDB_API_KEY";
pub const ENV_TVDB_API_KEY: &str = "TVDB_API_KEY";
pub const ENV_TVDB_PIN: &str = "TVDB_PIN";
pub const ENV_TMDB_BASE_URL: &str = "SCRYER_TMDB_BASE_URL";
pub const ENV_TVDB_BASE_URL: &str = "SCRYER_TVDB_BASE_URL";
pub const ENV_ANIME_LISTS_URL: &str = "SCRYER_ANIME_LISTS_URL";
pub const ENV_ANIME_LISTS_CACHE_PATH: &str = "SCRYER_ANIME_LISTS_CACHE_PATH";

pub const CACHE_TTL: Duration = Duration::from_secs(10 * 60);
pub const CACHE_MAX_ENTRIES: usize = 512;

#[derive(Clone)]
pub enum TmdbAuth {
    Bearer(String),
    ApiKey(String),
}

impl fmt::Debug for TmdbAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
        }
    }
}

#[derive(Clone)]
pub struct DirectMetadataConfig {
    pub tmdb_auth: TmdbAuth,
    pub tvdb_api_key: String,
    pub tvdb_pin: Option<String>,
    pub tmdb_base_url: String,
    pub tvdb_base_url: String,
    pub anime_lists_url: String,
    pub anime_lists_cache_path: PathBuf,
    pub anime_lists_ttl: Duration,
    pub cache_ttl: Duration,
    pub max_concurrent_requests: usize,
}

impl fmt::Debug for DirectMetadataConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectMetadataConfig")
            .field("tmdb_auth", &self.tmdb_auth)
            .field("tvdb_api_key", &"<redacted>")
            .field("tvdb_pin", &self.tvdb_pin.as_ref().map(|_| "<redacted>"))
            .field("tmdb_base_url", &self.tmdb_base_url)
            .field("tvdb_base_url", &self.tvdb_base_url)
            .field("anime_lists_url", &self.anime_lists_url)
            .field("anime_lists_cache_path", &self.anime_lists_cache_path)
            .field("anime_lists_ttl", &self.anime_lists_ttl)
            .field("cache_ttl", &self.cache_ttl)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .finish()
    }
}

impl DirectMetadataConfig {
    pub fn from_env(data_dir: &Path) -> Result<Self, String> {
        let lookup = |name: &str| std::env::var(name).ok();
        Self::from_lookup(data_dir, lookup)
    }

    pub(crate) fn from_lookup<F>(data_dir: &Path, lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let read_trimmed = |name: &str| -> Option<String> {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };

        let mut missing = Vec::new();

        let tmdb_auth = if let Some(token) = read_trimmed(ENV_TMDB_READ_ACCESS_TOKEN) {
            Some(TmdbAuth::Bearer(token))
        } else if let Some(raw_key) = read_trimmed(ENV_TMDB_API_KEY) {
            // TMDB v4 Read Access Tokens are JWTs; accept them in TMDB_API_KEY too.
            if raw_key.starts_with("eyJ") && raw_key.contains('.') {
                Some(TmdbAuth::Bearer(raw_key))
            } else {
                Some(TmdbAuth::ApiKey(raw_key))
            }
        } else {
            missing.push(format!("{ENV_TMDB_READ_ACCESS_TOKEN} or {ENV_TMDB_API_KEY}"));
            None
        };

        let tvdb_api_key = match read_trimmed(ENV_TVDB_API_KEY) {
            Some(key) => Some(key),
            None => {
                missing.push(ENV_TVDB_API_KEY.to_string());
                None
            }
        };

        if !missing.is_empty() {
            return Err(format!(
                "direct metadata mode requires API credentials; missing env var(s): {}",
                missing.join(", ")
            ));
        }

        let tmdb_base_url = read_trimmed(ENV_TMDB_BASE_URL)
            .unwrap_or_else(|| DEFAULT_TMDB_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let tvdb_base_url = read_trimmed(ENV_TVDB_BASE_URL)
            .unwrap_or_else(|| DEFAULT_TVDB_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let anime_lists_url = read_trimmed(ENV_ANIME_LISTS_URL)
            .unwrap_or_else(|| DEFAULT_ANIME_LISTS_URL.to_string());
        let anime_lists_cache_path = read_trimmed(ENV_ANIME_LISTS_CACHE_PATH)
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("cache").join("anime-list-full.json"));

        Ok(Self {
            tmdb_auth: tmdb_auth.expect("validated above"),
            tvdb_api_key: tvdb_api_key.expect("validated above"),
            tvdb_pin: read_trimmed(ENV_TVDB_PIN),
            tmdb_base_url,
            tvdb_base_url,
            anime_lists_url,
            anime_lists_cache_path,
            anime_lists_ttl: Duration::from_secs(24 * 60 * 60),
            cache_ttl: CACHE_TTL,
            max_concurrent_requests: 8,
        })
    }
}

/// Bounded in-memory TTL cache with FIFO eviction.
pub(crate) struct TtlCache<K, V> {
    inner: Mutex<TtlCacheInner<K, V>>,
    ttl: Duration,
    max_entries: usize,
}

struct TtlCacheInner<K, V> {
    map: HashMap<K, (Instant, V)>,
    order: VecDeque<K>,
}

impl<K, V> TtlCache<K, V>
where
    K: Eq + std::hash::Hash + Clone,
    V: Clone,
{
    pub(crate) fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(TtlCacheInner {
                map: HashMap::new(),
                order: VecDeque::new(),
            }),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    pub(crate) fn get(&self, key: &K) -> Option<V> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some((expires_at, value)) = inner.map.get(key) {
            if *expires_at > now {
                return Some(value.clone());
            }
            inner.map.remove(key);
        }
        None
    }

    pub(crate) fn insert(&self, key: K, value: V) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expires_at = Instant::now() + self.ttl;
        if inner.map.contains_key(&key) {
            inner.map.insert(key, (expires_at, value));
            return;
        }
        while inner.map.len() >= self.max_entries {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            inner.map.remove(&oldest);
        }
        inner.order.push_back(key.clone());
        inner.map.insert(key, (expires_at, value));
    }
}

pub(crate) fn iso639_2_to_tmdb_bcp47(lang: &str) -> &'static str {
    match lang.trim().to_ascii_lowercase().as_str() {
        "eng" | "en" | "en-us" => "en-US",
        "spa" | "es" | "es-es" => "es-ES",
        "fra" | "fre" | "fr" | "fr-fr" => "fr-FR",
        "deu" | "ger" | "de" | "de-de" => "de-DE",
        "ita" | "it" | "it-it" => "it-IT",
        "por" | "pt" | "pt-br" => "pt-BR",
        "kor" | "ko" | "ko-kr" => "ko-KR",
        "zho" | "chi" | "zh" | "zh-cn" => "zh-CN",
        "zh-tw" => "zh-TW",
        "zh-hk" => "zh-HK",
        "jpn" | "ja" | "ja-jp" => "ja-JP",
        "nld" | "dut" | "nl" | "nl-nl" => "nl-NL",
        "ces" | "cze" | "cs" | "cs-cz" => "cs-CZ",
        "rus" | "ru" | "ru-ru" => "ru-RU",
        _ => "en-US",
    }
}

pub(crate) fn iso639_2_to_tvdb_code(lang: &str) -> &'static str {
    match lang.trim().to_ascii_lowercase().as_str() {
        "eng" | "en" | "en-us" => "eng",
        "spa" | "es" | "es-es" => "spa",
        "fra" | "fre" | "fr" | "fr-fr" => "fra",
        "deu" | "ger" | "de" | "de-de" => "deu",
        "ita" | "it" | "it-it" => "ita",
        "por" | "pt" | "pt-br" => "por",
        "kor" | "ko" | "ko-kr" => "kor",
        "zho" | "chi" | "zh" | "zh-cn" | "zh-tw" | "zh-hk" => "zho",
        "jpn" | "ja" | "ja-jp" => "jpn",
        "nld" | "dut" | "nl" | "nl-nl" => "nld",
        "ces" | "cze" | "cs" | "cs-cz" => "ces",
        "rus" | "ru" | "ru-ru" => "rus",
        _ => "eng",
    }
}

pub(crate) fn normalize_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut last_dash = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

pub(crate) fn normalized_title_key(name: &str) -> String {
    name.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(crate) fn parse_year_from_date(date: Option<&str>) -> Option<i32> {
    let raw = date?.trim();
    if raw.len() < 4 {
        return None;
    }
    raw[..4]
        .parse::<i32>()
        .ok()
        .filter(|year| (1800..=2200).contains(year))
}

pub(crate) fn normalize_iso_date(date: &str) -> Option<String> {
    let trimmed = date.trim();
    if trimmed.len() < 10 {
        return None;
    }
    let prefix = &trimmed[..10];
    let bytes = prefix.as_bytes();
    if bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        Some(prefix.to_string())
    } else {
        None
    }
}

pub(crate) fn normalize_imdb_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(digits) = trimmed.strip_prefix("tt") {
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Some(format!("tt{digits}"));
        }
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Some(format!("tt{trimmed}"));
    }
    None
}

pub(crate) fn imdb_id_to_numeric(raw: &str) -> Option<i64> {
    let normalized = normalize_imdb_id(raw)?;
    normalized.strip_prefix("tt")?.parse::<i64>().ok()
}

pub(crate) fn parse_positive_i64(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok().filter(|id| *id > 0)
}

pub(crate) fn genre_canonical_tags(genres: &[String], source: &str) -> Vec<CanonicalMediaTag> {
    genres
        .iter()
        .filter_map(|genre| {
            let trimmed = genre.trim();
            if trimmed.is_empty() {
                return None;
            }
            let slug = normalize_slug(trimmed);
            if slug.is_empty() {
                return None;
            }
            Some(CanonicalMediaTag {
                affinity_signals: Vec::new(),
                key: format!("genre:{slug}"),
                category: "genre".to_string(),
                name: trimmed.to_string(),
                confidence: Some(1.0),
                sources: vec![source.to_string()],
                source_tag_keys: vec![format!("{source}:genre:{slug}")],
                is_adult: false,
                is_spoiler: false,
            })
        })
        .collect()
}

pub(crate) fn compute_auto_match_safe(
    query: &str,
    query_year: Option<i32>,
    candidate_name: &str,
    candidate_year: Option<i32>,
) -> (bool, Vec<String>) {
    let norm_query = normalized_title_key(query);
    let norm_candidate = normalized_title_key(candidate_name);
    if norm_query.is_empty() || norm_query != norm_candidate {
        return (false, Vec::new());
    }
    let mut signals = vec!["title_exact".to_string()];
    match (query_year, candidate_year) {
        (Some(qy), Some(cy)) if qy == cy => {
            signals.push("year_exact".to_string());
            (true, signals)
        }
        (Some(_), Some(_)) => (false, signals),
        _ => (false, signals),
    }
}

pub(crate) fn map_tmdb_status(raw: Option<&str>) -> String {
    match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "released" => "released".to_string(),
        "ended" => "ended".to_string(),
        "returning series" | "in production" => "continuing".to_string(),
        "planned" | "post production" => "upcoming".to_string(),
        "canceled" | "cancelled" => "cancelled".to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn map_tvdb_status(raw: Option<&str>) -> String {
    match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "continuing" => "continuing".to_string(),
        "ended" => "ended".to_string(),
        "upcoming" => "upcoming".to_string(),
        "released" => "released".to_string(),
        other => other.to_string(),
    }
}
