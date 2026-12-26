#!/usr/bin/env bash
set -euo pipefail

# Apply the isolated direct-metadata patch onto a newer upstream Scryer release.
# Usage: ./scripts/apply-direct-patch.sh <upstream-ref> [patch-commit]
# Example: ./scripts/apply-direct-patch.sh scryer-v0.24.0

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Usage: $0 <upstream-ref> [patch-commit]" >&2
  echo "Example: $0 scryer-v0.24.0" >&2
  exit 64
fi

UPSTREAM_REF="$1"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

if [[ -n "$(git status --porcelain)" ]]; then
  echo "Error: working tree is dirty. Commit or stash changes first." >&2
  exit 1
fi

PATCH_COMMIT="${2:-}"
if [[ -z "$PATCH_COMMIT" ]]; then
  PATCH_COMMIT="$(git log --all -n 1 --format=%H -- crates/scryer-infrastructure-metadata/src/metadata/direct/mod.rs)"
  if [[ -z "$PATCH_COMMIT" ]]; then
    echo "Error: could not auto-detect direct-metadata patch commit; pass it as the 2nd argument." >&2
    exit 1
  fi
fi

echo "Fetching upstream tags and branches..."
git fetch upstream --tags

if ! git rev-parse --verify "${UPSTREAM_REF}^{commit}" >/dev/null 2>&1; then
  echo "Error: upstream ref '$UPSTREAM_REF' not found." >&2
  exit 1
fi

VERSION_SLUG="${UPSTREAM_REF#scryer-v}"
VERSION_SLUG="${VERSION_SLUG#upstream/release-}"
VERSION_SLUG="${VERSION_SLUG#upstream/}"
BRANCH_NAME="feat/direct-metadata-${VERSION_SLUG}"

if git show-ref --verify --quiet "refs/heads/${BRANCH_NAME}"; then
  echo "Error: branch '${BRANCH_NAME}' already exists." >&2
  exit 1
fi

echo "Creating branch '${BRANCH_NAME}' from '${UPSTREAM_REF}'..."
git checkout -b "$BRANCH_NAME" "$UPSTREAM_REF"

echo "Initializing submodules..."
git submodule update --init --recursive

echo "Cherry-picking direct-metadata patch ${PATCH_COMMIT:0:9}..."
if ! git cherry-pick "$PATCH_COMMIT"; then
  cat <<'EOF'

Cherry-pick paused due to merge conflict(s).
Most conflicts occur in crates/scryer/src/main.rs around SMG warmup/bootstrap wiring.
Resolve the conflict(s), then run:
  git add <resolved-files>
  git cherry-pick --continue
  cargo check --workspace --tests
  cargo test -p scryer-infrastructure-metadata direct
EOF
  exit 1
fi

# Second local patch: watch sync passes over Plex history of removed media.
# Drop it once upstream stops failing the whole read on such rows.
PLEX_FIX_COMMIT="12821456a"
echo "Cherry-picking Plex watch-history fix $PLEX_FIX_COMMIT..."
if ! git cherry-pick "$PLEX_FIX_COMMIT"; then
  echo "Resolve the conflict(s), then run: git cherry-pick --continue" >&2
  exit 1
fi

cat <<EOF

Patch applied cleanly to '${BRANCH_NAME}'.
Next steps to verify for trait/struct drift and build:
  1. cargo check --workspace --tests
  2. cargo test -p scryer-infrastructure-metadata direct
  3. (If you fixed any new fields/methods) git add -A && git commit --amend --no-edit
  4. See docs/DIRECT_METADATA.md for web UI + static musl Docker build instructions.
EOF
