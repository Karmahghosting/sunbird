# Native GIF favorites for plugins

This proposal would let a Sunbird plugin add a GIF to the signed-in user's Favorites picker after the user opts in. Teams GIF is one use case. Members can already share GIFs, and recipients who enable automatic import want those GIFs to appear beside the favorites they add in Discord. The [existing WIT reader](../wit/discord.wit) covers only reading the current list.

## SDK contract

- Add one GIF at a time through a dedicated write grant. Expose a typed WIT operation and, where supported, an optional JavaScript method such as `phoenix.gifFavorites.add(gif)`. Listing, removing and replacing favorites are outside the write grant.
- Accept a GIF reference that the provider can validate, using the existing WIT favorite fields where applicable. Return `added` only after a confirmed write and `already-present` when its canonical identity is already a favorite. Concurrent calls for the same GIF must produce one favorite and preserve existing entries.
- Require explicit opt-in from the current account before an automatic import. Bind pending work to that account and cancel it on account switch, sign-out or consent revocation. A pending operation must never write into the next account.
- Hide the capability when no supported writer is available. If availability changes during a call, return a typed `unsupported` error. Follow SDK error conventions for denied permission, invalid input and failed writes. Teams GIF can still show shared items and let users copy their links.

## Provider dependency

A runtime implementation depends on an officially supported, Discord-approved way to add to native Favorites. The published [Discord OAuth2 scope list](https://docs.discord.com/developers/topics/oauth2#oauth2-scopes) omits GIF favorites. This proposal changes documentation only.

## Validation

- Use a fake provider to test consent, concurrent duplicates, account changes, unavailable providers, invalid input and failed writes. Verify preserved favorites and that the caller counts only confirmed additions as imports.
- Once an approved provider exists, use a dedicated test profile on a supported build. Confirm a shared GIF appears in the native Favorites picker and persists after restart. With import disabled, verify the item remains available in Teams GIF and the native list stays unchanged.
