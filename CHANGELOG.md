# Changelog

## Unreleased

- List owned playlists, create a private playlist and add videos with `playlists`.

- Inspect owner upload details with `studio check` and channel eligibility with
  `studio channel`. Rename a video with `posts edit --title`.
- Preview and apply a cover or public release time to a processed private
  upload with `posts thumbnail` and `posts schedule`.

- `auth key --help` and the README's `key_not_read` row say what to run and what to answer, without "at the screen".
- The repository is now `creator-desk/youtube-cli`: `self-update` reads its releases there, and the
  other links to it name it. GitHub redirects the old name.

## 0.2.1

- **Fixed: `auth status --check` called a sign-in not valid that it had not
  checked**: when the Keychain did not give the key (its dialog denied or not
  shown, or the Keychain out of reach), and when YouTube was not reached. It
  said `session_valid: false`, and the person was sent to sign in again, which
  mends neither. The command now fails with that error and its own exit code, as
  the one `error` document.
- `error.reason` of a Keychain dialog that was denied or could not be shown is
  `key_not_read` (exit 1). It was missing for a denied one, and `credential_unreadable` for
  one nobody answered. `credential_unreadable` means a damaged entry.
- `auth set-client --stdin` and `--json-stdin` check that the secret can be stored
  before they read it.
- cli-common v0.55.0 to v0.56.0. Nothing youtube stores changes, and 0.2.0 reads
  it.

## 0.2.0

**Breaking: every command that touches a channel or its sign-in now needs
`--profile <NAME>`.** Callers must pass it: `auth login`, `auth status`,
`auth logout`, `auth key`, `channel` (and `channel show`/`set`), `accounts
list`, `posts create|list|get|uploads|forget`, `comments
list|unanswered|reply`, `categories` and `api`. There is no default
profile, no environment variable or config value picks one, and a lone
profile is not picked. Without it the command exits 2 before any Keychain
read or request, naming the profiles that exist.

These need no profile: `--help`, `--version`, `info`, `profiles …`,
`quota`, `config path|show|set|unset`, `auth set-client`, `self-update`
and `completions`. The OAuth client and the defaults for new posts are
shared by every profile.

- **Adopting the existing sign-in.** An install that was signed in before
  this release keeps that sign-in where it is. Name it once, then pass the
  name:

  ```sh
  youtube profiles adopt work
  youtube --profile work auth status
  ```

  `adopt` finds the sign-in by its vault file without reading the Keychain,
  so it raises no dialog, and nothing is moved: the sign-in, its upload
  ledger and its recorded channel stay as they were. Adopt it before adding
  profiles: a profile added instead has a ledger of its own, so it would not
  refuse a video posted before. `profiles add` says so while an
  earlier sign-in is unadopted. If only an upload ledger is left, it says so
  only before the first profile is added, so adopt first. A ledger left by an `auth
  logout` before the upgrade can be adopted too.
- New: `profiles list|add|rename|remove|adopt|leftovers` (`profile-list/v1`,
  `profile-change/v1`), from cli-common. A profile added since keeps its
  sign-in and upload ledger in the vault, and its channel in its config
  settings; `rename` leaves them where they are, `remove` (asks; `--force`)
  deletes them from this machine without revoking the grant at Google. The
  names `client`, `upload` and `drive` are refused.
- What a profile has in the vault is kept under its storage name, which it
  gets when it is added or adopted and keeps through `profiles rename`. So a
  rename moves nothing, cannot be cut off halfway and can run while a command
  does. A profile removed and added again has none of the earlier one's
  sign-in or ledger.
- `profiles leftovers` (`profile-leftovers/v1`) lists what is kept under a
  storage name no profile has; `--remove <STORAGE_NAME>` removes it
  (`profile-leftover-removed/v1`; asks; `--force`). That cannot be undone, and
  another `--config` may have a profile stored there.
