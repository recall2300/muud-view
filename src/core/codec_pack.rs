//! The optional codec pack: one DLL (FFmpeg's decoders, see `codec-pack/`)
//! for videos Windows cannot play. It is not part of the exe; it is
//! downloaded from this project's GitHub releases only when the user asks
//! (F5 → Windows), checked against the release's checksum, and kept in the
//! data folder. Used by `crate::platform::codec_pack`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};

use super::update::{expected_hash, sha256, REPO};

/// Release of the pack this build works with (`codec-pack/VERSION`).
pub const VERSION: u32 = 1;
pub const DLL: &str = "muud-codecs.dll";
/// Largest file accepted out of the archive.
const MAX_FILE: u64 = 256 * 1024 * 1024;

pub fn archive_name() -> String {
    format!("muud-codecs-{VERSION}-windows-x64.zip")
}

pub fn download_url(file: &str) -> String {
    format!("https://github.com/{REPO}/releases/download/codecs-{VERSION}/{file}")
}

/// Where the pack lives. Each version has its own folder, so a newer app
/// never loads an older pack.
pub fn dir() -> PathBuf {
    super::log::data_dir()
        .join("codecs")
        .join(VERSION.to_string())
}

pub enum Event {
    /// Downloaded so far, in percent.
    Progress(u8),
    Installed,
    Failed(String),
}

/// Downloads, checks and unpacks the pack (on a thread).
pub fn install() -> Receiver<Event> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let result = download(&mut |p| {
            let _ = tx.send(Event::Progress(p));
        })
        .and_then(|zip| unpack(&zip, &dir()))
        .and_then(|()| crate::platform::codec_pack::load());
        let _ = tx.send(match result {
            Ok(()) => Event::Installed,
            Err(e) => Event::Failed(e),
        });
    });
    rx
}

fn download(progress: &mut dyn FnMut(u8)) -> Result<Vec<u8>, String> {
    use crate::platform::http::get;
    let name = archive_name();
    let sums = get(&download_url("SHA256SUMS.txt"), true, &mut |_, _| {})?;
    if sums.status != 200 {
        return Err(format!("download failed (HTTP {})", sums.status));
    }
    let want = expected_hash(&String::from_utf8_lossy(&sums.body), &name)
        .ok_or("the release has no checksum for the codec pack")?;
    let mut last = 0;
    let file = get(&download_url(&name), true, &mut |n, total| {
        let p = (n * 100 / total.unwrap_or(u64::MAX).max(1)).min(100) as u8;
        if p != last {
            last = p;
            progress(p);
        }
    })?;
    if file.status != 200 {
        return Err(format!("download failed (HTTP {})", file.status));
    }
    if sha256(&file.body) != want {
        return Err("downloaded file does not match its checksum".into());
    }
    Ok(file.body)
}

/// Unpacks the (verified) archive into `dir`. The DLL comes last and by
/// renaming, so an interrupted installation is never taken for a whole one.
fn unpack(zip: &[u8], dir: &Path) -> Result<(), String> {
    let text = |e: std::io::Error| format!("cannot write the codec pack ({e})");
    let mut zip =
        zip::ZipArchive::new(std::io::Cursor::new(zip)).map_err(|e| format!("damaged ({e})"))?;
    std::fs::create_dir_all(dir).map_err(text)?;
    let mut dll = None;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| format!("damaged ({e})"))?;
        // `enclosed_name` refuses paths that lead out of the folder.
        let name = f.enclosed_name().ok_or("damaged (file name)")?;
        if f.is_dir() {
            continue;
        }
        let mut bytes = Vec::new();
        f.by_ref()
            .take(MAX_FILE)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("damaged ({e})"))?;
        if name == Path::new(DLL) {
            dll = Some(bytes);
            continue;
        }
        let to = dir.join(name);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(text)?;
        }
        std::fs::write(to, bytes).map_err(text)?;
    }
    let new = dir.join(format!("{DLL}.new"));
    std::fs::write(&new, dll.ok_or("damaged (no codecs inside)")?).map_err(text)?;
    move_aside(dir);
    std::fs::rename(&new, dir.join(DLL)).map_err(text)
}

