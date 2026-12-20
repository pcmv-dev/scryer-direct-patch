use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use scryer_application::{
    DiscoveryCollectionCompletionInput, DiscoveryPublicFeedInput, DiscoverySubjectInput,
    MetadataGateway, MetadataSearchQuery, MovieTitleRef, SeriesTitleRef, TitleExternalRef,
    TitleRecommendationsInput,
};
use scryer_domain::ExternalId;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::config::{
    DirectMetadataConfig, ENV_ANIME_LISTS_CACHE_PATH, ENV_ANIME_LISTS_URL, ENV_TMDB_API_KEY,
    ENV_TMDB_BASE_URL, ENV_TMDB_READ_ACCESS_TOKEN, ENV_TVDB_API_KEY, ENV_TVDB_BASE_URL, TmdbAuth,
};
use super::DirectMetadataGateway;
use crate::metadata::gateway::client::HttpListAccountAuthGateway;

fn temp_cache_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "scryer-direct-test-{name}-{}-{}.json",
        std::process::id(),
        uuid::Uuid::new_v4()
    ))
}

fn test_config(
    tmdb_url: &str,
    tvdb_url: &str,
    anime_url: &str,
    cache_path: PathBuf,
    tmdb_auth: TmdbAuth,
) -> DirectMetadataConfig {
    DirectMetadataConfig {
        tmdb_auth,
        tvdb_api_key: "test-tvdb-key".to_string(),
        tvdb_pin: Some("test-pin".to_string()),
        tmdb_base_url: tmdb_url.to_string(),
        tvdb_base_url: tvdb_url.to_string(),
        anime_lists_url: anime_url.to_string(),
        anime_lists_cache_path: cache_path,
        anime_lists_ttl: Duration::from_secs(60 * 60),
        cache_ttl: Duration::from_secs(60),
        max_concurrent_requests: 4,
    }
}

#[test]
fn config_from_lookup_fails_loudly_when_credentials_missing() {
    let dir = PathBuf::from("/tmp/scryer-cfg-missing");
    let err = DirectMetadataConfig::from_lookup(&dir, |_| None).expect_err("should fail");
    assert!(err.contains(ENV_TMDB_READ_ACCESS_TOKEN));
    assert!(err.contains(ENV_TMDB_API_KEY));
    assert!(err.contains(ENV_TVDB_API_KEY));
}

#[test]
fn config_from_lookup_detects_jwt_bearer_vs_v3_api_key() {
    let dir = PathBuf::from("/tmp/scryer-cfg-auth");

    let mut env_v3 = HashMap::new();
    env_v3.insert(ENV_TMDB_API_KEY, "abc123v3key");
    env_v3.insert(ENV_TVDB_API_KEY, "tvdbkey");
    let cfg_v3 =
        DirectMetadataConfig::from_lookup(&dir, |k| env_v3.get(k).map(|v| (*v).to_string()))
            .expect("v3 key config");
    assert!(matches!(cfg_v3.tmdb_auth, TmdbAuth::ApiKey(_)));

    let mut env_jwt = HashMap::new();
    env_jwt.insert(ENV_TMDB_API_KEY, "eyJhbGciOiJIUzI1NiJ9.payload.sig");
    env_jwt.insert(ENV_TVDB_API_KEY, "tvdbkey");
    let cfg_jwt =
        DirectMetadataConfig::from_lookup(&dir, |k| env_jwt.get(k).map(|v| (*v).to_string()))
            .expect("jwt in api key config");
    assert!(matches!(cfg_jwt.tmdb_auth, TmdbAuth::Bearer(_)));

    let mut env_explicit = HashMap::new();
    env_explicit.insert(ENV_TMDB_READ_ACCESS_TOKEN, "explicit-token");
    env_explicit.insert(ENV_TMDB_API_KEY, "ignored-v3");
    env_explicit.insert(ENV_TVDB_API_KEY, "tvdbkey");
    env_explicit.insert(ENV_TMDB_BASE_URL, "https://tmdb.test/3/");
    env_explicit.insert(ENV_TVDB_BASE_URL, "https://tvdb.test/v4/");
    env_explicit.insert(ENV_ANIME_LISTS_URL, "https://anime.test/list.json");
    env_explicit.insert(ENV_ANIME_LISTS_CACHE_PATH, "/tmp/custom-anime.json");
    let cfg_exp = DirectMetadataConfig::from_lookup(&dir, |k| {
        env_explicit.get(k).map(|v| (*v).to_string())
    })
    .expect("explicit token config");
    assert!(matches!(cfg_exp.tmdb_auth, TmdbAuth::Bearer(_)));
    assert_eq!(cfg_exp.tmdb_base_url, "https://tmdb.test/3");
    assert_eq!(cfg_exp.tvdb_base_url, "https://tvdb.test/v4");
    assert_eq!(cfg_exp.anime_lists_cache_path, PathBuf::from("/tmp/custom-anime.json"));
    let dbg = format!("{cfg_exp:?}");
    assert!(!dbg.contains("explicit-token"));
    assert!(!dbg.contains("tvdbkey"));
}

