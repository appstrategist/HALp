#!/bin/bash
# Produces Haalp.pkg — a double-click installer for end users.
# No Terminal required: user opens the .pkg, clicks through the wizard, done.
set -e

VERSION=$(grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)".*/\1/')
PKG_NAME="Haalp-$VERSION.pkg"

# Build and install to /Applications first
./build-app.sh

echo "Creating installer package..."

# postinstall script: launch Haalp after installation
mkdir -p pkg-scripts
cat > pkg-scripts/postinstall << 'EOF'
#!/bin/bash
open /Applications/Haalp.app
exit 0
EOF
chmod +x pkg-scripts/postinstall

# Build the .pkg
pkgbuild \
    --root /Applications/Haalp.app \
    --install-location /Applications/Haalp.app \
    --scripts pkg-scripts \
    --identifier "com.haalp" \
    --version "$VERSION" \
    "$PKG_NAME"

rm -rf pkg-scripts

echo ""
echo "Created: $PKG_NAME"
echo "Distribute this file. Users double-click to install — no Terminal needed."
echo ""
echo "Note: Sign with Apple Developer ID for automatic Gatekeeper approval."
echo "Notarize with: xcrun notarytool submit $PKG_NAME --apple-id ... --team-id T5QHFAG425 --password ..."
