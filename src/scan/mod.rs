pub mod dupes;
pub mod health;
pub mod home;
pub mod procinfo;
pub mod similar;

use crate::model::{Category, Finding, HealthItem};
use crate::{apps, rules, util};
use std::path::Path;
use std::sync::mpsc::Sender;

pub const STEPS: [&str; 4] = [
    "Caches, logs and developer junk",
    "Home folder: projects, large files, duplicates, similar files",
    "Leftovers of uninstalled apps",
    "Health and configuration",
];

pub enum Payload {
    Findings(Vec<Finding>),
    Health(Vec<HealthItem>),
    Error(String),
}

pub enum ScanMsg {
    Progress(usize, String),
    Done(usize, Payload),
}

/// Starts the 4 scans in parallel; each one sends its progress then its result.
pub fn spawn_all(tx: Sender<ScanMsg>) {
    let t = tx.clone();
    std::thread::spawn(move || {
        let p = |s: &str| {
            let _ = t.send(ScanMsg::Progress(0, s.to_string()));
        };
        let payload = match rules::load() {
            Ok(r) => {
                p(&format!("{} rules loaded", r.len()));
                Payload::Findings(rules::scan(&r, &p))
            }
            Err(e) => Payload::Error(format!("{e:#}")),
        };
        let _ = t.send(ScanMsg::Done(0, payload));
    });

    let t = tx.clone();
    std::thread::spawn(move || {
        let tc = std::sync::Mutex::new(t.clone());
        let p = |s: &str| {
            let _ = tc.lock().unwrap().send(ScanMsg::Progress(1, s.to_string()));
        };
        let r = home::scan(&util::home(), &p);
        let mut all = r.projects;
        all.extend(r.large);
        all.extend(r.duplicates);
        all.extend(r.similar);
        all.extend(r.downloads);
        p(&format!("{} files scanned", r.files_seen));
        let _ = t.send(ScanMsg::Done(1, Payload::Findings(all)));
    });

    let t = tx.clone();
    std::thread::spawn(move || {
        let tc = std::sync::Mutex::new(t.clone());
        let p = |s: &str| {
            let _ = tc.lock().unwrap().send(ScanMsg::Progress(2, s.to_string()));
        };
        let r = if util::is_macos() || util::home().join("Library").exists() {
            apps::leftovers(&p)
        } else {
            vec![]
        };
        let _ = t.send(ScanMsg::Done(2, Payload::Findings(r)));
    });

    std::thread::spawn(move || {
        let tc = std::sync::Mutex::new(tx.clone());
        let p = |s: &str| {
            let _ = tc.lock().unwrap().send(ScanMsg::Progress(3, s.to_string()));
        };
        let r = health::scan(&p);
        let _ = tx.send(ScanMsg::Done(3, Payload::Health(r)));
    });
}

/// After a deletion (from any screen), drops the files that are gone from
/// every finding and updates sizes, titles and counts. A file listed in
/// several places (similar group, duplicates, downloads…) thus disappears
/// everywhere once it is deleted from one of them.
pub fn forget_missing(findings: &mut Vec<Finding>, home: &Path) {
    let exists = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    findings.retain_mut(|f| {
        if f.contents_only {
            return true;
        }
        let mut changed = f.keep.as_ref().is_some_and(|k| !exists(k));
        if let Some(ch) = &mut f.children {
            let n = ch.len();
            ch.retain(|c| exists(&c.path));
            changed |= ch.len() != n;
        }
        let n = f.paths.len();
        f.paths.retain(|p| exists(p));
        changed |= f.paths.len() != n;
        if !changed {
            return true;
        }
        match f.category {
            Category::Duplicates => dupes::refresh(f, home),
            Category::Similar => similar::refresh(f),
            _ => {
                f.size = match &f.children {
                    Some(ch) => ch.iter().map(|c| c.size).sum(),
                    None => f.paths.iter().map(|p| util::disk_usage(p)).sum(),
                };
                !f.paths.is_empty()
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Risk;

    #[test]
    fn deleting_anywhere_updates_everywhere() {
        let d = std::env::temp_dir().join(format!("mclean-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Downloads")).unwrap();
        let p = |n: &str| d.join(n);
        for n in ["a1.png", "a2.png", "a3.png", "Downloads/a4.png"] {
            std::fs::write(p(n), vec![7u8; 10_000]).unwrap();
        }
        // a1 (kept), a2 and a4 are identical copies; all four are similar.
        let mut dup = Finding::new(Category::Duplicates, "dup:a1", "a1.png (×3)");
        dup.keep = Some(p("a1.png"));
        dup.paths = vec![p("a2.png"), p("Downloads/a4.png")];
        let mut sim = Finding::new(Category::Similar, "sim:png:a #", "a#.png  (×4)");
        sim.paths = ["a1.png", "a2.png", "a3.png", "Downloads/a4.png"]
            .map(p)
            .to_vec();
        sim.risk = Risk::Review;
        let mut dl = Finding::new(Category::Downloads, "dl:a4", "a4.png");
        dl.paths = vec![p("Downloads/a4.png")];
        let mut all = vec![dup, sim, dl];

        // Deleted from the duplicates: gone from the group and from Downloads.
        std::fs::remove_file(p("Downloads/a4.png")).unwrap();
        forget_missing(&mut all, &d);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].paths, vec![p("a2.png")]);
        assert_eq!(all[1].paths.len(), 3);
        assert!(all[1].title.contains("(×3)"), "{}", all[1].title);

        // Kept copy deleted from the similar group: a2 becomes the kept copy,
        // nothing is left to offer, so the duplicate set goes away.
        std::fs::remove_file(p("a1.png")).unwrap();
        forget_missing(&mut all, &d);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].category, Category::Similar);
        assert_eq!(all[0].paths.len(), 2);

        std::fs::remove_file(p("a3.png")).unwrap();
        forget_missing(&mut all, &d);
        assert!(all.is_empty(), "a group of one file is not a group");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn promoted_copy_is_never_offered() {
        let d = std::env::temp_dir().join(format!("mclean-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for n in ["k", "b", "c"] {
            std::fs::write(d.join(n), b"same").unwrap();
        }
        let mut dup = Finding::new(Category::Duplicates, "dup:k", "k (×3)");
        dup.keep = Some(d.join("k"));
        dup.paths = vec![d.join("b"), d.join("c")];
        let mut all = vec![dup];
        std::fs::remove_file(d.join("k")).unwrap();
        forget_missing(&mut all, &d);
        let f = &all[0];
        let keep = f.keep.clone().unwrap();
        assert!(keep.exists());
        assert_eq!(f.paths.len(), 1);
        assert!(!f.paths.contains(&keep));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