#[tokio::test]
async fn tmdb_movie_search_hydration_and_release_dates_work_without_smg() {
    let tmdb = MockServer::start().await;
    let tvdb = MockServer::start().await;
    let anime = MockServer::start().await;
    let cache_path = temp_cache_path("movie");

    Mock::given(method("GET"))
        .and(path("/anime-list-full.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "themoviedb_id": 438631,
                "imdb_id": "tt1160419",
                "anidb_id": 99999,
                "type": "MOVIE"
            }
        ])))
        .mount(&anime)
        .await;

    Mock::given(method("GET"))
        .and(path("/search/movie"))
        .and(query_param("query", "Dune"))
        .and(header("authorization", "Bearer test-bearer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [{
                "id": 438631,
                "title": "Dune",
                "overview": "Paul Atreides journeys to Arrakis.",
                "poster_path": "/d5NXSklXo0qyIYkgV94XAgMIckC.jpg",
                "backdrop_path": "/lzWHmYdfeFiMIY4JaMmtR7GEli3.jpg",
                "release_date": "2021-09-15",
                "original_language": "en",
                "popularity": 85.4,
                "vote_average": 7.8,
                "vote_count": 12000
            }]
        })))
        .mount(&tmdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/movie/438631"))
        .and(query_param("append_to_response", "release_dates,credits,external_ids"))
        .and(header("authorization", "Bearer test-bearer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 438631,
            "title": "Dune",
            "overview": "Paul Atreides journeys to Arrakis.",
            "poster_path": "/d5NXSklXo0qyIYkgV94XAgMIckC.jpg",
            "backdrop_path": "/lzWHmYdfeFiMIY4JaMmtR7GEli3.jpg",
            "release_date": "2021-09-15",
            "original_language": "en",
            "runtime": 155,
            "status": "Released",
            "imdb_id": "tt1160419",
            "popularity": 85.4,
            "vote_average": 7.8,
            "vote_count": 12000,
            "genres": [{"name": "Science Fiction"}, {"name": "Adventure"}],
            "production_companies": [{"name": "Legendary Pictures"}],
            "belongs_to_collection": {"id": 726871, "name": "Dune Collection"},
            "release_dates": {
                "results": [
                    {
                        "iso_3166_1": "US",
                        "release_dates": [
                            {"certification": "PG-13", "release_date": "2021-10-22T00:00:00.000Z", "type": 3},
                            {"certification": "", "release_date": "2021-10-22T00:00:00.000Z", "type": 4},
                            {"certification": "PG-13", "release_date": "2022-01-11T00:00:00.000Z", "type": 5}
                        ]
                    },
                    {
                        "iso_3166_1": "FR",
                        "release_dates": [
                            {"certification": "TP", "release_date": "2021-09-15T00:00:00.000Z", "type": 3}
                        ]
                    }
                ]
            },
            "credits": {
                "cast": [{
                    "id": 1190668,
                    "name": "Timothee Chalamet",
                    "character": "Paul Atreides",
                    "profile_path": "/BE2sdjpgsa2rNTFa66f7upkaOP.jpg",
                    "order": 0
                }],
                "crew": [{
                    "id": 137427,
                    "name": "Denis Villeneuve",
                    "job": "Director",
                    "profile_path": null
                }]
            },
            "external_ids": {"imdb_id": "tt1160419"}
        })))
        .mount(&tmdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/find/tt1160419"))
        .and(query_param("external_source", "imdb_id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "movie_results": [{"id": 438631, "title": "Dune"}],
            "tv_results": []
        })))
        .mount(&tmdb)
        .await;

    let gw = DirectMetadataGateway::new(test_config(
        &tmdb.uri(),
        &tvdb.uri(),
        &format!("{}/anime-list-full.json", anime.uri()),
        cache_path.clone(),
        TmdbAuth::Bearer("test-bearer".to_string()),
    ))
    .expect("gateway");

    assert!(!gw.supports_personalized_discovery());
    assert!(!gw.supports_smg_identity_backfill());

    let search = gw
        .search_titles("Dune", "movie", 10, "eng", None)
        .await
        .expect("search movies");
    assert_eq!(search.len(), 1);
    assert_eq!(search[0].primary_source.as_deref(), Some("tmdb"));
    assert_eq!(search[0].smg_id, None);
    assert_eq!(
        search[0].poster_url.as_deref(),
        Some("https://image.tmdb.org/t/p/w500/d5NXSklXo0qyIYkgV94XAgMIckC.jpg")
    );

    let hydrated = gw
        .get_movie_titles_for_release_market(
            &[MovieTitleRef {
                imdb_id: Some("tt1160419".to_string()),
                ..Default::default()
            }],
            "eng",
            "US",
        )
        .await
        .expect("hydrate movie");
    let movie = hydrated.by_ref_index.get(&0).expect("movie at 0");
    assert_eq!(movie.name, "Dune");
    assert_eq!(movie.tmdb_id, Some(438631));
    assert_eq!(movie.anidb_id, Some(99999));
    assert_eq!(movie.studio, "Legendary Pictures");
    assert_eq!(movie.tmdb_release_date.as_deref(), Some("2021-10-22"));
    let dates = movie.movie_release_dates.as_ref().expect("release dates");
    assert_eq!(dates.market, "US");
    assert!(dates.fetched);
    assert_eq!(dates.theatrical_dates, vec!["2021-10-22"]);
    assert_eq!(dates.digital_dates, vec!["2021-10-22"]);
    assert_eq!(dates.physical_dates, vec!["2022-01-11"]);
    assert_eq!(
        dates.any_market_theatrical_dates,
        vec!["2021-09-15", "2021-10-22"]
    );
    assert_eq!(movie.credits.len(), 2);
    assert_eq!(movie.content_ratings.len(), 2);

    // Confirm SMG-only personalized discovery methods fail cleanly.
    assert!(gw.library_graph(&scryer_application::LibraryGraphGatewayInput {
        subjects: Vec::new(),
        axis: scryer_application::LibraryGraphAxis::Semantic,
        neighbors_per_node: 5,
        min_cosine: 0.5,
    }).await.is_err());

    let _ = std::fs::remove_file(&cache_path);
}

