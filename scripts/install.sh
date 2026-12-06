#!/bin/sh
# Installs fvm.
#
#   curl -fsSL https://raw.githubusercontent.com/MeFax/fvm/main/scripts/install.sh | sh
#
# Environment:
#   FVM_VERSION      version to install, e.g. 0.1.0 (default: latest release)
#   FVM_INSTALL_DIR  directory for the binary (default: ~/.local/bin)
#   FVM_BINARY       install this local file instead of downloading
#   FVM_NO_SETUP=1   do not run `fvm setup` afterwards
#
# Everything runs inside main(), called on the last line, so a download cut
# short never executes half a script.

set -eu

REPO="MeFax/fvm"

say() {
    printf 'fvm-install: %s\n' "$1" >&2
}

die() {
    say "error: $1"
    exit 1
}

download() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q --https-only -O "$2" "$1"
    else
        die "curl or wget is required"
    fi
}

latest_version() {
    tmp_json="$1/latest.json"
    download "https://api.github.com/repos/$REPO/releases/latest" "$tmp_json" ||
        die "cannot find the latest release"
    sed -n 's/.*"tag_name": *"v\{0,1\}\([^"]*\)".*/\1/p' "$tmp_json" | head -n 1
}

main() {
    [ "$(uname -s)" = "Linux" ] ||
        die "this script installs fvm on Linux; on Windows 11, use install.ps1 (see the README)"
    case "$(uname -m)" in
        x86_64 | amd64) arch="x86_64" ;;
        *) die "unsupported architecture: $(uname -m)" ;;
    esac

    install_dir="${FVM_INSTALL_DIR:-$HOME/.local/bin}"
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT INT TERM

    if [ -n "${FVM_BINARY:-}" ]; then
        cp "$FVM_BINARY" "$tmp/fvm"
    else
        version="${FVM_VERSION:-$(latest_version "$tmp")}"
        version="${version#v}"
        [ -n "$version" ] || die "cannot tell which version to install"
        name="fvm-$version-$arch-linux"
        base="https://github.com/$REPO/releases/download/v$version"
        say "downloading fvm $version"
        download "$base/$name" "$tmp/$name" || die "download failed: $base/$name"
        download "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "download failed: SHA256SUMS"
        (cd "$tmp" && grep " $name\$" SHA256SUMS | sha256sum -c --quiet -) ||
            die "checksum mismatch for $name"
        mv "$tmp/$name" "$tmp/fvm"
    fi

    mkdir -p "$install_dir"
    install -m 0755 "$tmp/fvm" "$install_dir/fvm"
    say "installed $install_dir/fvm"
    case ":$PATH:" in
        *":$install_dir:"*) ;;
        *) say "add it to your PATH: export PATH=\"$install_dir:\$PATH\"" ;;
    esac
    # Other programs are called fvm too (Flutter Version Management, for
    # one). Whichever comes first on PATH answers to `fvm`.
    first="$(command -v fvm 2>/dev/null || true)"
    if [ -n "$first" ] && [ "$first" != "$install_dir/fvm" ]; then
        say "warning: another program called fvm comes first on your PATH: $first"
        say "  typing fvm runs that one, not this; remove it or put $install_dir first"
    fi

    if [ "${FVM_NO_SETUP:-0}" != "1" ]; then
        "$install_dir/fvm" setup
    fi
}

main "$@"
