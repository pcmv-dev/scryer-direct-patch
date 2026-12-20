mod anime_lists;
pub mod config;
mod discovery;
mod tmdb;
mod tvdb;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use scryer_application::{
    AppError, AppResult, BulkArtworkUrlResult, BulkMetadataResult,
    DiscoveryCollectionCompletionInput, DiscoveryCollectionCompletionResult,
    DiscoveryContextChangesInput, DiscoveryContextChangesResult,
    DiscoveryContextSnapshotAckResult, DiscoveryContextSnapshotPageResult,
    DiscoveryContextSnapshotStatusResult, DiscoveryContextSnapshotSubmitInput,
    DiscoveryContextSnapshotSubmitResult, DiscoveryDashboardResult, DiscoveryPublicFeedInput,
    DiscoveryRelatedResult, EpisodeArtworkUrls, LibraryGraphGatewayInput,
    LibraryGraphGatewayResult, MetadataGateway, MetadataSearchItem, MetadataSearchQuery,
    MovieMetadata, MovieTitleBulkResult, MovieTitleRef, MultiMetadataSearchResult,
    RichMetadataSearchItem, SeriesArtworkUrls, SeriesMetadata, SeriesTitleBulkResult,
    SeriesTitleRef, TitleArtworkUrls, TitleExternalRef, TitleRecommendationsInput,
    TitleResolution,
};
use scryer_domain::ExternalId;
use scryer_outbound_http::{OutboundHttpClient, RateLimitRegistry, generic_reqwest_client};
use tokio::sync::Semaphore;
use tracing::{debug, warn};

use self::anime_lists::AnimeListsCache;
pub use self::config::{DirectMetadataConfig, TmdbAuth};
use self::config::{
    CACHE_MAX_ENTRIES, TtlCache, compute_auto_match_safe, normalize_imdb_id, parse_positive_i64,
};
use self::tmdb::{TmdbClient, TmdbError, TmdbMovieWithCollection, tmdb_tv_detail_to_series};
use self::tvdb::{TvdbClient, TvdbError, extract_remote_ids, map_tvdb_movie_to_metadata};

#[derive(Clone)]
struct CachedMovieEntry {
    metadata: MovieMetadata,
    collection: Option<(i32, String)>,
}

pub struct DirectMetadataGateway {
    config: DirectMetadataConfig,
    tmdb: Arc<TmdbClient>,
    tvdb: Arc<TvdbClient>,
    anime_lists: Arc<AnimeListsCache>,
    concurrency: Arc<Semaphore>,
    movie_cache: Arc<TtlCache<(i64, String, String), CachedMovieEntry>>,
    series_cache: Arc<TtlCache<(i64, String, bool, bool), SeriesMetadata>>,
}

impl DirectMetadataGateway {
    pub fn new(config: DirectMetadataConfig) -> Result<Self, String> {
        let http = OutboundHttpClient::new(generic_reqwest_client(), RateLimitRegistry::new());
        let tmdb = Arc::new(TmdbClient::new(
            http.clone(),
            config.tmdb_base_url.clone(),
            config.tmdb_auth.clone(),
        ));
        let tvdb = Arc::new(TvdbClient::new(
            http.clone(),
            config.tvdb_base_url.clone(),
            config.tvdb_api_key.clone(),
            config.tvdb_pin.clone(),
        ));
        let anime_lists = Arc::new(AnimeListsCache::new(
            http,
            config.anime_lists_url.clone(),
            config.anime_lists_cache_path.clone(),
            config.anime_lists_ttl,
        ));
        let concurrency = Arc::new(Semaphore::new(config.max_concurrent_requests.max(1)));
        let movie_cache = Arc::new(TtlCache::new(config.cache_ttl, CACHE_MAX_ENTRIES));
        let series_cache = Arc::new(TtlCache::new(config.cache_ttl, CACHE_MAX_ENTRIES));
        Ok(Self {
            config,
            tmdb,
            tvdb,
            anime_lists,
            concurrency,
            movie_cache,
            series_cache,
        })
    }

    pub fn config(&self) -> &DirectMetadataConfig {
        &self.config
    }

    async fn fetch_tmdb_movie_cached(
        &self,
        tmdb_id: i64,
        language: &str,
        release_market: &str,
    ) -> Result<CachedMovieEntry, TmdbError> {
        let market_key = if release_market.trim().is_empty() {
            "US".to_string()
        } else {
            release_market.trim().to_ascii_uppercase()
        };
        let lang_key = if language.trim().is_empty() {
            "eng".to_string()
        } else {
            language.trim().to_ascii_lowercase()
        };
        let cache_key = (tmdb_id, lang_key.clone(), market_key.clone());
        if let Some(cached) = self.movie_cache.get(&cache_key) {
            return Ok(cached);
        }

        let TmdbMovieWithCollection {
            mut metadata,
            collection,
        } = self
            .tmdb
            .get_movie_details(tmdb_id, &lang_key, &market_key)
            .await?;

        if let Some(anidb_id) = self
            .anime_lists
            .anidb_id_for_movie(Some(tmdb_id), Some(&metadata.imdb_id))
            .await
        {
            metadata.anidb_id = Some(anidb_id);
            push_unique_external_id(
                &mut metadata.external_ids,
                ExternalId::with_kind("anidb", "anime", anidb_id.to_string()),
            );
        }

        let entry = CachedMovieEntry {
            metadata,
            collection,
        };
        self.movie_cache.insert(cache_key, entry.clone());
        Ok(entry)
    }

