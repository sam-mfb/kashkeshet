# Installing and releases

## Installing

Install the latest stable `kkt` on macOS (Apple Silicon or Intel) or Linux
(ARM64 or x86_64) with:

```sh
curl -fsSL https://github.com/sam-mfb/kashkeshet/releases/latest/download/kashkeshet-installer.sh | sh
kkt --version
```

Next: run `kkt setup` to set up this machine, or `kkt upgrade` to upgrade a
server running here (client-only machines need no further step).

The shell installer selects the native archive and installs `kkt`
into `$CARGO_HOME/bin` (or `~/.cargo/bin`). Linux builds use GNU libc on
Ubuntu 24.04; use Ubuntu 24.04 or newer, or another distribution with a
compatible glibc. Windows binaries and a Homebrew tap are not published yet.
To build from source instead, use the pinned Rust toolchain and run
`cargo install --path . --locked`.

Release candidates use a tag-specific installer; GitHub's `latest` URL is
for stable releases. To install v2.0.4 specifically:

```sh
curl -fsSL https://github.com/sam-mfb/kashkeshet/releases/download/v2.0.4/kashkeshet-installer.sh | sh
kkt --version # kashkeshet 2.0.4
```

Next: run `kkt setup` to set up this machine, or `kkt upgrade` to upgrade a
server running here (client-only machines need no further step). Read
[Before an upgrade](backup.md#before-an-upgrade) before upgrading a 1.1.0
server.

### Installing 1.1.0

To go back to 1.1.0 (see [Returning to 1.1.0](backup.md#returning-to-110)):

```sh
curl -fsSL https://github.com/sam-mfb/kashkeshet/releases/download/v1.1.0/kashkeshet-installer.sh | sh
kkt --version # kashkeshet 1.1.0
```

## Container image

Each stable or candidate tag also publishes `ghcr.io/sam-mfb/kashkeshet:X.Y.Z`
for linux/amd64 and linux/arm64, built from the tagged commit by the
`image-build` and `image-publish` jobs in the release workflow. Stable tags
also move `latest`. See [Docker](docker.md).

## Verify a download

The [releases](https://github.com/sam-mfb/kashkeshet/releases) contain one
`.tar.xz` archive and a SHA-256 checksum per target, a combined `sha256.sum`,
and the installer. Each archive contains the `kkt` executable.

For example, download and verify the Linux x86_64 archive before unpacking
it (replace the example version with a published release):

```sh
VERSION=v2.0.4
ARCHIVE=kashkeshet-x86_64-unknown-linux-gnu.tar.xz
gh release download "$VERSION" -R sam-mfb/kashkeshet --pattern "$ARCHIVE" --pattern "$ARCHIVE.sha256"
grep . "$ARCHIVE.sha256" | sha256sum -c - # on macOS: grep . "$ARCHIVE.sha256" | shasum -a 256 -c -
gh attestation verify "$ARCHIVE" --repo sam-mfb/kashkeshet --signer-workflow sam-mfb/kashkeshet/.github/workflows/release.yml
tar -xf "$ARCHIVE"
```

The checksum detects download corruption; the GitHub artifact attestation
verifies the repository and workflow that produced the archive. The same
`gh attestation verify` command works for the installer and checksums, which
are attested too. See [GitHub's verification instructions](https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/verify-attestations).

## Preparing a release

Release packaging uses [dist 0.33.1](https://github.com/axodotdev/cargo-dist/releases/tag/v0.33.1),
configured in `Cargo.toml`. The version number is `version` in that file's
`[workspace.package]` table; every package in the workspace takes it from
there. After a version change is merged, only an
owner-authorized `vX.Y.Z` or `vX.Y.Z-rc.N` tag triggers publishing; pushing
a branch does not. Pull requests run `dist plan` without creating a release.
The coordinator tags after `next` is merged into `main`, with Sam's approval.
Preparing a release does not authorize pushing a tag.

The release notes live in [`CHANGELOG.md`](../CHANGELOG.md), one section per
version, newest first. The release-prep pull request adds the version's
section, under a line `## X.Y.Z` (optionally followed by ` - ` and a name).
That text becomes the GitHub release page: the workflow publishes it,
followed by dist's install line and download table and a link to
[Verify a download](#verify-a-download). The page's title is the tag. When
the heading gives a name, the page starts with a line `# <tag>: <name>`,
such as `# v0.7.0: bully badger`; without a name, it starts with the notes. A
candidate `vX.Y.Z-rc.N` uses the section for `X.Y.Z`. The tag check refuses a
version with no section, before anything is built or published.

The release-prep work on `next` also refreshes the crate map,
`docs/architecture/kkt-map.toml`. Regenerate it with sst as
[its README](architecture/README.md#regenerating-it) says, on a clean
checkout of `next`. Record the sharsheret commit used in the README's table,
look over any change in a crate's layer against `concerns.json`, and commit
both with the release-prep pull request. CI does not check that the map is
current.

The tag must equal `v` followed by the complete Cargo package version
(`[workspace.package]` `version` in Cargo.toml), including any `-rc.N`
suffix. The workflow checks this before planning a release. Cargo.toml and
Cargo.lock must be committed with the same version;
the binary and its recorded provenance then report that version too.

| Cargo version | Tag | GitHub release |
|---|---|---|
| `0.1.0-rc.1` | `v0.1.0-rc.1` | Pre-release; use its tag-specific installer |
| `0.1.0` | `v0.1.0` | Stable |
| `0.2.0` | `v0.2.0` | Stable |
| `0.3.0` | `v0.3.0` | Stable |
| `0.4.0` | `v0.4.0` | Stable |
| `0.4.1` | `v0.4.1` | Stable |
| `0.4.2` | `v0.4.2` | Stable |
| `0.5.0` | `v0.5.0` | Stable |
| `0.6.0` | `v0.6.0` | Stable |
| `0.7.0` | `v0.7.0` | Stable |
| `0.8.0` | `v0.8.0` | Stable |
| `0.9.0-rc.1` | `v0.9.0-rc.1` | Pre-release; use its tag-specific installer |
| `0.9.0` | `v0.9.0` | Stable |
| `0.10.0` | `v0.10.0` | Stable |
| `1.0.0-rc.1` | `v1.0.0-rc.1` | Pre-release; use its tag-specific installer |
| `1.0.0-rc.2` | `v1.0.0-rc.2` | Pre-release; use its tag-specific installer |
| `1.0.0-rc.3` | `v1.0.0-rc.3` | Pre-release; use its tag-specific installer |
| `1.0.0-rc.4` | `v1.0.0-rc.4` | Pre-release; use its tag-specific installer |
| `1.0.0` | `v1.0.0` | Stable |
| `1.1.0-rc.1` | `v1.1.0-rc.1` | Pre-release; use its tag-specific installer |
| `1.1.0` | `v1.1.0` | Stable |
| `2.0.0-rc.1` | `v2.0.0-rc.1` | Pre-release; use its tag-specific installer |
| `2.0.0` | `v2.0.0` | Stable |
| `2.0.1` | `v2.0.1` | Stable |
| `2.0.2` | `v2.0.2` | Stable |
| `2.0.3` | `v2.0.3` | Stable |
| `2.0.4` | `v2.0.4` | Stable; available through `releases/latest` |

The validated `0.1.0-rc.1` candidate was followed by stable `0.1.0`,
then `0.2.0`, `0.3.0`, `0.4.0`, `0.4.1`, `0.4.2`, `0.5.0`, `0.6.0`, `0.7.0`
and `0.8.0`. The validated `0.9.0-rc.1` candidate was followed by stable
`0.9.0`, then `0.10.0`. The validated `1.0.0-rc.4` candidate was followed
by stable `1.0.0`, the validated `1.1.0-rc.1` candidate by stable
`1.1.0`, and the validated `2.0.0-rc.1` candidate by stable `2.0.0`,
then `2.0.1`, `2.0.2`, `2.0.3` and `2.0.4`.
The current Cargo version and its matching release tag are
`2.0.4` and `v2.0.4`.
Do not override a version mismatch with `--force-tag`.

The four targets build natively on `macos-15`, `macos-15-intel`,
`ubuntu-24.04`, and `ubuntu-24.04-arm`. A Cargo wrapper enforces `--locked`
(dist 0.33.1 does not add it), and each native job checks that the archived
`kkt` embeds the clean, exact Git commit recorded by
`crates/kkt-provenance/build.rs`.
Generated manifests are ignored so they cannot mark that commit dirty.
All workflow actions are pinned by commit. Attestations run after the
global artifacts have been assembled, covering the installer too.

To validate locally without publishing or creating a tag, install that
version of dist and run:

```sh
# The tag to check: `v` and the Cargo version.
TAG=v2.0.4
dist plan --output-format=json
python3 .github/scripts/check-release-tag.py "$TAG"
dist plan --tag="$TAG" --output-format=json
# The release page: the notes, then dist's generated body (here, from the
# plan), kept under the ignored target/ so the checkout stays clean for the
# build below.
mkdir -p target/tmp
dist plan --tag="$TAG" --output-format=json | jq -r .announcement_github_body > target/tmp/release-body.txt
python3 .github/scripts/release-notes.py "$TAG" target/tmp/release-body.txt
python3 -m unittest discover -s .github/scripts -p 'test_*.py'
# Example native target; use the target shown by `rustc -vV` on your machine.
bash .github/scripts/build-release-artifacts.sh --artifacts=local --target=aarch64-unknown-linux-gnu
python3 .github/scripts/check-release.py aarch64-unknown-linux-gnu
```

Dist and Docker both select the `kashkeshet` package alone. Each recipe
checks Cargo's build output for `multi_org` and `testing` before shipping
the binary. CI runs both recipes.

Run the archive check from a clean committed tree with fresh native build
output. When switching package versions, use a fresh checkout or clear that
target's dist-profile build directory: Cargo may retain build-script records
from the previous version. The check reads the records in that directory's
`kkt-provenance-*` folders. A local build of edited sources deliberately
records `-dirty` and fails the check. `dist build
--artifacts=global` builds the installer after the native artifacts exist.

`.github/workflows/release.yml` starts from dist's generated workflow but
has maintained changes for the stable/RC tag filters, the exact Cargo tag
and release notes check (`.github/scripts/check-release-tag.py`), locked
Cargo wrapper, release-check tests, build feature and packaged provenance checks, and the
`Create GitHub Release` step, which builds the page from `CHANGELOG.md`
(`.github/scripts/release-notes.py`) and uses the tag as its title. `allow-dirty = ["ci"]`
in the dist config permits those edits. When updating dist, temporarily
remove that setting, run `dist generate --mode ci`, then restore the setting
and those marked workflow changes. Keep validation after checkout and before
any dist hosting step; retain the generated manifest-based `--prerelease`
flag on `gh release create`. `force-latest = false` keeps RCs out of the
stable release path. Review the diff and rerun the checks with both a stable
and an RC version fixture, confirming `announcement_is_prerelease` is false
for the former and true for the latter.
The commented Homebrew settings in `Cargo.toml` document how to enable a
tap later; no tap repository or publishing credential is needed today.

