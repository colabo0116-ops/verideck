# Releasing VeriDeck

For the owner. Pushing a tag `v<version>` starts `.github/workflows/release.yml`, which publishes the release by itself. Try it without publishing first.

## 1. Prepare

1. `main` is green on macOS, Linux and Windows (Actions, "CI").
2. Choose the version and write it in `Cargo.toml` (`version = "..."`). Run `cargo check` so that `Cargo.lock` follows; the release build refuses an outdated lock file.
3. In `CHANGELOG.md`, rename `[Unreleased]` to `[<version>] - <date>` and put a new empty `[Unreleased]` above it.
4. For the first release, replace "There is no prebuilt download yet" and the "prebuilt binaries" limit in `README.en.md`, the same lines in `README.md`, and the status table in `docs/roadmap.md`.
5. Commit and push.

## 2. Try it without a release

On GitHub: Actions → Release → Run workflow → `main`. This runs every step except the tag check and "Create GitHub Release". Open the finished run:

- The four packages are under "Artifacts". Download the one for your computer and start it.
- The step "Write checksums" lists three `.tar.gz` files and one `.zip`.

## 3. Release

```bash
git tag v<version>
git push origin v<version>
```

| Job | What it does |
| --- | --- |
| `verify` | Compares the tag with `Cargo.toml`, then formatting, Clippy and all tests on three systems |
| `build` | Builds macOS (Apple Silicon and Intel), Linux x86-64 and Windows x86-64, adds the licence texts, packs each one and starts the packed program (not the Intel Mac one) |
| `publish` | Writes `SHA256SUMS` and creates the GitHub release with notes generated from the merged pull requests |

Nothing is published unless every job before it passed. If a job fails, delete the tag (`git push origin :refs/tags/v<version>` and `git tag -d v<version>`), fix the problem and tag again. Once a release is public, do not reuse its tag; release the next version.

## 4. Check the result

Download a package and `SHA256SUMS` from the release page into one folder:

```bash
shasum -a 256 --ignore-missing -c SHA256SUMS     # macOS
sha256sum --ignore-missing -c SHA256SUMS         # Linux
tar -xzf verideck-<version>-<system>.tar.gz
./verideck-<version>-<system>/verideck doctor
```

On Windows compare `Get-FileHash <file>.zip` with the line in `SHA256SUMS`.

- `THIRD_PARTY_LICENSES.txt` in the package has full texts, not only licence names.
- The programs are not signed. macOS blocks one downloaded with a browser until `xattr -d com.apple.quarantine verideck`, and Windows SmartScreen may warn. Say so in the release notes.

Copy the section from `CHANGELOG.md` into the release notes.

## Good to know

- `scripts/third_party_licenses.py` collects the licence texts and stops the build if a linked crate has none. `cargo test` runs it too, so a new dependency without a licence file fails in its pull request.
- Linux is built on `ubuntu-22.04` on purpose: a program built on a newer system needs a newer C library (glibc) than many distributions have. When GitHub retires that image, move to the oldest one left.
