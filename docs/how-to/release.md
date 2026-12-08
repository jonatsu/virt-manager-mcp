# Make a release

This page lists the steps I take to release virtmanager-mcp. A release is a Git tag named `v` plus the version, such as
`v0.2.0`, and a GitHub release on this repository for that tag. The GitHub release carries the notes from
[`CHANGELOG.md`](../../CHANGELOG.md) and a build for x86_64 Linux. That build links dynamically against the libvirt and
glibc of GitHub's `ubuntu-latest` runner. I publish nothing to crates.io.

The version lives in `Cargo.toml`, and the server reports it to MCP clients. I choose the new number by the version
rules in [Contributing](../../CONTRIBUTING.md#versions).

## Before you start

Before I start, I need:

- a clean checkout of `main` that is up to date with `origin/main`;
- the changes to release listed under `## [Unreleased]` in `CHANGELOG.md`;
- the libvirt development files and a Rust toolchain, because step 2 builds the server;
- `jq` and the GitHub CLI `gh`, which the checks use, signed in to the repository.

I set the new version in my shell, replacing `X.Y.Z` with the number I chose, and run the commands below in that shell:

```sh
version=X.Y.Z
```

## Steps

1. Move the entries under `## [Unreleased]` in `CHANGELOG.md` into a new section below it. Its heading is
   `## [X.Y.Z] - YYYY-MM-DD`, with the new version and the release date.

   Then update the link definitions at the foot of the file. Add `[X.Y.Z]: .../compare/v<previous>...vX.Y.Z` above the
   previous version's definition, where `<previous>` is the version before this one. Change the `[Unreleased]`
   definition to `.../compare/vX.Y.Z...HEAD`.

   Check that the release job's own extraction finds the entries. This command prints them, and no output means the
   release job would fail:

   ```sh
   awk -v v="$version" \
     'index($0, "## [" v "]") == 1 {found = 1; next} found && (/^## / || /^\[/) {exit} found' \
     CHANGELOG.md
   ```

2. Set `version = "X.Y.Z"` in `Cargo.toml`. Run `cargo build` without `--locked`, which refuses to change the lock file,
   so that `Cargo.lock` follows. Set the same version in the install commands under `### From a release` in
   `README.md`.

   Check the result. The first command prints the version in `Cargo.toml`, the second lists the changed files, and the
   third prints the `version=` line of the install snippet:

   ```sh
   cargo metadata --locked --no-deps --format-version 1 | jq -r '.packages[0].version'
   git status --short
   grep -n '^version=' README.md
   ```

   The first and third commands print the new version. The second lists `CHANGELOG.md`, `Cargo.toml`, `Cargo.lock` and
   `README.md`.

3. Commit these files as `chore(release): X.Y.Z`, and push `main`:

   ```sh
   git commit -m "chore(release): $version" -- CHANGELOG.md Cargo.toml Cargo.lock README.md
   git push origin main
   ```

   Check that the commit is on the remote. `git status -sb` shows `main...origin/main` with no `ahead` count.

4. Wait until CI passes on `main`, then tag the commit:

   ```sh
   gh run list --workflow CI --branch main --limit 1 --json conclusion,headSha
   git tag -a "v$version" -m "v$version"
   ```

   Check that `conclusion` is `success` and that `headSha` matches `git rev-parse HEAD`. Tag only after both match.
   Then `git tag --points-at HEAD` prints `v` plus the version.

   If commits for the next release landed after the release commit, `HEAD` is not the release. Tag the release commit
   by its hash instead, `git tag -a "v$version" -m "v$version" <hash>`, and skip the `headSha` check. The tag's own CI
   run in step 5 tests that commit, and its release job publishes nothing unless every job passes.

5. Push the tag:

   ```sh
   git push origin "v$version"
   ```

   Check the result. The first command shows the tag's run, which must end in `success`. The second lists the release's
   files, which are the tarball and its SHA-256 checksum:

   ```sh
   gh run list --workflow CI --branch "v$version" --limit 1
   gh release view "v$version" --json assets --jq '.assets[].name'
   ```

## What the tag's CI run does

The tag runs CI again. The `release` job runs only when every other job passes. It fails when the tag does not match
the version in `Cargo.toml`, or when `CHANGELOG.md` has no section for the version.

## If the release job fails

Delete the tag locally and on GitHub, fix the cause on `main`, and tag again from step 3:

```sh
git tag -d "v$version"
git push origin --delete "v$version"
```

## Make a pre-release

A tag with a pre-release suffix, such as `v0.3.0-rc.1`, becomes a GitHub pre-release with generated notes. It needs no
changelog section, so I skip step 1 for it.
