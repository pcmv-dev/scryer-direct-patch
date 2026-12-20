use std::collections::BTreeSet;

use reqwest::StatusCode;
use scryer_application::{
    AppError, AppResult, ContentCertification, ContentRating, DiscoveryExternalId, DiscoveryTitle,
    EpisodeMetadata, MovieMetadata, RichMetadataSearchItem, SeasonMetadata, SeriesMetadata,
    TitleCredit, TitleExternalRating, TitleRatingSummary,
};
use scryer_domain::{ExternalId, MovieReleaseDates, TaggedAlias};
use scryer_outbound_http::{HostRpsProfile, OutboundHttpClient, RequestPolicy};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::config::{
    DEFAULT_TMDB_IMAGE_BASE, TmdbAuth, genre_canonical_tags, iso639_2_to_tmdb_bcp47,
    map_tmdb_status, normalize_imdb_id, normalize_iso_date, normalize_slug, parse_year_from_date,
};
use crate::metadata::response_body::read_response_body_preview;

const TMDB_RPS_LIMIT: HostRpsProfile = HostRpsProfile::limited(30.0, 40);
const MAX_CREDITS_CAST: usize = 30;
const MAX_CREDITS_CREW: usize = 15;

#[derive(Debug)]
pub(crate) enum TmdbError {
    NotFound,
    Other(AppError),
}

impl From<TmdbError> for AppError {
    fn from(value: TmdbError) -> Self {
        match value {
            TmdbError::NotFound => AppError::Repository("TMDB resource not found".into()),
            TmdbError::Other(err) => err,
        }
    }
}

pub(crate) struct TmdbMovieWithCollection {
    pub(crate) metadata: MovieMetadata,
    pub(crate) collection: Option<(i32, String)>,
}

pub(crate) struct TmdbClient {
    http: OutboundHttpClient,
    base_url: String,
    auth: TmdbAuth,
}

