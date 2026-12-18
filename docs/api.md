# How youtube talks to Google

What the CLI sends, what comes back, and the traps. Researched 2026-12-09
from the YouTube Data API v3 reference and revision history, Google's OAuth
2.0 documentation and Google Auth Platform's help. Not yet exercised
against a live channel: the tests run against `tests/support` serving
`tests/fixtures`, which follow the reference. Change this file in the same
change as anything that alters how the CLI talks to Google.

## Sign-in

| Step | Request |
| --- | --- |
| Authorize | `https://accounts.google.com/o/oauth2/v2/auth`, a Desktop client, PKCE S256, `state`, a loopback redirect to `http://127.0.0.1:<port>`, `access_type=offline`, `prompt=consent` |
| Exchange | `POST https://oauth2.googleapis.com/token`, `grant_type=authorization_code`, the client id and secret in the form |
| Renew | the same endpoint, `grant_type=refresh_token`, under the family's refresh lock |
| Revoke | `POST https://oauth2.googleapis.com/revoke`, `token=<refresh token>` |
| Scopes | `youtube.upload` (upload) and `youtube.force-ssl` (read the channel's videos and comments, reply, `channels.update`) |

Traps:

- **No refresh token without `prompt=consent`.** Google sends one only on
  the first consent for a client unless asked again. `auth login` asks every
  time and refuses an answer without one.
- **Testing mode ends sign-ins after 7 days.** An External app left in
  Testing gets refresh tokens that expire 7 days after consent; renewal then
  answers `invalid_grant`. The Personal user type, or External set to In
  production, avoids it (README, Owner steps).
- **Scopes can be unticked.** Google's page lets the person grant only some
  of the scopes. `auth login` checks the granted `scope` and refuses a
  partial grant.
- **The out-of-band flow is gone**; the loopback redirect is still supported
  for Desktop clients.
- **A Brand Account channel** is chosen on Google's page, after the Google
  account. Whether the Personal user type can authorize one is unconfirmed.
- **One sign-in per profile, one client for all.** Each profile
  (`--profile <NAME>`) holds its own refresh token, for the channel chosen
  on Google's page when it signed in; all of them use the one Desktop
  client, so they share its project's daily quota. A Personal user type lets
  only its own Google account sign in, so a second channel under another
  account needs an External app. Signing a profile in again as another
  channel replaces that profile's channel and says so.

## Calls

All under `https://www.googleapis.com/youtube/v3` with `Authorization:
Bearer`, except the upload.

| Command | Calls |
| --- | --- |
| `channel`, `accounts list`, `auth login` | `GET channels?part=id,snippet,contentDetails,statistics,brandingSettings&mine=true` |
| `channel set` | `GET channels?…&mine=true`, `PUT channels?part=brandingSettings` with `{"id","brandingSettings":{"channel":{…}}}` (not retried), then `GET channels?…&mine=true` until it reads as sent (at most 3 reads, 2 and 4 seconds apart), also after a 5xx or a lost connection on the PUT |
| `posts list` | `GET playlistItems?part=snippet,contentDetails&playlistId=<uploads>&maxResults=50`, then `GET videos?part=snippet,status,statistics,contentDetails,fileDetails&id=<up to 50>` |
| `posts edit` | Read the video by ID. A title or description edit preserves other writable snippet fields. For a confirmed change check the signed-in channel with `GET channels?…&mine=true`, refresh the video metadata, send one `PUT videos?part=snippet` and verify with up to three video reads. A lost connection or upstream error without a provider reason also triggers verification. Waits are 2 and 4 seconds. If uncertain, inspect with `youtube --profile <NAME> posts get <ID> --json` before retrying. |
| `studio channel` | `GET channels?part=id,snippet,status&mine=true` |
| `studio check` | Verify the profile via `channels.list`, then `GET videos?part=snippet,status,processingDetails,suggestions,fileDetails,contentDetails&id=<id>` |
| `posts get` | `GET videos?…&id=<id>` |
| `posts create` | `GET channels?…&mine=true` (the sign-in must be the profile's channel; not on a dry run), `POST /upload/youtube/v3/videos?uploadType=resumable&part=snippet,status,paidProductPlacementDetails&notifySubscribers=…`, then `PUT <session>` pieces, then `GET videos?id=` |
| `comments list` | `GET commentThreads?part=snippet,replies&videoId=<id>&maxResults=100&textFormat=plainText&order=time`, and `GET comments?part=snippet&parentId=<thread>` for a thread with more replies than were sent |
| `comments unanswered` | `GET commentThreads?…&allThreadsRelatedToChannelId=<channel>`, the same with `moderationStatus=heldForReview`, `comments?parentId=` as above, `videos?id=` for titles |
| `comments reply` | `GET channels?…&mine=true` (the sign-in must be the profile's channel; not on a dry run), `GET comments?id=<comment>`, `GET commentThreads?id=<thread>`, `GET comments?parentId=<thread>` (always: see Comments), `POST comments?part=snippet` with `{"snippet":{"parentId","textOriginal"}}`, `GET comments?id=<reply>` |
| `categories` | `GET videoCategories?part=snippet&regionCode=<CC>&hl=<lang>` |

## Studio checks

- [Long upload status](https://developers.google.com/youtube/data/reference/rest/v3/channels#status.longUploadsStatus)
  distinguishes an allowed upload from one that requires account verification.
- [Video fields](https://developers.google.com/youtube/data/reference/rest/v3/videos)
  include processing details and source streams for the owner. Processing
  success, `licensedContent` and region restrictions cannot establish the
  absence of Content ID claims.
- YouTube accepts `status.containsSyntheticMedia` on a write and omits it
  on a later list call. With a dry run, `studio check` hashes only the
  serialized `request` using the same method as the uploader. This covers
  neither the file nor subscriber notifications. The local record must
  match the profile, channel and video ID. For a missing, incomplete or
  mismatched record the report omits `synthetic_media_submitted`.
- Studio and player links are for the owner. Browser sessions are independent
  of the CLI's sign-in.

## Uploads

- **Resumable protocol.** The `POST` carries the metadata and
  `X-Upload-Content-Length` and `X-Upload-Content-Type`; the answer's
  `Location` is the session. Pieces go as `PUT <session>` with
  `Content-Range: bytes <from>-<to>/<total>`, in multiples of 256 KiB (the
  CLI sends 8 MiB). `308` means "more", with `Range: bytes=0-<last>` naming
  what arrived (no `Range` when nothing has). `200` or `201` carries the
  video. `PUT` with `Content-Range: bytes */<total>` asks where the session
  stands without sending bytes.
- **A completed session still answers.** Asked again, a finished session
  answers 200 with the video, so an answer lost after the last piece is
  recovered with a status query rather than a second upload.
- **404 or 410: the session is gone** (about a week old). The CLI starts a
  new session once.
- **The session's address is a credential** while open: the CLI keeps it in
  the vault and sends the bearer token only to the upload endpoint's own
  origin, whatever host the `Location` names.
- **Retries.** A 5xx, a 429, or a dropped connection: back off, ask the
  session, continue from there; six failures in a row stop with the rerun as
  the remedy. Any other status stops at once.
- **The metadata is fixed when the session opens.** A rerun with other
  details cannot change an open upload; the ledger records a hash of the
  metadata and refuses the mismatch.

## Posting rules

- **`publishAt`** works only on a private video that has never been
  published. A time in the past publishes at once.
- **Unverified projects** no longer have their uploads locked private
  (revision history, 2026-11-02, reversing the rule of 2020-07-28).
- **Title** 100 characters, **description** 5,000 bytes, **tags** 500
  characters as YouTube counts them (a comma between tags, quotes around a
  tag with a space). `<` and `>` are refused in titles and descriptions.
- **Declarations.** `status.selfDeclaredMadeForKids`,
  `status.containsSyntheticMedia` and
  `paidProductPlacementDetails.hasPaidProductPlacement` are sent on every
  upload; YouTube changes a field only when it is sent.
- **Shorts** have no flag. YouTube treats a vertical or square video of 3
  minutes or less as a Short (3 minutes since 2024-10-15). `kind` comes from
  `fileDetails.videoStreams[0]` (width, height, rotation) and
  `contentDetails.duration`; `fileDetails` is the owner's alone, and is
  absent while a video is processing, so `kind` is then left out.
- **`publishedAt`** on a private video is its upload time, so `published_at`
  is given only for a public or unlisted one; a scheduled one has
  `scheduled_at` from `status.publishAt`.

## Comments

- **Five replies at most** come with a thread (`replies` part), in no
  documented order; `totalReplyCount` says how many there are. The rest are
  read with `comments.list parentId=`. The CLI sorts replies oldest first.
- **A thread's count lags a reply just sent.** Right after a
  `comments.insert`, `totalReplyCount` and the included replies may not show
  it yet. `comments reply` therefore reads every reply with `comments.list
  parentId=` before sending, so the duplicate check sees the reply sent a
  moment ago.
- **One level.** A reply's `parentId` must be a top-level comment; replying
  to a reply means replying under its thread.
- **`textDisplay`** is the rendered text; with `textFormat=plainText` it is
  plain. `textOriginal` is only guaranteed for the author's own comments.
- **Held for review.** `moderationStatus=heldForReview` lists comments
  YouTube held; they are not public and are approved or removed in YouTube
  Studio. The Developer Policies ask that they be labelled as such.
- **Counts are strings** (`"viewCount": "120"`), and a hidden count is
  absent; `hiddenSubscriberCount` hides the subscriber count.

## Channel settings

`channels.update` with `part=brandingSettings` (developers.google.com,
YouTube Data API, Channels: update, and the channel resource):

- **It overwrites every writable member of `brandingSettings.channel`.**
  One the request leaves out is cleared, and a missing `defaultLanguage`
  becomes `en`. The writable members are `description` (at most 1,000
  characters), `keywords` (at most 500 characters together), `country`,
  `defaultLanguage`, `trackingAnalyticsAccountId` and `unsubscribedTrailer`.
  `channel set` reads the channel first and sends its whole
  `brandingSettings.channel` back, less the title, with only the asked-for
  members replaced; the rest go back exactly as read, so a member this list
  misses survives too. The read-back compares every member sent.
- **Keywords are one string**, separated by spaces, a keyword with a space
  in quotation marks (`"pixel art" pixoo`). YouTube cuts them at an
  unescaped quotation mark, so `channel set` refuses a keyword holding one.
- **The title is not writable here**: the API ignores
  `brandingSettings.channel.title`. It is changed in YouTube Studio.
- **No links.** The channel's links box has no property in the Data API,
  for reading or writing. The links that once were in the API went long
  ago: Featured Video and Featured Website with `invideoPromotion` (removed
  from support in 2017 and from the documentation in 2020), and
  `featuredChannelsUrls`, `featuredChannelsTitle` and `showRelatedChannels`
  (2021-05-12). Links are added in YouTube Studio.
- **The banner** goes through `channelBanners.insert`; a
  `brandingSettings` update with only `brandingSettings.image` is a 400.
- `brandingSettings` must be updated in a request of its own, not with
  `localizations` or `status`.

## Quota

| Allowance (per project, per day) | Cost |
| --- | --- |
| 100 uploads (`videos.insert`'s own bucket since 2026-06-01) | 1 per upload |
| 10,000 units for everything else | 1 per read (a list page), 50 per write (`comments.insert`, `channels.update`) |

Both reset at midnight Pacific time. Errors, from `error.errors[].reason`:

| Reason | Status | CLI |
| --- | --- | --- |
| `quotaExceeded` | 403 | exit 5, `quota_exceeded`, not retried |
| `rateLimitExceeded`, `userRateLimitExceeded` | 403 | retried with backoff |
| `uploadLimitExceeded` | 400 | exit 5, `upload_limit_exceeded` |
| `commentsDisabled` | 403 | exit 5, `comments_disabled` |
| `youtubeSignupRequired` | 401 | exit 3, `no_channel` |
| `insufficientPermissions` | 403 | exit 3, `missing_scope` |
| `authError` | 401 | renew once, then exit 3 |

## Developer Policies

The YouTube API Services Developer Policies ask an API client to let the
user revoke access (`auth logout` revokes at Google), to give a privacy
choice on upload (`--privacy` or `--publish-at` is required; there is no
default), to label held-for-review comments, and not to keep API data
beyond 30 days without refreshing it (the CLI keeps none; the upload ledger
holds the file's hash, the title it was given and the video id).

## Editing video metadata

A PUT to videos with part=snippet replaces the snippet. Preserve title and
description unless explicitly replaced. Keep category, tags and language settings. Check channel ownership and
compare writable fields on a fresh read. A failed read does not undo a PUT.

## Staging private videos

Both commands use `channels.list` with `mine=true` and `videos.list` to verify
the channel, owner, processing and privacy. Each preview costs two reads.
Before a write they check the video again.

- [videos.update](https://developers.google.com/youtube/data/reference/rest/v3/videos/update)
  with `part=status` sets `privacyStatus=private` and a future `publishAt`.
  Preserve `license`, `embeddable` and `publicStatsViewable` explicitly. Omit
  `selfDeclaredMadeForKids` and `containsSyntheticMedia` so YouTube retains them.
  Read back the time and visible settings, even after an uncertain result.
  Check the one-minute lead time just before each dispatch, including
  after renewing access on a 401. An existing matching time can still be
  verified during the final minute without sending a new update.
  YouTube may refuse scheduling a previously published video.
- [thumbnails.set](https://developers.google.com/youtube/data/reference/rest/v3/thumbnails/set)
  receives the image bytes at the upload endpoint with `uploadType=media`,
  `videoId` and the JPEG or PNG content type. The response identifies sizes.
  YouTube re-encodes images, so a digest of the input only identifies what was sent.

Schedule writes reserve a marker keyed by channel and video under the
video lock. Compare a fingerprint of the requested settings and time
against a fresh read to resolve an uncertain write. Pending schedules
return `schedule_pending`. Pending playlist inserts return
`playlist_change_pending`. Previews do not clear either marker.
HTTP 429 rejections return `rate_limited` and allow a later retry.
When preparation fails before dispatch or renewal fails after a 401, clear
the marker. Preserve the provider's error and use `write_not_applied` for
an upstream error without a more specific reason. A lost response from
the mutation itself still requires verification.

## Private playlists

Read [playlists.list](https://developers.google.com/youtube/data/reference/rest/v3/playlists/list)
with `mine=true`. Follow every page, including empty intermediate pages, for
playlists and [playlistItems.list](https://developers.google.com/youtube/data/reference/rest/v3/playlistItems/list).
Check the selected channel with `channels.list` and video ownership with `videos.list`.
For [playlists.insert](https://developers.google.com/youtube/data/reference/rest/v3/playlists/insert)
send the title and description and explicit private status. For
[playlistItems.insert](https://developers.google.com/youtube/data/reference/rest/v3/playlistItems/insert)
send a snippet with the playlist ID and a video resource ID. Use 50 units
per insert plus one per read. A per-channel lock serializes local changes.
Recheck immediately before insertion and verify by reading back the match.
An uncertain response starts verification without a second insert.
A pending marker keyed by channel and normalized title or playlist and video
survives lost responses and process exits. Refuse a new insert while it exists.
Clear it after a verified match or a definitive rejection. Require an items
array and validate any continuation token before using a page for writes.
