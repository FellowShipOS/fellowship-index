//! The index's database: one SQLite file per person. Folders and names are
//! kept as the bytes Linux has them, since a file name needn't be valid
//! text; the FTS5 trigram index over names matches parts of words as
//! Strider's search does.
//!
//! The database can always be rebuilt from the disk, so a damaged one, or one
//! of another layout, is never repaired: [`open`] says so and it is replaced.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::words;

pub const LAYOUT: i64 = 1;

const SCHEMA: &str = "
    pragma journal_mode = wal;
    create table meta(key text primary key, value any) strict;
    create table dirs(id integer primary key, path blob not null unique, pass integer not null);
    create table files(
        id integer primary key, dir integer not null, name text not null, raw blob not null,
        kind integer not null, hidden integer not null, size integer not null, mtime integer, btime integer, pass integer not null,
        unique(dir, raw));
    create index files_dir on files(dir);
    create virtual table names using fts5(name, content = 'files', content_rowid = 'id', tokenize = 'trigram');
    -- Stage 2: a file's details as name and value, so a new kind needs no new layout.
    create table details(file integer not null, key text not null, value, primary key(file, key)) without rowid;
    -- Folders under an indexed one that it leaves out, and why.
    create table skipped(path blob primary key, why text not null) without rowid;
";

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    File = 0,
    Dir = 1,
    Link = 2,
    Other = 3,
}

/// One file or folder as the disk has it.
#[derive(Debug, Clone)]
pub struct Row {
    pub raw: Vec<u8>,
    pub kind: Kind,
    pub size: i64,
    pub mtime: Option<i64>,
    pub btime: Option<i64>,
}

impl Row {
    /// Read without following links; None if it's gone.
    pub fn read(path: &Path) -> Option<Row> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok()?;
        let t = m.file_type();
        let kind = if t.is_dir() {
            Kind::Dir
        } else if t.is_symlink() {
            Kind::Link
        } else if t.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let secs = |s: std::io::Result<std::time::SystemTime>| {
            s.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64)
        };
        Some(Row { raw: path.file_name()?.as_bytes().to_vec(), kind, size: m.size() as i64, mtime: Some(m.mtime()), btime: secs(m.created()) })
    }
}

/// A search result.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: Option<i64>,
    pub btime: Option<i64>,
}

/// Open the index at `path`, making it if there's none. Err: it is damaged,
/// or of another layout, and should be deleted and made again.
pub fn open(path: &Path) -> Result<Connection, String> {
    let fresh = !path.exists();
    let c = Connection::open(path).map_err(|e| e.to_string())?;
    c.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
    if fresh {
        restrict(path);
        c.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
        c.execute("insert into meta values('layout', ?1), ('pass', 0), ('complete', 0)", [LAYOUT]).map_err(|e| e.to_string())?;
    }
    let layout: Option<i64> = c.query_row("select value from meta where key = 'layout'", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    if layout != Some(LAYOUT) {
        return Err(format!("layout {layout:?}, not {LAYOUT}"));
    }
    // Deleted names don't linger in the file's free pages.
    c.execute_batch("pragma synchronous = normal; pragma secure_delete = on;").map_err(|e| e.to_string())?;
    Ok(c)
}

/// For searching while the writer writes.
pub fn reader(path: &Path) -> Result<Connection, String> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|e| e.to_string())?;
    c.busy_timeout(std::time::Duration::from_secs(2)).map_err(|e| e.to_string())?;
    Ok(c)
}

fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

/// The index's files: the database and SQLite's two beside it.
pub fn files(path: &Path) -> Vec<PathBuf> {
    ["", "-wal", "-shm"].iter().map(|x| PathBuf::from(format!("{}{x}", path.display()))).collect()
}

pub fn meta(c: &Connection, key: &str) -> i64 {
    c.query_row("select value from meta where key = ?1", [key], |r| r.get(0)).unwrap_or(0)
}
pub fn set_meta(c: &Connection, key: &str, value: i64) -> rusqlite::Result<()> {
    c.execute("insert or replace into meta values(?1, ?2)", params![key, value]).map(|_| ())
}

fn bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_bytes()
}

/// `p` and everything below it, as a range of folder paths: equal to `p`, or
/// from `p/` up to but not including `p0` ('0' follows '/').
fn below(p: &Path) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let exact = bytes(p).to_vec();
    let mut lo = exact.clone();
    if lo.last() != Some(&b'/') {
        lo.push(b'/');
    }
    let mut hi = lo.clone();
    *hi.last_mut().unwrap() = b'/' + 1;
    (exact, lo, hi)
}

pub fn dir_id(c: &Connection, dir: &Path, pass: i64) -> rusqlite::Result<i64> {
    let b = bytes(dir);
    if let Some(id) = c.prepare_cached("select id from dirs where path = ?1")?.query_row([b], |r| r.get::<_, i64>(0)).optional()? {
        c.prepare_cached("update dirs set pass = ?2 where id = ?1 and pass < ?2")?.execute(params![id, pass])?;
        return Ok(id);
    }
    c.prepare_cached("insert into dirs(path, pass) values(?1, ?2)")?.execute(params![b, pass])?;
    Ok(c.last_insert_rowid())
}

