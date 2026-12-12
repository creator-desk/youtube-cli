# Fixtures

The YouTube Data API v3 and Google OAuth answers the tests run against.

`upgrade/` holds configs instead, not answers: `config-0.1.json` as 0.1.x
writes it, and `config-profiles.json` as the first builds with profiles did,
before storage names (`work` adopted the earlier sign-in, `home` signed in
itself).

## Where they come from

Built on 2026-12-09 from the resources and error shapes documented in the
YouTube Data API reference (developers.google.com/youtube/v3/docs) and
Google's OAuth 2.0 documentation. They are not captures: no channel was
signed in when they were written. Keys, nesting and value types follow the
reference, including the ones the code does not read.

When the owner signs in, replace each one with a scrubbed capture and record
the capture date here.

## Scrubbing policy

Every value that identifies a person, a channel or a credential is a dummy.
`tests/fixture_shapes.rs` checks this positively: an identity-bearing field
must hold one of these shapes, so a real value fails the test without the
test naming it.

| Field | Dummy shape |
| --- | --- |
| Channel and playlist ids | `UCtest…`, `UUtest…` (24 characters) |
| Video ids | `vid0000000N` |
| Comment ids | `Ugtestthread000N`, replies `….testreplyNNNN` |
| Names and handles | `Test Channel`, `@testchannel`, `@viewerone`, `@viewertwo` |
| Image and channel addresses | hosts as YouTube serves them, paths holding `test` or a dummy video id |
| Tokens | `ya29.test-…`, `1//test-…` |
| etags | `test-etag` |

Comment text is invented. Never commit a raw capture: an upload session's
address and a token are live credentials.
