#!/bin/bash
# Runs checks in a small VM on the owner's second Linux machine, as Worker in
# HARNESS.md says. `xtask` sends this script over SSH each time, as
# `bash -c <script> vm <arguments>`, so nothing is installed there:
#
#     vm check <token> <setup> <seconds> <command>
#     vm build <token> <setup> <seconds> <command>
#
# `check` runs <command>, a line for the guest's shell, on an overlay of the
# warm disk that the setup script with the blob id <setup> set up. `build` runs
# it on a fresh disk, which becomes the warm one if the command exits 0. Both
# say what happens on stderr, on lines that start with <token>:
#
#     refused <why>       nothing was started, or the owner stopped it
#     started             the VM is up, and the command starts
#     ended <status>      the command ended, which the guest says
#     used <bytes> <us>   the most memory, and the CPU time, that the VM took
#     warm                the disk that `build` made is the warm one
#
# The owner turns this off, which also stops a running check, and on again:
#
#     ~/agent-plus-checks/checks off
#     ~/agent-plus-checks/checks on
#
# Everything is in that one directory. To remove it all, turn checks off, and
# delete the directory.
set -euo pipefail

dir="$HOME/agent-plus-checks"
# One unit has the name, so one VM runs at a time.
unit=agent-plus-check.scope

# The VM's size, and the most that it takes with QEMU and pasta.
cpus=6
memory=8G
memory_limit=9G
# No VM starts with less memory available, or less disk free, in GiB.
memory_needed=10
disk_needed=100
# The most that the VM's disk holds. The directory has at most two such disks,
# the warm one and an overlay or the one being built, and the image.
disk_size=48G
# The disk weight does nothing without an I/O scheduler, as is usual on NVMe,
# so a limit keeps the disk free for the desktop.
disk_bandwidth=400M
disk_operations=20000

# Ubuntu 24.04's cloud image. Its hash is from the release's SHA256SUMS.
image_url=https://cloud-images.ubuntu.com/releases/noble/release-20261213/ubuntu-24.04-server-cloudimg-amd64.img
image_hash=ce8aacfc51dca2628edf87901336f21d0443bb9961d8523e727f33d76c2c77e2
# pasta connects a network namespace to the internet without root. This is
# Arch's package, whose archive keeps every version.
pasta_url=https://archive.archlinux.org/packages/p/passt/passt-2026_12_04.a39d958-1-x86_64.pkg.tar.zst
pasta_hash=0a0a548e66301440ab3ae78f14412607f074f66ce6a61aeccd1b217e34f05ec6

# The networks that no check reaches: this machine, and every private,
# shared, link-local, multicast, and reserved range. The networks and the
# addresses that this machine and its router have are added when a VM starts.
closed="0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 169.254.0.0/16 172.16.0.0/12
  192.0.0.0/24 192.168.0.0/16 198.18.0.0/15 224.0.0.0/4 240.0.0.0/4"

# The VM's own network. QEMU's default is the one that `ap` gives its guests,
# so a guest in the VM couldn't reach the VM's address.
subnet=192.168.76.0/24

say() { printf '%s %s\n' "$token" "$*" >&2; }
refuse() {
  say "refused $*"
  exit 0
}

# Downloads $1, whose SHA-256 is $2, to $3, unless it is there.
download() {
  if [ -e "$3" ]; then return; fi
  curl --proto '=https' --fail --silent --show-error --location --retry 3 \
    --connect-timeout 10 --speed-limit 1000 --speed-time 30 \
    --output "$3.part" "$1"
  echo "$2  $3.part" | sha256sum --check --quiet
  mv "$3.part" "$3"
}

