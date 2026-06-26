#!/bin/bash
set -e

APP_NAME="HALp"
BUNDLE_DIR="$APP_NAME.app"
# The cert name is the app's code-signing identity, which macOS ties TCC
# permission grants to. Keep it unchanged across the rename so Input
# Monitoring / Accessibility / Mic / Full Disk Access grants don't reset.
CERT_NAME="Haalp Self-Signed"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

# Add Rust toolchain to PATH
export PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"

# ── Ensure a STABLE self-signed code-signing identity exists ──────────────────
# A stable signature is required so macOS keeps Input Monitoring / Accessibility
# grants across rebuilds. With no identity, codesign falls back to an ad-hoc
# signature whose identity changes every build — which silently resets those
# permissions and makes the onboarding wizard reappear on every launch.
if ! security find-identity -p codesigning 2>/dev/null | grep -q "$CERT_NAME"; then
    echo "Creating self-signed code-signing certificate '$CERT_NAME'..."
    TMP=$(mktemp -d)
    cat > "$TMP/cert.conf" <<EOF
[req]
distinguished_name = dn
x509_extensions = v3
prompt = no
[dn]
CN=$CERT_NAME
[v3]
keyUsage=critical,digitalSignature
extendedKeyUsage=critical,codeSigning
basicConstraints=critical,CA:false
EOF
    openssl req -x509 -newkey rsa:2048 -keyout "$TMP/key.pem" -out "$TMP/cert.pem" \
        -days 3650 -nodes -config "$TMP/cert.conf"
    openssl pkcs12 -export -legacy -inkey "$TMP/key.pem" -in "$TMP/cert.pem" \
        -out "$TMP/cert.p12" -passout pass:haalp
    # Scope key access to codesign only (-T). Do NOT add -A: it would let ANY
    # app use this signing key without warning, so local malware could sign code
    # as this identity and inherit HALp's TCC grants (Input Monitoring,
    # Accessibility, Mic, Full Disk Access).
    security import "$TMP/cert.p12" -k "$KEYCHAIN" -P "haalp" -T /usr/bin/codesign
    rm -rf "$TMP"
    echo "Certificate created (stable; reused on future builds)."
fi

echo "Stopping any running instance..."
pkill -x haalp 2>/dev/null || true
sleep 0.5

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

# Clear extended attributes BEFORE signing — codesign rejects resource forks /
# Finder info ("detritus not allowed"). This also clears quarantine.
echo "Cleaning extended attributes..."
xattr -cr "$INSTALL_DIR"

echo "Signing app..."
codesign --force --deep --sign "$CERT_NAME" \
    --entitlements entitlements.plist \
    --identifier "com.haalp" \
    "$INSTALL_DIR"

# Remove the pre-rename bundle so only HALp.app remains (no-op after first run).
rm -rf "/Applications/Haalp.app"

echo "Done!"
echo ""
echo "To run:"
echo "  open $INSTALL_DIR"
