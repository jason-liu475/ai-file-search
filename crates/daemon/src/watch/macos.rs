//! `FSEvents` delivers coalesced hints. A rename does not reliably identify
//! both endpoints or distinguish a moved directory from a removed file.
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Config, Event, EventKind, RecursiveMode, Watcher};

use super::{Arc, Inbox, io};

pub const NAME: &str = "FSEvents";
pub use notify::FsEventWatcher as Listener;

fn report(inbox: &Inbox, event: notify::Result<Event>) {
    let Ok(event) = event else {
        return inbox.reconcile(true);
    };
    if event.need_rescan() || event.paths.is_empty() {
        return inbox.reconcile(false);
    }
    for path in &event.paths {
        let Ok(relative) = path.strip_prefix(&inbox.root) else {
            inbox.reconcile(false);
            continue;
        };
        if relative.as_os_str().is_empty() {
            inbox.reconcile(true);
            continue;
        }
        match event.kind {
            EventKind::Access(_) => {}
            EventKind::Create(CreateKind::File)
            | EventKind::Remove(RemoveKind::File)
            | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_)) => {
                inbox.file(relative);
            }
            _ if !inbox.excluded(relative) => inbox.reconcile(false),
            _ => {}
        }
    }
}

pub fn start(inbox: &Arc<Inbox>) -> io::Result<Listener> {
    let events = Arc::clone(inbox);
    let mut watcher = Listener::new(move |event| report(&events, event), Config::default())
        .map_err(io::Error::other)?;
    watcher
        .watch(&inbox.root, RecursiveMode::Recursive)
        .map_err(io::Error::other)?;
    Ok(watcher)
}
