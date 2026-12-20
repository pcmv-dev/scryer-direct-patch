use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use scryer_application::AnimeMapping;
use scryer_domain::ExternalId;
use scryer_outbound_http::{OutboundHttpClient, RequestPolicy};
use serde::{Deserialize, Deserializer};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

use super::config::{imdb_id_to_numeric, normalize_imdb_id, parse_positive_i64};

const ANIME_LISTS_REQUEST_LABEL: &str = "fribb_anime_lists";

#[derive(Clone, Debug, Default)]
pub(crate) struct ResolvedAnimeIds {
    pub(crate) tvdb_id: Option<i64>,
    pub(crate) tmdb_id: Option<i64>,
    pub(crate) imdb_id: Option<String>,
}

#[derive(Clone, Debug)]
struct FribbEntry {
    tvdb_id: Option<i64>,
    tmdb_id: Option<i64>,
    imdb_id: Option<String>,
    imdb_num: Option<i64>,
    mal_id: Option<i64>,
    anilist_id: Option<i64>,
    anidb_id: Option<i64>,
    kitsu_id: Option<i64>,
    simkl_id: Option<i64>,
    entry_type: String,
    season_tvdb: Option<i32>,
}

#[derive(Deserialize)]
struct RawFribbEntry {
    #[serde(default, alias = "tvdb_id", deserialize_with = "deserialize_opt_i64")]
    thetvdb_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_tmdb_id")]
    themoviedb_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_imdb_id")]
    imdb_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    mal_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    anilist_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    anidb_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    kitsu_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    simkl_id: Option<i64>,
    #[serde(default, rename = "type")]
    entry_type: Option<String>,
    #[serde(default)]
    season: Option<RawFribbSeason>,
}

#[derive(Deserialize)]
struct RawFribbSeason {
    #[serde(default, deserialize_with = "deserialize_opt_i32")]
    tvdb: Option<i32>,
}

fn deserialize_tmdb_id<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_i64().filter(|id| *id > 0),
        Some(serde_json::Value::String(s)) => parse_positive_i64(&s),
        Some(serde_json::Value::Object(map)) => map
            .get("tv")
            .or_else(|| map.get("movie"))
            .and_then(|v| match v {
                serde_json::Value::Number(n) => n.as_i64().filter(|id| *id > 0),
                serde_json::Value::String(s) => parse_positive_i64(s),
                _ => None,
            }),
        _ => None,
    })
}

fn deserialize_imdb_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::String(s)) => normalize_imdb_id(&s),
        Some(serde_json::Value::Array(items)) => items.into_iter().find_map(|item| match item {
            serde_json::Value::String(s) => normalize_imdb_id(&s),
            _ => None,
        }),
        Some(serde_json::Value::Number(n)) => normalize_imdb_id(&n.to_string()),
        _ => None,
    })
}

fn deserialize_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n.as_i64().filter(|id| *id > 0),
        Some(serde_json::Value::String(s)) => parse_positive_i64(&s),
        _ => None,
    })
}

fn deserialize_opt_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .filter(|v| *v >= 0),
        Some(serde_json::Value::String(s)) => s.trim().parse::<i32>().ok().filter(|v| *v >= 0),
        _ => None,
    })
}

struct LoadedAnimeLists {
    loaded_at: SystemTime,
    entries: Vec<FribbEntry>,
    by_tvdb: HashMap<i64, Vec<usize>>,
    by_tmdb: HashMap<i64, Vec<usize>>,
    by_imdb: HashMap<String, Vec<usize>>,
    by_mal: HashMap<i64, Vec<usize>>,
    by_anilist: HashMap<i64, Vec<usize>>,
    by_anidb: HashMap<i64, Vec<usize>>,
    by_kitsu: HashMap<i64, Vec<usize>>,
}

