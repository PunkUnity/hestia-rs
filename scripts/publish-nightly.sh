#!/usr/bin/env bash
# Replace the nightly release: publish-nightly.sh TITLE NOTES_FILE FILE...
#
# The files are uploaded to a draft first, and the old nightly is only removed
# when the draft is complete. A failed upload leaves the old downloads alone.
#
# GitHub doesn't let the token of a workflow publish a commit whose workflow
# files differ from those on the default branch. That happens when a workflow
# change is merged while an older commit is still being built. This build then
# leaves the nightly to the build of the newer commit.
set -euo pipefail

title=$1
notes=$2
shift 2
repo="repos/$GITHUB_REPOSITORY"
draft_tag="nightly-upload-$GITHUB_SHA"

remove_drafts() {
    local ids id
    ids=$(gh api --paginate "$repo/releases?per_page=100" \
        --jq '.[] | select(.draft and (.tag_name | startswith("nightly-upload-"))) | .id') || return 1
    for id in $ids; do
        gh api -X DELETE "$repo/releases/$id" || return 1
    done
}

move_tag() {
    if gh api "$repo/git/ref/tags/nightly" > /dev/null; then
        gh api -X PATCH "$repo/git/refs/tags/nightly" -f sha="$GITHUB_SHA" -F force=true > /dev/null
    else
        gh api -X POST "$repo/git/refs" -f ref=refs/tags/nightly -f sha="$GITHUB_SHA" > /dev/null
    fi
}

leave_to_newer_build() {
    git fetch --quiet origin main || return 0
    if ! git diff --quiet "$GITHUB_SHA" FETCH_HEAD -- .github/workflows; then
        remove_drafts || true
        echo "::notice::A newer commit on main changed the workflows. This build leaves the nightly to the build of that commit."
        exit 0
    fi
}

prepare() {
    remove_drafts &&
        gh release create "$draft_tag" "$@" --repo "$GITHUB_REPOSITORY" --draft --prerelease \
            --target "$GITHUB_SHA" --title "$title" --notes-file "$notes" &&
        draft=$(gh api --paginate "$repo/releases?per_page=100" \
            --jq ".[] | select(.draft and .tag_name == \"$draft_tag\") | .id") &&
        [[ "$draft" =~ ^[0-9]+$ ]] &&
        leave_to_newer_build &&
        move_tag
}

swap() {
    local old
    if old=$(gh api "$repo/releases/tags/nightly" --jq .id); then
        # An earlier try worked, and only the answer got lost.
        [[ "$old" != "$draft" ]] || return 0
        gh api -X DELETE "$repo/releases/$old" || return 1
    fi
    gh api -X PATCH "$repo/releases/$draft" -f tag_name=nightly -F draft=false -F prerelease=true > /dev/null
}

pause() {
    if [[ "$1" != 3 ]]; then
        sleep "${RETRY_SECONDS:-20}"
    fi
}

draft=
ready=false
for attempt in 1 2 3; do
    if prepare "$@"; then
        ready=true
        break
    fi
    leave_to_newer_build
    pause "$attempt"
done
if [[ "$ready" != true ]]; then
    remove_drafts || true
    echo "::error::Could not upload the new nightly. The old one is still there."
    exit 1
fi

for attempt in 1 2 3; do
    if swap; then
        echo "Published $title"
        exit 0
    fi
    pause "$attempt"
done
echo "::error::Could not publish the uploaded draft $draft_tag."
exit 1
