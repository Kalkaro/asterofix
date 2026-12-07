//! Watches library folders and `config.json` with Linux `inotify` so games added or removed on
//! disk appear in the UI without polling.

use crate::scan::{Game, scan_libraries};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long after the last filesystem event before scanning, so multi-file copies or archive
/// extractions settle first.
pub const DEBOUNCE: Duration = Duration::from_millis(350);
/// Upper bound on how long continuous events can delay a scan.
const MAX_WAIT: Duration = Duration::from_millis(1500);

const LIB_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;
const CONFIG_MASK: u32 = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE;

/// Watches library directories and `config_dir/config.json` on a background thread.
///
/// Dropping it closes the control pipe and joins the thread.
pub struct LibraryWatcher {
    state: Arc<Mutex<WatchState>>,
    wake_write: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

struct WatchState {
    libraries: Vec<PathBuf>,
    dirty: bool,
}

impl LibraryWatcher {
    /// Starts watching `libraries` and `config_dir` (for `config.json`), calling `on_scan` with
    /// the rescanned library games and `on_config` when `config.json` changes on disk.
    pub fn start(
        config_dir: PathBuf,
        libraries: Vec<PathBuf>,
        debounce: Duration,
        on_scan: impl Fn(Vec<Game>) + Send + 'static,
        on_config: impl Fn() + Send + 'static,
    ) -> Self {
        let state = Arc::new(Mutex::new(WatchState { libraries, dirty: true }));
        let Ok((inotify_fd, pipe_read, pipe_write)) = init_fds() else {
            return Self { state, wake_write: None, thread: None };
        };
        let thread_state = state.clone();
        let thread = std::thread::spawn(move || {
            run_loop(inotify_fd, pipe_read, config_dir, thread_state, debounce, &on_scan, &on_config);
        });
        Self { state, wake_write: Some(pipe_write), thread: Some(thread) }
    }

    /// Updates the set of watched library directories.
    pub fn set_libraries(&self, libraries: &[PathBuf]) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.libraries == libraries {
                return;
            }
            st.libraries = libraries.to_vec();
            st.dirty = true;
        }
        if let Some(fd) = &self.wake_write {
            let b = [1u8];
            unsafe { libc::write(fd.as_raw_fd(), b.as_ptr().cast(), 1) };
        }
    }
}

impl Drop for LibraryWatcher {
    fn drop(&mut self) {
        // Closing the write end wakes `poll` with POLLHUP on the read end, telling the thread
        // to exit cleanly.
        self.wake_write.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn init_fds() -> Result<(OwnedFd, OwnedFd, OwnedFd), ()> {
    let inotify = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if inotify < 0 {
        return Err(());
    }
    let inotify_fd = unsafe { OwnedFd::from_raw_fd(inotify) };

    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(());
    }
    let pipe_read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let pipe_write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((inotify_fd, pipe_read, pipe_write))
}

fn run_loop(
    inotify_fd: OwnedFd,
    pipe_read: OwnedFd,
    config_dir: PathBuf,
    state: Arc<Mutex<WatchState>>,
    debounce: Duration,
    on_scan: &dyn Fn(Vec<Game>),
    on_config: &dyn Fn(),
) {
    let mut lib_watches: HashMap<PathBuf, i32> = HashMap::new();
    let mut config_wd: Option<i32> = None;
    let mut libraries: Vec<PathBuf> = Vec::new();

    let mut pending_libs = false;
    let mut pending_config = false;
    let mut deadline: Option<Instant> = None;
    let mut max_deadline: Option<Instant> = None;

    loop {
        // Sync watches whenever `set_libraries` marked `dirty` (including initial startup).
        let sync = {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.dirty {
                st.dirty = false;
                Some(st.libraries.clone())
            } else {
                None
            }
        };
        if let Some(new_libs) = sync {
            libraries = new_libs;
            sync_watches(inotify_fd.as_raw_fd(), &libraries, &mut lib_watches, &config_dir, &mut config_wd);
        }

        let timeout_ms = match deadline {
            Some(dl) => dl.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32,
            None => -1,
        };

        let mut pfds = [
            libc::pollfd { fd: inotify_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: pipe_read.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }

        // Control pipe closed -> `LibraryWatcher` was dropped.
        if pfds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
        if pfds[1].revents & libc::POLLIN != 0 {
            drain_pipe(pipe_read.as_raw_fd());
        }

        if pfds[0].revents & libc::POLLIN != 0 {
            let (saw_lib, saw_cfg) = read_inotify(inotify_fd.as_raw_fd(), &mut lib_watches, &mut config_wd);
            if saw_lib || saw_cfg {
                pending_libs |= saw_lib;
                pending_config |= saw_cfg;
                let now = Instant::now();
                let max_dl = *max_deadline.get_or_insert(now + MAX_WAIT);
                deadline = Some((now + debounce).min(max_dl));
            }
        }

        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            if pending_config {
                on_config();
                pending_config = false;
            }
            if pending_libs {
                let games = scan_libraries(&libraries);
                on_scan(games);
                pending_libs = false;
            }
            deadline = None;
            max_deadline = None;
        }
    }
}

fn sync_watches(
    inotify_fd: i32,
    libraries: &[PathBuf],
    lib_watches: &mut HashMap<PathBuf, i32>,
    config_dir: &Path,
    config_wd: &mut Option<i32>,
) {
    if config_wd.is_none() {
        *config_wd = add_watch(inotify_fd, config_dir, CONFIG_MASK);
    }
    lib_watches.retain(|path, &mut wd| {
        if libraries.iter().any(|l| l == path) {
            true
        } else {
            unsafe { libc::inotify_rm_watch(inotify_fd, wd) };
            false
        }
    });
    for lib in libraries {
        if !lib_watches.contains_key(lib)
            && let Some(wd) = add_watch(inotify_fd, lib, LIB_MASK)
        {
            lib_watches.insert(lib.clone(), wd);
        }
    }
}

fn add_watch(inotify_fd: i32, path: &Path, mask: u32) -> Option<i32> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let wd = unsafe { libc::inotify_add_watch(inotify_fd, c_path.as_ptr(), mask) };
    (wd >= 0).then_some(wd)
}

