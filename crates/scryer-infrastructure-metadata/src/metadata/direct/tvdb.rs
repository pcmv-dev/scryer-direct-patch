use std::time::{Duration, Instant};

use reqwest::StatusCode;
use scryer_application::{
    AppError, AppResult, ContentCertification, ContentRating, EpisodeMetadata, MovieMetadata,
    RichMetadataSearchItem, SeasonMetadata, SeriesMetadata, TitleCredit, TitleRatingSummary,
};
use scryer_domain::{
    AnimeNumberingBridge, EpisodeOrderEntry, EpisodeOrderSet, ExternalId, NumberingBridgeSource,
    TaggedAlias, numbering_bridge_from_episode_orders,
};
use scryer_outbound_http::{HostRpsProfile, OutboundHttpClient, RequestPolicy};
use serde::{Deserialize, Deserializer, Serialize};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

use super::config::{
    DEFAULT_TVDB_IMAGE_BASE, genre_canonical_tags, iso639_2_to_tvdb_code, map_tvdb_status,
    normalize_imdb_id, normalize_slug, parse_positive_i64, parse_year_from_date,
};
use crate::metadata::response_body::read_response_body_preview;

const TVDB_RPS_LIMIT: HostRpsProfile = HostRpsProfile::limited(15.0, 20);
const TVDB_TOKEN_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const TVDB_MAX_EPISODE_PAGES: usize = 50;

#[derive(Debug)]
pub(crate) enum TvdbError {
    NotFound,
    Other(AppError),
}

