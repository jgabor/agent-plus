#!/bin/sh
# Readies a fresh boat.dev sandbox to run `cargo xtask gate` on a clone of this
# repository in ~/agent-plus, as Worker in HARNESS.md says. It runs from a
# file, as the sandbox's user, who can use sudo:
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
#
# The sandbox's image holds rustup, a C linker, libxkbcommon, and XWayland.
set -eu

# Ubuntu 24.04's git is 2.43, older than the one that the tests comparing with
# git agree with. This PPA has git's newest stable release. The gate also
# checks tracked shell scripts with shellcheck.
sudo add-apt-repository --yes ppa:git-core/ppa
sudo DEBIAN_FRONTEND=noninteractive \
  apt-get install --yes --no-install-recommends git shellcheck
sudo apt-get clean
sudo rm -rf /var/lib/apt/lists/*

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
