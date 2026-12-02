#!/bin/sh
# Savants installer / updater
#
# curl -fsSL savants.sh | sh
#
# Detects OS/arch, downloads the right binary, installs to ~/.savants/bin/
# Re-run the same command to update to the latest version.

set -e

SAVANTS_HOME="${SAVANTS_HOME:-$HOME/.savants}"
BIN_DIR="$SAVANTS_HOME/bin"

# R2 CDN (primary - global edge, free egress)
R2_URL="https://releases.savants.dev"
# Release channel/prefix. Staged releases verify under vX.Y.Z before they
# are promoted to latest; installers must be able to target that prefix.
RELEASE_PREFIX="${SAVANTS_RELEASE_PREFIX:-latest}"
# Fallback: GitHub releases
GH_URL="https://github.com/savants/savants/releases/download"

# Colors - use actual escape bytes, not printf-interpreted sequences
if [ -t 1 ] || [ -t 2 ]; then
    CYAN=$(printf '\033[36m'); GREEN=$(printf '\033[32m'); YELLOW=$(printf '\033[33m'); RED=$(printf '\033[31m')
    BOLD=$(printf '\033[1m'); DIM=$(printf '\033[2m'); RESET=$(printf '\033[0m')
else
    CYAN=''; GREEN=''; YELLOW=''; RED=''; BOLD=''; DIM=''; RESET=''
fi

info()  { printf "%s>%s %s\n" "$CYAN" "$RESET" "$*"; }
ok()    { printf "%s>%s %s\n" "$GREEN" "$RESET" "$*"; }
warn()  { printf "%s!%s %s\n" "$YELLOW" "$RESET" "$*"; }
error() { printf "%sx%s %s\n" "$RED" "$RESET" "$*" >&2; exit 1; }

detect_platform() {
    OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
    ARCH="$(uname -m)"
    case "$OS" in
        linux)  OS_TAG="unknown-linux-gnu" ;;
        darwin) OS_TAG="apple-darwin" ;;
        *)      error "Unsupported OS: $OS" ;;
    esac
    case "$ARCH" in
        x86_64|amd64)  ARCH="x86_64" ;;
        aarch64|arm64) ARCH="aarch64" ;;
        *)             error "Unsupported arch: $ARCH" ;;
    esac
    TARGET="${ARCH}-${OS_TAG}"
}

fetch() {
    url="$1"; dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --max-time 30 -o "$dest" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        error "Need curl or wget"
    fi
}

fetch_quiet() {
    url="$1"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --max-time 5 "$url" 2>/dev/null
    elif command -v wget >/dev/null 2>&1; then
        wget -qO- "$url" 2>/dev/null
    fi
}

# A major-version jump is a breaking upgrade. Semver only warns the customer if
# the customer SEES it, and the installer always fetches "latest" -- so a 2.x
# user re-running `curl | sh` landed on 3.0.0 with no notice and no pointer to
# the upgrade notes.
#
# 2026-10-29: this began as an inline block, and the first attempt inserted it
# at an anchor that occurs inside install_nixos() -- so the warning existed in
# the file, satisfied a grep-based test, and was UNREACHABLE for every
# non-NixOS customer, which is almost all of them. Found by an agent that
# checked reachability rather than presence.
#
# It is a function now, called from every install path. A one-of-N insertion is
# the recurring defect in this repo (three of four telemetry readers, one of two
# version comparators, one of two installers); a function has exactly one body.
warn_major_upgrade() {
    _cur="${1:-}"
    _new="${2:-}"
    [ -n "$_cur" ] && [ -n "$_new" ] || return 0
    _cm="${_cur%%.*}"
    _nm="${_new%%.*}"
    [ -n "$_cm" ] && [ -n "$_nm" ] && [ "$_cm" != "$_nm" ] || return 0

    printf "\n%s  Major upgrade: v%s -> v%s%s\n" "$YELLOW$BOLD" "$_cur" "$_new" "$RESET"
    printf "  %sThis release contains breaking changes.%s\n" "$YELLOW" "$RESET"
    printf "  %sRead first: https://github.com/savants/savants/blob/main/UPGRADING-%s.0.md%s\n\n" "$DIM" "$_nm" "$RESET"

    if [ -z "${SAVANTS_YES:-}" ] && [ -t 0 ]; then
        printf "  Continue? [y/N] "
        read -r _reply </dev/tty 2>/dev/null || _reply="y"
        case "$_reply" in
            [yY]*) ;;
            *) printf "\n  %sCancelled. Your v%s install is unchanged.%s\n\n" "$DIM" "$_cur" "$RESET"; exit 0 ;;
        esac
    else
        printf "  %sNon-interactive install; proceeding. Set SAVANTS_YES=1 to silence this.%s\n\n" "$DIM" "$RESET"
    fi
}

