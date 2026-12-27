//! Video through Windows Media Foundation, with the codecs installed in
//! Windows: muud view carries no video decoder of its own (HEVC is under
//! patent pools, the usual libraries are LGPL/GPL). What Windows cannot play
//! goes to the codec pack, if the user installed it (`super::codec_pack`).
//!
//! - [`poster`] reads one frame and the facts about a file (first picture,
//!   thumbnails) without loading the file into memory.
//! - [`Player`] plays a file on its own thread. Windows' media engine keeps
//!   sound and picture together; we collect the finished frames.
//!
//! The Media Foundation DLLs are loaded when first needed, not linked:
//! the N and KN editions of Windows do not have them, and a linked DLL that
//! is missing would keep the whole viewer from starting.

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, ColorImage};

use crate::core::decode::Orientation;
use crate::core::video::VideoInfo;

/// One frame of a video and what is known about the file.
pub struct Poster {
    /// As stored; turn by `orientation` to look upright.
    pub image: ColorImage,
    /// Upright size on screen (after orientation and pixel shape).
    pub width: u32,
    pub height: u32,
    pub orientation: Orientation,
    pub info: VideoInfo,
}

/// Which frame [`poster`] takes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum At {
    /// The first one, where playback starts.
    Start,
    /// A little into the video: the first frame is often black.
    Inside,
}

/// Where playback stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// Seconds.
    pub position: f64,
    /// Seconds; 0 until known.
    pub duration: f64,
    pub paused: bool,
    pub ended: bool,
    pub error: Option<String>,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) enum Command {
    Play,
    Pause,
    Seek(f64),
    Volume(f32, bool),
    /// Size of the frames to hand out, in pixels.
    Size([usize; 2]),
    Quit,
}

#[derive(Default)]
pub(super) struct Shared {
    pub state: State,
    pub frame: Option<ColorImage>,
}

/// A playing video. Dropping it stops the playback in the background.
pub struct Player {
    tx: Sender<Command>,
    shared: Arc<Mutex<Shared>>,
    thread: Option<std::thread::JoinHandle<()>>,
    size: [usize; 2],
}

impl Player {
    /// Starts playing `path`, handing out frames of `size` pixels. `pack`:
    /// with the codec pack instead of Windows (see `VideoInfo::pack`).
    pub fn open(
        path: &Path,
        pack: bool,
        ctx: egui::Context,
        size: [usize; 2],
        volume: f32,
        muted: bool,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (path, out) = (path.to_path_buf(), shared.clone());
        let thread = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                let result = crate::core::guard::catch("video player", || {
                    play(&path, pack, &ctx, &rx, &out, size, volume, muted)
                });
                if let Err(e) = result {
                    crate::core::log::error(&format!("play {}: {e}", path.display()));
                    out.lock().unwrap().state.error = Some(e);
                }
                ctx.request_repaint();
            })
            .ok();
        Self {
            tx,
            shared,
            thread,
            size,
        }
    }

    fn send(&self, c: Command) {
        // The thread is gone only after an error, which `state` reports.
        let _ = self.tx.send(c);
    }

    pub fn play(&self) {
        self.send(Command::Play);
    }

    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    pub fn seek(&self, seconds: f64) {
        self.send(Command::Seek(seconds));
    }

    pub fn set_volume(&self, volume: f32, muted: bool) {
        self.send(Command::Volume(volume, muted));
    }

    pub fn set_size(&mut self, size: [usize; 2]) {
        if self.size != size {
            self.size = size;
            self.send(Command::Size(size));
        }
    }

    pub fn state(&self) -> State {
        self.shared.lock().unwrap().state.clone()
    }

    /// The newest frame, if there is one that was not taken yet.
    pub fn take_frame(&self) -> Option<ColorImage> {
        self.shared.lock().unwrap().frame.take()
    }

    /// Stops and waits until the file is let go, so it can be moved,
    /// renamed or deleted.
    pub fn close(mut self) {
        self.send(Command::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.send(Command::Quit);
    }
}

/// Reads one frame of `path`, at its stored size.
pub fn poster(path: &Path, at: At) -> Result<Poster, String> {
    #[cfg(windows)]
    {
        use super::codec_pack;
        let pack = codec_pack::available();
        // The sound matters only where the pack could do better.
        match mf::poster(path, at, pack && at == At::Start) {
            Ok((p, true)) => Ok(p),
            // Windows has the picture but not the sound.
            Ok((p, false)) => Ok(codec_pack::poster(path, at).unwrap_or(p)),
            // Damaged files and unknown kinds look the same from here.
            Err(e) if !pack && path.exists() && !e.contains("codec pack") => {
                Err(format!("{e}; the codec pack may (F5 → Windows)"))
            }
            Err(e) if !pack => Err(e),
            Err(e) => codec_pack::poster(path, at).map_err(|p| {
                crate::core::log::info(&format!("Windows: {e}; codec pack: {p}"));
                p
            }),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, at);
        Err("video needs Windows".into())
    }
}

#[allow(clippy::too_many_arguments)]
fn play(
    path: &Path,
    pack: bool,
    ctx: &egui::Context,
    rx: &Receiver<Command>,
    out: &Mutex<Shared>,
    size: [usize; 2],
    volume: f32,
    muted: bool,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        use super::codec_pack;
        if pack {
            return codec_pack::play(path, ctx, rx, out, size, volume, muted);
        }
        let e = match mf::play(path, ctx, rx, out, size, volume, muted) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        // Windows showed the first frame but does not play it.
        if out.lock().unwrap().state.position > 0.0 || !codec_pack::available() {
            return Err(e);
        }
        crate::core::log::info(&format!("Windows: {e}; trying the codec pack"));
        codec_pack::play(path, ctx, rx, out, size, volume, muted)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, pack, ctx, rx, out, size, volume, muted);
        let _ = Duration::ZERO;
        Err("video needs Windows".into())
    }
}

/// Windows pixels (B, G, R, unused) to opaque RGBA, row by row.
#[cfg_attr(not(windows), allow(dead_code))]
fn bgrx_rows(src: &[u8], stride: usize, size: [usize; 2]) -> ColorImage {
    let [w, h] = size;
    let mut px = vec![egui::Color32::BLACK; w * h];
    for (row, out) in src.chunks(stride).zip(px.chunks_exact_mut(w)) {
        for (s, d) in row.chunks_exact(4).zip(out) {
            *d = egui::Color32::from_rgb(s[2], s[1], s[0]);
        }
    }
    ColorImage::new(size, px)
}

#[cfg(windows)]
pub(super) use mf::{keep_awake, next};

#[cfg(windows)]
mod mf {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::OnceLock;

