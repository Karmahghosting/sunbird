# Adding GIF favorites on Windows x64

The optional `phoenix.gifFavorites` API requires both `discord-read` and
`discord-write`. Ask the user before adding a GIF or starting an automatic
import, and stop queued work if they revoke that choice. Pass the decimal ID of
the foreground account for which the user chose the action. Never reuse that
decision for a different account.

```ts
const writer = phoenix.gifFavorites;
if (writer) {
    const status = await writer.addForForeground(accountId, {
        url: messageLink, src: mediaLink, width, height, format: 1
    });
}
```

- `url` is the exact key sent in a message. `src` is its public HTTPS media.
  Use an image (format 1) or video (format 2), with both dimensions between
  1 and 16,384. Media hosts are restricted to Tenor, Giphy, i.imgur.com,
  gif.fxtwitter.com and unsigned Discord attachment URLs.
- `addManyForForeground(accountId, items)` accepts 1–12 entries. Results are
  in input order. An entry can be `added`, `already-present` (including a
  duplicate in the batch), or `unsupported`. The latter also covers size or
  ordering limits. No method removes favorites or accepts raw settings.
- `cancelPendingForForeground(accountId)` cancels this plugin's pending
  submissions for that account. Unloading cancels all its pending work.
  Neither operation undoes an update already sent.

Workers serialize changes, read the current FrecencyUserSettings, preserve the
favorite GIF section and append new entries to it. Only this section is sent,
conditioned on the observed data version. A fresh read must confirm a newer
version, every previous key and the added media. The API rejects on a stale
session, a version conflict, an invalid snapshot or an uncertain result.
Reconcile an uncertain result with the selected account's favorites before
offering another attempt. The picker may need to refresh.

This uses Discord's client settings protocol. The automated tests exercise
synthetic snapshots and a detached JS instance without using a Discord account.
