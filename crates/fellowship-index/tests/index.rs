//! The index against the disk, in throwaway folders: the plan's tests for
//! same answers, changes, the battery rule and damage.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fellowship_index::{Index, Phase, Settings, words};

fn start(root: &Path, db: &Path) -> Index {
    let s = Settings { folders: vec![root.into()], ..Settings::default() };
    let i = Index::start(s, db, false, false).unwrap();
    assert!(i.wait_idle(Duration::from_secs(30)), "first scan didn't finish");
    i
}

fn until(limit_ms: u64, mut f: impl FnMut() -> bool) -> Option<u128> {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(limit_ms) {
        if f() {
            return Some(t.elapsed().as_millis());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

fn found(i: &Index, root: &Path, q: &str) -> BTreeSet<PathBuf> {
    i.search(root, q, false, 100_000).unwrap().hits.into_iter().map(|h| h.path).collect()
}

/// Strider's walk: every folder below, no links followed, hidden ones only
/// when shown, staying out of `skip`.
fn walk(root: &Path, q: &str, hidden: bool, skip: &[PathBuf]) -> BTreeSet<PathBuf> {
    let w = words::words(q);
    let mut out = BTreeSet::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(list) = std::fs::read_dir(&d) else { continue };
        for e in list.flatten() {
            let name = e.file_name();
            if words::hidden(name.as_bytes()) && !hidden {
                continue;
            }
            let p = e.path();
            if e.file_type().unwrap().is_dir() && !skip.contains(&p) {
                todo.push(p.clone());
            }
            if words::matches(&name.to_string_lossy(), &w) {
                out.insert(p);
            }
        }
    }
    out
}

/// What Strider will show: the index's answer, plus its own walk through
/// what the index says it doesn't cover.
fn strider(i: &Index, root: &Path, q: &str, hidden: bool) -> BTreeSet<PathBuf> {
    let a = i.search(root, q, hidden, 100_000).unwrap();
    let mut out: BTreeSet<PathBuf> = a.hits.into_iter().map(|h| h.path).collect();
    for u in &a.uncovered {
        out.extend(walk(&u.path, q, hidden, &a.covered));
        if u.path != root && words::matches(&u.path.file_name().unwrap().to_string_lossy(), &words::words(q)) {
            out.insert(u.path.clone());
        }
    }
    out
}

fn tree(root: &Path) {
    for d in ["Documents/Taxes", "Pictures/Été 2024", "code/app/target/debug", "code/app/src", ".secret/report", "Music/a b"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    for f in [
        "Documents/Taxes/report 2024.pdf",
        "Documents/report draft.odt",
        "Pictures/Été 2024/ÉTÉ photo.jpg",
        "code/app/target/debug/report.o",
        "code/app/src/report.rs",
        ".secret/report/report.txt",
        ".hidden-report",
        "Music/a b/ab.flac",
        "backup~",
    ] {
        std::fs::write(root.join(f), b"x").unwrap();
    }
    // A name that isn't valid text.
    std::fs::write(root.join(OsStr::from_bytes(b"report-\xff.bin")), b"x").unwrap();
    std::os::unix::fs::symlink(root.join("Documents"), root.join("docs-link")).unwrap();
}

#[test]
fn same_answers_as_walking() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("home");
    std::fs::create_dir(&root).unwrap();
    tree(&root);
    let i = start(&root, &t.path().join("i.db"));
    for q in ["report", "REPORT 2024", "été", "ab", "a", "docs", "zzz", "report rs", "app"] {
        for hidden in [false, true] {
            assert_eq!(strider(&i, &root, q, hidden), walk(&root, q, hidden, &[]), "{q:?} hidden={hidden}");
        }
    }
    // Left out: build output and hidden folders are said to be uncovered.
    let a = i.search(&root, "report", true, 100).unwrap();
    let why: Vec<String> = a.uncovered.iter().map(|u| u.why.clone()).collect();
    assert!(why.iter().any(|w| w == "hidden") && why.iter().any(|w| w.contains("left out")), "{why:?}");
    let a = i.search(&root, "report", false, 100).unwrap();
    assert!(a.uncovered.iter().all(|u| u.why != "hidden"));
    // From a folder inside, only what's below it.
    let docs = root.join("Documents");
    assert_eq!(strider(&i, &docs, "report", false), walk(&docs, "report", false, &[]));
    // From outside the indexed folder: walk it, but not the indexed part again.
    let a = i.search(t.path(), "report", false, 100).unwrap();
    assert_eq!(a.uncovered[0].path, t.path());
    assert_eq!(a.covered, vec![root.clone()]);
    i.stop();
}

#[test]
fn changes_are_found_within_a_quarter_second() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("home");
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    let i = start(&root, &t.path().join("i.db"));
    let q = |s: &str| found(&i, &root, s);
    let mut worst = 0;
    let mut time = |f: &mut dyn FnMut() -> bool| {
        let ms = until(2000, f).expect("not seen in 2 s");
        worst = worst.max(ms);
    };

    std::fs::write(root.join("a/new-thing.txt"), b"x").unwrap();
    time(&mut || q("new-thing").len() == 1);

    std::fs::create_dir_all(root.join("a/deep/er/est")).unwrap();
    std::fs::write(root.join("a/deep/er/est/buried.txt"), b"x").unwrap();
    time(&mut || q("buried").len() == 1);

    // A folder renamed: what's in it moves with it.
    std::fs::rename(root.join("a/deep"), root.join("a/shallow")).unwrap();
    time(&mut || q("buried").iter().next().is_some_and(|p| p.ends_with("a/shallow/er/est/buried.txt")));
    std::fs::write(root.join("a/shallow/er/est/second.txt"), b"x").unwrap();
    time(&mut || q("second").len() == 1);

    // Two names swapped.
    std::fs::write(root.join("a/one.txt"), b"1").unwrap();
    std::fs::write(root.join("a/two.txt"), b"22").unwrap();
    time(&mut || q("one").len() == 1 && q("two").len() == 1);
    std::fs::rename(root.join("a/one.txt"), root.join("a/swap")).unwrap();
    std::fs::rename(root.join("a/two.txt"), root.join("a/one.txt")).unwrap();
    std::fs::rename(root.join("a/swap"), root.join("a/two.txt")).unwrap();
    let size = |name: &str| i.search(&root, name, false, 5).unwrap().hits.first().map(|h| h.size);
    time(&mut || size("one.txt") == Some(2) && size("two.txt") == Some(1) && q("swap").is_empty());

    // Written to: the size follows when the writing ends.
    std::fs::write(root.join("a/one.txt"), b"longer now").unwrap();
    time(&mut || size("one.txt") == Some(10));

    // A date changed without writing.
    let f = std::fs::File::options().write(true).open(root.join("a/two.txt")).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000)).unwrap();
    drop(f);
    time(&mut || i.search(&root, "two.txt", false, 5).unwrap().hits[0].mtime == Some(1_000_000_000));

    // Deleted, and a folder deleted with all in it.
    std::fs::remove_file(root.join("a/one.txt")).unwrap();
    time(&mut || q("one.txt").is_empty());
    std::fs::remove_dir_all(root.join("a/shallow")).unwrap();
    time(&mut || q("buried").is_empty() && q("second").is_empty() && q("shallow").is_empty());

    // Moved out of the indexed folder: gone.
    std::fs::write(root.join("a/leaving.txt"), b"x").unwrap();
    time(&mut || q("leaving").len() == 1);
    std::fs::rename(root.join("a/leaving.txt"), t.path().join("leaving.txt")).unwrap();
    time(&mut || q("leaving").is_empty());

    // A hidden folder made later is left out, and said to be.
    std::fs::create_dir(root.join("a/.cache")).unwrap();
    std::fs::write(root.join("a/.cache/thing-in-hidden"), b"x").unwrap();
    time(&mut || i.search(&root, "x", true, 5).unwrap().uncovered.iter().any(|u| u.path.ends_with("a/.cache")));
    assert!(q("thing-in-hidden").is_empty());

    eprintln!("slowest change: {worst} ms");
    assert!(worst <= 250, "slowest change took {worst} ms");
    i.stop();
}

