# 지원 포맷

| 종류 | 확장자 | 방법 |
|---|---|---|
| 일반 이미지 | jpg jpeg jfif png apng gif webp bmp tif tiff tga ico pnm qoi dds hdr exr | `image` 크레이트. JPEG는 libjpeg-turbo(SIMD, 화면용은 디코딩 단계에서 축소), CMYK·무손실·손상된 JPEG는 zune-jpeg |
| JPEG XL | jxl | jxl-oxide (MIT OR Apache-2.0, 순수 Rust). 손실·무손실·투명·흑백·애니메이션, 넓은 색역·ICC는 sRGB로 변환(moxcms), Exif 정보 표시. JPEG보다 느림 — 12MP 한 장에 2코어 서버 약 0.8초 (미리 읽기가 가려 줌) |
| AVIF | avif | AV1 디코더는 rav1d (BSD-2-Clause, dav1d를 Rust로 옮긴 것), HEIF 컨테이너는 직접 읽음(`core/avif.rs`). 8·10·12비트, 4:2:0·4:2:2·4:4:4·흑백, 투명, 타일 격자(grid), 회전·뒤집기(irot·imir), CICP 색(Display P3·BT.2020 → sRGB)·ICC, Exif. 12MP 한 장 약 0.37초(2코어 서버). 움직이는 AVIF는 대표 정지 화면만, HDR(PQ·HLG)은 톤 매핑 없이 |
| HEIC | heic heif | **Windows에 설치된 코덱(WIC)으로** 디코딩 — Microsoft Store의 "HEIF 이미지 확장"+"HEVC 비디오 확장"이 필요(없으면 그렇게 안내). exe에는 HEVC 디코더가 없음(특허·LGPL). 회전·색 프로필(아이폰의 Display P3)·Exif는 AVIF와 같은 HEIF 파서로 파일에서 직접 읽음 |
| SVG | svg | resvg (Apache-2.0 OR MIT). 보이는 크기로 그려서 확대해도 선명 (원본 화질은 긴 변 2048px 이상) |
| Photoshop | psd | psd 크레이트 (MIT OR Apache-2.0). 파일에 저장된 **합성 이미지**만 — 레이어는 보지 않음. "호환성 최대화"를 끄고 저장한 PSD는 합성 이미지가 비어 있을 수 있음 |
| 카메라 RAW | cr2 cr3 crw nef nrw arw srf sr2 dng raf orf rw2 pef srw rwl 3fr iiq x3f erf mrw | 카메라가 넣어 둔 **내장 JPEG 미리보기** 중 가장 큰 것 (대부분 원본 크기), RAW의 EXIF 회전 적용. RAW 현상은 하지 않음 |
| 동영상 | mp4 m4v mov 3gp 3g2 wmv asf avi mkv webm mpg mpeg mts m2ts · 코덱 팩으로 flv f4v vob rm rmvb ogv mxf divx m2v | **Windows에 설치된 코덱(Media Foundation)으로** 재생 — 아래 "동영상" 참고. `.ts`는 TypeScript 파일과 겹쳐서 제외 |
| 압축파일 | zip cbz | 풀지 않고 폴더처럼 ([PROGRESS](PROGRESS.md) M25) |

## 동영상

exe에는 동영상 디코더가 없고, Windows가 재생할 수 있는 것을 재생함(HEIC와 같은 원칙 — 특허·LGPL).

- H.264·AAC(MP4·MOV)와 WMV는 Windows 기본 코덱. **HEVC·AV1·VP9은 Microsoft Store의 확장이 필요**할 수 있고, 없으면 어떤 확장이 필요한지 안내
- 첫 화면과 썸네일은 소스 리더로 한 프레임만 읽음 — 파일 전체를 메모리에 올리지 않음
- 재생은 미디어 엔진(`IMFMediaEngine`)이 소리와 화면을 맞추고, 완성된 프레임을 화면 크기로 받아 그림. 그래픽카드를 쓸 수 없으면 메모리에서 그림
- Windows N·KN 에디션에는 Media Foundation이 없음 → DLL을 필요할 때 불러와서 뷰어는 그대로 켜지고, 동영상에서만 "Media Feature Pack 필요" 안내
- 압축파일 안의 동영상은 목록에 나오지 않음. 두 쪽·웹툰 보기와 비교에서는 재생하지 않고 첫 화면만
- Windows 재생에서 실제 HEVC 영상, HDR 영상의 색은 사람이 확인해야 함(테스트는 Windows 인코더로 만든 H.264)

