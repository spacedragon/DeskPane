# Releasing

Maintainers run the **Cut Release** workflow (`.github/workflows/release.yml`) on `main`. It builds and checks the packages, then creates the tag and the GitHub release. Do not push tags by hand. Update `.github/release-notes.md` first, because every release starts with it.

| Goal | version | rc | Result |
| --- | --- | --- | --- |
| Release candidate | `0.3.0` | on | `v0.3.0-rc.1`, next time `v0.3.0-rc.2` |
| Final release | `0.3.0` | off | `v0.3.0` |
| Other suffix | `0.3.0-beta.1` | off | `v0.3.0-beta.1` |

```sh
gh workflow run release.yml --ref main -f version=0.3.0 -f rc=true
```

Add `-f dry_run=true` to build and check the packages without a tag or release. A dry run also works on other branches.

## Release candidates

- The number is one more than the highest existing `v0.3.0-rc.N` tag. Entering `0.3.0-rc.2` with **rc** off chooses the number yourself.
- The run stops if the newest candidate already is the same commit, or if `v0.3.0` exists.
- A candidate is always marked as a pre-release and never as the latest release. A final release becomes the latest unless **prerelease** is on.
- The notes of a candidate list the changes since the previous tag, those of a final release the changes since the previous final release.
- A final release is built again from the current `main`. It contains what was tested only if nothing else was merged after the last candidate.

The full version, such as `0.3.0-rc.1`, is compiled into the programs and used in file names. The versions in `Cargo.toml` do not change. See [Updates](updates.md) for who is offered a candidate.

On macOS, `CFBundleShortVersionString` also contains the suffix. The updater compares it, so it must stay the full version. Apple expects three numbers there, which matters for the App Store but not for the downloaded app.
