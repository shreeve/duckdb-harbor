#!/usr/bin/env bash
#
# Install DuckTable with one command (macOS 12.0 or later, Apple silicon):
#
#   curl -fsSL https://raw.githubusercontent.com/shreeve/duckdb-harbor/main/ducktable/install.sh | bash
#
# Installs the newest release, which then updates itself. Run it again to repair an install, or
# remove the app, keeping its data, with:
#
#   curl -fsSL https://raw.githubusercontent.com/shreeve/duckdb-harbor/main/ducktable/install.sh | bash -s -- --uninstall
#
# Nothing is installed unless the app is signed with Steve Shreeve's Developer ID (team
# SD6N7Z8P9P) and Gatekeeper accepts it as notarized by Apple.
#
# The app lands in /Applications, or in ~/Applications where that is not writable. DEST names
# another folder (... | DEST=dir bash). DMG_URL installs another disk image, for tests; it must
# pass the same checks.
#
# Shared by all the apps: https://github.com/shreeve/homebrew-tap/tree/main/release. Change it
# there, not here.

set -euo pipefail

name='DuckTable'
off='' red='' green='' dim=''
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    off=$'\033[0m' red=$'\033[0;31m' green=$'\033[1;32m' dim=$'\033[0;2m'
fi
info() { printf '%s%s%s\n' "$dim" "$*" "$off"; }
fail() { printf '%serror%s: %s\n' "$red" "$off" "$*" >&2; exit 1; }
tildify() { case "$1" in "$HOME"/*) printf '~%s' "${1#"$HOME"}" ;; *) printf '%s' "$1" ;; esac; }

# Replacing or removing an app while it runs can crash it or lose work.
not_running() {
    ! pgrep -f "^$1/Contents/" >/dev/null 2>&1 || fail "$name is open; quit it and run this again. Nothing was changed"
}

uninstall() {
    local app removed=false
    if [ -n "${DEST:-}" ]; then set -- "$DEST"; else set -- /Applications "$HOME/Applications"; fi
    for folder in "$@"; do
        app="$folder/$name.app"
        [ -d "$app" ] || continue
        not_running "$app"
        rm -rf "$app" || fail "cannot remove $(tildify "$app")"
        printf '%s%s was removed from %s%s\n' "$green" "$name" "$(tildify "$folder")" "$off"
        removed=true
    done
    $removed || fail "$name is not installed"
    info "Kept: your settings and your databases"
}

mount='' tmp='' staged=''
clean() {
    [ -z "$mount" ] || hdiutil detach -quiet -force "$mount" 2>/dev/null || true
    [ -z "$tmp" ] || rm -rf "$tmp"
    [ -z "$staged" ] || rm -rf "$staged"
}

main() {
    case "${1:-}" in
        '') ;;
        --uninstall) uninstall; return ;;
        *) fail "unknown option $1" ;;
    esac

    [ "$(uname -s)" = Darwin ] || fail "$name is a Mac app"
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] || fail "$name needs a Mac with Apple silicon"
    local have
    have=$(sw_vers -productVersion)
    [ "$(printf '%s\n' '12.0' "$have" | sort -V | head -1)" = '12.0' ] || [ "$have.0" = '12.0' ] \
        || fail "$name needs macOS 12.0 or later; this Mac has $have"

    local dest="${DEST:-/Applications}"
    [ -n "${DEST:-}" ] || [ -w "$dest" ] || dest="$HOME/Applications"
    mkdir -p "$dest"
    [ -w "$dest" ] || fail "$(tildify "$dest") is not writable"
    dest=$(cd "$dest" && pwd)
    local installed="$dest/$name.app" aside="$dest/.$name.app.outgoing"
    not_running "$installed"

    trap clean EXIT
    tmp=$(mktemp -d)
    info "Downloading $name"
    curl -fSL --proto-redir =https --retry 3 --retry-delay 1 --progress-bar "${DMG_URL:-https://github.com/shreeve/duckdb-harbor/releases/download/ducktable-updates/DuckTable.dmg}" -o "$tmp/$name.dmg"
    mkdir "$tmp/image"
    hdiutil attach -quiet -nobrowse -readonly -noautoopen -mountpoint "$tmp/image" "$tmp/$name.dmg" \
        || fail "the download is not a disk image; nothing was changed"
    mount="$tmp/image"
    [ -d "$mount/$name.app" ] || fail "the download holds no $name.app; nothing was changed"

    # Copy beside the destination, so the swap below is two renames within one folder.
    staged="$dest/.$name.app.incoming"
    rm -rf "$staged"
    ditto "$mount/$name.app" "$staged"

    # A valid signature is not enough, since anyone can sign an app. It must come from a Developer
    # ID Application certificate (the two Apple extensions that mark one) of this team, and
    # Gatekeeper must accept the app as notarized.
    codesign --verify --deep --strict -R='anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "SD6N7Z8P9P"' "$staged" 2>/dev/null \
        || fail "the downloaded $name is not signed with its Developer ID; nothing was changed"
    local assessment
    assessment=$(spctl --assess --type execute -vv "$staged" 2>&1) \
        && grep -qx 'source=Notarized Developer ID' <<<"$assessment" \
        || fail "Gatekeeper does not accept the downloaded $name; nothing was changed"

    # A swap that died between its two renames left the only copy set aside. It goes back first.
    if [ -e "$aside" ]; then
        [ -e "$installed" ] || mv "$aside" "$installed"
        rm -rf "$aside"
    fi
    if [ -e "$installed" ]; then
        mv "$installed" "$aside" || fail "cannot replace $(tildify "$installed")"
        if ! mv "$staged" "$installed"; then
            mv "$aside" "$installed"
            fail "cannot move $name into $(tildify "$dest"); the installed copy is untouched"
        fi
        rm -rf "$aside"
    else
        mv "$staged" "$installed"
    fi

    # Finder and Spotlight learn of the app at once. It runs the same without this.
    /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$installed" >/dev/null 2>&1 || true
    printf '%s%s %s was installed in %s%s\n' "$green" "$name" \
        "$(plutil -extract CFBundleShortVersionString raw "$installed/Contents/Info.plist")" "$(tildify "$dest")" "$off"
    info "Open it with: open -a $name"
}

main "$@"