    async fn resolve_movie_tmdb_id(&self, movie_ref: &MovieTitleRef) -> AppResult<Option<i64>> {
        if let Some(tmdb_id) = movie_ref.tmdb_id.filter(|id| *id > 0) {
            return Ok(Some(tmdb_id));
        }
        if let Some(imdb_id) = movie_ref.imdb_id.as_deref().and_then(normalize_imdb_id) {
            let found = self.tmdb.find_by_external_id(&imdb_id, "imdb_id").await?;
            if let Some(movie) = found.movie_results.first() {
                return Ok(Some(movie.id));
            }
        }
        if let Some(tvdb_id) = movie_ref.tvdb_id.filter(|id| *id > 0) {
            let found = self
                .tmdb
                .find_by_external_id(&tvdb_id.to_string(), "tvdb_id")
                .await?;
            if let Some(movie) = found.movie_results.first() {
                return Ok(Some(movie.id));
            }
            if let Ok(ext) = self.tvdb.get_movie_extended(tvdb_id).await {
                let (imdb_id, tmdb_id) = extract_remote_ids(&ext.remote_ids);
                if let Some(tmdb) = tmdb_id {
                    return Ok(Some(tmdb));
                }
                if let Some(imdb) = imdb_id {
                    let found = self.tmdb.find_by_external_id(&imdb, "imdb_id").await?;
                    if let Some(movie) = found.movie_results.first() {
                        return Ok(Some(movie.id));
                    }
                }
            }
        }
        Ok(None)
    }

    async fn fetch_movie_by_ref(
        &self,
        movie_ref: &MovieTitleRef,
        language: &str,
        release_market: &str,
    ) -> AppResult<Option<MovieMetadata>> {
        if let Some(tmdb_id) = self.resolve_movie_tmdb_id(movie_ref).await? {
            match self
                .fetch_tmdb_movie_cached(tmdb_id, language, release_market)
                .await
            {
                Ok(mut entry) => {
                    if let Some(tvdb_id) = movie_ref.tvdb_id.filter(|id| *id > 0)
                        && entry.metadata.tvdb_id.is_none()
                    {
                        entry.metadata.tvdb_id = Some(tvdb_id);
                        push_unique_external_id(
                            &mut entry.metadata.external_ids,
                            ExternalId::with_kind("tvdb", "movie", tvdb_id.to_string()),
                        );
                    }
                    return Ok(Some(entry.metadata));
                }
                Err(TmdbError::NotFound) => {}
                Err(TmdbError::Other(err)) => return Err(err),
            }
        }

        if let Some(tvdb_id) = movie_ref.tvdb_id.filter(|id| *id > 0) {
            return match self.tvdb.get_movie_extended(tvdb_id).await {
                Ok(ext) => Ok(Some(map_tvdb_movie_to_metadata(ext, language))),
                Err(TvdbError::NotFound) => Ok(None),
                Err(TvdbError::Other(err)) => Err(err),
            };
        }

        if movie_ref.smg_id.is_some() {
            debug!(
                smg_id = movie_ref.smg_id,
                "movie ref carries only smg_id; cannot resolve in direct metadata mode"
            );
        }
        Ok(None)
    }

    async fn fetch_series_tvdb_cached(
        &self,
        tvdb_id: i64,
        language: &str,
        include_episodes: bool,
        include_episode_orders: bool,
    ) -> Result<SeriesMetadata, TvdbError> {
        let lang_key = if language.trim().is_empty() {
            "eng".to_string()
        } else {
            language.trim().to_ascii_lowercase()
        };
        let cache_key = (tvdb_id, lang_key.clone(), include_episodes, include_episode_orders);
        if let Some(cached) = self.series_cache.get(&cache_key) {
            return Ok(cached);
        }

        let mut series = self
            .tvdb
            .build_series_metadata(tvdb_id, &lang_key, include_episodes, include_episode_orders)
            .await?;

        let imdb_ref = series
            .external_ids
            .iter()
            .find(|e| e.source.eq_ignore_ascii_case("imdb"))
            .map(|e| e.value.clone());
        let mappings = self
            .anime_lists
            .mappings_for_series(Some(tvdb_id), series.tmdb_id, imdb_ref.as_deref())
            .await;
        if series.tmdb_id.is_none()
            && let Some(tmdb) = mappings.iter().find_map(|m| m.themoviedb_id)
        {
            series.tmdb_id = Some(tmdb);
            push_unique_external_id(
                &mut series.external_ids,
                ExternalId::with_kind("tmdb", "series", tmdb.to_string()),
            );
        }
        series.anime_mappings = mappings;

        self.series_cache.insert(cache_key, series.clone());
        Ok(series)
    }