#[tokio::test]
async fn tvdb_token_refresh_series_orders_bridge_and_fribb_mapping() {
    let tmdb = MockServer::start().await;
    let tvdb = MockServer::start().await;
    let anime = MockServer::start().await;
    let cache_path = temp_cache_path("tvdb");

    Mock::given(method("GET"))
        .and(path("/anime-list-full.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "tvdb_id": 389597,
                "themoviedb_id": {"tv": 94664},
                "imdb_id": ["tt13293588"],
                "mal_id": 39535,
                "anilist_id": 108465,
                "anidb_id": 14758,
                "kitsu_id": 42422,
                "simkl_id": 1059371,
                "type": "TV",
                "season": {"tvdb": 1}
            }
        ])))
        .mount(&anime)
        .await;

    Mock::given(method("POST"))
        .and(path("/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"token": "jwt-v1"}
        })))
        .expect(2)
        .mount(&tvdb)
        .await;

    // First call with stale token returns 401; retry succeeds.
    Mock::given(method("GET"))
        .and(path("/series/389597/extended"))
        .and(header("authorization", "Bearer jwt-v1"))
        .respond_with(ResponseTemplate::new(401))
        .up_to_n_times(1)
        .mount(&tvdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/series/389597/extended"))
        .and(header("authorization", "Bearer jwt-v1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": 389597,
                "name": "Mushoku Tensei",
                "slug": "mushoku-tensei",
                "image": "/banners/v4/series/389597/posters/poster.jpg",
                "year": "2021",
                "firstAired": "2021-01-11",
                "overview": "A jobless man reincarnates.",
                "averageRuntime": 24,
                "originalCountry": "jpn",
                "originalLanguage": "jpn",
                "status": {"name": "Continuing"},
                "originalNetwork": {"name": "Tokyo MX"},
                "genres": [{"name": "Anime"}, {"name": "Fantasy"}],
                "aliases": [{"name": "Jobless Reincarnation", "language": "eng"}],
                "seasons": [{"id": 1001, "number": 1, "type": {"id": 1, "type": "official"}}],
                "seasonTypes": [
                    {"id": 1, "type": "official"},
                    {"id": 3, "type": "alternate"}
                ],
                "remoteIds": [
                    {"id": "tt13293588", "type": 2, "sourceName": "IMDB"},
                    {"id": "94664", "type": 12, "sourceName": "TheMovieDB.com"}
                ],
                "artworks": [
                    {"image": "/banners/bg.jpg", "type": 3, "score": 9.5}
                ],
                "contentRatings": [{"name": "TV-MA", "country": "usa"}],
                "characters": []
            }
        })))
        .mount(&tvdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/series/389597/episodes/default/eng"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "episodes": [
                    {"id": 1, "name": "Ep 1", "seasonNumber": 1, "number": 1, "absoluteNumber": 1, "aired": "2021-01-11"},
                    {"id": 2, "name": "Ep 2", "seasonNumber": 1, "number": 2, "absoluteNumber": 2, "aired": "2021-01-18"}
                ]
            },
            "links": {"next": null}
        })))
        .mount(&tvdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/series/389597/episodes/alternate/eng"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "episodes": [
                    {"id": 1, "name": "Ep 1", "seasonNumber": 1, "number": 1, "absoluteNumber": 1},
                    {"id": 2, "name": "Ep 2", "seasonNumber": 2, "number": 1, "absoluteNumber": 2}
                ]
            },
            "links": {"next": null}
        })))
        .mount(&tvdb)
        .await;

    let gw = DirectMetadataGateway::new(test_config(
        &tmdb.uri(),
        &tvdb.uri(),
        &format!("{}/anime-list-full.json", anime.uri()),
        cache_path.clone(),
        TmdbAuth::ApiKey("test-v3".to_string()),
    ))
    .expect("gateway");

    let bulk = gw
        .get_series_titles(
            &[SeriesTitleRef {
                tvdb_id: Some(389597),
                ..Default::default()
            }],
            "eng",
            true,
            true,
        )
        .await
        .expect("series fetch");
    let series = bulk.by_ref_index.get(&0).expect("series 0");
    assert_eq!(series.primary_source, "tvdb");
    assert_eq!(series.tvdb_id, 389597);
    assert_eq!(series.tmdb_id, Some(94664));
    assert_eq!(
        series.poster_url,
        "https://artworks.thetvdb.com/banners/v4/series/389597/posters/poster.jpg"
    );
    assert_eq!(
        series.background_url.as_deref(),
        Some("https://artworks.thetvdb.com/banners/bg.jpg")
    );
    assert_eq!(series.episodes.len(), 2);
    assert_eq!(series.episode_orders.len(), 2);
    assert!(series.anime_numbering_bridge.is_some());
    assert_eq!(series.anime_mappings.len(), 1);
    assert_eq!(series.anime_mappings[0].mal_id, Some(39535));
    assert_eq!(series.anime_mappings[0].anilist_id, Some(108465));

    // Resolve via MAL ID using cached Fribb map.
    let resolved = gw
        .resolve_titles(
            &[TitleExternalRef {
                smg_id: None,
                external_ids: vec![ExternalId::new("mal", "39535")],
            }],
            "anime",
            false,
        )
        .await
        .expect("resolve anime");
    assert!(resolved[0].resolved);
    assert_eq!(resolved[0].smg_id, None);
    assert!(
        resolved[0]
            .external_ids
            .iter()
            .any(|e| e.source == "tvdb" && e.value == "389597")
    );

    let _ = std::fs::remove_file(&cache_path);
}

