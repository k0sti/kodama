#!/bin/sh
# Publishes a version of Kodama: tag it, push the tag, and run `./release.sh v0.1.0`.
# GitHub builds for Linux and leaves a draft. This builds for Macs over SSH on KODAMA_MAC, a Mac with Nix and Xcode's
# tools, adds them and publishes. With --build it only builds for Macs, into the folder `out`.
set -eu
build=; [ "${1-}" != --build ] || { build=yes; shift; }
[ $# = 1 ] || { echo "usage: release.sh [--build] vX.Y.Z" >&2; exit 2; }
version=$1 mac=${KODAMA_MAC:-macbook} repo=k0sti/kodama
case $version in v*[!0-9.a-z-]*|[!v]*) echo "a version is as v0.1.0" >&2; exit 2;; esac
rm -rf out; mkdir out

git archive "$version^{commit}" | ssh -o BatchMode=yes "$mac" 'set -e
top=$HOME/Library/Caches/kodama-release; rm -rf "$top/src"; mkdir -p "$top/src"; cd "$top/src"; tar x
# Its own Rust, as that of Nix has only one of the two kinds of Mac. No path of this Mac goes into the programs.
export RUSTUP_HOME=$top/rustup CARGO_HOME=$top/cargo CARGO_TARGET_DIR=$top/target MACOSX_DEPLOYMENT_TARGET=11.0
export RUSTFLAGS="--remap-path-prefix=$HOME=/build"
nix --extra-experimental-features "nix-command flakes" shell nixpkgs#rustup -c sh -ec "
  rustup toolchain install stable --profile minimal -t aarch64-apple-darwin -t x86_64-apple-darwin
  cargo +stable build --release --locked --target aarch64-apple-darwin --target x86_64-apple-darwin"
for of in aarch64:arm64 x86_64:x86_64; do
  made=$top/target/${of%:*}-apple-darwin/release/kodama
  strip "$made"; codesign -v "$made" 2>/dev/null || codesign -s - "$made"
  if otool -L "$made" | grep /nix/ || strings "$made" | grep "$HOME"; then
    echo "$made holds something of this Mac" >&2; exit 1
  fi
  cp "$made" "$top/kodama-mac-${of#*:}"
done
"$top/kodama-mac-arm64" --version' >&2
scp -q -o BatchMode=yes "$mac:Library/Caches/kodama-release/kodama-mac-*" out/
[ -z "$build" ] || { ls -l out; exit; }

draft() { gh api "repos/$repo/releases?per_page=20" --jq ".[] | select(.draft and .tag_name == \"$version\") | $1"; }
waited=0
until id=$(draft .id) && [ -n "$id" ]; do
  [ $waited -lt 60 ] || { echo "GitHub has no draft of $version yet: see its actions" >&2; exit 1; }
  waited=$((waited + 1)); sleep 15
done
draft '.assets[] | "\(.id) \(.name)"' | while read -r asset name; do
  gh api -H "Accept: application/octet-stream" "repos/$repo/releases/assets/$asset" > "out/$name"
done
cd out
for name in linux-x86_64 linux-arm64 mac-x86_64 mac-arm64; do [ -s "kodama-$name" ] || { echo "kodama-$name is missing" >&2; exit 1; }; done
sha256sum kodama-* > SHA256SUMS
for name in kodama-mac-* SHA256SUMS; do
  gh api -X POST "https://uploads.github.com/repos/$repo/releases/$id/assets?name=$name" \
    -H "Content-Type: application/octet-stream" --input "$name" --jq .name
done
gh api -X PATCH "repos/$repo/releases/$id" -F draft=false --jq .html_url