fn find(c: &Connection, path: &Path) -> rusqlite::Result<Option<(i64, String)>> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return Ok(None) };
    c.prepare_cached("select f.id, f.name from files f join dirs d on d.id = f.dir where d.path = ?1 and f.raw = ?2")?
        .query_row(params![bytes(parent), name.as_bytes()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
}

/// Add or update one entry in folder `dir`.
pub fn put(c: &Connection, dir: i64, row: &Row, pass: i64) -> rusqlite::Result<()> {
    let old: Option<i64> = c.prepare_cached("select id from files where dir = ?1 and raw = ?2")?.query_row(params![dir, row.raw], |r| r.get(0)).optional()?;
    let kind = row.kind.clone() as i64;
    match old {
        Some(id) => {
            c.prepare_cached("update files set kind = ?2, size = ?3, mtime = ?4, btime = ?5, pass = ?6 where id = ?1")?
                .execute(params![id, kind, row.size, row.mtime, row.btime, pass])?;
        }
        None => {
            let name = String::from_utf8_lossy(&row.raw);
            c.prepare_cached("insert into files(dir, name, raw, kind, hidden, size, mtime, btime, pass) values(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)")?
                .execute(params![dir, name, row.raw, kind, words::hidden(&row.raw), row.size, row.mtime, row.btime, pass])?;
            c.prepare_cached("insert into names(rowid, name) values(?1, ?2)")?.execute(params![c.last_insert_rowid(), name])?;
        }
    }
    Ok(())
}

fn drop_file(c: &Connection, id: i64, name: &str) -> rusqlite::Result<()> {
    c.prepare_cached("insert into names(names, rowid, name) values('delete', ?1, ?2)")?.execute(params![id, name])?;
    c.prepare_cached("delete from details where file = ?1")?.execute([id])?;
    c.prepare_cached("delete from files where id = ?1")?.execute([id])?;
    Ok(())
}

/// Forget a file, or a folder and everything in it.
pub fn remove(c: &Connection, path: &Path) -> rusqlite::Result<()> {
    if let Some((id, name)) = find(c, path)? {
        drop_file(c, id, &name)?;
    }
    clear_below(c, path, None)
}

/// Forget the folders at and below `path`, and what's in them; with `pass`,
/// only what wasn't seen in that pass.
fn clear_below(c: &Connection, path: &Path, pass: Option<i64>) -> rusqlite::Result<()> {
    let (exact, lo, hi) = below(path);
    let g = pass.unwrap_or(i64::MAX);
    let stale: Vec<(i64, String)> = c
        .prepare_cached("select f.id, f.name from files f join dirs d on d.id = f.dir where (d.path = ?1 or (d.path >= ?2 and d.path < ?3)) and f.pass < ?4")?
        .query_map(params![exact, lo, hi, g], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, name) in stale {
        drop_file(c, id, &name)?;
    }
    c.prepare_cached("delete from dirs where (path = ?1 or (path >= ?2 and path < ?3)) and pass < ?4 and not exists (select 1 from files where files.dir = dirs.id)")?
        .execute(params![exact, lo, hi, g])?;
    c.prepare_cached("delete from skipped where path = ?1 or (path >= ?2 and path < ?3)")?.execute(params![exact, lo, hi]).map(|_| ())
}

/// After a full pass over `root` numbered `pass`: forget what it didn't see.
pub fn sweep(c: &Connection, root: &Path, pass: i64) -> rusqlite::Result<()> {
    let (exact, lo, hi) = below(root);
    let stale: Vec<(i64, String)> = c
        .prepare_cached("select f.id, f.name from files f join dirs d on d.id = f.dir where (d.path = ?1 or (d.path >= ?2 and d.path < ?3)) and f.pass < ?4")?
        .query_map(params![exact, lo, hi, pass], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, name) in stale {
        drop_file(c, id, &name)?;
    }
    c.prepare_cached("delete from dirs where (path = ?1 or (path >= ?2 and path < ?3)) and pass < ?4 and not exists (select 1 from files where files.dir = dirs.id)")?
        .execute(params![exact, lo, hi, pass])?;
    Ok(())
}

/// A file or folder renamed or moved within the index.
pub fn rename(c: &Connection, from: &Path, to: &Path, pass: i64) -> rusqlite::Result<()> {
    let (Some(new_parent), Some(new_name)) = (to.parent(), to.file_name()) else { return Ok(()) };
    if let Some((id, old_name)) = find(c, from)? {
        // Something already at the new place is replaced.
        if let Some((other, n)) = find(c, to)? {
            drop_file(c, other, &n)?;
        }
        let dir = dir_id(c, new_parent, pass)?;
        let name = String::from_utf8_lossy(new_name.as_bytes()).into_owned();
        c.prepare_cached("insert into names(names, rowid, name) values('delete', ?1, ?2)")?.execute(params![id, old_name])?;
        c.prepare_cached("update files set dir = ?2, raw = ?3, name = ?4, pass = ?5 where id = ?1")?
            .execute(params![id, dir, new_name.as_bytes(), name, pass])?;
        c.prepare_cached("insert into names(rowid, name) values(?1, ?2)")?.execute(params![id, name])?;
    }
    // The folders below it move with it.
    let (exact, lo, hi) = below(from);
    let moved: Vec<(i64, Vec<u8>)> = c
        .prepare_cached("select id, path from dirs where path = ?1 or (path >= ?2 and path < ?3)")?
        .query_map(params![exact, lo, hi], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let to_bytes = bytes(to);
    for (id, old) in moved {
        let mut new = to_bytes.to_vec();
        new.extend_from_slice(&old[exact.len()..]);
        c.prepare_cached("delete from dirs where path = ?1 and id != ?2 and not exists (select 1 from files where files.dir = dirs.id)")?.execute(params![new, id])?;
        c.prepare_cached("update or replace dirs set path = ?2 where id = ?1")?.execute(params![id, new])?;
    }
    let skipped: Vec<(Vec<u8>, String)> = c
        .prepare_cached("select path, why from skipped where path = ?1 or (path >= ?2 and path < ?3)")?
        .query_map(params![exact, lo, hi], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (old, why) in skipped {
        let mut new = to_bytes.to_vec();
        new.extend_from_slice(&old[exact.len()..]);
        c.prepare_cached("delete from skipped where path = ?1")?.execute([&old])?;
        c.prepare_cached("insert or replace into skipped values(?1, ?2)")?.execute(params![new, why])?;
    }
    Ok(())
}

/// Before a pass's own list of what it left out.
pub fn clear_skipped(c: &Connection, root: &Path) -> rusqlite::Result<()> {
    let (exact, lo, hi) = below(root);
    c.prepare_cached("delete from skipped where path = ?1 or (path >= ?2 and path < ?3)")?.execute(params![exact, lo, hi]).map(|_| ())
}

pub fn skip(c: &Connection, path: &Path, why: &str) -> rusqlite::Result<()> {
    c.prepare_cached("insert or replace into skipped values(?1, ?2)")?.execute(params![bytes(path), why]).map(|_| ())
}

/// The folders left out at or below `root`, and why.
pub fn skipped_below(c: &Connection, root: &Path) -> rusqlite::Result<Vec<(PathBuf, String)>> {
    use std::os::unix::ffi::OsStringExt;
    let (exact, lo, hi) = below(root);
    c.prepare_cached("select path, why from skipped where path = ?1 or (path >= ?2 and path < ?3)")?
        .query_map(params![exact, lo, hi], |r| Ok((PathBuf::from(std::ffi::OsString::from_vec(r.get(0)?)), r.get(1)?)))?
        .collect()
}

/// Names below `root` holding every word, as Strider matches them: at most
/// `limit`, and whether there were more. Hidden files only if `hidden`.
pub fn search(c: &Connection, root: &Path, query: &str, hidden: bool, limit: usize) -> rusqlite::Result<(Vec<Hit>, bool)> {
    use std::os::unix::ffi::OsStringExt;
    let wanted = words::words(query);
    if wanted.is_empty() {
        return Ok((Vec::new(), false));
    }
    let (exact, lo, hi) = below(root);
    // Trigrams need three letters; shorter words are checked one by one.
    let long: Vec<String> = wanted.iter().filter(|w| w.chars().count() >= 3).map(|w| format!("\"{}\"", w.replace('"', "\"\""))).collect();
    let cols = "f.raw, d.path, f.kind, f.size, f.mtime, f.btime, f.name";
    let mut st = if long.is_empty() {
        c.prepare_cached(&format!("select {cols} from files f join dirs d on d.id = f.dir where (d.path = ?1 or (d.path >= ?2 and d.path < ?3)) and ?4 = ?4 and f.hidden <= ?5"))?
    } else {
        c.prepare_cached(&format!(
            "select {cols} from names join files f on f.id = names.rowid join dirs d on d.id = f.dir \
             where names match ?4 and (d.path = ?1 or (d.path >= ?2 and d.path < ?3)) and f.hidden <= ?5"
        ))?
    };
    let mut rows = st.query(params![exact, lo, hi, long.join(" "), hidden])?;
    let mut hits = Vec::new();
    while let Some(r) = rows.next()? {
        let name: String = r.get(6)?;
        if !words::matches(&name, &wanted) {
            continue;
        }
        if hits.len() == limit {
            return Ok((hits, true));
        }
        let mut path: Vec<u8> = r.get(1)?;
        if path.last() != Some(&b'/') {
            path.push(b'/');
        }
        path.extend_from_slice(&r.get::<_, Vec<u8>>(0)?);
        hits.push(Hit {
            path: PathBuf::from(std::ffi::OsString::from_vec(path)),
            is_dir: r.get::<_, i64>(2)? == Kind::Dir as i64,
            size: r.get::<_, i64>(3)?.max(0) as u64,
            mtime: r.get(4)?,
            btime: r.get(5)?,
        });
    }
    Ok((hits, false))
}

pub fn counts(c: &Connection) -> (u64, u64) {
    let n = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0).max(0) as u64;
    (n("select count(*) from files"), n("select count(*) from dirs"))
}
