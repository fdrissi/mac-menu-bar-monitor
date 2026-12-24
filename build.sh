#!/bin/sh
# Builds "dist/Mac Monitor.app" for this Mac.
#   --install    also copies it to ~/Applications and opens it
#   --universal  builds for Apple silicon and Intel, and makes dist/Mac-Monitor.zip
set -eu
cd "$(dirname "$0")"
export MACOSX_DEPLOYMENT_TARGET=14.0
# Keep the builder's home folder out of the program.
export RUSTFLAGS="--remap-path-prefix=$HOME=/build"
app="dist/Mac Monitor.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
if [ "${1:-}" = "--universal" ]; then
	cargo build --release --locked --target aarch64-apple-darwin --target x86_64-apple-darwin
	lipo -create -output "$app/Contents/MacOS/mac-monitor" \
		target/aarch64-apple-darwin/release/mac-monitor target/x86_64-apple-darwin/release/mac-monitor
else
	cargo build --release --locked
	cp target/release/mac-monitor "$app/Contents/MacOS/"
fi
cp assets/Info.plist "$app/Contents/"
cp assets/AppIcon.icns "$app/Contents/Resources/"
# "-" is an ad-hoc signature. Set SIGN_ID to a certificate name to use your own.
codesign --force --options runtime --sign "${SIGN_ID:--}" "$app"
case "${1:-}" in
--universal)
	ditto -c -k --keepParent "$app" dist/Mac-Monitor.zip
	;;
--install)
	dest="$HOME/Applications/Mac Monitor.app"
	pkill -x mac-monitor || true
	mkdir -p "$HOME/Applications"
	rm -rf "$dest"
	cp -R "$app" "$dest"
	open "$dest"
	;;
esac