- A lost config no longer lets a video go out twice. An upload record names
  its channel, and `posts create` refuses (exit 2) a file that a ledger no
  profile has says went to the same channel; `--again` posts it. A record
  without a channel, or one that does not read, is a warning on stderr;
  `ownerless_uploads` in `--json` lists the first kind. Every refusal and
  warning about an earlier post comes before the question, and after the
  check for `--force` or a terminal (exit 6), which reads nothing. `posts
  uploads` lists a refused post, only for this profile's channel, with
  `ownerless` true, its `storage_name` and its `channel_id`; its table
  shows the `storage_name`. `posts recover <STORAGE_NAME>`
  (`upload-ledger-recovered/v1`) adds that ledger's entries of the profile's
  channel to its own; `--include-no-channel` adds those that name none, without
  their open uploads. It counts what it left. `profiles add` says so when the vault holds entries and the
  config no profile. See "A lost config" in the README.
- Refusals of `posts create` (exit 2) carry a reason: `already_posted` for a
  file already posted, `upload_unfinished` for one whose upload began and did
  not finish and that this command cannot resume, and `category_invalid` for a
  `--category` that is no category id.
- An upload and a reply check with YouTube that the sign-in is for the
  profile's channel right before they are sent (1 unit). Another channel's is
  refused: exit 3, reason `account_mismatch`. So is one that another command
  stored while this one ran, at the next renewal. An upload left open on one
  channel is not finished as another.
- `auth logout` revokes the sign-in it deletes, also one that another command
  stored while it waited for the lock.
- With the Keychain's dialog denied or not answered, or the Keychain not
  reached, `profiles remove` and `auth logout` stop with nothing changed. Only
  a key that is lost lets them go on.
- `profiles remove` and `auth logout` work with the vault's key lost.
  `profiles remove` then leaves the upload ledger and says so; `auth logout`
  says that the grant is still there at Google (`revoke_error`).
- Messages, remedies and documents name the profile as it is called when they
  are printed, also after a rename while the command ran.
- Builds between 0.1.x and 0.2.0 that already had profiles kept them under
  their names. Their config and vault work as they are, with no new sign-in.
  Once a profile is added, adopted or renamed by this version, those builds
  refuse the config.
- Each profile has its own upload ledger, so a file posted to one channel
  is not refused on another.
- `auth status`, `auth login` and `auth logout` add `profile` to their
  documents. Sign-in remedies name `youtube --profile <NAME> auth login`.
- Commands that change the config at the same time no longer undo each
  other: every change is a locked read-modify-write of the file as it is
  then (`ConfigStore::update`). The lock is an empty `.lock` file in
  `~/.config/youtube/`. A command that waits 10 seconds for it exits 5,
  with the config unchanged; run it again. A copy of youtube older than 0.2.0
  takes no lock, so do not keep one running beside this one.
- `auth login` and `auth logout` exit 1 and leave the config as it is when
  their profile was removed while they ran, also when one of that name was
  added since. So does a renewal, which then stores nothing. `auth login` does so
  too when the OAuth client was changed meanwhile. A refused `auth login`
  puts back the sign-in it had replaced, so a profile never acts as one
  channel while its record names another.
- `posts create` stops, with nothing sent, when its profile was removed or
  signed out before the upload is recorded. A rename leaves the record in
  place.
- `posts forget` removes a ledger entry that does not read; its document
  then has no `title`. Such an entry's error has the reason
  `ledger_entry_unreadable`.
- `auth logout --forget` removes the shared OAuth client only when no other
  sign-in is stored, and says why it is kept
  (`client_kept` in its document). It used to remove it
  always, which would leave every other profile unable to renew. Once the
  vault is empty it also removes the vault's Keychain key
  (`vault_key_removed` in its document). The upload ledger stays, and keeps
  the key: delete it with `profiles remove`.
