{
  lib,
  stdenv,
  stdenvNoCC,
  nodejs_24,
  esbuild,
  binaryen,
  rustPlatform,
  symlinkJoin,
  fenix,
  pluginPack,
  version,
  # The site's other files, copied into web/plugins first so version.json lists them.
  natives ? null,
  # web/discord.json's mapped releases' desktop loaders, as scripts/old-loaders.sh unpacks them.
  loaders ? null,
}:

let
  toolchain =
    with fenix;
    combine [
      latest.cargo
      latest.rustc
      latest.rust-src
      targets.wasm32-unknown-unknown.latest.rust-std
    ];
  pluginDeps = rustPlatform.importCargoLock { lockFile = ../plugins/Cargo.lock; };
  stdDeps = rustPlatform.fetchCargoVendor {
    name = "plugin-rust-std-deps";
    src = fenix.latest.rust-src;
    cargoRoot = "lib/rustlib/src/rust/library";
    hash = "sha256-ZkmORInFVnX0aiZIV4yplegUnA5IV6D1ripuLOX7E0M=";
  };
  scripts = lib.fileset.fileFilter (
    file: file.hasExt "ts" || file.name == "tsconfig.json"
  ) ../plugins;
  # The in-tree plugins, or with `repo` (a sunbird-tools/plugins checkout) that repo's plugins,
  # built in this workspace against this checkout's SDK so an SDK change that breaks them fails too.
  pack =
    repo:
    stdenv.mkDerivation {
      pname = if repo == null then "sunbird-plugins-wasm" else "sunbird-repo-plugins-wasm";
      inherit version;
      src = lib.fileset.toSource {
        root = ../.;
        fileset = lib.fileset.unions [
          ../Cargo.toml
          ../crates/sdk
          ../crates/sdk-macros
          (lib.fileset.difference ../plugins scripts)
          ../wit
        ];
      };

      strictDeps = true;
      nativeBuildInputs = [
        binaryen
        toolchain
        rustPlatform.cargoSetupHook
      ];
      # The plugin workspace rebuilds std, so Cargo uses both lockfiles' registry crates.
      cargoDeps = symlinkJoin {
        name = "cargo-vendor-dir";
        paths = [
          pluginDeps
          "${stdDeps}/source-registry-0"
        ];
      };
      cargoRoot = "plugins";
      CARGO_NET_OFFLINE = "true";
      dontConfigure = true;
      dontFixup = true;
      # Its plugins depend on sunbird-sdk alone, so the vendored crates cover them and Cargo adds
      # them to the lockfile offline. One with a native library is left out, since that library
      # is built for each platform outside the workspace and the plugin won't start without it.
      postPatch = lib.optionalString (repo != null) ''
        mkdir plugins/repo
        for manifest in ${repo}/*/Cargo.toml; do
          dir=$(dirname "$manifest")
          [ -e "$dir/native" ] || cp -r --no-preserve=mode "$dir" plugins/repo/
        done
        # Test even the plugins pinned to a newer SDK against this checkout.
        sed -i 's|^sunbird-sdk = { git = .*|sunbird-sdk = { workspace = true }|' plugins/repo/*/Cargo.toml
        sed -i 's|^members  = \[|members  = [ "repo/*",|' plugins/Cargo.toml
      '';
      buildPhase = ''
        runHook preBuild
        manifests=(plugins/${if repo == null then "" else "repo/"}*/Cargo.toml)
        ${lib.getExe pluginPack} "''${manifests[@]%/Cargo.toml}" --out plugins-wasm > manifests.jsonl
        runHook postBuild
      '';
      installPhase = ''
        runHook preInstall
        mkdir "$out"
        mv plugins-wasm "$out/plugins"
        mv manifests.jsonl "$out/"
        runHook postInstall
      '';
    };
  wasm = pack null;
in
stdenvNoCC.mkDerivation {
  pname = "sunbird-plugins";
  inherit version;
  passthru = {
    inherit wasm;
    repo = pack;
  };
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions (
      [
        scripts
        ../web/plugins/platform-indicators
        ../web/tools/bundle-plugins.ts
      ]
      ++ lib.optionals (natives != null) [
        ../web/discord.json
        ../crates/runtime/src/fetch.rs
      ]
    );
  };

  strictDeps = true;
  nativeBuildInputs = [
    nodejs_24
    esbuild
  ];
  dontConfigure = true;
  # version.json lists the CRC-32 of every file as bundle-plugins.ts wrote it.
  dontFixup = true;
  buildPhase = ''
    runHook preBuild
    cp ${wasm}/plugins/*.wasm web/plugins/
  ''
  + lib.optionalString (natives != null) ''
    cp -r --no-preserve=mode ${natives}/. web/plugins/
  ''
  + lib.optionalString (loaders != null) ''
    cp -r --no-preserve=mode ${loaders} web/loaders
  ''
  + ''
    node web/tools/bundle-plugins.ts --packed ${wasm}/manifests.jsonl
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p "$out"
    cp -r web/plugins "$out/plugins"
    if [ -e web/version.json ]; then cp web/version.json web/discord.json "$out/"; fi
    runHook postInstall
  '';
}
