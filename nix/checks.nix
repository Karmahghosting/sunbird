{
  pkgs,
  crane,
  microcord,
  fenix,
  # A sunbird-tools/plugins checkout, whose plugins the plugin checks start and test too.
  pluginsRepo,
}:

let
  inherit (pkgs) lib;
  backend = import ./microcord.nix { inherit pkgs microcord; };
  cargo = import ./cargo.nix { inherit pkgs crane fenix; };
  inherit (cargo)
    common
    craneNightly
    craneStable
    windowsApps
    ;
  members = import ./members.nix { inherit lib; };

  host = common // {
    cargoExtraArgs = "--locked --workspace";
  };
  hostDeps = craneNightly.buildDepsOnly host;
  hostChecks = host // {
    cargoArtifacts = hostDeps;
  };

  clippyDeps =
    craneLib: args: targets:
    craneLib.buildDepsOnly (
      args
      // {
        doCheck = false;
        buildPhaseCargoCommand = "cargoWithProfile clippy ${args.cargoExtraArgs} ${targets}";
      }
    );

  androidChecks = lib.mapAttrs' (
    abi:
    { target, clangTarget }:
    let
      args = common // cargo.ndk target clangTarget;
    in
    lib.nameValuePair "clippy-${abi}" (
      craneNightly.cargoClippy (
        args
        // {
          cargoArtifacts = clippyDeps craneNightly args "";
          cargoClippyExtraArgs = "-- -D warnings";
        }
      )
    )
  ) cargo.androidTargets;

  windowsPackages = [
    "phoenix-hook"
    "phoenix-sigs"
    "phoenix-runtime"
    "phoenix-runtime-desktop"
    "phoenix-ui-desktop"
  ]
  ++ windowsApps
  ++ [
    "phoenix-wire"
    "phoenix-ui-mobile"
    "phoenix-themes"
  ];
  windows =
    flags:
    common
    // cargo.windows "x86_64" flags
    // {
      cargoExtraArgs = "--locked ${members.flags windowsPackages}";
    };
  windowsSource = members.scope {
    os = "windows";
    roots = windowsPackages;
    tests = true;
  };
  windowsClippy = windows [ ];
  windowsTest = windows cargo.crtStatic // {
    CARGO_PROFILE = "dev-fast";
    CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER = "wine";
  };
  windowsTestDeps = craneStable.buildDepsOnly (windowsTest // { doCheck = false; });
  windowsBuild =
    roots:
    craneStable.buildPackage (
      windowsTest
      // members.scope {
        inherit roots;
        os = "windows";
      }
      // {
        cargoArtifacts = windowsTestDeps;
        cargoExtraArgs = "--locked ${members.flags roots}";
        doCheck = false;
      }
    );
  windowsHarness = windowsBuild [ "plugin-harness" ];
  windowsLoader = windowsBuild windowsApps;

  build =
    profile: name:
    let
      roots = [ name ];
      args = common // {
        CARGO_PROFILE = profile;
        cargoExtraArgs = "--locked ${members.flags roots}";
        doCheck = false;
      };
    in
    craneNightly.buildPackage (args // members.cached craneNightly args { inherit roots; });

  # The stand-in is built optimized because the runtime reads its handlers' success word out of
  # their code, which unoptimized code computes instead of storing.
  standIn = build "release" "stand-in";
  harness = build "dev-fast" "plugin-harness";
  loader = build "release" "phoenix-loader";

  sigscanArgs =
    common
    // members.scope { roots = [ "sigscan" ]; }
    // {
      CARGO_PROFILE = "dev-fast";
      cargoExtraArgs = "--locked -p sigscan";
      doCheck = false;
    };
  sigscan = craneNightly.buildPackage (
    sigscanArgs // { cargoArtifacts = craneNightly.buildDepsOnly sigscanArgs; }
  );

  inherit (import ./packages.nix { inherit pkgs fenix; }) plugins;
  inherit (import ./discord-checks.nix { inherit pkgs sigscan; })
    pins
    package
    tls
    desktopLocators
    desktopBuilds
    androidLocators
    mobileColors
    ;
  pluginChecks = import ./plugin-checks.nix {
    plugins = pkgs.symlinkJoin {
      name = "sunbird-tested-plugins";
      paths = [
        plugins
        (plugins.repo pluginsRepo)
      ];
    };
    inherit
      pkgs
      craneNightly
      harness
      pins
      standIn
      desktopBuilds
      androidLocators
      ;
    scenarioArgs =
      common
      // {
        inherit (harness) cargoArtifacts CARGO_PROFILE;
      }
      // members.scope {
        roots = [ "plugin-harness" ];
        tests = true;
      };
  };
in
androidChecks
// desktopLocators
// androidLocators
// mobileColors
// pluginChecks
// lib.optionalAttrs pkgs.stdenv.hostPlatform.isx86_64 {
  live-linux-x86_64 =
    let
      live =
        loader:
        import ./live.nix {
          inherit
            backend
            pkgs
            harness
            loader
            plugins
            tls
            ;
          distro = package "linux-x86_64" pins.distros."linux-x86_64";
          inherit (pins.distros."linux-x86_64") version;
        };
    in
    # `.dev` runs the same check on a loader that builds in a third of the time.
    live loader // { dev = live (build "dev-fast" "phoenix-loader"); };
  live-windows-x86_64 = import ./live-windows.nix {
    inherit
      backend
      pkgs
      windowsHarness
      windowsLoader
      plugins
      tls
      ;
    distro = package "windows-x86_64" pins.distros."windows-x86_64";
    inherit (pins.distros."windows-x86_64") version;
  };
}
// {
  clippy-host = craneNightly.cargoClippy (
    hostChecks
    // {
      cargoClippyExtraArgs = "--all-targets -- -D warnings";
    }
  );
  test = craneNightly.cargoTest hostChecks;

  windows-clippy = craneStable.cargoClippy (
    windowsClippy
    // windowsSource
    // {
      cargoArtifacts = clippyDeps craneStable windowsClippy "--all-targets";
      cargoClippyExtraArgs = "--all-targets -- -D warnings";
    }
  );
  windows-test = craneStable.cargoTest (
    windowsTest
    // windowsSource
    // {
      cargoArtifacts = windowsTestDeps;
      nativeBuildInputs = windowsTest.nativeBuildInputs ++ [ pkgs.wineWow64Packages.stable ];
      preBuild = ''
        export HOME="$TMPDIR" WINEPREFIX="$TMPDIR/wine" WINEDEBUG=-all
      '';
    }
  );
  windows-harness = windowsHarness;
  windows-build = windowsLoader;
}
