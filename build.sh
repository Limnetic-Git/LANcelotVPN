#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

MODE="${1:-release}"

show_binaries() {
  echo "Готово:"
  echo "  сервер:             target/$1/lancelot-server"
  echo "  консольный клиент:  target/$1/lancelot-client"
  echo "  GUI:                target/$1/lancelot-gui"
}

case "$MODE" in
  release)
    cargo build --workspace --release
    show_binaries release
    ;;
  debug)
    cargo build --workspace
    show_binaries debug
    ;;
  macos)
    if [[ "$(uname -s)" != "Darwin" ]]; then
      echo "Native macOS builds require macOS (Xcode CLT). Use the GitHub Actions workflow (.github/workflows/build.yml) to build arm64/x86_64 binaries." >&2
      exit 1
    fi
    cargo build --workspace --release
    show_binaries release
    ;;
  windows)
    sudo docker run --rm -v "$PWD":/app -w /app -e OWNER="$(id -u):$(id -g)" rust:latest sh -c '
      apt-get update && apt-get install -y gcc-mingw-w64-x86-64 &&
      rustup target add x86_64-pc-windows-gnu &&
      cargo build --release --locked -p lancelot-client -p lancelot-gui --target x86_64-pc-windows-gnu
      status=$?
      chown -R "$OWNER" target
      exit $status
    '
    echo "Done: target/x86_64-pc-windows-gnu/release/lancelot-gui.exe"
    echo "Place wintun.dll (amd64) from https://www.wintun.net next to the executable."
    ;;
  test)
    cargo test --workspace
    cargo clippy --workspace --all-targets -- -D warnings
    ;;
  -h|--help|help)
    cat <<'EOF'
Usage: ./build.sh [release|debug|macos|windows|test]
  release  Release build (default)
  debug    Debug build
  macos    Native macOS release build (must run on macOS)
  windows  Cross-compile Windows .exe in Docker
  test     Run tests and clippy
EOF
    ;;
  *)
    echo "Unknown mode: $MODE (available: release, debug, macos, windows, test)" >&2
    exit 1
    ;;
esac
