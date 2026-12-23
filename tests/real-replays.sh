set -eu

api=https://api.deadlock-api.com
user_agent="remcoder-real-replays (https://github.com/xescure/remcoder)"
profiles="light balanced max"
candidates_per_replay=8
hour=3600

usage() {
  echo "usage: real-replays.sh COUNT PROGRAM [ARGUMENT...]" >&2
  echo "Packs COUNT recent public Deadlock replays with every profile, restores them and compares." >&2
  echo "Exit 0: all exact at level entities. 1: a replay failed. 3: could not get COUNT replays." >&2
  exit 2
}

absolute() {
  case $1 in
    /* | [A-Za-z]:*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$(pwd)" "$1" ;;
  esac
}

failures=0
tested=0

finish() {
  status=$?
  cd /
  rm -rf "$work"
  if [ "$failures" -gt 0 ]; then
    echo "real-replays: FAILED: $failures of the packs above did not restore exactly at level entities" >&2
    exit 1
  fi
  exit "$status"
}

could_not_test() {
  echo "real-replays: could not test: $*" >&2
  echo "real-replays: $tested of $count replays tested; this is not a result about remcoder" >&2
  exit 3
}

skip() {
  echo "real-replays: skipping match $id: $*" >&2
}

fail() {
  echo "real-replays: FAILED match $id profile $profile: $*" >&2
  failures=$((failures + 1))
}

fetch() {
  curl -sS -A "$user_agent" --retry 2 --retry-max-time 120 --max-filesize 1073741824 \
    -o "$2" -w '%{http_code}' "$1" </dev/null
}

whole_number() {
  case $1 in
    '' | *[!0-9]*) return 1 ;;
  esac
}

ratio() {
  awk -v a="$1" -v b="$2" 'BEGIN { printf "%.2f", a / b }'
}

[ $# -ge 2 ] || usage
count=$1
shift
whole_number "$count" && [ "$count" -gt 0 ] || usage
for word do
  shift
  [ ! -e "$word" ] || word=$(absolute "$word")
  set -- "$@" "$word"
done
for tool in curl jq zstd bzip2 od dd cmp awk; do
  command -v "$tool" >/dev/null 2>&1 || { echo "real-replays: $tool is missing" >&2; exit 2; }
done

work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/real-replays.XXXXXX")
trap finish EXIT
trap 'exit 130' INT TERM
cd "$work"

hours_back=$(($(od -An -N1 -tu1 /dev/urandom | tr -d ' ') % 45 + 4))
newest=$(($(date +%s) - (hours_back - 1) * hour))
oldest=$((newest - hour))
listing="$api/v1/matches/metadata?include_info=true&min_unix_timestamp=$oldest&max_unix_timestamp=$newest"
listing="$listing&min_duration_s=600&order_by=start_time&order_direction=desc&limit=$((count * candidates_per_replay))"
code=$(fetch "$listing" matches.json) || code=000
[ "$code" = 200 ] || could_not_test "the match listing answered HTTP $code"
jq -r '[.[] | select((.match_id | type) == "number" and (.duration_s | type) == "number")]
  | sort_by(.duration_s) | .[] | "\(.match_id) \(.duration_s)"' matches.json >candidates ||
  could_not_test "the match listing is not the expected JSON"
rm matches.json
listed=$(wc -l <candidates | tr -d ' ')
[ "$listed" -ge "$count" ] || could_not_test "the listing holds $listed matches, $count needed"
echo "real-replays: $listed matches that started $((hours_back - 1)) to $hours_back hours ago, testing $count across their lengths"

bucket=0
while [ "$bucket" -lt "$count" ]; do
  first=$((bucket * listed / count + 1))
  last=$(((bucket + 1) * listed / count))
  bucket=$((bucket + 1))
  sed -n "${first},${last}p" candidates >bucket
  got=
  while read -r id seconds; do
    profile=
    code=$(fetch "$api/v1/matches/$id/salts?disable_steam=true" salts.json) || code=000
    case $code in
      200) ;;
      404) skip "no salts known"; continue ;;
      *) could_not_test "the salts of match $id answered HTTP $code" ;;
    esac
    cluster=$(jq -r '.cluster_id // empty' salts.json)
    salt=$(jq -r '.replay_salt // empty' salts.json)
    rm salts.json
    if ! whole_number "$cluster" || ! whole_number "$salt"; then
      skip "no replay salt known"
      continue
    fi

    code=$(fetch "http://replay$cluster.valve.net/1422450/${id}_$salt.dem.bz2" download) || code=000
    [ "$code" = 200 ] || { rm -f download; skip "the replay server answered HTTP $code"; continue; }
    downloaded=$(wc -c <download | tr -d ' ')
    magic=$(od -An -tx1 -N4 download | tr -d ' \n')
    case $magic in
      28b52ffd) zstd -dqc download >replay.dem || { rm -f download replay.dem; skip "zstd could not decompress it"; continue; } ;;
      425a68*) bzip2 -dc download >replay.dem || { rm -f download replay.dem; skip "bzip2 could not decompress it"; continue; } ;;
      *) rm -f download; skip "unknown compression, magic $magic"; continue ;;
    esac
    rm download
    [ "$(dd if=replay.dem bs=7 count=1 2>/dev/null)" = PBDEMS2 ] || { rm replay.dem; skip "not a PBDEMS2 replay"; continue; }

    for profile in $profiles; do
      if ! "$@" pack --verify --json --profile "$profile" -o "$profile.remc" replay.dem </dev/null >"$profile.json"; then
        fail "pack exited with an error"
        rm -f "$profile.remc" "$profile.json"
        continue
      fi
      report=$(jq -r '"\(.level) \(.stepped_down | length) \(.original_bytes) \(.archive_bytes) \(.seconds.pack) \(.verified)"' "$profile.json") ||
        report="unreadable 1 0 1 0 false"
      read -r level steps original archived pack_seconds verified <<EOF
$report
EOF
      if [ "$level" != entities ] || [ "$steps" != 0 ]; then
        fail "packed at level $level, not entities; stepped down: $(jq -c .stepped_down "$profile.json")"
      elif [ "$verified" != true ]; then
        fail "packed with --verify but not marked as verified"
      elif ! "$@" pack --profile "$profile" -o "$profile-unchecked.remc" replay.dem </dev/null >/dev/null; then
        fail "pack without --verify exited with an error"
      elif ! "$@" verify "$profile-unchecked.remc" </dev/null >/dev/null; then
        fail "the archive packed without --verify does not verify"
      elif ! "$@" unpack -o "$profile.dem" "$profile.remc" </dev/null >/dev/null; then
        fail "unpack exited with an error"
      elif ! cmp -s replay.dem "$profile.dem"; then
        fail "the restored replay differs from the download"
      else
        echo "real-replays: match $id ($((seconds / 60)) min) $profile: replay $original, Valve's $downloaded, archive $archived bytes; $(ratio "$original" "$archived")x the replay, $(ratio "$downloaded" "$archived")x Valve's; packed in ${pack_seconds%.*} s; restores exactly at level $level"
      fi
      rm -f "$profile.remc" "$profile-unchecked.remc" "$profile.dem" "$profile.json"
    done
    rm replay.dem
    tested=$((tested + 1))
    got=yes
    break
  done <bucket
  [ -n "$got" ] || could_not_test "none of the $((last - first + 1)) matches of length group $bucket has a downloadable replay"
done
rm bucket candidates

[ "$failures" -eq 0 ] || exit 1
echo "real-replays: $tested of $count replays restore exactly at level entities with profiles $profiles"
