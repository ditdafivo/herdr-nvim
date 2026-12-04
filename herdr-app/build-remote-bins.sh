#!/usr/bin/env bash
# Produce the matching workers a desktop install deploys automatically.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
docker buildx build --platform "${PLATFORMS:-linux/amd64,linux/arm64}" \
  --output "type=local,dest=$repo/remote-bins" \
  -f "$repo/herdr-app/remote.Dockerfile" "$repo"