#[tokio::test]
async fn tmdb_tv_fallback_and_batch_exact_id() {
    let tmdb = MockServer::start().await;
    let tvdb = MockServer::start().await;
    let anime = MockServer::start().await;
    let cache_path = temp_cache_path("fallback");

    Mock::given(method("GET"))
        .and(path("/anime-list-full.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&anime)
        .await;

    Mock::given(method("GET"))
        .and(path("/tv/55555/external_ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "imdb_id": "tt9999999",
            "tvdb_id": null
        })))
        .mount(&tmdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/tv/55555"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 55555,
            "name": "TMDB Only Show",
            "first_air_date": "2024-03-01",
            "status": "Returning Series",
            "genres": [{"name": "Drama"}],
            "networks": [{"name": "Apple TV+"}],
            "origin_country": ["US"],
            "seasons": [{"id": 10, "season_number": 1, "name": "Season 1"}],
            "external_ids": {"imdb_id": "tt9999999", "tvdb_id": null}
        })))
        .mount(&tmdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/tv/55555/season/1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "season_number": 1,
            "episodes": [{"id": 100, "episode_number": 1, "season_number": 1, "name": "Pilot", "air_date": "2024-03-01"}]
        })))
        .mount(&tmdb)
        .await;

    let gw = DirectMetadataGateway::new(test_config(
        &tmdb.uri(),
        &tvdb.uri(),
        &format!("{}/anime-list-full.json", anime.uri()),
        cache_path.clone(),
        TmdbAuth::ApiKey("test-v3".to_string()),
    ))
    .expect("gateway");

    let query = MetadataSearchQuery {
        query: String::new(),
        type_hint: "series".to_string(),
        year: None,
        imdb_id: None,
        tmdb_id: Some("55555".to_string()),
        tvdb_id: None,
    };
    let batch = gw
        .search_titles_batch(std::slice::from_ref(&query), "series", "eng", false)
        .await
        .expect("batch exact id");
    let hits = batch.get(&query).expect("hits");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].auto_match_safe);
    assert_eq!(hits[0].primary_source.as_deref(), Some("tmdb"));

    let series_bulk = gw
        .get_series_titles(
            &[SeriesTitleRef {
                tmdb_id: Some(55555),
                ..Default::default()
            }],
            "eng",
            true,
            false,
        )
        .await
        .expect("tmdb tv fallback");
    let series = series_bulk.by_ref_index.get(&0).expect("series 0");
    assert_eq!(series.tvdb_id, 0);
    assert_eq!(series.tmdb_id, Some(55555));
    assert_eq!(series.episodes.len(), 1);
    assert_eq!(series.episodes[0].name, "Pilot");

    let _ = std::fs::remove_file(&cache_path);
}

