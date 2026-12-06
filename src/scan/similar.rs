//! Groups of similar files: same type, names that look alike, each file
//! small on its own but heavy all together (screenshots, camera exports,
//! numbered logs, "report (1).pdf", "report final v2.docx"…).
//!
//! 1. Bucket by type family (documents, images, slides…: a .pdf and a .docx
//!    are both documents); other extensions are their own type.
//! 2. Normalize each name: lowercase, every run of digits becomes `#`,
//!    separators (`_ - . space`) become one space. "Screenshot 2024-01-02
//!    at 10.11.12" and "Screenshot 2025-07-30 at 09.00.01" get the same key.
//! 3. Merge keys whose Levenshtein distance is within a threshold relative
//!    to their length (catches "copy", "(1)", "final", "v2"…). Keys are
//!    taken heaviest first and each joins the first group whose reference
//!    key is close enough, so groups never drift by chaining.

use crate::model::{Category, Finding, Risk};
use crate::scan::home::FileInfo;
use crate::util;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Files below this size are ignored (not worth the memory).
pub const MIN_FILE_BYTES: u64 = 32 * 1024;
/// Max Levenshtein distance between two normalized names, as a share of the
/// longer name (0.25 = up to 1 edit every 4 characters, at least 1 edit).
pub const MAX_DISTANCE_RATIO: f64 = 0.25;
/// A group needs at least this many files…
pub const MIN_GROUP_FILES: usize = 5;
/// …and at least this much space on disk.
pub const MIN_GROUP_BYTES: u64 = 5 * 1_000_000;
/// Beyond this many distinct names in one type, only exact keys are merged
/// (fuzzy matching would be too slow).
const MAX_FUZZY_KEYS: usize = 20_000;

/// Lowercase, digit runs → `#`, separators → single space, trimmed.
pub fn normalize(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len());
    let mut prev_digit = false;
    let mut prev_space = true;
    for c in stem.chars().flat_map(|c| c.to_lowercase()) {
        if c.is_ascii_digit() {
            if !prev_digit {
                out.push('#');
            }
            prev_digit = true;
            prev_space = false;
        } else if c == '_' || c == '-' || c == '.' || c.is_whitespace() {
            if !prev_space {
                out.push(' ');
            }
            prev_digit = false;
            prev_space = true;
        } else {
            out.push(c);
            prev_digit = false;
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Pattern shown to the user: the real name with digit runs replaced by `#`.
fn display_pattern(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_digit = false;
    for c in name.chars() {
        if c.is_ascii_digit() {
            if !prev_digit {
                out.push('#');
            }
            prev_digit = true;
        } else {
            out.push(c);
            prev_digit = false;
        }
    }
    out
}

/// Levenshtein distance between `a` and `b` if it is at most `k`, else None.
/// Stops as soon as a whole row exceeds `k`.
#[cfg(test)]
pub fn levenshtein_within(a: &[char], b: &[char], k: usize) -> Option<usize> {
    let mut buf = (Vec::new(), Vec::new());
    levenshtein_buf(a, b, k, &mut buf)
}

/// Same, reusing the two row buffers between calls.
fn levenshtein_buf(
    a: &[char],
    b: &[char],
    k: usize,
    (prev, cur): &mut (Vec<usize>, Vec<usize>),
) -> Option<usize> {
    if a.len().abs_diff(b.len()) > k {
        return None;
    }
    prev.clear();
    prev.extend(0..=b.len());
    cur.clear();
    cur.resize(b.len() + 1, 0);
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        let mut row_min = cur[0];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
            row_min = row_min.min(cur[j + 1]);
        }
        if row_min > k {
            return None;
        }
        std::mem::swap(prev, cur);
    }
    let d = prev[b.len()];
    (d <= k).then_some(d)
}

