# Updates

DeskPane asks GitHub for the newest release at launch and about once a day. **Settings → About DeskPane** turns this off. **Check for updates** works either way. Nothing is downloaded or installed before a click on **Update and restart**.

## Which release is offered

- Version numbers decide, compared as semantic versions. An older or equal version is never offered or installed.
- GitHub's “pre-release” mark is ignored, because every DeskPane release still carries it. A version with a suffix, such as `0.3.0-beta.1` or `0.3.0-rc.1`, is only offered to an installation that is on such a version already. From `0.3.0-rc.1` it goes to `0.3.0-rc.2` and then to `0.3.0`.
- Drafts and tags that are not versions do not count.

## What one click does

1. Download the package of this system and `SHA256SUMS.txt` from the release. An interrupted download continues, also after a restart of DeskPane.
2. Compare the checksum, refuse unexpected paths and links in the archive, and unpack beside the installation.
3. Check the identity and version of the new program. On macOS this includes the bundle identifier, an intact signature and, if the installed app is signed by a team, the same team.
4. If a session, terminal, pairing or visitor is active, ask first.
5. Exchange the old and new version in one step and start the new one. The old one quits once the new one shows its window. If that does not happen within 45 seconds, the old version takes its place back.

| System | What is replaced | Otherwise |
| --- | --- | --- |
| macOS | `DeskPane.app`, wherever it is | Moved to Applications first if macOS runs it from a temporary location. The release page if the folder is not writable |
| Windows, started from a folder | `deskpane.exe` in that folder. An installed service that differs is updated afterwards through its own elevated update | The release page if the folder is not writable |
| Windows, started from the service installation | The new program runs the [service update](windows-host.md): UAC prompt, a stopped service stays stopped, rollback on failure. DeskPane then opens again | Declining the prompt keeps the old version |
| Linux | `deskpane` in its folder | The release page, for example on a read-only system or in a system package |

Builds from source do not replace themselves.

## Version, commit and release time

About, the native macOS About panel and `--version` show the commit behind the version, for example `0.2.3 (7eef636)`. The button beside it copies the text. Only the plain version is compared, sent to other computers and used in file names and bundle fields.

About also shows when the version was released, in the local time zone and language. The release workflow passes the commit and one time for all packages as `DESKPANE_COMMIT` and `DESKPANE_RELEASE_TIME` (Unix seconds), so the same inputs build the same text and no network is needed. GitHub's own publishing time is some minutes later. For an available update the time comes from GitHub.

Without a release time it is a development build: About shows the time of the commit and whether there were uncommitted changes, `--version` adds `modified`, and nothing is checked or replaced automatically. A source archive without Git builds as well and says `unknown`.

## What the checksum does not prove

The checksum file comes from the same release as the package. It shows that the download is complete and unchanged since publishing. It does not prove who built it: whoever can publish a release can publish matching checksums.

The macOS app is signed ad hoc. Such a signature identifies one exact build (`designated => cdhash …`), so macOS treats every update as a different app. It may ask for camera, microphone and local network access again. Programs that DeskPane downloads itself are not quarantined, so Gatekeeper does not check the new version either.

Signing releases with one Developer ID certificate, with notarization, would solve both: permissions stay, and the updater then insists on the same team. A self-signed certificate that never changes would only keep the permissions. On Windows, Authenticode signing is the counterpart.

## Testing

Set `DESKPANE_VERSION` and `DESKPANE_RELEASE_TIME` to build a package that updates like a release. Debug builds accept `DESKPANE_UPDATE_SERVER=http://127.0.0.1:<port>`. The server answers `/releases` like the GitHub API and serves files under `/download/<tag>/`. Release builds ignore the variable and only accept HTTPS.
