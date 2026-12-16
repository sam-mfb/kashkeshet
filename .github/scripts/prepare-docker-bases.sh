#!/usr/bin/env bash
# Fetch Dockerfile bases once and print Buildx contexts for the local copies.
set -euo pipefail

platform="$1"
output="$2"
shift 2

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
    echo "::error::Docker Hub pull failed for $image ($platform) after four attempts. See the registry response above." >&2
    return 1
  fi
}

# The release builder itself is also a Docker Hub image. Buildx can use the
# copy in the daemon if its own bootstrap pull fails.
for image in "$@"; do
  pull "$image"
done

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
  # The docker-container driver has its own image store. Passing the saved
  # OCI layout also keeps the Docker driver from looking up the tag again.
  docker image save --platform "$platform" "$image" | tar -xf - -C "$layout"
  digest="$(jq -er '.manifests[0].digest' "$layout/index.json")"
  printf '%s=oci-layout://%s@%s\n' "$image" "$layout" "$digest"
done <<< "$images"
