set -eu

usage() {
  echo "usage: smoke.sh [--expect SUMS] REPLAY PROGRAM [ARGUMENT...]" >&2
  exit 2
}

absolute() {
  case $1 in
    /* | [A-Za-z]:*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$(pwd)" "$1" ;;
  esac
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

expect=
if [ "${1-}" = --expect ]; then
  [ $# -ge 2 ] || usage
  expect=$(absolute "$2")
  shift 2
fi
[ $# -ge 2 ] || usage
replay=$(absolute "$1")
golden=$(dirname "$(absolute "$0")")/golden
shift
for word do
  shift
  [ ! -e "$word" ] || word=$(absolute "$word")
  set -- "$@" "$word"
done

finish() {
  status=$?
  [ "$status" -eq 0 ] || cat "$work/reports" >&2 2>/dev/null
  rm -rf "$work"
  [ "$status" -eq 0 ] || echo "smoke: failed" >&2
  exit "$status"
}

work=$(mktemp -d)
trap finish EXIT
cd "$work"
cp "$replay" replay.dem

for profile in light balanced max; do
  "$@" pack --profile "$profile" -o "$profile.remc" replay.dem </dev/null >/dev/null
  "$@" unpack -o "$profile.dem" "$profile.remc" </dev/null >/dev/null
  cmp replay.dem "$profile.dem"
  echo "smoke: $profile restores exactly" >&2
done

mkdir bare
cp replay.dem bare/replay.dem
"$@" bare/replay.dem </dev/null >/dev/null
cmp balanced.remc bare/replay.dem.remc
rm bare/replay.dem
"$@" bare/replay.dem.remc </dev/null >/dev/null
cmp replay.dem bare/replay.dem
echo "smoke: bare-file mode packs like balanced and restores exactly" >&2

mkdir folder
cp replay.dem folder/replay.dem
cp replay.dem folder/next.dem.partial
echo notes >folder/notes.txt
"$@" pack --profile light folder </dev/null >/dev/null
cmp light.remc folder/replay.dem.remc
"$@" pack --profile light folder </dev/null >/dev/null
cmp replay.dem folder/next.dem.partial
[ ! -e folder/next.dem.partial.remc ]
[ ! -e folder/notes.txt.remc ]
echo "smoke: a folder packs its *.dem only, and a second run skips them" >&2

"$@" pack --profile light - -o - <replay.dem >piped.remc 2>>reports
cmp light.remc piped.remc
"$@" unpack - -o - <piped.remc >piped.dem 2>>reports
cmp replay.dem piped.dem
echo "smoke: standard input and output carry archives and replays exactly" >&2

mkdir removal
cp replay.dem removal/replay.dem
"$@" pack --profile light --remove-original removal </dev/null >/dev/null 2>>reports
[ ! -e removal/replay.dem ]
cmp light.remc removal/replay.dem.remc
"$@" unpack --remove-archive removal </dev/null >/dev/null
[ ! -e removal/replay.dem.remc ]
cmp replay.dem removal/replay.dem
echo "smoke: removing the input after a proven pack and unpack restores exactly" >&2

restored_golden=0
for archive in "$golden"/*.remc; do
  [ -e "$archive" ] || continue
  name=$(basename "$archive" .remc)
  cp "$archive" "golden-$name.remc"
  "$@" unpack -o "golden-$name.dem" "golden-$name.remc" </dev/null >/dev/null
  recorded=$(cut -d' ' -f1 "$golden/$name.sha256")
  if [ "$(sha256 "golden-$name.dem")" != "$recorded" ]; then
    echo "smoke: golden archive $name does not restore to $recorded" >&2
    exit 1
  fi
  restored_golden=$((restored_golden + 1))
done
echo "smoke: $restored_golden golden archives restore to their recorded SHA-256" >&2

for profile in light balanced max; do
  printf '%s  %s\n' "$(sha256 "$profile.remc")" "$profile.remc"
done >sums

if [ -n "$expect" ]; then
  if ! diff "$expect" sums >&2; then
    echo "smoke: archives differ from $expect" >&2
    exit 1
  fi
  echo "smoke: archives equal $expect" >&2
fi
cat sums
