#!/bin/sh
# Installs the proxbox command-line client for the current user: the latest
# GitHub release (or PROXBOX_VERSION, for example v0.4.0), checked against its
# SHA-256, into PROXBOX_INSTALL_DIR (default ~/.local/bin).
#
#   curl -fsSL https://kierandrewett.github.io/proxbox/install.sh | sh
#
# Proxmox VE nodes install the Debian package from the APT repository
# instead; see the README.
set -eu

repo="kierandrewett/proxbox"
dest="${PROXBOX_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
    echo "proxbox install: $*" >&2
    exit 1
}

case "$(uname -s) $(uname -m)" in
    "Linux x86_64") target="x86_64-linux-gnu" ;;
    *) fail "no prebuilt client for $(uname -s) $(uname -m); build it from source (see the README)" ;;
esac
for tool in curl tar sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || fail "$tool is missing"
done

tag="${PROXBOX_VERSION:-}"
if [ -z "$tag" ]; then
    # The releases/latest page redirects to .../tag/vX.Y.Z. Unlike the
    # GitHub API it has no hourly limit per address.
    tag="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest" \
        | sed -n 's#.*/tag/\(v[^/]*\)$#\1#p')"
    [ -n "$tag" ] || fail "cannot find the latest release of $repo"
fi
version="${tag#v}"
name="proxbox-$version-$target"
base="https://github.com/$repo/releases/download/$tag"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT INT TERM
echo "Downloading proxbox $version for $target"
curl -fsSL "$base/$name.tar.gz" -o "$work/$name.tar.gz" || fail "cannot download $base/$name.tar.gz"
curl -fsSL "$base/$name.tar.gz.sha256" -o "$work/$name.tar.gz.sha256" || fail "cannot download the checksum"
(cd "$work" && sha256sum -c --quiet "$name.tar.gz.sha256") || fail "the download does not match its SHA-256"
tar -xzf "$work/$name.tar.gz" -C "$work"

mkdir -p "$dest"
install -m 755 "$work/$name/proxbox" "$dest/proxbox"
echo "Installed $("$dest/proxbox" --version) to $dest/proxbox"
case ":$PATH:" in
    *":$dest:"*) ;;
    *) echo "Add $dest to your PATH to run it as proxbox." ;;
esac
