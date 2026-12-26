# Scryer (Self-Hosted / Direct-Metadata Fork)

Fork of [`scryer-media/scryer`](https://github.com/scryer-media/scryer) (`pcmv-dev/scryer-direct-patch`).

## Purpose of This Fork
Upstream Scryer routes all metadata search, title/episode hydration, and discovery through a closed-source central server (`https://smg.scryer.media/graphql`, SMG), and uploads your library catalog to SMG by default for Personalized Discovery.

This fork removes the central single point of failure and telemetry:
1. **Replace SMG with direct upstream APIs (BYOK):** Implement `MetadataGateway` directly against TMDB v3 and TVDB v4 (and optional community anime mappings) using your own API keys.
2. **Strip out Personalized Discovery & SMG enrollment:** Disable/remove catalog snapshot & incremental uploads (`submitDiscoveryContextSnapshot`, `discoveryContextChanges`, `libraryGraph`) and post-quantum instance enrollment (`smg_enrollment` / `smg.instance_id`).

## Repository & Workflow Rules
- **Upstream repo rules also apply:** Read [`AGENTS.md`](./AGENTS.md) and [`ARCHITECTURE.md`](./ARCHITECTURE.md) before modifying Rust or web code.
- **Git (agents handle all git work):**
  - `origin`: `https://github.com/pcmv-dev/scryer-direct-patch.git`
  - `upstream`: `https://github.com/scryer-media/scryer.git`
  - Work on feature branches (`feat/...` or `fix/...`), commit locally, and leave `main` clean. Push to `origin` only when explicitly requested.
- **Source vs. Production:** Nothing runs in production from the source checkout. Build/install artifacts go to the target host (e.g., Docker image or local binary), never symlinked back into the source tree.
- **Secrets:** Never hardcode API keys. Read TMDB/TVDB keys from environment variables (e.g., via Docker env or your secrets manager).

## Key Architecture Touchpoints
- **Gateway URL & Startup:** `crates/scryer/src/metadata_gateway_url.rs`, `crates/scryer/src/main.rs`
- **MetadataGateway Trait (the main seam):** `crates/scryer-application/src/library/scan/scanner.rs` (`pub trait MetadataGateway`)
- **SMG Client & Enrollment (to replace/remove):**
  - `crates/scryer-infrastructure-metadata/src/metadata/gateway/client.rs`
  - `crates/scryer-infrastructure-metadata/src/metadata/enrollment.rs`
- **Personalized Discovery & Library Graph (to strip/disable):**
  - `crates/scryer-application/src/discovery/`
  - `crates/scryer-application/src/jobs/jobs.rs` (discovery sync scheduler)
  - `crates/scryer/src/settings_bootstrap.rs` (`DISCOVERY_PERSONALIZED_ENABLED_KEY`)
  - `apps/scryer-web/components/views/discovery-view.tsx` & `settings-overview-section.tsx`

## Implementation Plan
See [`PLAN.md`](./PLAN.md) for the phased roadmap.