    async fn fetch_series_tmdb_fallback(
        &self,
        tmdb_id: i64,
        language: &str,
        include_episodes: bool,
    ) -> Result<SeriesMetadata, TmdbError> {
        let detail = self.tmdb.get_tv_details(tmdb_id, language).await?;
        let season_details = if include_episodes {
            let mut seasons = Vec::new();
            let mut futs = Vec::new();
            for summary in &detail.seasons {
                let season_number = summary.season_number;
                let tmdb = Arc::clone(&self.tmdb);
                let sem = Arc::clone(&self.concurrency);
                let lang = language.to_string();
                futs.push(async move {
                    let _permit = sem.acquire_owned().await.ok()?;
                    tmdb.get_tv_season(tmdb_id, season_number, &lang).await.ok()
                });
            }
            for result in futures_join_all(futs).await {
                if let Some(season) = result {
                    seasons.push(season);
                }
            }
            seasons
        } else {
            Vec::new()
        };
        let is_anime = self.anime_lists.is_anime_tmdb(tmdb_id).await;
        let mut series = tmdb_tv_detail_to_series(detail, season_details, is_anime);
        let mappings = self
            .anime_lists
            .mappings_for_series(
                (series.tvdb_id > 0).then_some(series.tvdb_id),
                Some(tmdb_id),
                None,
            )
            .await;
        series.anime_mappings = mappings;
        Ok(series)
    }

    async fn resolve_series_tvdb_id(&self, series_ref: &SeriesTitleRef) -> AppResult<Option<i64>> {
        if let Some(tvdb_id) = series_ref.tvdb_id.filter(|id| *id > 0) {
            return Ok(Some(tvdb_id));
        }
        if let Some(tmdb_id) = series_ref.tmdb_id.filter(|id| *id > 0) {
            if let Some(tvdb_id) = self.anime_lists.tvdb_id_for_tmdb(tmdb_id).await {
                return Ok(Some(tvdb_id));
            }
            if let Ok(ext) = self.tmdb.get_tv_external_ids(tmdb_id).await
                && let Some(tvdb_id) = ext.tvdb_id.filter(|id| *id > 0)
            {
                return Ok(Some(tvdb_id));
            }
        }
        if let Some(imdb_id) = series_ref.imdb_id.as_deref().and_then(normalize_imdb_id) {
            let matches = self.tvdb.search_remote_id(&imdb_id).await?;
            if let Some(tvdb_id) = matches
                .into_iter()
                .find_map(|m| m.series.map(|s| s.id))
                .filter(|id| *id > 0)
            {
                return Ok(Some(tvdb_id));
            }
        }
        Ok(None)
    }

    async fn fetch_series_by_ref(
        &self,
        series_ref: &SeriesTitleRef,
        language: &str,
        include_episodes: bool,
        include_episode_orders: bool,
    ) -> AppResult<Option<SeriesMetadata>> {
        if let Some(tvdb_id) = self.resolve_series_tvdb_id(series_ref).await? {
            match self
                .fetch_series_tvdb_cached(tvdb_id, language, include_episodes, include_episode_orders)
                .await
            {
                Ok(series) => return Ok(Some(series)),
                Err(TvdbError::NotFound) => {}
                Err(TvdbError::Other(err)) => return Err(err),
            }
        }

        if let Some(tmdb_id) = series_ref.tmdb_id.filter(|id| *id > 0) {
            return match self
                .fetch_series_tmdb_fallback(tmdb_id, language, include_episodes)
                .await
            {
                Ok(series) => Ok(Some(series)),
                Err(TmdbError::NotFound) => Ok(None),
                Err(TmdbError::Other(err)) => Err(err),
            };
        }

        if let Some(imdb_id) = series_ref.imdb_id.as_deref().and_then(normalize_imdb_id) {
            let found = self.tmdb.find_by_external_id(&imdb_id, "imdb_id").await?;
            if let Some(tv) = found.tv_results.first() {
                return match self
                    .fetch_series_tmdb_fallback(tv.id, language, include_episodes)
                    .await
                {
                    Ok(series) => Ok(Some(series)),
                    Err(TmdbError::NotFound) => Ok(None),
                    Err(TmdbError::Other(err)) => Err(err),
                };
            }
        }

        if series_ref.smg_id.is_some() {
            debug!(
                smg_id = series_ref.smg_id,
                "series ref carries only smg_id; cannot resolve in direct metadata mode"
            );
        }
        Ok(None)
    }

