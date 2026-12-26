# Direct Metadata Fork & Patcher Guide

This fork (`pcmv-dev/scryer-direct-patch`) replaces Scryer's closed-source central metadata gateway (**SMG**) with direct, bring-your-own-key (**BYOK**) clients so your instance never depends on or uploads library state to `smg.scryer.media`.

## What This Fork Changes

- **Direct Metadata Gateway (`DirectMetadataGateway`)**:
  - **TMDB v3** (`api.themoviedb.org/3`) for movie/series search, hydration, and discovery feeds.
  - **TVDB v4** (`api4.thetvdb.com/v4`) for series/episode/season data and anime numbering bridges.
  - **Fribb `anime-lists`** (`anime-list-full.json`, cached locally) for AniDB/MAL/TMDB/TVDB cross-mappings.
- **Disabled SMG & Telemetry Paths**:
  - Disables SMG instance enrollment and compatibility version polling.
  - Disables Personalized Discovery catalog snapshot/incremental uploads and removes the Personalized Discovery toggle/banner from the web UI.
  - Enforces direct-only list-account OAuth (refusing SMG-relayed OAuth starts).
  - Adds optional `tmdbId` support to `FixTitleMatchInput`.

## Runtime Environment Variables

Scryer validates metadata credentials on startup and fails fast if they are missing.

| Variable | Required | Description |
| --- | --- | --- |
| `TMDB_API_KEY` | Yes* | TMDB v3 API key (*or set `TMDB_READ_ACCESS_TOKEN` for Bearer auth). |
| `TMDB_READ_ACCESS_TOKEN` | No | TMDB v3 Bearer read access token (used if `TMDB_API_KEY` is unset). |
| `TVDB_API_KEY` | Yes | TVDB v4 API key. |
| `TVDB_PIN` | No | Optional TVDB subscriber PIN. |
| `SCRYER_TMDB_BASE_URL` | No | Override TMDB base URL (default `https://api.themoviedb.org/3`). |
| `SCRYER_TVDB_BASE_URL` | No | Override TVDB base URL (default `https://api4.thetvdb.com/v4`). |
| `SCRYER_ANIME_LISTS_URL` | No | Override Fribb `anime-list-full.json` URL. |
| `SCRYER_ANIME_LISTS_CACHE_PATH` | No | Override local cache file path for `anime-list-full.json`. |

## Updating to a New Upstream Release ("The Patcher")

Because the direct-metadata implementation is kept as a **single isolated commit** (separate from docs/scripts), you can apply it to new upstream releases using `git cherry-pick` via [`scripts/apply-direct-patch.sh`](../scripts/apply-direct-patch.sh):

```bash
./scripts/apply-direct-patch.sh scryer-v0.24.0
```

Or specify a particular patch commit explicitly:

```bash
./scripts/apply-direct-patch.sh scryer-v0.25.0 da2859d6b
```

### What the Patcher Does

1. Verifies the working tree is clean.
2. Fetches tags and branches from `upstream` (`scryer-media/scryer`).
3. Creates a new branch `feat/direct-metadata-<version>` from the target upstream ref.
4. Initializes required git submodules (such as `crates/scryer-libwebp-sys/libwebp`).
5. Cherry-picks the direct-metadata code commit onto the new branch.

### Handling Conflicts or Trait Drift

- **Git conflicts**: Most of the patch lives in 7 self-contained files under `crates/scryer-infrastructure-metadata/src/metadata/direct/`. If a conflict occurs, it is almost always in `crates/scryer/src/main.rs` around SMG warmup/bootstrap wiring—resolve it in favor of the direct-metadata block and run `git cherry-pick --continue`.
- **Compile-time trait/struct drift**: Upstream releases occasionally add new methods to `MetadataGateway` or new fields to `MovieMetadata` / `SeriesMetadata` (for example, `artworks` in `v0.24.0`). Always run a workspace check and the direct-metadata tests after applying:

```bash
cargo check --workspace --tests
cargo test -p scryer-infrastructure-metadata direct
```

If you fix any trait or struct drift, fold the fix into the patch commit (`git commit --amend --no-edit`) so the patch stays a single clean commit for the next release.

## Second Patch: Plex Watch History (`12821456a`)

Plex keeps the history of removed media without a `ratingKey`, and upstream fails the whole audience read on one such row. The patch passes those rows over. The patcher cherry-picks it after the direct-metadata commit. Test and build the Docker image using the instructions below.

## Building the Static Musl Docker Image

1. **Build the web UI** (embedded into the Rust binary via `SCRYER_EMBED_UI_DIR`):

   ```bash
   cd apps/scryer-web
   npm ci
   npm test
   npm run build
   ```

2. **Build static `x86_64-unknown-linux-musl` binaries** (requires `rust` 1.100.1, `nasm`, `musl-tools`, `mold`, and `.github/scripts/prepare-musl-entropy.sh`):

   ```bash
   export SCRYER_EMBED_UI_DIR="$PWD/apps/scryer-web/dist"
   export CC_x86_64_unknown_linux_musl=musl-gcc
   export CFLAGS_x86_64_unknown_linux_musl="-O3 -DNDEBUG -ffunction-sections -fdata-sections -fvisibility=hidden"
   export CXXFLAGS_x86_64_unknown_linux_musl="$CFLAGS_x86_64_unknown_linux_musl"
   entropy_headers="$(bash .github/scripts/prepare-musl-entropy.sh /tmp)"
   export AWS_LC_SYS_CFLAGS="-DNDEBUG -ffunction-sections -fdata-sections -fvisibility=hidden -idirafter ${entropy_headers}"
   export RUSTFLAGS="-C link-arg=-fuse-ld=mold"

   cargo build -p scryer-launcher --profile release-launcher --locked --target x86_64-unknown-linux-musl
   cargo build -p scryer --profile release-lean --locked --target x86_64-unknown-linux-musl
   ```

3. **Package the Alpine image** using `docker/scryer.Dockerfile`:

   ```bash
   mkdir -p /tmp/scryer-docker-ctx/amd64
   install -m 0755 target/x86_64-unknown-linux-musl/release-lean/scryer /tmp/scryer-docker-ctx/amd64/scryer
   install -m 0755 target/x86_64-unknown-linux-musl/release-launcher/scryer-launcher /tmp/scryer-docker-ctx/amd64/scryer-launcher
   DOCKER_BUILDKIT=1 docker build \
     --build-arg TARGETARCH=amd64 \
     --label org.opencontainers.image.version=0.24.0-direct \
     --label org.opencontainers.image.revision="$(git rev-parse --short HEAD)" \
     -t scryer:0.24.0-direct \
     -f docker/scryer.Dockerfile /tmp/scryer-docker-ctx
   ```