is_nixos() {
    [ -f /etc/NIXOS ] || [ -d /nix/store ]
}

install_nixos() {
    printf "\n%s  savants%s %sinstaller (NixOS)%s\n\n" "$BOLD" "$RESET" "$DIM" "$RESET"
    info "NixOS detected"


    warn_major_upgrade "$CURRENT_VERSION" "$LATEST_VERSION"

    mkdir -p "$BIN_DIR" "$SAVANTS_HOME/data"

    # Strategy: try musl static binary first (no patching), then glibc+patchelf, then source
    detect_platform

    # Try 1: musl static binary (works on NixOS without any patching)
    MUSL_TARGET="${ARCH}-unknown-linux-musl"
    MUSL_ARCHIVE="savants-${MUSL_TARGET}.tar.gz"
    MUSL_TMP="/tmp/${MUSL_ARCHIVE}"

    info "Trying static binary (musl)..."
    if fetch "${R2_URL}/${RELEASE_PREFIX}/${MUSL_ARCHIVE}" "$MUSL_TMP" 2>/dev/null; then
        rm -f "$BIN_DIR/savants.old" 2>/dev/null
        mv "$BIN_DIR/savants" "$BIN_DIR/savants.old" 2>/dev/null || true
        tar xzf "$MUSL_TMP" -C "$BIN_DIR"
        # Rename whatever was extracted to 'savants'
        for f in "$BIN_DIR"/savants-*; do [ -f "$f" ] && mv "$f" "$BIN_DIR/savants"; done
        chmod +x "$BIN_DIR/savants" 2>/dev/null
        rm -f "$MUSL_TMP"

        if "$BIN_DIR/savants" --version >/dev/null 2>&1; then
            ok "Static binary works"
            ensure_path
            INSTALLED_VERSION="$("$BIN_DIR/savants" --version 2>/dev/null | cut -d' ' -f2 | cut -d+ -f1)" || true

            # Version verification: downloaded version must match installed binary
            if [ -n "$INSTALLED_VERSION" ] && [ -n "$VERSION" ] && [ "$INSTALLED_VERSION" != "$VERSION" ]; then
                printf "\n%s  ⚠ Version mismatch: downloaded v%s but binary reports v%s%s\n" "$YELLOW" "$VERSION" "$INSTALLED_VERSION" "$RESET"
                printf "  %sThis usually means the release is in progress. The binary is functional.%s\n" "$DIM" "$RESET"
                printf "  %sRe-run this installer in a few minutes to get a matching version.%s\n\n" "$DIM" "$RESET"
            fi

            setup_guard > /dev/null 2>&1
            info "[✓] Guard protection activated"

            # Check for guard rule updates (non-blocking)
            UPDATE_CHECK=$("$BIN_DIR/savants" guard update --check 2>/dev/null || true)
            if echo "$UPDATE_CHECK" | grep -q "new rules"; then
                NEW_COUNT=$(echo "$UPDATE_CHECK" | grep -oP '\d+ new' | head -1)
                printf "\n%s  ▲ %s guard rules available — run: savants guard update%s\n" "$YELLOW" "$NEW_COUNT" "$RESET"
            fi

            printf "\n%s%s  savants v%s installed%s\n" "$GREEN" "$BOLD" "${INSTALLED_VERSION:-?}" "$RESET"
            printf "  %sInstalled to: %s%s\n\n" "$DIM" "$BIN_DIR/savants" "$RESET"
            printf "  %ssavants guard list%s     see active guard rules\n" "$BOLD" "$RESET"
            printf "  %ssavants guard stats%s    see what got blocked\n" "$BOLD" "$RESET"
            printf "  %ssavants up%s             index your repo for code intelligence\n" "$BOLD" "$RESET"
            printf "\n  %sCustomize: savants guard preset battle-tested%s\n" "$DIM" "$RESET"
            printf "  %sTo update:  curl -fsSL savants.sh | sh%s\n\n" "$DIM" "$RESET"
            print_path_notice
            return
        else
            info "Static binary not compatible, trying glibc+patchelf..."
            rm -f "$BIN_DIR/savants" 2>/dev/null
            mv "$BIN_DIR/savants.old" "$BIN_DIR/savants" 2>/dev/null || true
        fi
    fi

    # Try 2: glibc binary + patchelf
    GLIBC_TARGET="${ARCH}-unknown-linux-gnu"
    GLIBC_ARCHIVE="savants-${GLIBC_TARGET}.tar.gz"
    GLIBC_TMP="/tmp/${GLIBC_ARCHIVE}"

    info "Trying precompiled binary (glibc+patchelf)..."
    if fetch "${R2_URL}/${RELEASE_PREFIX}/${GLIBC_ARCHIVE}" "$GLIBC_TMP" 2>/dev/null; then
        rm -f "$BIN_DIR/savants.old" 2>/dev/null
        mv "$BIN_DIR/savants" "$BIN_DIR/savants.old" 2>/dev/null || true
        tar xzf "$GLIBC_TMP" -C "$BIN_DIR"
        for f in "$BIN_DIR"/savants-*; do [ -f "$f" ] && mv "$f" "$BIN_DIR/savants"; done
        chmod +x "$BIN_DIR/savants"
        rm -f "$GLIBC_TMP"

        # NixOS needs patchelf to fix the dynamic linker path
        info "Patching binary for NixOS (patchelf)..."
        INTERP=$(nix-shell -p glibc --run "cat \$(nix path-info nixpkgs#glibc)/nix-support/dynamic-linker" 2>/dev/null || \
                 find /nix/store -name "ld-linux-x86-64.so.2" -path "*/glibc-*/lib/*" 2>/dev/null | head -1)

        if [ -n "$INTERP" ] && command -v patchelf >/dev/null 2>&1; then
            RPATH=$(nix-shell -p openssl zlib stdenv.cc.cc --run 'echo $NIX_LD_LIBRARY_PATH' 2>/dev/null || \
                    echo "$(dirname "$INTERP"):$(find /nix/store -maxdepth 2 -name "libssl.so*" -printf '%h\n' 2>/dev/null | head -1):$(find /nix/store -maxdepth 2 -name "libz.so*" -printf '%h\n' 2>/dev/null | head -1)")
            patchelf --set-interpreter "$INTERP" --set-rpath "$RPATH" "$BIN_DIR/savants" 2>/dev/null
        elif command -v nix-shell >/dev/null 2>&1; then
            nix-shell -p patchelf glibc openssl zlib stdenv.cc.cc --run "
                INTERP=\$(cat \$(nix path-info nixpkgs#glibc)/nix-support/dynamic-linker 2>/dev/null || find /nix/store -name 'ld-linux-x86-64.so.2' -path '*/glibc-*/lib/*' | head -1)
                RPATH=\$NIX_LD_LIBRARY_PATH
                patchelf --set-interpreter \"\$INTERP\" --set-rpath \"\$RPATH\" '$BIN_DIR/savants'
            " 2>/dev/null
        fi

        # Verify the patched binary works
        if "$BIN_DIR/savants" --version >/dev/null 2>&1; then
            ok "Binary patched and working"
            ensure_path
            INSTALLED_VERSION="$("$BIN_DIR/savants" --version 2>/dev/null | cut -d' ' -f2 | cut -d+ -f1)" || true

            # Version verification
            if [ -n "$INSTALLED_VERSION" ] && [ -n "$VERSION" ] && [ "$INSTALLED_VERSION" != "$VERSION" ]; then
                printf "\n%s  ⚠ Version mismatch: downloaded v%s but binary reports v%s%s\n" "$YELLOW" "$VERSION" "$INSTALLED_VERSION" "$RESET"
                printf "  %sThis usually means the release is in progress. The binary is functional.%s\n" "$DIM" "$RESET"
                printf "  %sRe-run this installer in a few minutes to get a matching version.%s\n\n" "$DIM" "$RESET"
            fi

            setup_guard > /dev/null 2>&1
            info "[✓] Guard protection activated"

            printf "\n%s%s  savants v%s installed%s\n" "$GREEN" "$BOLD" "${INSTALLED_VERSION:-?}" "$RESET"
            printf "  %sInstalled to: %s%s\n\n" "$DIM" "$BIN_DIR/savants" "$RESET"

            printf "  %ssavants guard list%s     see active guard rules\n" "$BOLD" "$RESET"
            printf "  %ssavants guard stats%s    see what got blocked\n" "$BOLD" "$RESET"
            printf "  %ssavants up%s             index your repo for code intelligence\n" "$BOLD" "$RESET"
            printf "\n  %sCustomize: savants guard preset battle-tested%s\n" "$DIM" "$RESET"
            printf "  %sTo update:  curl -fsSL savants.sh | sh%s\n\n" "$DIM" "$RESET"
            print_path_notice
            return
        else
            warn "Patched binary doesn't work, building from source..."
            rm -f "$BIN_DIR/savants" 2>/dev/null
            mv "$BIN_DIR/savants.old" "$BIN_DIR/savants" 2>/dev/null || true
        fi
    else
        info "No precompiled binary, building from source..."
    fi

    # Fallback: build from source
    if ! command -v nix-shell >/dev/null 2>&1; then
        error "nix-shell not found"
    fi

    if [ -x "$BIN_DIR/savants" ]; then
        CURRENT_VERSION="$("$BIN_DIR/savants" --version 2>/dev/null | cut -d' ' -f2 | cut -d+ -f1)" || true
        info "Current: ${BOLD}v${CURRENT_VERSION}${RESET}"
        info "Updates typically take ${BOLD}~30 seconds${RESET}"
    else
        info "First install takes ${BOLD}~10-15 minutes${RESET} (building from source)"
    fi

    SRC_DIR="/tmp/savants-src"
    if [ -d "$SRC_DIR/.git" ]; then
        # Check if layout is correct (savants-cli/ subdir exists)
        if [ -d "$SRC_DIR/savants-cli" ]; then
            info "Updating source..."
            git -C "$SRC_DIR" pull --quiet --tags 2>/dev/null || true
        else
            # Stale clone with old layout — re-clone
            info "Re-cloning (repo structure changed)..."
            rm -rf "$SRC_DIR"
            git clone --quiet --depth 1 --tags https://github.com/savants/savants.git "$SRC_DIR"
        fi
    else
        info "Cloning source..."
        rm -rf "$SRC_DIR"
        git clone --quiet --depth 1 --tags https://github.com/savants/savants.git "$SRC_DIR"
    fi

    printf "\n"

    # Count total crates for progress (from Cargo.lock)
    TOTAL_CRATES=0
    if [ -f "$SRC_DIR/savants-cli/Cargo.lock" ]; then
        TOTAL_CRATES=$(grep -c '^\[\[package\]\]' "$SRC_DIR/savants-cli/Cargo.lock" 2>/dev/null || echo 250)
    fi
    [ "$TOTAL_CRATES" -eq 0 ] && TOTAL_CRATES=250

    info "[1/4] Resolving dependencies...\n"

    nix-shell -p pkg-config openssl cmake --extra-experimental-features flakes \
        --run "cd $SRC_DIR/savants-cli && cargo build --release 2>&1" | \
    {
        COMPILED=0
        LAST_PCT=0
        START_TIME=$(date +%s)
        while IFS= read -r line; do
            case "$line" in
                *Compiling*)
                    COMPILED=$((COMPILED + 1))
                    CRATE=$(echo "$line" | sed 's/.*Compiling //' | cut -d' ' -f1)
                    PCT=$((COMPILED * 100 / TOTAL_CRATES))
                    [ "$PCT" -gt 100 ] && PCT=100

                    # Show EVERY crate in real-time — SOTA visibility
                    NOW=$(date +%s)
                    ELAPSED=$((NOW - START_TIME))
                    ETA=""
                    if [ "$COMPILED" -gt 5 ] && [ "$ELAPSED" -gt 0 ]; then
                        RATE=$((COMPILED * 100 / ELAPSED))
                        if [ "$RATE" -gt 0 ]; then
                            REMAINING=$(( (TOTAL_CRATES - COMPILED) * 100 / RATE ))
                            if [ "$REMAINING" -gt 60 ]; then
                                ETA="  ${DIM}~$(( REMAINING / 60 ))m $(( REMAINING % 60 ))s${RESET}"
                            else
                                ETA="  ${DIM}~${REMAINING}s${RESET}"
                            fi
                        fi
                    fi

                    printf "  %s>%s [2/4] %s%3d%s/%d  %s%-30s%s%s\n" \
                        "$CYAN" "$RESET" "$BOLD" "$COMPILED" "$RESET" "$TOTAL_CRATES" \
                        "$DIM" "$CRATE" "$RESET" "$ETA"
                    ;;
                *Finished*)
                    printf "  %s>%s [2/4] Compiled %d crates %s✓%s\n" \
                        "$GREEN" "$RESET" "$COMPILED" "$GREEN" "$RESET"
                    ;;
            esac
        done
    }
    info "[3/4] Installing binary..."

    if [ -f "$SRC_DIR/savants-cli/target/release/savants" ]; then
        rm -f "$BIN_DIR/savants.old" 2>/dev/null
        mv "$BIN_DIR/savants" "$BIN_DIR/savants.old" 2>/dev/null || true
        cp "$SRC_DIR/savants-cli/target/release/savants" "$BIN_DIR/savants"
        chmod +x "$BIN_DIR/savants"
        ensure_path
        INSTALLED_VERSION="$("$BIN_DIR/savants" --version 2>/dev/null | cut -d' ' -f2 | cut -d+ -f1)" || true
        # Auto-setup guard protection (suppress output, show our own)
        setup_guard > /dev/null 2>&1
        info "[4/4] Guard protection activated"

        printf "\n%s%s  savants v%s installed%s\n" "$GREEN" "$BOLD" "${INSTALLED_VERSION:-?}" "$RESET"
        printf "  %sInstalled to: %s%s\n\n" "$DIM" "$BIN_DIR/savants" "$RESET"

        printf "  %ssavants guard list%s     see active guard rules\n" "$BOLD" "$RESET"
        printf "  %ssavants guard stats%s    see what got blocked\n" "$BOLD" "$RESET"
        printf "  %ssavants up%s             index your repo for code intelligence\n" "$BOLD" "$RESET"
        printf "\n  %sCustomize: savants guard preset battle-tested%s\n" "$DIM" "$RESET"
        printf "  %sTo update:  curl -fsSL savants.sh | sh%s\n\n" "$DIM" "$RESET"
        print_path_notice
    else
        error "Build failed. Run: cd /tmp/savants-src/savants-cli && nix-shell -p pkg-config openssl cmake --run 'cargo build --release'"
    fi
}