    use windows::core::{implement, s, w, Interface, BSTR, HRESULT, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{HMODULE, RECT, S_OK};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGR, IWICBitmap, IWICImagingFactory,
        WICBitmapCacheOnDemand,
    };
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::System::Variant::{VT_I8, VT_UI8};

    /// Largest frame accepted (pixels), against hostile sizes.
    const MAX_PIXELS: u64 = 1 << 27;
    /// Media Foundation counts time in 100 ns.
    const TICKS: f64 = 10_000_000.0;
    /// How often the player looks for a new frame.
    const TICK: Duration = Duration::from_millis(4);

    type Raw = *mut core::ffi::c_void;

    /// The Media Foundation functions we call (see the module comment).
    struct Api {
        create_attributes: unsafe extern "system" fn(*mut Raw, u32) -> HRESULT,
        create_media_type: unsafe extern "system" fn(*mut Raw) -> HRESULT,
        create_file: unsafe extern "system" fn(i32, i32, i32, PCWSTR, *mut Raw) -> HRESULT,
        create_device_manager: unsafe extern "system" fn(*mut u32, *mut Raw) -> HRESULT,
        create_reader: unsafe extern "system" fn(Raw, Raw, *mut Raw) -> HRESULT,
    }

    fn text(e: windows::core::Error) -> String {
        format!("Windows could not play this file ({e})")
    }

    /// The function `name` of a DLL as the function pointer type `F`.
    ///
    /// # Safety
    /// `F` must be the documented signature of that function.
    unsafe fn function<F: Copy>(dll: HMODULE, name: PCSTR) -> Option<F> {
        let f = GetProcAddress(dll, name)?;
        assert_eq!(std::mem::size_of::<F>(), std::mem::size_of_val(&f));
        Some(std::mem::transmute_copy(&f))
    }

    fn load_api() -> Option<Result<Api, String>> {
        // SAFETY: system DLLs by name; the types are the documented
        // signatures.
        unsafe {
            let load = |name| LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok();
            let plat = load(w!("mfplat.dll"))?;
            let rw = load(w!("mfreadwrite.dll"))?;
            let startup: unsafe extern "system" fn(u32, u32) -> HRESULT =
                function(plat, s!("MFStartup"))?;
            let api = Api {
                create_attributes: function(plat, s!("MFCreateAttributes"))?,
                create_media_type: function(plat, s!("MFCreateMediaType"))?,
                create_file: function(plat, s!("MFCreateFile"))?,
                create_device_manager: function(plat, s!("MFCreateDXGIDeviceManager"))?,
                create_reader: function(rw, s!("MFCreateSourceReaderFromByteStream"))?,
            };
            // Once for the life of the app.
            Some(match startup(MF_VERSION, MFSTARTUP_FULL).ok() {
                Ok(()) => Ok(api),
                Err(e) => Err(text(e)),
            })
        }
    }
    /// Media Foundation, started, with COM ready on this thread.
    fn api() -> Result<&'static Api, String> {
        thread_local! {
            // Never undone: a thread that already has COM keeps its mode.
            static COM: () = {
                // SAFETY: plain COM initialisation for this thread.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            };
        }
        COM.with(|_| {});
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        API.get_or_init(|| {
            load_api().unwrap_or_else(|| {
                Err("video needs the Media Feature Pack (Windows N and KN editions)".into())
            })
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    /// Calls a "create" function and wraps what it returns.
    ///
    /// # Safety
    /// `f` must hand back an owned pointer to a `T` when it succeeds.
    unsafe fn made<T: Interface>(f: impl FnOnce(*mut Raw) -> HRESULT) -> Result<T, String> {
        let mut p: Raw = std::ptr::null_mut();
        f(&mut p).ok().map_err(text)?;
        if p.is_null() {
            return Err("Windows returned nothing".into());
        }
        Ok(T::from_raw(p))
    }

    impl Api {
        fn attributes(&self) -> Result<IMFAttributes, String> {
            // SAFETY: documented to return an IMFAttributes.
            unsafe { made(|p| (self.create_attributes)(p, 4)) }
        }

        /// The file as a stream. Opening it ourselves (instead of giving
        /// Windows an address) keeps names with `#` or `%` working.
        fn open(&self, path: &Path) -> Result<IMFByteStream, String> {
            let wide = plain_path(path);
            // SAFETY: a NUL-terminated name, alive for the call.
            unsafe {
                made(|p| {
                    (self.create_file)(
                        MF_ACCESSMODE_READ.0,
                        MF_OPENMODE_FAIL_IF_NOT_EXIST.0,
                        MF_FILEFLAGS_NONE.0,
                        PCWSTR(wide.as_ptr()),
                        p,
                    )
                })
            }
        }
    }

    /// `path` for Windows' media code, NUL-terminated and without the `\\?\`
    /// that `canonicalize` adds.
    fn plain_path(path: &Path) -> Vec<u16> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        let unc: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
        let long: Vec<u16> = r"\\?\".encode_utf16().collect();
        let mut out = if let Some(rest) = wide.strip_prefix(&unc[..]) {
            let mut v: Vec<u16> = r"\\".encode_utf16().collect();
            v.extend_from_slice(rest);
            v
        } else {
            wide.strip_prefix(&long[..]).unwrap_or(&wide).to_vec()
        };
        out.push(0);
        out
    }

    /// Closes the file however the function ends.
    struct Open(IMFByteStream);

    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: a stream we opened.
            let _ = unsafe { self.0.Close() };
        }
    }

    fn time(t: i64) -> PROPVARIANT {
        let mut v = PROPVARIANT::default();
        // SAFETY: writing the tag and the matching union member.
        unsafe {
            (*v.Anonymous.Anonymous).vt = VT_I8;
            (*v.Anonymous.Anonymous).Anonymous.hVal = t;
        }
        v
    }

    /// Two 32-bit numbers packed in one attribute (sizes, ratios).
    fn pair(t: &IMFMediaType, key: &windows::core::GUID) -> Option<(u32, u32)> {
        // SAFETY: reading an attribute.
        let v = unsafe { t.GetUINT64(key) }.ok()?;
        Some(((v >> 32) as u32, v as u32))
    }

