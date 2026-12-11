//! Which file systems the index goes into. Only those on this computer's own
//! disks: never a network share, a USB stick or GVfs, even inside Home.
//! Read from the kernel's list, never from the mounts themselves.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

const LOCAL: [&str; 9] = ["ext4", "ext3", "ext2", "btrfs", "xfs", "f2fs", "bcachefs", "zfs", "jfs"];

#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    pub at: PathBuf,
    pub kind: String,
    /// What it is mounted from: a disk, a server.
    pub source: String,
}

pub fn read() -> Vec<Mount> {
    parse(&String::from_utf8_lossy(&std::fs::read("/proc/self/mountinfo").unwrap_or_default()))
}

pub fn parse(info: &str) -> Vec<Mount> {
    // A later mount at the same place hides the earlier one.
    let mut by_place: HashMap<PathBuf, Mount> = HashMap::new();
    let mut order = Vec::new();
    for line in info.lines() {
        let Some((before, after)) = line.split_once(" - ") else { continue };
        let (Some(at), mut rest) = (before.split(' ').nth(4), after.split(' ')) else { continue };
        let (Some(kind), Some(source)) = (rest.next(), rest.next()) else { continue };
        let at = PathBuf::from(octal(at));
        if !by_place.contains_key(&at) {
            order.push(at.clone());
        }
        by_place.insert(at.clone(), Mount { at, kind: kind.into(), source: octal(source) });
    }
    order.into_iter().filter_map(|p| by_place.remove(&p)).collect()
}

/// Whether the index may go into what's mounted here. The root of an indexed
/// folder itself is always allowed: someone chose it.
pub fn local(m: &Mount) -> bool {
    LOCAL.contains(&m.kind.as_str())
}

/// The mounts strictly below `root` the index stays out of, and why.
pub fn kept_out(root: &Path, all: &[Mount]) -> Vec<(PathBuf, &'static str)> {
    all.iter()
        .filter(|m| m.at != root && m.at.starts_with(root) && !local(m))
        .map(|m| (m.at.clone(), why(m)))
        .collect()
}

pub fn why(m: &Mount) -> &'static str {
    match m.kind.as_str() {
        "nfs" | "nfs4" | "cifs" | "smb3" | "9p" | "ceph" | "afs" | "davfs" | "autofs" => "network share",
        k if k.starts_with("fuse") => "network share or other",
        "vfat" | "exfat" | "ntfs" | "ntfs3" | "iso9660" | "udf" => "removable drive",
        _ => "another kind of file system",
    }
}

/// mountinfo writes a space as `\040`.
fn octal(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match (b[i] == b'\\').then(|| s.get(i + 1..i + 4)).flatten().and_then(|o| u8::from_str_radix(o, 8).ok()) {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_kept_out() {
        let all = parse(
            "22 1 8:2 / / rw - ext4 /dev/sda2 rw\n\
             30 22 8:3 / /h/Disk rw - btrfs /dev/sdb1 rw\n\
             31 22 0:5 / /h/@snap rw - btrfs /dev/sda3 rw\n\
             36 22 0:50 / /h/Network/My\\040Films rw - nfs4 nas:/x rw\n\
             37 22 8:17 / /h/stick rw - vfat /dev/sdc1 rw\n\
             38 22 0:9 / /h/x rw - nfs n:/x rw\n\
             39 38 0:10 / /h/x rw - ext4 /dev/sdd rw\n",
        );
        let mut out: Vec<String> = kept_out(Path::new("/h"), &all).into_iter().map(|(p, w)| format!("{} {w}", p.display())).collect();
        out.sort();
        assert_eq!(out, ["/h/Network/My Films network share", "/h/stick removable drive"]);
    }
}