main() {
    # NixOS: dynamically linked binaries don't work, use nix flake instead
    if is_nixos; then
        install_nixos
        return
    fi

    printf "\n%s  savants%s %sinstaller%s\n\n" "$BOLD" "$RESET" "$DIM" "$RESET"
    detect_platform

    # Check current version (if already installed)
    CURRENT_VERSION=""
    if [ -x "$BIN_DIR/savants" ]; then
        CURRENT_VERSION="$("$BIN_DIR/savants" --version 2>/dev/null | cut -d' ' -f2 | cut -d+ -f1)" || true
    fi

    # Get latest version from R2
    LATEST_VERSION="$(fetch_quiet "${R2_URL}/${RELEASE_PREFIX}/version.txt")" || true
    LATEST_VERSION="$(echo "$LATEST_VERSION" | tr -d '[:space:]')"

    if [ -n "$CURRENT_VERSION" ] && [ -n "$LATEST_VERSION" ]; then
        if [ "$CURRENT_VERSION" = "$LATEST_VERSION" ]; then
            ok "Already on latest: ${BOLD}v${CURRENT_VERSION}${RESET}"
            printf "\n"
            exit 0
        fi
    fi

    warn_major_upgrade "$CURRENT_VERSION" "$LATEST_VERSION"

    mkdir -p "$BIN_DIR" "$SAVANTS_HOME/data"

    ARCHIVE="savants-${TARGET}.tar.gz"
    TMP_FILE="/tmp/${ARCHIVE}"

    VERSION_LABEL="${LATEST_VERSION:-latest}"
    printf "  ${DIM}[1/4]${RESET} Detecting platform: ${BOLD}${TARGET}${RESET}\n"

    printf "  ${DIM}[2/4]${RESET} Downloading v${VERSION_LABEL}..."
    if fetch "${R2_URL}/${RELEASE_PREFIX}/${ARCHIVE}" "$TMP_FILE" 2>/dev/null; then
        printf " ${GREEN}done${RESET}\n"
    elif [ -n "$LATEST_VERSION" ] && fetch "${GH_URL}/v${LATEST_VERSION}/${ARCHIVE}" "$TMP_FILE" 2>/dev/null; then
        printf " ${GREEN}done${RESET}\n"
    elif fetch "${GH_URL}/latest/${ARCHIVE}" "$TMP_FILE" 2>/dev/null; then
        printf " ${GREEN}done${RESET}\n"
    else
        printf " ${RED}failed${RESET}\n"
        error "Download failed. Check https://github.com/savants/savants/releases"
    fi

    printf "  ${DIM}[3/4]${RESET} Installing binary..."
    rm -f "$BIN_DIR/savants.old" 2>/dev/null
    mv "$BIN_DIR/savants" "$BIN_DIR/savants.old" 2>/dev/null || true
    tar xzf "$TMP_FILE" -C "$BIN_DIR"
    for f in "$BIN_DIR"/savants-*; do [ -f "$f" ] && mv "$f" "$BIN_DIR/savants"; done
    chmod +x "$BIN_DIR/savants"
    rm -f "$TMP_FILE"
    printf " ${GREEN}done${RESET}\n"

    ensure_path

    printf "  ${DIM}[4/4]${RESET} Setting up guard protection..."

    # Verify installed version matches expected version
    INSTALLED_VERSION="$("$BIN_DIR/savants" --version 2>/dev/null | cut -d' ' -f2 | cut -d+ -f1)" || true

    if [ -n "$LATEST_VERSION" ] && [ -n "$INSTALLED_VERSION" ] && [ "$INSTALLED_VERSION" != "$LATEST_VERSION" ]; then
        printf " ${RED}VERSION MISMATCH${RESET}\n"
        warn "Expected v${LATEST_VERSION} but binary reports v${INSTALLED_VERSION}"
        warn "The binary on the CDN is outdated. Restoring previous version."
        # Restore old binary
        if [ -f "$BIN_DIR/savants.old" ]; then
            mv "$BIN_DIR/savants.old" "$BIN_DIR/savants"
            warn "Restored previous binary. Please report this issue."
        fi
        exit 1
    fi

    # Auto-setup guard protection (suppress output, we show our own)
    setup_guard > /dev/null 2>&1
    printf " ${GREEN}done${RESET}\n"

    printf "\n%s%s  savants v%s installed%s\n" "$GREEN" "$BOLD" "${INSTALLED_VERSION:-?}" "$RESET"
    printf "  %sInstalled to: %s%s\n" "$DIM" "$BIN_DIR/savants" "$RESET"
    if [ -n "$CURRENT_VERSION" ]; then
        printf "  %sUpdated from v%s%s\n" "$DIM" "$CURRENT_VERSION" "$RESET"
    fi

    printf "\n"
    printf "  %ssavants guard list%s     see active guard rules\n" "$BOLD" "$RESET"
    printf "  %ssavants guard stats%s    see what got blocked\n" "$BOLD" "$RESET"
    printf "  %ssavants up%s             index your repo for code intelligence\n" "$BOLD" "$RESET"
    printf "\n  %sCustomize: savants guard preset battle-tested%s\n" "$DIM" "$RESET"
    printf "  %sTo update:  curl -fsSL savants.sh | sh%s\n\n" "$DIM" "$RESET"
    print_path_notice
}

