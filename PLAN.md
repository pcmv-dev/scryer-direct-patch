# Implementation Plan: Direct-Metadata & Privacy Fork

## Goal
Make Scryer 100% self-contained without `smg.scryer.media`:
1. Strip out Personalized Discovery catalog uploads, `libraryGraph`, and SMG PQ enrollment.
2. Replace `SmgMetadataGateway` with a direct BYOK `DirectMetadataGateway` (TMDB v3 + TVDB v4, plus optional anime mapping).

---

## Phase 1: Strip Personalized Discovery & SMG Enrollment
- [ ] Default `DISCOVERY_PERSONALIZED_ENABLED_KEY` to `false` (or remove the setting and discovery sync job entirely) in `crates/scryer/src/settings_bootstrap.rs` and `crates/scryer-application/src/settings/runtime/general.rs`.
- [ ] Disable `submit_discovery_context_snapshot`, `discovery_context_changes`, `library_graph`, and `discover_public_feed` calls in `crates/scryer-application/src/jobs/jobs.rs` and `crates/scryer-application/src/discovery/`.
- [ ] Remove/bypass `smg_enrollment::ensure_enrolled` in `crates/scryer/src/main.rs` and `crates/scryer-infrastructure-metadata/src/metadata/gateway/client.rs` when direct mode is active.
- [ ] Clean up or hide the Personalized Discovery UI/banners in `apps/scryer-web/`.
- [ ] Verify `cargo test` passes for modified crates.

## Phase 2: Direct TMDB + TVDB `MetadataGateway` Implementation
- [ ] Add configuration/env support for `TMDB_API_KEY` (or read-access token) and `TVDB_API_KEY` (plus optional `TVDB_PIN`).
- [ ] Create `DirectMetadataGateway` in `crates/scryer-infrastructure-metadata/src/metadata/direct/` implementing `scryer_application::MetadataGateway`:
  - **Movies (TMDB v3):** `search_titles`, `search_titles_multi` (movie lane), `get_movie`, `resolve_movie_titles`, `get_metadata_bulk` (movies).
  - **Series (TVDB v4):** `/v4/login` token cache, `search_tvdb`, `search_tvdb_rich`, `search_tvdb_batch`, `search_tvdb_multi`, `get_series` (with seasons/episodes), `get_metadata_bulk` (series).
  - **Stubbed/No-op methods:** `canonical_tag_vocabulary`, `list_chart_catalog`, `list_chart_items`, `title_recommendations`, `collection_completions` (or map `collection_completions` to TMDB `/collection/{id}` if desired).
- [ ] Wire `DirectMetadataGateway` into `crates/scryer/src/main.rs` as the default metadata backend.
- [ ] Integration test: search, add, hydrate, and monitor a movie and a TV series end-to-end with zero traffic to `smg.scryer.media`.

## Phase 3: Anime Support (Optional / Follow-up)
- [ ] Evaluate community anime ID mapping (`Fribb/anime-lists` JSON or PlexAniBridge) + AniDB/Jikan/MAL metadata for anime facet parity.
- [ ] Add local SQLite/in-memory cache for anime ID cross-mapping if needed.

## Phase 4: Build & Release
- [ ] Build release binary / Docker image for self-hosted deployment.
- [ ] Keep `main` clean and commit all changes with clear messages.
