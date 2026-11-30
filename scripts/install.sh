#!/bin/bash
# Installs the latest xReveal on macOS with no Gatekeeper warning:
#
#   curl -fsSL https://raw.githubusercontent.com/pwn233/xReveal/main/scripts/install.sh | bash
#
# xReveal isn't notarised (that needs a paid Apple Developer ID), so macOS blocks it when it comes
# from a browser, which marks the download as quarantined. curl doesn't add that mark, so the app this
# script downloads opens straight away. It's the same release .zip as on GitHub Releases, checked
# against the release's SHA256SUMS and its code signature before it's installed.
#
# Env:   XREVEAL_VERSION      a tag to install (e.g. v0.1.1; default: the latest release)
#        XREVEAL_INSTALL_DIR  where xReveal.app goes (default: /Applications, else ~/Applications)
#
# Runs on the bash 3.2 that ships with macOS. Everything is in main(), so a download cut short runs
# nothing.
set -euo pipefail

repo="pwn233/xReveal"

say() { printf '\033[1mxReveal:\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31mxReveal:\033[0m %s\n' "$*" >&2; exit 1; }

main() {
  [[ "$(uname -s)" == Darwin ]] || fail "this installer is for macOS. On Windows, download the installer from https://github.com/$repo/releases/latest"
  [[ "$(uname -m)" == arm64 ]] || fail "xReveal needs a Mac with Apple silicon (M1 or later)."
  local major
  major=$(sw_vers -productVersion | cut -d. -f1)
  (( major >= 12 )) || fail "xReveal needs macOS 12 or later."

  # The latest release's tag, from where GitHub redirects /releases/latest (no API rate limit).
  local tag="${XREVEAL_VERSION:-}"
  if [[ -z "$tag" ]]; then
    tag=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest") \
      || fail "couldn't reach GitHub. Check your connection and try again."
    tag="${tag##*/}"
  fi
  [[ "$tag" == v* ]] || fail "couldn't find the latest release (got '$tag')."
  local version="${tag#v}"
  local zip="xReveal-$version-macos-arm64.zip"
  local base="https://github.com/$repo/releases/download/$tag"

  # Global, not local: the EXIT trap runs after main returns.
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT

  say "downloading xReveal $version..."
  curl -fL --progress-bar -o "$tmp/$zip" "$base/$zip" || fail "couldn't download $zip from $tag."
  curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" || fail "couldn't download the checksums for $tag."
  local want got
  want=$(awk -v f="$zip" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
  got=$(shasum -a 256 "$tmp/$zip" | awk '{ print $1 }')
  [[ -n "$want" && "$want" == "$got" ]] || fail "the download doesn't match the release's checksum. Nothing was installed."

  ditto -x -k "$tmp/$zip" "$tmp/unpacked"
  local new="$tmp/unpacked/xReveal.app"
  [[ -d "$new" ]] || fail "the download didn't hold xReveal.app."
  codesign --verify --deep --strict "$new" 2>/dev/null || fail "the app's signature doesn't check out. Nothing was installed."

  # /Applications when this account can write to it (any admin can), else ~/Applications.
  local dir="${XREVEAL_INSTALL_DIR:-}"
  if [[ -z "$dir" ]]; then
    if [[ -w /Applications ]]; then dir=/Applications; else dir="$HOME/Applications"; fi
  fi
  mkdir -p "$dir"
  local dest="$dir/xReveal.app"

  if pgrep -xq xreveal; then
    say "quitting the running xReveal..."
    osascript -e 'quit app id "io.github.pwn233.xreveal"' >/dev/null 2>&1 || true
    local i
    for i in 1 2 3 4 5 6 7 8 9 10; do pgrep -xq xreveal || break; sleep 0.5; done
    pgrep -xq xreveal && fail "xReveal is still running. Quit it, then run this again."
  fi

  rm -rf "$dest"
  ditto "$new" "$dest"
  # Nothing here is quarantined; this only clears a mark left on an earlier copy.
  xattr -dr com.apple.quarantine "$dest" 2>/dev/null || true

  say "installed xReveal $version in $dir. Opening it..."
  open "$dest"
}

main "$@"
