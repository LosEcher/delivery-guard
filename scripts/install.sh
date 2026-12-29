#!/usr/bin/env sh
# Install delivery-guard binaries from the latest GitHub Release.
#
#   curl -fLsS https://raw.githubusercontent.com/LosEcher/delivery-guard/main/scripts/install.sh | sh
#
# Environment:
#   DESTDIR   install directory (default: $HOME/.local/bin)
#   VERSION   release tag without the leading "v" (default: latest)
#   TOOLS     space-separated subset (default: "sandbox-run fmtguard verify-gate unirun")
set -eu

REPO="LosEcher/delivery-guard"
DESTDIR="${DESTDIR:-$HOME/.local/bin}"
VERSION="${VERSION:-latest}"
TOOLS="${TOOLS:-sandbox-run fmtguard verify-gate unirun}"

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
    Linux)  os_name="linux" ;;
    Darwin) os_name="macos" ;;
    *) echo "install.sh: unsupported OS: $os (build from source instead)" >&2; exit 2 ;;
esac
case "$arch" in
    x86_64|amd64) arch_name="x86_64" ;;
    arm64|aarch64) arch_name="aarch64" ;;
    *) echo "install.sh: unsupported arch: $arch" >&2; exit 2 ;;
esac
platform="${os_name}-${arch_name}"
if [ "$os_name" = "linux" ]; then
    # Prefer the static musl build on musl-based distros (Alpine, ...).
    if ldd --version 2>&1 | grep -qi musl; then
        platform="${platform}-musl"
    fi
fi

if [ "$VERSION" = "latest" ]; then
    base="https://github.com/$REPO/releases/latest/download"
else
    base="https://github.com/$REPO/releases/download/v${VERSION#v}"
fi

mkdir -p "$DESTDIR"
for tool in $TOOLS; do
    asset="${tool}-${platform}"
    tmp="$DESTDIR/.${tool}.download"
    echo "fetching $asset …"
    curl -fLsS -o "$tmp" "$base/$asset"
    chmod +x "$tmp"
    mv -f "$tmp" "$DESTDIR/$tool"
    "$DESTDIR/$tool" --version >/dev/null 2>&1 || {
        echo "install.sh: $tool failed its --version smoke check" >&2
        rm -f "$DESTDIR/$tool"
        exit 2
    }
    echo "installed $DESTDIR/$tool"
done
