use std::cell::UnsafeCell;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use windows_sys::Win32::Foundation::{
    ERROR_BUFFER_OVERFLOW, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_NOTIFY_ENUM_DIR, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME,
    FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

const FILE_CHANGES: u32 =
    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
const BUFFER_SIZE: u32 = 64 * 1024;

/// A hint about changes below the watched root. Notifications can be coalesced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WatchEvent {
    /// A relative file path, including each side of a rename.
    Path(PathBuf),
    /// The directory tree changed or individual changes could not be recovered.
    Rescan,
    /// The watch stopped unexpectedly and must be recreated.
    Failed,
}

/// A recursive Windows directory watch. Dropping it stops both native reads.
#[must_use = "dropping the watch stops notifications"]
pub struct DirectoryWatch {
    stop: Arc<OwnedHandle>,
    worker: Option<JoinHandle<()>>,
}

impl DirectoryWatch {
    /// Registers both filters before returning. The callback runs serially on
    /// the watch thread and should return promptly; drop waits for that thread.
    ///
    /// # Errors
    ///
    /// Returns an error if opening the directory, creating the worker or
    /// registering either recursive notification request fails.
    pub fn start(root: &Path, callback: impl Fn(WatchEvent) + Send + 'static) -> io::Result<Self> {
        let root = std::path::absolute(root)?;
        let stop = Arc::new(event()?);
        let signal = Arc::clone(&stop);
        let (ready, started) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("directory-watch".into())
            .spawn(move || {
                let mut registered = false;
                let result = catch_unwind(AssertUnwindSafe(|| {
                    // Independent handles keep separate kernel buffers and filters.
                    // Deleted directory names cannot be classified by stat.
                    let mut files = Read::open(&root, FILE_CHANGES)?;
                    let mut dirs = Read::open(&root, FILE_NOTIFY_CHANGE_DIR_NAME)?;
                    files.submit()?;
                    dirs.submit()?;
                    registered = true;
                    if ready.send(Ok(())).is_err() {
                        return Ok(());
                    }
                    listen(&root, &signal, &mut files, &mut dirs, &callback)
                }));
                if !registered {
                    if let Ok(Err(error)) = result {
                        let _ = ready.send(Err(error));
                    }
                } else if !matches!(result, Ok(Ok(()))) && !stopped(&signal) {
                    callback(WatchEvent::Failed);
                }
            })?;
        let watch = Self {
            stop,
            worker: Some(worker),
        };
        started
            .recv()
            .map_err(|_| io::Error::other("watch worker exited during registration"))??;
        Ok(watch)
    }
}

impl Drop for DirectoryWatch {
    fn drop(&mut self) {
        // SAFETY: both threads retain the event until they are done with it.
        unsafe { SetEvent(self.stop.as_raw_handle()) };
        // A callback can drop its own watch. The worker still owns all I/O
        // resources and will see the stop signal before its next dispatch.
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: no name or custom security attributes; manual reset, initially clear.
    let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateEventW transferred one valid and uniquely owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn stopped(stop: &OwnedHandle) -> bool {
    // SAFETY: this is a live manual-reset event. Only checked during dispatch.
    unsafe { WaitForSingleObject(stop.as_raw_handle(), 0) == WAIT_OBJECT_0 }
}

fn listen(
    root: &Path,
    stop: &OwnedHandle,
    files: &mut Read,
    dirs: &mut Read,
    callback: &impl Fn(WatchEvent),
) -> io::Result<()> {
    let handles = [
        stop.as_raw_handle(),
        dirs.event.as_raw_handle(),
        files.event.as_raw_handle(),
    ];
    loop {
        // SAFETY: all three events stay live for the entire blocking wait.
        let index = unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, INFINITE) };
        let read = match index {
            WAIT_OBJECT_0 => return Ok(()),
            1 => &mut *dirs,
            2 => &mut *files,
            _ => return Err(io::Error::last_os_error()),
        };
        let paths = read.complete()?;
        // Re-arm before calling user code. An overflow can also surface at
        // submission time; retry once, never spin on a broken handle.
        let submitted = read.submit();
        if submitted.as_ref().is_err_and(lost_changes) {
            let retry = read.submit();
            callback(WatchEvent::Rescan);
            retry?;
            continue;
        }
        let Some(paths) = paths else {
            callback(WatchEvent::Rescan);
            submitted?;
            continue;
        };
        submitted?;
        for (action, path) in paths {
            if stopped(stop) {
                return Ok(());
            }
            // LAST_WRITE also reports the parent directory when a child
            // changes. Never use a metadata lookup for name events.
            if action == FILE_ACTION_MODIFIED && root.join(&path).is_dir() {
                continue;
            }
            callback(WatchEvent::Path(path));
        }
    }
}