#[test]
fn new_files_are_found_during_the_first_scan() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("home");
    for d in 0..300 {
        let dir = root.join(format!("d{d}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..50 {
            std::fs::write(dir.join(format!("file {f}.txt")), b"").unwrap();
        }
    }
    let s = Settings { folders: vec![root.clone()], ..Settings::default() };
    let i = Index::start(s, &t.path().join("i.db"), false, false).unwrap();
    // While it scans, a search says to walk, so nothing is missed.
    let a = i.search(&root, "file", false, 10).unwrap();
    if i.status().phase == Phase::FirstScan {
        assert_eq!(a.uncovered.first().map(|u| u.path.clone()), Some(root.clone()));
    }
    std::fs::write(root.join("d0/arrived-during-scan.txt"), b"").unwrap();
    let ms = until(2000, || found(&i, &root, "arrived-during-scan").len() == 1).expect("not found");
    assert!(i.wait_idle(Duration::from_secs(60)));
    assert_eq!(found(&i, &root, "file").len(), 15_000);
    assert!(i.search(&root, "file", false, 10).unwrap().uncovered.is_empty());
    eprintln!("found during the first scan in {ms} ms");
    i.stop();
}

#[test]
fn low_battery_keeps_names_and_holds_floods() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("home");
    std::fs::create_dir_all(root.join("small")).unwrap();
    std::fs::create_dir_all(root.join("big")).unwrap();
    let i = start(&root, &t.path().join("i.db"));
    i.set_battery_stopped(true);
    assert_eq!(i.status().phase, Phase::LowBattery);
    // A new name is still found at once.
    std::fs::write(root.join("small/note.txt"), b"x").unwrap();
    until(1000, || found(&i, &root, "note").len() == 1).expect("a new name is kept at 20%");
    // A flood waits: its folder is noted and searched directly.
    for n in 0..800 {
        std::fs::write(root.join(format!("big/flood-{n}.o")), b"").unwrap();
    }
    until(2000, || i.search(&root, "flood", false, 5).unwrap().uncovered.iter().any(|u| u.path == root.join("big"))).expect("the flood's folder is noted");
    assert!(found(&i, &root, "flood").len() < 800);
    let all: BTreeSet<PathBuf> = strider(&i, &root, "flood", false);
    assert_eq!(all.len(), 800, "searched directly, nothing is missed");
    // Above 35%: caught up.
    i.set_battery_stopped(false);
    assert!(i.wait_idle(Duration::from_secs(20)));
    assert_eq!(found(&i, &root, "flood").len(), 800);
    assert!(i.search(&root, "flood", false, 5).unwrap().uncovered.is_empty());
    i.stop();
}

