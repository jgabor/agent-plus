#!/bin/sh
# Readies a fresh boat.dev sandbox, or a VM on the second machine that vm.sh
# boots from Ubuntu 24.04's cloud image, to run `cargo xtask gate` on a clone
# of this repository in ~/agent-plus, as Worker in HARNESS.md says. It runs
# from a file, as the user there, who can use sudo:
#
#     boat new --no-env --file /tmp/setup.sh=harness/sandbox/setup.sh ...
#     boat ssh <sandbox> sh /tmp/setup.sh
#
# Not with `sh -s`, because a command here that reads its input would take the
# rest of the script.
#
# A stop keeps the disk but not /tmp, /var/tmp, or ~/.cache, and a fork boots
# that disk again, as a resume can. So nothing here goes in those three, and
# each setting is written where a boot reads it, as well as set now.
set -eu

# The gate's `shell` check needs ShellCheck. Ubuntu 24.04 has 0.9.0, and
# 26.04 has 0.11.0, whose rules fail scripts that pass on the Linux machine, so
# this is the release that the Linux machine has. It goes in /usr/bin, where
# Ubuntu's package would put it, because boat.dev's image has a `boat` in
# /usr/local/bin, and the tests of `--sandbox` leave each directory that has
# one out of `PATH`.
install_shellcheck() {
  shellcheck=0.12.0
  archive="$HOME/shellcheck.tar.gz"
  curl --proto '=https' --fail --silent --show-error --location --retry 3 \
    --output "$archive" \
    "https://github.com/koalaman/shellcheck/releases/download/v$shellcheck/shellcheck-v$shellcheck.linux.x86_64.tar.gz"
  echo "11b3672390576d2dc9d7172d52d51a90f917100b07e0f840a1a96bcc6bc9294e  $archive" |
    sha256sum --check --quiet
  sudo tar -xzf "$archive" -C /usr/bin --no-same-owner \
    --strip-components=1 "shellcheck-v$shellcheck/shellcheck"
  rm "$archive"
}

# The runner gate runs `setup.sh shellcheck` on a GitHub-hosted runner, which
# needs this release and nothing else from here.
if [ "${1-}" = shellcheck ]; then
  install_shellcheck
  exit
fi

# Ubuntu 24.04's git is 2.43, older than the one that the tests comparing with
# git agree with. This PPA has git's newest stable release. The tests of
# `ap apply` need strace. The gate needs the video tools: dav1d, ffmpeg with
# ffprobe, and mkvinfo. Ubuntu has them all. boat.dev's image already holds the
# rest: a C linker, libxkbcommon, and XWayland.
sudo add-apt-repository --yes ppa:git-core/ppa
sudo DEBIAN_FRONTEND=noninteractive \
  apt-get install --yes --no-install-recommends \
  git strace dav1d ffmpeg mkvtoolnix \
  gcc libc6-dev libxkbcommon-dev xwayland libegl1
sudo apt-get clean
sudo rm -rf /var/lib/apt/lists/*

install_shellcheck

# boat.dev's image holds rustup, and the cloud image doesn't. Ubuntu's own is
# too old to install what rust-toolchain.toml pins. Its programs are linked
# where a shell that reads no profile finds them.
if ! command -v rustup >/dev/null; then
  rustup=1.28.2
  init="$HOME/rustup-init"
  curl --proto '=https' --fail --silent --show-error --location --retry 3 \
    --output "$init" \
    "https://static.rust-lang.org/rustup/archive/$rustup/x86_64-unknown-linux-gnu/rustup-init"
  echo "20a06e644b0d9bd2fbdbfd52d42540bdde820ea7df86e92e533c073da0cdd43c  $init" |
    sha256sum --check --quiet
  chmod +x "$init"
  "$init" -y --no-modify-path --profile minimal --default-toolchain none
  rm "$init"
  sudo ln -s "$HOME"/.cargo/bin/* /usr/bin/
fi

# Opens KVM to the user, for the VMM.
echo 'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' |
  sudo tee /etc/udev/rules.d/99-agent-plus-kvm.rules >/dev/null
sudo udevadm control --reload-rules
sudo udevadm trigger --settle --name-match=kvm

# Ubuntu's AppArmor lets a plain process make a user namespace, but not write
# its id maps. The share owner test runs its server as another uid in one.
echo 'kernel.apparmor_restrict_unprivileged_userns = 0' |
  sudo tee /etc/sysctl.d/99-agent-plus.conf >/dev/null
sudo sysctl --quiet --load=/etc/sysctl.d/99-agent-plus.conf

# The gate's memory limits are scopes of the user's systemd manager. A login
# starts it, and lingering starts it at boot, before any login.
sudo loginctl enable-linger "$(id -un)"

# The repository is public, so the clone needs no credentials.
git clone https://github.com/jgabor/agent-plus.git "$HOME/agent-plus"
cd "$HOME/agent-plus"
# The toolchain, components, and targets that rust-toolchain.toml pins. rustup
# would update itself in ~/.cargo, where the image's rustup isn't, and fail.
rustup toolchain install --profile minimal --no-self-update