    async fn search_series_with_fallback(
        &self,
        query: &str,
        limit: usize,
        language: &str,
        year: Option<i32>,
    ) -> AppResult<Vec<RichMetadataSearchItem>> {
        let mut items = match self.tvdb.search(query, "series", year, language, limit).await {
            Ok(items) => items,
            Err(err) => {
                warn!(error = %err, "TVDB series search failed; falling back to TMDB");
                Vec::new()
            }
        };
        if items.is_empty() {
            items = self.tmdb.search_tv(query, year, language, limit).await?;
        }
        for item in &mut items {
            if let Some(tvdb_id) = parse_positive_i64(&item.tvdb_id)
                && self.anime_lists.is_anime_tvdb(tvdb_id).await
                && let Some(tmdb) = self.anime_lists.tmdb_id_for_tvdb(tvdb_id).await
            {
                push_unique_external_id(
                    &mut item.external_ids,
                    ExternalId::with_kind("tmdb", "series", tmdb.to_string()),
                );
            }
        }
        Ok(items)
    }

    async fn resolve_batch_query(
        &self,
        query: &MetadataSearchQuery,
        kind: &str,
        language: &str,
    ) -> AppResult<Vec<MetadataSearchItem>> {
        let is_movie = kind.eq_ignore_ascii_case("movie")
            || query.type_hint.eq_ignore_ascii_case("movie");

        if is_movie {
            let tmdb_id = query.tmdb_id.as_deref().and_then(parse_positive_i64);
            let tvdb_id = query.tvdb_id.as_deref().and_then(parse_positive_i64);
            let imdb_id = query.imdb_id.as_deref().and_then(normalize_imdb_id);
            if tmdb_id.is_some() || tvdb_id.is_some() || imdb_id.is_some() {
                let movie_ref = MovieTitleRef {
                    smg_id: None,
                    tvdb_id,
                    tmdb_id,
                    imdb_id,
                };
                if let Some(movie) = self.fetch_movie_by_ref(&movie_ref, language, "US").await? {
                    return Ok(vec![MetadataSearchItem {
                        tvdb_id: movie.tvdb_id.map(|id| id.to_string()).unwrap_or_default(),
                        smg_id: None,
                        primary_source: Some(movie.primary_source),
                        external_ids: movie.external_ids,
                        name: movie.name,
                        year: movie.year,
                        auto_match_safe: true,
                        auto_match_signals: vec!["exact_id".to_string()],
                    }]);
                }
                return Ok(Vec::new());
            }

            let items = self
                .tmdb
                .search_movies(&query.query, query.year, language, 10)
                .await?;
            return Ok(items
                .into_iter()
                .map(|item| {
                    let (auto_match_safe, auto_match_signals) = compute_auto_match_safe(
                        &query.query,
                        query.year,
                        &item.name,
                        item.year,
                    );
                    MetadataSearchItem {
                        tvdb_id: item.tvdb_id,
                        smg_id: None,
                        primary_source: item.primary_source,
                        external_ids: item.external_ids,
                        name: item.name,
                        year: item.year,
                        auto_match_safe,
                        auto_match_signals,
                    }
                })
                .collect());
        }

        let tmdb_id = query.tmdb_id.as_deref().and_then(parse_positive_i64);
        let tvdb_id = query.tvdb_id.as_deref().and_then(parse_positive_i64);
        let imdb_id = query.imdb_id.as_deref().and_then(normalize_imdb_id);
        if tmdb_id.is_some() || tvdb_id.is_some() || imdb_id.is_some() {
            let series_ref = SeriesTitleRef {
                smg_id: None,
                tvdb_id,
                tmdb_id,
                imdb_id,
            };
            if let Some(series) = self
                .fetch_series_by_ref(&series_ref, language, false, false)
                .await?
            {
                return Ok(vec![MetadataSearchItem {
                    tvdb_id: if series.tvdb_id > 0 {
                        series.tvdb_id.to_string()
                    } else {
                        String::new()
                    },
                    smg_id: None,
                    primary_source: Some(series.primary_source),
                    external_ids: series.external_ids,
                    name: series.name,
                    year: series.year,
                    auto_match_safe: true,
                    auto_match_signals: vec!["exact_id".to_string()],
                }]);
            }
            return Ok(Vec::new());
        }

        let items = self
            .search_series_with_fallback(&query.query, 10, language, query.year)
            .await?;
        Ok(items
            .into_iter()
            .map(|item| {
                let (auto_match_safe, auto_match_signals) =
                    compute_auto_match_safe(&query.query, query.year, &item.name, item.year);
                MetadataSearchItem {
                    tvdb_id: item.tvdb_id,
                    smg_id: None,
                    primary_source: item.primary_source,
                    external_ids: item.external_ids,
                    name: item.name,
                    year: item.year,
                    auto_match_safe,
                    auto_match_signals,
                }
            })
            .collect())
    }
}

fn push_unique_external_id(list: &mut Vec<ExternalId>, candidate: ExternalId) {
    let exists = list.iter().any(|existing| {
        existing.source.eq_ignore_ascii_case(&candidate.source)
            && existing.value.trim() == candidate.value.trim()
            && existing.kind == candidate.kind
    });
    if !exists {
        list.push(candidate);
    }
}