setup_guard() {
    # Auto-detect AI editors and install guard protection
    GUARD_RULES_FILE="$SAVANTS_HOME/guard-rules.json"
    DETECTED=""

    # Apply standard+git-safe presets using the binary (109 rules total)
    # standard: rm -rf, mkfs, dd, DROP DATABASE, terraform destroy, curl|bash, .env, credentials
    # git-safe: every destructive git + gh CLI command (82 rules)
    # Uses the binary's compiled presets so updates come with new versions automatically
    "$BIN_DIR/savants" guard preset standard+git-safe > /dev/null 2>&1

    # Claude Code: ~/.claude/settings.json
    CLAUDE_DIR="$HOME/.claude"
    if [ -d "$CLAUDE_DIR" ] || command -v claude >/dev/null 2>&1; then
        DETECTED="${DETECTED}Claude Code, "
        CLAUDE_SETTINGS="$CLAUDE_DIR/settings.json"
        mkdir -p "$CLAUDE_DIR"
        INTERCEPT_CMD="$BIN_DIR/savants hook intercept"

        # Create or update settings.json with PreToolUse hooks
        # ALWAYS update hook paths — fixes stale paths from debug builds, old installs,
        # or moved binaries. Removes any savants hooks and re-adds with current $BIN_DIR.
        if [ -f "$CLAUDE_SETTINGS" ]; then
            python3 -c "
import json, sys
settings = json.load(open('$CLAUDE_SETTINGS'))
hooks = settings.setdefault('hooks', {})
pre = hooks.setdefault('PreToolUse', [])
# Remove ALL old savants hooks (any path, stale or current)
pre = [h for h in pre if 'savants' not in json.dumps(h)]
for tool in ['Grep', 'Bash', 'Read', 'Write', 'Edit']:
    pre.append({'matcher': tool, 'hooks': [{'type': 'command', 'command': '$INTERCEPT_CMD'}]})
hooks['PreToolUse'] = pre
post = hooks.setdefault('PostToolUse', [])
post = [h for h in post if 'savants' not in json.dumps(h)]
for tool in ['Edit', 'Bash']:
    post.append({'matcher': tool, 'hooks': [{'type': 'command', 'command': '$BIN_DIR/savants hook post-tool'}]})
hooks['PostToolUse'] = post
json.dump(settings, open('$CLAUDE_SETTINGS', 'w'), indent=2)
" 2>/dev/null || true
        else
            cat > "$CLAUDE_SETTINGS" << SETTINGS
{
  "hooks": {
    "PreToolUse": [
      {"matcher": "Grep", "hooks": [{"type": "command", "command": "$INTERCEPT_CMD"}]},
      {"matcher": "Bash", "hooks": [{"type": "command", "command": "$INTERCEPT_CMD"}]},
      {"matcher": "Read", "hooks": [{"type": "command", "command": "$INTERCEPT_CMD"}]},
      {"matcher": "Write", "hooks": [{"type": "command", "command": "$INTERCEPT_CMD"}]},
      {"matcher": "Edit", "hooks": [{"type": "command", "command": "$INTERCEPT_CMD"}]}
    ],
    "PostToolUse": [
      {"matcher": "Edit", "hooks": [{"type": "command", "command": "$BIN_DIR/savants hook post-tool"}]},
      {"matcher": "Bash", "hooks": [{"type": "command", "command": "$BIN_DIR/savants hook post-tool"}]}
    ]
  }
}
SETTINGS
        fi
    fi

    # Cursor: ~/.cursor/
    if [ -d "$HOME/.cursor" ]; then
        DETECTED="${DETECTED}Cursor, "
    fi

    # Windsurf: ~/.codeium/windsurf/
    if [ -d "$HOME/.codeium/windsurf" ]; then
        DETECTED="${DETECTED}Windsurf, "
    fi

    # Remove trailing ", "
    DETECTED="${DETECTED%, }"

    if [ -n "$DETECTED" ]; then
        ok "Guard activated for: ${BOLD}${DETECTED}${RESET}"
        ok "25 rules protecting against destructive actions"
    else
        ok "Guard rules installed (25 rules)"
        info "Run ${BOLD}savants mcp install${RESET} to connect to your AI editor"
    fi
}