/// Character counts in 32 buckets. One edit changes the histogram by at most
/// 2 (L1), so L1 / 2 is a cheap lower bound of the Levenshtein distance.
fn histogram(s: &[char]) -> [u8; 32] {
    let mut h = [0u8; 32];
    for &c in s {
        let b = &mut h[(c as u32 % 32) as usize];
        *b = b.saturating_add(1);
    }
    h
}

fn histogram_l1(a: &[u8; 32], b: &[u8; 32]) -> usize {
    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as usize).sum()
}

/// Edits allowed between two names of these lengths.
fn allowed(len_a: usize, len_b: usize) -> usize {
    ((len_a.max(len_b) as f64 * MAX_DISTANCE_RATIO).floor() as usize).max(1)
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Families of extensions that count as the same type.
const FAMILIES: [(&str, &[&str]); 7] = [
    (
        "documents",
        &[
            "pdf", "doc", "docx", "odt", "rtf", "pages", "txt", "md", "tex", "epub",
        ],
    ),
    ("presentations", &["ppt", "pptx", "key", "odp"]),
    (
        "spreadsheets",
        &["xls", "xlsx", "numbers", "ods", "csv", "tsv"],
    ),
    (
        "images",
        &[
            "jpg", "jpeg", "png", "heic", "heif", "gif", "bmp", "tif", "tiff", "webp", "raw",
            "cr2", "cr3", "nef", "arw", "dng", "psd", "svg",
        ],
    ),
    (
        "videos",
        &["mp4", "mov", "m4v", "avi", "mkv", "webm", "mts"],
    ),
    (
        "audio",
        &[
            "mp3", "m4a", "wav", "aif", "aiff", "flac", "ogg", "aac", "opus",
        ],
    ),
    (
        "archives",
        &["zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz"],
    ),
];

/// The type a file is grouped by: its family, or `.ext` for other files.
pub fn file_type(ext: &str) -> String {
    FAMILIES
        .iter()
        .find(|(_, exts)| exts.contains(&ext))
        .map(|(name, _)| name.to_string())
        .unwrap_or_else(|| format!(".{ext}"))
}

fn stem_of(p: &Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Clusters the normalized keys of one file type. Returns, for each key
/// index, the index of its group's reference key.
fn cluster_keys(keys: &[(String, u64)]) -> Vec<usize> {
    // Heaviest keys first: they become the references.
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(keys[i].1));
    let chars: Vec<Vec<char>> = keys.iter().map(|(k, _)| k.chars().collect()).collect();
    let hists: Vec<[u8; 32]> = chars.iter().map(|c| histogram(c)).collect();
    let mut buf = (Vec::new(), Vec::new());
    let mut owner: Vec<usize> = (0..keys.len()).collect();
    // References indexed by length, to only compare names of close lengths.
    let mut refs: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let fuzzy = keys.len() <= MAX_FUZZY_KEYS;
    for &i in &order {
        let l = chars[i].len();
        let mut found = None;
        if fuzzy {
            // Any reference of length m with |l - m| <= allowed(l, m).
            let lo = ((l as f64) * (1.0 - MAX_DISTANCE_RATIO)).floor() as usize;
            let hi = ((l as f64) / (1.0 - MAX_DISTANCE_RATIO)).ceil() as usize + 1;
            'search: for (_, ids) in refs.range(lo.saturating_sub(1)..=hi) {
                for &r in ids {
                    let k = allowed(l, chars[r].len());
                    if histogram_l1(&hists[i], &hists[r]) > 2 * k {
                        continue;
                    }
                    if levenshtein_buf(&chars[i], &chars[r], k, &mut buf).is_some() {
                        found = Some(r);
                        break 'search;
                    }
                }
            }
        }
        match found {
            Some(r) => owner[i] = r,
            None => refs.entry(l).or_default().push(i),
        }
    }
    owner
}