impl LoadedAnimeLists {
    fn from_bytes(bytes: &[u8], loaded_at: SystemTime) -> Result<Self, String> {
        let raw_entries: Vec<RawFribbEntry> = serde_json::from_slice(bytes)
            .map_err(|err| format!("failed to parse Fribb anime-lists JSON: {err}"))?;

        let mut entries = Vec::with_capacity(raw_entries.len());
        let mut by_tvdb: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut by_tmdb: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut by_imdb: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_mal: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut by_anilist: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut by_anidb: HashMap<i64, Vec<usize>> = HashMap::new();
        let mut by_kitsu: HashMap<i64, Vec<usize>> = HashMap::new();

        for raw in raw_entries {
            let imdb_id = raw.imdb_id.as_deref().and_then(normalize_imdb_id);
            let imdb_num = imdb_id.as_deref().and_then(imdb_id_to_numeric);
            let entry_type = raw
                .entry_type
                .unwrap_or_default()
                .trim()
                .to_ascii_uppercase();
            let entry = FribbEntry {
                tvdb_id: raw.thetvdb_id,
                tmdb_id: raw.themoviedb_id,
                imdb_id,
                imdb_num,
                mal_id: raw.mal_id,
                anilist_id: raw.anilist_id,
                anidb_id: raw.anidb_id,
                kitsu_id: raw.kitsu_id,
                simkl_id: raw.simkl_id,
                entry_type,
                season_tvdb: raw.season.and_then(|s| s.tvdb),
            };
            let idx = entries.len();
            if let Some(id) = entry.tvdb_id {
                by_tvdb.entry(id).or_default().push(idx);
            }
            if let Some(id) = entry.tmdb_id {
                by_tmdb.entry(id).or_default().push(idx);
            }
            if let Some(ref imdb) = entry.imdb_id {
                by_imdb.entry(imdb.clone()).or_default().push(idx);
            }
            if let Some(id) = entry.mal_id {
                by_mal.entry(id).or_default().push(idx);
            }
            if let Some(id) = entry.anilist_id {
                by_anilist.entry(id).or_default().push(idx);
            }
            if let Some(id) = entry.anidb_id {
                by_anidb.entry(id).or_default().push(idx);
            }
            if let Some(id) = entry.kitsu_id {
                by_kitsu.entry(id).or_default().push(idx);
            }
            entries.push(entry);
        }

        Ok(Self {
            loaded_at,
            entries,
            by_tvdb,
            by_tmdb,
            by_imdb,
            by_mal,
            by_anilist,
            by_anidb,
            by_kitsu,
        })
    }

    fn is_fresh(&self, ttl: Duration) -> bool {
        SystemTime::now()
            .duration_since(self.loaded_at)
            .is_ok_and(|age| age < ttl)
    }

    fn to_anime_mapping(entry: &FribbEntry) -> AnimeMapping {
        let global_media_type = if entry.entry_type == "MOVIE" {
            "movie"
        } else {
            "show"
        };
        AnimeMapping {
            mal_id: entry.mal_id,
            mal_dub_id: None,
            anilist_id: entry.anilist_id,
            anidb_id: entry.anidb_id,
            kitsu_id: entry.kitsu_id,
            simkl_id: entry.simkl_id,
            thetvdb_id: entry.tvdb_id,
            themoviedb_id: entry.tmdb_id,
            imdb_id: entry.imdb_num,
            trakt_id: None,
            alt_tvdb_id: None,
            thetvdb_season: entry.season_tvdb,
            thetvdb_part: None,
            score: None,
            anime_media_type: entry.entry_type.clone(),
            global_media_type: global_media_type.to_string(),
            status: String::new(),
            mapping_type: if entry.entry_type == "SPECIAL" || entry.season_tvdb == Some(0) {
                "S".to_string()
            } else {
                String::new()
            },
            episode_mappings: Vec::new(),
        }
    }
}

pub(crate) struct AnimeListsCache {
    http: OutboundHttpClient,
    source_url: String,
    cache_path: PathBuf,
    ttl: Duration,
    loaded: RwLock<Option<Arc<LoadedAnimeLists>>>,
    refresh_lock: Mutex<()>,
}

impl AnimeListsCache {
    pub(crate) fn new(
        http: OutboundHttpClient,
        source_url: String,
        cache_path: PathBuf,
        ttl: Duration,
    ) -> Self {
        Self {
            http,
            source_url,
            cache_path,
            ttl,
            loaded: RwLock::new(None),
            refresh_lock: Mutex::new(()),
        }
    }