impl From<TvdbError> for AppError {
    fn from(value: TvdbError) -> Self {
        match value {
            TvdbError::NotFound => AppError::Repository("TVDB resource not found".into()),
            TvdbError::Other(err) => err,
        }
    }
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

pub(crate) struct TvdbClient {
    http: OutboundHttpClient,
    base_url: String,
    api_key: String,
    pin: Option<String>,
    token: Mutex<Option<CachedToken>>,
}

impl TvdbClient {
    pub(crate) fn new(
        http: OutboundHttpClient,
        base_url: String,
        api_key: String,
        pin: Option<String>,
    ) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            pin,
            token: Mutex::new(None),
        }
    }

    async fn bearer_token(&self, force_refresh: bool) -> AppResult<String> {
        let mut guard = self.token.lock().await;
        if !force_refresh
            && let Some(ref cached) = *guard
            && cached.expires_at > Instant::now()
        {
            return Ok(cached.value.clone());
        }

        let url = format!("{}/login", self.base_url);
        let payload = TvdbLoginRequest {
            apikey: self.api_key.clone(),
            pin: self.pin.clone(),
        };
        let client = self.http.client().clone();
        let policy = RequestPolicy::no_retry("direct_tvdb", "login")
            .with_host_rps_limit("tvdb", TVDB_RPS_LIMIT);

        let response = self
            .http
            .send_async(policy, || {
                let client = client.clone();
                let url = url.clone();
                let payload = payload.clone();
                async move { Ok::<_, AppError>(client.post(url).json(&payload)) }
            })
            .await
            .map_err(|err| AppError::Repository(format!("TVDB login request failed: {err:?}")))?;

        if !response.status().is_success() {
            let status = response.status();
            let preview = read_response_body_preview(response, "tvdb_login")
                .await
                .map(|p| p.escaped_text())
                .unwrap_or_default();
            return Err(AppError::Repository(format!(
                "TVDB login failed (HTTP {status}): {preview}"
            )));
        }

        let body: TvdbEnvelope<TvdbLoginData> = response
            .json()
            .await
            .map_err(|err| AppError::Repository(format!("TVDB login decode failed: {err}")))?;
        if body.data.token.trim().is_empty() {
            return Err(AppError::Repository(
                "TVDB login returned empty token".into(),
            ));
        }

        let token = body.data.token;
        *guard = Some(CachedToken {
            value: token.clone(),
            expires_at: Instant::now() + TVDB_TOKEN_TTL,
        });
        Ok(token)
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        label: &'static str,
        params: &[(&str, String)],
    ) -> Result<T, TvdbError> {
        self.get_json_envelope(path, label, params)
            .await
            .map(|envelope| envelope.data)
    }

    async fn get_json_envelope<T: DeserializeOwned>(
        &self,
        path: &str,
        label: &'static str,
        params: &[(&str, String)],
    ) -> Result<TvdbEnvelope<T>, TvdbError> {
        for attempt in 0..2u8 {
            let token = self
                .bearer_token(attempt > 0)
                .await
                .map_err(TvdbError::Other)?;
            let url = format!("{}{path}", self.base_url);
            let client = self.http.client().clone();
            let policy = RequestPolicy::safe_read("direct_tvdb", label)
                .with_host_rps_limit("tvdb", TVDB_RPS_LIMIT);

            let response = self
                .http
                .send_async(policy, || {
                    let client = client.clone();
                    let url = url.clone();
                    let params = params.to_vec();
                    let token = token.clone();
                    async move {
                        Ok::<_, AppError>(client.get(url).query(&params).bearer_auth(token))
                    }
                })
                .await
                .map_err(|err| {
                    TvdbError::Other(AppError::Repository(format!(
                        "TVDB {label} request failed: {err:?}"
                    )))
                })?;

            if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                continue;
            }
            if response.status() == StatusCode::NOT_FOUND {
                return Err(TvdbError::NotFound);
            }
            if !response.status().is_success() {
                let status = response.status();
                let preview = read_response_body_preview(response, label)
                    .await
                    .map(|p| p.escaped_text())
                    .unwrap_or_default();
                return Err(TvdbError::Other(AppError::Repository(format!(
                    "TVDB {label} failed (HTTP {status}): {preview}"
                ))));
            }

            let envelope: TvdbEnvelope<T> = response.json().await.map_err(|err| {
                TvdbError::Other(AppError::Repository(format!(
                    "TVDB {label} decode failed: {err}"
                )))
            })?;
            return Ok(envelope);
        }

        Err(TvdbError::Other(AppError::Repository(format!(
            "TVDB {label} failed after token refresh"
        ))))
    }

    pub(crate) async fn search(
        &self,
        query: &str,
        type_hint: &str,
        year: Option<i32>,
        language: &str,
        limit: usize,
    ) -> AppResult<Vec<RichMetadataSearchItem>> {
        let mut params = vec![
            ("query", query.to_string()),
            ("type", type_hint.to_string()),
            ("limit", limit.clamp(1, 50).to_string()),
        ];
        if let Some(year) = year.filter(|y| *y > 0) {
            params.push(("year", year.to_string()));
        }
        let items: Vec<TvdbSearchResult> = self.get_json("/search", "search", &params).await?;
        let tvdb_lang = iso639_2_to_tvdb_code(language);
        Ok(items
            .into_iter()
            .take(limit)
            .filter_map(|item| search_result_to_item(item, type_hint, tvdb_lang))
            .collect())
    }

    pub(crate) async fn search_remote_id(
        &self,
        remote_id: &str,
    ) -> AppResult<Vec<TvdbRemoteIdMatch>> {
        let path = format!("/search/remoteid/{remote_id}");
        self.get_json(&path, "search_remote_id", &[])
            .await
            .or_else(|err| match err {
                TvdbError::NotFound => Ok(Vec::new()),
                TvdbError::Other(e) => Err(e),
            })
    }

    pub(crate) async fn get_series_extended(
        &self,
        tvdb_id: i64,
    ) -> Result<TvdbSeriesExtended, TvdbError> {
        let path = format!("/series/{tvdb_id}/extended");
        self.get_json(
            &path,
            "series_extended",
            &[
                ("meta", "translations".to_string()),
                ("short", "false".to_string()),
            ],
        )
        .await
    }

    pub(crate) async fn get_series_episodes(
        &self,
        tvdb_id: i64,
        season_type: &str,
        language: Option<&str>,
    ) -> Result<Vec<TvdbEpisodeRecord>, TvdbError> {
        let path = match language.map(iso639_2_to_tvdb_code) {
            Some(lang) if !lang.is_empty() => {
                format!("/series/{tvdb_id}/episodes/{season_type}/{lang}")
            }
            _ => format!("/series/{tvdb_id}/episodes/{season_type}"),
        };
        let mut all_episodes = Vec::new();
        for page in 0..TVDB_MAX_EPISODE_PAGES {
            let params = vec![("page", page.to_string())];
            let envelope = match self
                .get_json_envelope::<TvdbSeriesEpisodesData>(&path, "series_episodes", &params)
                .await
            {
                Ok(env) => env,
                Err(TvdbError::NotFound) if page == 0 => break,
                Err(other) => return Err(other),
            };
            let count = envelope.data.episodes.len();
            all_episodes.extend(envelope.data.episodes);
            let has_next = match envelope.links {
                Some(links) => links.next.as_deref().is_some_and(|n| !n.trim().is_empty()),
                None => count >= 100,
            };
            if count == 0 || !has_next {
                break;
            }
        }
        Ok(all_episodes)
    }

    pub(crate) async fn get_movie_extended(
        &self,
        tvdb_id: i64,
    ) -> Result<TvdbMovieExtended, TvdbError> {
        let path = format!("/movies/{tvdb_id}/extended");
        self.get_json(
            &path,
            "movie_extended",
            &[
                ("meta", "translations".to_string()),
                ("short", "false".to_string()),
            ],
        )
        .await
    }

    pub(crate) async fn build_series_metadata(
        &self,
        tvdb_id: i64,
        language: &str,
        include_episodes: bool,
        include_episode_orders: bool,
    ) -> Result<SeriesMetadata, TvdbError> {
        let extended = self.get_series_extended(tvdb_id).await?;
        let episodes = if include_episodes {
            self.get_series_episodes(tvdb_id, "default", Some(language))
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut episode_orders = Vec::new();
        let mut anime_numbering_bridge = None;
        if include_episode_orders {
            let official_entries: Vec<EpisodeOrderEntry> = episodes
                .iter()
                .map(|ep| EpisodeOrderEntry {
                    tvdb_id: ep.id,
                    season_number: ep.season_number,
                    episode_number: ep.number,
                    absolute_number: ep.absolute_number,
                    contiguous_absolute_number: None,
                    name: ep.name.clone().unwrap_or_default(),
                })
                .collect();
            if !official_entries.is_empty() {
                episode_orders.push(EpisodeOrderSet {
                    season_type: "official".to_string(),
                    entries: official_entries.clone(),
                });
            }

            let available_types: Vec<String> = extended
                .season_types
                .iter()
                .map(|st| st.season_type.trim().to_ascii_lowercase())
                .filter(|t| matches!(t.as_str(), "dvd" | "absolute" | "alternate"))
                .collect();
            for order_name in available_types {
                let order_eps = self
                    .get_series_episodes(tvdb_id, &order_name, Some(language))
                    .await
                    .unwrap_or_default();
                if order_eps.is_empty() {
                    continue;
                }
                let entries: Vec<EpisodeOrderEntry> = order_eps
                    .iter()
                    .enumerate()
                    .map(|(idx, ep)| EpisodeOrderEntry {
                        tvdb_id: ep.id,
                        season_number: ep.season_number,
                        episode_number: ep.number,
                        absolute_number: ep.absolute_number,
                        contiguous_absolute_number: if order_name == "absolute" {
                            Some((idx + 1) as i32)
                        } else {
                            None
                        },
                        name: ep.name.clone().unwrap_or_default(),
                    })
                    .collect();
                if anime_numbering_bridge.is_none()
                    && !official_entries.is_empty()
                    && matches!(order_name.as_str(), "alternate" | "dvd")
                {
                    let source = if order_name == "dvd" {
                        NumberingBridgeSource::TvdbDvd
                    } else {
                        NumberingBridgeSource::TvdbAlternate
                    };
                    anime_numbering_bridge =
                        numbering_bridge_from_episode_orders(&official_entries, &entries, source);
                }
                episode_orders.push(EpisodeOrderSet {
                    season_type: order_name,
                    entries,
                });
            }
        }

        Ok(map_tvdb_series_to_metadata(
            extended,
            episodes,
            episode_orders,
            anime_numbering_bridge,
            language,
        ))
    }
}