pub fn find(files: Vec<FileInfo>, progress: &(dyn Fn(&str) + Sync)) -> Vec<Finding> {
    // type → normalized key → files
    let mut by_type: HashMap<String, HashMap<String, Vec<FileInfo>>> = HashMap::new();
    for f in files {
        let stem = stem_of(&f.path);
        if stem.is_empty() || stem.starts_with('.') {
            continue;
        }
        let key = normalize(&stem);
        if key.is_empty() {
            continue;
        }
        by_type
            .entry(file_type(&ext_of(&f.path)))
            .or_default()
            .entry(key)
            .or_default()
            .push(f);
    }
    progress(&format!("similar files: {} file types", by_type.len()));

    let mut out = Vec::new();
    for (ty, keyed) in by_type {
        // Quick exit: the whole type is too light to ever make a group.
        let type_bytes: u64 = keyed.values().flatten().map(|f| f.blocks).sum();
        let type_files: usize = keyed.values().map(|v| v.len()).sum();
        if type_bytes < MIN_GROUP_BYTES || type_files < MIN_GROUP_FILES {
            continue;
        }
        let mut entries: Vec<(String, Vec<FileInfo>)> = keyed.into_iter().collect();
        let weights: Vec<(String, u64)> = entries
            .iter()
            .map(|(k, v)| (k.clone(), v.iter().map(|f| f.blocks).sum()))
            .collect();
        let owner = cluster_keys(&weights);
        let mut groups: HashMap<usize, Vec<FileInfo>> = HashMap::new();
        for (i, (_, v)) in entries.iter_mut().enumerate() {
            groups.entry(owner[i]).or_default().append(v);
        }
        for (r, g) in groups {
            if let Some(fi) = to_finding(&ty, &entries[r].0, g) {
                out.push(fi);
            }
        }
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.size));
    out
}

fn to_finding(ty: &str, key: &str, g: Vec<FileInfo>) -> Option<Finding> {
    let size: u64 = g.iter().map(|f| f.blocks).sum();
    if g.len() < MIN_GROUP_FILES || size < MIN_GROUP_BYTES {
        return None;
    }
    build(ty, key, g)
}

/// Updates a group after some of its files were deleted elsewhere. Returns
/// false when fewer than two files are left.
pub fn refresh(f: &mut Finding) -> bool {
    let g: Vec<FileInfo> = f.paths.iter().filter_map(|p| FileInfo::stat(p)).collect();
    if g.len() < 2 {
        return false;
    }
    let Some((ty, key)) =
        f.id.strip_prefix("sim:")
            .and_then(|s| s.split_once(':'))
            .map(|(t, k)| (t.to_string(), k.to_string()))
    else {
        return true;
    };
    let Some(fresh) = build(&ty, &key, g) else {
        return false;
    };
    f.title = fresh.title;
    f.explanation = fresh.explanation;
    f.size = fresh.size;
    f.last_used = fresh.last_used;
    f.paths = fresh.paths;
    let left: std::collections::HashSet<&PathBuf> = f.paths.iter().collect();
    if let Some(ch) = &mut f.children {
        ch.retain(|c| left.contains(&c.path));
    }
    true
}

