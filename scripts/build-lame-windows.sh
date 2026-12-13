#!/usr/bin/env bash
# Cross-build LAME's DLL for the Windows archive (issue #418) with mingw-w64
# on Linux, from the release tarball Homebrew also builds. Writes the DLL,
# LAME's licence, and the source tarball (the LGPL source offer) to OUT_DIR.
#
# Usage: scripts/build-lame-windows.sh OUT_DIR
# Needs: curl, sha256sum, make, and the x86_64-w64-mingw32 toolchain
# (`apt-get install mingw-w64`).
set -euo pipefail

VERSION=4.0
SHA256=3df5124d5ad3a98312ffd7ba6a9b36230e4f8a3e66d3ce0f425e336c32d216eb
TARBALL="lame-$VERSION.tar.gz"
URL="https://downloads.sourceforge.net/project/lame/lame/$VERSION/$TARBALL"
HOST=x86_64-w64-mingw32

mkdir -p "$1"
out=$(cd "$1" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

curl -fsSL --retry 3 -o "$TARBALL" "$URL"
echo "$SHA256  $TARBALL" | sha256sum -c -
tar xzf "$TARBALL"
cd "lame-$VERSION"

# LAME calls undeclared legacy ID3 functions, which a C23 compiler rejects
# (the same workaround as Homebrew's formula). -static-libgcc keeps the DLL
# free of libgcc_s_seh-1.dll. baken only encodes, so LAME 4.0's decoder,
# which needs libmpg123, is left out.
ac_cv_prog_cc_c23=no ./configure \
  --host="$HOST" \
  --enable-shared \
  --disable-static \
  --disable-frontend \
  --disable-decoder \
  --disable-debug \
  CFLAGS="-O2 -Wno-implicit-function-declaration" \
  LDFLAGS="-static-libgcc"
make -j"$(nproc)"

cp libmp3lame/.libs/libmp3lame-0.dll "$out/"
"$HOST-strip" "$out/libmp3lame-0.dll"
cp COPYING "$out/LAME-COPYING.txt"
cp "../$TARBALL" "$out/"

# Only system DLLs may show up here.
"$HOST-objdump" -p "$out/libmp3lame-0.dll" | grep 'DLL Name'
ls -l "$out"