#[test]
fn index_now_overrides_the_battery() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("before.txt"), b"").unwrap();
    let s = Settings { folders: vec![root.clone()], ..Settings::default() };
    let i = Index::start(s, &t.path().join("i.db"), false, true).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(i.status().phase, Phase::LowBattery);
    assert!(found(&i, &root, "before").is_empty(), "no first scan below 20%");
    i.index_now();
    until(5000, || found(&i, &root, "before").len() == 1).expect("Index Now scans");
    until(5000, || i.status().phase == Phase::LowBattery).expect("then the rule applies again");
    i.stop();
}

#[test]
fn paused_notes_changes_and_catches_up() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("home");
    std::fs::create_dir_all(root.join("w")).unwrap();
    let i = start(&root, &t.path().join("i.db"));
    i.pause(true);
    std::fs::write(root.join("w/while-paused.txt"), b"").unwrap();
    until(1000, || i.search(&root, "while", false, 5).unwrap().uncovered.iter().any(|u| u.path == root.join("w"))).unwrap();
    assert_eq!(strider(&i, &root, "while", false).len(), 1);
    i.pause(false);
    assert!(i.wait_idle(Duration::from_secs(10)));
    assert_eq!(found(&i, &root, "while-paused").len(), 1);
    i.stop();
}

#[test]
fn a_restart_keeps_the_index_and_catches_up() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("kept.txt"), b"").unwrap();
    std::fs::write(root.join("removed-while-off.txt"), b"").unwrap();
    let db = t.path().join("i.db");
    start(&root, &db).stop();
    std::fs::remove_file(root.join("removed-while-off.txt")).unwrap();
    std::fs::write(root.join("made-while-off.txt"), b"").unwrap();
    let i = start(&root, &db);
    assert_eq!(found(&i, &root, "kept").len(), 1);
    assert_eq!(found(&i, &root, "made-while-off").len(), 1);
    assert!(found(&i, &root, "removed-while-off").is_empty());
    i.stop();
}

#[test]
fn a_damaged_index_is_refused_not_repaired() {
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("i.db");
    std::fs::write(&db, b"this is not a database, and never was one at all.....................").unwrap();
    let s = Settings { folders: vec![t.path().into()], ..Settings::default() };
    assert!(Index::start(s.clone(), &db, false, false).is_err());
    let other = t.path().join("old.db");
    rusqlite::Connection::open(&other).unwrap().execute_batch("create table meta(key text primary key, value); insert into meta values('layout', 0);").unwrap();
    assert!(Index::start(s, &other, false, false).is_err());
}

#[test]
fn only_its_owner_can_read_it() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let db = t.path().join("i.db");
    start(t.path(), &db).stop();
    assert_eq!(std::fs::metadata(&db).unwrap().permissions().mode() & 0o777, 0o600);
}
