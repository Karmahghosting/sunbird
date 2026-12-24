# Optional official player for Windows x64

The desktop API opens a separate Sunbird window hosting Microsoft's WebView2 control. It accepts a typed YouTube video ID and optional start position, or a TIDAL track or album ID with zero offset. It has no address field, general navigation, file mapping or JavaScript bridge. It never requests an account token. Playback remains subject to each provider's availability, embedding rights and region restrictions.

## Local build

Use 64-bit Windows, the .NET Framework 4 compiler and the local Microsoft WebView2 1.0.2903.40 assemblies distributed with Visual Studio 2022. The script checks the exact two dependency hashes before compiling. To update the references, review Microsoft's replacement files and the policy tests before changing either digest. The installed Evergreen WebView2 Runtime is needed for playback only. The repository includes no executables or third-party assemblies.

Run from the fork root in a single PowerShell session. Choose a new local staging directory for each build.

```powershell
$references = Join-Path $env:ProgramFiles 'Microsoft Visual Studio/2022/Community/Common7/IDE/PrivateAssemblies'
$stage = Join-Path ([IO.Path]::GetTempPath()) ('sunbird-player-build-' + [guid]::NewGuid().ToString('N'))
& ./tools/official-player/build.ps1 -WebView2Directory $references -Destination $stage
cargo test --locked --offline -p phoenix-runtime-desktop --lib official_player
```

The script runs the policy tests in a console process without a browser or network connection. It sets `SUNBIRD_OFFICIAL_PLAYER_SHA256` for subsequent Cargo commands in this shell. Build the Windows desktop runtime in the same shell. The digest covers the three binaries in their required order. A rebuilt helper needs a matching runtime build. An unpinned runtime exposes no player API.

For installation, use the three files created in the staging directory. Put them in a dedicated `official-player` directory next to Sunbird's `plugins` directory. Extra files, different binaries, remote paths or junctions make the runtime refuse the launch. The SDK never downloads a missing helper.

## API and verification

`phoenix.ui.openOfficialPlayer(expectedAccount, provider, id, startSeconds)` requires the HTTP grant and the active foreground account. Call it only after an explicit selection. The supported provider tags are `youtube`, `tidal-track` and `tidal-album`. The ID and position cross a private pipe, without account information. A single helper can run at a time. The promise resolves on exit. A successful frame navigation does not guarantee playback.

The helper constructs one official iframe and permits its provider's HTTPS resources. It uses a fresh InPrivate environment and clears cookies when closing. A provider can still use transient session storage or cookies. The helper does not import the desktop client's browser data. When the runtime unloads the plugin, loses the account, exits, or reaches its four-hour limit, it closes the input pipe. The helper then closes the WebView and attempts to remove its temporary profile.

The offline tests check request parsing, allowed destinations, file validation, and plugin dispatch through mocked APIs. They do not prove the installed runtime can render a particular player. Check the real Windows build separately for focus, provider errors, account switching, and normal closure.
