#!/usr/bin/env bash
# Fetch Dockerfile bases and print Buildx context overrides if using the mirror.
set -euo pipefail

platform="$1"

# Docker's official ECR Public copies, pinned to the matching Docker Hub
# manifest indexes. Update a pin after comparing both registries' digests.
mirror_digest() {
  case "$1" in
    debian:bookworm-slim) echo sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e ;;
    python:3.12-alpine)   echo sha256:cacea6413405af7efdaae645a67f890109dc8a3b5f138162491a2e56e87306a8 ;;
    rust:1-bookworm)     echo sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 ;;
    *) return 1 ;;
  esac
}

base_images="$(awk '
  toupper($1) == "FROM" {
    base = ($2 ~ /^--platform=/ ? 3 : 2)
    image = tolower($base)
    if (image != "scratch" && !(image in stages)) print $base
    if (toupper($(base + 1)) == "AS") stages[tolower($(base + 2))] = 1
  }
' Dockerfile | sort -u)"
[[ -n "$base_images" ]] || exit 0
images=()
while IFS= read -r image; do
  images+=("$image")
done <<< "$base_images"

pull_from_hub() {
  local first="${images[0]}" image
  if ! docker pull --platform "$platform" "$first" >&2; then
    echo "Docker Hub pull failed for $first; retrying in 5s." >&2
    sleep 5
    docker pull --platform "$platform" "$first" >&2 || return 1
  fi
  for image in "${images[@]:1}"; do
    docker pull --platform "$platform" "$image" >&2 || return 1
  done
}

if pull_from_hub; then
  echo "Using Docker Hub for all base images." >&2
  exit 0
fi

echo "Docker Hub did not provide all base images; switching to Docker's official images on ECR Public." >&2
for image in "${images[@]}"; do
  if ! digest="$(mirror_digest "$image")"; then
    echo "::error::No pinned ECR Public mirror is configured for $image." >&2
    exit 1
  fi
  pinned="public.ecr.aws/docker/library/${image%:*}@$digest"
  if ! docker pull --platform "$platform" "$pinned" >&2; then
    echo "::error::Could not fetch $pinned ($platform). The base image fetch failed before the code was built. Rerun this job later." >&2
    exit 1
  fi
  echo "Using $pinned for $image." >&2
  printf '%s=docker-image://%s\n' "$image" "$pinned"
done
