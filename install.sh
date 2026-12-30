#!/bin/sh
# Installs the newest Kodama release for this user, without root:
#   curl -fsSL https://raw.githubusercontent.com/k0sti/kodama/main/install.sh | sh
# KODAMA_BIN is the folder it goes to. The last line runs everything, so a download cut short does nothing.
set -eu

install() {
    from=${KODAMA_DOWNLOAD:-https://github.com/k0sti/kodama/releases/latest/download}
    to=${KODAMA_BIN:-$HOME/.local/bin}
    case $(uname -s) in
    Linux) system=linux ;;
    Darwin) system=mac ;;
    *) echo "Kodama has no program for $(uname -s). On Windows, use it inside WSL." >&2; exit 1 ;;
    esac
    case $(uname -m) in
    x86_64 | amd64) cpu=x86_64 ;;
    aarch64 | arm64) cpu=arm64 ;;
    *) echo "Kodama has no program for $(uname -m) processors." >&2; exit 1 ;;
    esac
    name=kodama-$system-$cpu
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    echo "Downloading $name..."
    if ! curl -fsSL "$from/$name" -o "$tmp/$name" || ! curl -fsSL "$from/SHA256SUMS" -o "$tmp/sums"; then
        echo "The download failed. Is there a release for $system $cpu? See https://github.com/k0sti/kodama/releases" >&2
        exit 1
    fi
    grep "  $name\$" "$tmp/sums" > "$tmp/sum" || { echo "SHA256SUMS doesn't name $name." >&2; exit 1; }
    if command -v sha256sum > /dev/null; then sum="sha256sum"; else sum="shasum -a 256"; fi
    (cd "$tmp" && $sum -c sum > /dev/null) || { echo "The download is damaged; nothing was installed." >&2; exit 1; }
    chmod +x "$tmp/$name"
    version=$("$tmp/$name" --version)
    mkdir -p "$to"
    mv "$tmp/$name" "$to/kodama"
    echo "Installed $version in $to."
    case ":$PATH:" in
    *":$to:"*) ;;
    *) echo "Your shell doesn't look there yet. Add this line to ~/.profile or ~/.zshrc and open a new terminal:"
       echo "  export PATH=\"$to:\$PATH\"" ;;
    esac
    echo "Next: https://github.com/k0sti/kodama/blob/main/TRY.md"
}

install