    async fn get_loaded(&self) -> Option<Arc<LoadedAnimeLists>> {
        {
            let guard = self.loaded.read().await;
            if let Some(ref data) = *guard
                && data.is_fresh(self.ttl)
            {
                return Some(Arc::clone(data));
            }
        }

        let _refresh_guard = self.refresh_lock.lock().await;
        {
            let guard = self.loaded.read().await;
            if let Some(ref data) = *guard
                && data.is_fresh(self.ttl)
            {
                return Some(Arc::clone(data));
            }
        }

        let path = self.cache_path.clone();
        let disk_cached = read_disk_cache(path.clone()).await;
        if let Some((bytes, modified_at)) = disk_cached.as_ref()
            && SystemTime::now()
                .duration_since(*modified_at)
                .is_ok_and(|age| age < self.ttl)
        {
            let parsed = parse_off_runtime(bytes.clone(), *modified_at).await;
            match parsed {
                Ok(data) => {
                    let arc = Arc::new(data);
                    *self.loaded.write().await = Some(Arc::clone(&arc));
                    debug!(
                        entries = arc.entries.len(),
                        path = %self.cache_path.display(),
                        "loaded fresh Fribb anime-lists cache from disk"
                    );
                    return Some(arc);
                }
                Err(error) => {
                    warn!(error, path = %self.cache_path.display(), "discarding unreadable Fribb anime-lists disk cache");
                }
            }
        }

        match self.fetch_remote().await {
            Ok(bytes) => {
                let now = SystemTime::now();
                let parsed = parse_off_runtime(bytes.clone(), now).await;
                match parsed {
                    Ok(data) => {
                        if let Err(error) = write_disk_cache_atomic(path, bytes).await {
                            warn!(error, path = %self.cache_path.display(), "failed to persist Fribb anime-lists cache");
                        }
                        let arc = Arc::new(data);
                        *self.loaded.write().await = Some(Arc::clone(&arc));
                        debug!(
                            entries = arc.entries.len(),
                            "refreshed Fribb anime-lists cache from remote"
                        );
                        return Some(arc);
                    }
                    Err(error) => {
                        warn!(error, "failed to parse fetched Fribb anime-lists payload");
                    }
                }
            }
            Err(error) => {
                warn!(error, "failed to fetch Fribb anime-lists from remote");
            }
        }

        // Fall back to stale disk cache or stale in-memory cache if remote is unreachable.
        if let Some((bytes, modified_at)) = disk_cached
            && let Ok(data) = parse_off_runtime(bytes, modified_at).await
        {
            let arc = Arc::new(data);
            *self.loaded.write().await = Some(Arc::clone(&arc));
            warn!(
                entries = arc.entries.len(),
                "using stale Fribb anime-lists disk cache"
            );
            return Some(arc);
        }

        self.loaded.read().await.clone()
    }

    async fn fetch_remote(&self) -> Result<Vec<u8>, String> {
        let url = self.source_url.clone();
        let client = self.http.client().clone();
        let policy = RequestPolicy::safe_read("direct_anime_lists", ANIME_LISTS_REQUEST_LABEL);
        let response = self
            .http
            .send_async(policy, || {
                let client = client.clone();
                let url = url.clone();
                async move { Ok::<_, String>(client.get(url)) }
            })
            .await
            .map_err(|err| format!("anime-lists request failed: {err:?}"))?;

        if !response.status().is_success() {
            return Err(format!("anime-lists HTTP {}", response.status()));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|err| format!("anime-lists body read failed: {err}"))?;
        Ok(bytes.to_vec())
    }

    pub(crate) async fn mappings_for_series(
        &self,
        tvdb_id: Option<i64>,
        tmdb_id: Option<i64>,
        imdb_id: Option<&str>,
    ) -> Vec<AnimeMapping> {
        let Some(data) = self.get_loaded().await else {
            return Vec::new();
        };
        let mut indices = Vec::new();
        if let Some(id) = tvdb_id.filter(|id| *id > 0)
            && let Some(matches) = data.by_tvdb.get(&id)
        {
            indices.extend_from_slice(matches);
        }
        if indices.is_empty()
            && let Some(id) = tmdb_id.filter(|id| *id > 0)
            && let Some(matches) = data.by_tmdb.get(&id)
        {
            indices.extend(
                matches
                    .iter()
                    .copied()
                    .filter(|idx| data.entries[*idx].entry_type != "MOVIE"),
            );
        }
        if indices.is_empty()
            && let Some(imdb) = imdb_id.and_then(normalize_imdb_id)
            && let Some(matches) = data.by_imdb.get(&imdb)
        {
            indices.extend(
                matches
                    .iter()
                    .copied()
                    .filter(|idx| data.entries[*idx].entry_type != "MOVIE"),
            );
        }
        indices.sort_unstable();
        indices.dedup();
        indices
            .into_iter()
            .map(|idx| LoadedAnimeLists::to_anime_mapping(&data.entries[idx]))
            .collect()
    }

