use std::collections::{BTreeSet, HashSet};

use chrono::Utc;
use scryer_application::{
    AppResult, DiscoveryCollectionCompletionInput, DiscoveryCollectionCompletionResult,
    DiscoveryDashboardResult, DiscoveryDashboardSection, DiscoveryPublicFeedInput,
    DiscoveryRelatedResult, DiscoverySubjectInput, DiscoveryTitle, TitleRecommendationsInput,
};
use tracing::warn;

use super::DirectMetadataGateway;
use super::config::{normalize_imdb_id, parse_positive_i64};
use super::tmdb::{
    is_tmdb_anime_tv, movie_summary_to_discovery, multi_item_to_discovery, tv_summary_to_discovery,
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum SubjectMediaKind {
    Movie,
    Series,
}

impl DirectMetadataGateway {
    pub(super) async fn build_public_feed(
        &self,
        input: &DiscoveryPublicFeedInput,
    ) -> AppResult<DiscoveryDashboardResult> {
        let limit = input.limit_per_section.clamp(1, 25) as usize;
        let region = if input.region.trim().is_empty() {
            "US"
        } else {
            input.region.trim()
        };
        let language = if input.language.trim().is_empty() {
            "eng"
        } else {
            input.language.trim()
        };
        let requested: HashSet<String> = input
            .section_types
            .iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect();
        let wants = |section_type: &str| requested.is_empty() || requested.contains(section_type);
        let today = Utc::now().format("%Y-%m-%d").to_string();

        let (
            trending_res,
            popular_movies_res,
            popular_tv_res,
            upcoming_movies_res,
            on_the_air_tv_res,
            top_movies_res,
            top_tv_res,
            anime_popular_res,
            anime_upcoming_res,
        ) = tokio::join!(
            async {
                if wants("POPULAR_RIGHT_NOW") {
                    Some(self.tmdb.trending_all_week(language).await)
                } else {
                    None
                }
            },
            async {
                if wants("POPULAR_MOVIES") {
                    Some(self.tmdb.movie_list("popular", region, language).await)
                } else {
                    None
                }
            },
            async {
                if wants("POPULAR_SERIES") {
                    Some(self.tmdb.tv_list("popular", language).await)
                } else {
                    None
                }
            },
            async {
                if wants("UPCOMING_MOVIES") {
                    Some(self.tmdb.movie_list("upcoming", region, language).await)
                } else {
                    None
                }
            },
            async {
                if wants("UPCOMING_SERIES") {
                    Some(self.tmdb.tv_list("on_the_air", language).await)
                } else {
                    None
                }
            },
            async {
                if wants("TOP_RATED") {
                    Some(self.tmdb.movie_list("top_rated", region, language).await)
                } else {
                    None
                }
            },
            async {
                if wants("TOP_RATED") {
                    Some(self.tmdb.tv_list("top_rated", language).await)
                } else {
                    None
                }
            },
            async {
                if wants("ANIME_THIS_WEEK") {
                    Some(self.tmdb.discover_anime_tv(None, language).await)
                } else {
                    None
                }
            },
            async {
                if wants("MOST_ANTICIPATED_ANIME") {
                    Some(self.tmdb.discover_anime_tv(Some(&today), language).await)
                } else {
                    None
                }
            },
        );

        let mut sections = Vec::new();
        let mut any_error = None;

        if let Some(res) = trending_res {
            match res {
                Ok(items) => {
                    let mapped: Vec<DiscoveryTitle> = items
                        .into_iter()
                        .filter_map(multi_item_to_discovery)
                        .filter(|item| item.content_type != "anime")
                        .take(limit)
                        .collect();
                    if !mapped.is_empty() {
                        sections.push(section("popular_right_now", "POPULAR_RIGHT_NOW", "Popular Right Now", mapped));
                    }
                }
                Err(err) => {
                    warn!(error = %err, "TMDB trending feed fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }

        if let Some(res) = popular_movies_res {
            match res {
                Ok(items) => {
                    let mapped: Vec<DiscoveryTitle> = items
                        .into_iter()
                        .map(movie_summary_to_discovery)
                        .take(limit)
                        .collect();
                    if !mapped.is_empty() {
                        sections.push(section("popular_movies", "POPULAR_MOVIES", "Popular Movies", mapped));
                    }
                }
                Err(err) => {
                    warn!(error = %err, "TMDB popular movies fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }

        if let Some(res) = popular_tv_res {
            match res {
                Ok(items) => {
                    let mapped: Vec<DiscoveryTitle> = items
                        .into_iter()
                        .filter(|tv| !is_tmdb_anime_tv(&tv.genre_ids, tv.original_language.as_deref()))
                        .map(|tv| tv_summary_to_discovery(tv, false))
                        .take(limit)
                        .collect();
                    if !mapped.is_empty() {
                        sections.push(section("popular_series", "POPULAR_SERIES", "Popular Series", mapped));
                    }
                }
                Err(err) => {
                    warn!(error = %err, "TMDB popular series fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }

        if let Some(res) = upcoming_movies_res {
            match res {
                Ok(items) => {
                    let mapped: Vec<DiscoveryTitle> = items
                        .into_iter()
                        .map(movie_summary_to_discovery)
                        .take(limit)
                        .collect();
                    if !mapped.is_empty() {
                        sections.push(section("upcoming_movies", "UPCOMING_MOVIES", "Upcoming Movies", mapped));
                    }
                }
                Err(err) => {
                    warn!(error = %err, "TMDB upcoming movies fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }

        if let Some(res) = on_the_air_tv_res {
            match res {
                Ok(items) => {
                    let mapped: Vec<DiscoveryTitle> = items
                        .into_iter()
                        .filter(|tv| !is_tmdb_anime_tv(&tv.genre_ids, tv.original_language.as_deref()))
                        .map(|tv| tv_summary_to_discovery(tv, false))
                        .take(limit)
                        .collect();
                    if !mapped.is_empty() {
                        sections.push(section("upcoming_series", "UPCOMING_SERIES", "Upcoming Series", mapped));
                    }
                }
                Err(err) => {
                    warn!(error = %err, "TMDB upcoming series fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }

        let mut top_movies = Vec::new();
        if let Some(res) = top_movies_res {
            match res {
                Ok(items) => top_movies = items.into_iter().map(movie_summary_to_discovery).collect(),
                Err(err) => {
                    warn!(error = %err, "TMDB top rated movies fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }
        let mut top_tv = Vec::new();
        if let Some(res) = top_tv_res {
            match res {
                Ok(items) => top_tv = items.into_iter().map(|tv| tv_summary_to_discovery(tv, false)).collect(),
                Err(err) => {
                    warn!(error = %err, "TMDB top rated series fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }
        if !top_movies.is_empty() || !top_tv.is_empty() {
            let mut interleaved = Vec::with_capacity(limit);
            let mut mi = top_movies.into_iter();
            let mut ti = top_tv.into_iter();
            while interleaved.len() < limit {
                let mut added = false;
                if let Some(m) = mi.next() {
                    interleaved.push(m);
                    added = true;
                }
                if interleaved.len() < limit
                    && let Some(t) = ti.next()
                {
                    interleaved.push(t);
                    added = true;
                }
                if !added {
                    break;
                }
            }
            sections.push(section("top_rated", "TOP_RATED", "Top Rated", interleaved));
        }

        if let Some(res) = anime_popular_res {
            match res {
                Ok(items) => {
                    let mapped: Vec<DiscoveryTitle> = items
                        .into_iter()
                        .map(|tv| tv_summary_to_discovery(tv, true))
                        .take(limit)
                        .collect();
                    if !mapped.is_empty() {
                        sections.push(section("anime_this_week", "ANIME_THIS_WEEK", "Anime This Week", mapped));
                    }
                }
                Err(err) => {
                    warn!(error = %err, "TMDB anime popular fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }

        if let Some(res) = anime_upcoming_res {
            match res {
                Ok(items) => {
                    let mapped: Vec<DiscoveryTitle> = items
                        .into_iter()
                        .map(|tv| tv_summary_to_discovery(tv, true))
                        .take(limit)
                        .collect();
                    if !mapped.is_empty() {
                        sections.push(section(
                            "most_anticipated_anime",
                            "MOST_ANTICIPATED_ANIME",
                            "Most Anticipated Anime",
                            mapped,
                        ));
                    }
                }
                Err(err) => {
                    warn!(error = %err, "TMDB anime anticipated fetch failed");
                    any_error.get_or_insert(err);
                }
            }
        }

        if sections.is_empty()
            && let Some(err) = any_error
        {
            return Err(err);
        }

        Ok(DiscoveryDashboardResult {
            subject_keys: Vec::new(),
            generated_at: Utc::now().to_rfc3339(),
            sections,
        })
    }

    pub(super) async fn build_title_recommendations(
        &self,
        input: &TitleRecommendationsInput,
    ) -> AppResult<DiscoveryRelatedResult> {
        let limit = input.limit.clamp(1, 24) as usize;
        let language = if input.language.trim().is_empty() {
            "eng"
        } else {
            input.language.trim()
        };
        let subject_key = input.subject.key.clone().unwrap_or_default();
        let Some((kind, tmdb_id)) = self.resolve_subject_to_tmdb(&input.subject).await else {
            return Ok(DiscoveryRelatedResult {
                subject_key,
                query: input.query.clone(),
                generated_at: Utc::now().to_rfc3339(),
                results: Vec::new(),
                groups: Vec::new(),
            });
        };

        let results = match kind {
            SubjectMediaKind::Movie => {
                let mut items = self.tmdb.movie_recommendations(tmdb_id, language).await?;
                if items.is_empty() {
                    items = self.tmdb.movie_similar(tmdb_id, language).await?;
                }
                items
                    .into_iter()
                    .take(limit)
                    .map(movie_summary_to_discovery)
                    .collect()
            }
            SubjectMediaKind::Series => {
                let is_anime = input
                    .subject
                    .facet
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case("anime"));
                let mut items = self.tmdb.tv_recommendations(tmdb_id, language).await?;
                if items.is_empty() {
                    items = self.tmdb.tv_similar(tmdb_id, language).await?;
                }
                items
                    .into_iter()
                    .take(limit)
                    .map(|tv| tv_summary_to_discovery(tv, is_anime))
                    .collect()
            }
        };

        Ok(DiscoveryRelatedResult {
            subject_key: if subject_key.is_empty() {
                match kind {
                    SubjectMediaKind::Movie => format!("tmdb:movie:{tmdb_id}"),
                    SubjectMediaKind::Series => format!("tmdb:series:{tmdb_id}"),
                }
            } else {
                subject_key
            },
            query: input.query.clone(),
            generated_at: Utc::now().to_rfc3339(),
            results,
            groups: Vec::new(),
        })
    }

    pub(super) async fn build_collection_completions(
        &self,
        input: &DiscoveryCollectionCompletionInput,
    ) -> AppResult<DiscoveryCollectionCompletionResult> {
        let limit = input.limit.clamp(1, 50) as usize;
        let today = Utc::now().format("%Y-%m-%d").to_string();

        let mut owned_tmdb_ids = HashSet::new();
        let mut subject_keys = Vec::new();
        for subject in &input.library_subjects {
            if let Some(key) = &subject.key {
                subject_keys.push(key.clone());
            }
            if let Some((SubjectMediaKind::Movie, tmdb_id)) =
                self.resolve_subject_to_tmdb(subject).await
            {
                owned_tmdb_ids.insert(tmdb_id);
            }
        }

        let mut collection_ids = BTreeSet::new();
        for tmdb_id in owned_tmdb_ids.iter().copied().take(50) {
            if let Ok(detail) = self.fetch_tmdb_movie_cached(tmdb_id, "eng", "US").await
                && let Some((collection_id, _)) = detail.collection
            {
                collection_ids.insert(collection_id);
            }
        }

        let mut results = Vec::new();
        let mut seen_parts = HashSet::new();
        for collection_id in collection_ids {
            if results.len() >= limit {
                break;
            }
            let Ok(collection) = self.tmdb.get_collection(collection_id, "eng").await else {
                continue;
            };
            for part in collection.parts {
                if results.len() >= limit {
                    break;
                }
                if owned_tmdb_ids.contains(&part.id) || !seen_parts.insert(part.id) {
                    continue;
                }
                if !input.include_future {
                    let released = part
                        .release_date
                        .as_deref()
                        .filter(|d| !d.trim().is_empty())
                        .is_some_and(|d| d <= today.as_str());
                    if !released {
                        continue;
                    }
                }
                let mut item = movie_summary_to_discovery(part);
                item.tmdb_collection_id = Some(collection.id);
                item.tmdb_collection_name = collection.name.clone();
                results.push(item);
            }
        }

        Ok(DiscoveryCollectionCompletionResult {
            subject_keys,
            generated_at: Utc::now().to_rfc3339(),
            results,
        })
    }

    async fn resolve_subject_to_tmdb(
        &self,
        subject: &DiscoverySubjectInput,
    ) -> Option<(SubjectMediaKind, i64)> {
        let kind = match subject
            .kind
            .as_deref()
            .or(subject.facet.as_deref())
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("movie") => Some(SubjectMediaKind::Movie),
            Some("series" | "tv" | "anime") => Some(SubjectMediaKind::Series),
            _ => None,
        };

        if let Some(tmdb_id) = subject.tmdb_id.filter(|id| *id > 0) {
            let resolved_kind = kind.unwrap_or(SubjectMediaKind::Movie);
            return Some((resolved_kind, i64::from(tmdb_id)));
        }

        for ext in &subject.external_ids {
            if ext.source.eq_ignore_ascii_case("tmdb")
                && let Some(id) = parse_positive_i64(&ext.value)
            {
                return Some((kind.unwrap_or(SubjectMediaKind::Movie), id));
            }
        }

        if let Some(tvdb_id) = subject.tvdb_id.filter(|id| *id > 0) {
            if let Some(tmdb_id) = self.anime_lists.tmdb_id_for_tvdb(i64::from(tvdb_id)).await {
                return Some((kind.unwrap_or(SubjectMediaKind::Series), tmdb_id));
            }
            if let Ok(found) = self
                .tmdb
                .find_by_external_id(&tvdb_id.to_string(), "tvdb_id")
                .await
            {
                if kind != Some(SubjectMediaKind::Movie)
                    && let Some(tv) = found.tv_results.first()
                {
                    return Some((SubjectMediaKind::Series, tv.id));
                }
                if kind != Some(SubjectMediaKind::Series)
                    && let Some(movie) = found.movie_results.first()
                {
                    return Some((SubjectMediaKind::Movie, movie.id));
                }
            }
        }

        for ext in &subject.external_ids {
            if ext.source.eq_ignore_ascii_case("imdb")
                && let Some(imdb_id) = normalize_imdb_id(&ext.value)
                && let Ok(found) = self.tmdb.find_by_external_id(&imdb_id, "imdb_id").await
            {
                if kind != Some(SubjectMediaKind::Series)
                    && let Some(movie) = found.movie_results.first()
                {
                    return Some((SubjectMediaKind::Movie, movie.id));
                }
                if kind != Some(SubjectMediaKind::Movie)
                    && let Some(tv) = found.tv_results.first()
                {
                    return Some((SubjectMediaKind::Series, tv.id));
                }
            }
        }

        let anime_ids: Vec<scryer_domain::ExternalId> = subject
            .external_ids
            .iter()
            .filter(|e| {
                matches!(
                    e.source.to_ascii_lowercase().as_str(),
                    "mal" | "anilist" | "anidb" | "kitsu"
                )
            })
            .map(|e| scryer_domain::ExternalId::new(e.source.clone(), e.value.clone()))
            .collect();
        if !anime_ids.is_empty() {
            let resolved = self
                .anime_lists
                .resolve_anime_external_ids(&anime_ids)
                .await;
            if let Some(tmdb_id) = resolved.tmdb_id {
                return Some((kind.unwrap_or(SubjectMediaKind::Series), tmdb_id));
            }
        }

        None
    }
}

fn section(
    section_id: &str,
    section_type: &str,
    title: &str,
    items: Vec<DiscoveryTitle>,
) -> DiscoveryDashboardSection {
    DiscoveryDashboardSection {
        section_id: section_id.to_string(),
        section_type: section_type.to_string(),
        title: title.to_string(),
        source_signals: vec!["tmdb".to_string()],
        facets: Vec::new(),
        items,
    }
}
