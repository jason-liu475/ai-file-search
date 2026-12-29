//! inotify has one watch per directory. Build the descriptor map before
//! reconciliation; rebuild it after moves, removals and kernel overflows.
use std::collections::HashMap;
use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::thread::{self, JoinHandle};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

use super::{Arc, Inbox, Path, PathBuf, io};

pub const NAME: &str = "inotify";

pub struct Listener {
    stop: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Tree {
    fd: OwnedFd,
    directories: HashMap<i32, PathBuf>,
}

impl Tree {
    fn register(&mut self, inbox: &Inbox, start: &Path) -> io::Result<()> {
        let flags = WatchFlags::ONLYDIR
            | WatchFlags::DONT_FOLLOW
            | WatchFlags::EXCL_UNLINK
            | WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVE
            | WatchFlags::MODIFY
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::ATTRIB
            | WatchFlags::MOVE_SELF
            | WatchFlags::DELETE_SELF;
        let mut pending = vec![start.to_owned()];
        while let Some(relative) = pending.pop() {
            let path = inbox.root.join(&relative);
            let wd = inotify::add_watch(&self.fd, &path, flags)?;
            if let Some(existing) = self.directories.get(&wd) {
                if existing != &relative {
                    return Err(io::Error::other("multiple paths to one watched directory"));
                }
                continue;
            }
            for entry in std::fs::read_dir(&path)? {
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && !inbox
                        .policy
                        .excluded_names()
                        .any(|excluded| entry.file_name() == excluded)
                {
                    pending.push(relative.join(entry.file_name()));
                }
            }
            self.directories.insert(wd, relative);
        }
        Ok(())
    }

    fn run(&mut self, inbox: &Inbox, stop: &UnixStream) -> io::Result<()> {
        let mut buffer = vec![MaybeUninit::uninit(); 64 * 1024];
        loop {
            let mut fds = [
                PollFd::new(stop, PollFlags::IN),
                PollFd::new(&self.fd, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Err(Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
                Ok(_) if !fds[0].revents().is_empty() => return Ok(()),
                Ok(_) if !fds[1].revents().contains(PollFlags::IN) => {
                    return Err(io::Error::other("inotify unavailable"));
                }
                Ok(_) => {}
            }

            let mut reader = inotify::Reader::new(&self.fd, &mut buffer);
            let mut additions = Vec::new();
            loop {
                let event = match reader.next() {
                    Ok(event) => event,
                    Err(Errno::INTR) => continue,
                    Err(Errno::AGAIN) => break,
                    Err(e) => return Err(e.into()),
                };
                let flags = event.events();
                if flags.intersects(
                    ReadFlags::QUEUE_OVERFLOW
                        | ReadFlags::UNMOUNT
                        | ReadFlags::IGNORED
                        | ReadFlags::DELETE_SELF
                        | ReadFlags::MOVE_SELF,
                ) {
                    return Err(io::Error::other("inotify mapping invalidated"));
                }
                let Some(parent) = self.directories.get(&event.wd()) else {
                    return Err(io::Error::other("unknown watch descriptor"));
                };
                if let Some(name) = event.file_name() {
                    let name = OsStr::from_bytes(name.to_bytes());
                    if !flags.contains(ReadFlags::ISDIR) {
                        inbox.file(&parent.join(name));
                    } else if !inbox
                        .policy
                        .excluded_names()
                        .any(|excluded| name == excluded)
                    {
                        if flags.intersects(ReadFlags::DELETE | ReadFlags::MOVED_FROM) {
                            return Err(io::Error::other("directory removed or moved"));
                        }
                        if flags.intersects(ReadFlags::CREATE | ReadFlags::MOVED_TO) {
                            additions.push(parent.join(name));
                        }
                    }
                }
                // Return to poll even under a continuous stream, so stop wins.
                if reader.is_buffer_empty() {
                    break;
                }
            }
            if !additions.is_empty() {
                for path in additions {
                    self.register(inbox, &path)?;
                }
                // Children could already exist before their watch was armed.
                inbox.reconcile(false);
            }
        }
    }
}

pub fn start(inbox: &Arc<Inbox>) -> io::Result<Listener> {
    let mut tree = Tree {
        fd: inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?,
        directories: HashMap::new(),
    };
    tree.register(inbox, Path::new(""))?;
    let (stop, receiver) = UnixStream::pair()?;
    let events = Arc::clone(inbox);
    let worker = thread::Builder::new()
        .name("inotify".into())
        .spawn(move || {
            if tree.run(&events, &receiver).is_err() {
                events.reconcile(true);
            }
        })?;
    Ok(Listener {
        stop: Some(stop),
        worker: Some(worker),
    })
}
