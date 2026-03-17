#!/bin/bash
set -e

APP_NAME="HeardEmSay"
BUNDLE_DIR="$APP_NAME.app"

# Add Rust toolchain to PATH
export PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"

echo "Building heardemsay..."
cargo build --release

INSTALL_DIR="/Applications/$BUNDLE_DIR"

echo "Installing to $INSTALL_DIR..."
mkdir -p "$INSTALL_DIR/Contents/MacOS"
mkdir -p "$INSTALL_DIR/Contents/Resources"

cp target/release/heardemsay "$INSTALL_DIR/Contents/MacOS/"
cp Info.plist "$INSTALL_DIR/Contents/"
cp AppIcon.icns "$INSTALL_DIR/Contents/Resources/"

echo "Signing app..."
codesign --force --deep --sign - --entitlements entitlements.plist --identifier "com.heardemsay.app" "$INSTALL_DIR"

echo "Clearing quarantine..."
xattr -cr "$INSTALL_DIR"

echo "Done!"
echo ""
echo "To run:"
echo "  open $INSTALL_DIR"
