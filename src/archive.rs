//! Compressed archives in `~/.mclean`: files and whole folders are packed
//! into a zip that also records where each file came from
//! (`mclean-manifest.json` inside the zip), then the originals are deleted. Restoring puts every file back in place
//! and deletes the archive; files that cannot be restored stay in it.
//!
//! The archives are plain zips: Finder or `unzip` can open them too.

use crate::actions;
use crate::util;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const MANIFEST: &str = "mclean-manifest.json";
/// Format of `mclean-manifest.json`. Archives on users' disks must stay
/// restorable: adding a field with `#[serde(default)]` is fine; renaming,
/// removing or retyping one is a breaking change that needs a new version
/// AND keeping the code that reads the older ones (see the tests using
/// `testdata/manifest-v1.json`).
const VERSION: u32 = 1;

/// Formats that are already compressed: stored as they are (deflate would
/// only burn CPU for nothing).
const COMPRESSED_EXT: [&str; 34] = [
    "jpg", "jpeg", "png", "heic", "heif", "gif", "webp", "mp3", "m4a", "aac", "ogg", "opus",
    "flac", "mp4", "mov", "m4v", "mkv", "webm", "avi", "zip", "gz", "tgz", "bz2", "xz", "7z",
    "rar", "dmg", "docx", "xlsx", "pptx", "pages", "numbers", "key", "epub",
];

/// Where archives live.
pub fn dir() -> PathBuf {
    util::home().join(".mclean")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Name inside the zip.
    pub name: String,
    /// Where the file was, and goes back to.
    pub path: PathBuf,
    pub size: u64,
    /// Space it took on disk.
    pub blocks: u64,
    pub mtime: i64,
    pub mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub title: String,
    pub created: i64,
    pub entries: Vec<Entry>,
    /// Folders archived whole (and their sub-folders, empty ones included):
    /// recreated on restore. Absent from archives of single files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<PathBuf>,
}

/// One archive of `~/.mclean`, as listed in the Restore screen.
#[derive(Debug, Clone)]
pub struct ArchiveInfo {
    pub path: PathBuf,
    pub manifest: Manifest,
    /// Space the archive takes on disk.
    pub archive_size: u64,
}

impl ArchiveInfo {
    /// Space the files will take once restored.
    pub fn restored_size(&self) -> u64 {
        self.manifest.entries.iter().map(|e| e.blocks).sum()
    }
    /// Space saved by keeping them archived.
    pub fn saved(&self) -> u64 {
        self.restored_size().saturating_sub(self.archive_size)
    }
}

#[derive(Debug, Default)]
pub struct ArchiveReport {
    pub archive: PathBuf,
    pub archived: Vec<PathBuf>,
    /// Files left in place, with the reason.
    pub skipped: Vec<(PathBuf, String)>,
    /// Space the archived files took.
    pub original: u64,
    pub archive_size: u64,
}

#[derive(Debug, Default)]
pub struct RestoreReport {
    pub restored: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    /// True when everything came back and the archive was deleted.
    pub archive_removed: bool,
}

fn blocks_of(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.blocks() * 512).unwrap_or(0)
}

fn zip_time(ts: i64) -> zip::DateTime {
    use chrono::{Datelike, TimeZone, Timelike};
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .and_then(|d| {
            zip::DateTime::from_date_and_time(
                d.year().clamp(1980, 2107) as u16,
                d.month() as u8,
                d.day() as u8,
                d.hour() as u8,
                d.minute() as u8,
                d.second() as u8,
            )
            .ok()
        })
        .unwrap_or_default()
}

fn slug(title: &str) -> String {
    let base = crate::scan::similar::zip_base_name(title);
    let s: String = base
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    let s = s.trim_matches('_').to_string();
    if s.is_empty() { "files".into() } else { s }
}

fn read_manifest<R: Read + io::Seek>(z: &mut ZipArchive<R>) -> Result<Manifest, String> {
    let mut f = z
        .by_name(MANIFEST)
        .map_err(|_| "not an mclean archive (no manifest)".to_string())?;
    let mut s = String::new();
    f.read_to_string(&mut s).map_err(|e| e.to_string())?;
    parse_manifest(&s)
}

