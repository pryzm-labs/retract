<p align="center">
  <img src="assets/retract-icon.png" alt="Retract app icon" width="144">
</p>

<h1 align="center">Retract</h1>

<p align="center"><strong>Find sensitive chat history and remove as much of it as each service still permits.</strong></p>

<p align="center">
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-2cbf9b.svg"></a>
  <a href="https://github.com/Pryzm-Labs/retract/actions/workflows/secure-build.yml"><img alt="Secure build" src="https://github.com/Pryzm-Labs/retract/actions/workflows/secure-build.yml/badge.svg"></a>
  <img alt="macOS 12 or newer" src="https://img.shields.io/badge/macOS-12%2B-9baab2.svg">
  <img alt="Apple silicon" src="https://img.shields.io/badge/architecture-Apple%20silicon-9baab2.svg">
</p>

> [!WARNING]
> Retract is destructive pre-release software. Review every frozen plan and begin with a new disposable conversation. Preview archives are ad-hoc signed but are **not Apple-notarized**. Build from source if you do not want to run an unsigned download.

![Retract showing a synthetic Design Team conversation](docs/images/retract-overview.png)

*Synthetic fixture data shown; no real Telegram account or conversation is pictured.*

Retract is a local-first macOS desktop app for searching Telegram, Discord and X history, with reviewed cleanup for Telegram and Discord. Archive search and sensitive-data classification run on your Mac. Telegram live search passes your query to TDLib, which can contact Telegram. Reviewed remote deletions contact the selected provider. There is no Retract cloud service or telemetry.

## What Retract can do

- Search keywords across accessible normal and secret chats, including text, captions, filenames, and common media metadata.
- Find likely sensitive data such as email addresses, phone numbers, locations, identity-document language, payment details, IP addresses, recovery phrases, and Ethereum, checksum-valid Bitcoin, and context-associated Solana wallet formats.
- Filter chats that are empty or have no message sent by your account, making abandoned and spam-like conversations easier to review.
- Explain whether each selected item can be deleted for everyone, only for you, or not at all.
- Revoke selected messages, your own history, or the broadest history an administrator can remove before leaving a group.
- Clear or remove a conversation from your own chat list even when there is nothing you can revoke for the other participant.
- Permanently delete a group only when Telegram reports that the signed-in owner has that capability, through a separate critical action.
- Continue eligible cleanup after a rate-limit wait under the same verified account/source, without expanding the reviewed target set. After an app restart, destructive work requires a new review and fresh device-owner authorization; saved jobs never replay automatically.
- Inspect complete cleanup outcomes on demand, including skipped, failed and uncertain results, retry timing, and safe explanations for blocked work.
- Import a Discord Data Package, search only the messages attributed to that archive's owner, and delete selected exact message IDs after verifying the matching Discord account.

Text, photos, videos, documents, voice messages, albums, captions, and other attachments are deleted with their Telegram message when Telegram accepts the request. Discord cleanup targets the exact channel/message IDs in the imported package; it does not crawl Discord or delete other users' messages.

## Important limits

Retract can request only the deletion scope Telegram currently grants your account. It never converts a failed **delete for everyone** operation into **delete only for me**.

Telegram deletion is not global erasure. Forwarded messages, quoted copies, screenshots, downloaded files, exports, notification history, moderation records, backups, and other copies outside Telegram may remain. Sensitive-data detection is heuristic: it can miss data and produce false positives. Retract does not OCR images or inspect document contents.

