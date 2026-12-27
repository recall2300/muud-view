//! Playing videos with the optional codec pack (`crate::core::codec_pack`,
//! built from `codec-pack/`) when Windows cannot.
//!
//! The pack decodes; the player here does what Windows' media engine does
//! for the other videos: one thread decodes ahead, one keeps the time, feeds
//! the sound card and hands out each frame when it is due.

#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(not(windows))]
pub fn load() -> Result<(), String> {
    Err("the codec pack works on Windows".into())
}

#[cfg(not(windows))]
pub fn available() -> bool {
    false
}

#[cfg(not(windows))]
pub fn unload() {}

#[cfg(windows)]
pub(super) use pack::play;
#[cfg(windows)]
pub use pack::{available, load, poster, unload};

#[cfg(windows)]
mod pack {
    use std::collections::VecDeque;
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::mpsc::Receiver;
    use std::sync::{Arc, Condvar, Mutex, RwLock};
    use std::time::{Duration, Instant};

    use eframe::egui::{self, Color32, ColorImage};
    use windows::core::{s, PCSTR, PCWSTR};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    use crate::core::codec_pack;
    use crate::core::decode::{upright, Orientation};
    use crate::core::video::{ffmpeg_codec_name, VideoInfo};
    use crate::platform::video::{keep_awake, next, At, Command, Poster, Shared, State};

    /// `MC_ABI` in codec-pack/shim.c.
    const ABI: c_int = 1;
    /// The pack hands out sound as 48 kHz stereo.
    const RATE: usize = 48_000;
    /// Samples asked for at a time (the pack wants room for 16384).
    const CHUNK: usize = 32_768;
    /// Decoded ahead: frames, and seconds of sound.
    const FRAMES_AHEAD: usize = 4;
    const SOUND_AHEAD: f64 = 0.6;

    type Handle = *mut c_void;

