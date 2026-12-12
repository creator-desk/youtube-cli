# Security

Report a vulnerability privately through GitHub's "Report a vulnerability"
on this repository. Please do not open a public issue.

## What youtube protects

- **Tokens, the client secret and open upload sessions** live only in the
  CLI's vault: files under the config directory, sealed with one key in the
  macOS Keychain (service `piekstra.youtube`). They are never printed,
  logged, written anywhere else, or passed in argv. The client secret
  arrives on stdin (`auth set-client --json-stdin` or `--stdin`).
- **The refresh token** keeps a sign-in usable until the owner removes the
  app's access at myaccount.google.com/connections, or `youtube --profile <NAME> auth logout`
  revokes it at Google and deletes it.
- **The settings file** (`config.json`) and its one copy from before
  profiles (`config.json.pre-profiles`) are owner-only and hold no secret,
  but name the channel and the OAuth client id. `auth logout --forget` of the
  adopted profile, or one that removes the OAuth client, deletes the copy,
  and so does `profiles remove` of the adopted profile.
- **Tokens go only to Google**, over https. The endpoint overrides
  (`api_base`, `upload_base`, `token_url`, `authorize_url`, `revoke_url`,
  for tests) accept only Google's own hosts or this machine, and one edited
  into the config by hand outside those is ignored. An upload session on
  another origin than the upload endpoint is refused before any byte or
  token is sent to it. `api` takes only paths under the Data API.
- **The sign-in redirect** ends at `127.0.0.1`, and its `state` and PKCE
  S256 verifier are checked.
- **Writes ask first.** An upload or reply needs a yes at the prompt or
  `--force`, and is refused (exit 6) when nobody can answer. The question is
  asked before any network request. A run that cannot ask exits before the
  Keychain is read; otherwise `posts create` looks in the upload ledger first,
  so that an earlier upload is refused or warned of before the question.
- **Comments are data.** Text from comments is shown on one line with
  control characters removed, and never acted on.
- **The repository** carries no personal data. `tests/no_personal_data.rs`
  scans every tracked file.