#[tokio::test]
async fn stale_disk_cache_survives_remote_anime_lists_outage() {
    let tmdb = MockServer::start().await;
    let tvdb = MockServer::start().await;
    let anime = MockServer::start().await;
    let cache_path = temp_cache_path("stale");

    std::fs::write(
        &cache_path,
        serde_json::to_vec(&json!([{
            "thetvdb_id": 12345,
            "themoviedb_id": 67890,
            "mal_id": 111,
            "type": "TV"
        }]))
        .unwrap(),
    )
    .unwrap();

    // Force disk file to be older than TTL by setting TTL to zero on config.
    let mut cfg = test_config(
        &tmdb.uri(),
        &tvdb.uri(),
        &format!("{}/anime-list-full.json", anime.uri()),
        cache_path.clone(),
        TmdbAuth::ApiKey("k".to_string()),
    );
    cfg.anime_lists_ttl = Duration::ZERO;

    Mock::given(method("GET"))
        .and(path("/anime-list-full.json"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&anime)
        .await;

    let gw = DirectMetadataGateway::new(cfg).expect("gateway");
    let _ = SystemTime::now();
    assert!(gw.anime_lists.is_anime_tvdb(12345).await);
    assert_eq!(gw.anime_lists.tmdb_id_for_tvdb(12345).await, Some(67890));

    let _ = std::fs::remove_file(&cache_path);
}

#[tokio::test]
async fn discovery_feed_recommendations_with_similar_fallback_and_collections() {
    let tmdb = MockServer::start().await;
    let tvdb = MockServer::start().await;
    let anime = MockServer::start().await;
    let cache_path = temp_cache_path("discovery");

    Mock::given(method("GET"))
        .and(path("/anime-list-full.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&anime)
        .await;

    Mock::given(method("GET"))
        .and(path("/trending/all/week"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [
                {"id": 10, "media_type": "movie", "title": "Trending Film", "release_date": "2026-01-01", "popularity": 90.0, "vote_average": 8.0},
                {"id": 20, "media_type": "tv", "name": "Trending Anime", "original_language": "ja", "genre_ids": [16], "popularity": 80.0}
            ]
        })))
        .mount(&tmdb)
        .await;

    for p in ["/movie/popular", "/movie/upcoming", "/movie/top_rated"] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": 10, "title": "Sample Movie", "release_date": "2026-01-01", "popularity": 50.0, "vote_average": 7.5}]
            })))
            .mount(&tmdb)
            .await;
    }
    for p in ["/tv/popular", "/tv/on_the_air", "/tv/top_rated", "/discover/tv"] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": 30, "name": "Sample Show", "first_air_date": "2026-02-01", "original_language": "en", "genre_ids": [18], "popularity": 45.0, "vote_average": 8.2}]
            })))
            .mount(&tmdb)
            .await;
    }

    Mock::given(method("GET"))
        .and(path("/movie/10/recommendations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
        .mount(&tmdb)
        .await;
    Mock::given(method("GET"))
        .and(path("/movie/10/similar"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "results": [{"id": 11, "title": "Similar Film", "release_date": "2025-05-01", "popularity": 30.0}]
        })))
        .mount(&tmdb)
        .await;

    Mock::given(method("GET"))
        .and(path("/movie/10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 10,
            "title": "Part One",
            "belongs_to_collection": {"id": 999, "name": "Test Trilogy"},
            "release_date": "2024-01-01"
        })))
        .mount(&tmdb)
        .await;
    Mock::given(method("GET"))
        .and(path("/collection/999"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 999,
            "name": "Test Trilogy",
            "parts": [
                {"id": 10, "title": "Part One", "release_date": "2024-01-01"},
                {"id": 12, "title": "Part Two", "release_date": "2025-01-01"},
                {"id": 13, "title": "Part Three", "release_date": "2099-01-01"}
            ]
        })))
        .mount(&tmdb)
        .await;

    let gw = DirectMetadataGateway::new(test_config(
        &tmdb.uri(),
        &tvdb.uri(),
        &format!("{}/anime-list-full.json", anime.uri()),
        cache_path.clone(),
        TmdbAuth::ApiKey("k".to_string()),
    ))
    .expect("gateway");

    let feed = gw
        .discover_public_feed(&DiscoveryPublicFeedInput {
            region: "US".to_string(),
            language: "eng".to_string(),
            section_types: Vec::new(),
            limit_per_section: 10,
            include_unresolved: false,
            full_sections: true,
        })
        .await
        .expect("public feed");
    assert_eq!(feed.sections.len(), 8);
    let trending = feed
        .sections
        .iter()
        .find(|s| s.section_type == "POPULAR_RIGHT_NOW")
        .expect("trending");
    assert_eq!(trending.items.len(), 1);
    assert!(trending.items[0].resolved);
    assert_eq!(trending.items[0].target_key, "tmdb:movie:10");

    let recs = gw
        .title_recommendations(&TitleRecommendationsInput {
            subject: DiscoverySubjectInput {
                tmdb_id: Some(10),
                kind: Some("movie".to_string()),
                ..Default::default()
            },
            query: String::new(),
            limit: 10,
            language: "eng".to_string(),
            include_unresolved: true,
        })
        .await
        .expect("recommendations fallback");
    assert_eq!(recs.results.len(), 1);
    assert_eq!(recs.results[0].display_title, "Similar Film");

    let collections = gw
        .collection_completions(&DiscoveryCollectionCompletionInput {
            library_subjects: vec![DiscoverySubjectInput {
                key: Some("tmdb:movie:10".to_string()),
                tmdb_id: Some(10),
                kind: Some("movie".to_string()),
                ..Default::default()
            }],
            limit: 10,
            include_future: false,
        })
        .await
        .expect("collections");
    assert_eq!(collections.results.len(), 1);
    assert_eq!(collections.results[0].target_key, "tmdb:movie:12");
    assert_eq!(collections.results[0].tmdb_collection_name, "Test Trilogy");

    let _ = std::fs::remove_file(&cache_path);
}

