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
    if fetch "${R2_URL}/latest/${MUSL_ARCHIVE}" "$MUSL_TMP" 2>/dev/null; then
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
            setup_guard > /dev/null 2>&1
            info "[✓] Guard protection activated"
            printf "\n%s%s  savants v%s installed%s\n" "$GREEN" "$BOLD" "${INSTALLED_VERSION:-?}" "$RESET"
            printf "  %sInstalled to: %s%s\n\n" "$DIM" "$BIN_DIR/savants" "$RESET"
            printf "  %ssavants guard list%s     see active guard rules\n" "$BOLD" "$RESET"
            printf "  %ssavants guard stats%s    see what got blocked\n" "$BOLD" "$RESET"
            printf "  %ssavants up%s             index your repo for code intelligence\n" "$BOLD" "$RESET"
            printf "\n  %sCustomize: savants guard preset battle-tested%s\n" "$DIM" "$RESET"
            printf "  %sTo update:  curl -fsSL savants.sh | sh%s\n\n" "$DIM" "$RESET"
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
    if fetch "${R2_URL}/latest/${GLIBC_ARCHIVE}" "$GLIBC_TMP" 2>/dev/null; then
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

            setup_guard > /dev/null 2>&1
            info "[✓] Guard protection activated"

            printf "\n%s%s  savants v%s installed%s\n" "$GREEN" "$BOLD" "${INSTALLED_VERSION:-?}" "$RESET"
            printf "  %sInstalled to: %s%s\n\n" "$DIM" "$BIN_DIR/savants" "$RESET"

            printf "  %ssavants guard list%s     see active guard rules\n" "$BOLD" "$RESET"
            printf "  %ssavants guard stats%s    see what got blocked\n" "$BOLD" "$RESET"
            printf "  %ssavants up%s             index your repo for code intelligence\n" "$BOLD" "$RESET"
            printf "\n  %sCustomize: savants guard preset battle-tested%s\n" "$DIM" "$RESET"
            printf "  %sTo update:  curl -fsSL savants.sh | sh%s\n\n" "$DIM" "$RESET"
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
    LATEST_VERSION="$(fetch_quiet "${R2_URL}/latest/version.txt")" || true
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
    if fetch "${R2_URL}/latest/${ARCHIVE}" "$TMP_FILE" 2>/dev/null; then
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

    # Verify
    INSTALLED_VERSION="$("$BIN_DIR/savants" --version 2>/dev/null | cut -d' ' -f2 | cut -d+ -f1)" || true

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
}

setup_guard() {
    # Auto-detect AI editors and install guard protection
    GUARD_RULES_FILE="$SAVANTS_HOME/guard-rules.json"
    DETECTED=""

    # The canonical standard preset lives in the binary (41 rules, including
    # Write/Edit .env rules). Use it so the installer cannot drift from
    # `savants guard preset standard`, and so an update preserves custom
    # rules instead of overwriting the user's file.
    # Activate the canonical preset. `guard preset` merges the preset with
    # existing custom rules; it never discards them.
    if [ -x "$BIN_DIR/savants" ]; then
        "$BIN_DIR/savants" guard preset standard >/dev/null 2>&1 || true
    fi
    if [ ! -f "$GUARD_RULES_FILE" ]; then
        echo '[]' > "$GUARD_RULES_FILE"
    fi

    # Claude Code: ~/.claude/settings.json
    CLAUDE_DIR="$HOME/.claude"
    if [ -d "$CLAUDE_DIR" ] || command -v claude >/dev/null 2>&1; then
        DETECTED="${DETECTED}Claude Code, "
        CLAUDE_SETTINGS="$CLAUDE_DIR/settings.json"
        mkdir -p "$CLAUDE_DIR"
        INTERCEPT_CMD="$BIN_DIR/savants hook intercept"

        # Create or update settings.json with PreToolUse hooks.
        # Reconcile every run, not only when the string is absent: earlier
        # installs registered Grep/Bash/Read only, so the `.env` Write/Edit
        # rules never evaluated.
        if [ -f "$CLAUDE_SETTINGS" ]; then
            python3 -c "
import json, sys
settings = json.load(open('$CLAUDE_SETTINGS'))
hooks = settings.setdefault('hooks', {})
pre = hooks.setdefault('PreToolUse', [])
# Remove old savants hooks
pre = [h for h in pre if 'savants' not in json.dumps(h)]
for tool in ['Grep', 'Bash', 'Read', 'Write', 'Edit']:
    pre.append({'matcher': tool, 'hooks': [{'type': 'command', 'command': '$INTERCEPT_CMD'}]})
hooks['PreToolUse'] = pre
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
        ok "standard preset protecting against destructive actions"
    else
        ok "Guard rules installed (standard preset)"
        info "Run ${BOLD}savants mcp install${RESET} to connect to your AI editor"
    fi
}

ensure_path() {
    case ":$PATH:" in
        *":$BIN_DIR:"*) return ;;
    esac
    SHELL_NAME="$(basename "$SHELL" 2>/dev/null || echo "bash")"
    case "$SHELL_NAME" in
        zsh)  RC="$HOME/.zshrc" ;;
        fish) RC="$HOME/.config/fish/config.fish" ;;
        *)    RC="$HOME/.bashrc" ;;
    esac
    if [ -f "$RC" ] && [ -w "$RC" ] && ! grep -q "savants/bin" "$RC" 2>/dev/null; then
        printf '\n# Savants\nexport PATH="%s:$PATH"\n' "$BIN_DIR" >> "$RC"
        info "Added to PATH in $RC"
    elif ! echo "$PATH" | grep -q "savants/bin"; then
        warn "Add to your shell config: export PATH=\"$BIN_DIR:\$PATH\""
    fi
    export PATH="$BIN_DIR:$PATH"
}

main "$@"