### 코덱 팩 (선택 설치)

Windows가 못 여는 동영상을 위한 DLL 하나(압축 약 7MB, 설치 약 22MB). exe에는 들어가지 않고 `F5` → Windows → `7`에서 받거나 지움. 내용과 라이선스는 [codec-pack/README.md](../codec-pack/README.md).

- 순서: 먼저 Windows. 그림을 못 열거나 **소리를 못 푸는** 파일(DTS 등)만 코덱 팩이 재생
- 영상: HEVC·H.264·AV1·VP8/9·MPEG-1/2/4·DivX/Xvid·WMV·FLV·RealVideo·Theora·ProRes·DNxHD·DV·MJPEG·FFV1 등. 소리: AAC·MP3·AC-3/E-AC-3·DTS·TrueHD·Opus·Vorbis·FLAC 등. H.266(VVC)과 자막은 없음
- 인터레이스 영상(DVD·캠코더)은 디인터레이스, HDR(PQ·HLG)은 일반 화면 밝기로 톤매핑
- 디코딩은 CPU로(그래픽 카드 디코더를 쓰지 않음). 12스레드 PC에서 4K60 10비트 HEVC가 초당 59.8프레임, 4K HDR은 색 변환이 느려 1440p 화면에서 초당 약 40프레임까지
- **특허:** HEVC 등은 특허 풀 대상. 소유자가 알고 포함하기로 결정함(2026-12-27)

## HEIC / AVIF 검토

**AVIF — 2026-11-25 지원.** 처음 검토 때 막혔던 두 가지가 풀림
- 컨테이너: `image` 크레이트가 쓰는 `mp4parse`는 MPL-2.0 → HEIF 상자(meta·iinf·iloc·iprp·iref·idat)를 직접 읽는 파서를 씀(약 400줄)
- AV1 디코더: dav1d(C, meson 빌드) 대신 **rav1d**(BSD-2-Clause, 같은 코드의 Rust 판). x86 어셈블리에 NASM이 필요한데 libjpeg-turbo 때문에 이미 갖춤. AV1은 로열티 없음
- 주의: rav1d 1.1은 일부 손상 파일에서 C 함수 경계 안에서 패닉하는데 이건 잡을 수 없어 **앱이 꺼짐**. 디코더를 프레임 문맥 2개 이상으로 설정하면 그 경로를 타지 않음(깨진 파일 432건을 하나씩 따로 실행해 0건 확인). 그 위에 OBU 구조·시퀀스 헤더를 미리 확인

**HEIC — 2026-11-25, Windows 코덱으로 지원.** 디코더를 exe에 넣지 않는 이유

| | 디코더 | 걸림돌 |
|---|---|---|
| HEIC (아이폰) | libheif + libde265 | 둘 다 **LGPL** — 정적 링크로 단일 exe를 만들 수 없음. HEVC는 **특허 풀**(MPEG LA·Access Advance) 대상이라 배포자가 로열티 문제를 질 수 있음. 순수 Rust HEVC 디코더(`heic-decoder` 등)도 특허 문제는 같음 |

그래서 픽셀은 **Windows 이미징 구성 요소(WIC)** 가 사용자의 코덱으로 디코딩(`platform/wic.rs`), 회전(irot·imir·clap)·ICC·Exif는 우리 HEIF 파서가 읽음. WIC가 이미 돌린 픽셀을 주면(가로세로가 저장 크기와 뒤바뀌어 있으면) 다시 돌리지 않음. CI(Windows Server)에는 HEIF 확장이 없어서 WIC 경로는 PNG로 확인하고, 실제 HEIC는 사람이 확인

코덱이 없는 PC에서는 아이폰 설정 → 카메라 → 포맷 → "높은 호환성"(JPEG)이나, 사진을 옮길 때 자동 변환을 쓰는 것을 안내.