#[tokio::test]
async fn direct_only_list_account_auth_refuses_relay_without_network() {
    use scryer_application::lists::account_transport::{
        ListAccountAuthGateway, ListAccountStartRequest,
    };

    let _ = scryer_outbound_http::generic_reqwest_client();
    let auth = HttpListAccountAuthGateway::new_direct_only("scryer-test-client".to_string())
        .expect("direct auth gateway");
    let err = match auth
        .start(ListAccountStartRequest {
            provider: "trakt".to_string(),
            origin: "http://localhost:8080".to_string(),
            state: "state-123".to_string(),
            code_challenge: "challenge-123".to_string(),
            app: None,
        })
        .await
    {
        Ok(_) => panic!("relay must be refused"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("instance_auth_unavailable"));
}

#[tokio::test]
#[ignore = "live smoke test requiring TMDB_API_KEY and TVDB_API_KEY"]
async fn live_smoke_search_hydrate_anime_and_discovery() {
    let cache_path = temp_cache_path("live-smoke");
    let config = DirectMetadataConfig::from_env(&std::env::temp_dir())
        .expect("TMDB and TVDB credentials must be injected in env");
    let mut config = config;
    config.anime_lists_cache_path = cache_path.clone();
    let gw = DirectMetadataGateway::new(config).expect("gateway");

    let movie_hits = gw
        .search_titles("Dune", "movie", 5, "eng", Some(2021))
        .await
        .expect("live TMDB movie search");
    assert!(!movie_hits.is_empty(), "expected movie hits for Dune");
    let dune_tmdb = movie_hits[0]
        .external_ids
        .iter()
        .find(|e| e.source == "tmdb")
        .and_then(|e| e.value.parse::<i64>().ok())
        .expect("Dune tmdb id");
    let dune = gw
        .get_movie_titles_for_release_market(
            &[MovieTitleRef {
                tmdb_id: Some(dune_tmdb),
                ..Default::default()
            }],
            "eng",
            "US",
        )
        .await
        .expect("live TMDB movie hydrate");
    let dune_meta = dune.by_ref_index.get(&0).expect("Dune movie meta");
    assert!(dune_meta.movie_release_dates.as_ref().is_some_and(|d| d.fetched));
    println!(
        "movie ok: {} (tmdb={}, imdb={}, market_theatrical={:?})",
        dune_meta.name,
        dune_meta.tmdb_id.unwrap_or_default(),
        dune_meta.imdb_id,
        dune_meta
            .movie_release_dates
            .as_ref()
            .map(|d| d.theatrical_dates.len())
            .unwrap_or(0)
    );

    let series_hits = gw
        .search_titles("Severance", "series", 5, "eng", None)
        .await
        .expect("live TVDB series search");
    assert!(!series_hits.is_empty(), "expected TVDB hits for Severance");
    let sev_tvdb = series_hits[0]
        .tvdb_id
        .parse::<i64>()
        .expect("Severance tvdb id");
    let sev = gw
        .get_series_titles(
            &[SeriesTitleRef {
                tvdb_id: Some(sev_tvdb),
                ..Default::default()
            }],
            "eng",
            true,
            false,
        )
        .await
        .expect("live TVDB series hydrate");
    let sev_meta = sev.by_ref_index.get(&0).expect("Severance series meta");
    assert!(!sev_meta.episodes.is_empty(), "expected Severance episodes");
    println!(
        "series ok: {} (tvdb={}, tmdb={:?}, seasons={}, episodes={})",
        sev_meta.name,
        sev_meta.tvdb_id,
        sev_meta.tmdb_id,
        sev_meta.seasons.len(),
        sev_meta.episodes.len()
    );

    let anime_hits = gw
        .search_titles_multi("Mushoku Tensei", 5, "eng")
        .await
        .expect("live anime multi search");
    assert!(
        !anime_hits.anime.is_empty(),
        "expected Fribb-classified anime hit for Mushoku Tensei"
    );
    let mt_tvdb = anime_hits.anime[0]
        .tvdb_id
        .parse::<i64>()
        .expect("Mushoku Tensei tvdb id");
    let mt = gw
        .get_series_titles(
            &[SeriesTitleRef {
                tvdb_id: Some(mt_tvdb),
                ..Default::default()
            }],
            "eng",
            false,
            false,
        )
        .await
        .expect("live anime hydrate");
    let mt_meta = mt.by_ref_index.get(&0).expect("Mushoku Tensei meta");
    assert!(
        !mt_meta.anime_mappings.is_empty(),
        "expected Fribb anime mappings for Mushoku Tensei"
    );
    println!(
        "anime ok: {} (tvdb={}, mappings={})",
        mt_meta.name,
        mt_meta.tvdb_id,
        mt_meta.anime_mappings.len()
    );

    let feed = gw
        .discover_public_feed(&DiscoveryPublicFeedInput {
            region: "US".to_string(),
            language: "eng".to_string(),
            section_types: Vec::new(),
            limit_per_section: 5,
            include_unresolved: false,
            full_sections: true,
        })
        .await
        .expect("live TMDB discover feed");
    assert!(!feed.sections.is_empty(), "expected non-empty discover feed");
    println!("discover ok: {} sections", feed.sections.len());

    let recs = gw
        .title_recommendations(&TitleRecommendationsInput {
            subject: DiscoverySubjectInput {
                tmdb_id: Some(i32::try_from(dune_tmdb).expect("tmdb id fits in i32")),
                kind: Some("movie".to_string()),
                ..Default::default()
            },
            query: String::new(),
            limit: 5,
            language: "eng".to_string(),
            include_unresolved: true,
        })
        .await
        .expect("live TMDB recommendations");
    assert!(!recs.results.is_empty(), "expected recommendations for Dune");
    println!("recommendations ok: {} items", recs.results.len());

    let _ = std::fs::remove_file(&cache_path);
}