fn parse_manifest(s: &str) -> Result<Manifest, String> {
    let m: Manifest = serde_json::from_str(s).map_err(|e| format!("unreadable manifest: {e}"))?;
    if m.version > VERSION {
        return Err(format!(
            "made by a newer mclean (format {}, this one reads up to {VERSION}): update mclean",
            m.version
        ));
    }
    Ok(m)
}

/// Writes a zip of these files at `dest`, then reads it back in full (CRC
/// checks) before returning. Files that cannot be opened are skipped.
fn write_zip(
    dest: &Path,
    title: &str,
    files: &[(PathBuf, std::fs::Metadata)],
    dirs: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<(Manifest, Vec<(PathBuf, String)>), String> {
    let out = File::create(dest).map_err(|e| format!("cannot create the archive: {e}"))?;
    let mut z = ZipWriter::new(out);
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    for (i, (p, m)) in files.iter().enumerate() {
        let file_name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        progress(i, files.len(), &file_name);
        let mut src = match File::open(p) {
            Ok(f) => f,
            Err(e) => {
                skipped.push((p.clone(), e.to_string()));
                continue;
            }
        };
        let ext = p
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let method = if COMPRESSED_EXT.contains(&ext.as_str()) {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        let name = format!("files/{:05}/{}", entries.len() + 1, file_name);
        let opts = SimpleFileOptions::default()
            .compression_method(method)
            .last_modified_time(zip_time(m.mtime()))
            .unix_permissions(m.mode() & 0o7777)
            .large_file(m.len() >= 0xFFFF_FFFF);
        z.start_file(name.as_str(), opts)
            .map_err(|e| e.to_string())?;
        let n = io::copy(&mut src, &mut z).map_err(|e| format!("{}: {e}", p.display()))?;
        if n != m.len() {
            return Err(format!("{} changed while being archived", p.display()));
        }
        entries.push(Entry {
            name,
            path: p.clone(),
            size: m.len(),
            blocks: m.blocks() * 512,
            mtime: m.mtime(),
            mode: m.mode() & 0o7777,
        });
    }
    if entries.is_empty() {
        return Err("no file could be read".into());
    }
    // The file count lives in the entries: drop it from the group title.
    let title = title.rsplit_once("  (×").map_or(title, |(t, _)| t);
    let manifest = Manifest {
        version: VERSION,
        title: title.to_string(),
        created: util::now(),
        entries,
        dirs: dirs.to_vec(),
    };
    write_manifest(&mut z, &manifest)?;
    let out = z.finish().map_err(|e| e.to_string())?;
    out.sync_all().map_err(|e| e.to_string())?;
    verify(dest, &manifest)?;
    Ok((manifest, skipped))
}

fn write_manifest<W: io::Write + io::Seek>(
    z: &mut ZipWriter<W>,
    m: &Manifest,
) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(m).map_err(|e| e.to_string())?;
    z.start_file(
        MANIFEST,
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(zip_time(util::now())),
    )
    .map_err(|e| e.to_string())?;
    io::Write::write_all(z, &json).map_err(|e| e.to_string())
}

/// Reads every entry back (the zip reader checks CRCs) and compares sizes.
fn verify(path: &Path, m: &Manifest) -> Result<(), String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut z = ZipArchive::new(f).map_err(|e| format!("archive check failed: {e}"))?;
    for e in &m.entries {
        let mut zf = z
            .by_name(&e.name)
            .map_err(|err| format!("archive check failed for {}: {err}", e.name))?;
        let n = io::copy(&mut zf, &mut io::sink())
            .map_err(|err| format!("archive check failed for {}: {err}", e.name))?;
        if n != e.size {
            return Err(format!("archive check failed for {}: wrong size", e.name));
        }
    }
    Ok(())
}

