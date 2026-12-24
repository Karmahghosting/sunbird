{ pkgs, microcord }:

let
  server = pkgs.rustPlatform.buildRustPackage {
    pname = "microcord";
    version = microcord.shortRev;
    src = microcord;
    cargoLock.lockFile = "${microcord}/Cargo.lock";
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ pkgs.zstd ];
    cargoBuildFlags = [ "--bin" "dcb" ];
    doCheck = false;
  };
  files = ../scripts/microcord;
in
# Source this in the VM or builder so its job cleanup covers both servers.
pkgs.writeShellScript "start-microcord" ''
  export PATH=${pkgs.lib.makeBinPath [ pkgs.postgresql pkgs.curl pkgs.python3 ]}:$PATH
  source ${files}/backend.sh
  start_microcord ${server}/bin/dcb "$1" ${files} "$2"
''
