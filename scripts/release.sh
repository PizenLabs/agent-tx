#!/usr/bin/env bash
# Bump the workspace version, commit, tag, and push a release.
#
# Usage:
#   ./scripts/release.sh <major|minor|patch|X.Y.Z>
#
# Examples:
#   ./scripts/release.sh patch      # 0.1.0 -> 0.1.1
#   ./scripts/release.sh 0.2.0
#
# Requires a clean working tree on main (override with RELEASE_BRANCH) and an
# origin remote (override with RELEASE_REMOTE). Pushing the annotated vX.Y.Z
# tag triggers .github/workflows/release.yml, which verifies the tag against
# Cargo.toml, publishes the crates, and creates the GitHub release.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

usage() {
    sed -n '2,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

if [[ $# -ne 1 ]]; then
    usage >&2
    exit 2
fi

case "$1" in
    -h|--help)
        usage
        exit 0
        ;;
esac

bump="$1"
branch="${RELEASE_BRANCH:-main}"
remote="${RELEASE_REMOTE:-origin}"

[[ -f Cargo.toml ]] || die "run from the agent-tx repository"
git rev-parse --is-inside-work-tree >/dev/null 2>&1 || die "not a git repository"
[[ -z "$(git status --porcelain)" ]] || die "working tree is not clean; commit or stash changes first"

current_branch="$(git branch --show-current)"
[[ "$current_branch" == "$branch" ]] || die "releases must be cut from ${branch} (current: ${current_branch:-detached HEAD})"

git remote get-url "$remote" >/dev/null 2>&1 || die "git remote '${remote}' not found"

read_workspace_version() {
    awk '
        /^\[workspace\.package\]$/ { in_package = 1; next }
        /^\[/ { in_package = 0 }
        in_package && /^version = "/ {
            sub(/^version = "/, "")
            sub(/"$/, "")
            print
            exit
        }
    ' Cargo.toml
}

current="$(read_workspace_version)"
[[ -n "$current" ]] || die "could not read [workspace.package] version from Cargo.toml"

if [[ "$bump" =~ ^(major|minor|patch)$ ]]; then
    [[ "$current" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] \
        || die "cannot apply '${bump}' to ${current}; pass an explicit X.Y.Z version"
    major="${BASH_REMATCH[1]}"
    minor="${BASH_REMATCH[2]}"
    patch="${BASH_REMATCH[3]}"
    case "$bump" in
        major) version="$((major + 1)).0.0" ;;
        minor) version="${major}.$((minor + 1)).0" ;;
        patch) version="${major}.${minor}.$((patch + 1))" ;;
    esac
else
    version="$bump"
    [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]] \
        || die "invalid version '${version}' (expected X.Y.Z or major|minor|patch)"
fi

[[ "$version" != "$current" ]] || die "workspace version is already ${current}"

tag="v${version}"
if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
    die "tag ${tag} already exists locally"
fi
remote_tags="$(git ls-remote --tags "$remote" "refs/tags/${tag}")" \
    || die "failed to query remote '${remote}'"
[[ -z "$remote_tags" ]] || die "tag ${tag} already exists on ${remote}"

tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT

OLD="$current" NEW="$version" awk '
    /^\[workspace\.package\]$/ { section = "package" }
    /^\[workspace\.dependencies\]$/ { section = "dependencies" }
    /^\[/ && $0 != "[workspace.package]" && $0 != "[workspace.dependencies]" { section = "" }
    section == "package" && $0 == "version = \"" ENVIRON["OLD"] "\"" {
        print "version = \"" ENVIRON["NEW"] "\""
        next
    }
    section == "dependencies" && $0 ~ /^tx-(core|policy|backend) = \{ path = "crates\/[^"]+", version = "[^"]+" \}$/ {
        sub("version = \"" ENVIRON["OLD"] "\"", "version = \"" ENVIRON["NEW"] "\"")
    }
    { print }
' Cargo.toml > "$tmp"
mv "$tmp" Cargo.toml

[[ "$(read_workspace_version)" == "$version" ]] \
    || die "failed to update [workspace.package] version in Cargo.toml"
for crate in tx-core tx-policy tx-backend; do
    grep -Fq "${crate} = { path = \"crates/${crate}\", version = \"${version}\" }" Cargo.toml \
        || die "failed to update ${crate} dependency version in Cargo.toml"
done

echo "Updating Cargo.lock for version ${version}"
cargo metadata --format-version 1 >/dev/null
echo "Checking workspace with locked dependencies"
cargo check --locked --workspace --quiet

echo "Bumping ${current} -> ${version}"
git add Cargo.toml Cargo.lock
git commit -m "chore(release): v${version}"
git tag -a "$tag" -m "Release version ${tag}"

if ! git push --atomic "$remote" "$branch" "refs/tags/${tag}"; then
    printf 'error: failed to push %s and %s to %s\n' "$branch" "$tag" "$remote" >&2
    printf 'The release commit and tag exist locally. Retry with:\n' >&2
    printf '  git push --atomic %s %s refs/tags/%s\n' "$remote" "$branch" "$tag" >&2
    exit 1
fi

printf 'Released %s: pushed %s and tag %s to %s\n' "$version" "$branch" "$tag" "$remote"
