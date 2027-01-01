#!/usr/bin/env bash
# Resolve the release input for .github/workflows/release.yml's `resolve` job.
#
# Normal (tag push or dispatch with `tag` only): validate the version-tag
# shape, resolve exactly refs/tags/<tag> to the one commit it points at (a
# same-named branch cannot influence it), and echo
#
#   tag=<tag> commit=<40-hex sha> trial=false
#
# Trial (dispatch with `commit` only): the input must be a full 40-hex commit
# SHA that origin already has — no tag is involved, and no tag can be given
# alongside it. The commit's own Cargo.toml version names a stand-in tag, e.g.
# v0.5.0-trial. Outputs:
#
#   tag=v0.5.0-trial commit=<sha> trial=true
#
# The `github-release` job's `if:` keys on trial=false; a trial that also names
# a tag is rejected here instead, so it can never reach release creation.
#
#   packaging/resolve-release.sh <tag-input> <commit-input>
set -euo pipefail

tag_input=${1:-}
commit_input=${2:-}

if [ -n "$tag_input" ] && [ -n "$commit_input" ]; then
  echo "::error::give either a tag or a trial commit, not both" >&2
  exit 1
fi

if [ -n "$commit_input" ]; then
  if ! printf '%s' "$commit_input" | grep -Eq '^[0-9a-f]{40}$'; then
    echo "::error::'$commit_input' is not a full 40-character commit SHA (git rev-parse <ref> prints one)" >&2
    exit 1
  fi
  # The commit must already exist on origin — the later jobs check it out.
  if ! git fetch --quiet origin "$commit_input" 2>/dev/null; then
    echo "::error::commit '$commit_input' is not on origin (or could not be fetched)" >&2
    exit 1
  fi
  version=$(git show "$commit_input:Cargo.toml" |
    awk -F'"' '$1 ~ /^version[[:space:]]*=/ {print $2; exit}')
  if ! printf '%s' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; then
    echo "::error::Cargo.toml at '$commit_input' has no plain X.Y.Z version (got '$version')" >&2
    exit 1
  fi
  trial_tag="v${version}-trial"
  echo "tag=$trial_tag"
  echo "commit=$commit_input"
  echo "trial=true"
  echo "trial run: stand-in tag $trial_tag for commit $commit_input (recipes from ${GITHUB_SHA:-?})"
  exit 0
fi

if [ -z "$tag_input" ]; then
  echo "::error::give a version tag (vX.Y.Z[-pre]) or a 40-character trial commit SHA" >&2
  exit 1
fi

TAG=$tag_input
# Bare version tag only: no branch names, SHAs, or full refs.
if ! printf '%s' "$TAG" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$'; then
  echo "::error::'$TAG' is not a version tag (vX.Y.Z[-pre])" >&2
  exit 1
fi
# Exactly refs/tags/<tag>, peeled to the commit it points at.
line=$(git ls-remote --tags origin "refs/tags/${TAG}^{}" "refs/tags/${TAG}")
COMMIT=$(printf '%s\n' "$line" | awk '$2=="refs/tags/'"$TAG"'^{}" {print $1}')
[ -n "$COMMIT" ] || COMMIT=$(printf '%s\n' "$line" | awk '$2=="refs/tags/'"$TAG"'" {print $1}')
if [ -z "$COMMIT" ]; then
  echo "::error::tag '$TAG' does not exist on origin" >&2
  exit 1
fi
if [ "${GITHUB_EVENT_NAME:-}" != "workflow_dispatch" ] && [ "$COMMIT" != "${GITHUB_SHA:-}" ]; then
  echo "::error::tag '$TAG' resolves to $COMMIT, not the pushed ${GITHUB_SHA:-?}" >&2
  exit 1
fi
echo "tag=$TAG"
echo "commit=$COMMIT"
echo "trial=false"
echo "releasing $TAG at $COMMIT (recipes from ${GITHUB_SHA:-?})"
