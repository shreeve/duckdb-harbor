# Releases and in-app updates

DuckTable ships as an app signed with a Developer ID and notarized by Apple.
It installs with a one-line installer, with Homebrew from
`shreeve/homebrew-tap`, or from a disk image, and updates in place through
[Sparkle](https://sparkle-project.org), with GitHub Releases as the only host.
Nothing else runs: no server, no bucket, no domain, no CI step. The repository
must stay public: Homebrew, the installer and Sparkle download release files
without signing in.

The owner's Mac apps all release with one script, in
[shreeve/homebrew-tap](https://github.com/shreeve/homebrew-tap/tree/main/release);
what is DuckTable's own is in its `release/apps/ducktable.sh`.

## The pieces

| Piece | Where | Does |
| --- | --- | --- |
| Install | `install.sh`; `Casks/ducktable.rb` in the tap | Both download `DuckTable.dmg`. `install.sh` is rendered from the shared one: change it there. `scripts/install.sh` runs it for old links. The cask's `auto_updates true` leaves updating to Sparkle |
| Build | `scripts/sparkle.sh`, `scripts/macos-app.sh` | Fetches a pinned Sparkle by checksum into `.ducktable-cache/`, embeds it at `Contents/Frameworks`, and signs the framework and the app with the Developer ID and the hardened runtime |
| Plist keys | `scripts/macos-app.sh` | `SUFeedURL` (the feed below), `SUPublicEDKey` (from `assets/sparkle-public-key.txt`) and `SUEnableAutomaticChecks`, a check once a day; `CFBundleVersion` is the workspace version, which is what Sparkle orders updates by |
| Runtime | `crates/ducktable/src/updater.rs` | Loads the embedded framework, starts `SPUUpdater` with Sparkle's standard user driver, forwards the menu item, and holds Install and Relaunch until the quit dialog has asked whatever ⌘Q would ask (EDITING.md, "Dialogs") |
| Menu | `crates/ducktable/src/main.rs` | DuckTable → Check for Updates…, present only when the updater started |
| Release | `release/release ducktable` in the tap | Stamps the version, builds, notarizes, makes the disk image, signs the feed, tags, publishes, and updates the cask; undoes itself when a step fails |

## The feed release

A `ducktable-vX.Y.Z` release carries `DuckTable.dmg` and `appcast.xml`. The
repository's `/releases/latest` is harbor's, so the newest version needs an
address of its own: one extra release, **`ducktable-updates`**, never changes
name and holds

- `appcast.xml`, the feed installed copies read, which offers the newest
  version and names the disk image on its `ducktable-vX.Y.Z` release;
- `DuckTable.dmg`, the newest one, for the installer and for people.

It is a prerelease and never `--latest`. The zips and deltas on it are
versions up to 2.0.2, which the feed does not list.

Two signatures, for two jobs:

- **Gatekeeper** judges a file marked as downloaded from the internet, as
  Homebrew and browsers mark it, on first launch. It accepts an app signed with
  a Developer ID and notarized: Apple has scanned it and issued a ticket, which
  the release staples into the app and the disk image so the check works
  offline.
- **Sparkle** accepts an update when its code signature is valid and its EdDSA
  signature matches `SUPublicEDKey`.

## One-time setup

### 1. The Developer ID and notarization

Releases are signed with the Developer ID Application certificate of the
individual team `SD6N7Z8P9P`, the same one local builds use and the one Shotts,
Transfer and Lyte ship with. Its private key lives in the login keychain; to
release from another Mac, export the certificate with its key from Keychain
Access and import it there. Notarization signs in through the notarytool
keychain profile `notary-tool`, stored once per Mac and shared with those apps.

```sh
security find-identity -v -p codesigning   # must list "Developer ID Application: Steve Shreeve (SD6N7Z8P9P)"
xcrun notarytool store-credentials notary-tool   # Apple ID, an app-specific password, team SD6N7Z8P9P
xcrun notarytool history --keychain-profile notary-tool
```

A Mac without the certificate builds with `SIGN=- scripts/macos-app.sh`, ad
hoc and without the hardened runtime; such a bundle runs where it was built
but cannot be released.

### 2. The update signing key

Updates are signed with an ed25519 key of DuckTable's own, under the keychain
account `ducktable` (each of the owner's apps has its own; never mix them, and never delete or export a key by service alone,
which would take them all). The private half lives in the login keychain and,
as a backup, in the gitignored `notes.txt` at the repository root, which is
never committed. The public half is `assets/sparkle-public-key.txt`, which the
bundle carries as `SUPublicEDKey`. The tools land in
`.ducktable-cache/sparkle/<version>/bin` after any `scripts/macos-app.sh` run.

```sh
bin=.ducktable-cache/sparkle/2.11.2/bin
$bin/generate_keys --account ducktable -p                       # prints the public key; it must equal assets/sparkle-public-key.txt
$bin/generate_keys --account ducktable -x /tmp/ducktable-key    # exports the private key for a backup
$bin/generate_keys --account ducktable -f /tmp/ducktable-key    # imports it on another Mac
rm /tmp/ducktable-key
```

Losing the private key strands every installed copy on its version, because an
app only trusts the key it shipped with. Anyone who has it can sign an update
every installed copy will accept.

## The bundle's identity

`scripts/macos-app.sh` signs the app with `--identifier com.shreeve.ducktable`,
the same string as `CFBundleIdentifier`, and fails the build unless
`codesign -dv` reports it for both `DuckTable.app` and
`Contents/MacOS/ducktable`. Sparkle's nested code is signed first and keeps Sparkle's own
identifiers. The identifier is a label, not a credential. macOS files privacy
decisions under it — Local Network above all, which DuckTable needs for SSH
tunnels to hosts on the LAN — so holding it fixed keeps one row in System
Settings attached to the app through every update. The bundle's
`NSLocalNetworkUsageDescription` is the sentence macOS shows when it asks.

Every version signs with the same Developer ID, so its designated requirement
— the identifier and the team — is the same from version to version. Sparkle
trusts an update by its EdDSA signature against the public key in the
installed copy, and separately requires that the update's code signature be
valid.

Two rules keep an installed copy's identity intact: never re-sign or rename
it, and never copy over it in place, since macOS caches an executable's
signature by inode and kills the next launch of a file overwritten under it.
`install.sh` and `scripts/install-local.sh` stage the bundle beside
the destination, rename the installed app aside, rename the staged one in,
remove the old one last (putting it back if the rename fails), and register
the result with Launch Services (`lsregister -f`). Sparkle replaces the
bundle whole on update, which is the same kind of swap. `install.sh`
takes a download only when it is signed with the team's Developer ID and
Gatekeeper accepts it as notarized, since any valid signature, an ad hoc one
included, passes a plain verify. Both refuse while the copy they would
replace is running: quitting is the app's to do, where ⌘Q asks before
anything staged is lost.

## Cutting a release

First land the version's changelog section, `## X.Y.Z — <date>` in
`CHANGELOG.md`, and the Sparkle pin if Sparkle has a newer stable release: the
section becomes the GitHub release notes and the notes Sparkle shows in the
update dialog, and the script refuses a release without one, or with a stale
pin. When harbor ships too, release it first, so the lockfile records its new
version. Then, from a checkout of `shreeve/homebrew-tap` beside this
repository, with this one clean and on `main`:

```sh
release/release ducktable X.Y.Z --notes     # prints the notes it would publish, and nothing else
release/release ducktable X.Y.Z --dry-run   # builds and notarizes under ducktable/.release/X.Y.Z; publishes nothing
release/release ducktable X.Y.Z             # releases, and updates the cask
```

The script sets `version` in `Cargo.toml`, runs `cargo update -w` and commits
"DuckTable X.Y.Z"; builds, notarizes and staples the app and the disk image;
writes and checks the feed; then pushes `main` and the `ducktable-vX.Y.Z` tag
together, publishes the release (never `--latest`), and puts the disk image and
the feed on `ducktable-updates`. Commits on `main` that are not pushed go out
with the tag, so a README that names a new file never appears before the file.
What it checks first, and what to do when a step fails, is in the
[shared guide](https://github.com/shreeve/homebrew-tap/tree/main/release).

A dry run still sends the app to Apple, which makes nothing public. Installed
copies pick a version up on their next daily check, or on Check for Updates.

## Trying it locally

Debug builds keep the updater dormant so the dev bundle never offers to
replace itself. To exercise the real flow from one:

```sh
scripts/macos-app.sh
DUCKTABLE_FORCE_UPDATER=1 open target/DuckTable.app
```

Check for Updates then talks to the real feed.

To rehearse an actual update without publishing, make a dry run, serve its
`feed` directory with any static server after pointing the enclosure in
`appcast.xml` at that server, and give Sparkle's `sparkle` command-line tool a
scratch copy of the older app and the served feed's address (`--feed-url`).
