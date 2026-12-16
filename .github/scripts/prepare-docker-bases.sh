#!/usr/bin/env bash
# Fetch Dockerfile bases once and print Buildx contexts for the local copies.
set -euo pipefail

platform="$1"
output="$2"

pull() {
  local image="$1" pause
  for pause in 15 30 60; do
    if docker pull --platform "$platform" "$image" >&2; then
      return
    fi
    echo "Docker Hub pull failed for $image; retrying in ${pause}s." >&2
    sleep "$pause"
  done
  if ! docker pull --platform "$platform" "$image" >&2; then
    echo "::error::Docker Hub did not provide $image ($platform) after four attempts. The registry or network failed before the code was built. Rerun this job later." >&2
    return 1
  fi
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
  pull "$image"
  layout="$(mktemp -d "$output/base.XXXXXX")"
  # Use the downloaded image by digest through a local OCI context.
  docker image save --platform "$platform" "$image" | tar -xf - -C "$layout"
  digest="$(jq -er '.manifests[0].digest' "$layout/index.json")"
  printf '%s=oci-layout://%s@%s\n' "$image" "$layout" "$digest"
done <<< "$images"