/// A loaded DLL cannot be deleted, but it can be renamed.
fn move_aside(dir: &Path) -> bool {
    let dll = dir.join(DLL);
    if std::fs::remove_file(&dll).is_ok() || !dll.exists() {
        return true;
    }
    (0..100)
        .map(|i| dir.join(format!("{DLL}.old{i}")))
        .find(|p| !p.exists())
        .is_some_and(|old| std::fs::rename(&dll, old).is_ok())
}

/// Removes the pack. What is still in use goes at the next start.
pub fn remove() -> Result<(), String> {
    let dir = dir();
    if !move_aside(&dir) {
        return Err("the codec pack is in use".into());
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Leftovers: packs of other versions and files that were in use when they
/// were removed. Only for the app's own start.
pub fn clean_up() {
    clean(&dir());
}

fn clean(dir: &Path) {
    for d in dir
        .parent()
        .and_then(|p| std::fs::read_dir(p).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        // Folders are named by version number; nothing else is ours.
        let ours = d
            .file_name()
            .to_str()
            .is_some_and(|n| n.parse::<u32>().is_ok());
        if ours && (d.path() != dir || !dir.join(DLL).exists()) {
            let _ = std::fs::remove_dir_all(d.path());
        }
    }
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        if name.starts_with(DLL) && name != DLL {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, bytes) in files {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(bytes).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    #[test]
    fn the_version_matches_the_build_script() {
        assert_eq!(
            include_str!("../../codec-pack/VERSION").trim(),
            VERSION.to_string()
        );
        assert!(download_url(&archive_name()).ends_with(&format!(
            "/releases/download/codecs-{VERSION}/muud-codecs-{VERSION}-windows-x64.zip"
        )));
    }

    #[test]
    fn unpacks_replaces_and_cleans_up() {
        let root = crate::core::archive::tests::temp_dir("codec-pack");
        let dir = root.join("codecs").join("7");
        unpack(&zip_of(&[(DLL, b"one"), ("licenses/a.txt", b"L")]), &dir).unwrap();
        unpack(&zip_of(&[(DLL, b"two")]), &dir).unwrap();
        assert_eq!(std::fs::read(dir.join(DLL)).unwrap(), b"two");
        assert_eq!(std::fs::read(dir.join("licenses/a.txt")).unwrap(), b"L");

        std::fs::write(dir.join(format!("{DLL}.old0")), b"x").unwrap();
        let older = root.join("codecs").join("6");
        let other = root.join("codecs").join("notes");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        clean(&dir);
        assert!(dir.join(DLL).exists() && !dir.join(format!("{DLL}.old0")).exists());
        assert!(!older.exists() && other.exists());

        // Removed while it was in use: gone at the next start.
        std::fs::remove_file(dir.join(DLL)).unwrap();
        clean(&dir);
        assert!(!dir.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The archive that is published (`MUUD_CODECS_ZIP`, set in CI).
    #[test]
    fn codec_pack_archive_unpacks() {
        let Some(zip) = std::env::var_os("MUUD_CODECS_ZIP") else {
            return;
        };
        let root = crate::core::archive::tests::temp_dir("codec-pack-real");
        unpack(&std::fs::read(zip).unwrap(), &root).unwrap();
        assert!(std::fs::metadata(root.join(DLL)).unwrap().len() > 1_000_000);
        for f in ["README.md", "BUILD.txt", "LICENSE-FFmpeg-LGPL-2.1.txt"] {
            assert!(root.join(f).exists(), "{f}");
        }
        assert!(std::fs::read_dir(root.join("licenses")).unwrap().count() >= 3);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn bad_archives_install_nothing() {
        let root = crate::core::archive::tests::temp_dir("codec-pack-bad");
        let dir = root.join("1");
        assert!(unpack(b"not a zip", &dir).is_err());
        assert!(unpack(&zip_of(&[("readme.txt", b"x")]), &dir).is_err());
        assert!(unpack(&zip_of(&[("../out.txt", b"x"), (DLL, b"x")]), &dir).is_err());
        assert!(!dir.join(DLL).exists() && !root.join("out.txt").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
