#!/bin/bash
set -e

APP_NAME="Haalp"
BUNDLE_DIR="$APP_NAME.app"
CERT_NAME="Apple Development: Jeff Brown (7L8546GS5J)"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

# Add Rust toolchain to PATH
export PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"

# ── Import Apple Developer certificate if not already in keychain ─────────────
if ! security find-identity -v -p codesigning 2>/dev/null | grep -q "$(basename "$(pwd)")/haalp.cer" 2>/dev/null; then
    if [ -f "haalp.cer" ] && ! security find-identity -v -p codesigning 2>/dev/null | grep -q "Jeff Brown (7L8546GS5J)"; then
        echo "Importing Apple Developer certificate..."
        security import haalp.cer -k "$KEYCHAIN" -T /usr/bin/codesign -A 2>/dev/null || true
        echo "Certificate imported."
    fi
fi

echo "Stopping any running instance..."
pkill -x haalp 2>/dev/null; sleep 0.5 || true

echo "Building haalp..."
cargo build --release

INSTALL_DIR="/Applications/$BUNDLE_DIR"

echo "Installing to $INSTALL_DIR..."
mkdir -p "$INSTALL_DIR/Contents/MacOS"
mkdir -p "$INSTALL_DIR/Contents/Resources"

cp target/release/haalp "$INSTALL_DIR/Contents/MacOS/"
cp Info.plist "$INSTALL_DIR/Contents/"
cp AppIcon.icns "$INSTALL_DIR/Contents/Resources/"

# Bundle notification sounds
if [ -d "sounds" ]; then
    mkdir -p "$INSTALL_DIR/Contents/Resources/sounds"
    cp sounds/*.wav "$INSTALL_DIR/Contents/Resources/sounds/"
fi

echo "Signing app..."
codesign --force --deep --sign "$CERT_NAME" \
    --entitlements entitlements.plist \
    --identifier "com.haalp" \
    "$INSTALL_DIR"

echo "Clearing quarantine..."
xattr -cr "$INSTALL_DIR"

echo "Done!"
echo ""
echo "To run:"
echo "  open $INSTALL_DIR"
