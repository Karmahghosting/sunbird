# The Tart guest reaches the builder's Microcord instance over SSH forwards.
{
  pkgs,
  harness,
  backend,
  loader,
  plugins,
  tls,
  distro,
  version,
}:

let
  # Cirrus Labs' macOS 26 with nothing added: the user admin, password admin, signed in to the
  # desktop, with ssh on and sudo that asks nothing.
  image = "ghcr.io/cirruslabs/macos-tahoe-vanilla@sha256:eeec54bfe1f076e27786c5d92b89187a05b1d109b5071eb2dcdf02d596e34640";
  # One connection carries every command: the guest refuses the right password about once in
  # 60 sign-ins during its first minute up.
  ssh = "sshpass -p admin ssh -F /dev/null -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o PubkeyAuthentication=no -o ControlMaster=auto -o ControlPath=guest.ssh -o ControlPersist=yes";
in
pkgs.runCommand "sunbird-live-macos-aarch64-${version}"
  {
    nativeBuildInputs = [
      pkgs.brotli
      pkgs.openssh
      pkgs.socat
      pkgs.sshpass
      pkgs.python3Packages.vncdotool
    ];
    requiredSystemFeatures = [ "tart-guests" ];
    # The guest is the builder's, as is the folder a build asks for one in.
    __noChroot = true;
  }
  ''
    # Nothing keeps two builds on one Mac apart, so each takes its own ports.
    api=$((20000 + RANDOM % 20000))
    proxy=$((api + 1))
    # A build that leaves a job running never ends.
    trap 'kill $(jobs -p) 2> /dev/null' EXIT
    source ${backend} live/profile "$api"
    socat OPENSSL-LISTEN:$proxy,bind=127.0.0.1,fork,reuseaddr,cert=${tls}/proxy.pem,verify=0 \
      TCP:127.0.0.1:$api 2> /dev/null &

    mkdir -p live/discord
    cp ${tls}/ca.pem live/profile/
    brotli -dc < ${distro} | tar -x -C live/discord --strip-components=2 --wildcards 'files/*.app'
    cp ${loader}/lib/libphoenix.dylib ${harness}/bin/plugin-harness live/
    cp ${./live-macos/guest.sh} live/guest.sh
    cp -r ${plugins}/plugins live/plugins

    # nix/live-macos/guests.sh on the builder boots the guest, since no build may.
    ask=/Users/Shared/sunbird-live/asks/$$-$RANDOM
    mkdir -m 777 $ask
    trap 'touch $ask/done; kill $(jobs -p) 2> /dev/null; ${ssh} -O exit admin@$address 2> /dev/null || true' EXIT
    echo ${image} > $ask/image
    until [ -e $ask/address ]; do
      [ ! -e $ask/failed ] || { echo "Tart could not start the macOS guest" >&2; exit 1; }
      sleep 1
    done
    address=$(cat $ask/address)

    # The guest answers on its address before it takes the password.
    until ${ssh} admin@$address true > /dev/null 2>&1; do
      sleep 2
    done
    echo "guest $address is up"
    tar -C live -cf - . | ${ssh} admin@$address 'mkdir live && tar -xf - -C live'
    # The dialog sits at the middle of the image's 1024x768 screen, its password field unfocused.
    ${ssh} admin@$address 'sh live/guest.sh trust' &
    trust=$!
    screen=$(grep -o 'vnc://[^ ]*' $ask/screen)
    secret=''${screen#vnc://:}
    server=''${screen##*@}
    while kill -0 $trust 2> /dev/null; do
      sleep 3
      vncdo -s "''${server%:*}::''${server##*:}" -p "''${secret%%@*}" move 512 365 pause 1 click 1 pause 1 \
        type admin pause 1 key enter
    done
    wait $trust
    echo "guest trusts the test certificate"
    ${ssh} -R 8443:127.0.0.1:$proxy -R 8080:127.0.0.1:$api admin@$address 'sh live/guest.sh'
    touch $out
  ''