/// Rewrites an archive keeping only some of its entries (copied as they
/// are, no recompression). The new archive replaces the old one atomically.
fn keep_only(path: &Path, m: &Manifest, keep: &[Entry]) -> Result<(), String> {
    let tmp = path.with_extension("zip.part");
    let res = (|| -> Result<(), String> {
        let mut src = ZipArchive::new(File::open(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut z = ZipWriter::new(File::create(&tmp).map_err(|e| e.to_string())?);
        for e in keep {
            let f = src.by_name(&e.name).map_err(|err| err.to_string())?;
            z.raw_copy_file(f).map_err(|err| err.to_string())?;
        }
        let m2 = Manifest {
            entries: keep.to_vec(),
            ..m.clone()
        };
        write_manifest(&mut z, &m2)?;
        z.finish()
            .map_err(|e| e.to_string())?
            .sync_all()
            .map_err(|e| e.to_string())?;
        verify(&tmp, &m2)?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Archives these files and folders (taken whole) into `~/.mclean`, then
/// deletes the originals. `progress` gets (done, total, current name).
pub fn create(
    title: &str,
    paths: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<ArchiveReport, String> {
    create_in(&dir(), title, paths, progress)
}

/// Files and folders under `root`, without following symlinks. Anything
/// else (links, sockets…) is reported and stays where it is.
fn walk(
    root: &Path,
    files: &mut Vec<(PathBuf, std::fs::Metadata)>,
    dirs: &mut Vec<PathBuf>,
    skipped: &mut Vec<(PathBuf, String)>,
) {
    dirs.push(root.to_path_buf());
    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) => {
            skipped.push((root.to_path_buf(), format!("cannot read the folder: {e}")));
            return;
        }
    };
    let mut kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    kids.sort();
    for p in kids {
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => walk(&p, files, dirs, skipped),
            Ok(m) if m.is_file() => files.push((p, m)),
            Ok(_) => skipped.push((p, "not a regular file: left in place".into())),
            Err(e) => skipped.push((p, e.to_string())),
        }
    }
}

fn create_in(
    d: &Path,
    title: &str,
    paths: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<ArchiveReport, String> {
    let mut rep = ArchiveReport::default();
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for p in paths {
        if let Err(e) = actions::check_safe(p) {
            rep.skipped.push((p.clone(), format!("refused: {e}")));
            continue;
        }
        if p.starts_with(d) {
            rep.skipped
                .push((p.clone(), "refused: this is where archives live".into()));
            continue;
        }
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_file() => files.push((p.clone(), m)),
            Ok(m) if m.is_dir() => walk(p, &mut files, &mut dirs, &mut rep.skipped),
            Ok(_) => rep.skipped.push((p.clone(), "not a regular file".into())),
            Err(e) => rep.skipped.push((p.clone(), e.to_string())),
        }
    }
    // The same file reached twice (a folder and a file inside it) is taken once.
    let mut seen = std::collections::HashSet::new();
    files.retain(|(p, _)| seen.insert(p.clone()));
    dirs.sort();
    dirs.dedup();
    if files.is_empty() && !dirs.is_empty() {
        return Err("only empty folders: nothing to archive".into());
    }
    if files.is_empty() {
        return Err("nothing to archive".into());
    }
    let needed: u64 = files.iter().map(|(_, m)| m.len()).sum();
    std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    if let Some((_, avail)) = crate::scan::health::disk_free(&d.to_string_lossy())
        && avail < needed + 200_000_000
    {
        return Err(format!(
            "not enough free space: up to {} needed while the files are copied, {} free",
            util::fmt_size(needed),
            util::fmt_size(avail)
        ));
    }

    let stamp = chrono::Local::now().format("%Y-%m-%d_%H%M%S");
    let mut dest = d.join(format!("{stamp}_{}.zip", slug(title)));
    let mut n = 2;
    while dest.exists() {
        dest = d.join(format!("{stamp}_{}_{n}.zip", slug(title)));
        n += 1;
    }
    let tmp = dest.with_extension("zip.part");
    let (manifest, skipped) = match write_zip(&tmp, title, &files, &dirs, progress) {
        Ok(x) => x,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    rep.skipped.extend(skipped);
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })?;

    // The archive is checked: delete the originals, unless they changed meanwhile.
    let mut log = Vec::new();
    let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut gone = Vec::new();
    for e in &manifest.entries {
        let same = std::fs::symlink_metadata(&e.path)
            .is_ok_and(|m| m.len() == e.size && m.mtime() == e.mtime);
        if !same {
            rep.skipped.push((
                e.path.clone(),
                "changed while being archived: left in place".into(),
            ));
            continue;
        }
        match std::fs::remove_file(&e.path) {
            Ok(()) => {
                log.push(format!(
                    "{when}\tarchived\t{}\t{}",
                    e.path.display(),
                    dest.display()
                ));
                gone.push(e.clone());
            }
            Err(err) => rep
                .skipped
                .push((e.path.clone(), format!("could not delete: {err}"))),
        }
    }
    // Folders left empty go too, deepest first (restore recreates them).
    for dpath in manifest.dirs.iter().rev() {
        if std::fs::remove_dir(dpath).is_ok() {
            log.push(format!(
                "{when}\tarchived\t{}/\t{}",
                dpath.display(),
                dest.display()
            ));
        }
    }
    actions::journal(&log);
    if gone.is_empty() {
        let _ = std::fs::remove_file(&dest);
        return Err("no original could be deleted: archive dropped".into());
    }
    if gone.len() != manifest.entries.len() {
        // Only what was really removed stays archived.
        keep_only(&dest, &manifest, &gone)?;
    }
    rep.archived = gone.iter().map(|e| e.path.clone()).collect();
    rep.original = gone.iter().map(|e| e.blocks).sum();
    rep.archive_size = blocks_of(&dest);
    rep.archive = dest;
    Ok(rep)
}

/// Archives of `~/.mclean`, newest first. Unreadable ones are skipped.
pub fn list() -> Vec<ArchiveInfo> {
    list_in(&dir())
}

fn list_in(d: &Path) -> Vec<ArchiveInfo> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(d) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "zip") {
            continue;
        }
        let Ok(f) = File::open(&p) else { continue };
        let Ok(mut z) = ZipArchive::new(f) else {
            continue;
        };
        if let Ok(manifest) = read_manifest(&mut z) {
            out.push(ArchiveInfo {
                archive_size: blocks_of(&p),
                path: p,
                manifest,
            });
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.manifest.created));
    out
}