    /// `mc_info` in codec-pack/shim.c.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Info {
        duration: f64,
        fps: f64,
        width: i32,
        height: i32,
        sar: [i32; 2],
        turns: i32,
        has_audio: i32,
        codec: [c_char; 32],
    }

    struct Lib {
        open: unsafe extern "C" fn(
            *const u16,
            c_int,
            c_int,
            *mut c_char,
            *mut c_char,
            c_int,
        ) -> Handle,
        close: unsafe extern "C" fn(Handle),
        get_info: unsafe extern "C" fn(Handle, *mut Info),
        seek: unsafe extern "C" fn(Handle, f64) -> c_int,
        video: unsafe extern "C" fn(Handle, *mut f64) -> c_int,
        frame_size: unsafe extern "C" fn(Handle, *mut i32, *mut i32),
        convert: unsafe extern "C" fn(Handle, i32, i32, *mut u8) -> c_int,
        audio: unsafe extern "C" fn(Handle, *mut f32, i32, *mut f64) -> c_int,
    }

    /// What is known about the pack. The DLL is never unloaded once loaded:
    /// a player may still be inside it.
    enum Slot {
        NotTried,
        Missing,
        Loaded(&'static Lib),
    }

    static SLOT: RwLock<Slot> = RwLock::new(Slot::NotTried);

    fn load_from(dll: &Path) -> Result<Lib, String> {
        let wide: Vec<u16> = dll.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: loaded by its full path, looking for other DLLs only next
        // to it and in the system folder. The signatures are those of the
        // ABI version that is checked first.
        unsafe {
            let m = LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .map_err(|e| format!("the codec pack does not load ({e})"))?;
            unsafe fn get<F: Copy>(m: HMODULE, name: PCSTR) -> Result<F, String> {
                let f = GetProcAddress(m, name).ok_or("the codec pack is damaged")?;
                assert_eq!(std::mem::size_of::<F>(), std::mem::size_of_val(&f));
                Ok(std::mem::transmute_copy(&f))
            }
            let abi: unsafe extern "C" fn() -> c_int = get(m, s!("mc_abi"))?;
            if abi() != ABI {
                return Err("the codec pack belongs to another version".into());
            }
            let version: unsafe extern "C" fn() -> *const c_char = get(m, s!("mc_version"))?;
            crate::core::log::info(&format!(
                "codec pack {}: FFmpeg {}",
                codec_pack::VERSION,
                CStr::from_ptr(version()).to_string_lossy()
            ));
            Ok(Lib {
                open: get(m, s!("mc_open"))?,
                close: get(m, s!("mc_close"))?,
                get_info: get(m, s!("mc_get_info"))?,
                seek: get(m, s!("mc_seek"))?,
                video: get(m, s!("mc_video"))?,
                frame_size: get(m, s!("mc_frame_size"))?,
                convert: get(m, s!("mc_convert"))?,
                audio: get(m, s!("mc_audio"))?,
            })
        }
    }

    /// Loads the installed pack (again, after installing one).
    pub fn load() -> Result<(), String> {
        let mut slot = SLOT.write().unwrap();
        // Tests bring their own.
        let dll = std::env::var_os("MUUD_CODECS_DLL")
            .filter(|_| cfg!(test))
            .map_or_else(|| codec_pack::dir().join(codec_pack::DLL), Into::into);
        if !dll.exists() {
            *slot = Slot::Missing;
            return Err("the codec pack is not installed".into());
        }
        match load_from(&dll) {
            Ok(lib) => {
                *slot = Slot::Loaded(Box::leak(Box::new(lib)));
                Ok(())
            }
            Err(e) => {
                crate::core::log::error(&e);
                *slot = Slot::Missing;
                Err(e)
            }
        }
    }

    /// Stops using the pack (it was removed).
    pub fn unload() {
        *SLOT.write().unwrap() = Slot::Missing;
    }

    fn lib() -> Option<&'static Lib> {
        match &*SLOT.read().unwrap() {
            Slot::Loaded(l) => return Some(l),
            Slot::Missing => return None,
            Slot::NotTried => {}
        }
        // Several decoders may ask at once: one of them loads it.
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| {
            if matches!(*SLOT.read().unwrap(), Slot::NotTried) {
                let _ = load();
            }
        });
        match &*SLOT.read().unwrap() {
            Slot::Loaded(l) => Some(l),
            _ => None,
        }
    }

    pub fn available() -> bool {
        lib().is_some()
    }

    /// An open video. Used by one thread at a time.
    struct Reader {
        lib: &'static Lib,
        h: Handle,
        info: Info,
    }

    // SAFETY: the pack ties a handle to no particular thread, and `Reader`
    // is not `Sync`.
    unsafe impl Send for Reader {}

    impl Drop for Reader {
        fn drop(&mut self) {
            // SAFETY: opened by us, closed once.
            unsafe { (self.lib.close)(self.h) }
        }
    }

    fn string(b: &[c_char]) -> String {
        let bytes: Vec<u8> = b
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    impl Reader {
        fn open(path: &Path, sound: bool, threads: i32) -> Result<Self, String> {
            let lib = lib().ok_or("the codec pack is not installed")?;
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            let (mut codec, mut err) = ([0 as c_char; 32], [0 as c_char; 160]);
            // SAFETY: NUL-terminated name; the buffers have the sizes the
            // pack is told or expects.
            unsafe {
                let h = (lib.open)(
                    wide.as_ptr(),
                    sound as c_int,
                    threads,
                    codec.as_mut_ptr(),
                    err.as_mut_ptr(),
                    err.len() as c_int,
                );
                if h.is_null() {
                    let codec = string(&codec);
                    return Err(match codec.as_str() {
                        "" => string(&err),
                        c => format!("{} ({})", string(&err), ffmpeg_codec_name(c)),
                    });
                }
                let mut info: Info = std::mem::zeroed();
                (lib.get_info)(h, &mut info);
                Ok(Self { lib, h, info })
            }
        }

        fn orientation(&self) -> Orientation {
            Orientation {
                turns: self.info.turns.rem_euclid(4) as u8,
                flip: false,
            }
        }

        fn seek(&mut self, t: f64) -> bool {
            // SAFETY: an open handle.
            unsafe { (self.lib.seek)(self.h, t) >= 0 }
        }

        /// Decodes the next frame and tells when it is shown.
        fn video(&mut self) -> Option<f64> {
            let mut pts = 0.0;
            // SAFETY: an open handle and a place for the answer.
            (unsafe { (self.lib.video)(self.h, &mut pts) } > 0).then_some(pts)
        }

        fn frame_size(&self) -> [usize; 2] {
            let (mut w, mut h) = (0, 0);
            // SAFETY: as above.
            unsafe { (self.lib.frame_size)(self.h, &mut w, &mut h) };
            [w, h].map(|v| v.max(0) as usize)
        }

        /// The current frame, scaled to `size`, as stored (not turned).
        fn image(&mut self, size: [usize; 2]) -> Result<ColorImage, String> {
            let [w, h] = size;
            if w == 0 || h == 0 {
                return Err("no picture size".into());
            }
            let mut px = vec![Color32::BLACK; w * h];
            // SAFETY: `px` holds exactly the w * h * 4 bytes written.
            let r =
                unsafe { (self.lib.convert)(self.h, w as i32, h as i32, px.as_mut_ptr().cast()) };
            if r < 0 {
                return Err(format!("damaged picture ({r})"));
            }
            Ok(ColorImage::new(size, px))
        }

        /// The next piece of sound (interleaved) and when it is heard.
        fn sound(&mut self, buf: &mut Vec<f32>) -> Option<f64> {
            buf.resize(CHUNK * 2, 0.0);
            let mut pts = 0.0;
            // SAFETY: `buf` has room for CHUNK stereo samples.
            let n = unsafe { (self.lib.audio)(self.h, buf.as_mut_ptr(), CHUNK as i32, &mut pts) };
            buf.truncate(n.max(0) as usize * 2);
            (n > 0).then_some(pts)
        }
    }

    pub fn poster(path: &Path, at: At) -> Result<Poster, String> {
        // Several thumbnails are made at once: one thread each.
        let threads = if at == At::Inside { 1 } else { 0 };
        let mut r = Reader::open(path, false, threads)?;
        let info = r.info;
        if at == At::Inside {
            r.seek((info.duration / 10.0).min(1.0));
        }
        if r.video().is_none() {
            // Nothing there, or a file that cannot seek.
            r = Reader::open(path, false, threads)?;
            r.video().ok_or("no picture in this file")?;
        }
        let [w, h] = r.frame_size();
        let image = r.image([w, h])?;
        let shown_w = (w as f64 * info.sar[0] as f64 / info.sar[1] as f64)
            .round()
            .clamp(1.0, 65_535.0) as u32;
        let orientation = r.orientation();
        let (width, height) = if orientation.swaps_axes() {
            (h as u32, shown_w)
        } else {
            (shown_w, h as u32)
        };
        Ok(Poster {
            image,
            width,
            height,
            orientation,
            info: VideoInfo {
                duration: Duration::try_from_secs_f64(info.duration).unwrap_or_default(),
                codec: ffmpeg_codec_name(&string(&info.codec)),
                fps: info.fps,
                pack: true,
            },
        })
    }

    // ---- playing -------------------------------------------------------------

    /// Between the thread that decodes and the one that shows.
    struct Pipe {
        /// Goes up with every seek; work from before it is thrown away.
        turn: u64,
        seek: Option<f64>,
        size: [usize; 2],
        frames: VecDeque<(f64, ColorImage)>,
        video_end: bool,
        /// Interleaved stereo; `sound_at` is the time of the first sample.
        sound: VecDeque<f32>,
        sound_at: f64,
        sound_end: bool,
        /// The time being shown, to skip frames that are already late.
        clock: f64,
        quit: bool,
        error: Option<String>,
    }

    type Shelf = (Mutex<Pipe>, Condvar);

    fn decode_ahead(mut r: Reader, shelf: &Shelf) {
        let (pipe, wake) = shelf;
        let orientation = r.orientation();
        let mut buf = Vec::new();
        let mut skipped = 0;
        let mut p = pipe.lock().unwrap();
        loop {
            if p.quit {
                return;
            }
            let turn = p.turn;
            if let Some(t) = p.seek.take() {
                drop(p);
                // A file that cannot seek plays on from where it is.
                r.seek(t);
                skipped = 0;
                p = pipe.lock().unwrap();
                continue;
            }
            if !p.sound_end && p.sound.len() < (SOUND_AHEAD * RATE as f64) as usize * 2 {
                drop(p);
                let at = r.sound(&mut buf);
                p = pipe.lock().unwrap();
                if p.turn == turn {
                    match at {
                        Some(at) => {
                            if p.sound.is_empty() {
                                p.sound_at = at;
                            } else {
                                // A hole in the sound stays a (short) pause.
                                let end = p.sound_at + p.sound.len() as f64 / 2.0 / RATE as f64;
                                let gap = (at - end).min(10.0);
                                if gap > 0.1 {
                                    let n = (gap * RATE as f64) as usize * 2;
                                    p.sound.extend(std::iter::repeat_n(0.0, n));
                                }
                            }
                            p.sound.extend(&buf);
                        }
                        None => p.sound_end = true,
                    }
                }
            } else if !p.video_end && p.frames.len() < FRAMES_AHEAD {
                let (size, clock) = (p.size, p.clock);
                drop(p);
                let frame = r.video().map(|at| {
                    // Behind: decode on without drawing, but not forever.
                    if at < clock - 0.1 && skipped < 10 {
                        skipped += 1;
                        return Ok(None);
                    }
                    skipped = 0;
                    let stored = if orientation.swaps_axes() {
                        [size[1], size[0]]
                    } else {
                        size
                    };
                    r.image(stored).map(|i| {
                        // Turning copies the pixels: only when needed.
                        let turned = orientation != Orientation::default();
                        Some((at, if turned { upright(&i, orientation) } else { i }))
                    })
                });
                p = pipe.lock().unwrap();
                if p.turn == turn {
                    match frame {
                        Some(Ok(Some(f))) => p.frames.push_back(f),
                        Some(Ok(None)) => {}
                        Some(Err(e)) => {
                            p.error = Some(e);
                            return;
                        }
                        None => p.video_end = true,
                    }
                }
            } else {
                p = wake.wait(p).unwrap();
            }
        }
    }

    /// The sound card, shared with other programs.
    struct Speaker {
        client: IAudioClient,
        render: IAudioRenderClient,
        frames: u32,
        running: bool,
    }

    impl Speaker {
        fn open() -> windows::core::Result<Self> {
            // SAFETY: COM calls on interfaces we hold.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let all: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = all.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let format = WAVEFORMATEX {
                    wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
                    nChannels: 2,
                    nSamplesPerSec: RATE as u32,
                    nAvgBytesPerSec: RATE as u32 * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    // 0.1 s, in 100 ns.
                    1_000_000,
                    0,
                    &format,
                    None,
                )?;
                Ok(Self {
                    frames: client.GetBufferSize()?,
                    render: client.GetService()?,
                    client,
                    running: false,
                })
            }
        }

        fn run(&mut self, on: bool) -> windows::core::Result<()> {
            if self.running != on {
                self.running = on;
                // SAFETY: as above.
                unsafe {
                    if on {
                        self.client.Start()?;
                    } else {
                        self.client.Stop()?;
                    }
                }
            }
            Ok(())
        }

        /// Forgets what was not heard yet.
        fn clear(&mut self) -> windows::core::Result<()> {
            self.run(false)?;
            // SAFETY: stopped, as `Reset` asks.
            unsafe { self.client.Reset() }
        }

        /// Samples written but not heard yet.
        fn waiting(&self) -> windows::core::Result<u32> {
            // SAFETY: as above.
            unsafe { self.client.GetCurrentPadding() }
        }

        /// Moves as much of `sound` to the card as it takes.
        fn feed(&mut self, sound: &mut VecDeque<f32>, volume: f32) -> windows::core::Result<usize> {
            let n = (self.frames - self.waiting()?.min(self.frames)).min((sound.len() / 2) as u32);
            if n > 0 {
                // SAFETY: the card hands out room for `n` stereo floats,
                // all of which are written before it is given back.
                unsafe {
                    let to = self.render.GetBuffer(n)?.cast::<f32>();
                    for (i, s) in sound.drain(..n as usize * 2).enumerate() {
                        to.add(i).write_unaligned(s * volume);
                    }
                    self.render.ReleaseBuffer(n, 0)?;
                }
            }
            Ok(n as usize)
        }
    }

    /// Plays `path` until told to quit (same contract as Windows' player).
    pub(in crate::platform) fn play(
        path: &Path,
        ctx: &egui::Context,
        rx: &Receiver<Command>,
        out: &Mutex<Shared>,
        size: [usize; 2],
        volume: f32,
        muted: bool,
    ) -> Result<(), String> {
        let reader = Reader::open(path, true, 0)?;
        let duration = reader.info.duration.max(0.0);
        let mut speaker = None;
        if reader.info.has_audio != 0 {
            match Speaker::open() {
                Ok(s) => speaker = Some(s),
                Err(e) => crate::core::log::info(&format!("video without sound: {e}")),
            }
        }
        let shelf: Arc<Shelf> = Arc::new((
            Mutex::new(Pipe {
                turn: 0,
                seek: None,
                size,
                frames: VecDeque::new(),
                video_end: false,
                sound: VecDeque::new(),
                sound_at: 0.0,
                sound_end: speaker.is_none(),
                clock: f64::MIN,
                quit: false,
                error: None,
            }),
            Condvar::new(),
        ));
        let theirs = shelf.clone();
        let thread = std::thread::Builder::new()
            .name("video decoder".into())
            .spawn(move || {
                let r = crate::core::guard::catch("codec pack", || {
                    decode_ahead(reader, &theirs);
                    Ok(())
                });
                if let Err(e) = r {
                    // A lock poisoned by the crash still holds the pipe.
                    theirs.0.lock().unwrap_or_else(|p| p.into_inner()).error = Some(e);
                }
            })
            .map_err(|e| e.to_string())?;
        let result = show(ctx, rx, out, &shelf, speaker, duration, volume, muted);
        {
            let mut p = shelf.0.lock().unwrap_or_else(|p| p.into_inner());
            p.quit = true;
            shelf.1.notify_all();
        }
        // The file is free once the decoder has let it go.
        let _ = thread.join();
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn show(
        ctx: &egui::Context,
        rx: &Receiver<Command>,
        out: &Mutex<Shared>,
        shelf: &Shelf,
        mut speaker: Option<Speaker>,
        duration: f64,
        mut volume: f32,
        mut muted: bool,
    ) -> Result<(), String> {
        let (pipe, wake) = shelf;
        let mut paused = false;
        let mut ended = false;
        // Waiting for the first frame after the start or a seek.
        let mut fresh = true;
        let mut clock = 0.0f64;
        // When the frame on screen was due.
        let mut shown = 0.0f64;
        let mut last = Instant::now();
        let mut awake = false;
        let result = 'playing: loop {
            let mut go_to = None;
            while let Some(c) = next(rx, (paused || ended) && !fresh) {
                match c {
                    Command::Quit => break 'playing Ok(()),
                    Command::Play => paused = false,
                    Command::Pause => paused = true,
                    Command::Seek(t) => {
                        go_to = Some(t);
                        ended = false;
                    }
                    Command::Volume(v, m) => (volume, muted) = (v, m),
                    Command::Size(s) => {
                        let mut p = pipe.lock().unwrap();
                        if p.size != s {
                            p.size = s;
                            // Nothing new is coming: draw this one again.
                            if (paused || ended) && go_to.is_none() {
                                go_to = Some(clock);
                            }
                        }
                    }
                }
            }
            let mut broken = false;
            if go_to.is_some() || paused || ended {
                if let Some(s) = &mut speaker {
                    let r = if go_to.is_some() {
                        s.clear()
                    } else {
                        s.run(false)
                    };
                    broken |= r.is_err();
                }
            }

            let mut p = match pipe.lock() {
                Ok(p) => p,
                Err(e) => {
                    let e = e.into_inner().error.take();
                    break Err(e.unwrap_or_else(|| "the decoder crashed".into()));
                }
            };
            if let Some(e) = p.error.take() {
                break Err(e);
            }
            if let Some(t) = go_to {
                p.turn += 1;
                p.seek = Some(t);
                p.frames.clear();
                p.sound.clear();
                p.video_end = false;
                p.sound_end = speaker.is_none();
                clock = t;
                fresh = true;
            }
            let now = Instant::now();
            let passed = (now - last).as_secs_f64();
            last = now;
            let mut frame = None;
            if fresh {
                if let Some((at, img)) = p.frames.pop_front() {
                    clock = at.max(0.0);
                    shown = clock;
                    frame = Some(img);
                    fresh = false;
                } else if p.video_end {
                    fresh = false;
                    ended = true;
                }
            } else if !paused && !ended {
                clock += passed;
                if let Some(s) = speaker.as_mut().filter(|_| !broken) {
                    let heard = (|| -> windows::core::Result<Option<f64>> {
                        if s.waiting()? == 0 {
                            // Sound that is already over, or not due yet.
                            let late = clock - p.sound_at;
                            if late > 0.1 {
                                let n = ((late * RATE as f64) as usize * 2).min(p.sound.len());
                                p.sound.drain(..n);
                                p.sound_at += n as f64 / 2.0 / RATE as f64;
                            }
                            if p.sound.is_empty() || late < -0.05 {
                                return Ok(None);
                            }
                        }
                        let n = s.feed(&mut p.sound, if muted { 0.0 } else { volume })?;
                        p.sound_at += n as f64 / RATE as f64;
                        s.run(true)?;
                        let left = s.waiting()?;
                        Ok((left > 0).then(|| p.sound_at - left as f64 / RATE as f64))
                    })();
                    match heard {
                        // The picture follows the sound: gently, or at once
                        // when they are far apart.
                        Ok(Some(t)) => {
                            let off = t - clock;
                            clock += if off.abs() > 0.1 { off } else { off * 0.05 };
                        }
                        Ok(None) => {}
                        Err(_) => broken = true,
                    }
                }
                while p.frames.front().is_some_and(|f| f.0 <= clock) {
                    if let Some((at, img)) = p.frames.pop_front() {
                        shown = at;
                        frame = Some(img);
                    }
                }
                let quiet = speaker.as_ref().is_none_or(|s| {
                    p.sound_end && p.sound.is_empty() && s.waiting().map_or(true, |n| n == 0)
                });
                // The last frame stays for its time, but not for long: the
                // length some files state is a guess.
                ended = p.video_end
                    && p.frames.is_empty()
                    && quiet
                    && (clock >= duration - 0.1 || clock > shown + 1.0);
            }
            if broken {
                // Unplugged headphones: go on by the wall clock.
                crate::core::log::info("sound device lost");
                speaker = None;
                p.sound_end = true;
                p.sound.clear();
            }
            p.clock = if fresh { f64::MIN } else { clock };
            drop(p);
            wake.notify_one();

            let state = State {
                position: match (ended, duration > 0.0) {
                    (true, true) => duration,
                    (_, true) => clock.clamp(0.0, duration),
                    _ => clock.max(0.0),
                },
                duration: if ended && duration == 0.0 {
                    clock
                } else {
                    duration
                },
                paused,
                ended,
                error: None,
            };
            keep_awake(&mut awake, !paused && !ended);
            let mut s = out.lock().unwrap();
            let changed = frame.is_some()
                || s.state.ended != state.ended
                || s.state.duration != state.duration
                || (s.state.position - state.position).abs() > 0.2;
            if changed || s.state.paused != state.paused {
                s.state = state;
            }
            if frame.is_some() {
                s.frame = frame;
            }
            drop(s);
            if changed {
                ctx.request_repaint();
            }
        };
        keep_awake(&mut awake, false);
        result
    }
}
