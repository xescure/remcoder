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

steam_key='HKCU\Software\Valve\Steam'
replays_in_a_library=steamapps/common/Deadlock/game/citadel/replays

install_deadlock() {
  mkdir -p "$1/$replays_in_a_library"
  printf '"AppState"\n{\n\t"appid"\t\t"1422450"\n}\n' >"$1/steamapps/appmanifest_1422450.acf"
  cp replay.dem "$1/$replays_in_a_library/replay.dem"
}

library_list() {
  printf '"libraryfolders"\n{\n'
  number=0
  for library do
    printf '\t"%s"\n\t{\n\t\t"path"\t\t"%s"\n\t\t"label"\t\t""\n\t\t"apps"\n\t\t{\n\t\t}\n\t}\n' \
      "$number" "$(printf '%s\n' "$library" | sed 's/\\/\\\\/g')"
    number=$((number + 1))
  done
  printf '}\n'
}

runs_a_windows_program() {
  case "$1 ${2-}" in
    *.exe | *.exe\ *) return 0 ;;
    *) return 1 ;;
  esac
}

launcher_of_a_windows_program() {
  case "${2-}" in
    *.exe) printf '%s\n' "$1" ;;
  esac
}

registry() {
  if [ -n "$launcher" ]; then
    "$launcher" reg "$@" </dev/null
  else
    MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*' reg "$@" </dev/null
  fi
}

registry_works() {
  if [ -z "$launcher" ]; then
    command -v reg >/dev/null 2>&1 && command -v cygpath >/dev/null 2>&1 || return 1
  fi
  registry query 'HKCU\Software' >/dev/null 2>&1
}

windows_path() {
  if [ -n "$launcher" ]; then
    printf 'Z:%s\n' "$1" | sed 's|/|\\|g'
  else
    cygpath -w "$1"
  fi
}

as_steam_writes_it_in_the_registry() {
  printf '%s\n' "$1" | sed 's|\\|/|g' | tr '[:upper:]' '[:lower:]'
}

save_steam_path() {
  created_key=
  saved_type=
  if ! registry query 'HKCU\Software\Valve' >/dev/null 2>&1; then
    created_key='HKCU\Software\Valve'
  elif ! registry query "$steam_key" >/dev/null 2>&1; then
    created_key=$steam_key
  elif saved=$(registry query "$steam_key" /v SteamPath 2>/dev/null | tr -d '\r' | grep '^ *SteamPath  '); then
    saved_type=$(printf '%s\n' "$saved" | sed 's/^ *SteamPath  *\(REG_[A-Z_]*\).*/\1/')
    saved_value=$(printf '%s\n' "$saved" | sed 's/^ *SteamPath  *REG_[A-Z_]*  *//')
  fi
  steam_path_saved=true
}

with_steam() {
  if [ "$platform" = linux ]; then
    HOME=$work/home "$@"
  else
    "$@"
  fi
}

restore_steam_path() {
  if [ -n "$created_key" ]; then
    registry delete "$created_key" /f
  elif [ -n "$saved_type" ]; then
    registry add "$steam_key" /v SteamPath /t "$saved_type" /d "$saved_value" /f
  else
    registry delete "$steam_key" /v SteamPath /f
  fi >/dev/null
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
  if [ -n "$steam_path_saved" ] && ! restore_steam_path; then
    echo "smoke: could not restore $steam_key SteamPath" >&2
    status=1
  fi
  [ "$status" -eq 0 ] || cat "$work/reports" >&2 2>/dev/null
  rm -rf "$work"
  [ "$status" -eq 0 ] || echo "smoke: failed" >&2
  exit "$status"
}

steam_path_saved=
work=$(mktemp -d)
trap finish EXIT
trap 'exit 1' HUP INT TERM
cd "$work"
cp "$replay" replay.dem

for profile in light balanced max; do
  "$@" pack --profile "$profile" -o "$profile.remc" replay.dem </dev/null >/dev/null
  "$@" unpack -o "$profile.dem" "$profile.remc" </dev/null >/dev/null
  cmp replay.dem "$profile.dem"
  "$@" verify "$profile.remc" </dev/null >/dev/null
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

"$@" pack --profile light --verify -o light-verified.remc replay.dem </dev/null >/dev/null
mkdir removal
cp replay.dem removal/replay.dem
"$@" pack --profile light --remove-original removal </dev/null >/dev/null 2>>reports
[ ! -e removal/replay.dem ]
cmp light-verified.remc removal/replay.dem.remc
"$@" unpack --remove-archive removal </dev/null >/dev/null
[ ! -e removal/replay.dem.remc ]
cmp replay.dem removal/replay.dem
echo "smoke: removing the input after a proven pack and unpack restores exactly" >&2

launcher=$(launcher_of_a_windows_program "$@")
if ! runs_a_windows_program "$@"; then
  platform=$(uname -s | tr '[:upper:]' '[:lower:]')
elif registry_works; then
  platform=windows
else
  platform=
fi
case $platform in
  windows)
    steam=$work/steam
    expected=$(windows_path "$work/library/$replays_in_a_library")
    mkdir -p "$steam/steamapps"
    library_list "$(windows_path "$steam")" "$(windows_path "$work/library")" >"$steam/steamapps/libraryfolders.vdf"
    save_steam_path
    registry add "$steam_key" /v SteamPath /t REG_SZ \
      /d "$(as_steam_writes_it_in_the_registry "$(windows_path "$steam")")" /f >/dev/null
    ;;
  linux)
    steam=$work/home/.local/share/Steam
    expected=$work/library/$replays_in_a_library
    mkdir -p "$steam/steamapps"
    library_list "$steam" "$work/library" >"$steam/steamapps/libraryfolders.vdf"
    ;;
  *) platform= ;;
esac
if [ -n "$platform" ]; then
  install_deadlock library
  with_steam "$@" pack --game-folder </dev/null >/dev/null 2>steam.log
  tr -d '\r' <steam.log | grep -F -x -q "Deadlock replays: $expected" || {
    cat steam.log >&2
    echo "smoke: --game-folder did not name $expected" >&2
    exit 1
  }
  cmp balanced.remc "library/$replays_in_a_library/replay.dem.remc"
  with_steam "$@" verify --game-folder </dev/null >/dev/null 2>>reports
  echo "smoke: --game-folder finds the game in a second Steam library through the $platform Steam path and packs there" >&2
else
  echo "smoke: --game-folder skipped: no Steam path to point at on this platform" >&2
fi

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
