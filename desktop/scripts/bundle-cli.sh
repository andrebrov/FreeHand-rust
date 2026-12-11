#!/bin/sh
# Bundle the Rust CLI for the desktop app. Build on each target OS/architecture.
# Never copy a developer's home, settings or credentials into the bundle.
set -eu

# Get the project root (parent of desktop/)
PROJECT_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DESKTOP_DIR="$PROJECT_ROOT/desktop"
RUNTIME_DIR="$DESKTOP_DIR/runtime/freehand"

# Build Rust binaries in release mode if not already built
echo "Building Rust binaries..."
cd "$PROJECT_ROOT"
cargo build --release --bin freehand --bin terminal_child --bin acp_mcp_worker 2>&1 | tail -3

# Create runtime directory
mkdir -p "$RUNTIME_DIR"

# Copy Rust binaries
echo "Copying Rust binaries to $RUNTIME_DIR..."
cp "$PROJECT_ROOT/target/release/freehand" "$RUNTIME_DIR/freehand"
cp "$PROJECT_ROOT/target/release/terminal_child" "$RUNTIME_DIR/terminal_child"
cp "$PROJECT_ROOT/target/release/acp_mcp_worker" "$RUNTIME_DIR/acp_mcp_worker"

# Make them executable
chmod +x "$RUNTIME_DIR/freehand" "$RUNTIME_DIR/terminal_child" "$RUNTIME_DIR/acp_mcp_worker"

# Verify the CLI works
echo "Verifying CLI..."
FREEHAND_HOME="$(mktemp -d)" "$RUNTIME_DIR/freehand" --version

echo "Bundle complete."