pub(crate) fn normalize_tvdb_image_url(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let upgraded = if let Some(rest) = trimmed.strip_prefix("http://") {
            format!("https://{rest}")
        } else {
            trimmed.to_string()
        };
        Some(upgraded)
    } else if trimmed.starts_with('/') {
        Some(format!("{DEFAULT_TVDB_IMAGE_BASE}{trimmed}"))
    } else {
        Some(format!("{DEFAULT_TVDB_IMAGE_BASE}/{trimmed}"))
    }
}

fn search_result_to_item(
    item: TvdbSearchResult,
    default_type: &str,
    tvdb_lang: &str,
) -> Option<RichMetadataSearchItem> {
    let tvdb_id = item
        .tvdb_id
        .as_deref()
        .and_then(parse_positive_i64)
        .or_else(|| {
            item.id
                .as_deref()
                .and_then(|raw| raw.rsplit('-').next())
                .and_then(parse_positive_i64)
        })?;
    let name = item
        .translations
        .as_ref()
        .and_then(|m| m.get(tvdb_lang))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| item.name.clone().filter(|n| !n.trim().is_empty()))
        .unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    let overview = item
        .overviews
        .as_ref()
        .and_then(|m| m.get(tvdb_lang))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| item.overview.filter(|o| !o.trim().is_empty()));
    let kind = item
        .result_type
        .as_deref()
        .map(|t| {
            if t.eq_ignore_ascii_case("movie") {
                "movie"
            } else {
                "series"
            }
        })
        .unwrap_or(default_type);
    let mut external_ids = vec![ExternalId::with_kind("tvdb", kind, tvdb_id.to_string())];
    let (imdb_id, tmdb_id) = extract_remote_ids(&item.remote_ids);
    if let Some(ref imdb) = imdb_id {
        external_ids.push(ExternalId::with_kind("imdb", kind, imdb.clone()));
    }
    if let Some(tmdb) = tmdb_id {
        external_ids.push(ExternalId::with_kind("tmdb", kind, tmdb.to_string()));
    }
    let year = item
        .year
        .as_deref()
        .and_then(|y| y.trim().parse::<i32>().ok())
        .filter(|y| *y > 0)
        .or_else(|| parse_year_from_date(item.first_air_time.as_deref()));

    Some(RichMetadataSearchItem {
        tvdb_id: tvdb_id.to_string(),
        smg_id: None,
        primary_source: Some("tvdb".to_string()),
        external_ids,
        slug: item
            .slug
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let s = normalize_slug(&name);
                (!s.is_empty()).then_some(s)
            }),
        name,
        imdb_id,
        type_hint: Some(kind.to_string()),
        year,
        status: item.status.map(|s| map_tvdb_status(Some(&s))),
        overview,
        popularity: None,
        poster_url: normalize_tvdb_image_url(
            item.image_url.as_deref().or(item.thumbnail.as_deref()),
        ),
        language: item.primary_language.filter(|l| !l.trim().is_empty()),
        runtime_minutes: None,
        sort_title: None,
    })
}