    /// Also tells whether Windows can play the sound (asked only with `check`).
    pub fn poster(path: &Path, at: At, check: bool) -> Result<(Poster, bool), String> {
        let api = api()?;
        let file = Open(api.open(path)?);
        const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        // SAFETY: COM calls on interfaces we hold; buffers are locked while
        // they are read, and their lengths are checked.
        unsafe {
            let attr = api.attributes()?;
            // Lets the reader convert the decoder's YUV to RGB.
            attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(text)?;
            let mut unknown = false;
            let reader: IMFSourceReader =
                made(
                    |p| match (api.create_reader)(file.0.as_raw(), attr.as_raw(), p) {
                        MF_E_UNSUPPORTED_BYTESTREAM_TYPE => {
                            unknown = true;
                            MF_E_UNSUPPORTED_BYTESTREAM_TYPE
                        }
                        r => r,
                    },
                )
                .map_err(|e| {
                    if unknown {
                        "Windows cannot play this kind of video".into()
                    } else {
                        e
                    }
                })?;
            let sound = !check || can_hear(api, &reader);
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            reader
                .SetStreamSelection(VIDEO, true)
                .map_err(|_| "no picture in this file".to_string())?;
            let native = reader.GetNativeMediaType(VIDEO, 0).map_err(text)?;
            let codec = native
                .GetGUID(&MF_MT_SUBTYPE)
                .map(|g| crate::core::video::codec_name(g.data1))
                .unwrap_or_default();
            let fps = pair(&native, &MF_MT_FRAME_RATE)
                .filter(|r| r.1 > 0)
                .map_or(0.0, |(n, d)| n as f64 / d as f64);
            let turns = native.GetUINT32(&MF_MT_VIDEO_ROTATION).unwrap_or(0) / 90 % 4;

            let rgb: IMFMediaType = made(|p| (api.create_media_type)(p))?;
            rgb.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(text)?;
            rgb.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                .map_err(text)?;
            reader.SetCurrentMediaType(VIDEO, None, &rgb).map_err(|e| {
                if e.code() == MF_E_TOPO_CODEC_NOT_FOUND || e.code() == MF_E_INVALIDMEDIATYPE {
                    crate::core::video::missing_codec(&codec)
                } else {
                    text(e)
                }
            })?;

            let ticks = reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
                .ok()
                .filter(|v| v.Anonymous.Anonymous.vt == VT_UI8)
                .map_or(0, |v| v.Anonymous.Anonymous.Anonymous.uhVal);
            let duration = Duration::from_secs_f64(ticks as f64 / TICKS);
            if at == At::Inside {
                let t = (ticks / 10).min(TICKS as u64) as i64;
                // A file that cannot seek still has a first frame.
                let _ = reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &time(t));
            }

            let mut sample: Option<IMFSample> = None;
            // A stream may start with "nothing yet" answers.
            for _ in 0..1000 {
                let mut flags = 0u32;
                reader
                    .ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .map_err(text)?;
                if sample.is_some()
                    || flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32
                        != 0
                {
                    break;
                }
            }
            let sample = sample.ok_or("no picture in this file")?;

            // Asked after reading: decoders correct the size with the first frame.
            let kind = reader.GetCurrentMediaType(VIDEO).map_err(text)?;
            let (fw, fh) = pair(&kind, &MF_MT_FRAME_SIZE).ok_or("no picture size")?;
            if fw == 0 || fh == 0 || fw as u64 * fh as u64 > MAX_PIXELS {
                return Err("picture too large".into());
            }
            let (fw, fh) = (fw as usize, fh as usize);
            let stride = kind
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map_or(fw as i64 * 4, |s| s as i32 as i64);
            let row = stride.unsigned_abs() as usize;
            let buffer = sample.ConvertToContiguousBuffer().map_err(text)?;
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut len)).map_err(text)?;
            let image = if row < fw * 4 || data.is_null() || (len as usize) < row * fh {
                None
            } else {
                Some(bgrx_rows(
                    std::slice::from_raw_parts(data, row * fh),
                    row,
                    [fw, fh],
                ))
            };
            let _ = buffer.Unlock();
            let mut image = image.ok_or("damaged picture")?;
            if stride < 0 {
                // Stored bottom row first.
                let px = image.pixels.chunks_exact(fw).rev().flatten().copied();
                image = ColorImage::new([fw, fh], px.collect());
            }
            // Decoders work in blocks of 16: 1080 rows come as 1088.
            let mut area = [0u8; std::mem::size_of::<MFVideoArea>()];
            if kind
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None)
                .is_ok()
            {
                let a: MFVideoArea = std::mem::transmute(area);
                image = crop(
                    image,
                    [a.OffsetX.value, a.OffsetY.value].map(|v| v.max(0) as usize),
                    [a.Area.cx, a.Area.cy].map(|v| v.max(0) as usize),
                );
            }

            // Old camcorders store pixels that are not square.
            let [w, h] = image.size;
            let (px, py) = pair(&kind, &MF_MT_PIXEL_ASPECT_RATIO)
                .filter(|r| r.0 > 0 && r.1 > 0)
                .unwrap_or((1, 1));
            let shown_w = (w as f64 * px as f64 / py as f64).round().max(1.0) as u32;
            // The quarter turns, clockwise, that make the picture upright
            // (checked against the MP4 matrix in the tests).
            let orientation = Orientation {
                turns: turns as u8,
                flip: false,
            };
            let (width, height) = if orientation.swaps_axes() {
                (h as u32, shown_w)
            } else {
                (shown_w, h as u32)
            };
            let info = VideoInfo {
                duration,
                codec,
                fps,
                pack: false,
            };
            let poster = Poster {
                image,
                width,
                height,
                orientation,
                info,
            };
            Ok((poster, sound))
        }
    }

    /// Whether Windows can decode the sound; true when there is none.
    fn can_hear(api: &Api, reader: &IMFSourceReader) -> bool {
        const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        // SAFETY: COM calls on interfaces we hold.
        unsafe {
            if reader.GetNativeMediaType(AUDIO, 0).is_err() {
                return true;
            }
            let _ = reader.SetStreamSelection(AUDIO, true);
            made::<IMFMediaType>(|p| (api.create_media_type)(p)).is_ok_and(|pcm| {
                pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).is_ok()
                    && pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).is_ok()
                    && reader.SetCurrentMediaType(AUDIO, None, &pcm).is_ok()
            })
        }
    }

    fn crop(img: ColorImage, [x, y]: [usize; 2], [w, h]: [usize; 2]) -> ColorImage {
        let [iw, ih] = img.size;
        if w == 0 || h == 0 || x + w > iw || y + h > ih || [w, h] == [iw, ih] {
            return img;
        }
        let mut px = Vec::with_capacity(w * h);
        for r in y..y + h {
            px.extend_from_slice(&img.pixels[r * iw + x..r * iw + x + w]);
        }
        ColorImage::new([w, h], px)
    }

    /// What the media engine told us from its own threads.
    #[derive(Default)]
    struct Events {
        failed: AtomicBool,
        code: AtomicU32,
    }

    #[implement(IMFMediaEngineNotify)]
    struct Notify(Arc<Events>);

    impl IMFMediaEngineNotify_Impl for Notify_Impl {
        fn EventNotify(&self, event: u32, _: usize, param2: u32) -> windows::core::Result<()> {
            if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
                self.0.code.store(param2, Ordering::Relaxed);
                self.0.failed.store(true, Ordering::Release);
            }
            Ok(())
        }
    }

    /// Where finished frames are drawn and read back from.
    enum Target {
        Gpu {
            device: ID3D11Device,
            context: ID3D11DeviceContext,
            /// Drawn into, copied to, and their size.
            textures: Option<(ID3D11Texture2D, ID3D11Texture2D, [usize; 2])>,
            _manager: IMFDXGIDeviceManager,
        },
        /// No usable graphics driver: Windows draws in memory.
        Memory {
            factory: IWICImagingFactory,
            bitmap: Option<(IWICBitmap, [usize; 2])>,
        },
    }

    impl Target {
        fn gpu(api: &Api) -> Result<Self, String> {
            // SAFETY: creating a device and handing it to a new manager.
            unsafe {
                let (mut device, mut context) = (None, None);
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(text)?;
                let device: ID3D11Device = device.ok_or("no device")?;
                let context: ID3D11DeviceContext = context.ok_or("no device")?;
                // The engine decodes on its own threads with this device.
                let shared: ID3D11Multithread = device.cast().map_err(text)?;
                let _ = shared.SetMultithreadProtected(true);
                let mut token = 0u32;
                let manager: IMFDXGIDeviceManager =
                    made(|p| (api.create_device_manager)(&mut token, p))?;
                manager.ResetDevice(&device, token).map_err(text)?;
                Ok(Self::Gpu {
                    device,
                    context,
                    textures: None,
                    _manager: manager,
                })
            }
        }

        fn memory() -> Result<Self, String> {
            // SAFETY: plain object creation.
            let factory = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(text)?
            };
            Ok(Self::Memory {
                factory,
                bitmap: None,
            })
        }

        /// The engine's current frame, scaled to `size`.
        fn read(
            &mut self,
            engine: &IMFMediaEngine,
            size: [usize; 2],
        ) -> windows::core::Result<ColorImage> {
            let [w, h] = size;
            let whole = RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            // SAFETY: the surfaces have the size given to the engine; mapped
            // memory is read within its rows and unmapped again.
            unsafe {
                match self {
                    Self::Gpu {
                        device,
                        context,
                        textures,
                        ..
                    } => {
                        if textures.as_ref().map(|t| t.2) != Some(size) {
                            let drawn = D3D11_TEXTURE2D_DESC {
                                Width: w as u32,
                                Height: h as u32,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Usage: D3D11_USAGE_DEFAULT,
                                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                                CPUAccessFlags: 0,
                                MiscFlags: 0,
                            };
                            let copied = D3D11_TEXTURE2D_DESC {
                                Usage: D3D11_USAGE_STAGING,
                                BindFlags: 0,
                                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                                ..drawn
                            };
                            let (mut a, mut b) = (None, None);
                            device.CreateTexture2D(&drawn, None, Some(&mut a))?;
                            device.CreateTexture2D(&copied, None, Some(&mut b))?;
                            *textures = a.zip(b).map(|(a, b)| (a, b, size));
                        }
                        let (drawn, copied, _) = textures.as_ref().expect("created above");
                        engine.TransferVideoFrame(drawn, None, &whole, None)?;
                        context.CopyResource(copied, drawn);
                        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                        context.Map(copied, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                        let row = m.RowPitch as usize;
                        let bytes =
                            std::slice::from_raw_parts(m.pData.cast::<u8>(), row * (h - 1) + w * 4);
                        let img = bgrx_rows(bytes, row, size);
                        context.Unmap(copied, 0);
                        Ok(img)
                    }
                    Self::Memory { factory, bitmap } => {
                        if bitmap.as_ref().map(|b| b.1) != Some(size) {
                            let b = factory.CreateBitmap(
                                w as u32,
                                h as u32,
                                &GUID_WICPixelFormat32bppBGR,
                                WICBitmapCacheOnDemand,
                            )?;
                            *bitmap = Some((b, size));
                        }
                        let (b, _) = bitmap.as_ref().expect("created above");
                        engine.TransferVideoFrame(b, None, &whole, None)?;
                        let mut bytes = vec![0u8; w * h * 4];
                        b.CopyPixels(std::ptr::null(), w as u32 * 4, &mut bytes)?;
                        Ok(bgrx_rows(&bytes, w * 4, size))
                    }
                }
            }
        }
    }

    /// Shuts the engine down however playback ends.
    struct Engine(IMFMediaEngine);

    impl Drop for Engine {
        fn drop(&mut self) {
            // SAFETY: an engine we created.
            let _ = unsafe { self.0.Shutdown() };
        }
    }

    /// How a playback attempt went.
    enum Outcome {
        Quit,
        /// Failed before showing anything: worth trying another way.
        NotStarted(String),
        Broken(String),
    }

    pub fn play(
        path: &Path,
        ctx: &egui::Context,
        rx: &Receiver<Command>,
        out: &Mutex<Shared>,
        size: [usize; 2],
        volume: f32,
        muted: bool,
    ) -> Result<(), String> {
        let mut wish = Wish {
            size,
            volume,
            muted,
            paused: false,
            seek: None,
        };
        // Graphics card; without it; and without sound (no audio device).
        let mut error = String::new();
        for (gpu, silent) in [(true, false), (false, false), (true, true), (false, true)] {
            match attempt(path, ctx, rx, out, &mut wish, gpu, silent)? {
                Outcome::Quit => return Ok(()),
                Outcome::Broken(e) => return Err(e),
                Outcome::NotStarted(e) => {
                    crate::core::log::info(&format!("video (gpu {gpu}, silent {silent}): {e}"));
                    error = e;
                }
            }
        }
        Err(error)
    }

    /// What the user asked for, kept across attempts.
    struct Wish {
        size: [usize; 2],
        volume: f32,
        muted: bool,
        paused: bool,
        seek: Option<f64>,
    }

    fn attempt(
        path: &Path,
        ctx: &egui::Context,
        rx: &Receiver<Command>,
        out: &Mutex<Shared>,
        wish: &mut Wish,
        gpu: bool,
        silent: bool,
    ) -> Result<Outcome, String> {
        let api = api()?;
        let mut target = match if gpu {
            Target::gpu(api)
        } else {
            Target::memory()
        } {
            Ok(t) => t,
            Err(e) => return Ok(Outcome::NotStarted(e)),
        };
        // Declared first: closed after the engine is shut down.
        let file = Open(api.open(path)?);
        let events = Arc::new(Events::default());
        // SAFETY: COM calls on interfaces we hold.
        let engine = unsafe {
            let attr = api.attributes()?;
            let notify: IMFMediaEngineNotify = Notify(events.clone()).into();
            attr.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)
                .map_err(text)?;
            attr.SetUINT32(
                &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
            )
            .map_err(text)?;
            if let Target::Gpu { _manager, .. } = &target {
                attr.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, _manager)
                    .map_err(text)?;
            }
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(text)?;
            let flags = if silent {
                MF_MEDIA_ENGINE_FORCEMUTE.0 as u32
            } else {
                0
            };
            match factory.CreateInstance(flags, &attr) {
                Ok(e) => Engine(e),
                Err(e) => return Ok(Outcome::NotStarted(text(e))),
            }
        };
        let e = &engine.0;
        // SAFETY: as above, all on this thread.
        unsafe {
            let ex: IMFMediaEngineEx = e.cast().map_err(text)?;
            let name = plain_path(path);
            let url = BSTR::from_wide(&name[..name.len() - 1]);
            if let Err(err) = ex.SetSourceFromByteStream(&file.0, &url) {
                return Ok(Outcome::NotStarted(text(err)));
            }
            let _ = e.SetVolume(wish.volume as f64);
            let _ = e.SetMuted(wish.muted);
            if !wish.paused {
                let _ = e.Play();
            }
        }

        let mut started = false;
        let mut redraw = false;
        let mut awake = false;
        loop {
            while let Some(c) = next(rx, wish.paused && started) {
                // SAFETY: as above.
                unsafe {
                    match c {
                        Command::Quit => {
                            keep_awake(&mut awake, false);
                            return Ok(Outcome::Quit);
                        }
                        Command::Play => {
                            wish.paused = false;
                            let _ = e.Play();
                        }
                        Command::Pause => {
                            wish.paused = true;
                            let _ = e.Pause();
                        }
                        Command::Seek(t) => wish.seek = Some(t),
                        Command::Volume(v, m) => {
                            (wish.volume, wish.muted) = (v, m);
                            let _ = e.SetVolume(v as f64);
                            let _ = e.SetMuted(m);
                        }
                        Command::Size(s) => {
                            wish.size = s;
                            redraw = true;
                        }
                    }
                }
            }
            if events.failed.load(Ordering::Acquire) {
                let code = HRESULT(events.code.load(Ordering::Relaxed) as i32);
                let msg = text(windows::core::Error::from_hresult(code));
                keep_awake(&mut awake, false);
                return Ok(if started {
                    Outcome::Broken(msg)
                } else {
                    Outcome::NotStarted(msg)
                });
            }
            // SAFETY: as above; `pts` is a valid place for the answer.
            let (fresh, state) = unsafe {
                let ready = e.GetReadyState() as i32 >= MF_MEDIA_ENGINE_READY_HAVE_METADATA.0;
                if ready {
                    if let Some(t) = wish.seek.take() {
                        let _ = e.SetCurrentTime(t);
                    }
                }
                // Raw call: "no new frame" is a success code too.
                let mut pts = 0i64;
                let hr = (Interface::vtable(e).OnVideoStreamTick)(e.as_raw(), &mut pts);
                let duration = e.GetDuration();
                let state = State {
                    position: e.GetCurrentTime().max(0.0),
                    duration: if duration.is_finite() {
                        duration.max(0.0)
                    } else {
                        0.0
                    },
                    paused: wish.paused,
                    ended: e.IsEnded().as_bool(),
                    error: None,
                };
                (hr == S_OK, state)
            };
            keep_awake(&mut awake, started && !state.paused && !state.ended);
            let frame = if fresh || (redraw && started) {
                match target.read(e, wish.size) {
                    Ok(img) => {
                        started = true;
                        redraw = false;
                        Some(img)
                    }
                    Err(err) if !started => return Ok(Outcome::NotStarted(text(err))),
                    Err(err) => {
                        keep_awake(&mut awake, false);
                        return Ok(Outcome::Broken(text(err)));
                    }
                }
            } else {
                None
            };
            let mut s = out.lock().unwrap();
            let changed = frame.is_some()
                || s.state.ended != state.ended
                || s.state.duration != state.duration
                || (s.state.position - state.position).abs() > 0.2;
            if frame.is_some() || changed || s.state.paused != state.paused {
                s.state = state;
            }
            if frame.is_some() {
                s.frame = frame;
            }
            drop(s);
            if changed {
                ctx.request_repaint();
            }
        }
    }

    /// Plays until the first frame, without the graphics card.
    #[cfg(test)]
    pub fn first_frame_in_memory(
        path: &Path,
        size: [usize; 2],
        silent: bool,
    ) -> Result<ColorImage, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let out = Arc::new(Mutex::new(Shared::default()));
        let (path, seen) = (path.to_path_buf(), out.clone());
        let t = std::thread::spawn(move || {
            let mut wish = Wish {
                size,
                volume: 0.0,
                muted: true,
                paused: false,
                seek: None,
            };
            let ctx = egui::Context::default();
            match attempt(&path, &ctx, &rx, &seen, &mut wish, false, silent)? {
                Outcome::Quit => Ok(()),
                Outcome::NotStarted(e) | Outcome::Broken(e) => Err(e),
            }
        });
        let end = std::time::Instant::now() + Duration::from_secs(15);
        let mut img = None;
        while img.is_none() && !t.is_finished() && std::time::Instant::now() < end {
            img = out.lock().unwrap().frame.take();
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = tx.send(Command::Quit);
        t.join().map_err(|_| "crashed".to_string())??;
        img.ok_or_else(|| "no frame".into())
    }
    /// The next command, waiting one tick when there is none (`None`).
    pub fn next(rx: &Receiver<Command>, resting: bool) -> Option<Command> {
        use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
        match rx.try_recv() {
            Ok(c) => return Some(c),
            // The player was dropped.
            Err(TryRecvError::Disconnected) => return Some(Command::Quit),
            Err(TryRecvError::Empty) => {}
        }
        if resting {
            return match rx.recv_timeout(Duration::from_millis(30)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Command::Quit),
            };
        }
        // `sleep` uses a precise timer; a channel wait would round up to
        // about 16 ms and make 60 fps stutter.
        std::thread::sleep(TICK);
        None
    }

    /// Keeps the screen on while a video plays.
    pub fn keep_awake(now: &mut bool, on: bool) {
        if *now != on {
            *now = on;
            let flags = if on {
                ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
            } else {
                ES_CONTINUOUS
            };
            // SAFETY: no pointers; applies to this thread and ends with it.
            unsafe { SetThreadExecutionState(flags) };
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::core::archive::tests::temp_dir;
    use crate::core::decode::upright;
    use std::path::PathBuf;
    use std::time::Instant;
    use windows::core::{s, w, Interface, GUID, HRESULT, PCWSTR};
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    type Raw = *mut core::ffi::c_void;
    const FPS: u32 = 30;

    /// Writes an H.264 (+ AAC tone) MP4 with Windows' own encoders. Corners:
    /// red, green / blue, white. `None` where Windows has no encoder (some
    /// servers): the test then has nothing to check.
    fn clip(path: &Path, [w, h]: [u32; 2], seconds: u32, sound: bool) -> Option<()> {
        // Starts COM and Media Foundation on this thread.
        let _ = poster(Path::new("missing.mp4"), At::Start);
        match unsafe { write_clip(path, [w, h], seconds, sound) } {
            Ok(()) => Some(()),
            Err(e) => {
                eprintln!("skipped, no encoder here: {e}");
                None
            }
        }
    }

    unsafe fn write_clip(
        path: &Path,
        [w, h]: [u32; 2],
        seconds: u32,
        sound: bool,
    ) -> windows::core::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        let plat = LoadLibraryW(w!("mfplat.dll"))?;
        let rw = LoadLibraryW(w!("mfreadwrite.dll"))?;
        let get = |m, n| GetProcAddress(m, n).ok_or_else(windows::core::Error::from_thread);
        let new_type: unsafe extern "system" fn(*mut Raw) -> HRESULT =
            std::mem::transmute(get(plat, s!("MFCreateMediaType"))?);
        let new_sample: unsafe extern "system" fn(*mut Raw) -> HRESULT =
            std::mem::transmute(get(plat, s!("MFCreateSample"))?);
        let new_buffer: unsafe extern "system" fn(u32, *mut Raw) -> HRESULT =
            std::mem::transmute(get(plat, s!("MFCreateMemoryBuffer"))?);
        let new_writer: unsafe extern "system" fn(PCWSTR, Raw, Raw, *mut Raw) -> HRESULT =
            std::mem::transmute(get(rw, s!("MFCreateSinkWriterFromURL"))?);
        fn made<T: Interface>(f: impl FnOnce(*mut Raw) -> HRESULT) -> windows::core::Result<T> {
            let mut p: Raw = std::ptr::null_mut();
            f(&mut p).ok()?;
            Ok(unsafe { T::from_raw(p) })
        }
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let out: IMFSinkWriter = made(|p| {
            new_writer(
                PCWSTR(name.as_ptr()),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                p,
            )
        })?;
        let two = |a: u32, b: u32| ((a as u64) << 32) | b as u64;
        let picture = |sub: &GUID| -> windows::core::Result<IMFMediaType> {
            let t: IMFMediaType = made(|p| new_type(p))?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, sub)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, two(w, h))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, two(FPS, 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, two(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
            Ok(t)
        };
        let coded = picture(&MFVideoFormat_H264)?;
        coded.SetUINT32(&MF_MT_AVG_BITRATE, 4_000_000)?;
        let v = out.AddStream(&coded)?;
        let raw = picture(&MFVideoFormat_RGB32)?;
        raw.SetUINT32(&MF_MT_DEFAULT_STRIDE, w * 4)?;
        out.SetInputMediaType(v, &raw, None)?;

        let rate = 48_000u32;
        let audio = |sub: &GUID, bytes: u32| -> windows::core::Result<IMFMediaType> {
            let t: IMFMediaType = made(|p| new_type(p))?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, sub)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes)?;
            Ok(t)
        };
        let mut a = None;
        if sound {
            let i = out.AddStream(&audio(&MFAudioFormat_AAC, 16_000)?)?;
            let pcm = audio(&MFAudioFormat_PCM, rate * 4)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            out.SetInputMediaType(i, &pcm, None)?;
            a = Some(i);
        }
        out.BeginWriting()?;
        let send = |stream: u32, data: &[u8], at: i64, len: i64| -> windows::core::Result<()> {
            let b: IMFMediaBuffer = made(|p| new_buffer(data.len() as u32, p))?;
            let mut to = std::ptr::null_mut();
            b.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len());
            b.Unlock()?;
            b.SetCurrentLength(data.len() as u32)?;
            let s: IMFSample = made(|p| new_sample(p))?;
            s.AddBuffer(&b)?;
            s.SetSampleTime(at)?;
            s.SetSampleDuration(len)?;
            out.WriteSample(stream, &s)
        };
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                px.extend_from_slice(match (y < h / 2, x < w / 2) {
                    (true, true) => &[0, 0, 255, 0],
                    (true, false) => &[0, 255, 0, 0],
                    (false, true) => &[255, 0, 0, 0],
                    (false, false) => &[255, 255, 255, 0],
                });
            }
        }
        // Scrolling noise: real work for the decoder (speed test only).
        let moving = path.to_string_lossy().contains("moving");
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let noise: Vec<u8> = (0..if moving { w * (h + 256) / 2 } else { 0 })
            .flat_map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                ((seed & 0x3f3f_3f3f_3f3f_3f3f) + 0x4040_4040_4040_4040).to_le_bytes()
            })
            .collect();
        let step = 10_000_000i64 / FPS as i64;
        let per = rate / FPS;
        for i in 0..seconds * FPS {
            let at = i as i64 * step;
            if moving {
                let from = (i as usize * 8 % 256) * w as usize * 4;
                send(v, &noise[from..from + px.len()], at, step)?;
            } else {
                send(v, &px, at, step)?;
            }
            if let Some(a) = a {
                let tone: Vec<u8> = (0..per)
                    .flat_map(|k| {
                        let t = (i * per + k) as f32 / rate as f32;
                        let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 3000.0) as i16;
                        [s.to_le_bytes(), s.to_le_bytes()].concat()
                    })
                    .collect();
                send(a, &tone, at, step)?;
            }
        }
        out.Finalize()
    }

    /// Marks the video track "turn 90° clockwise", like a phone held upright.
    fn turn_clockwise(path: &Path) {
        let mut b = std::fs::read(path).unwrap();
        let mut turned = 0;
        for i in 0..b.len().saturating_sub(100) {
            if &b[i..i + 4] == b"tkhd" {
                let at = i + if b[i + 4] == 1 { 56 } else { 44 };
                let m: [u32; 9] = [0, 0x1_0000, 0, 0xFFFF_0000, 0, 0, 0, 0, 0x4000_0000];
                for (k, v) in m.iter().enumerate() {
                    b[at + k * 4..at + k * 4 + 4].copy_from_slice(&v.to_be_bytes());
                }
                turned += 1;
            }
        }
        assert_eq!(turned, 1, "one track");
        std::fs::write(path, b).unwrap();
    }

    /// Colour letters near the corners: top left, top right, bottom left,
    /// bottom right.
    fn corners(img: &ColorImage) -> String {
        let [w, h] = img.size;
        [(1, 1), (3, 1), (1, 3), (3, 3)]
            .map(|(x, y)| {
                let c = img.pixels[y * h / 4 * w + x * w / 4];
                match [c.r(), c.g(), c.b()].map(|v| v > 128) {
                    [true, false, false] => 'R',
                    [false, true, false] => 'G',
                    [false, false, true] => 'B',
                    [true, true, true] => 'W',
                    _ => '?',
                }
            })
            .iter()
            .collect()
    }

    fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn open(path: &Path, size: [usize; 2]) -> Player {
        Player::open(path, false, egui::Context::default(), size, 0.0, true)
    }

    /// A frame, or the player's error.
    fn frame(p: &Player) -> ColorImage {
        until("a frame", || {
            assert_eq!(p.state().error, None);
            p.take_frame()
        })
    }

    #[test]
    fn poster_shows_the_first_frame_and_the_facts() {
        let dir = temp_dir("video-poster");
        let f = dir.join("clip.mp4");
        if clip(&f, [320, 180], 2, true).is_some() {
            for at in [At::Start, At::Inside] {
                let p = poster(&f, at).unwrap();
                assert_eq!((p.width, p.height, p.image.size), (320, 180, [320, 180]));
                assert_eq!(corners(&p.image), "RGBW");
                assert_eq!(p.info.codec, "H.264");
                assert!((p.info.fps - 30.0).abs() < 0.1, "{}", p.info.fps);
                let s = p.info.duration.as_secs_f64();
                assert!((1.9..2.2).contains(&s), "{s}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn padding_rows_are_cut_off() {
        let dir = temp_dir("video-1080");
        let f = dir.join("clip.mp4");
        if clip(&f, [1920, 1080], 1, false).is_some() {
            let p = poster(&f, At::Start).unwrap();
            assert_eq!(
                (p.width, p.height, p.image.size),
                (1920, 1080, [1920, 1080])
            );
            // The last row is picture, not padding.
            let c = p.image.pixels[1079 * 1920 + 1900];
            assert!(c.r() > 200 && c.g() > 200 && c.b() > 200, "{c:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn phone_videos_are_upright_in_poster_and_playback() {
        let dir = temp_dir("video-turn");
        let f = dir.join("clip.mp4");
        if clip(&f, [320, 180], 1, false).is_some() {
            turn_clockwise(&f);
            let p = poster(&f, At::Start).unwrap();
            assert_eq!((p.width, p.height), (180, 320));
            assert_eq!(corners(&upright(&p.image, p.orientation)), "BRWG");
            let v = open(&f, [180, 320]);
            assert_eq!(corners(&frame(&v)), "BRWG");
            v.close();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plays_pauses_seeks_ends_and_lets_the_file_go() {
        let dir = temp_dir("video-play");
        // A name that would break if treated as an address, by its long path.
        let f = dir.join("a#b %20 영상.mp4");
        if clip(&f, [320, 180], 3, true).is_some() {
            exercise(&f, false);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Everything a user does with a video, then deletes it. 3 s long.
    fn exercise(f: &Path, pack: bool) {
        {
            let f = std::fs::canonicalize(f).unwrap();
            let mut v = Player::open(&f, pack, egui::Context::default(), [320, 180], 0.0, true);
            assert_eq!(corners(&frame(&v)), "RGBW");
            until("time passes", || (v.state().position > 0.3).then_some(()));
            assert!((v.state().duration - 3.0).abs() < 0.2);

            v.pause();
            until("paused", || v.state().paused.then_some(()));
            std::thread::sleep(Duration::from_millis(100));
            let at = v.state().position;
            std::thread::sleep(Duration::from_millis(300));
            assert!((v.state().position - at).abs() < 0.05, "stands still");

            // Seeking and resizing show a new frame while paused.
            let _ = v.take_frame();
            v.seek(2.0);
            until("seeked", || {
                (v.state().position - 2.0).abs().lt(&0.2).then_some(())
            });
            frame(&v);
            v.set_size([160, 90]);
            until("smaller", || {
                v.take_frame().filter(|i| i.size == [160, 90]).map(|_| ())
            });

            v.play();
            until("the end", || v.state().ended.then_some(()));
            // And once more from the start.
            v.seek(0.0);
            v.play();
            until("again", || {
                let s = v.state();
                (!s.ended && s.position > 0.05 && s.position < 2.0).then_some(())
            });
            v.close();
            // Free at once: this is how a video is renamed or deleted.
            std::fs::remove_file(&f).unwrap();
        }
    }

    // ---- the codec pack: `MUUD_CODECS_DLL=<path> cargo test codec_pack` ----

    use crate::platform::codec_pack;

    /// Without the DLL there is nothing to check (CI's codec pack workflow
    /// has it).
    fn pack_ready() -> bool {
        let there = codec_pack::available();
        assert!(there || std::env::var_os("MUUD_CODECS_DLL").is_none());
        if !there {
            eprintln!("skipped, no codec pack");
        }
        there
    }

    /// The samples in the repository, and those in `MUUD_CODEC_CLIPS`.
    fn samples() -> Vec<PathBuf> {
        let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/video");
        let more = std::env::var_os("MUUD_CODEC_CLIPS").map(PathBuf::from);
        let mut files: Vec<PathBuf> = [Some(own), more]
            .into_iter()
            .flatten()
            .flat_map(|d| std::fs::read_dir(d).unwrap())
            .map(|f| f.unwrap().path())
            .filter(|p| !p.to_string_lossy().contains("big"))
            .collect();
        files.sort_by_key(|p| p.file_name().map(|n| n.to_owned()));
        files.dedup_by_key(|p| p.file_name().map(|n| n.to_owned()));
        files
    }

    #[test]
    fn codec_pack_reads_every_sample() {
        if !pack_ready() {
            return;
        }
        for f in samples() {
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            assert!(crate::core::video::is_video(&f), "{name}");
            for at in [At::Start, At::Inside] {
                let p = codec_pack::poster(&f, at).unwrap_or_else(|e| panic!("{name}: {e}"));
                eprintln!(
                    "{name}: {} {}x{} {:.2} fps {:.2} s",
                    p.info.codec,
                    p.width,
                    p.height,
                    p.info.fps,
                    p.info.duration.as_secs_f64()
                );
                assert_eq!(corners(&p.image), "RGBW", "{name}");
                assert!(p.info.pack);
                let s = p.info.duration.as_secs_f64();
                assert!((1.7..2.5).contains(&s), "{name}: {s}");
            }
            // To its end, with the sound decoded on the way.
            let v = Player::open(&f, true, egui::Context::default(), [160, 90], 0.0, true);
            assert_eq!(corners(&frame(&v)), "RGBW", "{name}");
            let t = Instant::now();
            until(&name, || {
                assert_eq!(v.state().error, None, "{name}");
                v.state().ended.then_some(())
            });
            let took = t.elapsed().as_secs_f64();
            assert!((1.5..3.2).contains(&took), "{name}: {took}");
            v.close();
        }
    }

    #[test]
    fn codec_pack_plays_pauses_seeks_and_lets_the_file_go() {
        let dir = temp_dir("pack-play");
        let f = dir.join("a#b %20 영상.mp4");
        if pack_ready() && clip(&f, [320, 180], 3, true).is_some() {
            exercise(&f, true);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn codec_pack_turns_phone_videos() {
        let dir = temp_dir("pack-turn");
        let f = dir.join("clip.mp4");
        if pack_ready() && clip(&f, [320, 180], 1, false).is_some() {
            turn_clockwise(&f);
            let p = codec_pack::poster(&f, At::Start).unwrap();
            assert_eq!((p.width, p.height), (180, 320));
            assert_eq!(corners(&upright(&p.image, p.orientation)), "BRWG");
            let v = Player::open(&f, true, egui::Context::default(), [180, 320], 0.0, true);
            let img = frame(&v);
            assert_eq!((img.size, corners(&img)), ([180, 320], "BRWG".into()));
            v.close();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Damaged at every place in turn: errors are fine, crashes are not.
    #[test]
    fn codec_pack_survives_damaged_files() {
        if !pack_ready() {
            return;
        }
        let dir = temp_dir("pack-damaged");
        for f in samples() {
            let good = std::fs::read(&f).unwrap();
            let bad = dir.join(f.file_name().unwrap());
            for round in 0..12usize {
                let mut b = good.clone();
                for k in 0..20 {
                    let at = (k * 7919 + round * 104_729) % b.len();
                    b[at] ^= 0x55 + k as u8;
                }
                if round % 3 == 0 {
                    b.truncate(good.len() * (round + 1) / 14);
                }
                std::fs::write(&bad, b).unwrap();
                let _ = codec_pack::poster(&bad, At::Start);
                let _ = codec_pack::poster(&bad, At::Inside);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `MUUD_CLIP=<file>`: frames shown at 2560×1440 in real time.
    #[test]
    #[ignore = "measurement"]
    fn bench_codec_pack() {
        assert!(pack_ready());
        let f = PathBuf::from(std::env::var_os("MUUD_CLIP").expect("MUUD_CLIP"));
        let t = Instant::now();
        let p = codec_pack::poster(&f, At::Start).unwrap();
        eprintln!("poster {} ms, {} fps", t.elapsed().as_millis(), p.info.fps);
        let v = Player::open(&f, true, egui::Context::default(), [2560, 1440], 0.0, true);
        frame(&v);
        let (mut n, t) = (0, Instant::now());
        until("the end", || {
            n += v.take_frame().is_some() as u32;
            v.state().ended.then_some(())
        });
        eprintln!("{:.1} frames/s", n as f64 / t.elapsed().as_secs_f64());
        v.close();
    }

    #[test]
    fn draws_without_a_graphics_card() {
        let dir = temp_dir("video-memory");
        let f = dir.join("clip.mp4");
        if clip(&f, [320, 180], 1, false).is_some() {
            for silent in [false, true] {
                let img = mf::first_frame_in_memory(&f, [160, 90], silent).unwrap();
                assert_eq!((img.size, corners(&img)), ([160, 90], "RGBW".into()));
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Clips to try the app with: `MUUD_CLIPS=<folder> cargo test clips --
    /// --ignored`.
    #[test]
    #[ignore = "writes sample files"]
    fn write_sample_clips() {
        let dir = PathBuf::from(std::env::var_os("MUUD_CLIPS").expect("MUUD_CLIPS"));
        clip(&dir.join("1 wide.mp4"), [1280, 720], 6, false).unwrap();
        clip(&dir.join("2 phone.mp4"), [1280, 720], 6, false).unwrap();
        turn_clockwise(&dir.join("2 phone.mp4"));
        clip(&dir.join("3 sound.mp4"), [640, 360], 6, true).unwrap();
    }

    /// Frames delivered from a 4K30 video at 2560×1440, in real time.
    #[test]
    #[ignore = "measurement"]
    fn bench_4k_playback() {
        let dir = temp_dir("video-bench");
        let f = dir.join("moving.mp4");
        if clip(&f, [3840, 2160], 4, false).is_some() {
            let t = Instant::now();
            poster(&f, At::Start).unwrap();
            eprintln!("poster {} ms", t.elapsed().as_millis());
            let t = Instant::now();
            let v = open(&f, [2560, 1440]);
            frame(&v);
            eprintln!("first frame {} ms", t.elapsed().as_millis());
            let (mut n, t) = (0, Instant::now());
            until("the end", || {
                n += v.take_frame().is_some() as u32;
                v.state().ended.then_some(())
            });
            eprintln!("{:.1} frames/s", n as f64 / t.elapsed().as_secs_f64());
            v.close();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn broken_and_missing_files_are_errors() {
        let dir = temp_dir("video-broken");
        let bad = dir.join("bad.mp4");
        std::fs::write(&bad, vec![7u8; 5000]).unwrap();
        let mut files: Vec<PathBuf> = vec![bad, dir.join("missing.mp4")];
        let f = dir.join("clip.mp4");
        if clip(&f, [320, 180], 1, false).is_some() {
            // Coded as something Windows cannot decode.
            let mut b = std::fs::read(&f).unwrap();
            let at = b.windows(4).position(|w| w == b"avc1" && w.len() == 4);
            let last = b.windows(4).rposition(|w| w == b"avc1").unwrap();
            assert!(at.is_some());
            b[last..last + 4].copy_from_slice(b"zzz9");
            let odd = dir.join("odd.mp4");
            std::fs::write(&odd, b).unwrap();
            let e = poster(&odd, At::Start).err().unwrap();
            eprintln!("unknown codec: {e}");
            files.push(odd);
        }
        for f in files {
            assert!(poster(&f, At::Start).is_err(), "{}", f.display());
            let v = open(&f, [320, 180]);
            until("an error", || v.state().error);
            v.close();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
