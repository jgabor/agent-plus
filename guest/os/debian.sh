#!/bin/sh
# Runs in the container that build.sh starts, and writes the root file system
# of a tier to stdout as a tar. Its arguments are the tier, `minimal`,
# `standard`, `desktop`, or `compositor`, the snapshot timestamp, and the
# pinned SHA-256 of each suite's InRelease. The standard and desktop tiers
# need standard.sh beside this script. The compositor tier needs compositor.sh
# beside it, and what that script says.
set -eu

tier=$1
export snapshot="$2" releases="$3"
archive=http://snapshot.debian.org/archive
sources="deb $archive/debian/$snapshot trixie main
deb $archive/debian/$snapshot trixie-updates main
deb $archive/debian-security/$snapshot trixie-security main"

# Checks each InRelease that apt fetched into the root given as $1. Each one
# is signed, and lists the digests of its package indexes, which list the
# digests of their packages, and apt checks both.
cat > /check-releases <<'EOF'
#!/bin/sh
set -eu
echo "$releases" | while read -r sum name suite; do
  file=$1/var/lib/apt/lists/snapshot.debian.org_archive_${name}_${snapshot}
  if ! echo "$sum  ${file}_dists_${suite}_InRelease" | sha256sum -c --status
  then
    echo "build.sh: the $suite InRelease doesn't match its SHA-256" >&2
    exit 1
  fi
done
EOF
chmod +x /check-releases

# The tools that build the root come from the same snapshot.
rm -f /etc/apt/sources.list.d/*
echo "$sources" > /etc/apt/sources.list
apt-get -qq -o Acquire::Check-Valid-Until=false update >&2
/check-releases /
if [ "$tier" = compositor ]; then
  exec sh "$(dirname "$0")/compositor.sh"
fi
apt-get -qq -y --no-install-recommends install mmdebstrap > /dev/null

# The standard tier adds Debian's C toolchain, curl, and ripgrep. Node.js
# needs libatomic. standard.sh adds the toolchains Debian doesn't ship, and
# fetches them with curl, and vp runs Node.js here.
#
# The desktop tier adds Chromium, XWayland, libxkbcommon and its keymaps,
# and fonts to the standard tier. Liberation draws Latin, Greek, and Cyrillic
# with the widths of the fonts that pages ask for most, Noto CJK draws
# Chinese, Japanese, and Korean, and Noto Color Emoji draws emoji. Chromium's
# sandbox runs on user namespaces, so its setuid helper is left out. dconf,
# which keeps GTK's settings, depends on a session bus, and dbus-x11 is one
# that doesn't bring systemd, as apt's first choice would. fontconfig's install
# logs the font directories in the order this machine's filesystem lists them,
# so the log is left out, or another machine would build other bytes. Debian's
# `chromium` sources each file in /etc/chromium.d, and `ap` there has Chromium
# draw on the desktop's Wayland display, where it would look for X11, and
# listen for DevTools on port 9222 of the loopback. The guest has no /dev/shm,
# so `ap` also has Chromium keep its shared memory in /tmp, which is in memory
# too. Debian's `dev-shm` there would ask findmnt, which the tier lacks, and
# add the same flag where /dev/shm has less than 3.8 GB, more than a desktop's
# machine has, so it is left out.
include=git,ca-certificates
set --
if [ "$tier" = standard ] || [ "$tier" = desktop ]; then
  apt-get -qq -y --no-install-recommends \
    install ca-certificates curl libatomic1 > /dev/null
  include=$include,curl,ripgrep,gcc,libc6-dev,make,pkgconf,libatomic1
  set -- --customize-hook="sh $(dirname "$0")/standard.sh \"\$1\""
fi
if [ "$tier" = desktop ]; then
  include=$include,chromium,xwayland,libxkbcommon0,xkb-data
  include=$include,fonts-liberation,fonts-noto-cjk,fonts-noto-color-emoji
  include=$include,dbus-x11
  # mmdebstrap evaluates each hook with the chroot directory as $1.
  # shellcheck disable=SC2016
  set -- "$@" --customize-hook='rm -f "$1/var/log/fontconfig.log"' \
    --customize-hook='rm "$1/etc/chromium.d/dev-shm"' \
    --customize-hook='echo "export CHROMIUM_FLAGS=\"\$CHROMIUM_FLAGS \
--ozone-platform=wayland --remote-debugging-port=9222 \
--disable-dev-shm-usage\"" > "$1/etc/chromium.d/ap"'
fi

# The essential packages hold a shell and coreutils. ca-certificates gives
# git and other programs the CA bundle that verifies HTTPS servers, because
# git's recommends, which would bring it, are left out. Documentation, manuals,
# and translations are left out, except for each package's copyright file.
# mmdebstrap copies the container's resolv.conf and hostname into the root,
# so the last hook replaces them.
# mmdebstrap evaluates each hook with the chroot directory as $1.
# shellcheck disable=SC2016
mmdebstrap --quiet --mode=root --variant=essential \
  --include="$include" \
  --aptopt='Acquire::Check-Valid-Until "false"' \
  --extract-hook='/check-releases "$1"' \
  --dpkgopt='path-exclude=/usr/share/doc/*' \
  --dpkgopt='path-include=/usr/share/doc/*/copyright' \
  --dpkgopt='path-exclude=/usr/share/man/*' \
  --dpkgopt='path-exclude=/usr/share/info/*' \
  --dpkgopt='path-exclude=/usr/share/locale/*' \
  "$@" \
  --customize-hook='rm -f "$1/etc/resolv.conf"' \
  --customize-hook='echo localhost > "$1/etc/hostname"' \
  trixie - "$sources"