# Deletes what a build that ended early left.
clear_build() { rm -rf "$dir/build.qcow2" "$dir/seed" "$dir"/*.part; }

# Refuses, or starts the VM in a scope that the desktop goes before.
start() {
  token=$2
  local setup=$3 seconds=$4 needs available
  [ ! -e "$dir/off" ] || refuse "checks are turned off there"
  for needs in qemu-system-x86_64 qemu-img curl zstd ssh ip; do
    command -v "$needs" >/dev/null || refuse "there is no \`$needs\` there"
  done
  [ -w /dev/kvm ] || refuse "KVM isn't open to the user there"
  # Without the controller, systemd takes the disk limits and does nothing.
  [[ "$(systemctl show --property=DelegateControllers \
    "user@$(id -u).service") " =~ [=\ ]io\  ]] ||
    refuse "systemd doesn't let a user limit the use of the disk there"
  if systemctl --user --quiet is-active "$unit"; then
    refuse "another check runs there"
  fi
  if [ "$1" = check ] && [ ! -e "$dir/warm-$setup.qcow2" ]; then
    refuse "no warm disk there was set up with HEAD's setup script"
  fi
  available=$(free --gibi | awk '$1 == "Mem:" { print $7 }')
  [ "$available" -ge "$memory_needed" ] ||
    refuse "only $available GiB of memory is available there"
  available=$(df --block-size=1G --output=avail "$HOME" | tail -n 1)
  [ "$available" -ge "$disk_needed" ] ||
    refuse "only $((available)) GiB of disk is free there"
  if [ ! -d "$dir" ]; then
    # A subvolume stays out of snapshots of the home directory, which would
    # keep each deleted overlay. Without copy-on-write, btrfs doesn't
    # compress what a VM writes, which takes CPU time outside the scope.
    btrfs subvolume create "$dir" >/dev/null 2>&1 || mkdir "$dir"
    chattr +C "$dir" 2>/dev/null || true
  fi
  # Under the user manager itself, the scope competes with the slices that
  # hold the desktop, and not only with one of them.
  exec systemd-run --user --scope --quiet --collect --unit="$unit" \
    --description="A check of Agent+ in a VM" \
    --slice=-.slice --nice=19 --expand-environment=no \
    -p CPUWeight=idle -p IOWeight=1 \
    -p MemoryMax="$memory_limit" -p MemorySwapMax=0 \
    -p "IOReadBandwidthMax=$HOME $disk_bandwidth" \
    -p "IOWriteBandwidthMax=$HOME $disk_bandwidth" \
    -p "IOReadIOPSMax=$HOME $disk_operations" \
    -p "IOWriteIOPSMax=$HOME $disk_operations" \
    -p RuntimeMaxSec="$seconds" -p TimeoutStopSec=5 \
    -- choom --adjust 1000 -- bash -c "$BASH_EXECUTION_STRING" vm in-scope "$@"
}

# In the scope, readies the files, then goes on in a network namespace where
# each closed network is unreachable. QEMU connects from there for the guest,
# so nothing in the guest can get around it.
in_scope() {
  token=$2
  local setup=$3 pasta=pasta-$pasta_hash network router old
  cd "$dir"
  # In case it was turned off as this started.
  [ ! -e off ] || refuse "checks are turned off there"
  clear_build
  # What was pinned before.
  for old in image-* pasta-*; do
    [[ $old = *"$image_hash"* || $old = *"$pasta_hash"* ]] || rm -rf "$old"
  done
  printf '%s\n' "$BASH_EXECUTION_STRING" >checks.part
  chmod +x checks.part
  mv checks.part checks
  # The router can serve its own pages at its address on the internet too.
  router=$(curl --silent --show-error --max-time 10 \
    https://1.1.1.1/cdn-cgi/trace | sed -n 's/^ip=//p') && [ -n "$router" ] ||
    refuse "the internet can't be reached there"
  closed="$closed $router"
  if [ ! -e "$pasta" ]; then
    download "$pasta_url" "$pasta_hash" passt.tar.zst
    # passt is pasta under another name, and runs the build for AVX2 that is
    # beside it, where it can.
    mkdir "$pasta.part"
    tar --extract --zstd --file passt.tar.zst --directory "$pasta.part" \
      --strip-components=2 usr/bin/passt.avx2 usr/bin/passt
    mv "$pasta.part/passt" "$pasta.part/pasta"
    mv "$pasta.part/passt.avx2" "$pasta.part/pasta.avx2"
    mv "$pasta.part" "$pasta"
    rm passt.tar.zst
  fi
  [ -e key ] || ssh-keygen -q -t ed25519 -N '' -C agent-plus-check -f key
  if [ "$1" = build ]; then
    download "$image_url" "$image_hash" "image-$image_hash.img"
    cp --reflink=auto "image-$image_hash.img" build.qcow2
    qemu-img resize --quiet build.qcow2 "$disk_size"
    seed
  fi
  # A VPN can route the whole internet as two halves, which stay open.
  for network in $(ip -4 route show |
    awk '$1 ~ /^[0-9]/ && $1 !~ /\/1$/ { print $1 }') \
    $(ip -4 -oneline address show | awk '{ sub("/.*", "", $4); print $4 }'); do
    closed="$closed $network"
  done
  # The namespace has an address that no network uses, and no port of this
  # machine, or of the namespace, is open to the other.
  exec "$pasta/pasta" --quiet --ipv4-only --config-net --ns-ifname eth0 \
    --address 192.0.2.2 --netmask 30 --gateway 192.0.2.1 --no-map-gw \
    --tcp-ports none --udp-ports none --tcp-ns none --udp-ns none \
    -- bash -c "$BASH_EXECUTION_STRING" vm in-network "$closed" "$@"
}

# Writes what cloud-init reads as the image first boots: the user, whose only
# secret is a key that opens nothing else, and a name server on the internet,
# because this machine's own can be on its network.
seed() {
  mkdir seed
  echo 'instance-id: agent-plus-check' >seed/meta-data
  cat >seed/network-config <<'END'
version: 2
ethernets:
  net:
    match: {name: "en*"}
    dhcp4: true
    dhcp4-overrides: {use-dns: false}
    nameservers: {addresses: [1.1.1.1, 9.9.9.9]}
END
  cat >seed/user-data <<END
#cloud-config
users:
  - name: user
    shell: /bin/bash
    sudo: ALL=(ALL) NOPASSWD:ALL
    ssh_authorized_keys: ["$(cat key.pub)"]
runcmd:
  - systemctl disable --now apt-daily.timer apt-daily-upgrade.timer unattended-upgrades
  - systemctl disable --now snapd.socket snapd.service snapd.seeded.service
  - touch /etc/cloud/cloud-init.disabled
END
}

# Runs a command in the guest, with none of the owner's SSH settings or keys.
guest() {
  ssh -F none -a -x -T -i key -p 2222 -o IdentitiesOnly=yes \
    -o IdentityAgent=none -o BatchMode=yes -o LogLevel=ERROR \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o ConnectTimeout=5 -o ServerAliveInterval=20 -o ServerAliveCountMax=9 \
    user@127.0.0.1 "$@" </dev/null
}

# In the namespace, runs the VM, and the command in it, until the command or
# the connection from `xtask` ends.
in_network() {
  local closed=$1 mode=$2
  token=$3
  local setup=$4 command=$6 network disk cgroup old status=0
  # Once the connection is lost, a write to it fails, and doesn't signal this
  # shell. The shell reports each job that the trap below kills, so a second
  # SIGPIPE could end it before it deletes the build's disk.
  trap '' PIPE
  for network in $closed; do
    ip route replace unreachable "$network"
  done
  cd "$dir"
  if [ "$mode" = build ]; then
    disk=(-drive "file=build.qcow2,format=qcow2,if=none,id=disk,discard=unmap"
      -device "virtio-blk-pci,drive=disk,bootindex=0"
      -blockdev "driver=vvfat,node-name=seed,dir=seed,label=cidata,read-only=on"
      -device "virtio-blk-pci,drive=seed")
  else
    # QEMU makes the overlay in TMPDIR, and deletes its name as it opens it,
    # so the overlay goes with QEMU, however that ends.
    disk=(-drive "file=warm-$setup.qcow2,format=qcow2,if=virtio,discard=unmap,snapshot=on")
  fi
  # Each job gets a process group, which ends with this shell. pasta's
  # namespace ends with it too, and the scope with that.
  set -m
  exec 3<&0
  TMPDIR=$dir qemu-system-x86_64 -nodefaults -no-user-config -display none \
    -machine q35,accel=kvm -cpu host -smp "$cpus" -m "$memory" "${disk[@]}" \
    -netdev "user,id=net,ipv6=off,net=$subnet,hostfwd=tcp:127.0.0.1:2222-:22" \
    -device virtio-net-pci,netdev=net -device virtio-rng-pci \
    -sandbox on,obsolete=deny,elevateprivileges=deny,spawn=deny \
    </dev/null 3<&- >&2 &
  qemu=$!
  # `xtask` sends a line every 10 seconds. None comes once it has ended, or
  # once the connection is lost.
  { while read -r -t 60 _ <&3; do :; done; exit 1; } &
  alive=$!
  work "$mode" "$command" "$qemu" 3<&- &
  work=$!
  # A build's disk goes too, unless it has become the warm one. The jobs' ids
  # aren't local, because bash drops this function's variables before it runs
  # the trap for a command that failed.
  trap 'kill -KILL -- "-$qemu" "-$alive" "-$work" 2>/dev/null || true
    clear_build
    [ ! -e off ] || say "refused checks were turned off there"' EXIT
  wait -n "$alive" "$work" || status=$?
  cgroup=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
  say "used $(cat "$cgroup/memory.peak") $(awk '$1 == "usage_usec" { print $2 }' "$cgroup/cpu.stat")"
  if [ "$mode" = build ] && [ "$status" = 0 ]; then
    wait "$qemu"
    mv build.qcow2 "warm-$setup.qcow2"
    for old in warm-*.qcow2; do
      [ "$old" = "warm-$setup.qcow2" ] || rm "$old"
    done
    say warm
  fi
  exit "$status"
}

# Waits for the guest to start, and runs the command $2 there. Once a build's
# has passed, shuts the guest down, so that its disk is whole.
work() {
  until guest true 2>/dev/null; do
    kill -0 "$3" 2>/dev/null || exit 1
    sleep 1
  done
  if [ "$1" = build ]; then
    guest "cloud-init status --wait" >&2 || true
  fi
  say started
  guest "($2); s=\$?; printf '%s ended %s\\n' $token \$s >&2; exit \$s"
  if [ "$1" = build ]; then
    guest "sudo systemctl poweroff" || true
    while kill -0 "$3" 2>/dev/null; do sleep 1; done
  fi
}

case "${1-}" in
  check | build) start "$@" ;;
  in-scope) shift && in_scope "$@" ;;
  in-network) shift && in_network "$@" ;;
  off)
    touch "$dir/off"
    systemctl --user stop "$unit" 2>/dev/null || true
    clear_build
    echo "checks are off"
    ;;
  on)
    rm -f "$dir/off"
    echo "checks are on"
    ;;
  *)
    echo "usage: $0 off | on" >&2
    exit 2
    ;;
esac