async fn futures_join_all<F, T>(futs: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let mut handles = Vec::with_capacity(futs.len());
    for fut in futs {
        handles.push(tokio::spawn(fut));
    }
    let mut out = Vec::with_capacity(handles.len());
    for handle in handles {
        if let Ok(value) = handle.await {
            out.push(value);
        }
    }
    out
}

#[async_trait]
impl MetadataGateway for DirectMetadataGateway {
    fn supports_personalized_discovery(&self) -> bool {
        false
    }

    fn supports_smg_identity_backfill(&self) -> bool {
        false
    }

    async fn search_tvdb(
        &self,
        query: &str,
        type_hint: &str,
        year: Option<i32>,
    ) -> AppResult<Vec<MetadataSearchItem>> {
        let items = self
            .search_tvdb_rich(query, type_hint, 10, "eng", year)
            .await?;
        Ok(items
            .into_iter()
            .map(|item| {
                let (auto_match_safe, auto_match_signals) =
                    compute_auto_match_safe(query, year, &item.name, item.year);
                MetadataSearchItem {
                    tvdb_id: item.tvdb_id,
                    smg_id: None,
                    primary_source: item.primary_source,
                    external_ids: item.external_ids,
                    name: item.name,
                    year: item.year,
                    auto_match_safe,
                    auto_match_signals,
                }
            })
            .collect())
    }

    async fn search_tvdb_batch(
        &self,
        queries: &[MetadataSearchQuery],
        language: &str,
    ) -> AppResult<HashMap<MetadataSearchQuery, Vec<MetadataSearchItem>>> {
        let unique: Vec<MetadataSearchQuery> = queries
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut results = HashMap::with_capacity(unique.len());
        let mut futs = Vec::with_capacity(unique.len());
        for query in unique {
            let sem = Arc::clone(&self.concurrency);
            let tmdb = Arc::clone(&self.tmdb);
            let tvdb = Arc::clone(&self.tvdb);
            let anime_lists = Arc::clone(&self.anime_lists);
            let movie_cache = Arc::clone(&self.movie_cache);
            let series_cache = Arc::clone(&self.series_cache);
            let config = self.config.clone();
            let lang = language.to_string();
            futs.push(async move {
                let Ok(_permit) = sem.clone().acquire_owned().await else {
                    return (query, Vec::new());
                };
                let gw = DirectMetadataGateway {
                    config,
                    tmdb,
                    tvdb,
                    anime_lists,
                    concurrency: sem,
                    movie_cache,
                    series_cache,
                };
                let kind = query.type_hint.clone();
                let items = gw
                    .resolve_batch_query(&query, &kind, &lang)
                    .await
                    .unwrap_or_else(|err| {
                        warn!(error = %err, q = %query.query, "direct batch search failed");
                        Vec::new()
                    });
                (query, items)
            });
        }
        for (query, items) in futures_join_all(futs).await {
            results.insert(query, items);
        }
        Ok(results)
    }

    async fn search_tvdb_rich(
        &self,
        query: &str,
        type_hint: &str,
        limit: i32,
        language: &str,
        year: Option<i32>,
    ) -> AppResult<Vec<RichMetadataSearchItem>> {
        let limit = limit.clamp(1, 50) as usize;
        if type_hint.eq_ignore_ascii_case("movie") {
            return self.tmdb.search_movies(query, year, language, limit).await;
        }
        self.search_series_with_fallback(query, limit, language, year)
            .await
    }

    async fn search_tvdb_multi(
        &self,
        query: &str,
        limit: i32,
        language: &str,
    ) -> AppResult<MultiMetadataSearchResult> {
        self.search_titles_multi(query, limit, language).await
    }

    async fn search_titles_multi(
        &self,
        query: &str,
        limit: i32,
        language: &str,
    ) -> AppResult<MultiMetadataSearchResult> {
        let limit = limit.clamp(1, 50) as usize;
        let (movies_res, series_res) = tokio::join!(
            self.tmdb.search_movies(query, None, language, limit),
            self.search_series_with_fallback(query, limit, language, None),
        );
        let movies = movies_res.unwrap_or_else(|err| {
            warn!(error = %err, "TMDB multi search movies failed");
            Vec::new()
        });
        let all_series = series_res.unwrap_or_else(|err| {
            warn!(error = %err, "TVDB/TMDB multi search series failed");
            Vec::new()
        });

        let mut series = Vec::new();
        let mut anime = Vec::new();
        for item in all_series {
            let mut is_anime = false;
            if let Some(tvdb_id) = parse_positive_i64(&item.tvdb_id) {
                is_anime = self.anime_lists.is_anime_tvdb(tvdb_id).await;
            }
            if !is_anime
                && let Some(tmdb_id) = item
                    .external_ids
                    .iter()
                    .find(|e| e.source.eq_ignore_ascii_case("tmdb"))
                    .and_then(|e| parse_positive_i64(&e.value))
            {
                is_anime = self.anime_lists.is_anime_tmdb(tmdb_id).await;
            }
            if is_anime {
                anime.push(item);
            } else {
                series.push(item);
            }
        }

        Ok(MultiMetadataSearchResult {
            movies,
            series,
            anime,
        })
    }