impl TmdbClient {
    pub(crate) fn new(http: OutboundHttpClient, base_url: String, auth: TmdbAuth) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            auth,
        }
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        label: &'static str,
        params: &[(&str, String)],
    ) -> Result<T, TmdbError> {
        let mut query = params.to_vec();
        let bearer = match &self.auth {
            TmdbAuth::Bearer(token) => Some(token.clone()),
            TmdbAuth::ApiKey(key) => {
                query.push(("api_key", key.clone()));
                None
            }
        };
        let url = format!("{}{path}", self.base_url);
        let client = self.http.client().clone();
        let policy = RequestPolicy::safe_read("direct_tmdb", label)
            .with_host_rps_limit("tmdb", TMDB_RPS_LIMIT);

        let response = self
            .http
            .send_async(policy, || {
                let client = client.clone();
                let url = url.clone();
                let query = query.clone();
                let bearer = bearer.clone();
                async move {
                    let mut req = client.get(&url).query(&query);
                    if let Some(token) = bearer {
                        req = req.bearer_auth(token);
                    }
                    Ok::<_, AppError>(req)
                }
            })
            .await
            .map_err(|err| TmdbError::Other(AppError::Repository(format!("TMDB {label} request failed: {err:?}"))))?;

        if response.status() == StatusCode::NOT_FOUND {
            return Err(TmdbError::NotFound);
        }
        if !response.status().is_success() {
            let status = response.status();
            let preview = read_response_body_preview(response, label)
                .await
                .map(|p| p.escaped_text())
                .unwrap_or_default();
            return Err(TmdbError::Other(AppError::Repository(format!(
                "TMDB {label} failed (HTTP {status}): {preview}"
            ))));
        }

        response.json::<T>().await.map_err(|err| {
            TmdbError::Other(AppError::Repository(format!(
                "TMDB {label} decode failed: {err}"
            )))
        })
    }

    pub(crate) async fn search_movies(
        &self,
        query: &str,
        year: Option<i32>,
        language: &str,
        limit: usize,
    ) -> AppResult<Vec<RichMetadataSearchItem>> {
        let mut params = vec![
            ("query", query.to_string()),
            ("language", iso639_2_to_tmdb_bcp47(language).to_string()),
            ("include_adult", "false".to_string()),
        ];
        if let Some(year) = year.filter(|y| *y > 0) {
            params.push(("year", year.to_string()));
        }
        let body: TmdbPagedResponse<TmdbMovieSummary> = self
            .get_json("/search/movie", "search_movie", &params)
            .await?;
        Ok(body
            .results
            .into_iter()
            .take(limit)
            .map(movie_summary_to_search_item)
            .collect())
    }

    pub(crate) async fn search_tv(
        &self,
        query: &str,
        year: Option<i32>,
        language: &str,
        limit: usize,
    ) -> AppResult<Vec<RichMetadataSearchItem>> {
        let mut params = vec![
            ("query", query.to_string()),
            ("language", iso639_2_to_tmdb_bcp47(language).to_string()),
            ("include_adult", "false".to_string()),
        ];
        if let Some(year) = year.filter(|y| *y > 0) {
            params.push(("first_air_date_year", year.to_string()));
        }
        let body: TmdbPagedResponse<TmdbTvSummary> =
            self.get_json("/search/tv", "search_tv", &params).await?;
        Ok(body
            .results
            .into_iter()
            .take(limit)
            .map(tv_summary_to_search_item)
            .collect())
    }

    pub(crate) async fn get_movie_details(
        &self,
        tmdb_id: i64,
        language: &str,
        release_market: &str,
    ) -> Result<TmdbMovieWithCollection, TmdbError> {
        let params = vec![
            ("language", iso639_2_to_tmdb_bcp47(language).to_string()),
            (
                "append_to_response",
                "release_dates,credits,external_ids".to_string(),
            ),
        ];
        let path = format!("/movie/{tmdb_id}");
        let detail: TmdbMovieDetail = self.get_json(&path, "get_movie", &params).await?;
        Ok(movie_detail_to_metadata(detail, language, release_market))
    }

    pub(crate) async fn get_tv_details(
        &self,
        tmdb_id: i64,
        language: &str,
    ) -> Result<TmdbTvDetail, TmdbError> {
        let params = vec![
            ("language", iso639_2_to_tmdb_bcp47(language).to_string()),
            (
                "append_to_response",
                "external_ids,content_ratings,credits,alternative_titles".to_string(),
            ),
        ];
        let path = format!("/tv/{tmdb_id}");
        self.get_json(&path, "get_tv", &params).await
    }

    pub(crate) async fn get_tv_external_ids(
        &self,
        tmdb_id: i64,
    ) -> Result<TmdbExternalIds, TmdbError> {
        let path = format!("/tv/{tmdb_id}/external_ids");
        self.get_json(&path, "tv_external_ids", &[]).await
    }

    pub(crate) async fn get_tv_season(
        &self,
        tmdb_id: i64,
        season_number: i32,
        language: &str,
    ) -> Result<TmdbSeasonDetail, TmdbError> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let path = format!("/tv/{tmdb_id}/season/{season_number}");
        self.get_json(&path, "get_tv_season", &params).await
    }

    pub(crate) async fn find_by_external_id(
        &self,
        external_id: &str,
        external_source: &str,
    ) -> AppResult<TmdbFindResponse> {
        let params = vec![("external_source", external_source.to_string())];
        let path = format!("/find/{external_id}");
        self.get_json(&path, "find_external_id", &params)
            .await
            .or_else(|err| match err {
                TmdbError::NotFound => Ok(TmdbFindResponse::default()),
                TmdbError::Other(e) => Err(e),
            })
    }

    pub(crate) async fn trending_all_week(
        &self,
        language: &str,
    ) -> AppResult<Vec<TmdbMultiItem>> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let body: TmdbPagedResponse<TmdbMultiItem> = self
            .get_json("/trending/all/week", "trending_all", &params)
            .await?;
        Ok(body.results)
    }

    pub(crate) async fn movie_list(
        &self,
        kind: &str,
        region: &str,
        language: &str,
    ) -> AppResult<Vec<TmdbMovieSummary>> {
        let mut params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let region = region.trim().to_ascii_uppercase();
        if !region.is_empty() {
            params.push(("region", region));
        }
        let path = format!("/movie/{kind}");
        let body: TmdbPagedResponse<TmdbMovieSummary> =
            self.get_json(&path, "movie_list", &params).await?;
        Ok(body.results)
    }

    pub(crate) async fn tv_list(
        &self,
        kind: &str,
        language: &str,
    ) -> AppResult<Vec<TmdbTvSummary>> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let path = format!("/tv/{kind}");
        let body: TmdbPagedResponse<TmdbTvSummary> =
            self.get_json(&path, "tv_list", &params).await?;
        Ok(body.results)
    }

    pub(crate) async fn discover_anime_tv(
        &self,
        first_air_date_gte: Option<&str>,
        language: &str,
    ) -> AppResult<Vec<TmdbTvSummary>> {
        let mut params = vec![
            ("language", iso639_2_to_tmdb_bcp47(language).to_string()),
            ("with_genres", "16".to_string()),
            ("with_original_language", "ja".to_string()),
            ("sort_by", "popularity.desc".to_string()),
            ("include_adult", "false".to_string()),
        ];
        if let Some(date) = first_air_date_gte {
            params.push(("first_air_date.gte", date.to_string()));
        }
        let body: TmdbPagedResponse<TmdbTvSummary> =
            self.get_json("/discover/tv", "discover_anime", &params)
                .await?;
        Ok(body.results)
    }

    pub(crate) async fn movie_recommendations(
        &self,
        tmdb_id: i64,
        language: &str,
    ) -> AppResult<Vec<TmdbMovieSummary>> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let path = format!("/movie/{tmdb_id}/recommendations");
        let body: TmdbPagedResponse<TmdbMovieSummary> = self
            .get_json(&path, "movie_recommendations", &params)
            .await
            .or_else(|err| match err {
                TmdbError::NotFound => Ok(TmdbPagedResponse::default()),
                TmdbError::Other(e) => Err(e),
            })?;
        Ok(body.results)
    }

    pub(crate) async fn movie_similar(
        &self,
        tmdb_id: i64,
        language: &str,
    ) -> AppResult<Vec<TmdbMovieSummary>> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let path = format!("/movie/{tmdb_id}/similar");
        let body: TmdbPagedResponse<TmdbMovieSummary> = self
            .get_json(&path, "movie_similar", &params)
            .await
            .or_else(|err| match err {
                TmdbError::NotFound => Ok(TmdbPagedResponse::default()),
                TmdbError::Other(e) => Err(e),
            })?;
        Ok(body.results)
    }

    pub(crate) async fn tv_recommendations(
        &self,
        tmdb_id: i64,
        language: &str,
    ) -> AppResult<Vec<TmdbTvSummary>> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let path = format!("/tv/{tmdb_id}/recommendations");
        let body: TmdbPagedResponse<TmdbTvSummary> = self
            .get_json(&path, "tv_recommendations", &params)
            .await
            .or_else(|err| match err {
                TmdbError::NotFound => Ok(TmdbPagedResponse::default()),
                TmdbError::Other(e) => Err(e),
            })?;
        Ok(body.results)
    }

    pub(crate) async fn tv_similar(
        &self,
        tmdb_id: i64,
        language: &str,
    ) -> AppResult<Vec<TmdbTvSummary>> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let path = format!("/tv/{tmdb_id}/similar");
        let body: TmdbPagedResponse<TmdbTvSummary> = self
            .get_json(&path, "tv_similar", &params)
            .await
            .or_else(|err| match err {
                TmdbError::NotFound => Ok(TmdbPagedResponse::default()),
                TmdbError::Other(e) => Err(e),
            })?;
        Ok(body.results)
    }

    pub(crate) async fn get_collection(
        &self,
        collection_id: i32,
        language: &str,
    ) -> Result<TmdbCollectionDetail, TmdbError> {
        let params = vec![("language", iso639_2_to_tmdb_bcp47(language).to_string())];
        let path = format!("/collection/{collection_id}");
        self.get_json(&path, "get_collection", &params).await
    }
}

