//! Inotify watcher implementation for Linux, Android, and FreeBSD 14.5+.
//!
//! The inotify API provides a mechanism for monitoring filesystem events.  Inotify can be used to
//! monitor individual files, or to monitor directories.  When a directory is monitored, inotify
//! will return events for the directory itself, and for files inside the directory.

use super::event::*;
use super::{
    Config, Error, ErrorKind, EventHandler, PathOp, RecursiveMode, Result, UpdatePathsError,
    WatchPathConfig, WatchedPath, Watcher,
};
use crate::paths::{WatchPath, absolute_path, reported_path};
use crate::walk::{
    WalkFailure,
    recursive::{
        WalkRoots, WatchMetadata, preserved_watch_roots, recursive_user_watch_ancestor, subtree,
        update_watch_user_data, watch_removal_paths,
    },
};
use crate::{BoundSender, Receiver, Sender, bounded, unbounded};
use inotify as inotify_sys;
use inotify_sys::{EventMask, Inotify, WatchDescriptor, WatchMask};
use notify_types::event::EventKindMask;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry};
use std::ffi::{OsStr, OsString};
use std::fs::{Metadata, metadata, read_dir, symlink_metadata};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

const INOTIFY: mio::Token = mio::Token(0);
const MESSAGE: mio::Token = mio::Token(1);

/// Flags for a single `inotify_add_watch` call, not event kinds. Never store them in
/// [`Watch::watch_mask`], which is merged into later adds for the same path.
const RESOLUTION_FLAGS: WatchMask = WatchMask::DONT_FOLLOW
    .union(WatchMask::MASK_ADD)
    .union(WatchMask::MASK_CREATE)
    .union(WatchMask::ONLYDIR);

/// Convert an EventKindMask to the corresponding inotify WatchMask.
///
/// Recursive watches always include CREATE and both move events to track new
/// subdirectories and remove watches on directories moved out of the tree.
///
/// MOVE_SELF is not included: only the path of a user watch requests it, like DELETE_SELF.
/// The parent of any other watched directory already reports its rename.
fn event_kind_mask_to_watch_mask(mask: EventKindMask, is_recursive: bool) -> WatchMask {
    let mut watch_mask = WatchMask::empty();

    if is_recursive {
        watch_mask |= WatchMask::CREATE | WatchMask::MOVED_FROM | WatchMask::MOVED_TO;
    }

    if mask.intersects(EventKindMask::CREATE) {
        watch_mask |= WatchMask::CREATE;
    }

    if mask.intersects(EventKindMask::REMOVE) {
        watch_mask |= WatchMask::DELETE;
    }

    if mask.intersects(EventKindMask::MODIFY_NAME) {
        watch_mask |= WatchMask::MOVED_FROM | WatchMask::MOVED_TO;
    }

    if mask.intersects(EventKindMask::MODIFY_DATA) {
        // Note: CLOSE_WRITE is intentionally NOT included here because it generates
        // Access(Close(Write)) events, not Modify events. Users who want CLOSE_WRITE
        // events should use ACCESS_CLOSE.
        watch_mask |= WatchMask::MODIFY;
    }

    if mask.intersects(EventKindMask::MODIFY_META) {
        watch_mask |= WatchMask::ATTRIB;
    }

    if mask.intersects(EventKindMask::ACCESS_OPEN) {
        watch_mask |= WatchMask::OPEN;
    }

    if mask.intersects(EventKindMask::ACCESS_CLOSE) {
        watch_mask |= WatchMask::CLOSE_WRITE;
    }

    if mask.intersects(EventKindMask::ACCESS_CLOSE_NOWRITE) {
        watch_mask |= WatchMask::CLOSE_NOWRITE;
    }

    watch_mask
}

// The EventLoop will set up a mio::Poll and use it to wait for the following:
//
// -  messages telling it what to do
//
// -  events telling it that something has happened on one of the watched files.

struct EventLoop {
    running: bool,
    poll: mio::Poll,
    event_loop_waker: Arc<mio::Waker>,
    event_loop_tx: Sender<EventLoopMsg>,
    event_loop_rx: Receiver<EventLoopMsg>,
    inotify: Option<Inotify>,
    event_handler: Box<dyn EventHandler>,
    /// Absolute path -> inotify descriptor and watch metadata.
    watches: HashMap<PathBuf, Watch>,
    /// The paths in `watches`, ordered so that removing a directory finds the watches below it
    /// without scanning every watch.
    watch_paths: BTreeSet<PathBuf>,
    /// Explicit non-dereferenced non-directory watches that recursive walks must skip.
    /// A walk holds the set it began with, so only a change during a walk copies the set.
    walk_barriers: Arc<HashSet<PathBuf>>,
    /// inotify descriptor -> the paths in `watches` that use it, in the order they were added.
    /// Symlinks and hard links let several paths name one inode, and inotify returns the same
    /// descriptor for all of them.
    paths: HashMap<WatchDescriptor, Vec<PathBuf>>,
    /// The sources of the last rename, with the user watch that reports each of them.
    rename_events: Vec<(Option<PathBuf>, Event)>,
    /// Native events drained during registration, delivered after the watch reply.
    pending_events: Vec<inotify_sys::EventOwned>,
    follow_links: bool,
    event_kind_mask: EventKindMask,
}

struct Watch {
    watch_descriptor: WatchDescriptor,
    watch_mask: WatchMask,
    is_dir: bool,
    dereference: bool,
    metadata: WatchMetadata,
}

impl Watch {
    fn is_walk_barrier(&self) -> bool {
        self.metadata.is_user_watch && !self.dereference && !self.is_dir
    }
}

/// Watcher implementation based on inotify
#[derive(Debug)]
pub struct INotifyWatcher {
    channel: Sender<EventLoopMsg>,
    waker: Arc<mio::Waker>,
}

enum EventLoopMsg {
    AddWatch(WatchPath, WatchPathConfig, Sender<Result<()>>),
    RemoveWatch(PathBuf, Sender<Result<()>>),
    UpdatePaths(
        Vec<(PathOp, Result<PathBuf>)>,
        Sender<std::result::Result<(), UpdatePathsError>>,
    ),
    GetWatchedPaths(Sender<Vec<WatchedPath>>),
    Shutdown,
    Configure(Config, BoundSender<Result<bool>>),
}

#[inline]
fn watch_metadata(path: &Path, dereference: bool) -> std::io::Result<Metadata> {
    if dereference {
        metadata(path)
    } else {
        symlink_metadata(path)
    }
}