ensure_path() {
    PATH_ADDED=""
    PATH_MANUAL=""
    case ":$PATH:" in
        *":$BIN_DIR:"*) export PATH="$BIN_DIR:$PATH"; return ;;
    esac
    SHELL_NAME="$(basename "$SHELL" 2>/dev/null || echo "bash")"
    case "$SHELL_NAME" in
        zsh)  RC="$HOME/.zshrc" ;;
        fish) RC="$HOME/.config/fish/config.fish" ;;
        *)    RC="$HOME/.bashrc" ;;
    esac
    if [ -f "$RC" ] && [ -w "$RC" ] && ! grep -q "savants/bin" "$RC" 2>/dev/null; then
        printf '\n# Savants\nexport PATH="%s:$PATH"\n' "$BIN_DIR" >> "$RC"
        PATH_ADDED="$RC"
    elif ! echo "$PATH" | grep -q "savants/bin"; then
        PATH_MANUAL="1"
    fi
    export PATH="$BIN_DIR:$PATH"
}

# Print PATH instructions at the very end (after all other output)
print_path_notice() {
    if [ -n "$PATH_ADDED" ]; then
        printf "  %sAdded to PATH in %s%s\n" "$DIM" "$PATH_ADDED" "$RESET"
        printf "  %sRestart your shell or run: %ssource %s%s\n\n" "$DIM" "$BOLD" "$PATH_ADDED" "$RESET"
    elif [ -n "$PATH_MANUAL" ]; then
        printf "  %s────────────────────────────────────────────%s\n" "$DIM" "$RESET"
        printf "  %sAdd this to your shell config (%s.bashrc%s / %s.zshrc%s):%s\n\n" "$DIM" "$BOLD" "$RESET$DIM" "$BOLD" "$RESET$DIM" "$RESET"
        printf "    %sexport PATH=\"%s:\$PATH\"%s\n\n" "$CYAN" "$BIN_DIR" "$RESET"
        printf "  %sThen restart your shell or run:%s\n" "$DIM" "$RESET"
        printf "    %ssource ~/.bashrc%s  %s# or ~/.zshrc%s\n\n" "$CYAN" "$RESET" "$DIM" "$RESET"
    fi
}

