//! What the rest of the app needs to know about video files. Decoding and
//! playback are done by Windows (`crate::platform::video`), or by the optional
//! codec pack (`crate::platform::codec_pack`).

use std::path::Path;
use std::time::Duration;

/// Video files listed next to the pictures (lower case, without the dot).
/// `.ts` is left out on purpose: in most folders that is TypeScript.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "3gp", "3g2", "wmv", "asf", "avi", "mkv", "webm", "mpg", "mpeg", "mts",
    "m2ts", // From here on only with the codec pack.
    "flv", "f4v", "vob", "rm", "rmvb", "ogv", "mxf", "divx", "m2v",
];

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Facts about a video, next to its first frame in a `Decoded`.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoInfo {
    pub duration: Duration,
    /// "H.264", "HEVC", …
    pub codec: String,
    /// Frames per second, 0 if unknown.
    pub fps: f64,
    /// Windows cannot play it: the codec pack does.
    pub pack: bool,
}

/// Name of a codec from the FourCC Windows reports.
pub fn codec_name(fourcc: u32) -> String {
    let b = fourcc.to_le_bytes().map(|c| c.to_ascii_uppercase());
    match &b {
        b"H264" | b"AVC1" | b"X264" => "H.264".into(),
        b"HEVC" | b"HEVS" | b"H265" | b"HVC1" | b"HEV1" => "HEVC".into(),
        b"AV01" => "AV1".into(),
        b"VP80" => "VP8".into(),
        b"VP90" => "VP9".into(),
        b"WMV3" | b"WMV2" | b"WMV1" => "WMV".into(),
        b"WVC1" => "VC-1".into(),
        b"MP4V" | b"MP4S" | b"M4S2" | b"XVID" | b"DIVX" | b"DX50" => "MPEG-4".into(),
        b"MJPG" => "MJPEG".into(),
        // QuickTime files give their codes back to front.
        b"OCPA" | b"SCPA" | b"NCPA" | b"HCPA" | b"H4PA" | b"X4PA" => "ProRes".into(),
        b if b.iter().all(|c| c.is_ascii_graphic()) => String::from_utf8_lossy(b).into_owned(),
        _ => "UNKNOWN".into(),
    }
}

/// The same names for what FFmpeg (the codec pack) calls them.
pub fn ffmpeg_codec_name(name: &str) -> String {
    match name {
        "h264" => "H.264".into(),
        "mpeg4" | "msmpeg4v1" | "msmpeg4v2" | "msmpeg4v3" => "MPEG-4".into(),
        "mpeg2video" => "MPEG-2".into(),
        "mpeg1video" => "MPEG-1".into(),
        "wmv1" | "wmv2" | "wmv3" => "WMV".into(),
        "vc1" => "VC-1".into(),
        "prores" => "ProRes".into(),
        "rv10" | "rv20" | "rv30" | "rv40" => "RealVideo".into(),
        "theora" => "Theora".into(),
        _ => name.to_ascii_uppercase(),
    }
}

/// Where the codec pack is installed, for messages.
pub const PACK_HINT: &str = "or the codec pack (F5 → Windows)";

/// What to tell someone whose Windows has no decoder for `codec`.
pub fn missing_codec(codec: &str) -> String {
    let extension = match codec {
        "HEVC" => "HEVC Video Extensions",
        "AV1" => "AV1 Video Extension",
        "VP8" | "VP9" => "VP9 Video Extensions",
        _ => return format!("{codec} video needs the codec pack (F5 → Windows)"),
    };
    format!("{codec} video needs the {extension} (Microsoft Store) {PACK_HINT}")
}

/// `0:07`, `12:34`, `1:02:03`.
pub fn clock(t: Duration) -> String {
    let s = t.as_secs();
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `size` shrunk (never enlarged) to fit `limit`, keeping its shape.
pub fn fit_within(size: [usize; 2], limit: [usize; 2]) -> [usize; 2] {
    let [w, h] = size.map(|v| v.max(1));
    let s = (limit[0] as f64 / w as f64)
        .min(limit[1] as f64 / h as f64)
        .min(1.0);
    [w, h].map(|v| ((v as f64 * s).round() as usize).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        assert!(is_video(Path::new("a/B.MP4")));
        assert!(is_video(Path::new("clip.mov")));
        assert!(!is_video(Path::new("main.ts")));
        assert!(!is_video(Path::new("a.jpg")));
        assert!(!is_video(Path::new("mp4")));
    }

    #[test]
    fn codecs() {
        assert_eq!(codec_name(u32::from_le_bytes(*b"H264")), "H.264");
        assert_eq!(codec_name(u32::from_le_bytes(*b"hvc1")), "HEVC");
        assert_eq!(codec_name(u32::from_le_bytes(*b"FFV1")), "FFV1");
        assert_eq!(codec_name(7), "UNKNOWN");
        assert!(missing_codec("HEVC").contains("HEVC Video Extensions"));
        assert!(missing_codec("FFV1").contains("FFV1"));
        assert_eq!(ffmpeg_codec_name("hevc"), "HEVC");
        assert_eq!(ffmpeg_codec_name("h264"), "H.264");
    }

    #[test]
    fn clocks() {
        assert_eq!(clock(Duration::from_millis(7900)), "0:07");
        assert_eq!(clock(Duration::from_secs(754)), "12:34");
        assert_eq!(clock(Duration::from_secs(3723)), "1:02:03");
    }

    #[test]
    fn sizes() {
        assert_eq!(fit_within([3840, 2160], [1920, 1200]), [1920, 1080]);
        assert_eq!(fit_within([1080, 1920], [2560, 1440]), [810, 1440]);
        assert_eq!(fit_within([640, 480], [2560, 1440]), [640, 480]);
    }
}
