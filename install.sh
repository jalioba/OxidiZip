#!/bin/sh
# Install or update OxidiZip in ~/.local (no sudo).
#   curl -fsSL https://raw.githubusercontent.com/jalioba/OxidiZip/main/install.sh | sh
#   ... | sh -s -- --uninstall
set -eu

die() {
    echo "oxidizip: $*" >&2
    exit 1
}

# Всё внутри функции, вызываемой последней строкой: оборванная загрузка ничего не выполнит.
main() {
    base=${OXIDIZIP_BASE_URL:-https://github.com/jalioba/OxidiZip/releases/latest/download}
    prefix=${PREFIX:-$HOME/.local}
    bin=$prefix/bin/oxidizip
    desktop=$prefix/share/applications/io.github.oxidizip.desktop
    name=oxidizip-x86_64-linux.tar.gz

    if [ "${1:-}" = "--uninstall" ]; then
        rm -f "$bin" "$desktop"
        echo "OxidiZip removed from $prefix"
        return
    fi
    [ -z "${1:-}" ] || die "unknown option: $1"

    [ "$(uname -s)" = Linux ] || die "only Linux is supported"
    [ "$(uname -m)" = x86_64 ] || die "only x86_64 builds are published; build from source"
    # Копия в ~/.local/bin заслонила бы пакет, и обновления pacman «не работали» бы.
    if command -v pacman >/dev/null 2>&1 && pacman -Qq oxidizip >/dev/null 2>&1; then
        die "already installed by pacman; update it with: sudo pacman -Syu"
    fi
    for tool in curl tar sha256sum; do
        command -v "$tool" >/dev/null 2>&1 || die "please install $tool first"
    done

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' INT TERM

    echo "Downloading OxidiZip..."
    curl -fsSL "$base/$name" -o "$tmp/$name" || die "download failed"
    curl -fsSL "$base/$name.sha256" -o "$tmp/$name.sha256" || die "checksum download failed"
    (cd "$tmp" && sha256sum -c "$name.sha256" >/dev/null) || die "checksum mismatch, nothing installed"
    mkdir "$tmp/unpacked"
    tar -xzf "$tmp/$name" -C "$tmp/unpacked"

    mkdir -p "$prefix/bin" "$prefix/share/applications"
    # Сначала рядом, потом переименование: работающую копию нельзя переписывать на месте.
    cp "$tmp/unpacked/oxidizip" "$bin.new"
    chmod 755 "$bin.new"
    mv -f "$bin.new" "$bin"
    # Абсолютный путь: у меню приложений ~/.local/bin может не быть в PATH.
    exec_path=$(printf '%s' "$bin" | sed 's/[\\&|]/\\&/g')
    sed "s|^Exec=oxidizip |Exec=\"$exec_path\" |" "$tmp/unpacked/io.github.oxidizip.desktop" >"$desktop"

    echo "Installed $bin"
    check_dependencies
    check_7zip_version
    case ":$PATH:" in
        *":$prefix/bin:"*) ;;
        *) echo "Note: $prefix/bin is not in your PATH." ;;
    esac
}

check_dependencies() {
    missing=""
    command -v 7z >/dev/null 2>&1 || missing="$missing 7z"
    command -v bsdtar >/dev/null 2>&1 || missing="$missing bsdtar"
    if ldd "$bin" 2>&1 | grep -q 'not found'; then
        missing="$missing GTK-4.12+/glibc-2.39+"
    fi
    [ -n "$missing" ] || return 0
    echo "Missing:$missing"
    echo "  Debian/Ubuntu: sudo apt install libgtk-4-1 7zip libarchive-tools (RAR: 7zip-rar)"
    echo "  Fedora:        sudo dnf install gtk4 7zip bsdtar"
    echo "  Arch:          sudo pacman -S gtk4 7zip libarchive"
}

# Уязвимости с символическими ссылками (CVE-2025-11001, CVE-2025-55188) исправлены в 25.01.
# Часть из них внутри самого 7z, и OxidiZip не может их перекрыть.
check_7zip_version() {
    command -v 7z >/dev/null 2>&1 || return 0
    version=$(7z i 2>/dev/null | sed -n 's/^7-Zip[^0-9]*\([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p' | head -n 1)
    [ -n "$version" ] || return 0
    if [ "$(printf '%s\n25.01\n' "$version" | sort -V | head -n 1)" != 25.01 ]; then
        echo "Warning: 7-Zip $version is older than 25.01, which fixed symlink vulnerabilities in extraction."
        echo "  Unless your distribution backported the fixes, do not extract untrusted archives."
    fi
}

main "$@"
