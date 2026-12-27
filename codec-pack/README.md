# muud view codec pack

An optional download for [muud view](https://github.com/recall2300/muud-view): one DLL that plays the videos Windows has no codecs for (HEVC without Microsoft's extension, FLV, DVD files, RealVideo, ProRes, old AVI codecs, DTS sound and so on). The viewer itself contains none of it and works without it.

Install and remove it in the app: `F5` → Windows → `7`. By hand: put `muud-codecs.dll` into `%LOCALAPPDATA%\muud-view\codecs\1\` (portable: `muud-view-data\codecs\1\`).

## Licences

`muud-codecs.dll` as a whole is under the **GNU LGPL 2.1 or later**, because it contains [FFmpeg](https://ffmpeg.org). FFmpeg is a project of its own; muud view is not endorsed by it.

| Part | Licence |
|---|---|
| FFmpeg, unmodified, built without its GPL and nonfree parts | LGPL 2.1 or later (`LICENSE-FFmpeg-LGPL-2.1.txt`) |
| dav1d (AV1) | BSD-2-Clause |
| zlib | zlib |
| GCC runtime | GPL 3 with the runtime library exception |
| `shim.c`, `build.sh` | MIT, like muud view |

The FFmpeg source it was built from is attached to the same release. `BUILD.txt` lists versions and options. To use a changed FFmpeg, run `build.sh` with it and replace the DLL; the app checks only the interface version (`mc_abi`), and you may study and change the DLL for your own use, including by reverse engineering.

**Patents.** Some of these formats, HEVC above all, are covered by patents in some countries. The licences above give no rights to those patents.

## Building

In an [MSYS2](https://www.msys2.org) UCRT64 shell:

```
pacman -S make diffutils mingw-w64-ucrt-x86_64-{gcc,nasm,pkgconf,zlib,dav1d}
./build.sh work        # result in work/out
```

Tests, from the repository: `MUUD_CODECS_DLL=<path to the DLL> cargo test codec_pack`

`decoders.txt`, `demuxers.txt` and `parsers.txt` say what goes in. No encoders and no network code.

## Releasing

The Codec pack workflow publishes `codecs-<VERSION>` when `VERSION` on `main` has no release yet. Raise `VERSION` together with `VERSION` in `src/core/codec_pack.rs`; raise the interface number (`MC_ABI` and `ABI`) when `shim.c`'s functions change. Publish the pack before the app version that needs it.