fn read_available_events<'a>(
    inotify: &mut Inotify,
    buffer: &'a mut [u8],
) -> std::io::Result<Option<inotify_sys::Events<'a>>> {
    match inotify.read_events(buffer) {
        Ok(events) => Ok(Some(events)),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

#[inline]
fn add_watch_by_event(
    path: &PathBuf,
    event: &inotify_sys::Event<&OsStr>,
    report_created: bool,
    watches: &HashMap<PathBuf, Watch>,
    add_watches: &mut Vec<(WatchPath, bool)>,
) {
    if event.mask.contains(EventMask::ISDIR)
        && let Some(parent_path) = path.parent()
        && let Some(watch) = watches.get(parent_path)
        && watch.metadata.is_recursive
    {
        let user_data = recursive_user_watch_ancestor(path, |ancestor| {
            watches.get(ancestor).map(|watch| &watch.metadata)
        })
        .and_then(|root| root.user_data);
        // Path spelling follows the immediate parent; user data follows the
        // recursive owner, which can be above a non-recursive user watch.
        add_watches.push((
            WatchPath::from_parts(
                path.to_owned(),
                reported_path(parent_path, &watch.metadata.reported_path, path),
                user_data,
            ),
            report_created,
        ));
    }
}

/// Returns the directories above `path` through the nearest recursive user watch, inclusive.
/// A nested recursive watch can follow links outside its own root independently of outer watches.
fn walked_ancestors(path: &Path, watches: &HashMap<PathBuf, Watch>) -> Vec<PathBuf> {
    let mut ancestors = Vec::new();
    for ancestor in path.ancestors().skip(1) {
        let Some(watch) = watches
            .get(ancestor)
            .filter(|watch| watch.metadata.is_recursive)
        else {
            break;
        };
        ancestors.push(ancestor.to_path_buf());
        if watch.metadata.is_user_watch && watch.metadata.user_is_recursive {
            break;
        }
    }
    ancestors
}

/// A path that an inotify event concerns.
struct EventTarget {
    /// The path that the event names, below the watched path or the watched path itself.
    path: PathBuf,
    /// `path` in the form of the user watch that covers it, or `None` when the event is not
    /// reported under `path`.
    event_path: Option<PathBuf>,
    /// The closest user watch that covers the watched path, needed only for rename pairing.
    user_watch: Option<PathBuf>,
    /// Whether the walk of a new directory at `path` reports the subdirectories that it finds.
    reports_subdirectories: bool,
    /// Whether the watched path requested the event. A rename that it did not request leaves
    /// the watches below it in place.
    requested: bool,
    /// The user data of the watch that reports the event under `path`.
    user_data: Option<u64>,
}

/// Returns the paths that an event concerns, in the order of `paths`.
///
/// Symlinks, hard links and bind mounts let several paths share a descriptor. The event is
/// reported once for each closest user watch of the paths, under the last of its paths. A renamed
/// directory keeps its descriptor, and its new path is added last. A bind mount below a user
/// watch can mount the directory of the user watch a second time. The event is then reported
/// under the path of the user watch, because only that path requests `IN_DELETE_SELF`.
/// Descendants found while walking a newly created directory are reported by one path per
/// recursive user watch, including recursive coverage inherited by non-recursive watches.
fn event_targets(
    paths: &HashMap<WatchDescriptor, Vec<PathBuf>>,
    watches: &HashMap<PathBuf, Watch>,
    event: &inotify_sys::Event<&OsStr>,
) -> Vec<EventTarget> {
    let watched_paths = paths.get(&event.wd).map_or(&[][..], Vec::as_slice);
    let is_rename = event
        .mask
        .intersects(EventMask::MOVED_FROM | EventMask::MOVED_TO);
    // Most descriptors have one path. Only renames need its owner when there are no aliases
    // to deduplicate, so ordinary events avoid ancestor lookups and grouping allocations.
    let user_watches: Vec<_> = if watched_paths.len() > 1 || is_rename {
        watched_paths
            .iter()
            .map(|watched_path| {
                // A non-recursive user watch only covers its own path.
                watched_path.ancestors().find(|ancestor| {
                    watches.get(*ancestor).is_some_and(|watch| {
                        watch.metadata.is_user_watch
                            && (ancestor == watched_path || watch.metadata.user_is_recursive)
                    })
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut reporters = HashMap::new();
    if watched_paths.len() > 1 {
        for (index, &user_watch) in user_watches.iter().enumerate() {
            let reporter = reporters.entry(user_watch).or_insert(index);
            if user_watch != Some(watched_paths[*reporter].as_path()) {
                *reporter = index;
            }
        }
    }
    let mut targets: Vec<_> = watched_paths
        .iter()
        .enumerate()
        .map(|(index, watched_path)| {
            let watch = &watches[watched_path];
            let user_watch = user_watches.get(index).copied().flatten();
            // Only user watch roots request DELETE_SELF and MOVE_SELF, and only recursive
            // paths request move events that the event kinds leave out. A descriptor keeps
            // the events of every path that has used it, so check this path's own mask.
            // The event kinds filter a CREATE that only another path requested.
            let requested = EventMask::from_bits_truncate(watch.watch_mask.bits()).contains(
                event.mask
                    & (EventMask::DELETE_SELF
                        | EventMask::MOVE_SELF
                        | EventMask::MOVED_FROM
                        | EventMask::MOVED_TO),
            );
            let reported =
                requested && (watched_paths.len() == 1 || reporters[&user_watch] == index);
            let path = match event.name {
                Some(name) => watched_path.join(name),
                None => watched_path.clone(),
            };
            let event_path =
                reported.then(|| reported_path(watched_path, &watch.metadata.reported_path, &path));
            EventTarget {
                path,
                event_path,
                user_watch: if is_rename {
                    user_watch.map(Path::to_path_buf)
                } else {
                    None
                },
                reports_subdirectories: false,
                requested,
                user_data: watch.metadata.user_data,
            }
        })
        .collect();
    if event.mask.contains(EventMask::CREATE | EventMask::ISDIR) {
        if let [target] = targets.as_mut_slice() {
            target.reports_subdirectories = true;
        } else {
            // Several non-recursive watches can inherit coverage from the same recursive root.
            // Choose one reporter per recursive root for the descendants found by the walks,
            // preferring the path that already reports native events for that root.
            let mut subdirectory_reporters = HashMap::new();
            for (index, (watched_path, target)) in watched_paths.iter().zip(&targets).enumerate() {
                if target.event_path.is_none() {
                    continue;
                }
                if let Some(root) = watched_path.ancestors().find(|ancestor| {
                    watches.get(*ancestor).is_some_and(|watch| {
                        watch.metadata.is_user_watch && watch.metadata.user_is_recursive
                    })
                }) {
                    subdirectory_reporters
                        .insert(root, reporters.get(&Some(root)).copied().unwrap_or(index));
                }
            }
            for index in subdirectory_reporters.into_values() {
                targets[index].reports_subdirectories = true;
            }
        }
    }
    targets
}

/// `Listings` maps each directory that the walks of a batch read to the names of the entries
/// that the walks visit in it. A directory is identified by its device, its inode and its change
/// time. A directory that is deleted during a batch can pass its inode number to a new
/// directory, and the two directories have different change times.
type Listings = HashMap<(u64, u64, i64, i64), Vec<OsString>>;

/// Queue `path` for removal, if it is watched and `descriptor` still matches its watch.
#[inline]
fn queue_watch_removal(
    path: &Path,
    descriptor: Option<&WatchDescriptor>,
    watches: &HashMap<PathBuf, Watch>,
    remove_watches: &mut BTreeMap<PathBuf, WatchRemoval>,
    removal: WatchRemoval,
) {
    let watched = watches
        .get(path)
        .is_some_and(|watch| descriptor.is_none_or(|wd| &watch.watch_descriptor == wd));
    if watched {
        let pending = remove_watches.entry(path.to_owned()).or_insert(removal);
        *pending = (*pending).max(removal);
    }
}

/// Variant order is load-bearing: coalescing keeps the greater of two pending removals.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum WatchRemoval {
    /// The watch may still be installed, so remove it from inotify as well as local state.
    WithOsCall,
    /// The kernel removed the event's root descriptor, but descendant descriptors may still be
    /// installed if their filesystem objects survived, for example after being moved elsewhere.
    DescriptorAlreadyRemoved,
}

#[inline]
fn unmount_event(path: PathBuf) -> Event {
    Event::new(EventKind::Remove(RemoveKind::Other))
        .add_path(path)
        .set_info("unmount")
}

impl EventLoop {
    pub fn new(
        inotify: Inotify,
        event_handler: Box<dyn EventHandler>,
        config: &Config,
    ) -> Result<Self> {
        let (event_loop_tx, event_loop_rx) = unbounded::<EventLoopMsg>();
        let poll = mio::Poll::new()?;

        let event_loop_waker = Arc::new(mio::Waker::new(poll.registry(), MESSAGE)?);

        let inotify_fd = inotify.as_raw_fd();
        let mut evented_inotify = mio::unix::SourceFd(&inotify_fd);
        poll.registry()
            .register(&mut evented_inotify, INOTIFY, mio::Interest::READABLE)?;

        let event_loop = EventLoop {
            running: true,
            poll,
            event_loop_waker,
            event_loop_tx,
            event_loop_rx,
            inotify: Some(inotify),
            event_handler,
            watches: HashMap::new(),
            watch_paths: BTreeSet::new(),
            walk_barriers: Arc::default(),
            paths: HashMap::new(),
            rename_events: Vec::new(),
            pending_events: Vec::new(),
            follow_links: config.follow_symlinks(),
            event_kind_mask: config.event_kinds(),
        };
        Ok(event_loop)
    }

    // Run the event loop.
    pub fn run(self) -> Result<()> {
        thread::Builder::new()
            .name("notify-rs inotify loop".to_string())
            .spawn(|| self.event_loop_thread())?;
        Ok(())
    }

    fn event_loop_thread(mut self) {
        let mut events = mio::Events::with_capacity(16);
        loop {
            // A registration may have emptied the kernel queue. Process its buffered events
            // before polling, even if there is no longer a readable notification.
            while !self.pending_events.is_empty() {
                self.handle_inotify();
            }
            // Wait for something to happen.
            match self.poll.poll(&mut events, None) {
                Err(ref e) if matches!(e.kind(), std::io::ErrorKind::Interrupted) => {
                    // System call was interrupted, we will retry
                    // TODO: Not covered by tests (to reproduce likely need to setup signal handlers)
                }
                Err(e) => panic!("poll failed: {e}"),
                Ok(()) => {}
            }

            // Process whatever happened.
            for event in &events {
                self.handle_event(event);
            }

            // Stop, if we're done.
            if !self.running {
                break;
            }
        }
    }

    // Handle a single event.
    fn handle_event(&mut self, event: &mio::event::Event) {
        match event.token() {
            MESSAGE => {
                // The channel is readable - handle messages.
                self.handle_messages()
            }
            INOTIFY => {
                // inotify has something to tell us.
                self.handle_inotify()
            }
            _ => unreachable!(),
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.event_loop_rx.try_recv() {
            match msg {
                EventLoopMsg::AddWatch(path, config, tx) => {
                    // Handle the queued events first. A parent reports a removed entry by its
                    // name alone, so a removal still in the queue would end the watch that this
                    // request adds for a new entry at the same path.
                    self.handle_inotify();
                    let _ = tx.send(self.add_watch(path, config, true, /*report_created*/ false));
                }
                EventLoopMsg::RemoveWatch(path, tx) => {
                    let _ = tx.send(self.unwatch(path));
                }
                EventLoopMsg::UpdatePaths(ops, tx) => {
                    // Buffer events so a bounded handler cannot block the batch reply.
                    let (events_tx, events_rx) = unbounded();
                    let event_handler =
                        std::mem::replace(&mut self.event_handler, Box::new(events_tx));
                    // Handle the queued events before the batch, as for a single watch.
                    self.handle_inotify();
                    let mut ops = ops.into_iter();
                    let mut result = Ok(());
                    let mut applied = 0;
                    while let Some((op, path)) = ops.next() {
                        let operation = path.and_then(|absolute| match &op {
                            PathOp::Watch(requested, config) => self.add_watch(
                                WatchPath::from_parts(
                                    absolute,
                                    requested.clone(),
                                    config.user_data(),
                                ),
                                config.clone(),
                                /*watch_self*/ true,
                                /*report_created*/ false,
                            ),
                            PathOp::Unwatch(_) => self.unwatch(absolute),
                        });
                        if let Err(source) = operation {
                            result = Err(UpdatePathsError {
                                source,
                                origin: Some(op),
                                remaining: ops.map(|(op, _)| op).collect(),
                            });
                            break;
                        }
                        applied += 1;
                        // Drain events during large batches instead of overflowing the kernel queue.
                        if applied % 1024 == 0 {
                            self.handle_inotify();
                        }
                    }
                    self.handle_inotify();
                    self.event_handler = event_handler;
                    let _ = tx.send(result);
                    for event in events_rx.try_iter() {
                        self.event_handler.handle_event(event);
                    }
                }
                EventLoopMsg::GetWatchedPaths(tx) => {
                    let _ = tx.send(
                        self.watches
                            .iter()
                            .filter(|(_path, watch)| watch.metadata.is_user_watch)
                            .map(|(_path, watch)| {
                                WatchedPath::new(
                                    watch.metadata.reported_path.clone(),
                                    if watch.metadata.user_is_recursive {
                                        RecursiveMode::Recursive
                                    } else {
                                        RecursiveMode::NonRecursive
                                    },
                                )
                            })
                            .collect(),
                    );
                }
                EventLoopMsg::Shutdown => {
                    let _ = self.remove_all_watches();
                    if let Some(inotify) = self.inotify.take() {
                        let _ = inotify.close();
                    }
                    self.running = false;
                    break;
                }
                EventLoopMsg::Configure(config, tx) => {
                    self.configure_raw_mode(config, tx);
                }
            }
        }
    }

    fn configure_raw_mode(&mut self, _config: Config, tx: BoundSender<Result<bool>>) {
        tx.send(Ok(false))
            .expect("configuration channel disconnected");
    }

    fn handle_inotify(&mut self) {
        let mut add_watches = Vec::new();
        let mut remove_watches = BTreeMap::new();
        let mut moved_paths = HashSet::new();
        let mut pending_events = std::mem::take(&mut self.pending_events);

        if let Some(ref mut inotify) = self.inotify {
            let mut buffer = [0; 1024];
            // Read all buffers available.
            loop {
                match read_available_events(inotify, &mut buffer) {
                    Ok(events) => {
                        let buffered_events = std::mem::take(&mut pending_events);
                        let buffered_events =
                            buffered_events.iter().map(|event| inotify_sys::Event {
                                wd: event.wd.clone(),
                                mask: event.mask,
                                cookie: event.cookie,
                                name: event.name.as_deref(),
                            });
                        let mut num_events = 0;
                        for event in buffered_events.chain(events.into_iter().flatten()) {
                            log::trace!("inotify event: {event:?}");

                            num_events += 1;
                            if event.mask.contains(EventMask::Q_OVERFLOW) {
                                let ev = Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan));
                                self.event_handler.handle_event(ev);
                            }

                            if event.mask.contains(EventMask::IGNORED) {
                                // The kernel sends IGNORED whenever it removes a descriptor,
                                // regardless of the configured mask. Every path that uses the
                                // descriptor lost its watch.
                                let removed =
                                    self.paths.get(&event.wd).cloned().unwrap_or_default();
                                for path in removed {
                                    queue_watch_removal(
                                        &path,
                                        None,
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::DescriptorAlreadyRemoved,
                                    );
                                }
                                continue;
                            }

                            let targets = event_targets(&self.paths, &self.watches, &event);
                            if targets.is_empty() {
                                log::debug!("inotify event with unknown descriptor: {event:?}");
                                continue;
                            }
                            let mut evs = Vec::new();
                            if event.mask.contains(EventMask::MOVED_FROM) {
                                self.rename_events.clear();
                            }
                            // A rename reports its source and its destination once for each user
                            // watch. A source and a destination that the same user watch reports
                            // form a pair. The other sources and destinations pair up in order.
                            let mut rename_sources = if event.mask.contains(EventMask::MOVED_TO)
                                && self.rename_events.first().and_then(|(_, e)| e.tracker())
                                    == Some(event.cookie as usize)
                            {
                                std::mem::take(&mut self.rename_events)
                            } else {
                                Vec::new()
                            };
                            // Without rename sources there are no pairs to form, so skip
                            // collecting destination watches.
                            let destination_watches: HashSet<_> = targets
                                .iter()
                                .filter(|target| {
                                    !rename_sources.is_empty() && target.event_path.is_some()
                                })
                                .map(|target| &target.user_watch)
                                .collect();

                            for target in &targets {
                                let EventTarget {
                                    path,
                                    event_path,
                                    user_watch,
                                    reports_subdirectories,
                                    requested,
                                    user_data,
                                } = target;
                                if event.mask.contains(EventMask::MOVED_FROM) && *requested {
                                    queue_watch_removal(
                                        path,
                                        None,
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::WithOsCall,
                                    );
                                    if self.watches.contains_key(path) {
                                        moved_paths.insert(path.clone());
                                    }

                                    if let Some(event_path) = event_path {
                                        let event = Event::new(EventKind::Modify(
                                            ModifyKind::Name(RenameMode::From),
                                        ))
                                        .add_path(event_path.clone())
                                        .set_tracker(event.cookie as usize);

                                        self.rename_events
                                            .push((user_watch.clone(), event.clone()));

                                        evs.push(event);
                                    }
                                } else if event.mask.contains(EventMask::MOVED_TO) && *requested {
                                    // A rename replaces the entry at its destination. When that
                                    // entry is a symlink to a directory, its path would otherwise
                                    // keep the watch of the old target.
                                    queue_watch_removal(
                                        path,
                                        None,
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::WithOsCall,
                                    );
                                    if let Some(event_path) = event_path {
                                        evs.push(
                                            Event::new(EventKind::Modify(ModifyKind::Name(
                                                RenameMode::To,
                                            )))
                                            .set_tracker(event.cookie as usize)
                                            .add_path(event_path.clone()),
                                        );

                                        let source = rename_sources
                                            .iter()
                                            .position(|(watch, _)| watch == user_watch)
                                            .or_else(|| {
                                                rename_sources.iter().position(|(watch, _)| {
                                                    !destination_watches.contains(&watch)
                                                })
                                            });
                                        if let Some(source) = source {
                                            let (_, rename_event) = rename_sources.remove(source);
                                            evs.push(
                                                Event::new(EventKind::Modify(ModifyKind::Name(
                                                    RenameMode::Both,
                                                )))
                                                .set_tracker(event.cookie as usize)
                                                .add_some_path(rename_event.paths.first().cloned())
                                                .add_path(event_path.clone()),
                                            );
                                        }
                                        add_watch_by_event(
                                            path,
                                            &event,
                                            false,
                                            &self.watches,
                                            &mut add_watches,
                                        );
                                    }
                                }
                                if event.mask.contains(EventMask::MOVE_SELF)
                                    && let Some(event_path) = event_path
                                {
                                    evs.push(
                                        Event::new(EventKind::Modify(ModifyKind::Name(
                                            RenameMode::From,
                                        )))
                                        .add_path(event_path.clone()),
                                    );
                                    // TODO stat the path and get to new path
                                    // - emit To and Both events
                                    // - change prefix for further events
                                }
                                if event.mask.contains(EventMask::CREATE)
                                    && let Some(event_path) = event_path
                                {
                                    evs.push(
                                        Event::new(EventKind::Create(
                                            if event.mask.contains(EventMask::ISDIR) {
                                                CreateKind::Folder
                                            } else {
                                                CreateKind::File
                                            },
                                        ))
                                        .add_path(event_path.clone()),
                                    );
                                    add_watch_by_event(
                                        path,
                                        &event,
                                        *reports_subdirectories,
                                        &self.watches,
                                        &mut add_watches,
                                    );
                                }
                                if event.mask.contains(EventMask::DELETE) {
                                    if let Some(event_path) = event_path {
                                        evs.push(
                                            Event::new(EventKind::Remove(
                                                if event.mask.contains(EventMask::ISDIR) {
                                                    RemoveKind::Folder
                                                } else {
                                                    RemoveKind::File
                                                },
                                            ))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    queue_watch_removal(
                                        path,
                                        None,
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::WithOsCall,
                                    );
                                }
                                if event.mask.contains(EventMask::DELETE_SELF) {
                                    if let Some(event_path) = event_path {
                                        let remove_kind = match self.watches.get(path) {
                                            Some(watch) if watch.is_dir => RemoveKind::Folder,
                                            Some(_) => RemoveKind::File,
                                            None => RemoveKind::Other,
                                        };
                                        evs.push(
                                            Event::new(EventKind::Remove(remove_kind))
                                                .add_path(event_path.clone()),
                                        );
                                    }
                                    // Deleting a watched inode removes its watch in the kernel
                                    // and queues IGNORED, so calling inotify_rm_watch would
                                    // return EINVAL.
                                    queue_watch_removal(
                                        path,
                                        Some(&event.wd),
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::DescriptorAlreadyRemoved,
                                    );
                                }
                                if event.mask.contains(EventMask::UNMOUNT) {
                                    if let Some(event_path) = event_path {
                                        evs.push(unmount_event(event_path.clone()));
                                    }
                                    // The kernel has already removed this watch descriptor and
                                    // will emit IGNORED; clean up internal state without
                                    // inotify_rm_watch.
                                    // ref. https://www.man7.org/linux/man-pages/man7/inotify.7.html
                                    queue_watch_removal(
                                        path,
                                        Some(&event.wd),
                                        &self.watches,
                                        &mut remove_watches,
                                        WatchRemoval::DescriptorAlreadyRemoved,
                                    );
                                }
                                if let Some(event_path) = event_path {
                                    if event.mask.contains(EventMask::MODIFY) {
                                        evs.push(
                                            Event::new(EventKind::Modify(ModifyKind::Data(
                                                DataChange::Any,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::CLOSE_WRITE) {
                                        evs.push(
                                            Event::new(EventKind::Access(AccessKind::Close(
                                                AccessMode::Write,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::CLOSE_NOWRITE) {
                                        evs.push(
                                            Event::new(EventKind::Access(AccessKind::Close(
                                                AccessMode::Read,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::ATTRIB) {
                                        evs.push(
                                            Event::new(EventKind::Modify(ModifyKind::Metadata(
                                                MetadataKind::Any,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                    if event.mask.contains(EventMask::OPEN) {
                                        evs.push(
                                            Event::new(EventKind::Access(AccessKind::Open(
                                                AccessMode::Any,
                                            )))
                                            .add_path(event_path.clone()),
                                        );
                                    }
                                }
                                // Always drain this target's events, even without a reported path,
                                // so they use its user data. Reuse the buffer for the next target.
                                for mut ev in evs.drain(..) {
                                    if self.event_kind_mask.matches(&ev.kind) {
                                        if let Some(user_data) = *user_data {
                                            ev = ev.set_user_data(user_data);
                                        }
                                        self.event_handler.handle_event(Ok(ev));
                                    }
                                }
                            }
                        }

                        // All events read. Break out.
                        if num_events == 0 {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        self.event_handler.handle_event(Err(Error::io(e)));
                        break;
                    }
                }
            }
        }

        // Moving a directory can leave dangling aliases of any of its descendants. Check all
        // shared descriptors with a path in a moved subtree. Unshared paths in those subtrees
        // are already covered by the recursive removals below.
        // Find descriptors through the affected subtrees, then check their aliases even when
        // those aliases lie outside the moved subtrees. Check each shared descriptor once.
        let mut checked_descriptors = HashSet::new();
        for moved in &moved_paths {
            for path in subtree(&self.watch_paths, moved) {
                let descriptor = &self.watches[path].watch_descriptor;
                let paths = &self.paths[descriptor];
                if paths.len() == 1 || !checked_descriptors.insert(descriptor) {
                    continue;
                }
                for path in paths {
                    let watch = &self.watches[path];
                    if !watch.metadata.is_user_watch
                        && watch_metadata(path, watch.dereference).is_err()
                    {
                        remove_watches
                            .entry(path.clone())
                            .or_insert(WatchRemoval::WithOsCall);
                    }
                }
            }
        }

        // An ancestor sorts before its descendants, so reverse order removes descendants first:
        // recursive ancestor cleanup then neither repeats syscalls for kernel-removed watches nor
        // drops the mapping for a live, moved-out descendant.
        for (path, removal) in remove_watches.into_iter().rev() {
            if !self.watches.contains_key(&path) {
                continue;
            }

            let result = match removal {
                WatchRemoval::WithOsCall => self.remove_watch(path, true),
                WatchRemoval::DescriptorAlreadyRemoved => {
                    self.remove_watch_without_root_os_call(path, true)
                }
            };
            if let Err(err) = result {
                log::warn!("Unable to remove the path from the watches: {err:?}");
            }
        }

        let mut listings = Listings::new();
        for (path, report_created) in add_watches {
            if let Err(err) = self.add_discovered_dir(path, &mut listings, report_created) {
                match WalkFailure::of(&err.kind) {
                    WalkFailure::Skip => {}
                    WalkFailure::Report => self.event_handler.handle_event(Err(err)),
                    WalkFailure::Abort => {
                        self.event_handler.handle_event(Err(err));
                        break;
                    }
                }
            }
        }
    }

    /// Keep recursive registration from overflowing the kernel queue with its own access
    /// events. Buffer native events without calling a possibly bounded user handler or
    /// changing the watches while their directory walk is in progress.
    fn buffer_inotify_events(&mut self) -> Result<()> {
        if let Some(inotify) = self.inotify.as_mut() {
            let mut buffer = [0; 4096];
            loop {
                match read_available_events(inotify, &mut buffer) {
                    Ok(Some(events)) => {
                        self.pending_events
                            .extend(events.map(|event| event.to_owned()));
                    }
                    Ok(None) => break,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(Error::io(err)),
                }
            }
        }
        Ok(())
    }

    fn add_watch(
        &mut self,
        path: WatchPath,
        config: WatchPathConfig,
        watch_self: bool,
        report_created: bool,
    ) -> Result<()> {
        let is_recursive = config.recursive_mode().is_recursive();
        let user_data = WatchMetadata::user_data_for(
            &path,
            watch_self,
            self.watches
                .get(&path.absolute)
                .map(|watch| &watch.metadata),
        );
        // a recursive watch has to resolve the path before it can walk it
        let dereference = config.dereference_symlinks() || is_recursive;
        // add_single_watch validates new paths after registration; no preliminary stat is needed.
        if !is_recursive && !self.watches.contains_key(&path.absolute) {
            return self.add_single_watch(
                path,
                /*is_recursive*/ false,
                dereference,
                /*watch_self*/ true,
            );
        }
        let path_is_dir = watch_metadata(&path.absolute, dereference)
            .map_err(|err| Error::io_watch(err).set_user_data_opt(user_data))?
            .is_dir();
        let requested_is_recursive = is_recursive && path_is_dir;
        if watch_self {
            if let Some(watch) = self
                .watches
                .get(&path.absolute)
                .filter(|watch| watch.metadata.is_user_watch)
            {
                if watch.metadata.user_is_recursive == requested_is_recursive
                    && watch.metadata.reported_path == path.requested
                    && watch.dereference == dereference
                {
                    // The same request again keeps the watches it finds in place. Adding the root
                    // again returns its descriptor, unless the path now names another inode, as
                    // it does after a log rotation. The walk below then adds the directories
                    // that an earlier walk could not watch.
                    let descriptor = watch.watch_descriptor.clone();
                    let user_data_changed = watch.metadata.user_data != path.user_data;
                    self.add_single_watch(path.clone(), requested_is_recursive, dereference, true)?;
                    if !requested_is_recursive {
                        return Ok(());
                    }
                    if self.watches[&path.absolute].watch_descriptor != descriptor {
                        // The watches below the root still observe the tree of the old inode.
                        self.remove_watch(path.absolute.clone(), false)?;
                    } else if user_data_changed {
                        let preserved_roots = preserved_watch_roots(
                            &path.absolute,
                            false,
                            self.watches
                                .iter()
                                .map(|(path, watch)| (path, &watch.metadata)),
                        );
                        update_watch_user_data(
                            &path.absolute,
                            requested_is_recursive,
                            path.user_data,
                            &preserved_roots,
                            self.watches
                                .iter_mut()
                                .map(|(path, watch)| (path, &mut watch.metadata)),
                        );
                    }
                } else {
                    // Rewatching an explicit user watch replaces its requested mode and reported
                    // path instead of merging with the previous metadata. If the current entry
                    // also carries recursive coverage from an ancestor, remember that ancestor
                    // before removal so we can rebuild that inherited coverage below.
                    let inherited_recursive_root =
                        if !requested_is_recursive && path_is_dir && watch.metadata.is_recursive {
                            recursive_user_watch_ancestor(&path.absolute, |ancestor| {
                                self.watches.get(ancestor).map(|watch| &watch.metadata)
                            })
                        } else {
                            None
                        };
                    let replaced_path = path.absolute.clone();
                    self.remove_watch(replaced_path.clone(), false)?;

                    if let Some(root) = inherited_recursive_root {
                        // Removing a directory watch removes its recursively inherited children
                        // too. Re-add them as non-user watches so the ancestor recursive watch
                        // still covers this subtree after the user watch is replaced.
                        self.add_inherited_watches(replaced_path, root)?;
                    }
                }
            } else if self.watches.get(&path.absolute).is_some_and(|watch| {
                !dereference && !path_is_dir && watch.is_dir && watch.metadata.is_recursive
            }) {
                // A recursive walk already followed this link. Remove its inherited subtree before
                // replacing the root with an explicit watch on the link itself.
                self.remove_watch(path.absolute.clone(), false)?;
            }
        }

        // If the watch is not recursive, or if we determine (by stat'ing the path to get its
        // metadata) that the watched path is not a directory, add a single path watch.
        if !requested_is_recursive {
            return self.add_single_watch(path, false, dereference, true);
        }

        let barriers = self.walk_barriers.clone();
        let entries = walk_dirs(
            path.absolute.clone(),
            path.clone(),
            self.follow_links,
            &barriers,
            Vec::new(),
            None,
        );

        self.add_watches_for_paths(
            path,
            entries,
            is_recursive,
            dereference,
            watch_self,
            report_created,
        )
    }

    /// Watches the directories at and below `path` for `root`, the recursive user watch above it.
    fn add_inherited_watches(&mut self, path: PathBuf, root: WatchPath) -> Result<()> {
        let barriers = self.walk_barriers.clone();
        let entries = walk_dirs(
            path.clone(),
            root.clone(),
            self.follow_links,
            &barriers,
            walked_ancestors(&path, &self.watches),
            None,
        );
        self.add_watches_for_paths(
            root, entries, true, true, false, /*report_created*/ false,
        )
    }

    /// Walks a directory that appeared below a recursive watch.
    fn add_discovered_dir(
        &mut self,
        path: WatchPath,
        listings: &mut Listings,
        report_created: bool,
    ) -> Result<()> {
        let barriers = self.walk_barriers.clone();
        // The walk starts below the recursive watch that covers `path`. A link back to a directory
        // above `path` is a loop, as it is in a walk of the whole watch.
        let entries = walk_dirs(
            path.absolute.clone(),
            path.clone(),
            self.follow_links,
            &barriers,
            walked_ancestors(&path.absolute, &self.watches),
            Some(listings),
        );
        self.add_watches_for_paths(path, entries, true, true, false, report_created)
    }

    fn add_watches_for_paths<I>(
        &mut self,
        root: WatchPath,
        paths: I,
        is_recursive: bool,
        dereference: bool,
        mut watch_self: bool,
        report_created: bool,
    ) -> Result<()>
    where
        I: IntoIterator<Item = crate::StdResult<WatchPath, (PathBuf, Error)>>,
    {
        let mut last_failed = None;
        let mut roots = WalkRoots::new(root);

        // For a CREATE-triggered walk, the first entry is the root whose event was already delivered.
        // Only directories are recovered: files created before their parent's watch remain unreported.
        // A child created after its parent was watched can also have a queued native CREATE, so
        // synthesized events may duplicate native ones.
        for (index, path) in paths.into_iter().enumerate() {
            let mut created_path = None;
            let path = match path {
                Ok(path) => {
                    let existing = self
                        .watches
                        .get(&path.absolute)
                        .map(|watch| &watch.metadata);
                    let report_entry = report_created && index > 0 && existing.is_none();
                    let path = roots.entry(path.absolute, existing);
                    created_path = report_entry.then(|| (path.requested.clone(), path.user_data));
                    Ok(path)
                }
                Err((absolute, err)) => {
                    let existing = self.watches.get(&absolute).map(|watch| &watch.metadata);
                    let path = roots.entry(absolute, existing);
                    let user_data = WatchMetadata::user_data_for(&path, watch_self, existing);
                    Err(err.set_user_data_opt(user_data))
                }
            };
            // entries below the root were reached by following links, so they observe what they
            // resolved to
            let entry_dereference = if watch_self { dereference } else { true };
            // A path the walk could not reach fails the same way one it could not watch does.
            match path.and_then(|path| {
                self.add_single_watch(path, is_recursive, entry_dereference, watch_self)
            }) {
                Ok(()) => {
                    last_failed = None;
                    if let Some((path, user_data)) = created_path {
                        let mut event =
                            Event::new(EventKind::Create(CreateKind::Folder)).add_path(path);
                        if let Some(user_data) = user_data {
                            event = event.set_user_data(user_data);
                        }
                        if self.event_kind_mask.matches(&event.kind) {
                            self.event_handler.handle_event(Ok(event));
                        }
                    }
                }
                // The requested path itself failing is the caller's problem.
                Err(err) if watch_self => return Err(err),
                // A directory that cannot be read cannot be watched either, and the walk reports
                // it right after the directory itself. Report the pair once. Errors that name no
                // path are never the same failure twice, so they stay out of this.
                Err(err) if last_failed.is_some() && last_failed.as_ref() == err.paths.first() => {}
                Err(err) => {
                    last_failed = err.paths.first().cloned();
                    match WalkFailure::of(&err.kind) {
                        WalkFailure::Skip => {}
                        WalkFailure::Report => self.event_handler.handle_event(Err(err)),
                        WalkFailure::Abort => return Err(err),
                    }
                }
            }
            watch_self = false;
            if (index + 1) % 1024 == 0 {
                self.buffer_inotify_events()?;
            }
        }

        Ok(())
    }

    fn add_single_watch(
        &mut self,
        path: WatchPath,
        is_recursive: bool,
        requested_dereference: bool,
        watch_self: bool,
    ) -> Result<()> {
        // Build watch mask from configured event kinds for kernel-level filtering
        let mut watchmask = event_kind_mask_to_watch_mask(self.event_kind_mask, is_recursive);

        if watch_self {
            watchmask.insert(WatchMask::DELETE_SELF);
            watchmask.insert(WatchMask::MOVE_SELF);
        }

        let existing_watch = self.watches.get(&path.absolute);
        let user_data = WatchMetadata::user_data_for(
            &path,
            watch_self,
            existing_watch.map(|watch| &watch.metadata),
        );
        // an explicit watch decides for its own path, a walk must not overrule it #255
        let dereference = if watch_self {
            requested_dereference
        } else {
            existing_watch
                .filter(|watch| watch.metadata.is_user_watch)
                .map_or(requested_dereference, |watch| watch.dereference)
        };
        let previous_descriptor = existing_watch.map(|watch| watch.watch_descriptor.clone());

        if let Some(watch) = existing_watch {
            watchmask.insert(watch.watch_mask);
        }
        // Another path can watch the same inode, for example a walk that followed a symlink,
        // and inotify then returns the descriptor of that watch. Without `IN_MASK_ADD`, the new
        // mask replaces the mask of the other path. The other path then stops receiving the
        // events that only it requested.
        let mut add_mask = watchmask | WatchMask::MASK_ADD;
        if !dereference {
            add_mask.insert(WatchMask::DONT_FOLLOW);
        }

        if let Some(ref mut inotify) = self.inotify {
            log::trace!("adding inotify watch: {}", path.absolute.display());

            let (watch_result, directory_verified) = if !is_recursive && existing_watch.is_none() {
                // ONLYDIR classifies the watched inode without a second pathname lookup.
                match inotify
                    .watches()
                    .add(&path.absolute, add_mask | WatchMask::ONLYDIR)
                {
                    Ok(watch) => (Ok(watch), true),
                    Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => {
                        (inotify.watches().add(&path.absolute, add_mask), false)
                    }
                    Err(error) => (Err(error), false),
                }
            } else {
                (inotify.watches().add(&path.absolute, add_mask), false)
            };

            match watch_result {
                Err(e) => {
                    Err(if e.raw_os_error() == Some(libc::ENOSPC) {
                        // do not report inotify limits as "no more space" on linux #266
                        Error::new(ErrorKind::MaxFilesWatch)
                    } else if e.kind() == std::io::ErrorKind::NotFound {
                        Error::new(ErrorKind::PathNotFound)
                    } else {
                        Error::io(e)
                    }
                    .add_path(path.requested)
                    .set_user_data_opt(user_data))
                }
                Ok(w) => {
                    debug_assert!(!watchmask.intersects(RESOLUTION_FLAGS));
                    let is_dir = if directory_verified {
                        true
                    } else {
                        match watch_metadata(&path.absolute, dereference) {
                            Ok(metadata) => metadata.is_dir(),
                            Err(e) => {
                                // Avoid leaking an inotify watch if we can't stat after adding it.
                                // This can happen due to racy deletions.
                                let _ = inotify.watches().remove(w.clone());
                                return Err(Error::io_watch(e)
                                    .add_path(path.requested)
                                    .set_user_data_opt(user_data));
                            }
                        }
                    };
                    let metadata = WatchMetadata::new(
                        &path,
                        is_recursive,
                        watch_self,
                        existing_watch.map(|watch| &watch.metadata),
                    );

                    self.insert_watch(
                        path.absolute,
                        Watch {
                            watch_descriptor: w.clone(),
                            watch_mask: watchmask,
                            is_dir,
                            dereference,
                            metadata,
                        },
                    );
                    // re-resolving a path can land on a different inode, so release the old
                    // descriptor or it keeps reporting under this path. A walk that followed the
                    // link can still use the old descriptor #255.
                    if let Some(previous) = previous_descriptor.filter(|previous| *previous != w) {
                        self.release_descriptors([previous]);
                    }
                    Ok(())
                }
            }
        } else {
            Ok(())
        }
    }

    /// Removes the user watch of `path`.
    ///
    /// A recursive watch above `path` covers it again, as it did before the user watched `path`.
    fn unwatch(&mut self, path: PathBuf) -> Result<()> {
        let Some(watch) = self
            .watches
            .get(&path)
            .filter(|watch| watch.metadata.is_user_watch)
        else {
            // A watch that a recursive walk added is part of the recursive watch above it.
            return Err(Error::watch_not_found().add_path(path));
        };
        let is_walked = watch.metadata.is_recursive;
        // The walk of a recursive watch enters a directory, and a link to a directory only when
        // the watcher follows links. Anything else has no watch of its own in a recursive watch.
        let is_entered = if watch.is_dir {
            self.follow_links
                || !watch.dereference
                || !symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink())
        } else {
            // A watch that resolved its path found no directory there.
            !watch.dereference
                && self.follow_links
                && metadata(&path).is_ok_and(|metadata| metadata.is_dir())
        };
        // A recursive watch covers `path` when it watches the parent, as it does for a new entry.
        let root = path
            .parent()
            .filter(|_| is_entered)
            .and_then(|parent| self.watches.get(parent))
            .filter(|parent| parent.metadata.is_recursive)
            .and_then(|_| {
                recursive_user_watch_ancestor(&path, |ancestor| {
                    self.watches.get(ancestor).map(|watch| &watch.metadata)
                })
            });
        let Some(root) = root else {
            return self.remove_watch(path, false);
        };
        if !is_walked {
            // Nothing at `path` belongs to the recursive watch yet, so its walk continues here.
            self.remove_watch(path.clone(), false)?;
            if let Err(err) = self.add_inherited_watches(path, root) {
                // The user watch is gone. The error concerns the recursive watch above it.
                self.event_handler.handle_event(Err(err));
            }
            return Ok(());
        }

        let (owned, _) = watch_removal_paths(
            false,
            subtree(&self.watch_paths, &path)
                .filter(|below| **below != path)
                .map(|below| (below, &self.watches[below].metadata)),
        );
        // The walk of `path` followed the links to the directories above it. To the walk of the
        // recursive watch, which passes through those directories, such a link is a loop. A link
        // shares the descriptor of the directory that it leads to.
        let above: HashSet<_> = walked_ancestors(&path, &self.watches)
            .iter()
            .map(|dir| &self.watches[dir].watch_descriptor)
            .collect();
        let loops: Vec<_> = owned
            .iter()
            .chain([&path])
            .filter(|link| {
                above.contains(&self.watches[*link].watch_descriptor)
                    && symlink_metadata(link).is_ok_and(|metadata| metadata.is_symlink())
            })
            .cloned()
            .collect();
        for link in loops {
            if self.watches.contains_key(&link) {
                self.remove_watch(link, false)?;
            }
        }
        // The remaining descriptors stay, because adding them again can fail, and only what they
        // report changes.
        for owned in owned.into_iter().chain([path]) {
            if let Some(watch) = self.watches.get_mut(&owned) {
                // Only the path of a user watch reports its own removal and rename.
                watch
                    .watch_mask
                    .remove(WatchMask::DELETE_SELF | WatchMask::MOVE_SELF);
                watch.metadata.inherit(&root, owned);
            }
        }
        Ok(())
    }

    fn remove_watch(&mut self, path: PathBuf, remove_recursive: bool) -> Result<()> {
        let watch = self
            .remove_watch_entries([path.clone()])
            .pop()
            .ok_or_else(|| Error::watch_not_found().add_path(path.clone()))?;
        log::trace!("removing inotify watch for {path:?}, remove_recursive: {remove_recursive:?}");

        let mut removed_descriptors = vec![watch.watch_descriptor];
        if watch.metadata.is_recursive || remove_recursive {
            let (remove_list, reset_list) = watch_removal_paths(
                remove_recursive,
                subtree(&self.watch_paths, &path).map(|path| (path, &self.watches[path].metadata)),
            );
            removed_descriptors.extend(
                self.remove_watch_entries(remove_list)
                    .into_iter()
                    .map(|watch| watch.watch_descriptor),
            );
            for path in reset_list {
                if let Some(watch) = self.watches.get_mut(&path) {
                    watch.metadata.is_recursive = watch.metadata.user_is_recursive;
                }
            }
        }

        self.release_descriptors(removed_descriptors);
        Ok(())
    }

    /// Removes the descriptors that no path in `watches` uses any more.
    fn release_descriptors<I>(&mut self, descriptors: I)
    where
        I: IntoIterator<Item = WatchDescriptor>,
    {
        let descriptors: HashSet<_> = descriptors.into_iter().collect();
        for descriptor in descriptors {
            if self.paths.contains_key(&descriptor) {
                continue;
            }

            if let Some(ref mut inotify) = self.inotify {
                Self::remove_single_descriptor(&mut inotify.watches(), descriptor);
            }
        }
    }

    /// Remove a root watch after the kernel has already invalidated its descriptor.
    ///
    /// Only the root skips `inotify_rm_watch`. Recursive descendants are removed individually
    /// because their filesystem objects—and therefore their descriptors—may still be live.
    fn remove_watch_without_root_os_call(
        &mut self,
        path: PathBuf,
        remove_recursive: bool,
    ) -> Result<()> {
        match self.remove_watch_entries([path.clone()]).pop() {
            None => return Err(Error::watch_not_found().add_path(path)),
            Some(watch) => {
                if watch.metadata.is_recursive || remove_recursive {
                    let (remove_list, reset_list) = watch_removal_paths(
                        remove_recursive,
                        subtree(&self.watch_paths, &path)
                            .map(|path| (path, &self.watches[path].metadata)),
                    );
                    let removed_descriptors: Vec<_> = self
                        .remove_watch_entries(remove_list)
                        .into_iter()
                        .map(|watch| watch.watch_descriptor)
                        .collect();
                    // The kernel removing the root does not prove that the descriptor of a
                    // descendant was removed, for example if the descendant was moved elsewhere.
                    // A path outside the root can also share the descriptor through a symlink,
                    // so only descriptors that no remaining path uses are removed.
                    self.release_descriptors(removed_descriptors);
                    for p in reset_list {
                        if let Some(watch) = self.watches.get_mut(&p) {
                            watch.metadata.is_recursive = watch.metadata.user_is_recursive;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Inserts the watch of `path`, making it the last path of its descriptor.
    ///
    /// A path that is added again keeps its place if its descriptor did not change. Moving it
    /// would scan the paths of the descriptor, and a walk that adds thousands of links to one
    /// directory again would take quadratic time.
    fn insert_watch(&mut self, path: PathBuf, watch: Watch) {
        let is_barrier = watch.is_walk_barrier();
        let descriptor = watch.watch_descriptor.clone();
        let previous = self.watches.insert(path.clone(), watch);
        // `make_mut` copies the set while a walk holds it, so call it only for a change.
        if is_barrier {
            Arc::make_mut(&mut self.walk_barriers).insert(path.clone());
        } else if previous.is_some() && self.walk_barriers.contains(&path) {
            Arc::make_mut(&mut self.walk_barriers).remove(&path);
        }
        match previous {
            Some(previous) if previous.watch_descriptor == descriptor => return,
            Some(previous) => self.forget_paths([(previous.watch_descriptor, path.clone())]),
            None => {
                self.watch_paths.insert(path.clone());
            }
        }
        // Most descriptors have one path, and `Vec::push` reserves room for four.
        self.paths
            .entry(descriptor)
            .or_insert_with(|| Vec::with_capacity(1))
            .push(path);
    }

    /// Removes the watches of `paths`, and removes each path from the paths of its descriptor.
    fn remove_watch_entries<I>(&mut self, paths: I) -> Vec<Watch>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let mut removed = Vec::new();
        let mut forgotten = Vec::new();
        for path in paths {
            if let Some(watch) = self.watches.remove(&path) {
                self.watch_paths.remove(&path);
                if watch.is_walk_barrier() {
                    Arc::make_mut(&mut self.walk_barriers).remove(&path);
                }
                forgotten.push((watch.watch_descriptor.clone(), path));
                removed.push(watch);
            }
        }
        self.forget_paths(forgotten);
        debug_assert_eq!(self.watch_paths.len(), self.watches.len());
        removed
    }

    fn forget_paths<I>(&mut self, forgotten: I)
    where
        I: IntoIterator<Item = (WatchDescriptor, PathBuf)>,
    {
        // Thousands of symlinks can lead to one directory. Removing its paths one at a time
        // would scan the paths of the descriptor once for each removed path.
        let mut by_descriptor: HashMap<WatchDescriptor, HashSet<PathBuf>> = HashMap::new();
        for (descriptor, path) in forgotten {
            if let Entry::Occupied(entry) = self.paths.entry(descriptor) {
                if entry.get().len() == 1 {
                    // The forgotten path is the descriptor's only owner. Avoid allocating
                    // and hashing a set of paths when there are no aliases to filter.
                    debug_assert_eq!(entry.get()[0], path);
                    entry.remove();
                } else {
                    by_descriptor
                        .entry(entry.key().clone())
                        .or_default()
                        .insert(path);
                }
            }
        }
        for (descriptor, forgotten) in by_descriptor {
            if let Some(paths) = self.paths.get_mut(&descriptor) {
                paths.retain(|path| !forgotten.contains(path));
                if paths.is_empty() {
                    self.paths.remove(&descriptor);
                }
            }
        }
    }

    /// Remove a descriptor while tolerating the deletion race documented by inotify.
    ///
    /// Linux may invalidate a watch before its queued deletion event is handled. In that case
    /// `inotify_rm_watch` returns EINVAL, but the requested end state has already been reached.
    /// Other errors indicate an unexpected descriptor or inotify-instance failure and stay visible.
    fn remove_single_descriptor(watches: &mut inotify::Watches, wd: WatchDescriptor) {
        if let Err(err) = watches.remove(wd) {
            if err.raw_os_error() == Some(libc::EINVAL) {
                log::trace!("watch descriptor was already removed from inotify: {err:?}");
            } else {
                log::warn!("unable to remove watch descriptor from inotify: {err:?}");
            }
        }
    }

    fn remove_all_watches(&mut self) -> Result<()> {
        if let Some(ref mut inotify) = self.inotify {
            let mut inotify_watches = inotify.watches();
            for (w, paths) in &self.paths {
                inotify_watches
                    .remove(w.clone())
                    .map_err(|e| Error::io(e).add_path(paths[0].clone()))?;
            }
            self.watches.clear();
            self.watch_paths.clear();
            self.walk_barriers = Arc::default();
            self.paths.clear();
        }
        Ok(())
    }
}

/// Returns the names of the subdirectories of `path`, and with `follow_links` also the names
/// of its symbolic links. The errors of the entries whose type cannot be read are added to
/// `errors`.
fn visited_entries(
    path: &WatchPath,
    root: &WatchPath,
    follow_links: bool,
    errors: &mut Vec<(PathBuf, Error)>,
) -> crate::StdResult<Vec<OsString>, (PathBuf, Error)> {
    let entries = read_dir(&path.absolute).map_err(|err| {
        (
            path.absolute.clone(),
            Error::io_watch(err).add_path(path.requested.clone()),
        )
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                errors.push((
                    path.absolute.clone(),
                    Error::io_watch(err).add_path(path.requested.clone()),
                ));
                continue;
            }
        };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() || (follow_links && kind.is_symlink()) => {
                names.push(entry.file_name());
            }
            Ok(_) => {}
            Err(err) => {
                errors.push((
                    entry.path(),
                    Error::io_watch(err).add_path(root.child(entry.path()).requested),
                ));
            }
        }
    }
    Ok(names)
}

/// Yields the directories to watch below `from`, and the errors that hid part of the tree.
///
/// Each directory is named the way `root` was asked for, and `barriers` are the paths the walk
/// must not descend into. Dropping the walk's errors would leave whole subtrees unwatched with
/// nothing to notice, the same silence a failed watch used to cause. `above` contains the
/// directories above `from` that a walk of the recursive watch passed through to reach `from`.
fn walk_dirs(
    from: PathBuf,
    root: WatchPath,
    follow_links: bool,
    barriers: &HashSet<PathBuf>,
    above: Vec<PathBuf>,
    mut listings: Option<&mut Listings>,
) -> impl Iterator<Item = crate::StdResult<WatchPath, (PathBuf, Error)>> {
    enum Step {
        Visit(WatchPath),
        Read(WatchPath, (u64, u64, i64, i64)),
        Leave,
        Error(PathBuf, Error),
    }

    let mut pending = vec![Step::Visit(root.child(from))];
    let mut ancestors = Vec::new();
    // Most walks find no link, so the walk only calls `stat` on the directories in `above` when
    // it finds the first link.
    let mut above_identities: Option<Vec<(u64, u64)>> = None;

    std::iter::from_fn(move || {
        loop {
            match pending.pop()? {
                Step::Visit(path) => {
                    // Exclude links before resolving them: resolution errors may not name the link.
                    if barriers.contains(&path.absolute) {
                        continue;
                    }
                    // Recheck descendant types after enumeration. The root that a user asked
                    // for is always followed; a root below a recursive watch is one of its entries.
                    let mut metadata = match symlink_metadata(&path.absolute) {
                        Ok(metadata) => metadata,
                        Err(err) => {
                            return Some(Err((
                                path.absolute,
                                Error::io_watch(err).add_path(path.requested),
                            )));
                        }
                    };
                    let is_symlink = metadata.file_type().is_symlink();
                    if is_symlink && (follow_links || (ancestors.is_empty() && above.is_empty())) {
                        metadata = match std::fs::metadata(&path.absolute) {
                            Ok(metadata) => metadata,
                            Err(err) => {
                                return Some(Err((
                                    path.absolute,
                                    Error::io_watch(err).add_path(path.requested),
                                )));
                            }
                        };
                    }
                    if !metadata.is_dir() {
                        continue;
                    }
                    let identity = (metadata.dev(), metadata.ino());
                    // A bind mount can share an ancestor's inode without forming a symlink loop.
                    if is_symlink
                        && (ancestors.contains(&identity)
                            || above_identities
                                .get_or_insert_with(|| {
                                    above
                                        .iter()
                                        .filter_map(|path| std::fs::metadata(path).ok())
                                        .map(|metadata| (metadata.dev(), metadata.ino()))
                                        .collect()
                                })
                                .contains(&identity))
                    {
                        return Some(Err((
                            path.absolute,
                            Error::generic("symbolic link loop").add_path(path.requested),
                        )));
                    }
                    ancestors.push(identity);
                    pending.push(Step::Leave);
                    // Yield the directory before reading its contents so its watch is installed first.
                    let key = (
                        identity.0,
                        identity.1,
                        metadata.ctime(),
                        metadata.ctime_nsec(),
                    );
                    pending.push(Step::Read(path.clone(), key));
                    return Some(Ok(path));
                }
                Step::Read(path, key) => {
                    // Each read of a directory makes inotify report an open and a close of the
                    // directory. A walk reaches a directory once for each link to it, and a
                    // batch walks a new directory once for each user watch that reports it, so
                    // `listings` keeps the names of the first read.
                    let cached = listings.as_deref().and_then(|listings| listings.get(&key));
                    let mut read = None;
                    let names = match cached {
                        Some(names) => names,
                        None => {
                            let mut errors = Vec::new();
                            let names =
                                match visited_entries(&path, &root, follow_links, &mut errors) {
                                    Ok(names) => names,
                                    Err(err) => return Some(Err(err)),
                                };
                            pending.extend(
                                errors
                                    .into_iter()
                                    .map(|(absolute, err)| Step::Error(absolute, err)),
                            );
                            read.insert(names)
                        }
                    };
                    let start = pending.len();
                    // Buffer paths, not directory handles, so deep trees do not exhaust descriptors.
                    for name in names {
                        let absolute = path.absolute.join(name);
                        if !barriers.contains(&absolute) {
                            pending.push(Step::Visit(root.child(absolute)));
                        }
                    }
                    pending[start..].reverse();
                    if let (Some(listings), Some(names)) = (listings.as_deref_mut(), read) {
                        listings.insert(key, names);
                    }
                }
                Step::Leave => {
                    ancestors.pop();
                }
                Step::Error(absolute, err) => return Some(Err((absolute, err))),
            }
        }
    })
}

impl INotifyWatcher {
    fn from_event_handler(event_handler: Box<dyn EventHandler>, config: &Config) -> Result<Self> {
        let inotify = Inotify::init()?;
        let event_loop = EventLoop::new(inotify, event_handler, config)?;
        let channel = event_loop.event_loop_tx.clone();
        let waker = event_loop.event_loop_waker.clone();
        event_loop.run()?;
        Ok(INotifyWatcher { channel, waker })
    }

    fn watch_inner(&mut self, path: &Path, config: WatchPathConfig) -> Result<()> {
        let pb = WatchPath::new(path, config.user_data())?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::AddWatch(pb, config, tx);

        self.channel.send(msg)?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)?
    }

    fn unwatch_inner(&mut self, path: &Path) -> Result<()> {
        let pb = absolute_path(path)?;
        let (tx, rx) = unbounded();
        let msg = EventLoopMsg::RemoveWatch(pb, tx);

        self.channel.send(msg)?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)?
    }

    fn watched_paths_inner(&self) -> Result<Vec<WatchedPath>> {
        let (tx, rx) = unbounded();
        self.channel.send(EventLoopMsg::GetWatchedPaths(tx))?;
        self.waker.wake()?;
        rx.recv().map_err(Error::from)
    }
}

impl Watcher for INotifyWatcher {
    /// Create a new watcher.
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Self::from_event_handler(Box::new(event_handler), &config)
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_with(path, WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: WatchPathConfig) -> Result<()> {
        let user_data = config.user_data();
        self.watch_inner(path, config)
            .map_err(|err| err.set_user_data_opt(user_data))
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.unwatch_inner(path)
    }

    fn update_paths(&mut self, ops: Vec<PathOp>) -> std::result::Result<(), UpdatePathsError> {
        // Resolve relative paths on the caller, as watch() and unwatch() do.
        let prepared = ops
            .iter()
            .map(|op| {
                let copy = match op {
                    PathOp::Watch(path, config) => PathOp::Watch(path.clone(), config.clone()),
                    PathOp::Unwatch(path) => PathOp::Unwatch(path.clone()),
                };
                (copy, absolute_path(op.as_path()))
            })
            .collect();
        let (tx, rx) = unbounded();
        self.channel
            .send(EventLoopMsg::UpdatePaths(prepared, tx))
            .map_err(|source| UpdatePathsError {
                source: Error::from(source),
                origin: None,
                remaining: ops,
            })?;
        self.waker
            .wake()
            .map_err(Error::from)
            .and_then(|()| rx.recv().map_err(Error::from))
            .map_err(|source| UpdatePathsError {
                source,
                origin: None,
                // The batch was enqueued; the applied prefix is unknown without its reply.
                remaining: Vec::new(),
            })?
            .map_err(UpdatePathsError::with_origin_user_data)
    }

    fn configure(&mut self, config: Config) -> Result<bool> {
        let (tx, rx) = bounded(1);
        self.channel.send(EventLoopMsg::Configure(config, tx))?;
        self.waker.wake()?;
        rx.recv()?
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.watched_paths_inner()
    }

    fn kind() -> crate::WatcherKind {
        crate::WatcherKind::Inotify
    }
}

impl Drop for INotifyWatcher {
    fn drop(&mut self) {
        // we expect the event loop to live => unwrap must not panic
        self.channel.send(EventLoopMsg::Shutdown).unwrap();
        self.waker.wake().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, atomic::AtomicBool, mpsc},
        thread::{self, available_parallelism},
        time::Duration,
    };

    use super::inotify_sys::WatchMask;
    use super::{
        Config, Error, ErrorKind, Event, EventKind, EventLoop, INotifyWatcher, RecursiveMode,
        Result, WatchPath, WatchPathConfig, WatchedPath, Watcher,
    };
    use notify_types::event::{
        CreateKind, DataChange, EventKindMask, ModifyKind, RemoveKind, RenameMode,
    };

    use crate::test::*;

    /// Only data changes, so access events do not disturb exact assertions.
    fn watcher_with_data_events() -> (TestWatcher<INotifyWatcher>, Receiver) {
        channel_with_config(
            ChannelConfig::default().with_watcher_config(
                Config::default().with_event_kinds(EventKindMask::MODIFY_DATA),
            ),
        )
    }

    fn recursive_watch() -> WatchPathConfig {
        WatchPathConfig::new(RecursiveMode::Recursive)
    }

    fn non_recursive_watch() -> WatchPathConfig {
        WatchPathConfig::new(RecursiveMode::NonRecursive)
    }

    fn watcher() -> (TestWatcher<INotifyWatcher>, Receiver) {
        channel()
    }

    fn test_event_loop_with_config(config: &Config) -> EventLoop {
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        EventLoop::new(inotify, Box::new(|_| {}), config).unwrap()
    }

    fn test_event_loop() -> EventLoop {
        test_event_loop_with_config(&Config::default())
    }

    fn test_event_loop_with_events() -> (EventLoop, mpsc::Receiver<crate::Result<Event>>) {
        let (tx, rx) = mpsc::channel();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let event_loop = EventLoop::new(inotify, Box::new(tx), &Config::default()).unwrap();
        (event_loop, rx)
    }

    #[test]
    fn unwatch_mixed_descriptors_keeps_outside_aliases_live() {
        let tmp = tempfile::tempdir().unwrap();
        let watched = tmp.path().join("watched");
        let shared = tmp.path().join("shared");
        let child = shared.join("child");
        std::fs::create_dir_all(watched.join("unique/leaf")).unwrap();
        std::fs::create_dir_all(&child).unwrap();
        for name in ["alias-a", "alias-b"] {
            std::os::unix::fs::symlink(&shared, watched.join(name)).unwrap();
        }
        let (mut event_loop, rx) = test_event_loop_with_events();
        event_loop.follow_links = true;
        for root in [&shared, &watched] {
            event_loop
                .add_watch(
                    WatchPath::new(root, None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        }
        let shared_descriptor = event_loop.watches[&shared].watch_descriptor.clone();
        let child_descriptor = event_loop.watches[&child].watch_descriptor.clone();
        assert_eq!(event_loop.paths[&shared_descriptor].len(), 3);
        assert_eq!(event_loop.paths[&child_descriptor].len(), 3);

        event_loop.remove_watch(watched, false).unwrap();
        assert_eq!(event_loop.watches.len(), 2);
        assert_eq!(event_loop.paths.len(), 2);
        assert_eq!(event_loop.paths[&shared_descriptor], vec![shared.clone()]);
        assert_eq!(event_loop.paths[&child_descriptor], vec![child.clone()]);

        let created = child.join("still-watched");
        std::fs::write(&created, b"event").unwrap();
        event_loop.handle_inotify();
        assert!(
            rx.try_iter()
                .map(Result::unwrap)
                .any(|event| { event.kind.is_create() && event.paths.contains(&created) })
        );

        event_loop.remove_watch(shared, false).unwrap();
        assert!(event_loop.watches.is_empty());
        assert!(event_loop.paths.is_empty());
    }

    #[test]
    fn walk_errors_use_the_same_owners_as_watches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (mut event_loop, rx) = test_event_loop_with_events();
        for (name, mode, value) in [
            ("nested", RecursiveMode::Recursive, Some(7)),
            ("unset", RecursiveMode::Recursive, None),
            ("flat", RecursiveMode::NonRecursive, Some(3)),
        ] {
            let path = root.join(name);
            std::fs::create_dir(&path).unwrap();
            event_loop
                .add_watch(
                    WatchPath::new(&path, value).unwrap(),
                    WatchPathConfig::new(mode),
                    true,
                    false,
                )
                .unwrap();
        }
        let failures = [
            ("nested", Some(7)),
            ("nested/failed", Some(7)),
            ("unset", None),
            ("unset/failed", None),
            ("flat", Some(3)),
            ("flat/failed", Some(1)),
            ("failed", Some(1)),
        ];
        let paths = std::iter::once(Ok(WatchPath::new(root, Some(1)).unwrap())).chain(
            failures.iter().enumerate().map(|(index, (name, _))| {
                Err((
                    root.join(name),
                    Error::io(std::io::ErrorKind::PermissionDenied.into())
                        .add_path(PathBuf::from(format!("reported/{index}"))),
                ))
            }),
        );
        event_loop
            .add_watches_for_paths(
                WatchPath::new(root, Some(1)).unwrap(),
                paths,
                true,
                true,
                true,
                false,
            )
            .unwrap();
        let errors: Vec<_> = rx.try_iter().map(Result::unwrap_err).collect();
        assert_eq!(errors.len(), failures.len());
        for (index, (error, (_, value))) in errors.iter().zip(failures).enumerate() {
            assert_eq!(error.user_data(), value);
            assert_eq!(error.paths, [PathBuf::from(format!("reported/{index}"))]);
        }
    }

    #[test]
    fn dynamic_walk_errors_use_the_recursive_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let flat = root.join("flat");
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&flat).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::os::unix::fs::symlink(&root, staging.join("loop")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        for (path, mode, value) in [
            (&root, RecursiveMode::Recursive, 1),
            (&flat, RecursiveMode::NonRecursive, 2),
        ] {
            event_loop
                .add_watch(
                    WatchPath::new(path, Some(value)).unwrap(),
                    WatchPathConfig::new(mode),
                    true,
                    false,
                )
                .unwrap();
        }
        std::fs::rename(staging, flat.join("new")).unwrap();
        event_loop.handle_inotify();
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].user_data(), Some(1));
        assert_eq!(errors[0].paths, [flat.join("new/loop")]);
    }

    #[test]
    fn user_data_changes_preserve_descriptors_and_nested_watches() {
        let dir = testdir();
        let root = dir.path();
        for path in ["flat/deep", "nested/deep"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut event_loop = test_event_loop();
        event_loop
            .add_watch(
                WatchPath::new(root, Some(1)).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&root.join("flat"), Some(2)).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&root.join("nested"), None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();
        let descriptors = event_loop.paths.clone();
        for value in [Some(42), None] {
            event_loop
                .add_watch(
                    WatchPath::new(root, value).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
            assert_eq!(event_loop.paths, descriptors);
            assert_eq!(event_loop.watches[root].metadata.user_data, value);
            assert_eq!(
                event_loop.watches[&root.join("flat")].metadata.user_data,
                Some(2)
            );
            assert_eq!(
                event_loop.watches[&root.join("flat/deep")]
                    .metadata
                    .user_data,
                value
            );
            assert_eq!(
                event_loop.watches[&root.join("nested/deep")]
                    .metadata
                    .user_data,
                None
            );
        }
        event_loop
            .add_watch(
                WatchPath::new(&root.join("flat"), Some(7)).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .unwrap();
        assert_eq!(event_loop.paths, descriptors);
        assert_eq!(
            event_loop.watches[&root.join("flat/deep")]
                .metadata
                .user_data,
            None
        );
    }

    #[test]
    fn dynamic_user_data_uses_recursive_owner_and_keeps_parent_spelling() {
        let dir = testdir();
        let root = dir.path().to_path_buf();
        let flat = root.join("flat");
        std::fs::create_dir(&flat).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        event_loop
            .add_watch(
                WatchPath::from_parts(root.clone(), "root-spelling".into(), Some(1)),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::from_parts(flat.clone(), "flat-spelling".into(), Some(2)),
                non_recursive_watch(),
                true,
                false,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::from_parts(root, "root-spelling".into(), Some(3)),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        let deep = flat.join("new/deep");
        std::fs::create_dir_all(&deep).unwrap();
        event_loop.handle_inotify();
        assert_eq!(event_loop.watches[&deep].metadata.user_data, Some(3));
        assert_eq!(
            event_loop.watches[&deep].metadata.reported_path,
            Path::new("flat-spelling/new/deep")
        );
        let created = rx
            .try_iter()
            .map(Result::unwrap)
            .find(|event| {
                event.kind.is_create() && event.paths == [Path::new("flat-spelling/new/deep")]
            })
            .expect("synthetic create for the directory found by the walk");
        assert_eq!(created.user_data(), Some(3));

        std::fs::write(deep.join("file"), "content").unwrap();
        event_loop.handle_inotify();
        let event = rx
            .try_iter()
            .map(Result::unwrap)
            .find(|event| event.kind.is_create())
            .unwrap();
        assert_eq!(event.paths, [Path::new("flat-spelling/new/deep/file")]);
        assert_eq!(event.user_data(), Some(3));

        // Replacing the child with a non-recursive watch rebuilds the ancestor's coverage.
        event_loop
            .add_watch(
                WatchPath::new(&flat, Some(4)).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&flat, Some(2)).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .unwrap();
        assert_eq!(event_loop.watches[&flat].metadata.user_data, Some(2));
        assert_eq!(event_loop.watches[&deep].metadata.user_data, Some(3));
    }

    #[test]
    fn rename_user_data_follows_source_and_destination_watches() {
        let dir = testdir();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("file"), "content").unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        for (path, id) in [(&source, 1), (&destination, 2)] {
            event_loop
                .add_watch(
                    WatchPath::new(path, Some(id)).unwrap(),
                    non_recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        }
        std::fs::rename(source.join("file"), destination.join("file")).unwrap();
        event_loop.handle_inotify();
        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        for (mode, id) in [
            (RenameMode::From, 1),
            (RenameMode::To, 2),
            (RenameMode::Both, 2),
        ] {
            let event = events
                .iter()
                .find(|event| event.kind == EventKind::Modify(ModifyKind::Name(mode)))
                .unwrap();
            assert_eq!(event.user_data(), Some(id));
        }
    }

    /// Create a watcher configured to receive ALL events including Access events.
    /// Use this for tests that verify Access event behavior.
    fn watcher_with_all_events() -> (TestWatcher<INotifyWatcher>, Receiver) {
        channel_with_config(
            ChannelConfig::default()
                .with_timeout(std::time::Duration::from_secs(1))
                .with_watcher_config(Config::default().with_event_kinds(EventKindMask::ALL)),
        )
    }

    #[test]
    fn inotify_watcher_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<INotifyWatcher>();
    }

    #[test]
    fn native_error_type_on_missing_path() {
        let mut watcher = INotifyWatcher::new(|_| {}, Config::default()).unwrap();

        let result = watcher.watch(
            &PathBuf::from("/some/non/existant/path"),
            RecursiveMode::NonRecursive,
        );

        assert!(matches!(
            result,
            Err(Error {
                kind: ErrorKind::PathNotFound,
                ..
            })
        ))
    }

    #[test]
    fn stored_watch_mask_keeps_no_resolution_flags() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        std::fs::create_dir(&child).unwrap();

        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(inotify, Box::new(|_| {}), &Config::default()).unwrap();

        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch recursively");
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("rewatch non-recursively");

        for (path, watch) in &event_loop.watches {
            assert!(
                !watch.watch_mask.intersects(super::RESOLUTION_FLAGS),
                "{path:?} stored {:?}",
                watch.watch_mask
            );
        }
    }

    // Regression test for https://github.com/notify-rs/notify/issues/579.
    #[test]
    fn recursive_watch_ignores_missing_subdir_during_initial_scan() {
        use std::fs;

        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let disappearing = root.join("disappearing");
        fs::create_dir(&disappearing).unwrap();
        fs::remove_dir_all(&disappearing).unwrap();

        let mut event_loop = test_event_loop();

        // Simulate the TOCTOU: we *intend* to watch a subdirectory discovered during initial scan,
        // but it's already gone by the time we call `inotify_add_watch`.
        let result = event_loop.add_watches_for_paths(
            WatchPath::new(&root, None).unwrap(),
            [root, disappearing]
                .into_iter()
                .map(|path| Ok(WatchPath::new(&path, None).unwrap())),
            true,
            true,
            true,
            false,
        );
        assert!(
            result.is_ok(),
            "expected recursive watch to succeed, got: {result:?}"
        );
    }

    /// Create a directory `inotify_add_watch` refuses; false if it stayed readable
    /// (happens when running as root)
    fn unwatchable_dir(path: &Path) -> bool {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        fs::read_dir(path).is_err()
    }

    /// Undo `unwatchable_dir`, so that the tempdir can be removed again.
    fn make_readable(path: &Path) {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Wait for an event the predicate accepts, repeating `poke` until one arrives. The event
    /// loop installs watches in the background, so a change made once can be made before the
    /// watch that would report it exists.
    fn wait_for(
        rx: &mpsc::Receiver<Result<Event>>,
        poke: impl Fn(),
        accept: impl Fn(&Result<Event>) -> bool,
    ) -> Option<Result<Event>> {
        use std::time::Instant;

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            poke();
            if let Ok(event) = rx.recv_timeout(Duration::from_millis(200))
                && accept(&event)
            {
                return Some(event);
            }
        }
        None
    }

    /// A directory that cannot be watched must not cause the later ones to get ignored.
    #[test]
    fn recursive_watch_survives_an_unwatchable_subdir() {
        use std::fs;
        use std::sync::Mutex;

        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let unwatchable = root.join("unwatchable");
        let readable = root.join("readable");
        let deeper = readable.join("deeper");
        fs::create_dir_all(&deeper).unwrap();
        if !unwatchable_dir(&unwatchable) {
            return; // running as root, which can watch a directory it cannot read
        }

        let errors = Arc::new(Mutex::new(Vec::new()));
        let collected = errors.clone();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(
            inotify,
            Box::new(move |event: Result<Event>| {
                if let Err(e) = event {
                    collected.lock().unwrap().push(e);
                }
            }),
            &Config::default(),
        )
        .unwrap();

        let result = event_loop.add_watch(
            WatchPath::new(&root, None).unwrap(),
            recursive_watch(),
            true,
            false,
        );
        // Before the asserts: a directory the test cannot read is one tempfile cannot remove.
        make_readable(&unwatchable);

        assert!(
            result.is_ok(),
            "expected the watch to succeed, got: {result:?}"
        );
        assert!(event_loop.watches.contains_key(&readable));
        assert!(event_loop.watches.contains_key(&deeper));
        let errors = errors.lock().unwrap();
        // Once, not twice: it can neither be watched nor be read, which is one loss to the caller.
        assert_eq!(
            errors
                .iter()
                .filter(|e| e.paths.contains(&unwatchable))
                .count(),
            1,
            "expected the unwatchable directory to be reported once, got: {errors:?}"
        );
    }

    /// A subtree the walk cannot enter is as unwatched as one that cannot be watched, so it has to
    /// be reported too. Symlinks are followed by default, so a link into its own ancestor is the
    /// easiest walk error to provoke.
    #[test]
    fn recursive_watch_reports_a_walk_error() {
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::sync::Mutex;

        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let readable = root.join("readable");
        fs::create_dir(&readable).unwrap();
        symlink(&root, root.join("loop")).unwrap();

        let errors = Arc::new(Mutex::new(Vec::new()));
        let collected = errors.clone();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(
            inotify,
            Box::new(move |event: Result<Event>| {
                if let Err(e) = event {
                    collected.lock().unwrap().push(e);
                }
            }),
            &Config::default(),
        )
        .unwrap();

        let result = event_loop.add_watch(
            WatchPath::new(&root, None).unwrap(),
            recursive_watch(),
            true,
            false,
        );

        assert!(
            result.is_ok(),
            "expected the watch to succeed, got: {result:?}"
        );
        assert!(event_loop.watches.contains_key(&readable));
        let errors = errors.lock().unwrap();
        assert!(
            errors
                .iter()
                .any(|e| e.paths.iter().any(|p| p.ends_with("loop"))),
            "expected the symlink loop to be reported, got: {errors:?}"
        );
    }

    #[test]
    fn recursive_walk_reports_loops_without_skipping_directory_aliases() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("root");
        let destination = tmpdir.path().join("destination");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(destination.join("nested")).unwrap();
        std::os::unix::fs::symlink(".", destination.join("loop")).unwrap();
        for alias in ["a", "b"] {
            std::os::unix::fs::symlink(&destination, root.join(alias)).unwrap();
        }

        let reported = PathBuf::from("relative-root");
        let barriers = Default::default();
        let entries = super::walk_dirs(
            root.clone(),
            WatchPath::from_parts(root, reported.clone(), None),
            true,
            &barriers,
            Vec::new(),
            None,
        );
        let mut watched = Vec::new();
        let mut failures = Vec::new();
        for entry in entries {
            match entry {
                Ok(path) => watched.push(path.requested),
                Err((_, err)) => failures.extend(err.paths),
            }
        }
        watched.sort();
        failures.sort();
        assert_eq!(
            watched,
            ["", "a", "a/nested", "b", "b/nested"].map(|path| reported.join(path))
        );
        assert_eq!(failures, [reported.join("a/loop"), reported.join("b/loop")]);
    }

    #[test]
    fn a_new_directory_with_a_link_back_to_the_root_reports_a_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let moved = tmp.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        std::os::unix::fs::symlink(&root, moved.join("back")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        std::fs::rename(&moved, root.join("moved")).unwrap();
        event_loop.handle_inotify();

        let back = root.join("moved").join("back");
        let failures: Vec<_> = rx
            .try_iter()
            .filter_map(Result::err)
            .flat_map(|err| err.paths)
            .collect();
        assert_eq!(failures, std::slice::from_ref(&back));
        assert!(!event_loop.watches.contains_key(&back));
    }

    #[test]
    fn nested_recursive_watch_keeps_new_parent_link_after_outer_unwatch() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("inner");
        let sibling = outer.join("sibling");
        let staging = tmp.path().join("staging");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::os::unix::fs::symlink(&outer, staging.join("back")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        for root in [&outer, &inner] {
            event_loop
                .add_watch(
                    WatchPath::new(root, None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        }

        // The inner watch must follow this link even though the outer watch covers its target.
        std::fs::rename(&staging, inner.join("moved")).unwrap();
        event_loop.handle_inotify();
        event_loop.remove_watch(outer, false).unwrap();
        event_loop.handle_inotify();
        // Ignore uninteresting events.
        rx.try_iter().for_each(drop);

        std::fs::write(sibling.join("probe"), "content").unwrap();
        event_loop.handle_inotify();
        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        let expected = Event::new(EventKind::Create(CreateKind::File))
            .add_path(inner.join("moved/back/sibling/probe"));
        assert!(
            events.contains(&expected),
            "the inner watch lost coverage through its parent link: {events:?}"
        );
    }

    #[test]
    fn recursive_walk_visits_directory_aliases_under_a_parent_link() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("child");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::os::unix::fs::symlink("..", root.join("parent")).unwrap();

        let reported = PathBuf::from("relative-root");
        let barriers = Default::default();
        let entries = super::walk_dirs(
            root.clone(),
            WatchPath::from_parts(root, reported.clone(), None),
            true,
            &barriers,
            Vec::new(),
            None,
        );
        let mut watched = Vec::new();
        let mut failures = Vec::new();
        for entry in entries {
            match entry {
                Ok(path) => watched.push(path.requested),
                Err((_, err)) => failures.extend(err.paths),
            }
        }
        watched.sort();
        // The parent link reaches `child` again through a regular directory entry.
        assert_eq!(
            watched,
            [
                "",
                "nested",
                "parent",
                "parent/child",
                "parent/child/nested"
            ]
            .map(|path| reported.join(path))
        );
        assert_eq!(failures, [reported.join("parent/child/parent")]);
    }

    #[test]
    fn recursive_walk_honors_follow_symlinks_after_directory_replacement() {
        for follow_links in [false, true] {
            let tmpdir = tempfile::tempdir().unwrap();
            let root = tmpdir.path().join("root");
            let children = ["a", "b", "c"].map(|name| root.join(name));
            for child in &children {
                std::fs::create_dir_all(child).unwrap();
            }
            let destination = tmpdir.path().join("destination");
            std::fs::create_dir_all(destination.join("nested")).unwrap();

            let barriers = Default::default();
            let mut entries = super::walk_dirs(
                root.clone(),
                WatchPath::new(&root, None).unwrap(),
                follow_links,
                &barriers,
                Vec::new(),
                None,
            );
            assert_eq!(entries.next().unwrap().unwrap().absolute, root);
            let first = entries.next().unwrap().unwrap().absolute;

            // The siblings have been listed but not visited. Pick one regardless of entry order.
            let replaced = children
                .iter()
                .find(|path| **path != first)
                .unwrap()
                .clone();
            std::fs::remove_dir(&replaced).unwrap();
            std::os::unix::fs::symlink(&destination, &replaced).unwrap();

            let mut remaining: Vec<_> = entries.map(|entry| entry.unwrap().absolute).collect();
            let mut expected: Vec<_> = children
                .into_iter()
                .filter(|path| *path != first && (follow_links || *path != replaced))
                .collect();
            if follow_links {
                expected.push(replaced.join("nested"));
            }
            remaining.sort();
            expected.sort();
            assert_eq!(remaining, expected, "follow_links = {follow_links}");
        }
    }

    #[test]
    fn deleting_a_directory_shared_through_a_link_removes_every_path() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&outer).unwrap();
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        let link = outer.join("link");
        std::os::unix::fs::symlink(&shared, &link).unwrap();

        let (mut event_loop, _rx) = test_event_loop_with_events();
        event_loop
            .add_watch(
                WatchPath::new(&shared, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&outer, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        std::fs::remove_dir_all(&shared).unwrap();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(50));
            event_loop.handle_inotify();
        }

        let mut remaining: Vec<_> = event_loop.watches.keys().cloned().collect();
        remaining.sort();
        assert_eq!(
            remaining,
            [outer],
            "the deleted directory must not stay watched under any of its paths"
        );
    }

    #[test]
    fn deleting_a_file_with_two_watched_hard_links_removes_both_watches() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::write(&first, b"content").unwrap();
        std::fs::hard_link(&first, &second).unwrap();

        let (mut event_loop, rx) = test_event_loop_with_events();
        for path in [&first, &second] {
            event_loop
                .add_watch(
                    WatchPath::new(path, None).unwrap(),
                    non_recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        }

        std::fs::remove_file(&first).unwrap();
        std::fs::remove_file(&second).unwrap();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(50));
            event_loop.handle_inotify();
        }

        assert!(
            event_loop.watches.is_empty(),
            "{:?}",
            event_loop.watches.keys()
        );
        assert!(event_loop.paths.is_empty());
        let mut removed: Vec<_> = rx
            .try_iter()
            .filter_map(Result::ok)
            .filter(|event| event.kind.is_remove())
            .flat_map(|event| event.paths)
            .collect();
        removed.sort();
        assert_eq!(removed, [first, second]);
    }

    #[test]
    fn a_removed_root_keeps_a_descendant_that_another_path_shares() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let shared = root.join("shared");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir(&other).unwrap();
        let link = other.join("link");
        std::os::unix::fs::symlink(&shared, &link).unwrap();

        let (mut event_loop, rx) = test_event_loop_with_events();
        event_loop
            .add_watch(
                WatchPath::new(&other, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        // The kernel removed the descriptor of `root`, but `other/link` still uses the
        // descriptor of `root/shared`.
        event_loop
            .remove_watch_without_root_os_call(root.clone(), true)
            .unwrap();
        std::fs::write(shared.join("file"), b"content").unwrap();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(50));
            event_loop.handle_inotify();
        }
        let created = rx
            .try_iter()
            .filter_map(Result::ok)
            .any(|event| event.kind.is_create() && event.paths == [link.join("file")]);
        assert!(created, "`other/link` must keep receiving events");
    }

    /// Creates `outer` and `shared` in a temporary directory, and the link `outer/link` to
    /// `shared`.
    fn outer_with_a_link_to_shared() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&outer).unwrap();
        std::fs::create_dir(&shared).unwrap();
        std::os::unix::fs::symlink(&shared, outer.join("link")).unwrap();
        (tmp, outer, shared)
    }

    fn watch(event_loop: &mut EventLoop, path: &Path, config: WatchPathConfig) {
        event_loop
            .add_watch(
                WatchPath::new(path, config.user_data()).unwrap(),
                config,
                true,
                false,
            )
            .unwrap();
    }

    fn drain_events(
        event_loop: &mut EventLoop,
        rx: &mpsc::Receiver<crate::Result<Event>>,
    ) -> Vec<Event> {
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(50));
            event_loop.handle_inotify();
        }
        rx.try_iter().filter_map(Result::ok).collect()
    }

    #[test]
    fn a_shared_directory_reports_and_walks_under_the_path_of_each_watch() {
        let (_tmp, outer, shared) = outer_with_a_link_to_shared();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &outer, recursive_watch());
        watch(&mut event_loop, &shared, non_recursive_watch());

        std::fs::write(shared.join("file"), b"content").unwrap();
        std::fs::create_dir(shared.join("new")).unwrap();
        let created: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_create())
            .flat_map(|event| event.paths)
            .collect();
        assert!(created.contains(&shared.join("file")), "{created:?}");
        assert!(
            created.contains(&outer.join("link").join("file")),
            "{created:?}"
        );
        assert!(
            event_loop
                .watches
                .contains_key(&outer.join("link").join("new"))
        );
    }

    #[test]
    fn a_shared_directory_reports_the_user_data_of_each_watch() {
        let (_tmp, outer, shared) = outer_with_a_link_to_shared();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &outer, recursive_watch().with_user_data(1));
        watch(
            &mut event_loop,
            &shared,
            non_recursive_watch().with_user_data(2),
        );

        std::fs::write(shared.join("file"), b"content").unwrap();
        let mut created: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_create())
            .map(|event| (event.user_data(), event.paths))
            .collect();
        created.sort();
        assert_eq!(
            created,
            [
                (Some(1), vec![outer.join("link").join("file")]),
                (Some(2), vec![shared.join("file")]),
            ]
        );
    }

    #[test]
    fn a_non_recursive_watch_on_an_ancestor_does_not_report_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        std::os::unix::fs::symlink(root.join("a").join("b"), root.join("l")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch());
        watch(&mut event_loop, &root.join("a"), non_recursive_watch());

        // The watch on `root` reaches `a/b` twice. The watch on `a` does not cover `a/b`.
        std::fs::write(root.join("a").join("b").join("file"), b"content").unwrap();
        let created: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_create())
            .collect();
        assert_eq!(created.len(), 1, "{created:?}");
    }

    #[test]
    fn a_rename_in_a_shared_directory_is_handled_under_the_path_of_each_watch() {
        let (_tmp, outer, shared) = outer_with_a_link_to_shared();
        std::fs::create_dir(shared.join("from")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &outer, recursive_watch());
        watch(&mut event_loop, &shared, recursive_watch());

        std::fs::rename(shared.join("from"), shared.join("to")).unwrap();
        let mut renames: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                )
            })
            .map(|event| event.paths)
            .collect();
        renames.sort();
        let link = outer.join("link");
        assert_eq!(
            renames,
            [
                vec![link.join("from"), link.join("to")],
                vec![shared.join("from"), shared.join("to")],
            ]
        );
        assert!(!event_loop.watches.contains_key(&shared.join("from")));
        assert!(!event_loop.watches.contains_key(&link.join("from")));
    }

    #[test]
    fn a_directory_that_one_watch_reaches_twice_is_reported_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch());

        // The walk of `new` finds `nested`, which was created before `new` was watched.
        std::fs::create_dir_all(root.join("real").join("new").join("nested")).unwrap();
        let folders: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Create(CreateKind::Folder))
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(folders.len(), 2, "{folders:?}");
        assert_eq!(folders[1], folders[0].join("nested"));

        // A directory below the watch root does not request `IN_MOVE_SELF`. Its parent reports
        // the rename, so no `From` event without a tracker follows.
        std::fs::rename(root.join("real"), root.join("moved")).unwrap();
        let moved: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::From))
                ) && event.tracker().is_none()
            })
            .collect();
        assert!(moved.is_empty(), "{moved:?}");

        // `link` still points to `real`, which no longer exists.
        std::fs::write(root.join("moved").join("file"), b"content").unwrap();
        let files: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Create(CreateKind::File))
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(files, [root.join("moved").join("file")]);
    }

    #[test]
    fn name_only_mask_reports_renames_for_each_watch_of_a_shared_directory() {
        let (_tmp, outer, shared) = outer_with_a_link_to_shared();
        std::fs::write(shared.join("from"), b"content").unwrap();
        // MODIFY_NAME requests both move events for recursive and non-recursive paths.
        let (tx, rx) = mpsc::channel();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let config = Config::default().with_event_kinds(EventKindMask::MODIFY_NAME);
        let mut event_loop = EventLoop::new(inotify, Box::new(tx), &config).unwrap();
        watch(&mut event_loop, &shared, non_recursive_watch());
        watch(&mut event_loop, &outer, recursive_watch());

        std::fs::rename(shared.join("from"), shared.join("to")).unwrap();
        let renamed: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(renamed, [shared.join("to"), outer.join("link").join("to")]);
    }

    #[test]
    fn a_path_without_delete_self_does_not_report_the_deletion_of_a_shared_directory() {
        let (_tmp, outer, shared) = outer_with_a_link_to_shared();
        let (mut event_loop, rx) = test_event_loop_with_events();
        // Only the user watch on `shared` requests `IN_DELETE_SELF`.
        watch(&mut event_loop, &outer, recursive_watch());
        watch(&mut event_loop, &shared, non_recursive_watch());

        std::fs::remove_dir(&shared).unwrap();
        let removed: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_remove())
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(removed, [shared]);
    }

    #[test]
    fn a_path_without_move_self_does_not_report_the_move_of_a_shared_directory() {
        let (tmp, outer, shared) = outer_with_a_link_to_shared();
        let (mut event_loop, rx) = test_event_loop_with_events();
        // Only the user watch on `shared` requests `IN_MOVE_SELF`.
        watch(&mut event_loop, &outer, recursive_watch());
        watch(&mut event_loop, &shared, non_recursive_watch());

        std::fs::rename(&shared, tmp.path().join("moved")).unwrap();
        let moved: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(moved, [shared]);
    }

    #[test]
    fn deleting_a_directory_that_a_walk_reached_through_a_link_is_reported() {
        let (_tmp, outer, shared) = outer_with_a_link_to_shared();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &shared, non_recursive_watch());
        // The walk reaches `shared` again through `outer/link` and adds the same inode.
        watch(&mut event_loop, &outer, recursive_watch());

        std::fs::remove_dir(&shared).unwrap();
        let removed: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_remove())
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(removed, [shared]);
    }

    #[test]
    fn unwatching_a_shared_directory_stops_reporting_its_deletion() {
        let (_tmp, outer, shared) = outer_with_a_link_to_shared();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &shared, non_recursive_watch());
        watch(&mut event_loop, &outer, recursive_watch());
        event_loop.remove_watch(shared.clone(), false).unwrap();

        // Only the user watch of `shared` requested `IN_DELETE_SELF`. `outer/link` itself still
        // exists, so its deletion must not be reported.
        std::fs::remove_dir(&shared).unwrap();
        let removed: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_remove())
            .collect();
        assert!(removed.is_empty(), "{removed:?}");
    }

    #[test]
    fn a_rename_that_a_path_did_not_request_keeps_the_watches_below_it() {
        let (tmp, outer, shared) = outer_with_a_link_to_shared();
        let first = shared.join("first");
        let second = shared.join("second");
        std::fs::write(&first, b"content").unwrap();
        std::fs::write(&second, b"content").unwrap();
        let (tx, rx) = mpsc::channel();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let config = Config::default().with_event_kinds(EventKindMask::MODIFY_DATA);
        let mut event_loop = EventLoop::new(inotify, Box::new(tx), &config).unwrap();
        watch(&mut event_loop, &outer, recursive_watch());
        for path in [&shared, &first, &second] {
            watch(&mut event_loop, path, non_recursive_watch());
        }

        // Only `outer/link` requests the move events of the directory, and its descriptor
        // keeps them after `outer` is unwatched.
        std::fs::rename(&first, tmp.path().join("first")).unwrap();
        drain_events(&mut event_loop, &rx);
        event_loop.unwatch(outer).unwrap();
        std::fs::rename(&second, tmp.path().join("second")).unwrap();
        drain_events(&mut event_loop, &rx);
        assert!(event_loop.watches.contains_key(&first));
        assert!(event_loop.watches.contains_key(&second));
    }

    #[test]
    fn a_rename_between_two_watches_pairs_its_source_and_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let from = tmp.path().join("from");
        let to = tmp.path().join("to");
        std::fs::create_dir(&from).unwrap();
        std::fs::create_dir(&to).unwrap();
        std::fs::write(from.join("file"), b"content").unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &from, non_recursive_watch());
        watch(&mut event_loop, &to, non_recursive_watch());

        std::fs::rename(from.join("file"), to.join("file")).unwrap();
        let renames: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .map(|event| event.paths)
            .collect();
        assert_eq!(renames, [vec![from.join("file"), to.join("file")]]);
    }

    #[test]
    fn a_rename_pairs_the_source_and_the_destination_of_the_same_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&outer).unwrap();
        std::fs::create_dir_all(shared.join("a")).unwrap();
        std::fs::write(shared.join("a").join("x"), b"content").unwrap();
        std::os::unix::fs::symlink(shared.join("a"), outer.join("link")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &outer, recursive_watch());
        watch(&mut event_loop, &shared, recursive_watch());

        // `outer` reports the source as `outer/link/x`, but it does not cover the destination.
        std::fs::rename(shared.join("a").join("x"), shared.join("x")).unwrap();
        let renames: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .map(|event| event.paths)
            .collect();
        assert_eq!(
            renames,
            [vec![shared.join("a").join("x"), shared.join("x")]]
        );
    }

    #[test]
    fn a_rename_between_two_watches_leaves_the_source_of_a_watch_with_a_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let from = tmp.path().join("from");
        let to = tmp.path().join("to");
        for dir in [&outer, &from, &to] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(from.join("x"), b"content").unwrap();
        std::os::unix::fs::symlink(&from, outer.join("from")).unwrap();
        std::os::unix::fs::symlink(&to, outer.join("to")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &to, non_recursive_watch());
        watch(&mut event_loop, &outer, recursive_watch());
        watch(&mut event_loop, &from, non_recursive_watch());

        // The destination in `to` comes first and must not pair with the source of `outer`.
        std::fs::rename(from.join("x"), to.join("x")).unwrap();
        let mut renames: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .map(|event| event.paths)
            .collect();
        renames.sort();
        assert_eq!(
            renames,
            [
                vec![from.join("x"), to.join("x")],
                vec![outer.join("from").join("x"), outer.join("to").join("x")],
            ]
        );
    }

    #[test]
    fn a_renamed_directory_is_not_reported_under_a_link_of_another_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(root.join("a"), other.join("link")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch());
        watch(&mut event_loop, &other, recursive_watch());

        // `other/link` points to `root/a`, which no longer exists.
        std::fs::rename(root.join("a"), root.join("b")).unwrap();
        drain_events(&mut event_loop, &rx);
        std::fs::write(root.join("b").join("file"), b"content").unwrap();
        let created: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_create())
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(created, [root.join("b").join("file")]);
        assert!(!event_loop.watches.contains_key(&other.join("link")));
    }

    #[test]
    fn a_renamed_ancestor_removes_dangling_aliases_of_descendants() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(root.join("a/child/nested")).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(root.join("a/child"), other.join("link")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &other, recursive_watch());
        watch(&mut event_loop, &root, recursive_watch());

        // The link targets a descendant, whose descriptor gets no MOVED_FROM of its own.
        std::fs::rename(root.join("a"), root.join("b")).unwrap();
        drain_events(&mut event_loop, &rx);
        for path in [other.join("link"), other.join("link/nested")] {
            assert!(!event_loop.watches.contains_key(&path), "{path:?}");
        }

        let file = root.join("b/child/nested/file");
        std::fs::write(&file, b"content").unwrap();
        let created: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_create())
            .flat_map(|event| event.paths)
            .collect();
        assert_eq!(created, [file]);
    }

    #[test]
    fn a_nested_new_directory_below_a_non_recursive_watch_is_reported_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let child = root.join("child");
        std::fs::create_dir_all(&child).unwrap();
        std::os::unix::fs::symlink(&child, root.join("link")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch());
        watch(&mut event_loop, &child, non_recursive_watch());

        // The watch on `child` does not cover `nested`, so only `root` reports it.
        std::fs::create_dir_all(child.join("new").join("nested")).unwrap();
        let nested: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Create(CreateKind::Folder))
            .flat_map(|event| event.paths)
            .filter(|path| path.ends_with("nested"))
            .collect();
        assert_eq!(nested, [root.join("link").join("new").join("nested")]);
    }

    #[test]
    fn non_recursive_aliases_report_new_descendants_once_per_recursive_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let real = root.join("real");
        let link = root.join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch().with_user_data(1));
        watch(
            &mut event_loop,
            &real,
            non_recursive_watch().with_user_data(2),
        );
        watch(
            &mut event_loop,
            &link,
            non_recursive_watch().with_user_data(3),
        );

        // Both paths inherit recursive coverage from root, which alone covers nested.
        std::fs::create_dir_all(real.join("new/nested")).unwrap();
        let nested: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind == EventKind::Create(CreateKind::Folder))
            .filter(|event| event.paths.iter().any(|path| path.ends_with("nested")))
            .collect();
        assert_eq!(nested.len(), 1, "{nested:?}");
        assert_eq!(nested[0].user_data(), Some(1));

        // Both inherited paths still need watches even though only one reports the creation.
        for parent in [&real, &link] {
            assert!(event_loop.watches.contains_key(&parent.join("new/nested")));
        }
        std::fs::write(real.join("new/nested/file"), b"content").unwrap();
        let created: Vec<_> = drain_events(&mut event_loop, &rx)
            .into_iter()
            .filter(|event| event.kind.is_create())
            .collect();
        assert_eq!(created.len(), 1, "{created:?}");
        assert_eq!(created[0].user_data(), Some(1));
    }

    #[test]
    fn a_walk_failure_in_a_directory_that_one_watch_reaches_twice_is_reported_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let moved = tmp.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        std::os::unix::fs::symlink(&root, moved.join("back")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch());

        // `moved/back` leads back to `root`, so the walk of `moved` reports a loop.
        std::fs::rename(&moved, root.join("real").join("moved")).unwrap();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(50));
            event_loop.handle_inotify();
        }
        let failures: Vec<_> = rx
            .try_iter()
            .filter_map(Result::err)
            .flat_map(|err| err.paths)
            .collect();
        assert_eq!(failures.len(), 1, "{failures:?}");
    }

    #[test]
    fn a_link_that_a_rename_replaces_loses_its_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let target = tmp.path().join("target");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch());
        assert!(event_loop.watches.contains_key(&root.join("link")));

        std::fs::write(root.join("file"), b"").unwrap();
        std::fs::rename(root.join("file"), root.join("link")).unwrap();
        drain_events(&mut event_loop, &rx);
        std::fs::write(target.join("file"), b"").unwrap();
        let events = drain_events(&mut event_loop, &rx);

        assert!(!event_loop.watches.contains_key(&root.join("link")));
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_new_directory_that_is_replaced_by_a_file_before_its_walk_is_not_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let mut event_loop = test_event_loop();
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        let path = root.join("dir");
        std::fs::create_dir(&path).unwrap();
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"").unwrap();
        event_loop.handle_inotify();

        assert!(!event_loop.watches.contains_key(&path));
    }

    fn drain_opens(event_loop: &mut EventLoop, rx: &mpsc::Receiver<crate::Result<Event>>) -> usize {
        use notify_types::event::AccessKind;

        drain_events(event_loop, rx)
            .into_iter()
            .filter(|event| matches!(event.kind, EventKind::Access(AccessKind::Open(_))))
            .count()
    }

    #[test]
    fn a_new_directory_that_several_links_reach_is_read_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &root, recursive_watch());
        drain_events(&mut event_loop, &rx);

        let new = root.join("new");
        std::fs::create_dir_all(new.join("target")).unwrap();
        for link in ["a", "b", "c"] {
            std::os::unix::fs::symlink("target", new.join(link)).unwrap();
        }
        // The walk of `new` reaches `target` by four paths, and reads `new` and `target` once
        // each. inotify reports a read as an open on the watch of the directory and on the
        // watch of its parent.
        assert_eq!(drain_opens(&mut event_loop, &rx), 4);
    }

    #[test]
    fn a_new_directory_that_two_watches_reach_is_read_once() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let target = first.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::os::unix::fs::symlink(&target, second.join("link")).unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, &first, recursive_watch());
        watch(&mut event_loop, &second, recursive_watch());
        drain_events(&mut event_loop, &rx);

        std::fs::create_dir(target.join("new")).unwrap();
        // Each watch walks `new` under its own path, and the two walks read `new` once. inotify
        // reports the read as an open on the watch of `new` and on the watch of `target`, and
        // each watch reports both.
        assert_eq!(drain_opens(&mut event_loop, &rx), 4);
    }

    #[test]
    fn recursive_parent_added_after_non_recursive_alias_watches_new_subdirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let child = root.join("child");
        let alias = tmp.path().join("alias");
        std::fs::create_dir_all(&child).unwrap();
        std::os::unix::fs::symlink(&child, &alias).unwrap();

        let (mut event_loop, rx) = test_event_loop_with_events();
        for path in [&child, &alias] {
            event_loop
                .add_watch(
                    WatchPath::new(path, None).unwrap(),
                    non_recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        }
        // The parent's walk must use `child` for events again, so new directories
        // inherit its recursive coverage instead of the alias's non-recursive mode.
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        let new_dir = child.join("new_dir");
        std::fs::create_dir(&new_dir).unwrap();
        event_loop.handle_inotify();

        let file = new_dir.join("file");
        std::fs::write(&file, b"content").unwrap();
        event_loop.handle_inotify();

        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        assert!(
            events
                .iter()
                .any(|event| event.kind.is_create() && event.paths == [file.clone()]),
            "the recursive parent must receive events from new subdirectories: {events:?}"
        );
    }

    #[test]
    fn watch_failure_after_a_directory_appears_is_reported() {
        use std::fs;

        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("root");
        let staging = tmpdir.path().join("staging");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(staging.join("readable")).unwrap();
        if !unwatchable_dir(&staging.join("unwatchable")) {
            return; // running as root, which can watch a directory it cannot read
        }

        let (tx, rx) = mpsc::channel();
        let mut watcher = INotifyWatcher::new(
            move |event| {
                let _ = tx.send(event);
            },
            Config::default(),
        )
        .unwrap();
        watcher.watch(&root, RecursiveMode::Recursive).unwrap();

        // Moved in whole, so the walk it triggers is certain to meet the unwatchable directory.
        let appearing = root.join("appearing");
        fs::rename(&staging, &appearing).unwrap();

        let reported = wait_for(&rx, || {}, Result::is_err);
        make_readable(&appearing.join("unwatchable"));
        let reported = reported
            .expect("expected the unwatchable directory to be reported")
            .unwrap_err();
        assert!(
            reported.paths.iter().any(|p| p.ends_with("unwatchable")),
            "expected the unwatchable directory to be named, got: {reported:?}"
        );

        // Its sibling is watched, so changes under it are still reported. The failure can reach
        // the handler before the walk reaches the sibling, so keep writing until it does.
        let file = appearing.join("readable").join("file");
        assert!(
            wait_for(
                &rx,
                || fs::write(&file, "x").unwrap(),
                |event| matches!(event, Ok(event) if event.paths.contains(&file))
            )
            .is_some(),
            "expected a change under the sibling directory to be reported"
        );
    }

    #[test]
    fn rewatching_same_path_replaces_recursive_state() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        std::fs::create_dir(&child).unwrap();

        let mut event_loop = test_event_loop();

        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch recursively");
        assert!(event_loop.watches.contains_key(&child));

        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("rewatch non-recursively");

        let watch = event_loop.watches.get(&root).expect("root watch");
        assert!(watch.metadata.is_user_watch);
        assert!(!watch.metadata.user_is_recursive);
        assert!(!watch.metadata.is_recursive);
        assert!(!event_loop.watches.contains_key(&child));
    }

    /// Log rotation: the watch has to follow the path, not stay on the renamed file.
    #[test]
    fn rewatching_a_replaced_file_watches_the_new_file() {
        let tmpdir = tempfile::tempdir().unwrap();
        let log = tmpdir.path().join("app.log");
        let rotated = tmpdir.path().join("app.log.1");
        std::fs::write(&log, b"old").unwrap();

        let (mut event_loop, rx) = test_event_loop_with_events();
        let watch = |event_loop: &mut EventLoop| {
            event_loop
                .add_watch(
                    WatchPath::new(&log, None).unwrap(),
                    non_recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        };
        watch(&mut event_loop);
        std::fs::rename(&log, &rotated).unwrap();
        std::fs::write(&log, b"new").unwrap();
        watch(&mut event_loop);
        assert_eq!(event_loop.paths.len(), 1);
        event_loop.handle_inotify();
        rx.try_iter().for_each(drop);

        std::fs::write(&rotated, b"rotated").unwrap();
        event_loop.handle_inotify();
        assert_eq!(rx.try_iter().count(), 0);

        std::fs::write(&log, b"current").unwrap();
        event_loop.handle_inotify();
        assert!(
            rx.try_iter()
                .map(Result::unwrap)
                .any(|event| event.kind.is_modify() && event.paths == [log.clone()])
        );
    }

    #[test]
    fn rewatching_a_replaced_directory_drops_the_watches_of_the_old_tree() {
        let tmpdir = tempfile::tempdir().unwrap();
        let logs = tmpdir.path().join("logs");
        std::fs::create_dir_all(logs.join("old")).unwrap();

        let mut event_loop = test_event_loop();
        let watch = |event_loop: &mut EventLoop| {
            event_loop
                .add_watch(
                    WatchPath::new(&logs, None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        };
        watch(&mut event_loop);
        std::fs::rename(&logs, tmpdir.path().join("logs.1")).unwrap();
        std::fs::create_dir_all(logs.join("new")).unwrap();
        watch(&mut event_loop);

        let mut watched: Vec<_> = event_loop.watches.keys().cloned().collect();
        watched.sort();
        assert_eq!(watched, [logs.clone(), logs.join("new")]);
        assert_eq!(event_loop.paths.len(), 2);
    }

    // https://github.com/notify-rs/notify/issues/1124
    #[test]
    fn a_watch_request_handles_the_queued_removal_of_a_replaced_directory_first() {
        for batch in [false, true] {
            let tmpdir = tempfile::tempdir().unwrap();
            let parent = tmpdir.path().to_path_buf();
            let dir = parent.join("dir");
            std::fs::create_dir(&dir).unwrap();

            let (mut event_loop, rx) = test_event_loop_with_events();
            watch(&mut event_loop, &parent, non_recursive_watch());
            watch(&mut event_loop, &dir, non_recursive_watch());

            std::fs::remove_dir(&dir).unwrap();
            std::fs::create_dir(&dir).unwrap();
            // The request arrives before the loop has read that the parent lost the old directory.
            if batch {
                let (tx, reply) = crate::unbounded();
                let op = crate::PathOp::watch_non_recursive(&dir);
                event_loop
                    .event_loop_tx
                    .send(super::EventLoopMsg::UpdatePaths(
                        vec![(op, Ok(dir.clone()))],
                        tx,
                    ))
                    .unwrap();
                event_loop.handle_messages();
                reply.recv().unwrap().unwrap();
            } else {
                let (tx, reply) = crate::unbounded();
                event_loop
                    .event_loop_tx
                    .send(super::EventLoopMsg::AddWatch(
                        WatchPath::new(&dir, None).unwrap(),
                        non_recursive_watch(),
                        tx,
                    ))
                    .unwrap();
                event_loop.handle_messages();
                reply.recv().unwrap().unwrap();
            }
            event_loop.handle_inotify();
            rx.try_iter().for_each(drop);

            let file = dir.join("file");
            std::fs::write(&file, "").unwrap();
            event_loop.handle_inotify();
            assert!(
                rx.try_iter()
                    .map(Result::unwrap)
                    .any(|event| event.kind.is_create() && event.paths == [file.clone()]),
                "batch: {batch}"
            );
        }
    }

    /// A walk reports the directories it could not watch and carries on, so watching the same
    /// path again is how the caller retries them.
    #[test]
    fn rewatching_adds_the_directories_an_earlier_walk_could_not_watch() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let locked = root.join("locked");
        if !unwatchable_dir(&locked) {
            return; // running as root, which can watch a directory it cannot read
        }

        let mut event_loop = test_event_loop();
        let watch = |event_loop: &mut EventLoop| {
            event_loop
                .add_watch(
                    WatchPath::new(&root, None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        };
        watch(&mut event_loop);
        assert!(!event_loop.watches.contains_key(&locked));
        let root_descriptor = event_loop.watches[&root].watch_descriptor.clone();

        make_readable(&locked);
        std::fs::create_dir(locked.join("inner")).unwrap();
        watch(&mut event_loop);

        assert!(event_loop.watches.contains_key(&locked));
        assert!(event_loop.watches.contains_key(&locked.join("inner")));
        assert_eq!(event_loop.watches[&root].watch_descriptor, root_descriptor);
    }

    /// Moving a path that is added again to the end of the paths of its descriptor would scan
    /// them, which takes quadratic time for thousands of links to one directory.
    #[test]
    fn rewatching_a_link_keeps_its_place_among_the_paths_of_its_descriptor() {
        let tmpdir = tempfile::tempdir().unwrap();
        let target = tmpdir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let links = ["first", "second"].map(|name| tmpdir.path().join(name));
        for link in &links {
            std::os::unix::fs::symlink(&target, link).unwrap();
        }

        let mut event_loop = test_event_loop();
        for link in links.iter().chain(&links[..1]) {
            event_loop
                .add_watch(
                    WatchPath::new(link, None).unwrap(),
                    non_recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
        }

        assert_eq!(event_loop.paths.len(), 1);
        assert_eq!(event_loop.paths.values().next().unwrap(), &links);
    }

    #[test]
    fn rewatching_child_preserves_recursive_parent_state() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        let grandchild = child.join("grandchild");
        std::fs::create_dir_all(&grandchild).unwrap();

        let (mut event_loop, rx) = test_event_loop_with_events();

        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch root recursively");
        event_loop
            .add_watch(
                WatchPath::new(&child, None).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("watch child non-recursively");
        event_loop
            .add_watch(
                WatchPath::from_parts(child.clone(), PathBuf::from("reported-child"), None),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("rewatch child non-recursively");

        let child_watch = event_loop.watches.get(&child).expect("child watch");
        assert!(child_watch.metadata.is_user_watch);
        assert!(!child_watch.metadata.user_is_recursive);
        assert!(child_watch.metadata.is_recursive);
        assert_eq!(
            child_watch.metadata.reported_path,
            PathBuf::from("reported-child")
        );

        let grandchild_watch = event_loop
            .watches
            .get(&grandchild)
            .expect("grandchild still covered by recursive parent");
        assert!(!grandchild_watch.metadata.is_user_watch);
        assert!(grandchild_watch.metadata.is_recursive);

        event_loop.handle_inotify();
        assert!(rx.try_iter().all(|event| !event.unwrap().kind.is_create()));
    }

    #[test]
    fn unwatching_a_child_restores_the_watches_of_the_recursive_watch_above_it() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        let grandchild = child.join("grandchild");
        let nested = grandchild.join("nested");
        std::fs::create_dir_all(&nested).unwrap();

        let mut event_loop = test_event_loop();
        let mut watch = |path: &Path, reported: &str, user_data| {
            event_loop
                .add_watch(
                    WatchPath::from_parts(path.to_path_buf(), reported.into(), Some(user_data)),
                    recursive_watch(),
                    true,
                    false,
                )
                .expect("watch recursively");
        };
        watch(&root, "reported-root", 1);
        watch(&child, "reported-child", 2);
        watch(&nested, "reported-nested", 3);

        event_loop.unwatch(child.clone()).expect("unwatch child");

        let watch = |path: &Path| {
            let metadata = &event_loop.watches[path].metadata;
            assert!(metadata.is_recursive);
            (
                metadata.is_user_watch,
                metadata.reported_path.clone(),
                metadata.user_data,
            )
        };
        assert_eq!(
            watch(&child),
            (false, PathBuf::from("reported-root/child"), Some(1))
        );
        assert_eq!(
            watch(&grandchild),
            (
                false,
                PathBuf::from("reported-root/child/grandchild"),
                Some(1)
            )
        );
        // A watch of the user below the unwatched path stays as the user asked for it.
        assert_eq!(
            watch(&nested),
            (true, PathBuf::from("reported-nested"), Some(3))
        );
    }

    #[test]
    fn unwatching_an_outer_watch_keeps_what_a_nested_recursive_watch_covers() {
        for outer_first in [true, false] {
            let tmpdir = tempfile::tempdir().unwrap();
            let outer = tmpdir.path().join("outer");
            let inner = outer.join("inner");
            let flat = inner.join("flat");
            std::fs::create_dir_all(&flat).unwrap();

            let (mut event_loop, rx) = test_event_loop_with_events();
            if outer_first {
                watch(&mut event_loop, &outer, recursive_watch());
            }
            watch(&mut event_loop, &inner, recursive_watch());
            watch(&mut event_loop, &flat, non_recursive_watch());
            if !outer_first {
                watch(&mut event_loop, &outer, recursive_watch());
            }
            event_loop.unwatch(outer).expect("unwatch outer");

            // `inner` still watches the directories that appear below `flat`.
            let new = flat.join("new");
            std::fs::create_dir(&new).unwrap();
            event_loop.handle_inotify();
            assert!(event_loop.watches.contains_key(&new));
            let file = new.join("file");
            std::fs::write(&file, "").unwrap();
            event_loop.handle_inotify();
            let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
            assert!(
                events
                    .iter()
                    .any(|event| event.kind.is_create() && event.paths == [file.clone()]),
                "{events:?}"
            );
        }
    }

    /// Nothing below a locked directory can be examined or watched again.
    #[test]
    fn unwatching_a_child_keeps_the_descriptors_of_the_recursive_watch_above_it() {
        use std::os::unix::fs::PermissionsExt;

        for follow_links in [false, true] {
            let tmpdir = tempfile::tempdir().unwrap();
            let root = tmpdir.path().to_path_buf();
            let locked = root.join("locked");
            let child = locked.join("child");
            let grandchild = child.join("grandchild");
            std::fs::create_dir_all(&grandchild).unwrap();

            let (mut event_loop, rx) = test_event_loop_with_events();
            event_loop.follow_links = follow_links;
            for path in [&root, &child] {
                event_loop
                    .add_watch(
                        WatchPath::new(path, None).unwrap(),
                        recursive_watch(),
                        true,
                        false,
                    )
                    .expect("watch recursively");
            }
            let descriptors = |event_loop: &EventLoop| {
                [&child, &grandchild].map(|path| event_loop.watches[path].watch_descriptor.clone())
            };
            let before = descriptors(&event_loop);

            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let result = event_loop.unwatch(child.clone());
            make_readable(&locked);
            result.expect("unwatch child");

            assert_eq!(descriptors(&event_loop), before);
            let file = grandchild.join("file");
            std::fs::write(&file, "").unwrap();
            event_loop.handle_inotify();
            let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
            let created = Event::new(EventKind::Create(CreateKind::File)).add_path(file);
            assert!(events.contains(&created), "{events:?}");

            // The child is no longer the path of a user watch, so only its parent reports its
            // removal.
            std::fs::remove_dir_all(&child).unwrap();
            event_loop.handle_inotify();
            let removed = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(child);
            let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
            assert_eq!(
                events.iter().filter(|event| **event == removed).count(),
                1,
                "{events:?}"
            );
        }
    }

    /// The walk of the root reports the link back to the root as a loop. The walk of the child
    /// can follow it, because the root is not above where that walk starts.
    #[test]
    fn unwatching_a_child_drops_the_links_that_loop_for_the_recursive_watch_above_it() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("root");
        let child = root.join("child");
        let sibling = root.join("sibling");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        std::os::unix::fs::symlink(&root, child.join("back")).unwrap();

        let (mut event_loop, rx) = test_event_loop_with_events();
        for path in [&root, &child] {
            event_loop
                .add_watch(
                    WatchPath::new(path, None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .expect("watch recursively");
        }
        assert!(event_loop.watches.contains_key(&child.join("back/sibling")));

        event_loop.unwatch(child.clone()).expect("unwatch child");

        assert!(!event_loop.watches[&child].metadata.is_user_watch);
        for path in ["back", "back/sibling"] {
            assert!(
                !event_loop.watches.contains_key(&child.join(path)),
                "{path}"
            );
        }
        event_loop.handle_inotify();
        rx.try_iter().for_each(drop);
        std::fs::write(sibling.join("file"), "").unwrap();
        event_loop.handle_inotify();
        let created: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.kind.is_create())
            .collect();
        assert_eq!(
            created,
            [Event::new(EventKind::Create(CreateKind::File)).add_path(sibling.join("file"))]
        );
    }

    #[test]
    fn unwatching_a_link_restores_only_what_the_recursive_watch_above_it_follows() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("root");
        let target = tmpdir.path().join("target");
        let link = root.join("link");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(target.join("nested")).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        for (follow_links, link_watch) in [
            // The watch of the link itself keeps the walk of the root from following it.
            (
                false,
                non_recursive_watch().with_dereference_symlinks(false),
            ),
            (true, non_recursive_watch().with_dereference_symlinks(false)),
            (false, recursive_watch()),
            (true, recursive_watch()),
        ] {
            let mut event_loop = test_event_loop();
            event_loop.follow_links = follow_links;
            for (path, config) in [(&root, recursive_watch()), (&link, link_watch)] {
                event_loop
                    .add_watch(WatchPath::new(path, None).unwrap(), config, true, false)
                    .expect("watch");
            }

            event_loop.unwatch(link.clone()).expect("unwatch link");

            for path in [link.clone(), link.join("nested")] {
                assert_eq!(event_loop.watches.contains_key(&path), follow_links);
            }
        }
    }

    #[test]
    fn nested_recursive_watch_keeps_its_spelling_under_an_outer_watch() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        let grandchild = child.join("grandchild");
        std::fs::create_dir_all(&grandchild).unwrap();

        let mut event_loop = test_event_loop();

        event_loop
            .add_watch(
                WatchPath::from_parts(child.clone(), PathBuf::from("reported-child"), None),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch child recursively under its own spelling");
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch root recursively");

        let reported = |event_loop: &EventLoop, path: &Path| {
            let watch = event_loop.watches.get(path).expect("watch");
            watch.metadata.reported_path.clone()
        };
        assert_eq!(reported(&event_loop, &root), root);
        assert_eq!(reported(&event_loop, &child), Path::new("reported-child"));
        assert_eq!(
            reported(&event_loop, &grandchild),
            Path::new("reported-child/grandchild")
        );

        event_loop
            .remove_watch(root.clone(), false)
            .expect("unwatch root");

        assert_eq!(
            reported(&event_loop, &grandchild),
            Path::new("reported-child/grandchild")
        );
    }

    #[test]
    fn late_create_event_keeps_the_spelling_of_a_watch_added_since() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        let grandchild = child.join("grandchild");

        let (mut event_loop, rx) = test_event_loop_with_events();
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch root recursively");
        std::fs::create_dir_all(&grandchild).unwrap();
        event_loop
            .add_watch(
                WatchPath::from_parts(child.clone(), PathBuf::from("reported-child"), None),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch child before its create event is handled");

        event_loop.handle_inotify();

        let watch = event_loop.watches.get(&grandchild).expect("grandchild");
        assert_eq!(
            watch.metadata.reported_path,
            Path::new("reported-child/grandchild")
        );
        let created: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.kind.is_create())
            .collect();
        assert_eq!(
            created,
            [Event::new(EventKind::Create(CreateKind::Folder)).add_path(child)]
        );
    }

    #[test]
    fn rewatching_carved_out_child_does_not_restore_parent_recursive_state() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        let grandchild = child.join("grandchild");
        std::fs::create_dir_all(&grandchild).unwrap();

        let mut event_loop = test_event_loop();

        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch root recursively");
        event_loop
            .remove_watch(child.clone(), false)
            .expect("carve out child");
        event_loop
            .add_watch(
                WatchPath::new(&child, None).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("watch child non-recursively");
        event_loop
            .add_watch(
                WatchPath::from_parts(child.clone(), PathBuf::from("reported-child"), None),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("rewatch child non-recursively");

        let child_watch = event_loop.watches.get(&child).expect("child watch");
        assert!(child_watch.metadata.is_user_watch);
        assert!(!child_watch.metadata.user_is_recursive);
        assert!(!child_watch.metadata.is_recursive);
        assert_eq!(
            child_watch.metadata.reported_path,
            PathBuf::from("reported-child")
        );
        assert!(!event_loop.watches.contains_key(&grandchild));
    }

    /// Runs manually.
    ///
    /// * Save actual value of the limit: `MAX_USER_WATCHES=$(sysctl -n fs.inotify.max_user_watches)`
    /// * Run the test.
    /// * Set the limit to 0: `sudo sysctl fs.inotify.max_user_watches=0` while test is running
    /// * Wait for the test to complete
    /// * Restore the limit `sudo sysctl fs.inotify.max_user_watches=$MAX_USER_WATCHES`
    #[test]
    #[ignore = "requires changing sysctl fs.inotify.max_user_watches while test is running"]
    fn recursive_watch_calls_handler_if_creating_a_file_raises_max_files_watch() {
        use std::time::Duration;

        let tmpdir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (proc_changed_tx, proc_changed_rx) = std::sync::mpsc::channel();
        let proc_path = Path::new("/proc/sys/fs/inotify/max_user_watches");
        let mut watcher = INotifyWatcher::new(
            move |result: Result<Event>| match result {
                Ok(event) => {
                    if event.paths.first().is_some_and(|path| path == proc_path) {
                        proc_changed_tx.send(()).unwrap();
                    }
                }
                Err(e) => tx.send(e).unwrap(),
            },
            Config::default(),
        )
        .unwrap();

        watcher
            .watch(tmpdir.path(), RecursiveMode::Recursive)
            .unwrap();
        watcher
            .watch(proc_path, RecursiveMode::NonRecursive)
            .unwrap();

        // give the time to set the limit
        proc_changed_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap();

        let child_dir = tmpdir.path().join("child");
        std::fs::create_dir(child_dir).unwrap();

        let result = rx.recv_timeout(Duration::from_millis(500));

        assert!(
            matches!(
                &result,
                Ok(Error {
                    kind: ErrorKind::MaxFilesWatch,
                    ..
                })
            ),
            "expected {:?}, found: {:#?}",
            ErrorKind::MaxFilesWatch,
            result
        );
    }

    /// https://github.com/notify-rs/notify/issues/678
    #[test]
    fn race_condition_on_unwatch_and_pending_events_with_deleted_descriptor() {
        let tmpdir = tempfile::tempdir().expect("tmpdir");
        let (tx, rx) = mpsc::channel();
        // Use CORE to exclude access events - the parallel threads opening files
        // would otherwise flood the queue with OPEN events causing Rescan
        let mut inotify = INotifyWatcher::new(
            move |e: Result<Event>| {
                let e = match e {
                    Ok(e) if e.paths.is_empty() => e,
                    Ok(_) | Err(_) => return,
                };
                let _ = tx.send(e);
            },
            Config::default().with_event_kinds(EventKindMask::CORE),
        )
        .expect("inotify creation");

        let dir_path = tmpdir.path();
        let file_path = dir_path.join("foo");
        std::fs::File::create(&file_path).unwrap();

        let stop = Arc::new(AtomicBool::new(false));

        let handles: Vec<_> = (0..available_parallelism().unwrap().get().max(4))
            .map(|_| {
                let file_path = file_path.clone();
                let stop = stop.clone();
                thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = std::fs::File::open(&file_path).unwrap();
                    }
                })
            })
            .collect();

        let non_recursive = RecursiveMode::NonRecursive;
        for _ in 0..(handles.len() * 4) {
            inotify.watch(dir_path, non_recursive).unwrap();
            inotify.unwatch(dir_path).unwrap();
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        handles
            .into_iter()
            .for_each(|handle| handle.join().ok().unwrap_or_default());

        drop(inotify);

        let events: Vec<_> = rx.into_iter().map(|e| format!("{e:?}")).collect();

        const LOG_LEN: usize = 10;
        let events_len = events.len();
        assert!(
            events.is_empty(),
            "expected no events without path, but got {events_len}. first 10: {:#?}",
            &events[..LOG_LEN.min(events_len)]
        );
    }

    /// https://github.com/notify-rs/notify/issues/709
    #[test]
    fn remove_a_subdir_in_a_recursively_watched_parent() {
        let tmpdir = tempfile::tempdir().expect("tmpdir");
        let subdirectory_path_1 = tmpdir.path().join("subdir");
        let subdirectory_path_2 = subdirectory_path_1.join("nested");
        std::fs::create_dir(&subdirectory_path_1).expect("unable to create a subdir");
        std::fs::create_dir(&subdirectory_path_2).expect("unable to create a nested dir");

        let mut watcher =
            INotifyWatcher::new(|_| (), Config::default()).expect("unable to create watcher");
        watcher
            .watch(tmpdir.path(), RecursiveMode::Recursive)
            .expect("unable to watch");
        std::fs::remove_dir_all(&subdirectory_path_1).expect("unable to remove a subdir");
        let unwatch_result = watcher.unwatch(tmpdir.path());

        assert!(
            matches!(unwatch_result, Ok(())),
            "error: {unwatch_result:#?}"
        );
    }

    // FIXME: FreeBSD 15.1 does not generate IN_IGNORED unless IN_DELETE_SELF was requested.
    // Remove this ignore once CI uses a release containing the fix:
    // https://cgit.freebsd.org/src/commit/?id=242c9c86c8cad6aa29bc1af9161d4f0eec45f29b
    #[cfg_attr(
        target_os = "freebsd",
        ignore = "FreeBSD 15.1 does not generate IN_IGNORED unconditionally"
    )]
    #[test]
    fn ignored_event_removes_watch_when_remove_events_are_filtered_out() {
        let tmpdir = tempfile::tempdir().expect("tmpdir");
        let root = tmpdir.path().to_path_buf();
        let child = root.join("child");
        std::fs::create_dir(&child).expect("create child");

        // Recursive setup still installs a watch for `child`, but the parent does not receive a
        // DELETE event with this mask. IGNORED is therefore the only cleanup signal and must be
        // handled independently of the user-visible event filter.
        let config = Config::default().with_event_kinds(EventKindMask::MODIFY_DATA);
        let mut event_loop = test_event_loop_with_config(&config);
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch recursively");

        let child_descriptor = event_loop
            .watches
            .get(&child)
            .expect("child watch")
            .watch_descriptor
            .clone();

        std::fs::remove_dir(&child).expect("remove child");
        event_loop.handle_inotify();

        assert!(event_loop.watches.contains_key(&root));
        assert!(
            !event_loop.watches.contains_key(&child),
            "IGNORED must remove the stale child watch"
        );
        assert!(
            !event_loop.paths.contains_key(&child_descriptor),
            "IGNORED must remove the stale descriptor-to-path mapping"
        );
    }

    #[test]
    fn duplicate_watch_removals_are_coalesced() {
        let tmpdir = tempfile::tempdir().expect("tmpdir");
        let path = tmpdir.path().to_path_buf();
        let mut event_loop = test_event_loop();
        event_loop
            .add_watch(
                WatchPath::new(&path, None).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("add_watch");

        // DELETE may queue a normal removal before DELETE_SELF or IGNORED confirms that the
        // kernel already removed the same descriptor. Keep one entry with the stronger mode.
        let mut queued = std::collections::BTreeMap::new();
        for removal in [
            super::WatchRemoval::WithOsCall,
            super::WatchRemoval::DescriptorAlreadyRemoved,
        ] {
            super::queue_watch_removal(&path, None, &event_loop.watches, &mut queued, removal);
        }

        assert_eq!(
            queued.into_iter().collect::<Vec<_>>(),
            vec![(path, super::WatchRemoval::DescriptorAlreadyRemoved)]
        );
    }

    #[test]
    fn deleting_parent_still_removes_live_moved_out_descendant_descriptor() {
        let tmpdir = tempfile::tempdir().expect("tmpdir");
        let root = tmpdir.path().join("root");
        let child = root.join("child");
        let moved_child = tmpdir.path().join("moved-child");
        std::fs::create_dir_all(&child).expect("create watched tree");

        // Excluding rename/remove events deliberately leaves the moved child's old path in the
        // recursive bookkeeping until deleting the root triggers descriptor cleanup. Unlike the
        // deleted root descriptor, the descriptor follows the moved child and remains live.
        let config = Config::default().with_event_kinds(EventKindMask::MODIFY_DATA);
        let mut event_loop = test_event_loop_with_config(&config);
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch recursively");

        let child_descriptor = event_loop
            .watches
            .get(&child)
            .expect("child watch")
            .watch_descriptor
            .clone();

        std::fs::rename(&child, &moved_child).expect("move child out of watched root");
        std::fs::remove_dir(&root).expect("remove watched root");
        event_loop.handle_inotify();

        assert!(event_loop.watches.is_empty());
        assert!(event_loop.paths.is_empty());

        // EINVAL here is expected because recursive cleanup should already have issued rm_watch
        // for the live moved-out descendant. Skipping every syscall for a deleted root would leak
        // that descriptor even though the local maps looked empty.
        let remove_result = event_loop
            .inotify
            .as_mut()
            .expect("inotify instance")
            .watches()
            .remove(child_descriptor);
        assert_eq!(
            remove_result.unwrap_err().raw_os_error(),
            Some(libc::EINVAL),
            "the moved-out descendant descriptor must already have been removed"
        );
    }

    #[test]
    fn unmount_event_maps_to_remove_other_with_unmount_info() {
        let path = PathBuf::from("/tmp/notify-unmount");
        let event = super::unmount_event(path.clone());

        assert_eq!(event.kind, EventKind::Remove(RemoveKind::Other));
        assert_eq!(event.paths, vec![path]);
        assert_eq!(event.info(), Some("unmount"));
    }

    #[test]
    fn descriptor_removed_cleanup_removes_internal_state() {
        let tmpdir = tempfile::tempdir().unwrap();
        let watched = tmpdir.path().join("watched");
        std::fs::create_dir(&watched).unwrap();

        let mut event_loop = test_event_loop();

        event_loop
            .add_watch(
                WatchPath::new(&watched, None).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .expect("add_watch");

        event_loop
            .remove_watch_without_root_os_call(watched.clone(), true)
            .expect("remove_watch_without_root_os_call");

        let result = event_loop.remove_watch(watched.clone(), false);
        assert!(
            matches!(
                result,
                Err(Error {
                    kind: ErrorKind::WatchNotFound,
                    ..
                })
            ),
            "expected WatchNotFound, got: {result:?}"
        );
    }

    #[test]
    fn create_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_all_events();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).create_file(),
            expected(&path).access_open_any(),
            expected(&path).access_close_write(),
        ]);
    }

    #[test]
    fn write_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_all_events();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        std::fs::write(&path, b"123").expect("write");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).access_open_any(),
            expected(&path).modify_data_any().multiple(),
            expected(&path).access_close_write(),
        ]);
    }

    #[test]
    fn chmod_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");
        let mut permissions = file.metadata().expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        file.set_permissions(permissions).expect("set_permissions");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([expected(&path).modify_meta_any()]);
    }

    #[test]
    fn rename_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path = tmpdir.path().join("renamed");

        std::fs::rename(&path, &new_path).expect("rename");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).rename_from(),
            expected(&new_path).rename_to(),
            expected([path, new_path]).rename_both(),
        ])
        .ensure_trackers_len(1);
    }

    #[test]
    fn delete_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::remove_file(&file).expect("remove");

        rx.wait_ordered_exact([expected(&file).remove_file()]);
    }

    #[test]
    fn delete_self_file() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        let file = tmpdir.path().join("file");
        std::fs::write(&file, "").expect("write");

        watcher.watch_nonrecursively(&file);

        std::fs::remove_file(&file).expect("remove");

        rx.wait_ordered_exact([
            expected(&file).modify_meta_any(),
            expected(&file).remove_file(),
        ]);
    }

    #[test]
    fn delete_self_dir() {
        let tmpdir = testdir();
        let dir = tmpdir.path().join("dir");
        std::fs::create_dir(&dir).expect("create");

        let (mut watcher, mut rx) = watcher();
        watcher.watch_nonrecursively(&dir);

        std::fs::remove_dir(&dir).expect("remove");

        rx.wait_unordered([expected(&dir).remove_folder()]);
    }

    #[test]
    fn non_recursive_directory_symlink_reports_target_events() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = channel_with_config::<INotifyWatcher>(
            ChannelConfig::default()
                .with_watcher_config(Config::default().with_follow_symlinks(false)),
        );
        let target = tmpdir.path().join("target");
        let link = tmpdir.path().join("link");
        std::fs::create_dir(&target).expect("create directory");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");
        watcher.watch_nonrecursively(&link);

        let child = target.join("child");
        let reported_child = link.join("child");
        std::fs::File::create_new(&child).expect("create child");
        rx.wait_ordered([expected(&reported_child).create_file()]);
        std::fs::remove_file(&child).expect("remove child");
        rx.wait_ordered([expected(&reported_child).remove_file()]);
        std::fs::remove_dir(&target).expect("remove directory");
        rx.wait_ordered([expected(&link).remove_folder()]);
    }

    #[test]
    fn non_recursive_file_symlink_reports_target_events() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = channel_with_config::<INotifyWatcher>(
            ChannelConfig::default()
                .with_watcher_config(Config::default().with_follow_symlinks(false)),
        );
        let target = tmpdir.path().join("target");
        let link = tmpdir.path().join("link");
        std::fs::write(&target, "").expect("create file");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");
        watcher.watch_nonrecursively(&link);

        std::fs::write(&target, "changed").expect("write file");
        rx.wait_ordered([expected(&link).modify_data_any()]);
        std::fs::remove_file(&target).expect("remove file");
        rx.wait_ordered([expected(&link).remove_file()]);
    }

    fn check_registration_with_bounded_event_handler(batch_size: Option<usize>) {
        let tmpdir = tempfile::tempdir().unwrap();
        let directories = if batch_size.is_some() { 1 } else { 9000 };
        for i in 0..directories {
            std::fs::create_dir(tmpdir.path().join(i.to_string())).unwrap();
        }
        let path = tmpdir.path().to_path_buf();
        let (events_tx, events_rx) = mpsc::sync_channel(1);
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut watcher = INotifyWatcher::new(
                move |event| {
                    let _ = events_tx.send(event);
                },
                Config::default(),
            )
            .unwrap();
            let result = if let Some(batch_size) = batch_size {
                let operations = (0..batch_size)
                    .map(|_| crate::PathOp::watch_recursive(&path))
                    .collect();
                watcher
                    .update_paths(operations)
                    .map_err(|error| error.source)
            } else {
                watcher.watch(&path, RecursiveMode::Recursive)
            };
            // Keep the watcher alive until the caller has received an event.
            finished_tx.send((result, watcher)).unwrap();
        });

        // The recursive scan produces access events without any concurrent file changes.
        // Wait for registration to finish before consuming events, as callers do at startup.
        let result = finished_rx.recv_timeout(Duration::from_secs(5));
        let event = events_rx.recv_timeout(Duration::from_secs(5));
        // Release a blocked handler before asserting, so a regression cannot hang the test.
        drop(events_rx);
        worker.join().unwrap();

        result
            .expect("registration must finish before events are consumed")
            .0
            .expect("watch paths");
        event
            .expect("deliver buffered event to the original handler")
            .expect("event without error");
    }

    #[test]
    fn batch_reply_precedes_bounded_event_delivery() {
        check_registration_with_bounded_event_handler(Some(1));
    }

    #[test]
    fn large_batch_reply_precedes_bounded_event_delivery() {
        check_registration_with_bounded_event_handler(Some(1025));
    }

    #[test]
    fn large_recursive_watch_reply_precedes_bounded_event_delivery() {
        check_registration_with_bounded_event_handler(None);
    }

    #[test]
    fn buffered_events_are_delivered_without_further_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut event_loop, rx) = test_event_loop_with_events();
        watch(&mut event_loop, tmp.path(), non_recursive_watch());
        std::fs::write(tmp.path().join("file"), b"content").unwrap();
        // As a large registration does, empty the kernel queue: nothing is left to poll.
        event_loop.buffer_inotify_events().unwrap();
        assert!(!event_loop.pending_events.is_empty());

        let channel = event_loop.event_loop_tx.clone();
        let waker = event_loop.event_loop_waker.clone();
        event_loop.run().expect("start event loop");
        let event = rx.recv_timeout(Duration::from_secs(2));
        channel.send(super::EventLoopMsg::Shutdown).unwrap();
        waker.wake().unwrap();
        assert_eq!(
            event.expect("buffered event").unwrap().kind,
            EventKind::Create(CreateKind::File)
        );
    }

    #[test]
    fn batch_reply_disconnect_does_not_report_unattempted_operations() {
        let poll = mio::Poll::new().expect("create poll");
        let (channel, requests) = mpsc::channel();
        let mut watcher = INotifyWatcher {
            channel,
            waker: Arc::new(
                mio::Waker::new(poll.registry(), super::MESSAGE).expect("create waker"),
            ),
        };
        let receiver = thread::spawn(move || {
            let Ok(super::EventLoopMsg::UpdatePaths(_, reply)) = requests.recv() else {
                panic!("expected batch request");
            };
            drop(reply);
            assert!(matches!(requests.recv(), Ok(super::EventLoopMsg::Shutdown)));
        });

        let result = watcher.update_paths(vec![
            crate::PathOp::watch_non_recursive("first"),
            crate::PathOp::watch_non_recursive("second"),
        ]);
        drop(watcher);
        receiver.join().expect("request receiver finished");

        let error = result.expect_err("batch reply was disconnected");
        assert!(error.origin.is_none());
        assert!(error.remaining.is_empty());
    }

    #[test]
    fn batch_watch_preserves_symlink_dereference_setting() {
        let tmpdir = testdir();
        let link = tmpdir.path().join("link");
        std::os::unix::fs::symlink(tmpdir.path().join("missing"), &link).expect("create symlink");
        let (mut watcher, mut rx) = watcher();

        let mut operations: Vec<_> = (0..2048)
            .map(|_| crate::PathOp::watch_non_recursive(tmpdir.path()))
            .collect();
        operations.push(crate::PathOp::Watch(
            link.clone(),
            non_recursive_watch().with_dereference_symlinks(false),
        ));
        watcher
            .watcher
            .update_paths(operations)
            .expect("watch dangling symlink without dereferencing it");
        std::fs::remove_file(&link).expect("remove symlink");
        rx.wait_ordered([expected(&link).remove_file()]);
    }

    #[test]
    fn create_write_overwrite() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_all_events();
        let overwritten_file = tmpdir.path().join("overwritten_file");
        let overwriting_file = tmpdir.path().join("overwriting_file");
        std::fs::write(&overwritten_file, "123").expect("write1");

        watcher.watch_nonrecursively(&tmpdir);

        std::fs::File::create(&overwriting_file).expect("create");
        std::fs::write(&overwriting_file, "321").expect("write2");
        std::fs::rename(&overwriting_file, &overwritten_file).expect("rename");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&overwriting_file).create_file(),
            expected(&overwriting_file).access_open_any(),
            expected(&overwriting_file).access_close_write(),
            expected(&overwriting_file).access_open_any(),
            expected(&overwriting_file).modify_data_any().multiple(),
            expected(&overwriting_file).access_close_write(),
            expected(&overwriting_file).rename_from(),
            expected(&overwritten_file).rename_to(),
            expected([overwriting_file, overwritten_file]).rename_both(),
        ])
        .ensure_trackers_len(1);
    }

    #[test]
    fn create_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([expected(&path).create_folder()]);
    }

    #[test]
    fn chmod_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);

        watcher.watch_recursively(&tmpdir);
        std::fs::set_permissions(&path, permissions).expect("set_permissions");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).access_open_any().optional(),
            expected(&path).modify_meta_any(),
            expected(&path).modify_meta_any(),
        ]);
    }

    #[test]
    fn rename_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);

        std::fs::rename(&path, &new_path).expect("rename");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).access_open_any().optional(),
            expected(&path).rename_from(),
            expected(&new_path).rename_to(),
            expected([path, new_path]).rename_both(),
        ])
        .ensure_trackers_len(1);
    }

    /// The parent reports the rename of a subdirectory. The subdirectory does not request
    /// IN_MOVE_SELF, so no rename_from without a tracker follows.
    #[test]
    fn rename_dir_is_reported_only_by_its_parent() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = channel_with_config::<INotifyWatcher>(
            ChannelConfig::default()
                .with_timeout(std::time::Duration::from_secs(1))
                .with_watcher_config(Config::default().with_event_kinds(EventKindMask::CORE)),
        );

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);

        std::fs::rename(&path, &new_path).expect("rename");

        rx.wait_ordered_exact([
            expected(&path).rename_from(),
            expected(&new_path).rename_to(),
            expected([path, new_path]).rename_both(),
        ])
        .ensure_trackers_len(1)
        .ensure_no_tail();
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
    }

    #[test]
    fn delete_dir() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::remove_dir(&path).expect("remove");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).access_open_any().optional(),
            expected(&path).remove_folder(),
        ]);
    }

    #[test]
    fn rename_dir_twice() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let new_path = tmpdir.path().join("new_path");
        let new_path2 = tmpdir.path().join("new_path2");
        std::fs::create_dir(&path).expect("create_dir");

        watcher.watch_recursively(&tmpdir);
        std::fs::rename(&path, &new_path).expect("rename");
        std::fs::rename(&new_path, &new_path2).expect("rename2");

        // Use wait_ordered (not _exact) because we may get extra events
        // due to directory traversal/rescan on rename
        rx.wait_ordered([
            expected(&path).access_open_any().optional(),
            expected(&path).rename_from(),
            expected(&new_path).rename_to(),
            expected([&path, &new_path]).rename_both(),
            expected(&new_path).access_open_any().optional(),
            expected(&new_path).rename_from(),
            expected(&new_path2).rename_to(),
            expected([&new_path, &new_path2]).rename_both(),
        ])
        .ensure_trackers_len(2);
    }

    #[test]
    fn move_out_of_watched_dir() {
        let tmpdir = testdir();
        let subdir = tmpdir.path().join("subdir");
        let (mut watcher, mut rx) = watcher();

        let path = subdir.join("entry");
        std::fs::create_dir_all(&subdir).expect("create_dir_all");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&subdir);
        let new_path = tmpdir.path().join("entry");

        std::fs::rename(&path, &new_path).expect("rename");

        // With ALL events, we may get Access events on the directory.
        // Skip Access events to find the rename event.
        let event = loop {
            let event = rx.recv();
            if !matches!(event.kind, EventKind::Access(_)) {
                break event;
            }
        };
        let tracker = event.attrs.tracker();
        assert_eq!(event, expected(&path).rename_from());
        assert!(tracker.is_some(), "tracker is none: {event:#?}");
    }

    #[test]
    fn create_write_write_rename_write_remove() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_all_events();

        let file1 = tmpdir.path().join("entry");
        let file2 = tmpdir.path().join("entry2");
        std::fs::File::create_new(&file2).expect("create file2");
        let new_path = tmpdir.path().join("renamed");

        watcher.watch_recursively(&tmpdir);
        std::fs::write(&file1, "123").expect("write 1");
        std::fs::write(&file2, "321").expect("write 2");
        std::fs::rename(&file1, &new_path).expect("rename");
        std::fs::write(&new_path, b"1").expect("write 3");
        std::fs::remove_file(&new_path).expect("remove");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&file1).create_file(),
            expected(&file1).access_open_any(),
            expected(&file1).modify_data_any().multiple(),
            expected(&file1).access_close_write(),
            expected(&file2).access_open_any(),
            expected(&file2).modify_data_any().multiple(),
            expected(&file2).access_close_write(),
            expected(&file1).access_open_any().optional(),
            expected(&file1).rename_from(),
            expected(&new_path).rename_to(),
            expected([&file1, &new_path]).rename_both(),
            expected(&new_path).access_open_any(),
            expected(&new_path).modify_data_any().multiple(),
            expected(&new_path).access_close_write(),
            expected(&new_path).remove_file(),
        ]);
    }

    #[test]
    fn rename_twice() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);
        let new_path1 = tmpdir.path().join("renamed1");
        let new_path2 = tmpdir.path().join("renamed2");

        std::fs::rename(&path, &new_path1).expect("rename1");
        std::fs::rename(&new_path1, &new_path2).expect("rename2");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).access_open_any().optional(),
            expected(&path).rename_from(),
            expected(&new_path1).rename_to(),
            expected([&path, &new_path1]).rename_both(),
            expected(&new_path1).access_open_any().optional(),
            expected(&new_path1).rename_from(),
            expected(&new_path2).rename_to(),
            expected([&new_path1, &new_path2]).rename_both(),
        ])
        .ensure_trackers_len(2);
    }

    #[test]
    fn set_file_mtime() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let path = tmpdir.path().join("entry");
        let file = std::fs::File::create_new(&path).expect("create");

        watcher.watch_recursively(&tmpdir);

        file.set_modified(
            std::time::SystemTime::now()
                .checked_sub(Duration::from_secs(60 * 60))
                .expect("time"),
        )
        .expect("set_time");

        // With ALL events, we may get Access events on the directory.
        // Skip Access events to find the modify event.
        let event = loop {
            let event = rx.recv();
            if !matches!(event.kind, EventKind::Access(_)) {
                break event;
            }
        };
        // Linux and FreeBSD classify this modification differently.
        assert_eq!(event, expected(&path).modify());
    }

    #[test]
    fn write_file_non_recursive_watch() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_all_events();

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        watcher.watch_nonrecursively(&path);

        std::fs::write(&path, b"123").expect("write");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&path).access_open_any(),
            expected(&path).modify_data_any().multiple(),
            expected(&path).access_close_write(),
        ]);
    }

    #[test]
    fn unwatching_a_child_keeps_the_recursive_watch_above_it() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_data_events();

        let subdir = tmpdir.path().join("subdir");
        std::fs::create_dir_all(subdir.join("nested")).expect("create");

        watcher.watch_recursively(&tmpdir);

        for (mode, name) in [
            (RecursiveMode::NonRecursive, "first"),
            (RecursiveMode::Recursive, "second"),
        ] {
            let file = subdir.join("nested").join(name);
            std::fs::write(&file, "").expect("write");
            watcher.watch(&subdir, mode);
            watcher.watcher.unwatch(&subdir).expect("unwatch");
            assert_eq!(
                watcher.watcher.watched_paths().expect("watched paths"),
                [WatchedPath::new(
                    tmpdir.path().to_path_buf(),
                    RecursiveMode::Recursive
                )]
            );

            std::fs::write(&file, "123").expect("write");

            // A late event for the file of the previous mode is not what this waits for.
            rx.wait_ordered([expected(&file).modify_data_any().multiple()]);
        }
    }

    #[test]
    fn unwatching_a_path_that_only_a_recursive_watch_covers_is_not_found() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_data_events();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        std::fs::create_dir(&subdir).expect("create");
        std::fs::write(&file, "").expect("write");

        watcher.watch_recursively(&tmpdir);

        let err = watcher.watcher.unwatch(&subdir).expect_err("unwatch");
        assert!(matches!(err.kind, ErrorKind::WatchNotFound), "{err:?}");
        assert_eq!(err.paths, [subdir]);

        std::fs::write(&file, "123").expect("write");

        rx.wait_ordered([expected(&file).modify_data_any().multiple()]);
    }

    #[test]
    fn write_to_a_hardlink_pointed_to_the_watched_file_triggers_an_event() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_all_events();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        let hardlink = tmpdir.path().join("hardlink");

        std::fs::create_dir(&subdir).expect("create");
        std::fs::write(&file, "").expect("file");
        std::fs::hard_link(&file, &hardlink).expect("hardlink");

        watcher.watch_nonrecursively(&file);

        std::fs::write(&hardlink, "123123").expect("write to the hard link");

        // Use wait_ordered (not _exact) because with ALL events we may get
        // directory access events that are timing-dependent
        rx.wait_ordered([
            expected(&file).access_open_any(),
            expected(&file).modify_data_any().multiple(),
            expected(&file).access_close_write(),
        ]);
    }

    // FreeBSD reports writes through any hard link to the watched inode.
    #[test]
    #[cfg(not(target_os = "freebsd"))]
    fn write_to_a_hardlink_pointed_to_the_file_in_the_watched_dir_doesnt_trigger_an_event() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher();

        let subdir = tmpdir.path().join("subdir");
        let file = subdir.join("file");
        let hardlink = tmpdir.path().join("hardlink");

        std::fs::create_dir(&subdir).expect("create");
        std::fs::write(&file, "").expect("file");
        std::fs::hard_link(&file, &hardlink).expect("hardlink");

        watcher.watch_nonrecursively(&subdir);

        std::fs::write(&hardlink, "123123").expect("write to the hard link");

        // With ALL events, we may get Access events on the watched directory.
        // Filter those out - we only care about non-Access events on the file.
        let events: Vec<_> = rx
            .iter()
            .filter(|e| !matches!(e.kind, EventKind::Access(_)))
            .collect();
        assert!(events.is_empty(), "unexpected events: {events:#?}");
    }

    #[test]
    fn recursive_creation() {
        let tmpdir = testdir();
        let nested1 = tmpdir.path().join("1");
        let nested2 = tmpdir.path().join("1/2");
        let nested3 = tmpdir.path().join("1/2/3");
        let nested4 = tmpdir.path().join("1/2/3/4");
        let nested5 = tmpdir.path().join("1/2/3/4/5");
        let nested6 = tmpdir.path().join("1/2/3/4/5/6");
        let nested7 = tmpdir.path().join("1/2/3/4/5/6/7");
        let nested8 = tmpdir.path().join("1/2/3/4/5/6/7/8");
        let nested9 = tmpdir.path().join("1/2/3/4/5/6/7/8/9");

        let (mut watcher, mut rx) = watcher();

        watcher.watch_recursively(&tmpdir);

        std::fs::create_dir_all(&nested9).expect("create_dir_all");
        rx.wait_ordered([
            expected(&nested1).create_folder(),
            expected(&nested2).create_folder(),
            expected(&nested3).create_folder(),
            expected(&nested4).create_folder(),
            expected(&nested5).create_folder(),
            expected(&nested6).create_folder(),
            expected(&nested7).create_folder(),
            expected(&nested8).create_folder(),
            expected(&nested9).create_folder(),
        ]);
    }

    #[test]
    fn recursive_creation_before_event_processing() {
        let tmpdir = testdir();
        let root = tmpdir.path();
        let reported = PathBuf::from("reported-root");
        let deepest = root.join("1/2/3");
        let reported_deepest = reported.join("1/2/3");
        let file = deepest.join("file");

        let (tx, rx) = mpsc::channel();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(
            inotify,
            Box::new(move |event: Result<Event>| {
                if event.as_ref().is_ok_and(|event| {
                    event.kind == EventKind::Create(CreateKind::Folder)
                        && event.paths == [reported_deepest.clone()]
                }) {
                    // A handler can write into a directory as soon as its synthesized event arrives.
                    std::fs::write(&file, b"content").unwrap();
                }
                tx.send(event).unwrap();
            }),
            &Config::default(),
        )
        .unwrap();
        event_loop
            .add_watch(
                WatchPath::from_parts(root.to_path_buf(), reported.clone(), None),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        // Finish creating the tree before handling the root's CREATE, so the descendants
        // have no native events. This also makes an exact count meaningful here.
        std::fs::create_dir_all(&deepest).unwrap();
        event_loop.handle_inotify();
        let created: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.kind.is_create())
            .collect();
        assert_eq!(
            created,
            ["1", "1/2", "1/2/3"].map(|path| {
                Event::new(EventKind::Create(CreateKind::Folder)).add_path(reported.join(path))
            })
        );

        event_loop.handle_inotify();
        let created: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.kind.is_create())
            .collect();
        assert_eq!(
            created,
            [
                Event::new(EventKind::Create(CreateKind::File))
                    .add_path(reported.join("1/2/3/file"))
            ]
        );
    }

    #[test]
    fn recursive_creation_and_move_in_same_batch() {
        for create_first in [true, false] {
            let tmpdir = testdir();
            let root = tmpdir.path().join("root");
            let staging = tmpdir.path().join("staging");
            let created = root.join("created");
            let moved = root.join("moved");
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir_all(staging.join("child/grandchild")).unwrap();

            let (mut event_loop, rx) = test_event_loop_with_events();
            event_loop
                .add_watch(
                    WatchPath::new(&root, None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();
            let create = || std::fs::create_dir_all(created.join("child/grandchild")).unwrap();
            let move_in = || std::fs::rename(&staging, &moved).unwrap();
            if create_first {
                create();
                move_in();
            } else {
                move_in();
                create();
            }

            event_loop.handle_inotify();
            let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
            let creations: Vec<_> = events
                .iter()
                .filter(|event| event.kind.is_create())
                .cloned()
                .collect();
            assert_eq!(
                creations,
                [
                    created.clone(),
                    created.join("child"),
                    created.join("child/grandchild")
                ]
                .map(|path| Event::new(EventKind::Create(CreateKind::Folder)).add_path(path))
            );
            assert!(events.iter().any(|event| {
                event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::To))
                    && event.paths == [moved.clone()]
            }));
            for path in [&created, &moved] {
                assert!(
                    event_loop
                        .watches
                        .contains_key(&path.join("child/grandchild"))
                );
            }
        }
    }

    #[test]
    fn non_recursive_creation_does_not_report_descendants() {
        let tmpdir = testdir();
        let (mut event_loop, rx) = test_event_loop_with_events();
        event_loop
            .add_watch(
                WatchPath::new(tmpdir.path(), None).unwrap(),
                non_recursive_watch(),
                true,
                false,
            )
            .unwrap();

        std::fs::create_dir_all(tmpdir.path().join("1/2/3")).unwrap();
        event_loop.handle_inotify();
        let created: Vec<_> = rx
            .try_iter()
            .map(Result::unwrap)
            .filter(|event| event.kind.is_create())
            .collect();
        assert_eq!(
            created,
            [Event::new(EventKind::Create(CreateKind::Folder)).add_path(tmpdir.path().join("1"))]
        );
        assert_eq!(event_loop.watches.len(), 1);
    }

    // ============================================================
    // EventKindMask filtering tests
    // ============================================================

    #[test]
    fn event_kind_mask_name_only_reports_child_renames() {
        for recursive_mode in [RecursiveMode::NonRecursive, RecursiveMode::Recursive] {
            for is_dir in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let from = tmp.path().join("from");
                let to = tmp.path().join("to");
                if is_dir {
                    std::fs::create_dir(&from).unwrap();
                } else {
                    std::fs::write(&from, b"content").unwrap();
                }
                let (tx, rx) = mpsc::channel();
                let config = Config::default().with_event_kinds(EventKindMask::MODIFY_NAME);
                let mut event_loop = EventLoop::new(
                    super::inotify_sys::Inotify::init().unwrap(),
                    Box::new(tx),
                    &config,
                )
                .unwrap();
                watch(
                    &mut event_loop,
                    tmp.path(),
                    WatchPathConfig::new(recursive_mode),
                );

                std::fs::rename(&from, &to).unwrap();
                event_loop.handle_inotify();
                let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
                assert_eq!(
                    events.len(),
                    3,
                    "{recursive_mode:?}, is_dir={is_dir}: {events:?}"
                );
                let tracker = events[0].tracker().expect("rename cookie");
                assert_eq!(
                    events,
                    [
                        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                            .add_path(from.clone())
                            .set_tracker(tracker),
                        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                            .add_path(to.clone())
                            .set_tracker(tracker),
                        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                            .add_path(from)
                            .add_path(to)
                            .set_tracker(tracker),
                    ]
                );
            }
        }
    }

    #[test]
    fn recursive_watch_removes_moved_out_subdirs_without_remove_mask() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let child = root.join("child");
        let moved = tmp.path().join("moved");
        std::fs::create_dir_all(child.join("nested")).unwrap();
        let (tx, rx) = mpsc::channel();
        let config = Config::default().with_event_kinds(EventKindMask::MODIFY_DATA);
        let mut event_loop = EventLoop::new(
            super::inotify_sys::Inotify::init().unwrap(),
            Box::new(tx),
            &config,
        )
        .unwrap();
        watch(&mut event_loop, &root, recursive_watch());

        std::fs::rename(&child, &moved).unwrap();
        event_loop.handle_inotify();
        assert_eq!(
            event_loop.watches.len(),
            1,
            "only the root should remain watched"
        );
        assert!(
            rx.try_iter().next().is_none(),
            "rename events must be filtered"
        );

        std::fs::write(moved.join("nested/file"), b"outside").unwrap();
        event_loop.handle_inotify();
        assert!(
            rx.try_iter().next().is_none(),
            "moved-out files must not be reported"
        );

        let file = root.join("file");
        std::fs::write(&file, b"inside").unwrap();
        event_loop.handle_inotify();
        assert_eq!(
            rx.try_iter().map(Result::unwrap).collect::<Vec<_>>(),
            [Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any))).add_path(file)]
        );
    }

    #[test]
    fn recursive_watch_does_not_overflow_on_its_own_access_events() {
        let tmp = tempfile::tempdir().unwrap();
        // A default Linux queue holds 16,384 events. Each child directory produces an
        // OPEN for itself and for its parent; ALL also produces both CLOSE_NOWRITEs.
        let directories = 9000;
        for i in 0..directories {
            std::fs::create_dir(tmp.path().join(i.to_string())).unwrap();
        }
        for mask in [Config::default().event_kinds(), EventKindMask::ALL] {
            let (tx, rx) = mpsc::channel();
            let mut event_loop = EventLoop::new(
                super::inotify_sys::Inotify::init().unwrap(),
                Box::new(tx),
                &Config::default().with_event_kinds(mask),
            )
            .unwrap();
            watch(&mut event_loop, tmp.path(), recursive_watch());
            event_loop.handle_inotify();
            let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
            let rescans = events.iter().filter(|event| event.need_rescan()).count();
            assert_eq!(rescans, 0, "the watch's own scan must not overflow");
            let opens = 2 * directories + 1;
            let expected = if mask == EventKindMask::ALL {
                2 * opens
            } else {
                opens
            };
            assert_eq!(events.len(), expected);
        }
    }

    /// Test that CORE config does not produce Access events.
    #[test]
    fn event_kind_mask_core_config_no_access_events() {
        let tmpdir = testdir();
        // Use explicit CORE mask to exclude access events
        let (mut watcher, mut rx) = channel_with_config::<INotifyWatcher>(
            ChannelConfig::default()
                .with_timeout(std::time::Duration::from_secs(1))
                .with_watcher_config(Config::default().with_event_kinds(EventKindMask::CORE)),
        );
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        // With CORE config, we should only get create event, no access events
        rx.wait_ordered_exact([expected(&path).create_file()])
            .ensure_no_tail();
    }

    /// Reading a file produces only Open by default; closing a writable file still reports Close(Write).
    #[test]
    fn event_kind_mask_default_config_preserves_v8_access_events() {
        let tmpdir = testdir();
        let path = tmpdir.path().join("entry");
        std::fs::write(&path, b"123").expect("write");
        let (mut watcher, mut rx) = channel_with_config::<INotifyWatcher>(
            ChannelConfig::default().with_timeout(std::time::Duration::from_secs(1)),
        );
        watcher.watch_nonrecursively(&tmpdir);

        std::fs::read(&path).expect("read");

        rx.wait_ordered_exact([expected(&path).access_open_any()])
            .ensure_no_tail();
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));

        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open for writing");
        rx.wait_ordered_exact([
            expected(&path).access_open_any(),
            expected(&path).access_close_write(),
        ])
        .ensure_no_tail();
    }

    /// Test that EventKindMask::ALL config produces Access events.
    #[test]
    fn event_kind_mask_all_config_produces_access_events() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_all_events();
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::File::create_new(&path).expect("create");

        // With ALL config, we should get create + access events
        // Use wait_ordered (not _exact) because we may get directory access events too
        rx.wait_ordered([
            expected(&path).create_file(),
            expected(&path).access_open_any(),
            expected(&path).access_close_write(),
        ]);
    }

    /// Test that CREATE | REMOVE only mask filters out Modify events.
    #[test]
    fn event_kind_mask_create_remove_only_no_modify() {
        let tmpdir = testdir();
        let mask = EventKindMask::CREATE | EventKindMask::REMOVE;
        let (mut watcher, mut rx) = channel_with_config::<INotifyWatcher>(
            ChannelConfig::default()
                .with_timeout(std::time::Duration::from_secs(1))
                .with_watcher_config(Config::default().with_event_kinds(mask)),
        );
        watcher.watch_recursively(&tmpdir);

        let path = tmpdir.path().join("entry");
        std::fs::write(&path, b"123").expect("write");

        // With CREATE | REMOVE mask, we should only get create event, no modify events
        rx.wait_ordered_exact([expected(&path).create_file()])
            .ensure_no_tail();
    }

    /// Test unit tests for event_kind_mask_to_watch_mask helper function.
    #[test]
    fn event_kind_mask_to_watch_mask_core() {
        use super::event_kind_mask_to_watch_mask;

        let mask = EventKindMask::CORE;
        let watch_mask = event_kind_mask_to_watch_mask(mask, false);

        // CORE includes CREATE, REMOVE, MODIFY_DATA, MODIFY_META, MODIFY_NAME
        assert!(watch_mask.intersects(WatchMask::CREATE));
        assert!(watch_mask.intersects(WatchMask::MOVED_TO));
        assert!(watch_mask.intersects(WatchMask::DELETE));
        assert!(watch_mask.intersects(WatchMask::MOVED_FROM));
        assert!(watch_mask.intersects(WatchMask::MODIFY));
        assert!(watch_mask.intersects(WatchMask::ATTRIB));
        // Only the path of a user watch requests MOVE_SELF
        assert!(!watch_mask.intersects(WatchMask::MOVE_SELF));

        // CORE does NOT include ACCESS (OPEN, CLOSE_WRITE, CLOSE_NOWRITE)
        // Note: CLOSE_WRITE generates Access events, not Modify events
        assert!(!watch_mask.intersects(WatchMask::OPEN));
        assert!(!watch_mask.intersects(WatchMask::CLOSE_WRITE));
        assert!(!watch_mask.intersects(WatchMask::CLOSE_NOWRITE));
    }

    #[test]
    fn event_kind_mask_to_watch_mask_all() {
        use super::event_kind_mask_to_watch_mask;

        let mask = EventKindMask::ALL;
        let watch_mask = event_kind_mask_to_watch_mask(mask, false);

        // ALL includes everything from CORE plus ACCESS
        assert!(watch_mask.intersects(WatchMask::OPEN));
        assert!(watch_mask.intersects(WatchMask::CLOSE_WRITE));
        assert!(watch_mask.intersects(WatchMask::CLOSE_NOWRITE));
    }

    #[test]
    fn event_kind_mask_to_watch_mask_empty() {
        use super::event_kind_mask_to_watch_mask;

        let mask = EventKindMask::empty();
        let watch_mask = event_kind_mask_to_watch_mask(mask, false);

        // Empty mask should produce empty watch mask
        assert!(watch_mask.is_empty());
    }

    #[test]
    fn event_kind_mask_to_watch_mask_access_only() {
        use super::event_kind_mask_to_watch_mask;

        // ACCESS_CLOSE only maps to CLOSE_WRITE (not CLOSE_NOWRITE)
        let mask = EventKindMask::ACCESS_OPEN | EventKindMask::ACCESS_CLOSE;
        let watch_mask = event_kind_mask_to_watch_mask(mask, false);

        assert!(watch_mask.intersects(WatchMask::OPEN));
        assert!(watch_mask.intersects(WatchMask::CLOSE_WRITE));
        assert!(!watch_mask.intersects(WatchMask::CLOSE_NOWRITE));

        // Should NOT have create/modify/remove
        assert!(!watch_mask.intersects(WatchMask::CREATE));
        assert!(!watch_mask.intersects(WatchMask::DELETE));
        assert!(!watch_mask.intersects(WatchMask::MODIFY));
        assert!(!watch_mask.intersects(WatchMask::ATTRIB));
    }

    #[test]
    fn event_kind_mask_to_watch_mask_all_access() {
        use super::event_kind_mask_to_watch_mask;

        // ALL_ACCESS includes OPEN, CLOSE_WRITE, and CLOSE_NOWRITE
        let mask = EventKindMask::ALL_ACCESS;
        let watch_mask = event_kind_mask_to_watch_mask(mask, false);

        assert!(watch_mask.intersects(WatchMask::OPEN));
        assert!(watch_mask.intersects(WatchMask::CLOSE_WRITE));
        assert!(watch_mask.intersects(WatchMask::CLOSE_NOWRITE));
    }

    #[test]
    fn event_kind_mask_to_watch_mask_recursive_tracks_directory_changes() {
        use super::event_kind_mask_to_watch_mask;

        // Recursive bookkeeping requires CREATE and both move events regardless of the mask.
        let watch_mask = event_kind_mask_to_watch_mask(EventKindMask::MODIFY_DATA, true);
        assert!(watch_mask.intersects(WatchMask::CREATE));
        assert!(watch_mask.intersects(WatchMask::MOVED_TO));
        assert!(watch_mask.intersects(WatchMask::MOVED_FROM));
        assert!(watch_mask.intersects(WatchMask::MODIFY));

        // An empty mask still maintains the recursive watches.
        let watch_mask = event_kind_mask_to_watch_mask(EventKindMask::empty(), true);
        assert!(watch_mask.intersects(WatchMask::CREATE));
        assert!(watch_mask.intersects(WatchMask::MOVED_TO));
        assert!(watch_mask.intersects(WatchMask::MOVED_FROM));
        assert!(!watch_mask.intersects(WatchMask::MODIFY));

        // Non-recursive mode does not include CREATE when not requested
        let watch_mask = event_kind_mask_to_watch_mask(EventKindMask::MODIFY_DATA, false);
        assert!(!watch_mask.intersects(WatchMask::CREATE));
        assert!(!watch_mask.intersects(WatchMask::MOVED_TO));
        assert!(!watch_mask.intersects(WatchMask::MOVED_FROM));
        assert!(watch_mask.intersects(WatchMask::MODIFY));
    }

    /// Recursive watches with MODIFY-only mask still track new subdirectories.
    #[test]
    fn recursive_watch_tracks_subdirs_without_create_mask() {
        let tmpdir = testdir();
        let (tx, rx) = mpsc::channel();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(
            inotify,
            Box::new(tx),
            &Config::default().with_event_kinds(EventKindMask::MODIFY_DATA),
        )
        .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(tmpdir.path(), None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .unwrap();

        let subdir = tmpdir.path().join("1/2/3");
        std::fs::create_dir_all(&subdir).unwrap();
        event_loop.handle_inotify();
        assert!(
            rx.try_iter().next().is_none(),
            "CREATE events must be filtered"
        );

        let file = subdir.join("file.txt");
        std::fs::write(&file, b"hello").unwrap();
        event_loop.handle_inotify();
        let events: Vec<_> = rx.try_iter().map(Result::unwrap).collect();
        assert_eq!(
            events,
            [Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any))).add_path(file)]
        );
    }

    /// A recursive watch resolves the path it walks, so the flag cannot silence it.
    #[test]
    fn recursive_watch_of_a_symlinked_dir_without_dereference_still_walks() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_data_events();
        let destination = tmpdir.path().join("destination");
        std::fs::create_dir(&destination).expect("create");
        let file = destination.join("file");
        std::fs::write(&file, "").expect("write");
        let link = tmpdir.path().join("link");
        std::os::unix::fs::symlink(&destination, &link).expect("symlink");

        watcher
            .watcher
            .watch_with(&link, recursive_watch().with_dereference_symlinks(false))
            .expect("watch link recursively");

        std::fs::write(&file, "123").expect("write");

        rx.wait_ordered([expected(link.join("file")).modify_data_any().multiple()]);
    }

    // Regression tests for https://github.com/notify-rs/notify/issues/255.
    #[test]
    fn watching_a_dangling_symlink_without_dereference() {
        let tmpdir = tempfile::tempdir().unwrap();
        let link = tmpdir.path().join("link");
        std::os::unix::fs::symlink(tmpdir.path().join("missing"), &link).unwrap();

        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(inotify, Box::new(|_| {}), &Config::default()).unwrap();

        event_loop
            .add_watch(
                WatchPath::new(&link, None).unwrap(),
                non_recursive_watch().with_dereference_symlinks(false),
                true,
                false,
            )
            .expect("watch dangling symlink");

        let watch = event_loop.watches.get(&link).expect("link watch");
        assert!(!watch.is_dir);
        assert!(!watch.dereference);
    }

    #[test]
    fn watching_a_dangling_symlink_with_dereference_is_not_found() {
        let tmpdir = tempfile::tempdir().unwrap();
        let link = tmpdir.path().join("link");
        std::os::unix::fs::symlink(tmpdir.path().join("missing"), &link).unwrap();

        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(inotify, Box::new(|_| {}), &Config::default()).unwrap();

        let result = event_loop.add_watch(
            WatchPath::new(&link, None).unwrap(),
            non_recursive_watch(),
            true,
            false,
        );

        assert!(matches!(
            result,
            Err(Error {
                kind: ErrorKind::PathNotFound,
                ..
            })
        ))
    }

    #[test]
    fn recursive_watch_of_a_symlink_to_a_file_still_follows_it() {
        let tmpdir = tempfile::tempdir().unwrap();
        let destination = tmpdir.path().join("destination");
        let link = tmpdir.path().join("link");
        std::fs::write(&destination, "").unwrap();
        std::os::unix::fs::symlink(&destination, &link).unwrap();

        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(inotify, Box::new(|_| {}), &Config::default()).unwrap();

        event_loop
            .add_watch(
                WatchPath::new(&link, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch link recursively");

        let watch = event_loop.watches.get(&link).expect("link watch");
        assert!(watch.dereference);
        assert!(!watch.watch_mask.intersects(super::RESOLUTION_FLAGS));
    }

    #[test]
    fn replacing_a_link_watch_updates_recursive_walk_exclusions() {
        for dereference in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::create_dir(outside.path().join("nested")).unwrap();
            let link = root.path().join("link");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            let mut event_loop = test_event_loop();

            // Replace the entry directly, without removing it first, as a walk can do.
            event_loop
                .add_single_watch(
                    WatchPath::new(&link, None).unwrap(),
                    false,
                    !dereference,
                    true,
                )
                .unwrap();
            event_loop
                .add_single_watch(
                    WatchPath::new(&link, None).unwrap(),
                    false,
                    dereference,
                    true,
                )
                .unwrap();
            event_loop
                .add_watch(
                    WatchPath::new(root.path(), None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();

            assert_eq!(
                event_loop.watches.contains_key(&link.join("nested")),
                dereference,
                "the walk must use the replacement watch's dereference setting"
            );
        }
    }

    #[test]
    fn removing_a_link_watch_allows_a_later_recursive_walk() {
        for clear_all in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::create_dir(outside.path().join("nested")).unwrap();
            let link = root.path().join("link");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            let mut event_loop = test_event_loop();
            event_loop
                .add_watch(
                    WatchPath::new(&link, None).unwrap(),
                    non_recursive_watch().with_dereference_symlinks(false),
                    true,
                    false,
                )
                .unwrap();
            if clear_all {
                event_loop.remove_all_watches().unwrap();
            } else {
                event_loop.remove_watch(link.clone(), false).unwrap();
            }
            event_loop
                .add_watch(
                    WatchPath::new(root.path(), None).unwrap(),
                    recursive_watch(),
                    true,
                    false,
                )
                .unwrap();

            assert!(
                event_loop.watches.contains_key(&link.join("nested")),
                "the removed watch must no longer exclude the link (clear_all={clear_all})"
            );
        }
    }

    #[test]
    fn a_recursive_walk_stops_at_an_explicit_non_dereferenced_link() {
        let tmpdir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let destination = outside.path().join("destination");
        let nested = destination.join("nested");
        let link = root.join("link");
        std::fs::create_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&destination, &link).unwrap();

        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(inotify, Box::new(|_| {}), &Config::default()).unwrap();

        event_loop
            .add_watch(
                WatchPath::new(&link, None).unwrap(),
                non_recursive_watch().with_dereference_symlinks(false),
                true,
                false,
            )
            .expect("watch link");
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch root recursively");

        let watch = event_loop.watches.get(&link).expect("link watch");
        assert!(!watch.dereference);
        assert!(watch.metadata.is_user_watch);
        assert!(
            !event_loop.watches.contains_key(&link.join("nested")),
            "the recursive walk crossed an explicit non-dereferenced link"
        );
    }

    #[test]
    fn recursive_watch_does_not_report_errors_for_an_explicit_non_dereferenced_link() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().to_path_buf();
        let link = root.join("loop");
        std::os::unix::fs::symlink(".", &link).unwrap();

        let (tx, rx) = mpsc::channel::<Result<Event>>();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(inotify, Box::new(tx), &Config::default()).unwrap();

        event_loop
            .add_watch(
                WatchPath::new(&link, None).unwrap(),
                non_recursive_watch().with_dereference_symlinks(false),
                true,
                false,
            )
            .expect("watch link itself");
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch root recursively");

        assert!(event_loop.watches.contains_key(&root));
        let watch = event_loop.watches.get(&link).expect("link remains watched");
        assert!(!watch.dereference);

        // The walk reports errors synchronously from add_watch.
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert!(
            errors.is_empty(),
            "the excluded link must not produce walk errors: {errors:?}"
        );
    }

    #[test]
    fn recursive_watch_only_reports_unreadable_links_that_are_not_excluded() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("root");
        let destination = tmpdir.path().join("unreadable");
        std::fs::create_dir(&root).unwrap();
        if !unwatchable_dir(&destination) {
            return;
        }
        let excluded = root.join("excluded");
        let included = root.join("included");
        std::os::unix::fs::symlink(&destination, &excluded).unwrap();
        std::os::unix::fs::symlink(&destination, &included).unwrap();

        let (tx, rx) = mpsc::channel::<Result<Event>>();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(inotify, Box::new(tx), &Config::default()).unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&excluded, None).unwrap(),
                non_recursive_watch().with_dereference_symlinks(false),
                true,
                false,
            )
            .expect("watch excluded link itself");

        let result = event_loop.add_watch(
            WatchPath::new(&root, None).unwrap(),
            recursive_watch(),
            true,
            false,
        );
        make_readable(&destination);
        result.expect("watch root recursively");

        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert_eq!(errors.len(), 1, "unexpected walk errors: {errors:?}");
        assert_eq!(errors[0].paths, [included]);
        assert!(matches!(
            &errors[0].kind,
            ErrorKind::Io(err) if err.kind() == std::io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn recursive_watch_follows_only_root_symlink_when_follow_symlinks_is_disabled() {
        let tmpdir = tempfile::tempdir().unwrap();
        let destination = tmpdir.path().join("destination");
        std::fs::create_dir_all(destination.join("child")).unwrap();
        std::os::unix::fs::symlink("child", destination.join("alias")).unwrap();
        std::os::unix::fs::symlink(".", destination.join("loop")).unwrap();
        let root = tmpdir.path().join("root");
        std::os::unix::fs::symlink(&destination, &root).unwrap();

        let (tx, rx) = mpsc::channel::<Result<Event>>();
        let inotify = super::inotify_sys::Inotify::init().unwrap();
        let mut event_loop = EventLoop::new(
            inotify,
            Box::new(tx),
            &Config::default().with_follow_symlinks(false),
        )
        .unwrap();
        event_loop
            .add_watch(
                WatchPath::new(&root, None).unwrap(),
                recursive_watch(),
                true,
                false,
            )
            .expect("watch root recursively");

        assert_eq!(event_loop.watches.len(), 2);
        assert!(event_loop.watches[&root].metadata.is_user_watch);
        assert!(event_loop.watches.contains_key(&root.join("child")));
        let errors: Vec<_> = rx.try_iter().filter_map(Result::err).collect();
        assert!(errors.is_empty(), "unexpected walk errors: {errors:?}");
    }

    #[test]
    fn watch_with_dereference_disabled_reports_the_link_not_its_destination() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_data_events();
        let destination = tmpdir.path().join("destination");
        let link = tmpdir.path().join("link");
        std::fs::write(&destination, "").expect("write");
        std::os::unix::fs::symlink(&destination, &link).expect("symlink");

        watcher
            .watcher
            .watch_with(
                &link,
                non_recursive_watch().with_dereference_symlinks(false),
            )
            .expect("watch link");
        watcher.watch_nonrecursively(&destination);

        std::fs::write(&destination, "123").expect("write");

        rx.wait_ordered_exact([expected(&destination).modify_data_any().multiple()]);
    }

    /// Taking a watch off a link must not drop an ancestor's coverage of the destination.
    #[test]
    fn watching_a_link_itself_keeps_the_ancestors_recursive_coverage() {
        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_data_events();
        let destination = tmpdir.path().join("destination");
        std::fs::create_dir(&destination).expect("create");
        let file = destination.join("file");
        std::fs::write(&file, "").expect("write");
        let link = tmpdir.path().join("link");
        std::os::unix::fs::symlink(&destination, &link).expect("symlink");

        watcher.watch_nonrecursively(&link);
        watcher.watch_recursively(tmpdir.path());
        watcher
            .watcher
            .watch_with(
                &link,
                non_recursive_watch().with_dereference_symlinks(false),
            )
            .expect("watch the link itself");

        std::fs::write(&file, "123").expect("write");

        let reported: std::collections::HashSet<_> =
            rx.iter().flat_map(|event| event.paths).collect();
        assert_eq!(
            reported,
            std::collections::HashSet::from([file]),
            "the ancestor recursive watch must keep reporting the destination by its real path"
        );
    }

    /// It does drop it when the link is the only way the tree reaches the destination.
    #[test]
    fn watching_a_link_itself_drops_a_destination_reached_only_through_it() {
        let outside = testdir();
        let destination = outside.path().join("destination");
        let nested = destination.join("nested");
        std::fs::create_dir_all(&nested).expect("create");
        let file = nested.join("file");
        std::fs::write(&file, "").expect("write");

        let tmpdir = testdir();
        let (mut watcher, mut rx) = watcher_with_data_events();
        let link = tmpdir.path().join("link");
        std::os::unix::fs::symlink(&destination, &link).expect("symlink");

        watcher.watch_recursively(tmpdir.path());
        watcher
            .watcher
            .watch_with(
                &link,
                non_recursive_watch().with_dereference_symlinks(false),
            )
            .expect("watch the link itself");

        std::fs::write(&file, "123").expect("write");

        let reported: Vec<_> = rx.iter().flat_map(|event| event.paths).collect();
        assert!(
            reported.is_empty(),
            "the destination is still reported after the caller asked not to follow the link: \
             {reported:?}"
        );
    }
}