pub(crate) fn tmdb_poster_url(path: Option<&str>) -> Option<String> {
    let path = path?.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        Some(path.to_string())
    } else if path.starts_with('/') {
        Some(format!("{DEFAULT_TMDB_IMAGE_BASE}/w500{path}"))
    } else {
        Some(format!("{DEFAULT_TMDB_IMAGE_BASE}/w500/{path}"))
    }
}

pub(crate) fn tmdb_backdrop_url(path: Option<&str>) -> Option<String> {
    let path = path?.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with("http://") || path.starts_with("https://") {
        Some(path.to_string())
    } else if path.starts_with('/') {
        Some(format!("{DEFAULT_TMDB_IMAGE_BASE}/w1280{path}"))
    } else {
        Some(format!("{DEFAULT_TMDB_IMAGE_BASE}/w1280/{path}"))
    }
}

pub(crate) fn tmdb_profile_url(path: Option<&str>) -> String {
    let Some(path) = path.map(str::trim).filter(|p| !p.is_empty()) else {
        return String::new();
    };
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else if path.starts_with('/') {
        format!("{DEFAULT_TMDB_IMAGE_BASE}/w185{path}")
    } else {
        format!("{DEFAULT_TMDB_IMAGE_BASE}/w185/{path}")
    }
}

fn movie_summary_to_search_item(movie: TmdbMovieSummary) -> RichMetadataSearchItem {
    let year = parse_year_from_date(movie.release_date.as_deref());
    let slug = normalize_slug(&movie.title);
    RichMetadataSearchItem {
        tvdb_id: String::new(),
        smg_id: None,
        primary_source: Some("tmdb".to_string()),
        external_ids: vec![ExternalId::with_kind("tmdb", "movie", movie.id.to_string())],
        name: movie.title,
        imdb_id: None,
        slug: (!slug.is_empty()).then_some(slug),
        type_hint: Some("movie".to_string()),
        year,
        status: None,
        overview: movie.overview.filter(|o| !o.trim().is_empty()),
        popularity: movie.popularity,
        poster_url: tmdb_poster_url(movie.poster_path.as_deref()),
        language: movie.original_language.filter(|l| !l.trim().is_empty()),
        runtime_minutes: None,
        sort_title: None,
    }
}

fn tv_summary_to_search_item(tv: TmdbTvSummary) -> RichMetadataSearchItem {
    let year = parse_year_from_date(tv.first_air_date.as_deref());
    let slug = normalize_slug(&tv.name);
    RichMetadataSearchItem {
        tvdb_id: String::new(),
        smg_id: None,
        primary_source: Some("tmdb".to_string()),
        external_ids: vec![ExternalId::with_kind("tmdb", "series", tv.id.to_string())],
        name: tv.name,
        imdb_id: None,
        slug: (!slug.is_empty()).then_some(slug),
        type_hint: Some("series".to_string()),
        year,
        status: None,
        overview: tv.overview.filter(|o| !o.trim().is_empty()),
        popularity: tv.popularity,
        poster_url: tmdb_poster_url(tv.poster_path.as_deref()),
        language: tv.original_language.filter(|l| !l.trim().is_empty()),
        runtime_minutes: None,
        sort_title: None,
    }
}