    async fn search_titles(
        &self,
        query: &str,
        kind: &str,
        limit: i32,
        language: &str,
        year: Option<i32>,
    ) -> AppResult<Vec<RichMetadataSearchItem>> {
        let limit = limit.clamp(1, 50) as usize;
        let normalized_kind = kind.trim().to_ascii_lowercase();
        if normalized_kind == "movie" {
            return self.tmdb.search_movies(query, year, language, limit).await;
        }
        self.search_series_with_fallback(query, limit, language, year)
            .await
    }

    async fn search_titles_batch(
        &self,
        queries: &[MetadataSearchQuery],
        kind: &str,
        language: &str,
        _create_missing: bool,
    ) -> AppResult<HashMap<MetadataSearchQuery, Vec<MetadataSearchItem>>> {
        let typed_queries: Vec<MetadataSearchQuery> = queries
            .iter()
            .cloned()
            .map(|mut q| {
                if q.type_hint.trim().is_empty() {
                    q.type_hint = kind.to_string();
                }
                q
            })
            .collect();
        self.search_tvdb_batch(&typed_queries, language).await
    }

    async fn get_movie(&self, tvdb_id: i64, language: &str) -> AppResult<MovieMetadata> {
        let movie_ref = MovieTitleRef {
            smg_id: None,
            tvdb_id: Some(tvdb_id),
            tmdb_id: None,
            imdb_id: None,
        };
        self.fetch_movie_by_ref(&movie_ref, language, "US")
            .await?
            .ok_or_else(|| AppError::Repository(format!("movie not found for tvdb id {tvdb_id}")))
    }

    async fn get_metadata_bulk(
        &self,
        movie_tvdb_ids: &[i64],
        series_tvdb_ids: &[i64],
        language: &str,
    ) -> AppResult<BulkMetadataResult> {
        let mut out = BulkMetadataResult::default();
        let movie_refs: Vec<MovieTitleRef> = movie_tvdb_ids
            .iter()
            .copied()
            .filter(|id| *id > 0)
            .map(|id| MovieTitleRef {
                tvdb_id: Some(id),
                ..Default::default()
            })
            .collect();
        let series_refs: Vec<SeriesTitleRef> = series_tvdb_ids
            .iter()
            .copied()
            .filter(|id| *id > 0)
            .map(|id| SeriesTitleRef {
                tvdb_id: Some(id),
                ..Default::default()
            })
            .collect();

        let (movies_res, series_res) = tokio::join!(
            self.get_movie_titles(&movie_refs, language),
            self.get_series_titles(&series_refs, language, true, false),
        );
        if let Ok(movies) = movies_res {
            for (idx, movie) in movies.by_ref_index {
                if let Some(tvdb_id) = movie_refs[idx].tvdb_id {
                    out.movies.insert(tvdb_id, movie);
                }
            }
        }
        if let Ok(series) = series_res {
            for (idx, item) in series.by_ref_index {
                if let Some(tvdb_id) = series_refs[idx].tvdb_id {
                    out.series.insert(tvdb_id, item);
                }
            }
        }
        Ok(out)
    }

    async fn get_movie_titles(
        &self,
        refs: &[MovieTitleRef],
        language: &str,
    ) -> AppResult<MovieTitleBulkResult> {
        self.get_movie_titles_for_release_market(refs, language, "US")
            .await
    }

