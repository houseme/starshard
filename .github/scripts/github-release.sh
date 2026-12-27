#!/usr/bin/env bash
# Run from a full checkout. Never create a tag or publish a crate here.
set -euo pipefail

repo=${GITHUB_REPOSITORY:?}
tag=${TAG:?}
[[ "$tag" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || {
    echo "Invalid version tag" >&2
    exit 1
}
version=${tag#v}
revision=$(git rev-parse --verify "refs/tags/$tag^{commit}")
git merge-base --is-ancestor "$revision" origin/main
if [[ "$GITHUB_EVENT_NAME" == push ]]; then
    [[ "$revision" == "$GITHUB_SHA" && -n "$EXPECTED" ]] || {
        echo "Expected the verified tag revision and archive checksum" >&2
        exit 1
    }
fi

# Fail on API errors instead of treating them as an absent release.
existing=$(gh api --paginate "repos/$repo/releases?per_page=100" |
    jq -c --arg tag "$tag" '.[] | select(.tag_name == $tag)')
if [[ -n "$existing" ]]; then
    jq -e '.draft == false' <<< "$existing" >/dev/null || {
        echo "An existing draft requires manual review" >&2
        exit 1
    }
    jq -r '.html_url' <<< "$existing"
    exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
name="starshard-$version"
archive="$tmp/$name.crate"
fetch() {
    curl -fsSL --retry 6 --retry-all-errors --max-time 30 -A "$repo release" "$@"
}
fetch "https://crates.io/api/v1/crates/starshard/$version" -o "$tmp/version.json"
checksum=$(jq -er --arg v "$version" '.version |
    select(.crate == "starshard" and .num == $v and .yanked == false) | .checksum' "$tmp/version.json")
[[ "$checksum" =~ ^[0-9a-f]{64}$ && "$checksum" == "${EXPECTED:-$checksum}" ]] || {
    echo "Registry checksum does not match the verified archive" >&2
    exit 1
}
fetch "https://static.crates.io/crates/starshard/$name.crate" -o "$archive"
echo "$checksum  $archive" | sha256sum -c -
tar -xOzf "$archive" "$name/.cargo_vcs_info.json" |
    jq -e --arg sha "$revision" '.git.sha1 == $sha and .git.dirty != true' >/dev/null

# Use the tagged changelog and resolve relative documentation links at that tag.
notes="$tmp/notes.md"
if git cat-file -e "$revision:CHANGELOG.md" 2>/dev/null; then
    git show "$revision:CHANGELOG.md" |
    awk -v heading="[$version]" '
        /^## / { selected = ($2 == heading); next }
        selected { print }
    ' | sed -E "s|\]\((\./)?([[:alnum:]_/-]+\.md[^)]*)\)|](https://github.com/$repo/blob/$tag/\2)|g" > "$notes"
fi
args=()
if [[ -s "$notes" ]] && grep -q '[^[:space:]]' "$notes"; then
    args+=(--notes-file "$notes")
else
    args+=(--generate-notes)
fi
if [[ "$version" == *-* ]]; then
    args+=(--prerelease --latest=false)
fi
[[ "$(gh api "repos/$repo/commits/refs/tags/$tag" --jq .sha)" == "$revision" ]] || {
    echo "Remote tag no longer matches the published crate" >&2
    exit 1
}
gh release create "$tag" "$archive" -R "$repo" --verify-tag --title "Starshard $version" "${args[@]}"