fn movie_detail_to_metadata(
    detail: TmdbMovieDetail,
    language: &str,
    release_market: &str,
) -> TmdbMovieWithCollection {
    let imdb_id = detail
        .imdb_id
        .as_deref()
        .or_else(|| {
            detail
                .external_ids
                .as_ref()
                .and_then(|e| e.imdb_id.as_deref())
        })
        .and_then(normalize_imdb_id)
        .unwrap_or_default();
    let mut external_ids = vec![ExternalId::with_kind("tmdb", "movie", detail.id.to_string())];
    if !imdb_id.is_empty() {
        external_ids.push(ExternalId::with_kind("imdb", "movie", imdb_id.clone()));
    }
    let genres: Vec<String> = detail.genres.into_iter().map(|g| g.name).collect();
    let canonical_tags = genre_canonical_tags(&genres, "tmdb");
    let studio = detail
        .production_companies
        .into_iter()
        .find_map(|c| {
            let trimmed = c.name.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .unwrap_or_default();
    let year = parse_year_from_date(detail.release_date.as_deref());
    let market_upper = if release_market.trim().is_empty() {
        "US".to_string()
    } else {
        release_market.trim().to_ascii_uppercase()
    };

    let (movie_release_dates, content_ratings) =
        parse_tmdb_release_dates(detail.release_dates.as_ref(), &market_upper);
    let tmdb_release_date = movie_release_dates
        .digital_dates
        .first()
        .cloned()
        .or_else(|| movie_release_dates.any_market_digital_dates.first().cloned())
        .or_else(|| detail.release_date.as_deref().and_then(normalize_iso_date));

    let ratings = match detail.vote_average.filter(|v| *v > 0.0) {
        Some(avg) => TitleRatingSummary {
            rating: Some(avg),
            rating_sources: vec!["tmdb".to_string()],
            external_ratings: vec![TitleExternalRating {
                source: "tmdb".to_string(),
                value: Some(avg),
                score: Some(avg * 10.0),
                normalized: (avg / 10.0).clamp(0.0, 1.0),
                votes: detail.vote_count.and_then(|v| i32::try_from(v).ok()),
                url: format!("https://www.themoviedb.org/movie/{}", detail.id),
            }],
        },
        None => TitleRatingSummary::default(),
    };

    let credits = map_tmdb_credits(detail.credits.as_ref());
    let slug = normalize_slug(&detail.title);
    let collection = detail
        .belongs_to_collection
        .filter(|c| c.id > 0)
        .map(|c| (c.id, c.name));

    let metadata = MovieMetadata {
        external_ids,
        target_key: Some(format!("tmdb:movie:{}", detail.id)),
        smg_id: None,
        primary_source: "tmdb".to_string(),
        tvdb_id: None,
        sort_title: detail.title.clone(),
        name: detail.title,
        slug,
        year,
        content_status: map_tmdb_status(detail.status.as_deref()),
        overview: detail.overview.unwrap_or_default(),
        poster_url: tmdb_poster_url(detail.poster_path.as_deref()).unwrap_or_default(),
        background_url: tmdb_backdrop_url(detail.backdrop_path.as_deref()),
        language: language.to_string(),
        original_language: detail.original_language.filter(|l| !l.trim().is_empty()),
        runtime_minutes: detail.runtime.unwrap_or(0),
        imdb_id,
        tmdb_id: Some(detail.id),
        popularity: detail.popularity,
        anidb_id: None,
        canonical_tags,
        studio,
        tmdb_release_date,
        movie_release_dates: Some(movie_release_dates),
        ratings,
        credits,
        genres,
        content_ratings,
        mdblist: None,
        awards: Vec::new(),
        artworks: Vec::new(),
        tmdb_vote_average: detail.vote_average,
        tmdb_vote_count: detail.vote_count,
    };

    TmdbMovieWithCollection {
        metadata,
        collection,
    }
}

fn parse_tmdb_release_dates(
    block: Option<&TmdbReleaseDatesBlock>,
    market_upper: &str,
) -> (MovieReleaseDates, Vec<ContentRating>) {
    let mut theatrical = BTreeSet::new();
    let mut premiere = BTreeSet::new();
    let mut digital = BTreeSet::new();
    let mut physical = BTreeSet::new();
    let mut any_theatrical = BTreeSet::new();
    let mut any_premiere = BTreeSet::new();
    let mut any_digital = BTreeSet::new();
    let mut any_physical = BTreeSet::new();
    let mut any_home_unusable = false;
    let mut content_ratings = Vec::new();

    if let Some(block) = block {
        for country_entry in &block.results {
            let country = country_entry.iso_3166_1.trim().to_ascii_uppercase();
            let in_market = country == market_upper;
            let mut certs = Vec::new();

            for rd in &country_entry.release_dates {
                if let Some(cert) = rd
                    .certification
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                {
                    certs.push(ContentCertification {
                        value: cert.to_string(),
                        source: "tmdb".to_string(),
                        release_type: Some(rd.release_type),
                    });
                }
                let parsed_date = rd.release_date.as_deref().and_then(normalize_iso_date);
                match rd.release_type {
                    1 => {
                        if let Some(date) = parsed_date {
                            if in_market {
                                premiere.insert(date.clone());
                            }
                            any_premiere.insert(date);
                        }
                    }
                    2 | 3 => {
                        if let Some(date) = parsed_date {
                            if in_market {
                                theatrical.insert(date.clone());
                            }
                            any_theatrical.insert(date);
                        }
                    }
                    4 => {
                        if let Some(date) = parsed_date {
                            if in_market {
                                digital.insert(date.clone());
                            }
                            any_digital.insert(date);
                        } else if rd
                            .release_date
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                        {
                            any_home_unusable = true;
                        }
                    }
                    5 => {
                        if let Some(date) = parsed_date {
                            if in_market {
                                physical.insert(date.clone());
                            }
                            any_physical.insert(date);
                        } else if rd
                            .release_date
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                        {
                            any_home_unusable = true;
                        }
                    }
                    _ => {}
                }
            }

            if !certs.is_empty() && !country.is_empty() {
                content_ratings.push(ContentRating {
                    country,
                    certifications: certs,
                    age_rating: None,
                    age_rating_source: None,
                });
            }
        }
    }

    if theatrical.is_empty() {
        theatrical = premiere;
    }
    if any_theatrical.is_empty() {
        any_theatrical = any_premiere;
    }

    (
        MovieReleaseDates {
            market: market_upper.to_string(),
            fetched: true,
            theatrical_dates: theatrical.into_iter().collect(),
            digital_dates: digital.into_iter().collect(),
            physical_dates: physical.into_iter().collect(),
            any_market_theatrical_dates: any_theatrical.into_iter().collect(),
            any_market_digital_dates: any_digital.into_iter().collect(),
            any_market_physical_dates: any_physical.into_iter().collect(),
            any_market_home_dates_unusable: any_home_unusable,
        },
        content_ratings,
    )
}

fn map_tmdb_credits(credits: Option<&TmdbCredits>) -> Vec<TitleCredit> {
    let Some(credits) = credits else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for member in credits.cast.iter().take(MAX_CREDITS_CAST) {
        out.push(TitleCredit {
            kind: "actor".to_string(),
            person_id: member.id.to_string(),
            person_name: member.name.clone(),
            person_original_name: member
                .original_name
                .clone()
                .unwrap_or_else(|| member.name.clone()),
            person_image_url: tmdb_profile_url(member.profile_path.as_deref()),
            person_source: "tmdb".to_string(),
            person_external_id: member.id.to_string(),
            character_name: member.character.clone().unwrap_or_default(),
            language: String::new(),
            billing_order: member.order.unwrap_or(0),
            episode_count: None,
        });
    }
    let mut crew_count = 0usize;
    for member in &credits.crew {
        if crew_count >= MAX_CREDITS_CREW {
            break;
        }
        let kind = match member.job.as_deref().unwrap_or_default() {
            "Director" => "director",
            "Writer" | "Screenplay" | "Creator" => "writer",
            _ => continue,
        };
        out.push(TitleCredit {
            kind: kind.to_string(),
            person_id: member.id.to_string(),
            person_name: member.name.clone(),
            person_original_name: member
                .original_name
                .clone()
                .unwrap_or_else(|| member.name.clone()),
            person_image_url: tmdb_profile_url(member.profile_path.as_deref()),
            person_source: "tmdb".to_string(),
            person_external_id: member.id.to_string(),
            character_name: String::new(),
            language: String::new(),
            billing_order: crew_count as i32,
            episode_count: None,
        });
        crew_count += 1;
    }
    out
}

pub(crate) fn tmdb_tv_detail_to_series(
    detail: TmdbTvDetail,
    season_details: Vec<TmdbSeasonDetail>,
    is_anime: bool,
) -> SeriesMetadata {
    let mut external_ids = vec![ExternalId::with_kind("tmdb", "series", detail.id.to_string())];
    let tvdb_id = detail
        .external_ids
        .as_ref()
        .and_then(|e| e.tvdb_id)
        .filter(|id| *id > 0)
        .unwrap_or(0);
    if tvdb_id > 0 {
        external_ids.push(ExternalId::with_kind("tvdb", "series", tvdb_id.to_string()));
    }
    if let Some(imdb_id) = detail
        .external_ids
        .as_ref()
        .and_then(|e| e.imdb_id.as_deref())
        .and_then(normalize_imdb_id)
    {
        external_ids.push(ExternalId::with_kind("imdb", "series", imdb_id));
    }

    let genres: Vec<String> = detail.genres.into_iter().map(|g| g.name).collect();
    let canonical_tags = genre_canonical_tags(&genres, "tmdb");
    let year = parse_year_from_date(detail.first_air_date.as_deref());
    let network = detail
        .networks
        .into_iter()
        .next()
        .map(|n| n.name)
        .unwrap_or_default();
    let country = detail.origin_country.into_iter().next().unwrap_or_default();
    let runtime_minutes = detail
        .episode_run_time
        .into_iter()
        .find(|r| *r > 0)
        .unwrap_or(0);
    let tagged_aliases: Vec<TaggedAlias> = detail
        .alternative_titles
        .map(|block| {
            block
                .results
                .into_iter()
                .filter_map(|alt| {
                    let title = alt.title.trim();
                    (!title.is_empty()).then(|| TaggedAlias {
                        name: title.to_string(),
                        language: String::new(),
                        country: alt.iso_3166_1.filter(|c| !c.trim().is_empty()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let aliases = tagged_aliases.iter().map(|a| a.name.clone()).collect();
    let seasons = detail
        .seasons
        .into_iter()
        .map(|s| SeasonMetadata {
            tvdb_id: 0,
            tmdb_id: Some(s.id),
            number: s.season_number,
            label: s.name.unwrap_or_default(),
            episode_type: if s.season_number == 0 {
                "specials".to_string()
            } else {
                "official".to_string()
            },
        })
        .collect();
    let mut episodes = Vec::new();
    let mut abs_counter = 0i32;
    let mut sorted_seasons = season_details;
    sorted_seasons.sort_by_key(|s| s.season_number);
    for season in sorted_seasons {
        let mut season_eps = season.episodes;
        season_eps.sort_by_key(|e| e.episode_number);
        for ep in season_eps {
            let contiguous_absolute_number = if ep.season_number > 0 {
                abs_counter += 1;
                Some(abs_counter)
            } else {
                None
            };
            episodes.push(EpisodeMetadata {
                tvdb_id: 0,
                tmdb_id: Some(ep.id),
                episode_number: ep.episode_number,
                name: ep.name.unwrap_or_default(),
                aired: ep.air_date.unwrap_or_default(),
                runtime_minutes: ep.runtime.unwrap_or(runtime_minutes),
                is_filler: false,
                is_recap: false,
                overview: ep.overview.unwrap_or_default(),
                absolute_number: contiguous_absolute_number
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
                contiguous_absolute_number,
                season_number: ep.season_number,
                image_url: tmdb_backdrop_url(ep.still_path.as_deref()).unwrap_or_default(),
            });
        }
    }
    let content_ratings = detail
        .content_ratings
        .map(|cr| {
            cr.results
                .into_iter()
                .filter_map(|entry| {
                    let rating = entry.rating.trim();
                    let country = entry.iso_3166_1.trim().to_ascii_uppercase();
                    (!rating.is_empty() && !country.is_empty()).then(|| ContentRating {
                        country,
                        certifications: vec![ContentCertification {
                            value: rating.to_string(),
                            source: "tmdb".to_string(),
                            release_type: None,
                        }],
                        age_rating: None,
                        age_rating_source: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let ratings = match detail.vote_average.filter(|v| *v > 0.0) {
        Some(avg) => TitleRatingSummary {
            rating: Some(avg),
            rating_sources: vec!["tmdb".to_string()],
            external_ratings: vec![TitleExternalRating {
                source: "tmdb".to_string(),
                value: Some(avg),
                score: Some(avg * 10.0),
                normalized: (avg / 10.0).clamp(0.0, 1.0),
                votes: detail.vote_count.and_then(|v| i32::try_from(v).ok()),
                url: format!("https://www.themoviedb.org/tv/{}", detail.id),
            }],
        },
        None => TitleRatingSummary::default(),
    };
    let slug = normalize_slug(&detail.name);
    let _ = is_anime;

    SeriesMetadata {
        external_ids,
        target_key: Some(format!("tmdb:series:{}", detail.id)),
        smg_id: None,
        primary_source: "tmdb".to_string(),
        tvdb_id,
        tmdb_id: Some(detail.id),
        sort_name: detail.name.clone(),
        name: detail.name,
        slug,
        year,
        content_status: map_tmdb_status(detail.status.as_deref()),
        first_aired: detail.first_air_date.unwrap_or_default(),
        overview: detail.overview.unwrap_or_default(),
        network,
        runtime_minutes,
        poster_url: tmdb_poster_url(detail.poster_path.as_deref()).unwrap_or_default(),
        background_url: tmdb_backdrop_url(detail.backdrop_path.as_deref()),
        original_language: detail.original_language.filter(|l| !l.trim().is_empty()),
        country,
        canonical_tags,
        aliases,
        tagged_aliases,
        seasons,
        episodes,
        anime_mappings: Vec::new(),
        anime_movies: Vec::new(),
        anime_numbering_bridge: None,
        episode_orders: Vec::new(),
        ratings,
        credits: map_tmdb_credits(detail.credits.as_ref()),
        genres,
        content_ratings,
        mdblist: None,
        awards: Vec::new(),
        artworks: Vec::new(),
    }
}

pub(crate) fn is_tmdb_anime_tv(genre_ids: &[i32], original_language: Option<&str>) -> bool {
    genre_ids.contains(&16)
        && original_language
            .map(str::trim)
            .is_some_and(|lang| lang.eq_ignore_ascii_case("ja"))
}

pub(crate) fn movie_summary_to_discovery(movie: TmdbMovieSummary) -> DiscoveryTitle {
    let year = parse_year_from_date(movie.release_date.as_deref());
    let target_key = format!("tmdb:movie:{}", movie.id);
    let vote = movie.vote_average.filter(|v| *v > 0.0);
    let external_ratings = vote
        .map(|avg| {
            vec![TitleExternalRating {
                source: "tmdb".to_string(),
                value: Some(avg),
                score: Some(avg * 10.0),
                normalized: (avg / 10.0).clamp(0.0, 1.0),
                votes: movie.vote_count.and_then(|v| i32::try_from(v).ok()),
                url: format!("https://www.themoviedb.org/movie/{}", movie.id),
            }]
        })
        .unwrap_or_default();
    let popularity = movie.popularity.unwrap_or(0.0);
    DiscoveryTitle {
        target_key: target_key.clone(),
        target_kind: "movie".to_string(),
        resolved: true,
        resolved_title_id: String::new(),
        display_title: movie.title.clone(),
        original_title: movie.original_title.unwrap_or_default(),
        original_language: movie.original_language,
        origin_country: None,
        year,
        poster_path: movie.poster_path.clone().unwrap_or_default(),
        poster_url: tmdb_poster_url(movie.poster_path.as_deref()).unwrap_or_default(),
        background_url: tmdb_backdrop_url(movie.backdrop_path.as_deref()).unwrap_or_default(),
        overview: movie.overview.unwrap_or_default(),
        content_type: "movie".to_string(),
        rating: vote,
        rating_sources: if vote.is_some() {
            vec!["tmdb".to_string()]
        } else {
            Vec::new()
        },
        external_ratings,
        external_ids: vec![DiscoveryExternalId {
            source: "tmdb".to_string(),
            kind: "movie".to_string(),
            id: movie.id.to_string(),
            key: target_key,
        }],
        is_adult: movie.adult,
        sources: vec!["tmdb".to_string()],
        best_source: "tmdb".to_string(),
        rank_score: popularity,
        base_rank: Some(popularity),
        ..Default::default()
    }
}

pub(crate) fn tv_summary_to_discovery(tv: TmdbTvSummary, force_anime: bool) -> DiscoveryTitle {
    let year = parse_year_from_date(tv.first_air_date.as_deref());
    let target_key = format!("tmdb:series:{}", tv.id);
    let content_type = if force_anime || is_tmdb_anime_tv(&tv.genre_ids, tv.original_language.as_deref()) {
        "anime"
    } else {
        "series"
    };
    let vote = tv.vote_average.filter(|v| *v > 0.0);
    let external_ratings = vote
        .map(|avg| {
            vec![TitleExternalRating {
                source: "tmdb".to_string(),
                value: Some(avg),
                score: Some(avg * 10.0),
                normalized: (avg / 10.0).clamp(0.0, 1.0),
                votes: tv.vote_count.and_then(|v| i32::try_from(v).ok()),
                url: format!("https://www.themoviedb.org/tv/{}", tv.id),
            }]
        })
        .unwrap_or_default();
    let popularity = tv.popularity.unwrap_or(0.0);
    let origin_country = tv.origin_country.into_iter().next();
    DiscoveryTitle {
        target_key: target_key.clone(),
        target_kind: "series".to_string(),
        resolved: true,
        resolved_title_id: String::new(),
        display_title: tv.name,
        original_title: tv.original_name.unwrap_or_default(),
        original_language: tv.original_language,
        origin_country,
        year,
        poster_path: tv.poster_path.clone().unwrap_or_default(),
        poster_url: tmdb_poster_url(tv.poster_path.as_deref()).unwrap_or_default(),
        background_url: tmdb_backdrop_url(tv.backdrop_path.as_deref()).unwrap_or_default(),
        overview: tv.overview.unwrap_or_default(),
        content_type: content_type.to_string(),
        rating: vote,
        rating_sources: if vote.is_some() {
            vec!["tmdb".to_string()]
        } else {
            Vec::new()
        },
        external_ratings,
        external_ids: vec![DiscoveryExternalId {
            source: "tmdb".to_string(),
            kind: "series".to_string(),
            id: tv.id.to_string(),
            key: target_key,
        }],
        is_adult: tv.adult,
        sources: vec!["tmdb".to_string()],
        best_source: "tmdb".to_string(),
        rank_score: popularity,
        base_rank: Some(popularity),
        ..Default::default()
    }
}

pub(crate) fn multi_item_to_discovery(item: TmdbMultiItem) -> Option<DiscoveryTitle> {
    match item.media_type.as_deref() {
        Some("movie") => Some(movie_summary_to_discovery(TmdbMovieSummary {
            id: item.id,
            title: item.title.or(item.name)?,
            original_title: item.original_title.or(item.original_name),
            overview: item.overview,
            poster_path: item.poster_path,
            backdrop_path: item.backdrop_path,
            release_date: item.release_date,
            original_language: item.original_language,
            popularity: item.popularity,
            vote_average: item.vote_average,
            vote_count: item.vote_count,
            adult: item.adult,
        })),
        Some("tv") => Some(tv_summary_to_discovery(
            TmdbTvSummary {
                id: item.id,
                name: item.name.or(item.title)?,
                original_name: item.original_name.or(item.original_title),
                overview: item.overview,
                poster_path: item.poster_path,
                backdrop_path: item.backdrop_path,
                first_air_date: item.first_air_date,
                original_language: item.original_language,
                origin_country: item.origin_country,
                genre_ids: item.genre_ids,
                popularity: item.popularity,
                vote_average: item.vote_average,
                vote_count: item.vote_count,
                adult: item.adult,
            },
            false,
        )),
        _ => None,
    }
}

#[derive(Deserialize)]
struct TmdbPagedResponse<T> {
    #[serde(default = "Vec::new")]
    results: Vec<T>,
}

impl<T> Default for TmdbPagedResponse<T> {
    fn default() -> Self {
        Self {
            results: Vec::new(),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct TmdbMovieSummary {
    pub(crate) id: i64,
    #[serde(default)]
    pub(crate) title: String,
    pub(crate) original_title: Option<String>,
    pub(crate) overview: Option<String>,
    pub(crate) poster_path: Option<String>,
    pub(crate) backdrop_path: Option<String>,
    pub(crate) release_date: Option<String>,
    pub(crate) original_language: Option<String>,
    pub(crate) popularity: Option<f64>,
    pub(crate) vote_average: Option<f64>,
    pub(crate) vote_count: Option<i64>,
    #[serde(default)]
    pub(crate) adult: bool,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct TmdbTvSummary {
    pub(crate) id: i64,
    #[serde(default)]
    pub(crate) name: String,
    pub(crate) original_name: Option<String>,
    pub(crate) overview: Option<String>,
    pub(crate) poster_path: Option<String>,
    pub(crate) backdrop_path: Option<String>,
    pub(crate) first_air_date: Option<String>,
    pub(crate) original_language: Option<String>,
    #[serde(default)]
    pub(crate) origin_country: Vec<String>,
    #[serde(default)]
    pub(crate) genre_ids: Vec<i32>,
    pub(crate) popularity: Option<f64>,
    pub(crate) vote_average: Option<f64>,
    pub(crate) vote_count: Option<i64>,
    #[serde(default)]
    pub(crate) adult: bool,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct TmdbMultiItem {
    pub(crate) id: i64,
    pub(crate) media_type: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) original_title: Option<String>,
    pub(crate) original_name: Option<String>,
    pub(crate) overview: Option<String>,
    pub(crate) poster_path: Option<String>,
    pub(crate) backdrop_path: Option<String>,
    pub(crate) release_date: Option<String>,
    pub(crate) first_air_date: Option<String>,
    pub(crate) original_language: Option<String>,
    #[serde(default)]
    pub(crate) origin_country: Vec<String>,
    #[serde(default)]
    pub(crate) genre_ids: Vec<i32>,
    pub(crate) popularity: Option<f64>,
    pub(crate) vote_average: Option<f64>,
    pub(crate) vote_count: Option<i64>,
    #[serde(default)]
    pub(crate) adult: bool,
}

#[derive(Deserialize)]
struct TmdbMovieDetail {
    id: i64,
    #[serde(default)]
    title: String,
    overview: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    release_date: Option<String>,
    original_language: Option<String>,
    runtime: Option<i32>,
    status: Option<String>,
    imdb_id: Option<String>,
    popularity: Option<f64>,
    vote_average: Option<f64>,
    vote_count: Option<i64>,
    #[serde(default)]
    genres: Vec<TmdbNamed>,
    #[serde(default)]
    production_companies: Vec<TmdbNamed>,
    belongs_to_collection: Option<TmdbCollectionRef>,
    release_dates: Option<TmdbReleaseDatesBlock>,
    credits: Option<TmdbCredits>,
    external_ids: Option<TmdbExternalIds>,
}

#[derive(Deserialize)]
struct TmdbCollectionRef {
    id: i32,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct TmdbNamed {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct TmdbReleaseDatesBlock {
    #[serde(default)]
    results: Vec<TmdbCountryReleaseDates>,
}

#[derive(Deserialize)]
struct TmdbCountryReleaseDates {
    #[serde(default)]
    iso_3166_1: String,
    #[serde(default)]
    release_dates: Vec<TmdbReleaseDateEntry>,
}

#[derive(Deserialize)]
struct TmdbReleaseDateEntry {
    certification: Option<String>,
    release_date: Option<String>,
    #[serde(default, rename = "type")]
    release_type: i32,
}

#[derive(Deserialize)]
struct TmdbCredits {
    #[serde(default)]
    cast: Vec<TmdbCastMember>,
    #[serde(default)]
    crew: Vec<TmdbCrewMember>,
}

#[derive(Deserialize)]
struct TmdbCastMember {
    id: i64,
    #[serde(default)]
    name: String,
    original_name: Option<String>,
    character: Option<String>,
    profile_path: Option<String>,
    order: Option<i32>,
}

#[derive(Deserialize)]
struct TmdbCrewMember {
    id: i64,
    #[serde(default)]
    name: String,
    original_name: Option<String>,
    job: Option<String>,
    profile_path: Option<String>,
}

#[derive(Default, Deserialize)]
pub(crate) struct TmdbExternalIds {
    pub(crate) imdb_id: Option<String>,
    pub(crate) tvdb_id: Option<i64>,
}

#[derive(Deserialize)]
pub(crate) struct TmdbTvDetail {
    pub(crate) id: i64,
    #[serde(default)]
    name: String,
    overview: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    first_air_date: Option<String>,
    original_language: Option<String>,
    #[serde(default)]
    origin_country: Vec<String>,
    #[serde(default)]
    episode_run_time: Vec<i32>,
    status: Option<String>,
    vote_average: Option<f64>,
    vote_count: Option<i64>,
    #[serde(default)]
    genres: Vec<TmdbNamed>,
    #[serde(default)]
    networks: Vec<TmdbNamed>,
    #[serde(default)]
    pub(crate) seasons: Vec<TmdbSeasonSummary>,
    external_ids: Option<TmdbExternalIds>,
    content_ratings: Option<TmdbTvContentRatings>,
    credits: Option<TmdbCredits>,
    alternative_titles: Option<TmdbTvAlternativeTitles>,
}

#[derive(Deserialize)]
pub(crate) struct TmdbSeasonSummary {
    id: i64,
    pub(crate) season_number: i32,
    name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct TmdbSeasonDetail {
    season_number: i32,
    #[serde(default)]
    episodes: Vec<TmdbEpisodeDetail>,
}

#[derive(Deserialize)]
struct TmdbEpisodeDetail {
    id: i64,
    episode_number: i32,
    season_number: i32,
    name: Option<String>,
    air_date: Option<String>,
    runtime: Option<i32>,
    overview: Option<String>,
    still_path: Option<String>,
}

#[derive(Deserialize)]
struct TmdbTvContentRatings {
    #[serde(default)]
    results: Vec<TmdbTvContentRating>,
}

#[derive(Deserialize)]
struct TmdbTvContentRating {
    #[serde(default)]
    iso_3166_1: String,
    #[serde(default)]
    rating: String,
}

#[derive(Deserialize)]
struct TmdbTvAlternativeTitles {
    #[serde(default)]
    results: Vec<TmdbTvAlternativeTitle>,
}

#[derive(Deserialize)]
struct TmdbTvAlternativeTitle {
    iso_3166_1: Option<String>,
    #[serde(default)]
    title: String,
}

#[derive(Default, Deserialize)]
pub(crate) struct TmdbFindResponse {
    #[serde(default)]
    pub(crate) movie_results: Vec<TmdbMovieSummary>,
    #[serde(default)]
    pub(crate) tv_results: Vec<TmdbTvSummary>,
}

#[derive(Deserialize)]
pub(crate) struct TmdbCollectionDetail {
    pub(crate) id: i32,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) parts: Vec<TmdbMovieSummary>,
}
