# Shared portable compiler for the Windows smoke and release jobs.
setup_windows_nsis() {
  local version=3.13
  local checksum=ba63dffc4410ee89193e1cb5a41989991bd77c61068da17e3156d136b7b0b3d8
  local root archive header

  if [[ "$GITHUB_ACTIONS" != true || "$RUNNER_ENVIRONMENT" != github-hosted ]]; then
    echo "Set up the portable NSIS compiler on a GitHub-hosted runner" >&2
    return 1
  fi

  root="$(mktemp -d "$(cygpath -u "$RUNNER_TEMP")/kage-nsis.XXXXXXXX")" || return
  archive="$root/nsis.zip"
  curl --fail --silent --show-error --location --retry 3 --connect-timeout 15 --max-time 120 \
    --proto '=https' --proto-redir '=https' \
    "https://sourceforge.net/projects/nsis/files/NSIS%203/$version/nsis-$version.zip/download" \
    --output "$archive" || return
  printf '%s  %s\n' "$checksum" "$archive" | sha256sum --check - || return
  KAGE_NSIS_ARCHIVE="$(cygpath -aw "$archive")" KAGE_NSIS_ROOT="$(cygpath -aw "$root")" \
    powershell -NoProfile -NonInteractive -Command \
      'Expand-Archive -LiteralPath $env:KAGE_NSIS_ARCHIVE -DestinationPath $env:KAGE_NSIS_ROOT -ErrorAction Stop' || return

  KAGE_MAKENSIS="$root/nsis-$version/makensis.exe"
  export NSISDIR
  NSISDIR="$(cygpath -aw "$root/nsis-$version")"
  header="$(MSYS2_ARG_CONV_EXCL='*' "$KAGE_MAKENSIS" -HDRINFO)" || return
  if [[ "$header" =~ (^|[,[:space:]])NSIS_MAX_STRLEN=([0-9]+)(,|[[:space:]]|$) ]]; then
    export KAGE_NSIS_STRING_CAPACITY="${BASH_REMATCH[2]}"
    printf 'KAGE_NSIS_STRING_CAPACITY=%s\n' "$KAGE_NSIS_STRING_CAPACITY" >> "$GITHUB_ENV"
    printf 'Verified NSIS %s, string capacity %s\n' "$version" "$KAGE_NSIS_STRING_CAPACITY"
  else
    echo "Could not determine the NSIS string capacity" >&2
    return 1
  fi
}