fn lost_changes(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(i32::cast_unsigned),
        Some(ERROR_NOTIFY_ENUM_DIR | ERROR_MORE_DATA | ERROR_BUFFER_OVERFLOW)
    )
}

// The first field is DWORD-aligned even though decoding only needs bytes.
#[repr(C, align(4))]
struct Storage {
    bytes: [u8; BUFFER_SIZE as usize],
    overlapped: OVERLAPPED,
}

struct Read {
    directory: File,
    event: OwnedHandle,
    filter: u32,
    // Only Windows may touch this allocation between submit and completion.
    storage: Box<UnsafeCell<Storage>>,
    pending: bool,
}

impl Read {
    fn open(root: &Path, filter: u32) -> io::Result<Self> {
        let directory = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(root)?;
        if !directory.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        // SAFETY: Storage contains only bytes and an OVERLAPPED whose default
        // representation is all zeroes. UnsafeCell has the same layout as Storage.
        let storage = unsafe { Box::<UnsafeCell<Storage>>::new_zeroed().assume_init() };
        Ok(Self {
            directory,
            event: event()?,
            filter,
            storage,
            pending: false,
        })
    }

    fn submit(&mut self) -> io::Result<()> {
        assert!(!self.pending);
        let event = self.event.as_raw_handle();
        // SAFETY: this request owns the event and has no outstanding operation.
        if unsafe { ResetEvent(event) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let storage = self.storage.get_mut();
        storage.overlapped = OVERLAPPED {
            hEvent: event,
            ..OVERLAPPED::default()
        };
        // SAFETY: the directory is overlapped, bytes is DWORD-aligned and
        // BUFFER_SIZE bytes long. The separate fields have stable heap addresses.
        // No Rust references into storage are used while the request is pending;
        // Drop cancels and waits even on partial startup or callback unwind.
        let queued = unsafe {
            ReadDirectoryChangesW(
                self.directory.as_raw_handle(),
                storage.bytes.as_mut_ptr().cast(),
                BUFFER_SIZE,
                1,
                self.filter,
                ptr::null_mut(),
                &raw mut storage.overlapped,
                None,
            )
        };
        if queued == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING.cast_signed()) {
                return Err(error);
            }
        }
        self.pending = true;
        Ok(())
    }

    fn finish(&mut self) -> io::Result<usize> {
        let mut bytes = 0;
        // SAFETY: the original directory, unique event and OVERLAPPED are live.
        // TRUE waits for terminal completion, including after CancelIoEx.
        let ok = unsafe {
            GetOverlappedResult(
                self.directory.as_raw_handle(),
                &raw const (*self.storage.get()).overlapped,
                &raw mut bytes,
                1,
            )
        };
        self.pending = false;
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(bytes as usize)
    }

    fn complete(&mut self) -> io::Result<Option<Vec<(u32, PathBuf)>>> {
        match self.finish() {
            Ok(_) if self.filter == FILE_NOTIFY_CHANGE_DIR_NAME => Ok(None),
            Ok(n) => Ok(self.storage.get_mut().bytes.get(..n).and_then(decode)),
            Err(error) if lost_changes(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Read {
    fn drop(&mut self) {
        if self.pending {
            // SAFETY: this private directory handle has just one outstanding
            // request. Even if cancellation races completion, drain it before
            // releasing either the native handles or the backing allocation.
            unsafe { CancelIoEx(self.directory.as_raw_handle(), ptr::null()) };
            let _ = self.finish();
        }
    }
}

// FILE_NOTIFY_INFORMATION is a chain of byte offsets and length-prefixed
// UTF-16 names, not a fixed-size array or a sequence of NUL-terminated strings.
// Reject the entire batch on a malformed record or zero-byte overflow.
fn decode(mut bytes: &[u8]) -> Option<Vec<(u32, PathBuf)>> {
    let mut paths = Vec::new();
    loop {
        let header = bytes.first_chunk::<12>()?;
        let next = u32::from_le_bytes(header[..4].try_into().ok()?) as usize;
        let action = u32::from_le_bytes(header[4..8].try_into().ok()?);
        let len = u32::from_le_bytes(header[8..].try_into().ok()?) as usize;
        if !matches!(
            action,
            FILE_ACTION_ADDED
                | FILE_ACTION_REMOVED
                | FILE_ACTION_MODIFIED
                | FILE_ACTION_RENAMED_OLD_NAME
                | FILE_ACTION_RENAMED_NEW_NAME
        ) || !len.is_multiple_of(2)
        {
            return None;
        }
        let end = header.len().checked_add(len)?;
        let units: Vec<_> = bytes
            .get(header.len()..end)?
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let name = String::from_utf16(&units).ok()?;
        if name.contains(['\0', ':', '/'])
            || name.split('\\').any(|part| matches!(part, "" | "." | ".."))
        {
            return None;
        }
        paths.push((action, PathBuf::from(name)));
        if next == 0 {
            // The final record may have alignment padding, not another record.
            return (bytes.len() - end < header.len()).then_some(paths);
        }
        if next < end || !next.is_multiple_of(4) {
            return None;
        }
        bytes = bytes.get(next..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn record(action: u32, name: &str) -> Vec<u8> {
        let name: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut bytes = vec![0; 4];
        bytes.extend(action.to_le_bytes());
        bytes.extend(u32::try_from(name.len()).unwrap().to_le_bytes());
        bytes.extend(name);
        bytes
    }

    #[test]
    fn decodes_both_names_and_rejects_corrupt_chains() {
        let mut bytes = record(FILE_ACTION_RENAMED_OLD_NAME, "old");
        bytes.resize(20, 0);
        bytes[..4].copy_from_slice(&20_u32.to_le_bytes());
        bytes.extend(record(FILE_ACTION_RENAMED_NEW_NAME, "sub\\new"));
        assert_eq!(
            decode(&bytes).unwrap(),
            [
                (FILE_ACTION_RENAMED_OLD_NAME, PathBuf::from("old")),
                (FILE_ACTION_RENAMED_NEW_NAME, PathBuf::from("sub\\new"))
            ]
        );
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        for offset in [0_u32, 4, 18, 21, 100, u32::MAX] {
            bytes[..4].copy_from_slice(&offset.to_le_bytes());
            assert_eq!(decode(&bytes), None);
        }
    }

    #[test]
    fn lost_or_undecodable_changes_require_rescan() {
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&record(99, "unknown")), None);
        for name in ["", "..", r"x\..\y", r"\root", r"C:\x", "x\0y"] {
            assert_eq!(decode(&record(FILE_ACTION_ADDED, name)), None);
        }
        let mut bytes = record(FILE_ACTION_ADDED, "x");
        bytes[12..].copy_from_slice(&0xd800_u16.to_le_bytes());
        assert_eq!(decode(&bytes), None);
        bytes[8] = 1;
        assert_eq!(decode(&bytes), None);
        for code in [
            ERROR_NOTIFY_ENUM_DIR,
            ERROR_MORE_DATA,
            ERROR_BUFFER_OVERFLOW,
        ] {
            assert!(lost_changes(&io::Error::from_raw_os_error(
                code.cast_signed()
            )));
        }
        assert!(!lost_changes(&io::Error::from_raw_os_error(
            ERROR_OPERATION_ABORTED.cast_signed()
        )));
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "aifs-watch-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn watch(root: &Path) -> (DirectoryWatch, mpsc::Receiver<WatchEvent>) {
        let (tx, rx) = mpsc::channel();
        let watch = DirectoryWatch::start(root, move |event| {
            let _ = tx.send(event);
        })
        .unwrap();
        (watch, rx)
    }

    fn expect_path(rx: &mpsc::Receiver<WatchEvent>, expected: &Path) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let event = rx.recv_timeout(deadline - Instant::now()).unwrap();
            let WatchEvent::Path(path) = event else {
                panic!("expected a file event, got {event:?}");
            };
            assert!(path.is_relative());
            if path == expected {
                return;
            }
        }
    }

    #[test]
    fn native_recursive_files_are_registered_before_return() {
        let root = TestDir::new();
        fs::create_dir(root.0.join("sub")).unwrap();
        let name = Path::new("sub\\\u{6587}.txt");
        let file = root.0.join(name);
        let renamed = Path::new("sub\\renamed.txt");
        let (guard, rx) = watch(&root.0);
        File::create(&file).unwrap();
        expect_path(&rx, name);
        drop(guard);
        // Isolate each operation from any duplicate notifications for the last.
        let (guard, rx) = watch(&root.0);
        fs::write(&file, "written").unwrap();
        expect_path(&rx, name);
        drop(guard);
        let (guard, rx) = watch(&root.0);
        fs::rename(&file, root.0.join(renamed)).unwrap();
        expect_path(&rx, name);
        expect_path(&rx, renamed);
        drop(guard);
        let (_guard, rx) = watch(&root.0);
        fs::remove_file(root.0.join(renamed)).unwrap();
        expect_path(&rx, renamed);
    }

    #[test]
    fn native_directory_creation_rename_move_and_deletion_require_rescan() {
        let root = TestDir::new();
        let sub = root.0.join("sub");
        fs::create_dir(&sub).unwrap();
        let dir = sub.join("dir");
        let renamed = sub.join("renamed");
        let moved = root.0.join("moved");
        let (_guard, rx) = watch(&root.0);
        let rescan = || assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), WatchEvent::Rescan);
        fs::create_dir(&dir).unwrap();
        rescan();
        fs::rename(&dir, &renamed).unwrap();
        rescan();
        fs::rename(&renamed, &moved).unwrap();
        rescan();
        fs::remove_dir(&moved).unwrap();
        rescan();
    }

    #[test]
    fn invalid_roots_fail_at_start_and_idle_drop_drains_requests() {
        let root = TestDir::new();
        let file = root.0.join("file");
        assert!(DirectoryWatch::start(&file, |_| {}).is_err());
        File::create(&file).unwrap();
        assert!(DirectoryWatch::start(&file, |_| {}).is_err());
        let (guard, rx) = watch(&root.0);
        drop(guard);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn native_overflow_reports_rescan_and_continues() {
        let root = TestDir::new();
        let (tx, rx) = mpsc::channel();
        let (resume, paused) = mpsc::channel();
        let _guard = DirectoryWatch::start(&root.0, move |event| {
            let pause = event == WatchEvent::Path("pause".into());
            tx.send(event).unwrap();
            if pause {
                paused.recv_timeout(TIMEOUT).unwrap();
            }
        })
        .unwrap();
        File::create(root.0.join("pause")).unwrap();
        expect_path(&rx, Path::new("pause"));
        // Hold dispatch while changes accumulate on the native handle. The
        // names alone occupy 80 KiB, even without the per-record headers.
        for i in 0..320 {
            File::create(root.0.join(format!("{i:0128}"))).unwrap();
        }
        resume.send(()).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match rx.recv_timeout(deadline - Instant::now()).unwrap() {
                WatchEvent::Path(_) => (),
                WatchEvent::Rescan => break,
                WatchEvent::Failed => panic!("overflow stopped the watch"),
            }
        }
        File::create(root.0.join("recovered")).unwrap();
        expect_path(&rx, Path::new("recovered"));
    }

    #[test]
    fn removing_the_watched_root_reports_failure() {
        let root = TestDir::new();
        let (_guard, rx) = watch(&root.0);
        fs::remove_dir(&root.0).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while rx.recv_timeout(deadline - Instant::now()).unwrap() != WatchEvent::Failed {}
        assert_eq!(
            rx.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn callback_can_drop_its_own_watch() {
        let root = TestDir::new();
        let (send, receive) = mpsc::channel::<DirectoryWatch>();
        let (done, rx) = mpsc::channel();
        let guard = DirectoryWatch::start(&root.0, move |event| {
            drop(receive.recv().unwrap());
            done.send(event).unwrap();
        })
        .unwrap();
        send.send(guard).unwrap();
        File::create(root.0.join("file")).unwrap();
        assert_eq!(
            rx.recv_timeout(TIMEOUT).unwrap(),
            WatchEvent::Path("file".into())
        );
        assert_eq!(
            rx.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn unexpected_worker_unwind_drains_io_and_reports_failure() {
        let root = TestDir::new();
        let (tx, rx) = mpsc::channel();
        let _guard = DirectoryWatch::start(&root.0, move |event| {
            assert_eq!(event, WatchEvent::Failed, "simulate a failed dispatch");
            tx.send(event).unwrap();
        })
        .unwrap();
        File::create(root.0.join("file")).unwrap();
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), WatchEvent::Failed);
        assert_eq!(
            rx.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
