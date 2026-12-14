# Releases

A release is built by `.github/workflows/release.yml` when a version tag
of the form `goway-vX.Y.Z` is pushed:

    git tag -a goway-v0.2.0 -m "goway 0.2.0" && git push origin goway-v0.2.0

The `version-tag` job first checks that the tag names the version in
`Cargo.toml` (`[workspace.package] version`); a mismatch stops the
release before anything is published. Then the GitHub release is created,
and after it the `crates-io` and `pypi` jobs run independently of each
other, so a problem with one registry never blocks the other. Both run in
protected GitHub environments of the same names, which accept only
`goway-v*` tags; plain `v*` tags do not start a release at all.

## Dry run

Running the `release` workflow by hand (Actions, release, Run workflow,
or `gh workflow run release.yml`) is a dry run. It builds every binary,
installer, wheel and the sdist, writes `SHA256SUMS` and `install.sh`,
and uploads all of them as workflow artifacts (`release-assets` holds the
GitHub release files, `pypi-*` the wheels and sdist). The three
publishing jobs (`publish`, `crates-io`, `pypi`) each carry
`if: startsWith(github.ref, 'refs/tags/goway-v') && github.event_name == 'push'`,
so they run only for a pushed `goway-v*` tag and never from a dry run; a test
(`publishing.rs`) fails if one loses that guard. All actions in the
workflows run on Node 24.

A tag push publishes:

| File | For |
|---|---|
| `goway-x86_64-unknown-linux-musl.tar.gz` | Linux and WSL on Intel/AMD |
| `goway-aarch64-unknown-linux-musl.tar.gz` | Linux and WSL on ARM |
| `goway-aarch64-apple-darwin.tar.gz` | macOS on Apple Silicon (goway only) |
| `goway-x86_64-apple-darwin.tar.gz` | macOS on Intel (goway only) |
| `goway-setup.exe` | Windows x64 (also runs on Windows on ARM) |
| `goway-setup-arm64.exe` | Windows on ARM, native (built on an ARM64 runner) |
| `install.sh` | the Linux, WSL and macOS installer (`curl ... \| bash`) |
| `SHA256SUMS` | checksums of all of the above |

The Linux binaries are static (musl), so they run on any distribution.
The macOS binaries link only the system libraries. `install.sh` picks the
archive from `uname`, verifies it with `sha256sum` or, on macOS, `shasum -a
256`, and runs on the bash 3.2 and BSD tools that macOS ships.

## What is tested where

| Platform | Built | Tested |
|---|---|---|
| Linux x86_64, aarch64 | release workflow | `ci` `rust` job (Linux): fmt, clippy, the whole suite (and the helpers) |
| macOS Apple Silicon | release workflow (`macos-15`) | release workflow `macos-test` job, at release time only (tags and dry runs), not on every push; never run by the maintainer on a real Mac |
| macOS Intel | release workflow (`macos-15-intel`) | release workflow `macos-test` job, at release time only |
| Windows x64 | release workflow | `ci` `rust` job (Windows) |
| Windows ARM64 | release workflow (`windows-11-arm`, native; `scripts/windows/build.sh --arch arm64`) | the release job checks the PE machine type and runs `--version` natively on the ARM runner |

Only Linux can be a helper; macOS is a main laptop only.

macOS is tested at release time only. `ci` does not run on macOS; the
release workflow's `macos-test` job runs the test commands of the `ci` test
job on both Mac runners, for tag releases and dry runs. `checksums` needs
it, so a macOS failure blocks every publishing job. Run a dry run before
tagging to find macOS breakage early.

## Who can publish: GitHub settings the owner adds

The workflow cannot protect itself; these repository settings do. Without
them, anyone who can push a `goway-v*` tag (a leaked token, a collaborator, a
compromised machine) gets a release with build provenance that
`install.sh` serves as "latest".

1. **Environment `github-release`** (Settings, Environments): add a required
   reviewer (the owner, with "prevent self-review" off for a single-owner
   repository) and a deployment tag rule `goway-v*`. The `publish` job runs
   in it, so nothing is published until the reviewer approves. `crates-io`
   and `pypi` have their own reviewers and the same tag rule.
2. **Tag ruleset** (Settings, Rules, Rulesets, target: tags, pattern
   `goway-v*`): restrict creation to the owner, and block updates and
   deletions, so a published tag cannot be moved. Require signed commits if
   you sign.
3. The `version-tag` job already refuses a tag whose commit is not an
   ancestor of `origin/main` (`git merge-base --is-ancestor`), so a branch
   commit that bypasses the `no-push-main` ruleset cannot be released.

`ci` lints the workflow (`crates/goway/tests/publishing.rs`): the `publish`
job names `github-release`, and `version-tag` has the ancestry check.

## Publishing to crates.io

After the GitHub release succeeds, the `crates-io` job publishes
`goway-journal`, `goway-circle` and then `goway` (in dependency order, in one
`cargo publish --workspace --exclude goway-setup`). `goway-setup` is
never published: it carries `publish = false`. CI runs the same command
with `--dry-run` on every push, so packaging problems show up before a
tag does.

The job runs in the GitHub environment `crates-io`, whose secret
`CARGO_REGISTRY_TOKEN` is passed to cargo as an environment variable.
The token is needed only for the first publish of each crate, and must be
allowed to publish new crates (`goway-circle` is new in 0.3.0). Once the
crates exist, configure crates.io trusted publishing for this repository
and workflow, switch the job to it, and delete the token and the secret.

To withdraw a bad version, yank it (existing lockfiles keep working, new
resolutions skip it), then publish a fixed patch version:

    cargo yank --version 0.1.1 goway
    cargo yank --version 0.1.1 goway-journal

## Publishing to PyPI

The same tag publishes `goway` to PyPI so that `uv tool install goway`
or `pipx install goway` works. `pyproject.toml` at the repository root
tells maturin to build the `goway` executable into a wheel
(`bindings = "bin"`: there is no Python module, only the program) and
to take the version from Cargo.

| Wheel | Built on |
|---|---|
| manylinux, x86_64 and aarch64 | glibc systems (most distributions) |
| musllinux, x86_64 and aarch64 | Alpine and other musl systems (static binary) |
| Windows x86_64 | Windows |
| Windows ARM64 | Windows on ARM (native, built on `windows-11-arm`) |
| macOS arm64 and x86_64 | macOS (Apple Silicon and Intel) |
| source distribution (sdist) | everything else, built with cargo |

A musllinux wheel is not accepted by pip on a glibc system, which is why
both Linux families are built. The macOS wheels carry the main-laptop
client only (macOS is not a helper).

The `pypi` job runs after the GitHub release succeeds, in the GitHub
environment `pypi`, with `permissions: id-token: write`. It uses PyPI
trusted publishing (OIDC), so no token is stored anywhere. The trusted
publisher on PyPI is configured for owner `lognd`, repository `goway`,
workflow `release.yml`, environment `pypi`. CI builds a wheel on every
push, installs it into a clean virtual environment and runs
`goway --version`.

To withdraw a bad PyPI release, yank it on the project's page on PyPI
(Manage, Releases, Options, Yank); pip then skips it unless pinned.

## Verifying a download

`install.sh` checks the archive against `SHA256SUMS` before installing,
and refuses on a mismatch. To check a file yourself:

    sha256sum -c --ignore-missing SHA256SUMS

Each file also carries a GitHub build provenance attestation. It proves
the file was built by this repository's release workflow from the
tagged commit:

    gh attestation verify goway-setup.exe --repo lognd/goway

A checksum fetched from the same release protects against a damaged
download, not against a compromised release. The attestation covers
that case.
