#!/usr/bin/env bash
# Extract target libraries without installing foreign packages on the runner.
set -euo pipefail
arch=${1:?expected armhf or s390x}
case "$arch" in
    armhf|s390x) ;;
    *) echo "Unsupported architecture: $arch" >&2; exit 1 ;;
esac
root=${2:?expected a new sysroot directory}
mkdir "$root"
root=$(realpath "$root")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

# Use an isolated APT state so host libraries cannot satisfy target dependencies.
mkdir -p lists/partial archives/partial
touch status
for suite in noble noble-updates noble-security; do
    echo "deb [arch=$arch signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] https://ports.ubuntu.com/ubuntu-ports $suite main"
done >sources.list
apt=(
    apt-get -o Acquire::Retries=3 -o APT::Architecture="$arch"
    -o Dir::Etc::sourcelist="$work/sources.list" -o Dir::Etc::sourceparts=-
    -o Dir::State::lists="$work/lists" -o Dir::State::status="$work/status"
    -o Dir::Cache::archives="$work/archives"
)
"${apt[@]}" update
"${apt[@]}" --download-only --no-install-recommends -y install libsystemd-dev libgcc-s1
for package in archives/*.deb; do
    dpkg-deb -x "$package" "$root"
done
# Ubuntu's merged /usr normally supplies this link through the base image.
if [[ ! -e "$root/lib" ]]; then
    ln -s usr/lib "$root/lib"
fi