fn restore_one<R: Read + io::Seek>(z: &mut ZipArchive<R>, e: &Entry) -> Result<(), String> {
    if std::fs::symlink_metadata(&e.path).is_ok() {
        return Err("a file already exists there".into());
    }
    actions::check_safe(&e.path)?;
    let parent = e.path.parent().ok_or("no parent folder")?;
    std::fs::create_dir_all(parent).map_err(|err| format!("cannot create the folder: {err}"))?;
    let tmp = parent.join(format!(
        ".{}.mclean-restore",
        e.path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let res = (|| -> Result<(), String> {
        let mut zf = z.by_name(&e.name).map_err(|err| err.to_string())?;
        let mut out = File::create(&tmp).map_err(|err| err.to_string())?;
        let n = io::copy(&mut zf, &mut out).map_err(|err| err.to_string())?;
        if n != e.size {
            return Err("wrong size in the archive".into());
        }
        out.sync_all().map_err(|err| err.to_string())?;
        out.set_modified(UNIX_EPOCH + Duration::from_secs(e.mtime.max(0) as u64))
            .map_err(|err| err.to_string())?;
        drop(out);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(e.mode))
            .map_err(|err| err.to_string())?;
        // hard_link never replaces an existing file (rename would).
        std::fs::hard_link(&tmp, &e.path).map_err(|err| err.to_string())?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&tmp);
    res
}

/// Puts every file back where it was. Files that cannot be restored are
/// skipped and stay in the archive (alone); with none, the archive goes.
pub fn restore(
    path: &Path,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Result<RestoreReport, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut z = ZipArchive::new(f).map_err(|e| e.to_string())?;
    let manifest = read_manifest(&mut z)?;
    let mut rep = RestoreReport::default();
    let mut left = Vec::new();
    let mut log = Vec::new();
    let when = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    // Folders first, empty ones included; a failure shows up on its files.
    for d in &manifest.dirs {
        if actions::check_safe(d).is_ok() {
            let _ = std::fs::create_dir_all(d);
        }
    }
    let total = manifest.entries.len();
    for (i, e) in manifest.entries.iter().enumerate() {
        progress(i, total, &util::pretty(&e.path));
        match restore_one(&mut z, e) {
            Ok(()) => {
                log.push(format!(
                    "{when}\trestored\t{}\t{}",
                    e.path.display(),
                    path.display()
                ));
                rep.restored.push(e.path.clone());
            }
            Err(err) => {
                rep.failed.push((e.path.clone(), err));
                left.push(e.clone());
            }
        }
    }
    drop(z);
    actions::journal(&log);
    if left.is_empty() {
        std::fs::remove_file(path).map_err(|e| format!("files restored, but: {e}"))?;
        rep.archive_removed = true;
    } else if !rep.restored.is_empty() {
        keep_only(path, &manifest, &left)?;
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch folder inside the home folder (archiving refuses anything
    /// outside it), with its own archive folder.
    fn with_home<T>(name: &str, f: impl FnOnce(&Path, &Path) -> T) -> T {
        let h = util::home().join(format!(".mclean-arch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&h);
        std::fs::create_dir_all(&h).unwrap();
        let r = f(&h, &h.join("archives"));
        let _ = std::fs::remove_dir_all(&h);
        r
    }

    fn put(p: &Path, body: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn archive_then_restore_everything() {
        with_home("all", |h, ad| {
            let a = h.join("Downloads/M293_doc_cours_1.pdf");
            let b = h.join("Documents/cours/M319_doc_cours_2.docx");
            let log = h.join("Documents/server.log");
            put(&a, &vec![b'a'; 50_000]);
            put(&b, b"docx bytes");
            put(&log, "line\n".repeat(20_000).as_bytes());
            std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o600)).unwrap();
            let mtime_a = std::fs::metadata(&a).unwrap().mtime();

            let rep = create_in(
                ad,
                "M#_doc_cours_#.{docx,pdf}  (×3)",
                &[a.clone(), b.clone(), log.clone()],
                &mut |_, _, _| {},
            )
            .unwrap();
            assert_eq!(rep.archived.len(), 3);
            assert!(rep.skipped.is_empty(), "{:?}", rep.skipped);
            assert!(!a.exists() && !b.exists() && !log.exists());
            assert!(rep.archive.starts_with(ad));
            assert!(rep.archive.to_string_lossy().ends_with("_M_doc_cours.zip"));

            let l = list_in(ad);
            assert_eq!(l.len(), 1);
            assert_eq!(l[0].manifest.entries.len(), 3);
            assert_eq!(l[0].manifest.title, "M#_doc_cours_#.{docx,pdf}");
            assert!(
                l[0].archive_size < l[0].restored_size(),
                "logs compress well"
            );

            // The folder of b is gone: restore recreates it.
            std::fs::remove_dir_all(h.join("Documents/cours")).unwrap();
            let r = restore(&l[0].path, &mut |_, _, _| {}).unwrap();
            assert_eq!(r.restored.len(), 3);
            assert!(r.failed.is_empty());
            assert!(r.archive_removed);
            assert!(!l[0].path.exists());
            assert_eq!(std::fs::read(&a).unwrap(), vec![b'a'; 50_000]);
            assert_eq!(std::fs::read(&b).unwrap(), b"docx bytes");
            assert_eq!(std::fs::metadata(&a).unwrap().mtime(), mtime_a);
            assert_eq!(std::fs::metadata(&b).unwrap().mode() & 0o777, 0o600);
            assert!(list_in(ad).is_empty());
        });
    }

    #[test]
    fn failed_files_stay_archived_alone() {
        with_home("partial", |h, ad| {
            let a = h.join("Downloads/a.txt");
            let b = h.join("Downloads/b.txt");
            let c = h.join("Downloads/c.txt");
            for p in [&a, &b, &c] {
                put(p, p.to_string_lossy().as_bytes());
            }
            let rep = create_in(
                ad,
                "x  (×3)",
                &[a.clone(), b.clone(), c.clone()],
                &mut |_, _, _| {},
            )
            .unwrap();
            // Something new now sits where b was: it must not be overwritten.
            put(&b, b"new b");
            let r = restore(&rep.archive, &mut |_, _, _| {}).unwrap();
            assert_eq!(r.restored.len(), 2);
            assert_eq!(r.failed.len(), 1);
            assert_eq!(r.failed[0].0, b);
            assert!(!r.archive_removed);
            assert_eq!(std::fs::read(&b).unwrap(), b"new b");
            let l = list_in(ad);
            assert_eq!(l.len(), 1);
            assert_eq!(l[0].manifest.entries.len(), 1);
            assert_eq!(l[0].manifest.entries[0].path, b);

            // Once the spot is free again, the last file comes back too.
            std::fs::remove_file(&b).unwrap();
            let r = restore(&l[0].path, &mut |_, _, _| {}).unwrap();
            assert!(r.archive_removed);
            assert_eq!(std::fs::read(&b).unwrap(), b.to_string_lossy().as_bytes());
        });
    }

    // ── Manifest format: archives already on disk must stay restorable ──

    const V1: &str = include_str!("../testdata/manifest-v1.json");

    fn v1_manifest() -> Manifest {
        Manifest {
            version: 1,
            title: "M#_doc_cours_#.{docx,pdf}".into(),
            created: 1_796_590_400,
            entries: vec![
                Entry {
                    name: "files/00001/M293_doc_cours_7.pdf".into(),
                    path: "/Users/florian/Downloads/M293_doc_cours_7.pdf".into(),
                    size: 1_397_760,
                    blocks: 1_400_832,
                    mtime: 1_795_000_000,
                    mode: 0o644,
                },
                Entry {
                    name: "files/00002/Capture d’écran 2021-11-03 à 09.34.00.png".into(),
                    path:
                        "/Users/florian/Documents/cours/Capture d’écran 2021-11-03 à 09.34.00.png"
                            .into(),
                    size: 11,
                    blocks: 4096,
                    mtime: 1_635_928_440,
                    mode: 0o600,
                },
            ],
            dirs: vec![],
        }
    }

    const BREAKING: &str = "mclean-manifest.json changed in a breaking way: archives already \
        on disk would no longer restore. Add fields with #[serde(default)] only, or bump \
        VERSION and keep reading testdata/manifest-v1.json";

    #[test]
    fn manifest_v1_still_reads() {
        let m = parse_manifest(V1).expect(BREAKING);
        let want = v1_manifest();
        assert_eq!(m.version, 1);
        assert_eq!(m.title, want.title);
        assert_eq!(m.created, want.created);
        assert_eq!(m.entries.len(), 2);
        for (a, b) in m.entries.iter().zip(&want.entries) {
            assert_eq!(
                (&a.name, &a.path, a.size, a.blocks, a.mtime, a.mode),
                (&b.name, &b.path, b.size, b.blocks, b.mtime, b.mode),
                "{BREAKING}"
            );
        }
    }

    #[test]
    fn manifest_v1_is_written_the_same() {
        // Field names, types and nesting of what mclean writes today.
        let written: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&v1_manifest()).unwrap()).unwrap();
        let fixture: serde_json::Value = serde_json::from_str(V1).unwrap();
        assert_eq!(written, fixture, "{BREAKING}");
        assert_eq!(
            VERSION, 1,
            "new format version: add a testdata/manifest-vN.json and tests"
        );
    }

    const V1_DIRS: &str = include_str!("../testdata/manifest-v1-dirs.json");

    #[test]
    fn manifest_v1_with_folders_is_stable() {
        // Archives of whole folders list their folders in "dirs".
        let m = parse_manifest(V1_DIRS).expect(BREAKING);
        assert_eq!(m.dirs.len(), 3, "{BREAKING}");
        assert_eq!(
            m.dirs[2],
            PathBuf::from("/Users/florian/Downloads/M162-arielle/Semaine 2/vide")
        );
        let written: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&m).unwrap()).unwrap();
        let fixture: serde_json::Value = serde_json::from_str(V1_DIRS).unwrap();
        assert_eq!(written, fixture, "{BREAKING}");
    }

    #[test]
    fn manifest_extra_fields_are_ignored() {
        // A later mclean may add fields: this one must still read the archive.
        let mut v: serde_json::Value = serde_json::from_str(V1).unwrap();
        v["source"] = "similar".into();
        v["entries"][0]["sha256"] = "abc".into();
        assert!(parse_manifest(&v.to_string()).is_ok());
    }

    #[test]
    fn manifest_from_a_newer_mclean_is_refused() {
        let mut v: serde_json::Value = serde_json::from_str(V1).unwrap();
        v["version"] = (VERSION + 1).into();
        let e = parse_manifest(&v.to_string()).unwrap_err();
        assert!(e.contains("newer mclean"), "{e}");
    }

    #[test]
    fn v1_archive_built_by_hand_restores() {
        // An archive laid out exactly like a v1 one, written without create():
        // restore must not depend on how today's code writes archives.
        with_home("v1zip", |h, ad| {
            std::fs::create_dir_all(ad).unwrap();
            let target = h.join("Downloads/cours/rapport final.txt");
            // Built from the v1 fixture text, not from today's structs.
            let mut v: serde_json::Value = serde_json::from_str(V1).unwrap();
            let mut e = v["entries"][0].clone();
            e["name"] = "files/00001/rapport final.txt".into();
            e["path"] = target.to_string_lossy().as_ref().into();
            e["size"] = 5.into();
            v["entries"] = serde_json::Value::Array(vec![e]);
            let json = serde_json::to_string_pretty(&v).unwrap();
            let zp = ad.join("2026-12-07_100000_rapport.zip");
            let mut z = ZipWriter::new(File::create(&zp).unwrap());
            let o = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            z.start_file("files/00001/rapport final.txt", o).unwrap();
            io::Write::write_all(&mut z, b"hello").unwrap();
            z.start_file(MANIFEST, o).unwrap();
            io::Write::write_all(&mut z, json.as_bytes()).unwrap();
            z.finish().unwrap();

            let l = list_in(ad);
            assert_eq!(l.len(), 1, "{BREAKING}");
            let r = restore(&zp, &mut |_, _, _| {}).expect(BREAKING);
            assert!(r.archive_removed, "{:?}", r.failed);
            assert_eq!(std::fs::read(&target).unwrap(), b"hello");
            assert_eq!(std::fs::metadata(&target).unwrap().mtime(), 1_795_000_000);
            assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
        });
    }

    #[test]
    fn whole_folder_round_trip() {
        with_home("folder", |h, ad| {
            let root = h.join("Downloads/M162-arielle");
            put(&root.join("Semaine 1/cours.pdf"), b"pdf");
            put(&root.join("Semaine 1/notes/a.txt"), b"a");
            put(&root.join("readme.md"), b"hi");
            std::fs::create_dir_all(root.join("Semaine 2/vide")).unwrap();
            let lone = h.join("Desktop/lone.txt");
            put(&lone, b"lone");
            // A folder and a file inside it: the file is taken once.
            let rep = create_in(
                ad,
                "M162-arielle",
                &[root.clone(), root.join("readme.md"), lone.clone()],
                &mut |_, _, _| {},
            )
            .unwrap();
            assert_eq!(rep.archived.len(), 4, "{:?}", rep.skipped);
            assert!(!root.exists(), "emptied folders are removed");
            assert!(!lone.exists());
            assert!(h.join("Downloads").exists());

            let l = list_in(ad);
            assert!(l[0].manifest.dirs.contains(&root.join("Semaine 2/vide")));
            let r = restore(&l[0].path, &mut |_, _, _| {}).unwrap();
            assert!(r.archive_removed, "{:?}", r.failed);
            assert_eq!(
                std::fs::read(root.join("Semaine 1/notes/a.txt")).unwrap(),
                b"a"
            );
            assert_eq!(std::fs::read(&lone).unwrap(), b"lone");
            assert!(
                root.join("Semaine 2/vide").is_dir(),
                "empty folders come back"
            );
        });
    }

    #[test]
    fn links_inside_a_folder_stay() {
        with_home("links", |h, ad| {
            let root = h.join("Documents/proj");
            put(&root.join("a.txt"), b"a");
            std::os::unix::fs::symlink("/etc/hosts", root.join("link")).unwrap();
            let rep =
                create_in(ad, "proj", std::slice::from_ref(&root), &mut |_, _, _| {}).unwrap();
            assert_eq!(rep.archived, vec![root.join("a.txt")]);
            assert_eq!(rep.skipped.len(), 1);
            assert!(
                root.join("link").symlink_metadata().is_ok(),
                "the link stays"
            );
            assert!(root.is_dir(), "a folder that is not empty stays");
        });
    }

    #[test]
    fn never_archives_the_archives() {
        with_home("self", |h, ad| {
            put(&ad.join("old.zip"), b"zip");
            assert!(create_in(ad, "x", &[ad.join("old.zip")], &mut |_, _, _| {}).is_err());
            assert!(ad.join("old.zip").exists());
            let _ = h;
        });
    }

    #[test]
    fn refuses_outside_home_and_missing_files() {
        with_home("refuse", |h, ad| {
            let ok = h.join("Downloads/ok.txt");
            put(&ok, b"ok");
            let rep = create_in(
                ad,
                "t",
                &[
                    ok.clone(),
                    PathBuf::from("/etc/hosts"),
                    h.join("Downloads/gone.txt"),
                ],
                &mut |_, _, _| {},
            )
            .unwrap();
            assert_eq!(rep.archived, vec![ok]);
            assert_eq!(rep.skipped.len(), 2);
            assert!(PathBuf::from("/etc/hosts").exists());
        });
    }
}
