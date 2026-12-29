//! Restart and periodic catch-up. The live subscription is already armed. Freeze
//! `NextUsn` *before* the scan/read and never move it on ordinary notifications.
mod changes;
mod checkpoint;
#[cfg(test)]
mod tests;

use std::io;
use std::path::PathBuf;

use ai_file_search_indexer::{IndexWriterGuard, RefreshSummary, usn_checkpoint_path};
use ai_file_search_platform::usn::{Journal, State};

use super::{AutoScope, Inbox, MAX_PATHS, Outcome};
use changes::Changes;
use checkpoint::{Header, Scope, Table};

type Failure = &'static str;

#[derive(Default)]
pub(super) struct Report {
    pub replays: u64,
    pub checkpoint: bool,
    pub fallback: Option<Failure>,
    pub redacted: bool,
    pub inspected: usize,
    pub startup_us: u64,
    pub rotations: u64,
    cursor: Option<State>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Startup,
    Rotate,
    Full,
}

fn needs_rotation(saved: State, current: State) -> bool {
    saved.id != current.id
        || saved.next < current.first
        || saved.next > current.next
        || current.next - saved.next >= 8 * 1024 * 1024
}

pub(super) fn rotation_due(inbox: &Inbox) -> bool {
    let Some(saved) = inbox.usn.lock().expect("USN progress").cursor else {
        return false;
    };
    Journal::open(&inbox.root)
        .and_then(|volume| volume.state())
        .is_ok_and(|current| needs_rotation(saved, current))
}

struct Window {
    volume: Journal,
    state: State,
    scope: Scope,
    path: PathBuf,
}

impl Window {
    fn open(
        scope: &AutoScope,
        guard: &IndexWriterGuard,
        artifacts: &[PathBuf],
    ) -> Result<Self, Failure> {
        let volume = Journal::open(&scope.root).map_err(|_| "volume unavailable")?;
        let state = volume.state().map_err(|_| "journal unavailable")?;
        let path = usn_checkpoint_path(guard.index_path());
        let scope = Scope::capture(scope, guard.index_path(), artifacts)?;
        Ok(Self {
            volume,
            state,
            scope,
            path,
        })
    }

    fn prepare(&self, inbox: &Inbox) -> Result<(Table, Vec<String>), Failure> {
        let (header, table) = checkpoint::load(&self.path)?;
        let mut index = header.validate(&self.scope, self.state)?;
        let directories = table.directories(self.scope.root_id)?;
        let mut changes = Changes::default();
        let mut failure = None;
        self.volume
            .read(self.state.id, header.cursor, self.state.next, |record| {
                changes.visit(&directories, record).map_err(|reason| {
                    failure = Some(reason);
                    io::Error::other(reason)
                })
            })
            .map_err(|_| failure.unwrap_or("journal read failed"))?;
        if !self.scope.unchanged() {
            return Err("root changed");
        }
        let paths = changes.finish(&directories, &mut index, &inbox.root, &inbox.artifacts)?;
        Ok((table, paths))
    }

    fn save(self, table: &Table) -> Result<(), Failure> {
        let current = self.volume.state().map_err(|_| "journal unavailable")?;
        if self.state.id != current.id || !(current.first..=current.next).contains(&self.state.next)
        {
            return Err("journal discontinuity");
        }
        let header = Header::capture(self.scope, self.state)?;
        checkpoint::save(&self.path, &header, table)
    }
}

fn publish(window: Window, table: &Table, report: &mut Report) {
    let cursor = window.state;
    match window.save(table) {
        Ok(()) => {
            report.checkpoint = true;
            report.cursor = Some(cursor);
        }
        Err(reason) => report.fallback = Some(reason),
    }
}

fn reconcile(
    scope: &AutoScope,
    guard: &mut IndexWriterGuard,
    artifacts: &[PathBuf],
    inbox: &Inbox,
    allow_replay: bool,
    report: &mut Report,
) -> Result<RefreshSummary, String> {
    let window = match Window::open(scope, guard, artifacts) {
        Ok(window) => window,
        Err(reason) => {
            report.fallback = Some(reason);
            return scope.refresh(guard, artifacts).map(|(_, summary)| summary);
        }
    };
    report.redacted = window.volume.redacted();
    if allow_replay {
        match window.prepare(inbox) {
            Ok((table, paths)) => {
                report.inspected = paths.len();
                let update = if paths.is_empty() {
                    Ok(RefreshSummary::default())
                } else {
                    guard.refresh_paths(&paths, artifacts)
                };
                match update {
                    Ok(summary) => {
                        report.replays = 1;
                        publish(window, &table, report);
                        return Ok(summary);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::InvalidInput | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        report.fallback = Some("unsupported changed path");
                    }
                    // Do not write another generation on an ambiguous sync error.
                    Err(_) => return Err("incremental refresh failed".into()),
                }
            }
            Err(reason) => report.fallback = Some(reason),
        }
    }
    let mut table = Table::new();
    let mut tracking = Ok(());
    let (_, summary) = scope.refresh_tracking(guard, artifacts, |directory| {
        if tracking.is_ok() {
            tracking = table.push(&window.scope, directory);
        }
    })?;
    match tracking {
        Ok(()) => publish(window, &table, report),
        Err(reason) => report.fallback = Some(reason),
    }
    Ok(summary)
}

pub(super) fn run(
    scope: &AutoScope,
    guard: &mut IndexWriterGuard,
    artifacts: &[PathBuf],
    inbox: &Inbox,
    mode: Mode,
) -> Outcome {
    let mut report = Report::default();
    let started = std::time::Instant::now();
    let result = reconcile(
        scope,
        guard,
        artifacts,
        inbox,
        mode != Mode::Full,
        &mut report,
    );
    let full = report.replays == 0;
    let mut status = inbox.usn.lock().expect("USN progress");
    if mode == Mode::Startup {
        report.startup_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    } else {
        report.rotations = status.rotations + u64::from(mode == Mode::Rotate && report.checkpoint);
        report.startup_us = status.startup_us;
        report.replays = status.replays;
        report.inspected = status.inspected;
        if report.fallback.is_none() {
            report.fallback = status.fallback;
        }
    }
    *status = report;
    Outcome {
        full,
        attached: true,
        result,
    }
}
