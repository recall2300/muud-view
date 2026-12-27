#!/usr/bin/env bash
# Builds muud-codecs.dll (see README.md). Run in an MSYS2 UCRT64 shell with:
#   pacman -S make diffutils mingw-w64-ucrt-x86_64-{gcc,nasm,pkgconf,zlib,dav1d}
# Usage: build.sh <work folder> ; the result is <work folder>/out/
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
work=${1:?work folder}
mkdir -p "$work"
work=$(cd "$work" && pwd)
version=$(tr -d '\r\n' < "$here/VERSION")

# Checked by hand against FFmpeg's release signing key
# (FCF9 86EA 15E6 E293 A564 4F10 B432 2F04 D676 58D8).
FFMPEG=9.1
FFMPEG_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

tar="$work/ffmpeg-$FFMPEG.tar.xz"
[ -f "$tar" ] || curl -sSfL -o "$tar" "https://ffmpeg.org/releases/ffmpeg-$FFMPEG.tar.xz"
echo "$FFMPEG_SHA256  $tar" | sha256sum -c -
src="$work/ffmpeg-$FFMPEG"
[ -d "$src" ] || tar -xf "$tar" -C "$work"

list() { grep -v '^#' "$here/$1" | tr -d '\r' | tr -s ' \n' ',' | sed 's/^,//; s/,$//'; }

# No --enable-gpl, --enable-version3 or --enable-nonfree: LGPL 2.1 or later.
# No network, no programs, no encoders; files are read by shim.c.
options=(
  --prefix="$work/install"
  --disable-everything --disable-autodetect --disable-programs --disable-doc
  --disable-network --disable-avdevice --disable-debug
  --enable-static --disable-shared
  --enable-w32threads --enable-zlib --enable-libdav1d
  --pkg-config-flags=--static
  --extra-cflags="-ffunction-sections -fdata-sections"
  --enable-decoder="$(list decoders.txt)"
  --enable-demuxer="$(list demuxers.txt)"
  --enable-parser="$(list parsers.txt)"
  --enable-filter=yadif
)
mkdir -p "$work/build"
cd "$work/build"
stamp=$(printf '%s\n' "${options[@]}" | sha256sum)
if [ "$(cat stamp 2>/dev/null)" != "$stamp" ]; then
  "$src/configure" "${options[@]}" > configure.log 2>&1 || { tail -30 configure.log; tail -30 ffbuild/config.log; exit 1; }
  # A misspelled name is only a warning there.
  if grep -i 'did not match' configure.log; then exit 1; fi
  grep '^License' configure.log
  grep -q '^License: LGPL version 2.1 or later' configure.log
  echo "$stamp" > stamp
fi
make -j"$(nproc)" > make.log 2>&1 || { grep -m5 -B2 -A8 'error' make.log; exit 1; }
make install > /dev/null

export PKG_CONFIG_PATH="$work/install/lib/pkgconfig:${PKG_CONFIG_PATH:-}"
out="$work/out"
rm -rf "$out"
mkdir -p "$out"
libs="libavfilter libavformat libavcodec libswresample libswscale libavutil"
# shellcheck disable=SC2046
gcc -O2 -Wall -Wextra -shared -static -s -o "$out/muud-codecs.dll" "$here/shim.c" \
  $(pkgconf --static --cflags $libs) \
  -Wl,--gc-sections -Wl,--dynamicbase,--nxcompat,--high-entropy-va \
  $(pkgconf --static --libs $libs)

# Only DLLs every Windows 10 and 11 has.
extra=$(objdump -p "$out/muud-codecs.dll" | sed -n 's/.*DLL Name: //p' |
  grep -viE '^(kernel32|user32|bcrypt|advapi32|ole32|shell32|secur32|ws2_32|ucrtbase|msvcrt)\.dll$|^api-ms-win-' || true)
[ -z "$extra" ] || { echo "unexpected DLL: $extra"; exit 1; }

# What the licences ask to go with it.
cp "$src/COPYING.LGPLv2.1" "$out/LICENSE-FFmpeg-LGPL-2.1.txt"
cp "$here/README.md" "$out/README.md"
for p in dav1d zlib; do
  mkdir -p "$out/licenses"
  for f in /ucrt64/share/licenses/$p/*; do cp "$f" "$out/licenses/$p-$(basename "$f")"; done
done
cp /ucrt64/share/licenses/libgcc/* "$out/licenses/"
{
  echo "muud view codec pack $version"
  echo
  echo "FFmpeg $FFMPEG (LGPL 2.1 or later), unmodified:"
  echo "  https://ffmpeg.org/releases/ffmpeg-$FFMPEG.tar.xz"
  echo "  SHA-256 $FFMPEG_SHA256"
  echo "Also in it: $(pacman -Q mingw-w64-ucrt-x86_64-dav1d mingw-w64-ucrt-x86_64-zlib | tr '\n' ' ')"
  echo "Built with: $(gcc --version | head -1), $(nasm -v)"
  echo
  echo "configure options:"
  printf '  %s\n' "${options[@]}" | sed "s#$work#<work>#"
} > "$out/BUILD.txt"
ls -l "$out"
