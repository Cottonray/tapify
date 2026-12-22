#!/bin/sh
# Installs tapify from GitHub releases:
#   curl -fsSL https://raw.githubusercontent.com/Cottonray/tapify/main/install.sh | sh
#
# TAPIFY_VERSION      a release tag such as v0.1.0 (default: the latest)
# TAPIFY_INSTALL_DIR  where the command goes (default: ~/.local/bin)
set -eu

main() {
  bin=${TAPIFY_INSTALL_DIR:-$HOME/.local/bin}
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Darwin-x86_64)
      target=x86_64-apple-darwin
      # A shell under Rosetta reports x86_64 on Apple silicon.
      if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then target=aarch64-apple-darwin; fi
      ;;
    Linux-x86_64) target=x86_64-unknown-linux-musl ;;
    Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-musl ;;
    *) fail "no build for $(uname -s) $(uname -m); build from source: https://github.com/Cottonray/tapify" ;;
  esac

  releases=https://github.com/Cottonray/tapify/releases
  if [ -n "${TAPIFY_VERSION:-}" ]; then from=$releases/download/$TAPIFY_VERSION; else from=$releases/latest/download; fi
  file=tapify-$target.tar.gz
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM

  echo "Downloading $file"
  curl -fsSL --retry 3 -o "$tmp/$file" "$from/$file" || fail "could not download $from/$file"
  curl -fsSL --retry 3 -o "$tmp/SHA256SUMS" "$from/SHA256SUMS" || fail "could not download $from/SHA256SUMS"
  (cd "$tmp" && grep "  $file\$" SHA256SUMS > sum && if command -v sha256sum >/dev/null; then sha256sum -c sum; else shasum -a 256 -c sum; fi) >/dev/null \
    || fail "the checksum of $file does not match"
  tar -xzf "$tmp/$file" -C "$tmp"

  mkdir -p "$bin"
  # The device agents live next to the binary, so the whole folder is kept together.
  home=${XDG_DATA_HOME:-$HOME/.local/share}/tapify
  mkdir -p "$(dirname "$home")"
  if [ -d "$home" ]; then mv "$home" "$tmp/old"; fi
  mv "$tmp/tapify" "$home"
  ln -sf "$home/tapify" "$bin/tapify"
  echo "Installed $("$bin/tapify" --version) to $bin/tapify"
  case ":$PATH:" in
    *":$bin:"*) ;;
    *) echo "Add it to your PATH:  export PATH=\"$bin:\$PATH\"" ;;
  esac
}

fail() {
  echo "tapify: $1" >&2
  exit 1
}

main
