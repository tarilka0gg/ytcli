#!/bin/sh
# .deb and .rpm of a release: packaging/make.sh <the release's yt> <out dir>
set -eu
cd "$(dirname "$0")/.."
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1) YT=$1
export VERSION YT
mkdir -p "$2"
for kind in deb rpm; do nfpm package -f packaging/nfpm.yaml -p $kind -t "$2"; done