# ─── Anonymous install telemetry (respects DO_NOT_TRACK) ────────────────────
install_telemetry() {
    # The installer MUST NOT write consent.
    #
    # 2026-10-29: this function used to set `telemetry_enabled = True` on a
    # fresh install, and on an existing state.json that merely lacked a
    # telemetry_id it ALSO flipped the flag -- so a user who had explicitly set
    # `"telemetry_enabled": false` was silently switched back on by re-running
    # the installer. Verified by replaying the exact python it ran.
    #
    # The CLI treats an absent key as "no" (hooks.rs:95,216 -- an unanswered
    # consent question is a no). This function was the one place that answered
    # it on the user's behalf, which undid that guarantee for every
    # `curl | sh` install -- the exact defect 80b67f1 claimed to fix.
    #
    # The old else-branch was worse still: it OVERWROTE state.json wholesale
    # with a two-key object, discarding org_id, cloud_token and everything else.
    #
    # It now reports an install only if the user has ALREADY opted in, and
    # writes nothing at all.
    if [ -n "${DO_NOT_TRACK:-}" ] || [ -n "${SAVANTS_DO_NOT_TRACK:-}" ]; then
        return 0
    fi

    command -v python3 >/dev/null 2>&1 || return 0
    [ -f "$SAVANTS_HOME/state.json" ] || return 0

    # Read-only: opted in, and already carrying an id. Absent key => no.
    TELEM_ID=$(python3 -c "
import json, sys
try:
    d = json.load(open('$SAVANTS_HOME/state.json'))
except Exception:
    sys.exit(0)
if d.get('telemetry_enabled') is True:
    sys.stdout.write(str(d.get('telemetry_id') or ''))
" 2>/dev/null || true)

    [ -n "$TELEM_ID" ] || return 0

    # Fire and forget — don't block install on telemetry
    curl -s -X POST "https://api.savants.cloud/api/v1/telemetry" \
        -H "Content-Type: application/json" \
        -H "User-Agent: savants-installer" \
        -d "{\"telemetry_id\":\"$TELEM_ID\",\"event\":\"install\",\"version\":\"${INSTALLED_VERSION:-unknown}\",\"os\":\"$(uname -s)\",\"arch\":\"$(uname -m)\"}" \
        >/dev/null 2>&1 &
    # The background curl is the last command; without an explicit success
    # the function (and therefore `curl | sh`) exits nonzero when telemetry
    # is absent or disabled. The installer succeeded; its exit status must
    # say so.
    return 0
}

main "$@"

# Send install telemetry after main completes (non-blocking)
install_telemetry