pub(crate) fn extract_remote_ids(remote_ids: &[TvdbRemoteId]) -> (Option<String>, Option<i64>) {
    let mut imdb_id = None;
    let mut tmdb_id = None;
    for remote in remote_ids {
        let source = remote
            .source_name
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if (source == "imdb" || remote.remote_type == Some(2))
            && imdb_id.is_none()
        {
            imdb_id = normalize_imdb_id(&remote.id);
        } else if (source.contains("themoviedb") || source == "tmdb" || remote.remote_type == Some(12))
            && tmdb_id.is_none()
        {
            tmdb_id = parse_positive_i64(&remote.id);
        }
    }
    (imdb_id, tmdb_id)
}

fn pick_translation(
    translations: Option<&Vec<TvdbTranslation>>,
    lang_code: &str,
    field: impl Fn(&TvdbTranslation) -> Option<&str>,
) -> Option<String> {
    let list = translations?;
    list.iter()
        .find(|t| t.language.eq_ignore_ascii_case(lang_code))
        .and_then(|t| field(t))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn map_tvdb_series_to_metadata(
    extended: TvdbSeriesExtended,
    episodes: Vec<TvdbEpisodeRecord>,
    episode_orders: Vec<EpisodeOrderSet>,
    anime_numbering_bridge: Option<AnimeNumberingBridge>,
    language: &str,
) -> SeriesMetadata {
    let tvdb_lang = iso639_2_to_tvdb_code(language);
    let name = pick_translation(
        extended.translations.as_ref().and_then(|t| t.name_translations.as_ref()),
        tvdb_lang,
        |t| t.name.as_deref(),
    )
    .unwrap_or_else(|| extended.name.clone());
    let overview = pick_translation(
        extended
            .translations
            .as_ref()
            .and_then(|t| t.overview_translations.as_ref()),
        tvdb_lang,
        |t| t.overview.as_deref(),
    )
    .or(extended.overview.clone())
    .unwrap_or_default();

    let (imdb_id, tmdb_id) = extract_remote_ids(&extended.remote_ids);
    let mut external_ids = vec![ExternalId::with_kind(
        "tvdb",
        "series",
        extended.id.to_string(),
    )];
    if let Some(tmdb) = tmdb_id {
        external_ids.push(ExternalId::with_kind("tmdb", "series", tmdb.to_string()));
    }
    if let Some(imdb) = imdb_id {
        external_ids.push(ExternalId::with_kind("imdb", "series", imdb));
    }

    let poster_url = normalize_tvdb_image_url(extended.image.as_deref())
        .or_else(|| {
            extended
                .artworks
                .iter()
                .filter(|a| a.artwork_type == Some(2))
                .max_by(|a, b| a.score.unwrap_or(0.0).total_cmp(&b.score.unwrap_or(0.0)))
                .and_then(|a| normalize_tvdb_image_url(a.image.as_deref()))
        })
        .unwrap_or_default();
    let background_url = extended
        .artworks
        .iter()
        .filter(|a| a.artwork_type == Some(3))
        .max_by(|a, b| a.score.unwrap_or(0.0).total_cmp(&b.score.unwrap_or(0.0)))
        .and_then(|a| normalize_tvdb_image_url(a.image.as_deref()));

    let genres: Vec<String> = extended.genres.into_iter().map(|g| g.name).collect();
    let canonical_tags = genre_canonical_tags(&genres, "tvdb");
    let tagged_aliases: Vec<TaggedAlias> = extended
        .aliases
        .into_iter()
        .filter_map(|alias| {
            let trimmed = alias.name.trim();
            (!trimmed.is_empty()).then(|| TaggedAlias {
                name: trimmed.to_string(),
                language: alias.language.unwrap_or_default(),
                country: None,
            })
        })
        .collect();
    let aliases = tagged_aliases.iter().map(|a| a.name.clone()).collect();

    let mut seasons: Vec<SeasonMetadata> = extended
        .seasons
        .into_iter()
        .filter(|s| {
            s.season_type
                .as_ref()
                .is_none_or(|st| st.season_type.eq_ignore_ascii_case("official") || st.id == Some(1))
        })
        .map(|s| SeasonMetadata {
            tvdb_id: s.id,
            tmdb_id: None,
            number: s.number,
            label: s.name.unwrap_or_default(),
            episode_type: if s.number == 0 {
                "specials".to_string()
            } else {
                "official".to_string()
            },
        })
        .collect();
    seasons.sort_by_key(|s| s.number);

    let default_runtime = extended.average_runtime.unwrap_or(0);
    let mut mapped_episodes = Vec::with_capacity(episodes.len());
    let mut sorted_eps = episodes;
    sorted_eps.sort_by_key(|e| (e.season_number.unwrap_or(0), e.number.unwrap_or(0)));
    let mut abs_counter = 0i32;
    for ep in sorted_eps {
        let season_number = ep.season_number.unwrap_or(0);
        let episode_number = ep.number.unwrap_or(0);
        let contiguous_absolute_number = if season_number > 0 {
            abs_counter += 1;
            Some(abs_counter)
        } else {
            None
        };
        mapped_episodes.push(EpisodeMetadata {
            tvdb_id: ep.id,
            tmdb_id: None,
            episode_number,
            name: ep.name.unwrap_or_default(),
            aired: ep.aired.unwrap_or_default(),
            runtime_minutes: ep.runtime.unwrap_or(default_runtime),
            is_filler: false,
            is_recap: false,
            overview: ep.overview.unwrap_or_default(),
            absolute_number: ep
                .absolute_number
                .filter(|n| *n > 0)
                .map(|n| n.to_string())
                .unwrap_or_default(),
            contiguous_absolute_number,
            season_number,
            image_url: normalize_tvdb_image_url(ep.image.as_deref()).unwrap_or_default(),
        });
    }

    let content_ratings = extended
        .content_ratings
        .into_iter()
        .filter_map(|cr| {
            let name = cr.name.trim();
            let country = cr.country.trim().to_ascii_uppercase();
            (!name.is_empty() && !country.is_empty()).then(|| ContentRating {
                country,
                certifications: vec![ContentCertification {
                    value: name.to_string(),
                    source: "tvdb".to_string(),
                    release_type: None,
                }],
                age_rating: None,
                age_rating_source: None,
            })
        })
        .collect();

    let credits = extended
        .characters
        .into_iter()
        .take(30)
        .filter_map(|ch| {
            let person_name = ch.person_name?.trim().to_string();
            if person_name.is_empty() {
                return None;
            }
            Some(TitleCredit {
                kind: "actor".to_string(),
                person_id: ch.people_id.map(|id| id.to_string()).unwrap_or_default(),
                person_original_name: person_name.clone(),
                person_name,
                person_image_url: normalize_tvdb_image_url(ch.person_img_url.as_deref())
                    .unwrap_or_default(),
                person_source: "tvdb".to_string(),
                person_external_id: ch.people_id.map(|id| id.to_string()).unwrap_or_default(),
                character_name: ch.name.unwrap_or_default(),
                language: String::new(),
                billing_order: ch.sort.unwrap_or(0),
                episode_count: None,
            })
        })
        .collect();

    let year = extended
        .year
        .as_deref()
        .and_then(|y| y.trim().parse::<i32>().ok())
        .filter(|y| *y > 0)
        .or_else(|| parse_year_from_date(extended.first_aired.as_deref()));

    let network = extended
        .original_network
        .or(extended.latest_network)
        .map(|n| n.name)
        .unwrap_or_default();

    let slug = extended
        .slug
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| normalize_slug(&name));

    SeriesMetadata {
        external_ids,
        target_key: Some(format!("tvdb:series:{}", extended.id)),
        smg_id: None,
        primary_source: "tvdb".to_string(),
        tvdb_id: extended.id,
        tmdb_id,
        sort_name: name.clone(),
        name,
        slug,
        year,
        content_status: map_tvdb_status(extended.status.and_then(|s| s.name).as_deref()),
        first_aired: extended.first_aired.unwrap_or_default(),
        overview,
        network,
        runtime_minutes: default_runtime,
        poster_url,
        background_url,
        original_language: extended.original_language.filter(|l| !l.trim().is_empty()),
        country: extended.original_country.unwrap_or_default(),
        canonical_tags,
        aliases,
        tagged_aliases,
        seasons,
        episodes: mapped_episodes,
        anime_mappings: Vec::new(),
        anime_movies: Vec::new(),
        anime_numbering_bridge,
        episode_orders,
        ratings: TitleRatingSummary::default(),
        credits,
        genres,
        content_ratings,
        mdblist: None,
        awards: Vec::new(),
        artworks: Vec::new(),
    }
}

