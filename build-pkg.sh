#!/bin/bash
# Produces HALp.pkg — an UNSIGNED, un-notarized local installer.
# Fine for installing on your own machine without Terminal, but NOT for public
# distribution: an unsigned .pkg is blocked by Gatekeeper on other people's Macs.
# For distribution, push a version tag and ship the notarized DMG instead —
# see RELEASE.md.
set -e

VERSION=$(grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)".*/\1/')
PKG_NAME="HALp-$VERSION.pkg"

# Build and install to /Applications first
./build-app.sh

echo "Creating installer package..."

# postinstall script: launch HALp after installation
mkdir -p pkg-scripts
cat > pkg-scripts/postinstall << 'EOF'
#!/bin/bash
open /Applications/HALp.app
exit 0
EOF
chmod +x pkg-scripts/postinstall

# Build the .pkg
pkgbuild \
    --root /Applications/HALp.app \
    --install-location /Applications/HALp.app \
    --scripts pkg-scripts \
    --identifier "com.haalp" \
    --version "$VERSION" \
    "$PKG_NAME"

rm -rf pkg-scripts

echo ""
echo "Created: $PKG_NAME (unsigned — for local installs only)"
echo "For public distribution, ship the notarized DMG from a tagged release instead."
echo "See RELEASE.md."
