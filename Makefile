# Builds Lug.app from the Rust sources. Apple silicon only.
#
#   make app       build/Lug.app, release build, signed for this Mac
#   make zip       build/Lug.zip, the app packed for a release
#   make dmg       build/Lug.dmg, a disk image with the app and a link to Applications
#   make release   the zip, its checksum and the disk image: the files of a release
#   make test      the unit tests
#   make clean     removes build/

APP      := Lug
BIN      := lug
VERSION  := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
TARGET   ?= $(or $(CARGO_TARGET_DIR),target)
BUNDLE   := build/$(APP).app

MIN_MACOS := 27.0
export MACOSX_DEPLOYMENT_TARGET := $(MIN_MACOS)
ICONSET  := build/$(APP).iconset

# The compiler writes the paths of its source files into the binary, for
# its error messages. These keep the paths of the machine that builds out
# of what is given to others.
CARGO_DIR := $(or $(CARGO_HOME),$(HOME)/.cargo)
export RUSTFLAGS := --remap-path-prefix=$(CARGO_DIR)=/cargo --remap-path-prefix=$(CURDIR)=/lug --remap-path-prefix=$(HOME)=/home

.PHONY: app zip dmg release test clean

app:
	cargo build --release
	cargo build --release --example icon
	rm -rf $(BUNDLE) $(ICONSET)
	mkdir -p $(BUNDLE)/Contents/MacOS $(BUNDLE)/Contents/Resources
	cp $(TARGET)/release/$(BIN) $(BUNDLE)/Contents/MacOS/$(BIN)
	$(TARGET)/release/examples/icon $(ICONSET)
	iconutil -c icns $(ICONSET) -o $(BUNDLE)/Contents/Resources/$(APP).icns
	rm -rf $(ICONSET)
	sed -e 's/@VERSION@/$(VERSION)/' -e 's/@MIN_MACOS@/$(MIN_MACOS)/' packaging/Info.plist > $(BUNDLE)/Contents/Info.plist
	codesign --force --sign - $(BUNDLE)

# Without the extended attributes: stored in a zip they become files beside the app's own, which a plain unzip
# leaves inside the bundle, where they break its signature.
zip: app
	rm -f build/$(APP).zip
	ditto -c -k --norsrc --noextattr --keepParent $(BUNDLE) build/$(APP).zip

dmg: app
	rm -rf build/dmg build/$(APP).dmg
	mkdir -p build/dmg
	ditto $(BUNDLE) build/dmg/$(APP).app
	ln -s /Applications build/dmg/Applications
	hdiutil create -quiet -volname $(APP) -srcfolder build/dmg -fs HFS+ -format ULMO -ov build/$(APP).dmg
	rm -rf build/dmg

# install.sh checks the zip it downloads against this checksum.
release: zip dmg
	cd build && shasum -a 256 $(APP).zip > $(APP).zip.sha256

test:
	cargo test

clean:
	rm -rf build
