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
shift
for word do
  shift
  [ ! -e "$word" ] || word=$(absolute "$word")
  set -- "$@" "$word"
done

finish() {
  status=$?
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
