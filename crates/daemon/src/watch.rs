//! One bounded mailbox between the native callback and the managed writer.
//! Registration precedes reconciliation. A batch is detached *before* scanning,
//! so a change to a path already visited by the scan survives for the next job.
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ai_file_search_indexer::{IndexArtifacts, IndexWriterGuard, RefreshSummary, ScanOptions};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until};

use super::managed::AutoScope;

#[cfg(test)]
mod tests;
#[cfg(windows)]
mod usn;

#[cfg(target_os = "linux")]
#[path = "watch/linux.rs"]
mod native;
#[cfg(target_os = "macos")]
#[path = "watch/macos.rs"]
mod native;

const COALESCE: Duration = Duration::from_millis(4);
const TREE_DELAY: Duration = Duration::from_millis(35);
const ROOT_CHECK: Duration = Duration::from_secs(2);
const MAX_BYTES: usize = 256 * 1024;
const MAX_PATHS: usize = 1024;

#[derive(Default)]
struct Pending {
    paths: BTreeSet<String>,
    bytes: usize,
    deadline: Option<Instant>,
    next_batch: Option<Instant>,
    full: bool,
    rearm: bool,
}

impl Pending {
    fn reconcile(&mut self, rearm: bool) {
        self.paths.clear();
        self.bytes = 0;
        self.full = true;
        self.rearm |= rearm;
        self.deadline
            .get_or_insert_with(|| Instant::now() + TREE_DELAY);
    }

    fn insert(&mut self, path: String) {
        if self.full {
            return;
        }
        let len = path.len();
        if self.paths.insert(path) {
            self.bytes += len;
            if self.paths.len() > MAX_PATHS || self.bytes > MAX_BYTES {
                self.reconcile(false);
            }
            // No timer on the first event after idle. Only burst traffic
            // waits for the remainder of the previous batch's window.
            self.deadline
                .get_or_insert_with(|| self.next_batch.unwrap_or_else(Instant::now));
        }
    }
}

struct Inbox {
    #[cfg(windows)]
    usn: Mutex<usn::Report>,
    root: PathBuf,
    policy: ScanOptions,
    artifacts: IndexArtifacts,
    pending: Mutex<Pending>,
    wake: Notify,
}

impl Inbox {
    fn edit(&self, update: impl FnOnce(&mut Pending)) {
        let mut pending = self.pending.lock().expect("watch mailbox");
        let was_empty = pending.deadline.is_none();
        update(&mut pending);
        if was_empty && pending.deadline.is_some() {
            self.wake.notify_one();
        }
    }

    fn reconcile(&self, rearm: bool) {
        self.edit(|pending| pending.reconcile(rearm));
    }

    fn excluded(&self, relative: &Path) -> bool {
        relative
            .ancestors()
            .skip(1)
            .filter_map(Path::file_name)
            .any(|name| {
                self.policy
                    .excluded_names()
                    .any(|excluded| name == excluded)
            })
            || self.artifacts.excludes(&self.root.join(relative))
    }

    fn file(&self, relative: &Path) {
        if self.excluded(relative) {
            return;
        }
        let Some(path) = relative.to_str() else {
            return self.reconcile(false);
        };
        if path.is_empty() || relative.is_absolute() {
            return self.reconcile(false);
        }
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        #[cfg(not(windows))]
        let path = path.to_owned();
        self.edit(|pending| pending.insert(path));
    }

    async fn next(&self) -> Batch {
        loop {
            let deadline = self.pending.lock().expect("watch mailbox").deadline;
            let Some(deadline) = deadline else {
                self.wake.notified().await;
                continue;
            };
            if deadline > Instant::now() {
                sleep_until(deadline).await;
            }
            let mut inbox = self.pending.lock().expect("watch mailbox");
            let pending = std::mem::take(&mut *inbox);
            if !pending.full {
                inbox.next_batch = Some(Instant::now() + COALESCE);
            }
            drop(inbox);
            return if pending.rearm {
                Batch::Reattach
            } else if pending.full {
                Batch::Full
            } else {
                Batch::Paths(pending.paths.into_iter().collect())
            };
        }
    }
}