    pub(crate) async fn anidb_id_for_movie(
        &self,
        tmdb_id: Option<i64>,
        imdb_id: Option<&str>,
    ) -> Option<i64> {
        let data = self.get_loaded().await?;
        if let Some(id) = tmdb_id.filter(|id| *id > 0)
            && let Some(matches) = data.by_tmdb.get(&id)
            && let Some(anidb) = matches
                .iter()
                .map(|idx| &data.entries[*idx])
                .find(|entry| entry.entry_type == "MOVIE" && entry.anidb_id.is_some())
                .and_then(|entry| entry.anidb_id)
        {
            return Some(anidb);
        }
        if let Some(imdb) = imdb_id.and_then(normalize_imdb_id)
            && let Some(matches) = data.by_imdb.get(&imdb)
        {
            return matches
                .iter()
                .map(|idx| &data.entries[*idx])
                .find(|entry| entry.entry_type == "MOVIE" && entry.anidb_id.is_some())
                .and_then(|entry| entry.anidb_id);
        }
        None
    }

    pub(crate) async fn resolve_anime_external_ids(
        &self,
        external_ids: &[ExternalId],
    ) -> ResolvedAnimeIds {
        let Some(data) = self.get_loaded().await else {
            return ResolvedAnimeIds::default();
        };
        for external_id in external_ids {
            let source = external_id.source.trim().to_ascii_lowercase();
            let Some(id) = parse_positive_i64(&external_id.value) else {
                continue;
            };
            let matches = match source.as_str() {
                "mal" => data.by_mal.get(&id),
                "anilist" => data.by_anilist.get(&id),
                "anidb" => data.by_anidb.get(&id),
                "kitsu" => data.by_kitsu.get(&id),
                _ => None,
            };
            if let Some(entry) = matches.and_then(|list| list.first()).map(|idx| &data.entries[*idx])
            {
                return ResolvedAnimeIds {
                    tvdb_id: entry.tvdb_id,
                    tmdb_id: entry.tmdb_id,
                    imdb_id: entry.imdb_id.clone(),
                };
            }
        }
        ResolvedAnimeIds::default()
    }

    pub(crate) async fn is_anime_tvdb(&self, tvdb_id: i64) -> bool {
        let Some(data) = self.get_loaded().await else {
            return false;
        };
        data.by_tvdb.contains_key(&tvdb_id)
    }

    pub(crate) async fn is_anime_tmdb(&self, tmdb_id: i64) -> bool {
        let Some(data) = self.get_loaded().await else {
            return false;
        };
        data.by_tmdb.contains_key(&tmdb_id)
    }

    pub(crate) async fn tmdb_id_for_tvdb(&self, tvdb_id: i64) -> Option<i64> {
        let data = self.get_loaded().await?;
        data.by_tvdb
            .get(&tvdb_id)?
            .iter()
            .filter_map(|idx| data.entries[*idx].tmdb_id)
            .next()
    }

    pub(crate) async fn tvdb_id_for_tmdb(&self, tmdb_id: i64) -> Option<i64> {
        let data = self.get_loaded().await?;
        data.by_tmdb
            .get(&tmdb_id)?
            .iter()
            .map(|idx| &data.entries[*idx])
            .find(|entry| entry.entry_type != "MOVIE" && entry.tvdb_id.is_some())
            .and_then(|entry| entry.tvdb_id)
    }
}

async fn parse_off_runtime(
    bytes: Vec<u8>,
    loaded_at: SystemTime,
) -> Result<LoadedAnimeLists, String> {
    tokio::task::spawn_blocking(move || LoadedAnimeLists::from_bytes(&bytes, loaded_at))
        .await
        .map_err(|err| format!("anime-lists parse task failed: {err}"))?
}

async fn read_disk_cache(path: PathBuf) -> Option<(Vec<u8>, SystemTime)> {
    tokio::task::spawn_blocking(move || read_disk_cache_sync(&path))
        .await
        .ok()
        .flatten()
}

fn read_disk_cache_sync(path: &Path) -> Option<(Vec<u8>, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let bytes = std::fs::read(path).ok()?;
    Some((bytes, modified))
}

async fn write_disk_cache_atomic(path: PathBuf, bytes: Vec<u8>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || write_disk_cache_atomic_sync(&path, &bytes))
        .await
        .map_err(|err| format!("anime-lists cache write task failed: {err}"))?
}

fn write_disk_cache_atomic_sync(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create anime-lists cache dir: {err}"))?;
    }
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, bytes)
        .map_err(|err| format!("failed to write temp anime-lists cache: {err}"))?;
    std::fs::rename(&tmp_path, path)
        .map_err(|err| format!("failed to finalize anime-lists cache: {err}"))?;
    Ok(())
}