pub(crate) fn map_tvdb_movie_to_metadata(
    extended: TvdbMovieExtended,
    language: &str,
) -> MovieMetadata {
    let tvdb_lang = iso639_2_to_tvdb_code(language);
    let name = pick_translation(
        extended.translations.as_ref().and_then(|t| t.name_translations.as_ref()),
        tvdb_lang,
        |t| t.name.as_deref(),
    )
    .unwrap_or_else(|| extended.name.clone());
    let overview = pick_translation(
        extended
            .translations
            .as_ref()
            .and_then(|t| t.overview_translations.as_ref()),
        tvdb_lang,
        |t| t.overview.as_deref(),
    )
    .unwrap_or_default();

    let (imdb_id, tmdb_id) = extract_remote_ids(&extended.remote_ids);
    let imdb_str = imdb_id.unwrap_or_default();
    let mut external_ids = vec![ExternalId::with_kind(
        "tvdb",
        "movie",
        extended.id.to_string(),
    )];
    if let Some(tmdb) = tmdb_id {
        external_ids.push(ExternalId::with_kind("tmdb", "movie", tmdb.to_string()));
    }
    if !imdb_str.is_empty() {
        external_ids.push(ExternalId::with_kind("imdb", "movie", imdb_str.clone()));
    }

    let genres: Vec<String> = extended.genres.into_iter().map(|g| g.name).collect();
    let canonical_tags = genre_canonical_tags(&genres, "tvdb");
    let year = extended
        .year
        .as_deref()
        .and_then(|y| y.trim().parse::<i32>().ok())
        .filter(|y| *y > 0)
        .or_else(|| parse_year_from_date(extended.first_release.as_ref().and_then(|r| r.date.as_deref())));
    let poster_url = normalize_tvdb_image_url(extended.image.as_deref()).unwrap_or_default();
    let background_url = extended
        .artworks
        .iter()
        .filter(|a| a.artwork_type == Some(15) || a.artwork_type == Some(3))
        .max_by(|a, b| a.score.unwrap_or(0.0).total_cmp(&b.score.unwrap_or(0.0)))
        .and_then(|a| normalize_tvdb_image_url(a.image.as_deref()));
    let slug = extended
        .slug
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| normalize_slug(&name));

    MovieMetadata {
        external_ids,
        target_key: Some(format!("tvdb:movie:{}", extended.id)),
        smg_id: None,
        primary_source: "tvdb".to_string(),
        tvdb_id: Some(extended.id),
        sort_title: name.clone(),
        name,
        slug,
        year,
        content_status: map_tvdb_status(extended.status.and_then(|s| s.name).as_deref()),
        overview,
        poster_url,
        background_url,
        language: language.to_string(),
        original_language: extended.original_language.filter(|l| !l.trim().is_empty()),
        runtime_minutes: extended.runtime.unwrap_or(0),
        imdb_id: imdb_str,
        tmdb_id,
        popularity: None,
        anidb_id: None,
        canonical_tags,
        studio: String::new(),
        tmdb_release_date: extended.first_release.and_then(|r| r.date),
        movie_release_dates: None,
        ratings: TitleRatingSummary::default(),
        credits: Vec::new(),
        genres,
        content_ratings: Vec::new(),
        mdblist: None,
        awards: Vec::new(),
        artworks: Vec::new(),
        tmdb_vote_average: None,
        tmdb_vote_count: None,
    }
}