#[cfg(windows)]
mod native {
    use super::{Arc, Inbox, io};
    pub use ai_file_search_platform::DirectoryWatch as Listener;
    use ai_file_search_platform::WatchEvent;
    pub const NAME: &str = "ReadDirectoryChangesW";

    pub fn start(inbox: &Arc<Inbox>) -> io::Result<Listener> {
        let events = Arc::clone(inbox);
        Listener::start(&inbox.root, move |event| match event {
            WatchEvent::Path(path) => events.file(&path),
            WatchEvent::Rescan => events.reconcile(false),
            WatchEvent::Failed => events.reconcile(true),
        })
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod native {
    use super::{Arc, Inbox, io};
    pub struct Listener;
    pub const NAME: &str = "unsupported";
    pub fn start(_: &Arc<Inbox>) -> io::Result<Listener> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

pub(super) enum Batch {
    CheckRoot,
    Paths(Vec<String>),
    Full,
    Reattach,
}

pub(super) struct Outcome {
    full: bool,
    attached: bool,
    result: Result<RefreshSummary, String>,
}

// Only the blocking worker opens, replaces and closes native registrations
// during recovery. IPC can continue while Linux walks a large directory tree.
pub(super) struct Subscription {
    #[cfg(windows)]
    startup: bool,
    #[cfg(windows)]
    next_usn_check: Instant,
    inbox: Arc<Inbox>,
    listener: Option<Registration>,
}

struct Registration {
    root: same_file::Handle,
    _listener: native::Listener,
}

impl Registration {
    fn open(inbox: &Arc<Inbox>) -> io::Result<Self> {
        if std::fs::canonicalize(&inbox.root)? != inbox.root {
            return Err(io::Error::other("watch root changed"));
        }
        let root = same_file::Handle::from_path(&inbox.root)?;
        let listener = native::start(inbox)?;
        Ok(Self {
            root,
            _listener: listener,
        })
    }

    fn current(&self, root: &Path) -> bool {
        same_file::Handle::from_path(root).is_ok_and(|handle| self.root == handle)
    }
}

impl Subscription {
    pub fn run(
        &mut self,
        batch: &Batch,
        scope: &AutoScope,
        guard: &mut IndexWriterGuard,
        artifacts: &[PathBuf],
    ) -> Option<Outcome> {
        if matches!(batch, Batch::CheckRoot)
            && self
                .listener
                .as_ref()
                .is_some_and(|r| r.current(&scope.root))
        {
            #[cfg(windows)]
            if Instant::now() >= self.next_usn_check {
                self.next_usn_check = Instant::now() + Duration::from_mins(1);
                if usn::rotation_due(&self.inbox) {
                    return Some(usn::run(
                        scope,
                        guard,
                        artifacts,
                        &self.inbox,
                        usn::Mode::Rotate,
                    ));
                }
            }
            return None;
        }
        if matches!(batch, Batch::Reattach | Batch::CheckRoot) {
            self.listener = None;
            self.listener = Registration::open(&self.inbox).ok();
        }
        if self.listener.is_none() {
            return Some(Outcome {
                full: true,
                attached: false,
                result: Err("watch registration failed".into()),
            });
        }
        if let Batch::Paths(paths) = batch {
            match guard.refresh_paths(paths, artifacts) {
                Ok(summary) => {
                    return Some(Outcome {
                        full: false,
                        attached: true,
                        result: Ok(summary),
                    });
                }
                // Links, case-only renames and non-portable spellings require
                // the same lookup rules as a full directory traversal.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::InvalidInput | io::ErrorKind::NotADirectory
                    ) => {}
                Err(_) => {
                    return Some(Outcome {
                        full: false,
                        attached: true,
                        result: Err("incremental refresh failed".into()),
                    });
                }
            }
        }
        #[cfg(windows)]
        {
            let mode = if std::mem::take(&mut self.startup) && matches!(batch, Batch::Full) {
                usn::Mode::Startup
            } else {
                usn::Mode::Full
            };
            Some(usn::run(scope, guard, artifacts, &self.inbox, mode))
        }
        #[cfg(not(windows))]
        Some(Outcome {
            full: true,
            attached: true,
            result: scope.refresh(guard, artifacts).map(|(_, summary)| summary),
        })
    }
}

pub(super) struct Watch {
    inbox: Arc<Inbox>,
    attached: bool,
    ready: bool,
    retry: Option<Instant>,
    check_due: Instant,
    failures: u32,
    errors: u64,
    full_scans: u64,
    batches: u64,
    changed_paths: usize,
    last_error: Option<String>,
}

impl Watch {
    pub fn start(
        scope: &AutoScope,
        index: &Path,
        artifacts: &[PathBuf],
    ) -> io::Result<(Self, Subscription)> {
        let inbox = Arc::new(Inbox {
            #[cfg(windows)]
            usn: Mutex::default(),
            root: scope.root.clone(),
            policy: scope.policy.clone(),
            artifacts: IndexArtifacts::resolve(index, artifacts)?,
            pending: Mutex::new(Pending {
                deadline: Some(Instant::now()),
                full: true,
                ..Pending::default()
            }),
            wake: Notify::new(),
        });
        let listener = Registration::open(&inbox)?;
        Ok((
            Self::new(Arc::clone(&inbox)),
            Subscription {
                #[cfg(windows)]
                startup: true,
                #[cfg(windows)]
                next_usn_check: Instant::now() + Duration::from_mins(1),
                inbox,
                listener: Some(listener),
            },
        ))
    }

    fn new(inbox: Arc<Inbox>) -> Self {
        Self {
            inbox,
            attached: true,
            ready: false,
            retry: None,
            failures: 0,
            check_due: Instant::now() + ROOT_CHECK,
            errors: 0,
            full_scans: 0,
            batches: 0,
            changed_paths: 0,
            last_error: None,
        }
    }

    pub async fn wait(watch: &mut Option<Self>) -> Batch {
        let Some(watch) = watch else {
            return std::future::pending().await;
        };
        if let Some(deadline) = watch.retry {
            sleep_until(deadline).await;
        }
        // A native handle can keep following a moved directory without
        // reporting a change at the original path. Probe one identity only.
        let batch = tokio::select! {
            biased;
            () = sleep_until(watch.check_due), if watch.retry.is_none() => {
                watch.check_due = Instant::now() + ROOT_CHECK;
                Batch::CheckRoot
            }
            batch = watch.inbox.next() => batch,
        };
        if matches!(batch, Batch::Reattach) {
            watch.attached = false;
            watch.ready = false;
        }
        batch
    }

    pub fn complete(&mut self, outcome: Option<Outcome>) -> bool {
        let Some(outcome) = outcome else {
            return false;
        };
        self.attached = outcome.attached;
        match outcome.result {
            Ok(summary) => {
                self.ready = true;
                self.retry = None;
                self.last_error = None;
                self.failures = 0;
                if outcome.full {
                    self.full_scans += 1;
                } else {
                    self.batches += 1;
                }
                self.changed_paths += summary.added + summary.updated + summary.removed;
                summary.has_changes()
            }
            Err(error) => {
                self.ready = false;
                self.errors += 1;
                self.last_error = Some(error);
                let delay = Duration::from_millis(250 << self.failures.min(7));
                self.failures = self.failures.saturating_add(1);
                self.retry = Some(Instant::now() + delay);
                self.inbox.reconcile(!self.attached);
                true
            }
        }
    }

    pub fn status(&self) -> Value {
        let pending = self.inbox.pending.lock().expect("watch mailbox");
        let active = self.attached && !pending.rearm;
        let status = json!({
            "enabled": true, "backend": native::NAME, "active": active,
            "ready": self.ready && active, "errors":self.errors, "last_error":self.last_error,
            "full_scans":self.full_scans, "batches":self.batches, "changed_paths":self.changed_paths,
            "pending_paths": pending.paths.len(), "rescan_pending": pending.full,
        });
        #[cfg(windows)]
        let status = {
            let mut status = status;
            let usn = self.inbox.usn.lock().expect("USN progress");
            status["usn_replays"] = json!(usn.replays);
            status["usn_checkpoint"] = json!(usn.checkpoint);
            status["usn_fallback"] = json!(usn.fallback);
            status["usn_redacted"] = json!(usn.redacted);
            status["usn_paths"] = json!(usn.inspected);
            status["usn_rotations"] = json!(usn.rotations);
            status["usn_startup_us"] = json!(usn.startup_us);
            status
        };
        status
    }
}