fn drain_pipe(fd: i32) {
    let mut buf = [0u8; 64];
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

fn read_inotify(
    fd: i32,
    lib_watches: &mut HashMap<PathBuf, i32>,
    config_wd: &mut Option<i32>,
) -> (bool, bool) {
    #[repr(C, align(8))]
    struct Buf([u8; 4096]);

    let mut buf = Buf([0u8; 4096]);
    let mut saw_lib = false;
    let mut saw_cfg = false;

    loop {
        let n = unsafe { libc::read(fd, buf.0.as_mut_ptr().cast(), buf.0.len()) };
        if n <= 0 {
            break;
        }
        let n = n as usize;
        let mut offset = 0;
        let header_len = std::mem::size_of::<libc::inotify_event>();
        while offset + header_len <= n {
            let ev = unsafe { std::ptr::read_unaligned(buf.0[offset..].as_ptr().cast::<libc::inotify_event>()) };
            let step = header_len + ev.len as usize;
            if offset + step > n {
                break;
            }
            let name = if ev.len > 0 {
                CStr::from_bytes_until_nul(&buf.0[offset + header_len..offset + step])
                    .ok()
                    .and_then(|s| s.to_str().ok())
            } else {
                None
            };
            offset += step;

            if ev.mask & libc::IN_IGNORED != 0 {
                continue;
            }
            if *config_wd == Some(ev.wd) {
                if name == Some("config.json") {
                    saw_cfg = true;
                }
                continue;
            }
            if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                lib_watches.retain(|_, &mut wd| wd != ev.wd);
            }
            saw_lib = true;
        }
    }

    (saw_lib, saw_cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{add_game, tempdir};
    use std::sync::mpsc;

    #[test]
    fn detects_added_and_removed_games_with_debounce() {
        let dir = tempdir();
        let lib = dir.path().join("lib");
        let cfg_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();

        let (tx, rx) = mpsc::channel();
        let _watcher = LibraryWatcher::start(
            cfg_dir,
            vec![lib.clone()],
            Duration::from_millis(25),
            move |games| {
                let _ = tx.send(games);
            },
            || {},
        );

        // Give the watcher thread a moment to install its initial inotify watch.
        std::thread::sleep(Duration::from_millis(20));

        add_game(&lib, "Alpha", 100);
        let games = rx.recv_timeout(Duration::from_secs(2)).expect("watcher reports added game");
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].name, "Alpha");

        std::fs::remove_dir_all(lib.join("Alpha")).unwrap();
        let games = rx.recv_timeout(Duration::from_secs(2)).expect("watcher reports removed game");
        assert!(games.is_empty());
    }

    #[test]
    fn detects_config_json_changes_and_library_list_updates() {
        let dir = tempdir();
        let lib1 = dir.path().join("lib1");
        let lib2 = dir.path().join("lib2");
        let cfg_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&lib1).unwrap();
        std::fs::create_dir_all(&lib2).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();

        let (scan_tx, scan_rx) = mpsc::channel();
        let (cfg_tx, cfg_rx) = mpsc::channel();
        let watcher = LibraryWatcher::start(
            cfg_dir.clone(),
            vec![lib1.clone()],
            Duration::from_millis(25),
            move |games| {
                let _ = scan_tx.send(games);
            },
            move || {
                let _ = cfg_tx.send(());
            },
        );
        std::thread::sleep(Duration::from_millis(20));

        // Writing config.json triggers `on_config`.
        std::fs::write(cfg_dir.join("config.json"), "{}").unwrap();
        cfg_rx.recv_timeout(Duration::from_secs(2)).expect("watcher reports config.json write");

        // Adding a game to an unwatched library does not trigger; switching watched libraries
        // to `lib2` then detects new games there.
        watcher.set_libraries(std::slice::from_ref(&lib2));
        std::thread::sleep(Duration::from_millis(20));
        add_game(&lib2, "Beta", 200);
        let games = scan_rx.recv_timeout(Duration::from_secs(2)).expect("watcher reports game in lib2");
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].name, "Beta");
    }
}