> [!CAUTION]
> Discord explicitly says that automating a normal user account (a “self-bot”) is forbidden and can result in account termination. Retract's Discord cleanup is an unofficial, unsupported form of normal-user automation. Use it only if you understand and accept that account risk. See [Discord's self-bot policy](https://support.discord.com/hc/en-us/articles/115002192352-Automated-User-Accounts-Self-Bots).

Discord deletion is also not guaranteed global erasure. Access may have changed since the archive was created, attachments can remain cached for a period, and legal, safety, backup, quoted, copied, or downloaded records may remain. Retract counts a deletion when Discord acknowledges it. It records a message as already absent only when Discord returns HTTP 404 with its “Unknown Message” code (10008). If a delete response was lost, a later report of absence leaves the outcome uncertain.

## Install an unsigned preview

The v0.1.x preview supports Apple-silicon Macs running macOS 12 or newer.

1. Download the `.app.zip` and matching `.sha256` from the [Releases page](https://github.com/Pryzm-Labs/retract/releases). Preview builds are published as prereleases.
2. Verify the checksum from the download directory:

   ```sh
   shasum -a 256 -c Retract-v*-macos-arm64.app.zip.sha256
   ```

3. Extract the archive and move **Retract.app** to Applications.
4. Attempt to open Retract. macOS will warn that the app is not notarized.
5. Open **System Settings → Privacy & Security**, find the blocked-app message, choose **Open Anyway**, and confirm only if you trust the downloaded source and checksum.

Do not disable Gatekeeper globally. Each release also publishes a manifest tying the archive to its source tag.

The older `v0.1.0` tag predates the current security remediation. Use current source or a `0.1.1` or newer preview. Maintainers should follow the [release guide](docs/RELEASING.md).

## Build from source

Requirements: Apple-silicon macOS 12+, [Node.js 24.22.3](.nvmrc), Rust 1.100.0, npm, Git, and the Xcode Command Line Tools. The repository includes the pinned TDLib 1.8.64 static archive; a normal build does not require you to compile TDLib manually.

```sh
git clone https://github.com/Pryzm-Labs/retract.git
cd retract
npm ci --ignore-scripts
npm run tauri dev
```

`npm run tauri dev` verifies the bundled TDLib archive before compilation. Rust links those reviewed bytes directly into Retract, so no runtime path or replaceable TDLib dynamic library exists. Rebuilding the native archive itself is a maintainer workflow; end users build from the integrity-checked archive committed to the repository.

Maintainers can reproduce the archive with [`scripts/build-tdlib-static-macos.sh`](scripts/build-tdlib-static-macos.sh). The script requires the exact OpenSSL 3.6.3 installation produced by Cargo's pinned `openssl-src` dependency, records path-remapping compiler flags, excludes a second OpenSSL copy from the combined archive, and accepts output only when both reviewed hashes reproduce.

Environment variables in [`.env.example`](.env.example) are optional developer and CI overrides—not end-user setup. Do not use `VITE_*` variables for Telegram secrets and never commit an `.env` file.

## Choose a data source

On first launch, choose Telegram, a Discord Data Package, or an X archive. There is no fixture or demo option in the end-user app, and Telegram is not required for Discord cleanup.

From Telegram sign-in or first-run Telegram setup, use **Choose data source** to open an imported archive. Switching accounts or sources clears the search term and filters. An archive search stays on this Mac.

Telegram and Discord category searches support up to 1,000 conversations. For larger categories, use **All chats** or select an individual conversation.

### Connect Telegram

1. Sign in to [my.telegram.org](https://my.telegram.org) and open **API development tools**.
2. Create an application if needed, then copy its numeric API ID and 32-character API hash.
3. Enter both values in Retract. Enable Telegram's test server only when using disposable test-DC accounts.
4. Save settings and complete QR, phone/code, and two-step verification as requested by Telegram.

The API hash, TDLib database key, and encrypted job-store key live in one versioned macOS Keychain vault. Session databases use TDLib encryption in the operating system's app-data directory. The version-3 job store is authenticated to its provider/profile; plans and jobs additionally bind the verified account and source. Telegram message bodies and private filenames are not indexed automatically or stored in Retract's job state. Exact confirmation titles remain encrypted plan data.

### Import and clean Discord history

> [!WARNING]
> Discord cleanup is experimental and pre-release. Archive import and local search are non-destructive, but live user-token automation is unsupported by Discord. Use only a disposable owner-authored message for testing, verify the exact account and target, and assume Discord may restrict the account.

First request a package in Discord under **User Settings → Data & Privacy → Request your data**. Discord says package generation can take up to 30 days; its [Data Package guide](https://support.discord.com/hc/en-us/articles/360004957991-Your-Discord-Data-Package) explains the contents and current request flow.

1. In Retract, choose **Import Discord package** and select the ZIP. Do not extract it first.
2. Wait for the local import counter to reach **Archive ready**, then choose the imported account.
3. Search and privacy-scan the archive before connecting to Discord. Importing alone never contacts Discord or deletes anything.
4. Open Discord connection settings. Read and acknowledge the unsupported-account-automation warning.
5. Use **Enter token manually**. Follow the in-app browser-neutral Developer Tools instructions and paste only the `Authorization` header value, never a password, cookie, or bot token.
6. Retract verifies `/users/@me` against the archive owner before it enables cleanup. Browser-debug capture exists only in development builds for synthetic compatibility tests and is intentionally absent from release builds.
7. Leave **Remember in macOS Keychain** off for a memory-only session. If enabled, use **Forget** in Discord connection settings to remove the saved token and clear the in-memory session.
8. Select exact archive messages, review the frozen plan and pacing warning, type `DELETE DISCORD MESSAGES`, and complete the macOS device-owner prompt.

Discord may rate-limit a large cleanup, so completion can take a long time. Retract serializes each channel, caps cross-channel work, honors server retry deadlines and stops the current job when the wait exceeds five minutes, and never treats an uncertain request as deleted. Release builds use explicit one-way manual token entry: generic browser-debug token capture is disabled because another local process could race or observe those endpoints. The archive remains local evidence after remote deletion; removing the original ZIP or Retract's imported copy is a separate decision.

First archive use obtains an independent key and upgrades the shared vault while retaining Telegram secret values. **Quit all older Retract copies before first archive use**; older running binaries cannot honor the credential lease, and vault-format downgrades are unsupported. Imported-copy removal cannot erase exports, remote data, backups or filesystem snapshots. See [storage details](docs/STORAGE.md).

When upgrading older job state, Retract retains its exact ciphertext as `jobs.pre-provider.enc` and replaces the active `jobs.enc` with version 3. Older versions cannot read the active v3 file. The backup is never automatically restored or removed; unfinished legacy jobs require a new review. Work belonging to a different account stays blocked, never retargeted. This job migration preserves credential values and TDLib session/profile paths; the separate archive-key upgrade is described above. See the [migration contract](docs/STORAGE.md#job-state-and-migration).

Connection failures show a safe diagnostic with verification retry and connection settings. If a profile is in use, close the other Retract process before retrying. Invalid state remains blocked: preserve the profile and backup rather than deleting or restoring files. A failed settings replacement can be corrected in the app; recovery rediscovers the current connection without automatically repeating a save or cleanup.

### Search an X archive

Choose **Import X archive** and select the ZIP provided by X. Search imported post text or switch on **Privacy findings only**. You can reopen the imported account from **Choose data source**. This workspace runs offline and needs no X credentials. [X archive download instructions](https://help.x.com/en/managing-your-account/how-to-download-your-x-archive)

Use **Back to data sources** in the X sidebar to switch workspaces. Choosing **Telegram** opens your saved connection or shows setup if you haven’t configured one.

Select the original ZIP. Retract reads `data/account.js` and `data/tweets.js`, plus consecutive files named `data/tweets-part1.js`, `data/tweets-part2.js`, and so on. All parts are searchable together once the import finishes. It reads post and reply text and skips rows with structured repost indicators. Text beginning with `RT @` remains searchable when the archive gives no such indicator, so some results may quote another person. Reimport an older ZIP to include those rows in a new source. DMs and media files are outside this importer’s scope. The ZIP limit is 256 MiB. Single-part exports support up to 2 MiB of post JSON and 4,096 rows. Multipart exports support up to 32 parts, 128 MiB of JSON per part, 512 MiB of selected data and 250,000 rows in total. Each row is limited to 2 MiB and each indexed post to 64 KiB of text. Archive records show historical post text and creation timestamps. They grant no live deletion authority.

## Make the first deletion safely

Do not begin with an old or valuable chat. Follow the complete [local live-test guide](docs/LOCAL_LIVE_TEST.md); the short version is:

1. Complete the applicable disposable test-DC cases in the test plan before any production smoke test. A production test requires separate owner authorization and a new private group with an informed participant.
2. Send a unique harmless text message, a disposable image, and a disposable file from your own account.
3. Search the unique token in Retract and filter to **Mine**.
4. Select only those fixtures and confirm the impact panel says **Delete for everyone** for every item.
5. Review the immutable plan, run it, and have the other participant verify that each Telegram message disappeared.

Stop if the displayed reach is not what you expect. Test chat-wide, leave, administrator, and group-destruction actions only after selected-message deletion succeeds. The full release gate is in [docs/TEST_PLAN.md](docs/TEST_PLAN.md).

For Discord, use a disposable account or harmless message set and accept the account-enforcement risk before testing. Request a fresh archive containing a unique message, import it, verify the connected Discord ID matches, select only that message, and have another participant confirm it is gone. Do not test against an account or history you cannot afford to lose.

## Verify in Docker

The preferred project check runs pinned Node and Rust toolchains as a non-root BuildKit user. Project-controlled build and test commands run without network access, and the target uses a cache-only exporter so it does not leave a multi-gigabyte runnable image.

```sh
npm run container:check
```

Docker reduces host toolchain exposure but is not a complete supply-chain sandbox: the Docker daemon, base images, online dependency acquisition, and produced artifacts remain trusted. Review lockfile and base-image digest changes like source changes.

Useful disk commands:

```sh
docker system df
npm run container:cache:status
npm run container:cache:prune
```

The prune command is interactive and scoped to Retract's named BuildKit caches. Retract never prunes unrelated Docker data automatically. Native macOS packaging still runs on macOS because Xcode and Apple frameworks cannot run in a Linux container.

## Security and architecture

- React and TypeScript render the three-pane UI; the webview cannot authorize a destructive operation.
- Rust freezes plans, binds provider/account/source, rechecks live authority where supported, owns confirmations, batches, encrypted state, retries, and cancellation.
- Every destructive action requires a fresh, single-use Touch ID or Mac login-password grant whose native prompt identifies the backend-frozen chat, sender, message count, and plan token as applicable.
- TDLib is pinned by source commit and two SHA-256 checks, verified during the Rust build, and statically linked into the executable; runtime settings and IPC cannot select native code.
- The webview uses a strict content security policy and a minimal Tauri capability allowlist.
- Production bundles resolve only the desktop IPC adapter. Synthetic fixture data is compiled only for tests and the dedicated screenshot build.

Read the [architecture guide](docs/ARCHITECTURE.md) for component ownership and the [threat model](docs/THREAT_MODEL.md) for trust boundaries and residual risks. Report vulnerabilities privately according to [SECURITY.md](SECURITY.md). Never attach Telegram or Discord credentials, tokens, sessions, exports, databases, or private screenshots to a public issue.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) and the [Code of Conduct](CODE_OF_CONDUCT.md). Contributions must use synthetic data and preserve the invariant that everyone-scoped deletion never silently becomes self-only deletion.

Retract is licensed under the [MIT License](LICENSE). Bundled dependency notices are in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Release history is in [CHANGELOG.md](CHANGELOG.md); proposed work is tracked in [GitHub issues](https://github.com/Pryzm-Labs/retract/issues).
