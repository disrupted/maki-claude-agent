#!/usr/bin/env bash
set -euo pipefail

VERSION=$1 perl -0pi -e 's/^version = "[^"]*"/version = "$ENV{VERSION}"/m' sidecar/Cargo.toml
VERSION=$1 perl -0pi -e 's/(name = "maki-claude-agent"\nversion = ")[^"]*/${1}$ENV{VERSION}/' Cargo.lock
