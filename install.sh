#!/usr/bin/env sh
# agent-tx installer.
#
# Downloads a prebuilt release binary from GitHub, or builds from the current
# checkout with --from-source. Installs `tx` (and an `agent-tx` alias) into
# INSTALL_DIR.
set -eu

REPO="PizenLabs/agent-tx"
BIN="tx"
ALIAS="agent-tx"
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

VERSION="${VERSION:-}"
INSTALL_DIR="${INSTALL_DIR:-${PREFIX:-$HOME/.local}/bin}"
FROM_SOURCE="${FROM_SOURCE:-0}"

usage() {
	cat <<EOF
Install the agent-tx CLI (${BIN}, with an ${ALIAS} alias).

Usage: install.sh [options]

Options:
  --version <tag>   Release tag to install (default: latest)
  --dir <path>      Install directory (default: \$HOME/.local/bin)
  --from-source     Build from the current checkout with cargo
  -h, --help        Show this help

Environment:
  VERSION, INSTALL_DIR, PREFIX, FROM_SOURCE
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
		--version)
			[ $# -ge 2 ] || { echo "error: --version needs a value" >&2; exit 1; }
			VERSION="$2"
			shift 2
			;;
		--version=*)
			VERSION="${1#--version=}"
			shift
			;;
		--dir)
			[ $# -ge 2 ] || { echo "error: --dir needs a value" >&2; exit 1; }
			INSTALL_DIR="$2"
			shift 2
			;;
		--dir=*)
			INSTALL_DIR="${1#--dir=}"
			shift
			;;
		--from-source)
			FROM_SOURCE=1
			shift
			;;
		-h|--help)
			usage
			exit 0
			;;
		*)
			echo "error: unknown option: $1" >&2
			usage >&2
			exit 1
			;;
	esac
done

has_checkout() {
	[ -f "$SCRIPT_DIR/crates/tx-cli/Cargo.toml" ]
}

detect_platform() {
	os_name=$(uname -s)
	arch=$(uname -m)
	case "$os_name" in
		Darwin) os_name=macos ;;
		Linux) os_name=linux ;;
		*) return 1 ;;
	esac
	case "$arch" in
		x86_64|amd64) arch=x86_64 ;;
		arm64|aarch64) arch=aarch64 ;;
		*) return 1 ;;
	esac
	printf '%s-%s\n' "$os_name" "$arch"
}

download() {
	if command -v curl >/dev/null 2>&1; then
		curl -fsSL "$1" -o "$2"
	elif command -v wget >/dev/null 2>&1; then
		wget -qO "$2" "$1"
	else
		echo "error: curl or wget is required" >&2
		return 1
	fi
}

# Resolve the latest release tag without hitting the rate-limited API when
# possible: follow the /releases/latest redirect and read the tag from its URL.
resolve_latest() {
	if command -v curl >/dev/null 2>&1; then
		final=$(curl -fsSLo /dev/null -w '%{url_effective}' \
			"https://github.com/${REPO}/releases/latest" 2>/dev/null || true)
		case "$final" in
			*/releases/tag/*)
				printf '%s\n' "${final##*/releases/tag/}"
				return 0
				;;
		esac
	fi
	if download "https://api.github.com/repos/${REPO}/releases/latest" "$WORKDIR/latest.json" 2>/dev/null; then
		sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$WORKDIR/latest.json" | head -n 1
	fi
}

install_binary() {
	install -d "$INSTALL_DIR"
	install -m 0755 "$1" "$INSTALL_DIR/$BIN"
	ln -sf "$BIN" "$INSTALL_DIR/$ALIAS"
}

install_from_source() {
	if ! command -v cargo >/dev/null 2>&1; then
		echo "error: cargo is required for --from-source" >&2
		exit 1
	fi
	if ! has_checkout; then
		echo "error: --from-source must be run from an agent-tx checkout" >&2
		exit 1
	fi
	echo "Building $BIN from source at $SCRIPT_DIR ..." >&2
	(cd "$SCRIPT_DIR" && cargo build --locked --release -p tx-cli)
	install_binary "$SCRIPT_DIR/target/release/$BIN"
}

WORKDIR=$(mktemp -d)
trap 'rm -rf "$WORKDIR"' 0 1 2 15

installed=0

if [ "$FROM_SOURCE" = 1 ]; then
	install_from_source
	installed=1
else
	platform=$(detect_platform || true)
	if [ -z "$platform" ]; then
		if has_checkout; then
			echo "No prebuilt binary for $(uname -s)/$(uname -m); building from source..." >&2
			install_from_source
			installed=1
		else
			echo "error: unsupported platform $(uname -s)/$(uname -m)" >&2
			exit 1
		fi
	else
		if [ -z "$VERSION" ]; then
			echo "Resolving latest release..." >&2
			VERSION=$(resolve_latest || true)
			if [ -z "$VERSION" ] && has_checkout; then
				echo "No published release found; building from source..." >&2
				install_from_source
				installed=1
			fi
		fi

		if [ "$installed" = 0 ]; then
			if [ -z "$VERSION" ]; then
				echo "error: could not resolve a published release; pass --version <tag> or --from-source" >&2
				exit 1
			fi
			case "$VERSION" in
				v*) ;;
				*) VERSION="v$VERSION" ;;
			esac

			asset="agent-tx-${platform}.tar.gz"
			url="https://github.com/${REPO}/releases/download/${VERSION}/${asset}"
			echo "Downloading $asset ($VERSION)..." >&2

			if download "$url" "$WORKDIR/$asset" 2>/dev/null && mkdir -p "$WORKDIR/unpack" && tar -xzf "$WORKDIR/$asset" -C "$WORKDIR/unpack" && [ -f "$WORKDIR/unpack/$BIN" ]; then
				install_binary "$WORKDIR/unpack/$BIN"
				installed=1
			elif has_checkout; then
				echo "Prebuilt binary unavailable for ${platform}; building from source..." >&2
				install_from_source
				installed=1
			else
				echo "error: failed to download $url" >&2
				exit 1
			fi
		fi
	fi
fi

printf 'Installed %s (alias %s) to %s\n' "$BIN" "$ALIAS" "$INSTALL_DIR"
"$INSTALL_DIR/$BIN" --version || true