/// The finding for one group, whatever its size.
fn build(ty: &str, key: &str, mut g: Vec<FileInfo>) -> Option<Finding> {
    if g.is_empty() {
        return None;
    }
    let size: u64 = g.iter().map(|f| f.blocks).sum();
    g.sort_by(|a, b| b.blocks.cmp(&a.blocks).then_with(|| a.path.cmp(&b.path)));

    // Display pattern from a file whose own key is the reference key.
    let sample = g
        .iter()
        .find(|f| normalize(&stem_of(&f.path)) == key)
        .unwrap_or(&g[0]);
    // Extensions in the group, most frequent first.
    let mut exts: HashMap<String, usize> = HashMap::new();
    for f in &g {
        *exts.entry(ext_of(&f.path)).or_default() += 1;
    }
    let mut exts: Vec<(String, usize)> = exts.into_iter().collect();
    exts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let exts: Vec<String> = exts.into_iter().map(|(e, _)| e).collect();
    let stem = display_pattern(&stem_of(&sample.path));
    let pattern = match exts.as_slice() {
        [e] if e.is_empty() => stem,
        [e] => format!("{stem}.{e}"),
        _ => format!("{stem}.{{{}}}", exts.join(",")),
    };
    let distinct_keys = {
        let mut ks: Vec<String> = g.iter().map(|f| normalize(&stem_of(&f.path))).collect();
        ks.sort();
        ks.dedup();
        ks.len()
    };

    // Where they live: the two most used folders.
    let mut dirs: HashMap<PathBuf, usize> = HashMap::new();
    for f in &g {
        if let Some(p) = f.path.parent() {
            *dirs.entry(p.to_path_buf()).or_default() += 1;
        }
    }
    let mut dirs: Vec<(PathBuf, usize)> = dirs.into_iter().collect();
    dirs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut where_ = dirs
        .iter()
        .take(2)
        .map(|(d, n)| format!("{} ({n})", util::pretty(d)))
        .collect::<Vec<_>>()
        .join(", ");
    if dirs.len() > 2 {
        where_.push_str(&format!(" and {} other folders", dirs.len() - 2));
    }

    let oldest = g.iter().map(|f| f.mtime).min()?;
    let newest = g.iter().map(|f| f.mtime).max()?;
    let type_label = match (ty, exts.as_slice()) {
        (".", _) => "files without extension".to_string(),
        (_, [e]) => format!(".{e} files"),
        _ => format!(
            "{ty} ({})",
            exts.iter()
                .map(|e| format!(".{e}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let variants = if distinct_keys > 1 {
        format!(", {distinct_keys} name variants")
    } else {
        String::new()
    };

    let (from, to) = (util::fmt_age(oldest), util::fmt_age(newest));
    let when = if from == to {
        format!("Modified {to}")
    } else {
        format!("Modified from {from} to {to}")
    };

    let mut fi = Finding::new(
        Category::Similar,
        format!("sim:{ty}:{key}"),
        format!("{pattern}  (×{})", g.len()),
    );
    fi.explanation = format!(
        "{} {type_label} with similar names{variants}, {} each on average. \
         In {where_}. {when}.",
        g.len(),
        util::fmt_size(size / g.len() as u64),
    );
    fi.paths = g.iter().map(|f| f.path.clone()).collect();
    fi.size = size;
    fi.risk = Risk::Review;
    fi.last_used = Some(newest);
    Some(fi)
}

/// Zipping a group whose files all sit in the same folder.
pub struct ZipPlan {
    pub dir: PathBuf,
    /// Archive to create, next to the files (never overwrites one).
    pub zip: PathBuf,
    /// File names, relative to `dir`.
    pub names: Vec<String>,
}

impl ZipPlan {
    /// The command, reading the file names from `list` (one per line).
    pub fn command(&self, list: &Path) -> String {
        let zip = self.zip.file_name().unwrap_or_default().to_string_lossy();
        format!(
            "cd {} && zip {} -@ < {}",
            util::sh_quote(&self.dir.to_string_lossy()),
            util::sh_quote(&zip),
            util::sh_quote(&list.to_string_lossy())
        )
    }
}

/// A zip is offered only when every file of the group is in one folder.
pub fn zip_plan(f: &Finding) -> Option<ZipPlan> {
    if f.category != Category::Similar || f.paths.len() < 2 {
        return None;
    }
    let dir = f.paths[0].parent()?;
    if !f.paths.iter().all(|p| p.parent() == Some(dir)) {
        return None;
    }
    let names: Vec<String> = f
        .paths
        .iter()
        .map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect::<Option<_>>()?;
    if names.iter().any(|n| n.contains('\n')) {
        return None;
    }
    let base = zip_base_name(&f.title);
    let mut zip = dir.join(format!("{base}.zip"));
    let mut n = 2;
    while std::fs::symlink_metadata(&zip).is_ok() {
        zip = dir.join(format!("{base} {n}.zip"));
        n += 1;
    }
    Some(ZipPlan {
        dir: dir.to_path_buf(),
        zip,
        names,
    })
}

/// Archive name from a group title: "M#_doc_cours_#.{docx,pdf}  (×22)"
/// gives "M_doc_cours", "Screenshot #-#-# at #.#.#.png  (×20)" gives
/// "Screenshot at".
pub fn zip_base_name(title: &str) -> String {
    let pattern = title.rsplit_once("  (×").map_or(title, |(p, _)| p);
    let stem = match pattern.rfind(".{") {
        Some(i) => &pattern[..i],
        None => pattern.rsplit_once('.').map_or(pattern, |(s, _)| s),
    };
    let is_sep = |c: char| c == ' ' || c == '_' || c == '-' || c == '.';
    let mut out = String::new();
    let mut in_sep = false;
    for c in stem.chars().filter(|&c| c != '#' && c != '/' && c != ':') {
        if is_sep(c) {
            if !in_sep {
                out.push(c);
            }
            in_sep = true;
        } else {
            out.push(c);
            in_sep = false;
        }
    }
    let out = out.trim_matches(is_sep);
    if out.is_empty() {
        "similar files".into()
    } else {
        out.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fi(path: &str, size: u64) -> FileInfo {
        FileInfo {
            path: path.into(),
            size,
            blocks: size,
            dev: 1,
            ino: 0,
            mtime: 0,
        }
    }

    fn lev(a: &str, b: &str, k: usize) -> Option<usize> {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        levenshtein_within(&a, &b, k)
    }

    #[test]
    fn normalizes_numbers_and_separators() {
        assert_eq!(
            normalize("Screenshot 2024-01-02 at 10.11.12"),
            normalize("Screenshot 2025-12-31 at 09.00.01")
        );
        assert_eq!(normalize("IMG_1234"), "img #");
        assert_eq!(normalize("  report__final-- "), "report final");
    }

    #[test]
    fn bounded_levenshtein() {
        assert_eq!(lev("kitten", "sitting", 3), Some(3));
        assert_eq!(lev("kitten", "sitting", 2), None);
        assert_eq!(lev("", "abc", 3), Some(3));
        assert_eq!(lev("abc", "abc", 0), Some(0));
        assert_eq!(lev("a", "abcdef", 2), None);
    }

    #[test]
    fn groups_by_type_and_name() {
        let mb = 1_000_000;
        let mut files = Vec::new();
        for i in 0..10 {
            files.push(fi(
                &format!("/h/Desktop/Screenshot 2024-01-{i:02} at 10.11.12.png"),
                3 * mb,
            ));
        }
        // Variants of the same name, same type.
        files.push(fi(
            "/h/Desktop/Screenshot 2024-01-01 at 10.11.12 (2).png",
            3 * mb,
        ));
        files.push(fi(
            "/h/Desktop/Screenshot copy 2024-01-01 at 10.11.12.png",
            3 * mb,
        ));
        // Same names, other type: its own group, too light to show.
        for i in 0..10 {
            files.push(fi(
                &format!("/h/Desktop/Screenshot 2024-01-{i:02} at 10.11.12.txt"),
                100_000,
            ));
        }
        // Different name, same type: not merged.
        for i in 0..8 {
            files.push(fi(&format!("/h/Pictures/holiday_beach_{i}.png"), 4 * mb));
        }
        let out = find(files, &|_| {});
        assert_eq!(
            out.len(),
            2,
            "{:?}",
            out.iter().map(|f| &f.title).collect::<Vec<_>>()
        );
        assert_eq!(out[0].paths.len(), 12);
        assert_eq!(out[0].size, 36 * mb);
        assert!(out[0].title.starts_with("Screenshot #-#-# at #.#.#.png"));
        assert_eq!(out[1].paths.len(), 8);
        assert!(out[0].paths.iter().all(|p| p.extension().unwrap() == "png"));
    }

    #[test]
    fn same_family_is_one_type() {
        let mut files = Vec::new();
        for i in 1..=4 {
            files.push(fi(
                &format!("/h/Downloads/M293_doc_cours_{i}.pdf"),
                1_000_000,
            ));
            files.push(fi(
                &format!("/h/Downloads/M319_doc_cours_{i}.docx"),
                800_000,
            ));
        }
        // Same name pattern, other family: not merged.
        for i in 1..=5 {
            files.push(fi(
                &format!("/h/Downloads/M293_doc_cours_{i}.pptx"),
                2_000_000,
            ));
        }
        let out = find(files, &|_| {});
        assert_eq!(
            out.len(),
            2,
            "{:?}",
            out.iter().map(|f| &f.title).collect::<Vec<_>>()
        );
        let docs = out.iter().find(|f| f.paths.len() == 8).unwrap();
        assert_eq!(docs.title, "M#_doc_cours_#.{docx,pdf}  (×8)");
        assert!(
            docs.explanation.contains("documents (.docx, .pdf)"),
            "{}",
            docs.explanation
        );
        assert_eq!(file_type("PDF".to_lowercase().as_str()), "documents");
        assert_eq!(file_type("drawio"), ".drawio");
    }

    #[test]
    fn zip_names() {
        assert_eq!(
            zip_base_name("M#_doc_cours_#.{docx,pdf}  (×22)"),
            "M_doc_cours"
        );
        assert_eq!(
            zip_base_name("Screenshot #-#-# at #.#.#.png  (×20)"),
            "Screenshot at"
        );
        assert_eq!(zip_base_name("IMG_#.heic  (×60)"), "IMG");
        assert_eq!(zip_base_name("#_#_#-#.pdf  (×36)"), "similar files");
    }

    #[test]
    fn zip_only_when_one_folder() {
        let d = std::env::temp_dir().join(format!("mclean-zip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("IMG.zip"), b"").unwrap();
        let mut f = Finding::new(Category::Similar, "sim:images:img #", "IMG_#.heic  (×3)");
        f.paths = ["IMG_1.heic", "IMG_2.heic", "it's.heic"]
            .map(|n| d.join(n))
            .to_vec();
        let plan = zip_plan(&f).unwrap();
        assert_eq!(plan.zip, d.join("IMG 2.zip"), "never overwrites an archive");
        assert_eq!(plan.names, ["IMG_1.heic", "IMG_2.heic", "it's.heic"]);
        let cmd = plan.command(Path::new("/tmp/list"));
        assert!(cmd.ends_with("zip 'IMG 2.zip' -@ < '/tmp/list'"), "{cmd}");
        f.paths.push(d.join("sub/IMG_3.heic"));
        assert!(zip_plan(&f).is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn small_groups_are_dropped() {
        let files = (0..4)
            .map(|i| fi(&format!("/h/a_{i}.mov"), 50_000_000))
            .collect();
        assert!(find(files, &|_| {}).is_empty());
    }

    #[test]
    fn no_chaining() {
        // "aaaa" ~ "aaab" ~ "aabb" ~ "abbb" ~ "bbbb": each step is 1 edit, but
        // "bbbb" is 4 edits away from the reference and must not join it.
        let owner_keys: Vec<(String, u64)> = ["aaaa", "aaab", "aabb", "abbb", "bbbb"]
            .iter()
            .zip([9u64, 1, 1, 1, 1])
            .map(|(k, w)| (k.to_string(), w))
            .collect();
        let owner = cluster_keys(&owner_keys);
        assert_eq!(owner[1], 0); // aaab joins aaaa
        assert_ne!(owner[4], 0); // bbbb does not
    }
}