- A note about vault files that do not decrypt names their directory.
- Commands named in messages, remedies and help carry `--profile`.
- cli-common v0.46.0 to v0.55.0.

### Rolling back to 0.1.x

0.1.x does not know `profiles`: its next write to the config drops them,
with every profile's channel. So save the config first, then restore the one
0.1.x wrote last (`youtube config path` says if yours is elsewhere):

```sh
test ! -e ~/.config/youtube/config.json.profiles &&
  cp ~/.config/youtube/config.json ~/.config/youtube/config.json.profiles &&
  cp ~/.config/youtube/config.json.pre-profiles ~/.config/youtube/config.json
```

Run again, this stops at the `test` and changes nothing, so the saved
profiles are never overwritten. With no `config.json.pre-profiles` the last
`cp` fails: the config is saved all the same, and `config.json` stays as it
is.

Then install 0.1.x and, before any other command, run:

```
youtube auth status --check
```

0.1.x and the adopted profile share one stored sign-in, but the channel it
belongs to is recorded in `config.json`. If the adopted profile signed in to
another channel since the upgrade, the restored file still names the earlier
one: `posts create` would ask about that channel and post to the other. The
check compares the two. If it names another channel, or finds no sign-in, run
`youtube auth login`.

0.1.x also uses the adopted profile's upload ledger. The sign-ins and ledgers
of the other profiles stay in the vault, out of its reach. What `config set`,
`config unset` and `auth set-client` changed in this version is not in the
restored file: run them again.

To come back, upgrade, and before running any other command:

```sh
test -e ~/.config/youtube/config.json.profiles &&
  { grep -q '"profiles" *:' ~/.config/youtube/config.json ||
    cp ~/.config/youtube/config.json ~/.config/youtube/config.json.pre-profiles; } &&
  mv ~/.config/youtube/config.json.profiles ~/.config/youtube/config.json
```

Without `config.json.profiles`, a profile added again has none of the earlier
sign-ins or ledgers, and could post a video a second time: before posting,
follow "A lost config" in the README, which gives it the ledger back.

Then, before any other command with the adopted profile, run:

```
youtube --profile <NAME> auth status --check
```

If `auth login` ran in 0.1.x, the shared sign-in may act as another channel
than the one this file records, and `posts create` would show one channel and
post to the other. So after an `auth login` or `auth logout` in 0.1.x, or when
the check fails, run `youtube --profile <NAME> auth login` before anything
else with that profile. The other profiles are as they were, and nothing
needs adopting again. If no profile had adopted the sign-in, `youtube
profiles adopt <NAME>` and then `auth login` keep what 0.1.x posted in its
ledger.

The block keeps what 0.1.x wrote last for another way back. A `config.json`
that still has `profiles` is this version's, which 0.1.x never changed, and is
not kept as 0.1.x's. Run again, the block stops at the `test` too. What 0.1.x
changed in its config is not in the restored file:

- `config set` and `config unset`: run them again.
- `auth set-client`, or `auth logout --forget`, which removes the client: run
  `youtube auth set-client` again, with the client's id and secret, before
  `auth login`.

If you stay on 0.1.x, delete `config.json.profiles`: it names the channels
and the OAuth client id, and no youtube command removes it.

About `config.json.pre-profiles`:

- The first change to a config that 0.1.x wrote copies that file, as it was,
  to it, replacing an earlier copy. It always holds what 0.1.x wrote last.
- `adopt` changes nothing 0.1.x reads. The adopted profile's first `auth
  login`, `auth logout` or `profiles remove` moves the channel from the
  config's top level into the profile or removes it; without the copy, 0.1.x
  then finds the sign-in but no channel, and asks for `auth login` again.
- `auth logout --forget` of the adopted profile, or one that removes the
  OAuth client, and `profiles remove` of the adopted profile delete it, since
  it names the channel and the OAuth client id; after any of these, going
  back means signing in again. `--forget` of another profile that leaves the
  client leaves it.