    async fn get_movie_titles_for_release_market(
        &self,
        refs: &[MovieTitleRef],
        language: &str,
        release_market: &str,
    ) -> AppResult<MovieTitleBulkResult> {
        let mut futs = Vec::with_capacity(refs.len());
        for (idx, movie_ref) in refs.iter().cloned().enumerate() {
            let sem = Arc::clone(&self.concurrency);
            let gw = DirectMetadataGateway {
                config: self.config.clone(),
                tmdb: Arc::clone(&self.tmdb),
                tvdb: Arc::clone(&self.tvdb),
                anime_lists: Arc::clone(&self.anime_lists),
                concurrency: Arc::clone(&self.concurrency),
                movie_cache: Arc::clone(&self.movie_cache),
                series_cache: Arc::clone(&self.series_cache),
            };
            let lang = language.to_string();
            let market = release_market.to_string();
            futs.push(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return (idx, None);
                };
                match gw.fetch_movie_by_ref(&movie_ref, &lang, &market).await {
                    Ok(movie) => (idx, movie),
                    Err(err) => {
                        warn!(error = %err, ref_index = idx, "direct movie hydration failed");
                        (idx, None)
                    }
                }
            });
        }
        let mut out = MovieTitleBulkResult::default();
        for (idx, movie) in futures_join_all(futs).await {
            match movie {
                Some(movie) => {
                    out.by_ref_index.insert(idx, movie);
                }
                None => out.missing_ref_indexes.push(idx),
            }
        }
        out.missing_ref_indexes.sort_unstable();
        Ok(out)
    }

    async fn get_series_titles(
        &self,
        refs: &[SeriesTitleRef],
        language: &str,
        include_episodes: bool,
        include_episode_orders: bool,
    ) -> AppResult<SeriesTitleBulkResult> {
        let mut futs = Vec::with_capacity(refs.len());
        for (idx, series_ref) in refs.iter().cloned().enumerate() {
            let sem = Arc::clone(&self.concurrency);
            let gw = DirectMetadataGateway {
                config: self.config.clone(),
                tmdb: Arc::clone(&self.tmdb),
                tvdb: Arc::clone(&self.tvdb),
                anime_lists: Arc::clone(&self.anime_lists),
                concurrency: Arc::clone(&self.concurrency),
                movie_cache: Arc::clone(&self.movie_cache),
                series_cache: Arc::clone(&self.series_cache),
            };
            let lang = language.to_string();
            futs.push(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return (idx, None);
                };
                match gw
                    .fetch_series_by_ref(&series_ref, &lang, include_episodes, include_episode_orders)
                    .await
                {
                    Ok(series) => (idx, series),
                    Err(err) => {
                        warn!(error = %err, ref_index = idx, "direct series hydration failed");
                        (idx, None)
                    }
                }
            });
        }
        let mut out = SeriesTitleBulkResult::default();
        for (idx, series) in futures_join_all(futs).await {
            match series {
                Some(series) => {
                    out.by_ref_index.insert(idx, series);
                }
                None => out.missing_ref_indexes.push(idx),
            }
        }
        out.missing_ref_indexes.sort_unstable();
        Ok(out)
    }

    async fn resolve_movie_titles(
        &self,
        refs: &[MovieTitleRef],
        _create_missing: bool,
    ) -> AppResult<Vec<TitleResolution>> {
        let mut out = Vec::with_capacity(refs.len());
        for (ref_index, movie_ref) in refs.iter().enumerate() {
            match self.fetch_movie_by_ref(movie_ref, "eng", "US").await? {
                Some(movie) => out.push(TitleResolution {
                    ref_index,
                    resolved: true,
                    smg_id: None,
                    kind: "movie".to_string(),
                    primary_source: movie.primary_source,
                    redirected_from: None,
                    created: false,
                    external_ids: movie.external_ids,
                    reason: String::new(),
                }),
                None => out.push(TitleResolution {
                    ref_index,
                    resolved: false,
                    smg_id: None,
                    kind: "movie".to_string(),
                    primary_source: String::new(),
                    redirected_from: None,
                    created: false,
                    external_ids: Vec::new(),
                    reason: "not_found".to_string(),
                }),
            }
        }
        Ok(out)
    }

    async fn resolve_titles(
        &self,
        refs: &[TitleExternalRef],
        kind: &str,
        _create_missing: bool,
    ) -> AppResult<Vec<TitleResolution>> {
        let normalized_kind = kind.trim().to_ascii_lowercase();
        let mut out = Vec::with_capacity(refs.len());
        for (ref_index, ext_ref) in refs.iter().enumerate() {
            let anime_resolved = self
                .anime_lists
                .resolve_anime_external_ids(&ext_ref.external_ids)
                .await;
            let direct_id = |source: &str| {
                ext_ref
                    .external_ids
                    .iter()
                    .find(|e| e.source.eq_ignore_ascii_case(source))
                    .map(|e| e.value.clone())
            };
            let tvdb_id = direct_id("tvdb")
                .as_deref()
                .and_then(parse_positive_i64)
                .or(anime_resolved.tvdb_id);
            let tmdb_id = direct_id("tmdb")
                .as_deref()
                .and_then(parse_positive_i64)
                .or(anime_resolved.tmdb_id);
            let imdb_id = direct_id("imdb")
                .as_deref()
                .and_then(normalize_imdb_id)
                .or(anime_resolved.imdb_id);

            let resolved_ids = if normalized_kind == "movie" {
                let movie_ref = MovieTitleRef {
                    smg_id: None,
                    tvdb_id,
                    tmdb_id,
                    imdb_id,
                };
                self.fetch_movie_by_ref(&movie_ref, "eng", "US")
                    .await
                    .ok()
                    .flatten()
                    .map(|m| (m.primary_source, m.external_ids))
            } else {
                let series_ref = SeriesTitleRef {
                    smg_id: None,
                    tvdb_id,
                    tmdb_id,
                    imdb_id,
                };
                self.fetch_series_by_ref(&series_ref, "eng", false, false)
                    .await
                    .ok()
                    .flatten()
                    .map(|s| (s.primary_source, s.external_ids))
            };

            match resolved_ids {
                Some((primary_source, external_ids)) => out.push(TitleResolution {
                    ref_index,
                    resolved: true,
                    smg_id: None,
                    kind: normalized_kind.clone(),
                    primary_source,
                    redirected_from: None,
                    created: false,
                    external_ids,
                    reason: String::new(),
                }),
                None => out.push(TitleResolution {
                    ref_index,
                    resolved: false,
                    smg_id: None,
                    kind: normalized_kind.clone(),
                    primary_source: String::new(),
                    redirected_from: None,
                    created: false,
                    external_ids: Vec::new(),
                    reason: "not_found".to_string(),
                }),
            }
        }
        Ok(out)
    }

    async fn list_movie_targets(
        &self,
        _ids: &[i64],
    ) -> AppResult<Vec<scryer_application::lists::gateway::ListMovieTarget>> {
        Ok(Vec::new())
    }

    async fn list_chart_catalog(
        &self,
        _language: &str,
    ) -> AppResult<Vec<scryer_application::lists::gateway::ListChartCatalogEntry>> {
        Ok(Vec::new())
    }

    async fn list_chart_items(
        &self,
        _provider: &str,
        _chart_key: &str,
        _scope: &str,
        _limit: i32,
        _language: &str,
    ) -> AppResult<Vec<scryer_application::lists::gateway::ListChartItem>> {
        Ok(Vec::new())
    }

    async fn title_recommendations(
        &self,
        input: &TitleRecommendationsInput,
    ) -> AppResult<DiscoveryRelatedResult> {
        self.build_title_recommendations(input).await
    }

    async fn discover_public_feed(
        &self,
        input: &DiscoveryPublicFeedInput,
    ) -> AppResult<DiscoveryDashboardResult> {
        self.build_public_feed(input).await
    }

    async fn collection_completions(
        &self,
        input: &DiscoveryCollectionCompletionInput,
    ) -> AppResult<DiscoveryCollectionCompletionResult> {
        self.build_collection_completions(input).await
    }

    async fn library_graph(
        &self,
        _input: &LibraryGraphGatewayInput,
    ) -> AppResult<LibraryGraphGatewayResult> {
        Err(AppError::Repository(
            "SMG personalized discovery is disabled in direct metadata mode".into(),
        ))
    }

    async fn submit_discovery_context_snapshot(
        &self,
        _input: &DiscoveryContextSnapshotSubmitInput,
    ) -> AppResult<DiscoveryContextSnapshotSubmitResult> {
        Err(AppError::Repository(
            "SMG personalized discovery is disabled in direct metadata mode".into(),
        ))
    }

    async fn discovery_context_snapshot_status(
        &self,
        _request_id: &str,
    ) -> AppResult<DiscoveryContextSnapshotStatusResult> {
        Err(AppError::Repository(
            "SMG personalized discovery is disabled in direct metadata mode".into(),
        ))
    }

    async fn discovery_context_snapshot_page(
        &self,
        _request_id: &str,
        _page: i32,
    ) -> AppResult<DiscoveryContextSnapshotPageResult> {
        Err(AppError::Repository(
            "SMG personalized discovery is disabled in direct metadata mode".into(),
        ))
    }

    async fn discovery_context_changes(
        &self,
        _input: &DiscoveryContextChangesInput,
    ) -> AppResult<DiscoveryContextChangesResult> {
        Err(AppError::Repository(
            "SMG personalized discovery is disabled in direct metadata mode".into(),
        ))
    }

    async fn acknowledge_discovery_context_snapshot(
        &self,
        _request_id: &str,
    ) -> AppResult<DiscoveryContextSnapshotAckResult> {
        Err(AppError::Repository(
            "SMG personalized discovery is disabled in direct metadata mode".into(),
        ))
    }

    async fn get_artwork_urls_bulk(
        &self,
        movie_tvdb_ids: &[i64],
        series_tvdb_ids: &[i64],
        language: &str,
    ) -> AppResult<BulkArtworkUrlResult> {
        let bulk = self
            .get_metadata_bulk(movie_tvdb_ids, series_tvdb_ids, language)
            .await?;
        let mut out = BulkArtworkUrlResult::default();
        for (tvdb_id, movie) in bulk.movies {
            out.movies.insert(
                tvdb_id,
                TitleArtworkUrls {
                    poster_url: (!movie.poster_url.trim().is_empty()).then_some(movie.poster_url),
                    background_url: movie.background_url,
                },
            );
        }
        for (tvdb_id, series) in bulk.series {
            out.series.insert(
                tvdb_id,
                SeriesArtworkUrls {
                    poster_url: (!series.poster_url.trim().is_empty()).then_some(series.poster_url),
                    background_url: series.background_url,
                    episodes: series
                        .episodes
                        .into_iter()
                        .map(|ep| EpisodeArtworkUrls {
                            tvdb_id: ep.tvdb_id,
                            season_number: ep.season_number,
                            episode_number: ep.episode_number,
                            image_url: (!ep.image_url.trim().is_empty()).then_some(ep.image_url),
                        })
                        .collect(),
                },
            );
        }
        Ok(out)
    }
}
