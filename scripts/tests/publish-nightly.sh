#!/usr/bin/env bash
# Tests scripts/publish-nightly.sh against a stand-in for gh that keeps the
# releases in a JSON file.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"

git init -q -b main origin
git -C origin config user.name "CI Test"
git -C origin config user.email "ci@example.invalid"
commit() {
    mkdir -p "origin/$(dirname "$1")"
    printf '%s\n' "$2" > "origin/$1"
    git -C origin add -- "$1"
    git -C origin commit -qm "$2"
}
commit .github/workflows/ci.yml first
built="$(git -C origin rev-parse HEAD)"
git clone -q "file://$tmp/origin" checkout
echo app > checkout/hestia.apk
echo notes > checkout/notes.md

mkdir bin
cat > bin/gh <<'GH'
#!/usr/bin/env bash
set -euo pipefail
change() { jq "$@" "$STATE" > "$STATE.new" && mv "$STATE.new" "$STATE"; }
# REFUSE names the step to refuse and how often.
refuse() {
    [[ "${REFUSE%:*}" == "$1" ]] || return 0
    local left
    left="$(cat "$STATE.left" 2>/dev/null || echo "${REFUSE#*:}")"
    ((left > 0)) || return 0
    echo $((left - 1)) > "$STATE.left"
    exit 1
}
filter=. method=GET path= force=
declare -A fields=()
if [[ "$1 $2" == "release create" ]]; then
    tag=$3
    [[ "$*" == *" --draft "* && "$*" == *" --prerelease "* ]] || exit 9
    change --arg tag "$tag" '.releases += [{id: .next, tag_name: $tag, draft: true, files: 0}] | .next += 1'
    refuse upload
    change --arg tag "$tag" '(.releases[] | select(.tag_name == $tag)).files = 1'
    exit
fi
[[ "$1" == api ]] || exit 9
shift
while (($#)); do
    case "$1" in
        -X) method=$2; shift ;;
        --jq) filter=$2; shift ;;
        -f|-F) fields["${2%%=*}"]="${2#*=}"; shift ;;
        --paginate) ;;
        *) path=$1 ;;
    esac
    shift
done
path=${path#repos/example/hestia/}
case "$method $path" in
    "GET releases?per_page=100") jq -r ".releases | $filter" "$STATE" ;;
    "GET releases/tags/nightly")
        jq -e '.releases[] | select(.tag_name == "nightly" and (.draft | not))' "$STATE" > "$STATE.one" || exit 1
        jq -r "$filter" "$STATE.one" ;;
    "GET git/ref/tags/nightly") jq -e '.tag' "$STATE" ;;
    "PATCH git/refs/tags/nightly") refuse tag; jq -e .tag "$STATE" > /dev/null; change --arg sha "${fields[sha]}" '.tag = $sha' ;;
    "POST git/refs") refuse tag; jq -e '.tag | not' "$STATE" > /dev/null; change --arg sha "${fields[sha]}" '.tag = $sha' ;;
    "DELETE releases/"*) change --argjson id "${path#releases/}" 'del(.releases[] | select(.id == $id))' ;;
    "PATCH releases/"*)
        jq -e --argjson id "${path#releases/}" 'any(.releases[]; .id == $id)' "$STATE" > /dev/null
        refuse publish
        [[ "${fields[draft]}" == false && "${fields[prerelease]}" == true ]]
        # One published release per tag.
        jq -e --arg tag "${fields[tag_name]}" 'any(.releases[]; .tag_name == $tag) | not' "$STATE" > /dev/null
        change --argjson id "${path#releases/}" --arg tag "${fields[tag_name]}" \
            '(.releases[] | select(.id == $id)) |= (.tag_name = $tag | .draft = false)'
        refuse answer ;;
    *) echo "unexpected: $method $path" >&2; exit 9 ;;
esac
GH
chmod +x bin/gh

old='{"next": 3, "tag": "old", "releases": [{"id": 1, "tag_name": "v1", "draft": false, "files": 1}, {"id": 2, "tag_name": "nightly", "draft": false, "files": 1}]}'
leftover='{"next": 3, "tag": "old", "releases": [{"id": 1, "tag_name": "nightly-upload-older", "draft": true, "files": 0}, {"id": 2, "tag_name": "nightly", "draft": false, "files": 1}]}'
first='{"next": 1, "tag": null, "releases": []}'

check() {
    local name="$1" before="$2" refuse="$3" status="$4" releases="$5" tag="$6" got=0
    echo "$before" > state
    rm -f state.left
    (cd checkout && PATH="$tmp/bin:$PATH" STATE="$tmp/state" REFUSE="$refuse" RETRY_SECONDS=0 \
        GITHUB_REPOSITORY=example/hestia GITHUB_SHA="$built" \
        bash "$root/scripts/publish-nightly.sh" "Nightly" notes.md hestia.apk) > log 2>&1 || got=$?
    local result
    result="$(jq -r '[.releases[] | "\(.id) \(.tag_name)\(if .draft then " draft" else "" end) \(.files)"] | join(", ")' state)"
    if [[ "$got" != "$status" || "$result" != "$releases" || "$(jq -r .tag state)" != "$tag" ]]; then
        printf '%s: status %s, releases "%s", tag %s\n' "$name" "$got" "$result" "$(jq -r .tag state)" >&2
        cat log >&2
        return 1
    fi
}

check "replaces the nightly" "$old" none:0 0 "1 v1 1, 3 nightly 1" "$built"
check "publishes the first nightly" "$first" none:0 0 "1 nightly 1" "$built"
check "removes a leftover draft" "$leftover" none:0 0 "3 nightly 1" "$built"
check "tries a failed upload again" "$old" upload:2 0 "1 v1 1, 5 nightly 1" "$built"
check "tries the tag again" "$old" tag:1 0 "1 v1 1, 4 nightly 1" "$built"
check "tries to publish again" "$old" publish:2 0 "1 v1 1, 3 nightly 1" "$built"
check "keeps the new nightly when the answer gets lost" "$old" answer:1 0 "1 v1 1, 3 nightly 1" "$built"
check "keeps the old nightly when the upload fails" "$old" upload:3 1 "1 v1 1, 2 nightly 1" old
check "keeps the old nightly when the tag can't move" "$old" tag:3 1 "1 v1 1, 2 nightly 1" old
commit src/main.rs second
check "still fails after an ordinary change on main" "$old" upload:3 1 "1 v1 1, 2 nightly 1" old
commit .github/workflows/ci.yml third
check "leaves the nightly to a build with newer workflows" "$old" upload:3 0 "1 v1 1, 2 nightly 1" old
check "also when only the tag is refused" "$old" tag:3 0 "1 v1 1, 2 nightly 1" old
check "also when nothing is refused yet" "$old" none:0 0 "1 v1 1, 2 nightly 1" old
mv origin away
check "publishes when main can't be compared" "$old" none:0 0 "1 v1 1, 3 nightly 1" "$built"
check "fails without a network" "$old" upload:3 1 "1 v1 1, 2 nightly 1" old
echo "Nightly publishing tests passed"
