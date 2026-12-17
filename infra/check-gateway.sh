#!/bin/bash
# Checks a running gateway: what it must let through answers as the services do directly, and what
# it must refuse is refused by the gateway itself, not by a service behind it. Only reads.
# Needs the asset server running and a Movie with a video in the catalogue; a missing image or Show
# is skipped. Other addresses: GATEWAY=http://192.168.1.20:8088 ASSET_SERVER=… STORAGE=…
set -uo pipefail

gateway=${GATEWAY:-http://localhost:8088}
assets=${ASSET_SERVER:-http://localhost:8090}
storage=${STORAGE:-http://localhost:9000}

failed=0 skipped=0
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

ok()   { echo "  ok    $1"; }
bad()  { echo "  FAIL  $1"; failed=$((failed + 1)); }
skip() { echo "  skip  $1"; skipped=$((skipped + 1)); }

# fetch <body file> <curl arguments>: prints "<status> <content type> <length>"; the path stays as written
fetch() {
    curl --silent --globoff --path-as-is --max-time 30 --output "$1" \
        --write-out '%{http_code} %{content_type} %header{content-length}' "${@:2}"
}

# same <path on the gateway> <direct URL> <start of the expected status and type> [curl arguments]
same() {
    local path=$1 direct=$2 expected=$3 via to
    shift 3
    : > "$tmp/via"; : > "$tmp/to"
    via=$(fetch "$tmp/via" "$@" "$gateway$path")
    to=$(fetch "$tmp/to" "$@" "$direct")
    # Without a body, curl writes the headers instead, and those differ (date, request id)
    if [[ " $* " == *" --head "* ]]; then : > "$tmp/via"; : > "$tmp/to"; fi
    if [[ $via == "$to" && $via == "$expected"* ]] && cmp -s "$tmp/via" "$tmp/to"; then
        ok "$path $* ($via)"
    else
        bad "$path $*: gateway '$via', directly '$to', expected '$expected' and the same body"
    fi
}

# refused <path> [curl arguments]: 404 from the gateway itself
refused() {
    local path=$1 status
    shift
    : > "$tmp/via"
    status=$(fetch "$tmp/via" "$@" "$gateway$path")
    if [[ $status == 404* && $(< "$tmp/via") == "404 page not found" ]]; then
        ok "$path $*"
    else
        bad "$path $*: '$status' $(head -c 80 "$tmp/via" | tr -d '\0')"
    fi
}

# key <pattern>: the first match in the read API's answer on stdin
key() { grep -oE "$1" | head -n 1; }

movies=$(curl --silent --fail "$assets/movies") || { echo "no asset server at $assets" >&2; exit 1; }
hls=$(key 'final/[^"]+\.m3u8' <<< "$movies")
dash=$(key 'final/[^"]+\.mpd' <<< "$movies")
image=$(key '"image":"[^"]+' <<< "$movies")
image=${image#'"image":"'}
show=$(curl --silent "$assets/shows" | key '"id":[0-9]+')
show=${show#'"id":'}
[[ -n $hls && -n $dash ]] || { echo "no Movie with a video in the catalogue: upload one first" >&2; exit 1; }

# A player's way: master playlist -> playlist of one quality level -> segment
level=${hls%/*}/$(curl --silent "$storage/$hls" | grep -v '^#' | grep -m 1 .)
segment=${level%/*}/$(curl --silent "$storage/$level" | grep -v '^#' | grep -m 1 .)
folder=${hls#final/}
folder=final/${folder%%/*}

echo "let through, the same as directly:"
same /api/movies "$assets/movies" '200 application/json'
same /api/movies "$assets/movies" '200 application/json' --head
same /api/shows "$assets/shows" '200 application/json'
if [[ -n $show ]]; then
    same "/api/shows/$show/seasons" "$assets/shows/$show/seasons" '200 application/json'
else
    skip "/api/shows/{id}/seasons: no Show in the catalogue"
fi
if [[ -n $image ]]; then
    same "/api/images/$image" "$assets/images/$image" '200 image/'
else
    skip "/api/images/…: the first Movies have no image"
fi
same "/$hls" "$storage/$hls" '200 application/vnd.apple.mpegurl'
same "/$dash" "$storage/$dash" '200 application/dash+xml'
same "/$segment" "$storage/$segment" '200 video/mp2t'
same "/$segment" "$storage/$segment" '200 video/mp2t' --head
same "/$segment" "$storage/$segment" '206 video/mp2t' --range 1000-1999

echo "refused by the gateway:"
while read -r path; do
    refused "$path"
done << END
/
/api
/api/
/api/admin/jobs
/admin/jobs
/api/api-docs
/api-docs
/api/openapi.json
/ingest/
/ingest/movies/
/assets/
/assets/${image:-posters/any.jpg}
/final
/final/
/final/?list-type=2
/final?list-type=2
/$folder/
/rustfs/console/
/health
/dashboard/
/api/rawdata
/api/../admin/jobs
/api/movies/../admin/jobs
/api/movies/%2e%2e/admin/jobs
/api/movies/..%2fadmin/jobs
/api/movies/%2E%2E%2Fadmin%2Fjobs
/api/movies/%252e%252e/admin/jobs
/api/movies/..;/admin/jobs
/api/images/..%2f..%2fadmin%2fjobs
/api/images/..%5cadmin
/api../admin/jobs
/api./admin/jobs
/api//admin/jobs
//admin/jobs
/api/%61dmin/jobs
/api%2fadmin/jobs
/api/movies%00
/api/ADMIN/jobs
/API/movies
/final/../ingest/movies/
/final/%2e%2e/ingest/movies/
/final/..%2fingest%2fmovies%2f
/final/..%5cingest/movies/
/final/..;/ingest/movies/
/final/%252e%252e/ingest/movies/
/final%2f..%2fingest/movies/
/$folder/../../ingest/movies/
/$folder/..%2f..%2fingest/movies/
//ingest/movies/
/%69ngest/movies/
/FINAL/${hls#final/}
END
for method in POST PUT DELETE PATCH OPTIONS; do
    refused /api/movies --request "$method"
    refused "/$hls" --request "$method"
done

echo
echo "$failed failed, $skipped skipped"
[[ $failed -eq 0 ]]