fn deserialize_opt_string_flexible<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::String(s)) => Some(s),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}

#[derive(Clone, Serialize)]
struct TvdbLoginRequest {
    apikey: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pin: Option<String>,
}

#[derive(Deserialize)]
struct TvdbEnvelope<T> {
    data: T,
    #[serde(default)]
    links: Option<TvdbLinks>,
}

#[derive(Deserialize)]
struct TvdbLinks {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Deserialize)]
struct TvdbLoginData {
    #[serde(default)]
    token: String,
}

#[derive(Deserialize)]
struct TvdbSearchResult {
    id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_flexible")]
    tvdb_id: Option<String>,
    name: Option<String>,
    #[serde(rename = "type")]
    result_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_flexible")]
    year: Option<String>,
    first_air_time: Option<String>,
    overview: Option<String>,
    image_url: Option<String>,
    thumbnail: Option<String>,
    slug: Option<String>,
    status: Option<String>,
    primary_language: Option<String>,
    #[serde(default)]
    translations: Option<std::collections::HashMap<String, String>>,
    #[serde(default)]
    overviews: Option<std::collections::HashMap<String, String>>,
    #[serde(default)]
    remote_ids: Vec<TvdbRemoteId>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct TvdbRemoteId {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(rename = "type")]
    pub(crate) remote_type: Option<i64>,
    #[serde(rename = "sourceName")]
    pub(crate) source_name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct TvdbRemoteIdMatch {
    pub(crate) series: Option<TvdbRemoteEntity>,
}

#[derive(Deserialize)]
pub(crate) struct TvdbRemoteEntity {
    pub(crate) id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TvdbSeriesExtended {
    pub(crate) id: i64,
    #[serde(default)]
    name: String,
    slug: Option<String>,
    image: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_flexible")]
    year: Option<String>,
    first_aired: Option<String>,
    overview: Option<String>,
    average_runtime: Option<i32>,
    original_country: Option<String>,
    original_language: Option<String>,
    status: Option<TvdbStatus>,
    original_network: Option<TvdbNamed>,
    latest_network: Option<TvdbNamed>,
    #[serde(default)]
    genres: Vec<TvdbNamed>,
    #[serde(default)]
    aliases: Vec<TvdbAlias>,
    #[serde(default)]
    seasons: Vec<TvdbSeasonRecord>,
    #[serde(default)]
    season_types: Vec<TvdbSeasonType>,
    #[serde(default)]
    remote_ids: Vec<TvdbRemoteId>,
    #[serde(default)]
    artworks: Vec<TvdbArtwork>,
    #[serde(default)]
    content_ratings: Vec<TvdbContentRating>,
    #[serde(default)]
    characters: Vec<TvdbCharacter>,
    translations: Option<TvdbTranslations>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TvdbMovieExtended {
    pub(crate) id: i64,
    #[serde(default)]
    name: String,
    slug: Option<String>,
    image: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_flexible")]
    year: Option<String>,
    runtime: Option<i32>,
    original_language: Option<String>,
    status: Option<TvdbStatus>,
    #[serde(default)]
    genres: Vec<TvdbNamed>,
    #[serde(default)]
    pub(crate) remote_ids: Vec<TvdbRemoteId>,
    #[serde(default)]
    artworks: Vec<TvdbArtwork>,
    first_release: Option<TvdbMovieRelease>,
    translations: Option<TvdbTranslations>,
}

#[derive(Deserialize)]
struct TvdbMovieRelease {
    date: Option<String>,
}

#[derive(Deserialize)]
struct TvdbStatus {
    name: Option<String>,
}

#[derive(Deserialize)]
struct TvdbNamed {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct TvdbAlias {
    #[serde(default)]
    name: String,
    language: Option<String>,
}

#[derive(Deserialize)]
struct TvdbSeasonRecord {
    id: i64,
    number: i32,
    name: Option<String>,
    #[serde(rename = "type")]
    season_type: Option<TvdbSeasonType>,
}

#[derive(Deserialize)]
struct TvdbSeasonType {
    id: Option<i32>,
    #[serde(default, rename = "type")]
    season_type: String,
}

#[derive(Deserialize)]
struct TvdbArtwork {
    image: Option<String>,
    #[serde(rename = "type")]
    artwork_type: Option<i32>,
    score: Option<f64>,
}

#[derive(Deserialize)]
struct TvdbContentRating {
    #[serde(default)]
    name: String,
    #[serde(default)]
    country: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TvdbCharacter {
    name: Option<String>,
    people_id: Option<i64>,
    person_name: Option<String>,
    person_img_url: Option<String>,
    sort: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TvdbTranslations {
    name_translations: Option<Vec<TvdbTranslation>>,
    overview_translations: Option<Vec<TvdbTranslation>>,
}

#[derive(Deserialize)]
struct TvdbTranslation {
    #[serde(default)]
    language: String,
    name: Option<String>,
    overview: Option<String>,
}

#[derive(Default, Deserialize)]
struct TvdbSeriesEpisodesData {
    #[serde(default)]
    episodes: Vec<TvdbEpisodeRecord>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TvdbEpisodeRecord {
    pub(crate) id: i64,
    pub(crate) name: Option<String>,
    pub(crate) aired: Option<String>,
    pub(crate) runtime: Option<i32>,
    pub(crate) overview: Option<String>,
    pub(crate) image: Option<String>,
    pub(crate) number: Option<i32>,
    pub(crate) absolute_number: Option<i32>,
    pub(crate) season_number: Option<i32>,
}
