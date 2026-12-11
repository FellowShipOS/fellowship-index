//! The few calls to Linux the index needs: inotify, priorities and the
//! thread's own processor time.

use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub const WATCHED: u32 = libc::IN_CREATE
    | libc::IN_CLOSE_WRITE
    | libc::IN_ATTRIB
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW
    | libc::IN_EXCL_UNLINK;

pub struct Inotify(pub i32);

impl Inotify {
    pub fn new() -> std::io::Result<Inotify> {
        // SAFETY: a plain call; the descriptor is owned here.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(Inotify(fd)) }
    }

    pub fn add(&self, dir: &Path) -> std::io::Result<i32> {
        let c = CString::new(dir.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
        // SAFETY: valid descriptor and string.
        let wd = unsafe { libc::inotify_add_watch(self.0, c.as_ptr(), WATCHED) };
        if wd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(wd) }
    }

    /// Blocks until there are events, then returns them. Empty: closed.
    pub fn read(&self, buf: &mut [u8]) -> Vec<Event> {
        // SAFETY: the buffer outlives the call and its length is right.
        let n = unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut at = 0usize;
        let head = std::mem::size_of::<libc::inotify_event>();
        while at + head <= n as usize {
            // SAFETY: the kernel wrote a whole event here.
            let e: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf[at..].as_ptr().cast()) };
            let name = &buf[at + head..at + head + e.len as usize];
            let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
            out.push(Event { wd: e.wd, mask: e.mask, cookie: e.cookie, name: OsStr::from_bytes(name).to_owned() });
            at += head + e.len as usize;
        }
        out
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        // SAFETY: owned descriptor.
        unsafe { libc::close(self.0) };
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub wd: i32,
    pub mask: u32,
    pub cookie: u32,
    pub name: std::ffi::OsString,
}

/// This thread only: the lowest processor and disk priority. Linux doesn't
/// let it be raised again, which is why the lanes are separate threads.
pub fn lowest_priority() {
    // SAFETY: plain calls on this thread.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
        // IOPRIO_WHO_PROCESS on a thread id, class idle.
        libc::syscall(libc::SYS_ioprio_set, 1, tid, 3 << 13);
    }
}

/// Seconds of processor this thread has used.
pub fn thread_cpu() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: t is valid for the call.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
}
