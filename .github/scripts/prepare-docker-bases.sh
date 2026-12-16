#!/usr/bin/env bash
# Fetch Dockerfile bases once and print Buildx contexts for the local copies.
set -euo pipefail

platform="$1"
output="$2"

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

# Print the local image reference to export. Keep diagnostics on stderr so
# only Buildx contexts appear in the script's stdout.
pull() {
  local image="$1" pause digest mirror pinned
  for pause in 0 15 30 60; do
    if (( pause > 0 )); then
      echo "Docker Hub pull failed for $image; retrying in ${pause}s." >&2
      sleep "$pause"
    fi
    if docker pull --platform "$platform" "$image" >&2; then
      echo "Using Docker Hub for $image." >&2
      printf '%s\n' "$image"
      return
    fi
  done

  if digest="$(mirror_digest "$image")"; then
    mirror="public.ecr.aws/docker/library/$image"
    pinned="${mirror%:*}@$digest"
    echo "Docker Hub did not provide $image after four attempts; trying $pinned." >&2
    # Give the digest-pinned copy a local tag for the OCI export.
    if docker pull --platform "$platform" "$pinned" >&2 &&
        docker image tag "$pinned" "$mirror" >&2; then
      echo "Using $pinned for $image." >&2
      printf '%s\n' "$mirror"
      return
    fi
    echo "The fallback at $pinned also failed." >&2
  else
    echo "No pinned mirror is configured for $image." >&2
  fi

  echo "::error::Could not fetch $image ($platform). Docker Hub failed after four attempts. The base image fetch failed before the code was built. Rerun this job later." >&2
  return 1
}

mkdir -p "$output"
output="$(cd "$output" && pwd)"
images="$(awk '
  toupper($1) == "FROM" {
    base = ($2 ~ /^--platform=/ ? 3 : 2)
    image = tolower($base)
    if (image != "scratch" && !(image in stages)) print $base
    if (toupper($(base + 1)) == "AS") stages[tolower($(base + 2))] = 1
  }
' Dockerfile | sort -u)"
while IFS= read -r image; do
  [[ -n "$image" ]] || continue
  source="$(pull "$image")"
  layout="$(mktemp -d "$output/base.XXXXXX")"
  # Use the downloaded image by digest through a local OCI context.
  docker image save --platform "$platform" "$source" | tar -xf - -C "$layout"
  digest="$(jq -er '.manifests[0].digest' "$layout/index.json")"
  printf '%s=oci-layout://%s@%s\n' "$image" "$layout" "$digest"
done <<< "$images"
