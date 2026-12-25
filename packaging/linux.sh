#!/bin/sh
# Builds sRDP and puts the Linux packages in target/dist: rpm, deb, AppImage and tar.gz.
#
# Needs cargo-deb and cargo-generate-rpm. The packages run on systems with the same or a newer glibc
# than the one here, so releases are built on an old distribution.
set -eu
cd "$(dirname "$0")/.."

name=srdp
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
arch=$(uname -m)
dist=target/dist
work=target/package

rm -rf "$dist" "$work"
mkdir -p "$dist" "$work"

cargo build --release --locked
packaging/third-party-licenses.py target/THIRD-PARTY-LICENSES

cargo generate-rpm --auto-req builtin --output "$dist/"
cargo deb --no-build --no-strip --output "$dist/"

# The files as the other packages install them.
root=$work/$name-$version-linux-$arch
install -Dm755 target/release/srdp "$root/bin/srdp"
install -Dm644 packaging/srdp.desktop "$root/share/applications/srdp.desktop"
install -Dm644 packaging/srdp-mime.xml "$root/share/mime/packages/srdp.xml"
install -Dm644 packaging/srdp.svg "$root/share/icons/hicolor/scalable/apps/srdp.svg"
install -Dm644 -t "$root/share/licenses/srdp" LICENSE target/THIRD-PARTY-LICENSES
install -Dm644 README.md "$root/share/doc/srdp/README.md"
tar -C "$work" --owner=0 --group=0 -czf "$dist/${root##*/}.tar.gz" "${root##*/}"

# All libraries srdp needs are on every desktop system, so the AppImage holds none.
fetch() {
    curl -fsSL --retry 3 -o "$work/$1" "$2"
    echo "$3  $work/$1" | sha256sum -c -
}
releases=https://github.com/AppImage
fetch appimagetool "$releases/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage" \
    ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
fetch runtime "$releases/type2-runtime/releases/download/20251108/runtime-x86_64" \
    2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
chmod +x "$work/appimagetool"
app=$work/AppDir
mkdir "$app"
cp -r "$root" "$app/usr"
ln -s usr/bin/srdp "$app/AppRun"
cp packaging/srdp.desktop packaging/srdp.svg "$app/"
ln -s srdp.svg "$app/.DirIcon"
ARCH=$arch "$work/appimagetool" --appimage-extract-and-run --no-appstream \
    --runtime-file "$work/runtime" "$app" "$dist/$name-$version-$arch.AppImage"

cd "$dist"
sha256sum -- * > SHA256SUMS
ls -l
