//! Event source for changes to files and directories.
//!
//! # Recursive source filtering
//!
//! Watchexec does its own recursive traversal, using non-recursive watches on supported backends
//! and filtering the watch tree from the [`Filterer`] implementation.
//!
//! Watched paths are themselves never filtered.
//!
//! Watch and scan failures are reported while traversal continues with independent paths,
//! rebuilding the watcher from known registrations when a failed operation may have changed backend
//! state.
//!
//! `FSEvents` has no option to watch non-recursively, but also watches an entire tree directly, so
//! we don't try to do source subtree filtering; filtering is covered at event-level.
//!
//! If Notify recommends Kqueue, Watchexec uses Poll instead.

mod backend;
mod recursor;
#[cfg(feature = "watchman")]
mod watchman;

use std::{
	collections::{hash_map::RandomState, HashMap, HashSet, VecDeque},
	fs::metadata,
	hash::BuildHasher,
	mem::take,
	path::PathBuf,
	sync::{
		atomic::{AtomicU64, Ordering},
		Arc, Mutex,
	},
	time::Duration,
};

use async_priority_channel as priority;
use normalize_path::NormalizePath;
use notify::{
	event::{CreateKind, ModifyKind, RemoveKind, RenameMode},
	EventKind,
};
use tokio::sync::mpsc;
use tracing::{debug, trace};
use watchexec_events::{Event, FileType, Priority, Source, Tag};

use crate::{
	error::{CriticalError, FsWatcherError, RuntimeError},
	filter::Filterer,
	Config,
};

use self::{
	backend::{classify_resource_error, create_notify, Backend, WatcherOptions},
	recursor::{FsScanner, Recursor},
};

// re-export for compatibility, until next major version
pub use crate::WatchedPath;

/// What kind of filesystem watcher to use.
///
/// For now only native and poll watchers are supported. In the future there may be additional
/// watchers available on some platforms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Watcher {
	/// The Notify-recommended watcher on the platform.
	///
	/// For platforms Notify supports, that's a [native implementation][notify::RecommendedWatcher],
	/// for others it's polling with a default interval.
	///
	/// If Notify recommends Kqueue, Watchexec uses Poll instead.
	#[default]
	Native,

	/// Notify’s [poll watcher][notify::PollWatcher] with a custom interval.
	Poll(Duration),

	/// Ask a [Watchman](https://facebook.github.io/watchman/) server, which is started if needed.
	///
	/// Its events don't tell renames from other changes. Directories are not pruned with
	/// [`Filterer::check_dir`], as other programs may share the same watches: use Watchman's own
	/// configuration for that.
	#[cfg(feature = "watchman")]
	Watchman,
}

impl Watcher {
	fn create(
		self,
		options: WatcherOptions,
		f: impl notify::EventHandler,
	) -> Result<Box<dyn Backend>, CriticalError> {
		create_notify(self, options, f).map_err(|error| CriticalError::FsWatcherInit {
			kind: self,
			err: match classify_resource_error(&error) {
				Some(resource) => resource.into_fs_error(error),
				None => FsWatcherError::Create(error),
			},
		})
	}

	fn backend_kind(self) -> notify::WatcherKind {
		self.backend_kind_for(<notify::RecommendedWatcher as notify::Watcher>::kind())
	}

	const fn backend_kind_for(self, recommended: notify::WatcherKind) -> notify::WatcherKind {
		match self {
			Self::Native => match recommended {
				notify::WatcherKind::Kqueue => notify::WatcherKind::PollWatcher,
				_ => recommended,
			},
			Self::Poll(_) => notify::WatcherKind::PollWatcher,
			// Not one of Notify's, and it handles recursion by itself.
			#[cfg(feature = "watchman")]
			Self::Watchman => notify::WatcherKind::NullWatcher,
		}
	}

	fn recursion_strategy(self) -> RecursionStrategy {
		recursion_strategy(self.backend_kind())
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecursionStrategy {
	PerDirectory,
	RecursiveRoots,
	NotifyOwned,
}

impl RecursionStrategy {
	const fn owns_logical_tree(self) -> bool {
		matches!(self, Self::PerDirectory | Self::RecursiveRoots)
	}
}

const fn recursion_strategy(kind: notify::WatcherKind) -> RecursionStrategy {
	match kind {
		notify::WatcherKind::Inotify
		| notify::WatcherKind::ReadDirectoryChangesWatcher
		| notify::WatcherKind::PollWatcher => RecursionStrategy::PerDirectory,
		notify::WatcherKind::Fsevent => RecursionStrategy::RecursiveRoots,
		_ => RecursionStrategy::NotifyOwned,
	}
}

const fn strategy_requires_recreation(
	strategy: RecursionStrategy,
	roots_changed: bool,
	needs_retry: bool,
) -> bool {
	match strategy {
		RecursionStrategy::PerDirectory => false,
		// Keep the watcher when the roots change: a new one would start from now, and lose the
		// events that the previous one had yet to deliver for the roots which stay.
		RecursionStrategy::RecursiveRoots => needs_retry,
		RecursionStrategy::NotifyOwned => roots_changed || needs_retry,
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Topology {
	Create(PathBuf),
	Remove(PathBuf),
	Rename { from: PathBuf, to: PathBuf },
	Ambiguous(PathBuf),
	Metadata(PathBuf),
	Rescan,
}

#[derive(Debug)]
enum ControlMessage {
	Topology {
		generation: u64,
		sequence: u64,
		changes: Vec<Topology>,
	},
	Error {
		watcher: Watcher,
		error: notify::Error,
	},
}

#[derive(Debug)]
struct OrdinaryMessage {
	generation: u64,
	topology_sequence: u64,
	event: notify::Event,
}

/// How many events the worker takes from the callback before it does something else.
const MAX_RECEIVED_AT_ONCE: usize = 1024;

/// The events which arrived but haven't been handled yet.
///
/// Only the latest event of each kind is kept for each set of paths, so the size is limited by how
/// many paths change and not by how often they do.
#[derive(Default)]
struct Backlog {
	/// In order of arrival. The ones that a later event replaced are `None`.
	messages: VecDeque<Option<OrdinaryMessage>>,
	/// How many of `messages` are `None`.
	replaced: usize,
	/// How many were removed from the front of `messages`.
	removed: u64,
	/// The position of the latest message for each kind and set of paths, counted from the first
	/// that was ever added. It's by their hash, as storing the paths again takes far more memory.
	latest: HashMap<u64, u64>,
	hasher: RandomState,
}

impl Backlog {
	fn hash(&self, message: &OrdinaryMessage) -> u64 {
		self.hasher
			.hash_one((&message.event.kind, &message.event.paths))
	}

	fn push(&mut self, message: OrdinaryMessage) {
		let position = self.removed + self.messages.len() as u64;
		let hash = self.hash(&message);
		if let Some(previous) = self.latest.insert(hash, position) {
			let index = usize::try_from(previous - self.removed).expect("an index of messages");
			let slot = &mut self.messages[index];
			// Different events can have the same hash.
			if slot.as_ref().is_some_and(|previous| {
				previous.event.kind == message.event.kind
					&& previous.event.paths == message.event.paths
			}) {
				*slot = None;
				self.replaced += 1;
			}
		}
		self.messages.push_back(Some(message));
		if self.replaced > 64 && self.replaced > self.messages.len() / 2 {
			self.compact();
		}
	}

	fn compact(&mut self) {
		let messages = take(self).messages;
		for message in messages.into_iter().flatten() {
			self.push(message);
		}
	}

	fn pop(&mut self) -> Option<OrdinaryMessage> {
		while let Some(message) = self.messages.pop_front() {
			let position = self.removed;
			self.removed += 1;
			let Some(message) = message else {
				self.replaced -= 1;
				continue;
			};
			let hash = self.hash(&message);
			if self.latest.get(&hash) == Some(&position) {
				self.latest.remove(&hash);
			}
			if self.messages.is_empty() {
				// Also release the memory that a large burst needed.
				*self = Self::default();
			}
			return Some(message);
		}
		None
	}
}

#[derive(Default)]
struct CallbackFence {
	generation: AtomicU64,
	topology_enqueued: AtomicU64,
	serial: Mutex<()>,
}

#[derive(Clone, Copy, Debug)]
struct PendingReady {
	topology_fence: Option<u64>,
}

fn dispatch_callback_event(
	generation: u64,
	watcher: Watcher,
	control: &mpsc::UnboundedSender<ControlMessage>,
	ordinary: &mpsc::UnboundedSender<OrdinaryMessage>,
	callback_fence: &CallbackFence,
	event: Result<notify::Event, notify::Error>,
) {
	if callback_fence.generation.load(Ordering::Acquire) != generation {
		return;
	}
	trace!(?event, "receiving possible event from watcher");
	let changes = if watcher.recursion_strategy().owns_logical_tree() {
		event.as_ref().ok().map(topology_messages)
	} else {
		None
	};
	let Ok(_serial) = callback_fence.serial.lock() else {
		return;
	};
	if callback_fence.generation.load(Ordering::Acquire) != generation {
		return;
	}

	match event {
		Ok(event) => {
			let changes = changes.unwrap_or_default();
			let topology_sequence = if changes.is_empty() {
				callback_fence.topology_enqueued.load(Ordering::Acquire)
			} else {
				let sequence = callback_fence
					.topology_enqueued
					.fetch_add(1, Ordering::AcqRel)
					.wrapping_add(1);
				if control
					.send(ControlMessage::Topology {
						generation,
						sequence,
						changes,
					})
					.is_err()
				{
					return;
				}
				sequence
			};
			// Only queue the event. The kernel's queue overflows if the callback is slow, which
			// loses events, so the worker does everything else.
			let _ = ordinary.send(OrdinaryMessage {
				generation,
				topology_sequence,
				event,
			});
		}
		Err(error) => {
			let _ = control.send(ControlMessage::Error { watcher, error });
		}
	}
}

struct AppliedConfig {
	pathset: HashSet<WatchedPath>,
	watcher: Watcher,
	options: WatcherOptions,
	filter: Arc<dyn Filterer>,
}

struct WorkerState {
	recursor: Option<Recursor>,
	applied: Option<AppliedConfig>,
	generation: u64,
	cwd: PathBuf,
	control: mpsc::UnboundedSender<ControlMessage>,
	ordinary: mpsc::UnboundedSender<OrdinaryMessage>,
	callback_fence: Arc<CallbackFence>,
	events: priority::Sender<Event, Priority>,
	/// The next event to send, if the events channel was full.
	undelivered: Option<Event>,
	/// See [`Config::fs_every_event`].
	every_event: bool,
	processed_topology: u64,
	retained_generations: HashSet<u64>,
	pending_ready: Option<PendingReady>,
	initial_paths: Option<std::collections::BTreeSet<PathBuf>>,
}

impl WorkerState {
	fn new(
		cwd: PathBuf,
		control: mpsc::UnboundedSender<ControlMessage>,
		ordinary: mpsc::UnboundedSender<OrdinaryMessage>,
		callback_fence: Arc<CallbackFence>,
		events: priority::Sender<Event, Priority>,
	) -> Self {
		Self {
			recursor: None,
			applied: None,
			generation: 0,
			cwd,
			control,
			ordinary,
			callback_fence,
			events,
			undelivered: None,
			every_event: true,
			processed_topology: 0,
			retained_generations: HashSet::new(),
			pending_ready: None,
			initial_paths: None,
		}
	}

	fn apply_config(&mut self, config: &Config) -> Result<(), CriticalError> {
		self.every_event = config.fs_every_event.get();
		let pathset = config.pathset.get();
		let normalized_pathset: HashSet<_> = pathset
			.iter()
			.map(|path| WatchedPath {
				path: if path.path.is_absolute() {
					path.path.normalize()
				} else {
					self.cwd.join(&path.path).normalize()
				},
				recursive: path.recursive,
			})
			.collect();
		let watcher = config.file_watcher.get();
		let strategy = watcher.recursion_strategy();
		let options = WatcherOptions {
			follow_symlinks: config.follow_symlinks.get(),
			access_events: config.fs_access_events.get(),
		};
		let filter = config.filterer.snapshot();

		let roots_changed = self
			.applied
			.as_ref()
			.map_or(true, |applied| applied.pathset != normalized_pathset);
		let filter_changed = self
			.applied
			.as_ref()
			.map_or(true, |applied| !Arc::ptr_eq(&applied.filter, &filter));
		let watcher_changed = self
			.applied
			.as_ref()
			.map_or(true, |applied| applied.watcher != watcher);
		let options_changed = self
			.applied
			.as_ref()
			.map_or(true, |applied| applied.options != options);
		let configuration_changed =
			roots_changed || filter_changed || watcher_changed || options_changed;
		if configuration_changed {
			self.retained_generations.clear();
		}
		let needs_retry = self.recursor.as_ref().map_or(false, Recursor::needs_retry);
		let recreate = self.applied.is_none()
			|| watcher_changed
			|| options_changed
			|| strategy_requires_recreation(strategy, roots_changed, needs_retry);

		self.applied = Some(AppliedConfig {
			pathset: normalized_pathset,
			watcher,
			options,
			filter: filter.clone(),
		});

		if pathset.is_empty() {
			let was_active = self.recursor.take().is_some();
			if was_active {
				trace!("no more watched paths, dropping watcher");
			} else {
				trace!("no watched paths, no watcher needed");
			}
			self.bump_generation();
			return Ok(());
		}

		if recreate || self.recursor.is_none() {
			debug!(kind=?watcher, ?options, "creating new watcher");
			if !configuration_changed && self.recursor.is_some() {
				// Recreating for a retry does not invalidate events already accepted
				// under the unchanged configuration.
				self.retained_generations.insert(self.generation);
			}
			// Release the old backend before creating the replacement, especially
			// when watcher handles themselves are the exhausted resource.
			self.recursor.take();
			let backend = self.create_backend(watcher, options)?;
			let mut recursor = Recursor::new(
				backend,
				Box::new(FsScanner),
				watcher,
				watcher.backend_kind(),
				options.follow_symlinks,
				self.cwd.clone(),
				filter.clone(),
			);
			recursor.set_collect_initial_paths(self.initial_paths.is_some());
			recursor.reconcile(&pathset, filter);
			self.recursor = Some(recursor);
		} else if strategy.owns_logical_tree() && (roots_changed || filter_changed || needs_retry) {
			trace!(
				roots_changed,
				filter_changed,
				"reconciling filesystem sources"
			);
			if let Some(recursor) = self.recursor.as_mut() {
				recursor.reconcile(&pathset, filter);
			}
		}

		Ok(())
	}

	fn request_ready(&mut self, revision: u64) {
		if revision > 0 {
			self.pending_ready = Some(PendingReady {
				topology_fence: None,
			});
		}
	}

	fn finish_initial_paths(&mut self, config: &Config) {
		if let Some(paths) = self.initial_paths.take() {
			if let Some(recursor) = self.recursor.as_mut() {
				recursor.set_collect_initial_paths(false);
			}
			if let Some(handler) = &config.initial_paths_handler {
				handler.call(paths.into_iter().collect());
			}
		}
	}

	fn capture_ready_fence(&mut self) {
		if !matches!(
			self.pending_ready,
			Some(PendingReady {
				topology_fence: None,
				..
			})
		) {
			return;
		}
		let fence = {
			let _serial = self
				.callback_fence
				.serial
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			self.callback_fence
				.topology_enqueued
				.load(Ordering::Acquire)
		};
		if let Some(ready) = self.pending_ready.as_mut() {
			ready.topology_fence = Some(fence);
		}
	}

	fn bump_generation(&mut self) -> u64 {
		self.generation = self.generation.wrapping_add(1);
		self.callback_fence
			.generation
			.store(self.generation, Ordering::Release);
		self.generation
	}

	fn create_backend(
		&mut self,
		watcher: Watcher,
		options: WatcherOptions,
	) -> Result<Box<dyn Backend>, CriticalError> {
		let generation = self.bump_generation();
		let control = self.control.clone();
		let ordinary = self.ordinary.clone();
		let callback_fence = self.callback_fence.clone();

		watcher.create(options, move |event| {
			dispatch_callback_event(
				generation,
				watcher,
				&control,
				&ordinary,
				&callback_fence,
				event,
			);
		})
	}

	fn rebuild_backend(
		&mut self,
		runtime_errors: &mut VecDeque<RuntimeError>,
	) -> Result<(), CriticalError> {
		let Some((watcher, options)) = self
			.applied
			.as_ref()
			.map(|applied| (applied.watcher, applied.options))
		else {
			return Ok(());
		};
		let replay_limit = self
			.recursor
			.as_ref()
			.map_or(1, |recursor| recursor.replay_count().saturating_add(2));
		for _ in 0..replay_limit {
			if let Some(recursor) = self.recursor.as_mut() {
				recursor.prepare_backend_rebuild();
			}
			// The backend incarnation changes, but events accepted before this
			// internal repair still belong to the active configuration.
			self.retained_generations.insert(self.generation);
			let backend = self.create_backend(watcher, options)?;
			let Some(recursor) = self.recursor.as_mut() else {
				return Ok(());
			};
			recursor.install_backend(backend);
			let mut replay = recursor.replay_backend_snapshot();
			runtime_errors.extend(replay.errors.drain(..));
			if !replay.rebuild_backend {
				return Ok(());
			}
		}

		// Every replay path gets at most one fresh-backend retry. If backend
		// failures make no progress beyond that finite guard, leave unresolved
		// registrations pending for a later configuration retry rather than
		// exposing asynchronous replay or recursing forever.
		if let Some(recursor) = self.recursor.as_mut() {
			recursor.defer_replay();
		}
		Ok(())
	}

	fn handle_topology(&mut self, change: Topology) {
		let Some(recursor) = self.recursor.as_mut() else {
			return;
		};
		if !recursor.is_managed() {
			return;
		}

		match change {
			Topology::Create(path) => recursor.topology_create(path),
			Topology::Remove(path) => recursor.topology_remove(path),
			Topology::Rename { from, to } => recursor.topology_rename(from, to),
			Topology::Ambiguous(path) => recursor.topology_ambiguous(path),
			Topology::Metadata(path) => recursor.topology_metadata(&path),
			Topology::Rescan => recursor.rescan(),
		}
	}

	fn handle_control(&mut self, message: ControlMessage, errors: &mut VecDeque<RuntimeError>) {
		match message {
			ControlMessage::Topology {
				generation,
				sequence,
				changes,
			} => {
				self.processed_topology = self.processed_topology.max(sequence);
				if generation != self.generation {
					trace!("ignoring topology from obsolete filesystem watcher");
					return;
				}
				for change in changes {
					self.handle_topology(change);
				}
			}
			ControlMessage::Error { watcher, error } => {
				// Callback-side generation fencing accepted this error. Once enqueued it
				// remains observable even if reconfiguration wins the worker race.
				if let Err(error) = process_event(Err(error), watcher, &self.events) {
					errors.push_back(error);
				}
			}
		}
	}

	fn recursor_has_work(&self) -> bool {
		self.recursor.as_ref().map_or(false, Recursor::has_work)
	}

	fn control_allowed(&self) -> bool {
		self.pending_ready.map_or(true, |ready| {
			ready
				.topology_fence
				.map_or(true, |fence| self.processed_topology < fence)
		})
	}

	/// Whether an event is worth keeping until it can be handled.
	fn wants(&self, message: &OrdinaryMessage) -> bool {
		self.applied.as_ref().map_or(true, |applied| {
			applied
				.filter
				.precheck_event(&convert_event(&message.event))
		})
	}

	/// Whether the event that's about to be delivered makes the ones that arrived so far redundant.
	///
	/// It's delivered after all of them, so if it's only of interest that there was a change, it
	/// stands for theirs too. That needs the filter to accept it, which may have been replaced.
	fn undelivered_stands_for_all(&self) -> bool {
		!self.every_event
			&& self.undelivered.as_ref().map_or(false, |event| {
				self.applied
					.as_ref()
					.map_or(true, |applied| applied.filter.precheck_event(event))
			})
	}

	fn ordinary_ready(&self, message: &OrdinaryMessage) -> bool {
		message.topology_sequence <= self.processed_topology && !self.recursor_has_work()
	}

	/// The event for a change which the recursor found.
	fn found_change(&self, path: PathBuf, kind: EventKind) -> OrdinaryMessage {
		OrdinaryMessage {
			// Events from a later generation retire the retained ones, but events from those may
			// still be on their way.
			generation: self
				.retained_generations
				.iter()
				.copied()
				.min()
				.unwrap_or(self.generation),
			topology_sequence: self.processed_topology,
			event: notify::Event::new(kind).add_path(path),
		}
	}

	fn handle_ordinary(&mut self, message: OrdinaryMessage, errors: &mut VecDeque<RuntimeError>) {
		self.retained_generations
			.retain(|generation| *generation >= message.generation);
		if message.generation != self.generation
			&& !self.retained_generations.contains(&message.generation)
		{
			trace!("ignoring event from obsolete filesystem watcher");
			return;
		}

		let public = self.recursor.as_ref().map_or(true, |recursor| {
			!recursor.is_managed() || recursor.event_is_public(&message.event)
		});
		if !public {
			return;
		}
		let watcher = self
			.applied
			.as_ref()
			.map_or_else(Watcher::default, |applied| applied.watcher);
		if !self.every_event {
			// The worker discards what this makes redundant before it delivers it.
			self.undelivered = Some(convert_event(&message.event));
			return;
		}
		match process_event(Ok(message.event), watcher, &self.events) {
			Ok(undelivered) => self.undelivered = undelivered,
			Err(error) => errors.push_back(error),
		}
	}
}

fn deliver_errors_before_critical(
	errors: &mpsc::Sender<RuntimeError>,
	pending: &mut VecDeque<RuntimeError>,
) {
	while let Some(error) = pending.pop_front() {
		match errors.try_send(error) {
			Ok(()) => {}
			Err(
				mpsc::error::TrySendError::Full(error) | mpsc::error::TrySendError::Closed(error),
			) => {
				tracing::error!(
					?error,
					"runtime error preceding critical filesystem failure"
				);
				for error in pending.drain(..) {
					tracing::error!(
						?error,
						"runtime error preceding critical filesystem failure"
					);
				}
				break;
			}
		}
	}
}

/// Launch the filesystem event worker.
///
/// While you can run several, you should only have one.
///
/// This only does a bare minimum of setup; to actually start the work, you need to set a non-empty
/// pathset in the [`Config`].
///
/// Note that the paths emitted by the watcher are normalised. No guarantee is made about the
/// implementation or output of that normalisation (it may change without notice).
///
/// # Examples
///
/// Direct usage:
///
/// ```no_run
/// use async_priority_channel as priority;
/// use tokio::sync::mpsc;
/// use watchexec::{Config, sources::fs::worker};
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let (ev_s, _) = priority::bounded(1024);
///     let (er_s, _) = mpsc::channel(64);
///
///     let config = Config::default();
///     config.pathset(["."]);
///
///     worker(config.into(), er_s, ev_s).await?;
///     Ok(())
/// }
/// ```
pub async fn worker(
	config: Arc<Config>,
	errors: mpsc::Sender<RuntimeError>,
	events: priority::Sender<Event, Priority>,
) -> Result<(), CriticalError> {
	debug!("launching filesystem worker");
	let cwd = std::env::current_dir().map_err(|err| CriticalError::IoError {
		about: "obtaining current directory for filesystem watching",
		err,
	})?;
	let (control_tx, control_rx) = mpsc::unbounded_channel();
	let (ordinary_tx, ordinary_rx) = mpsc::unbounded_channel();
	let callback_fence = Arc::new(CallbackFence::default());
	let state = WorkerState::new(cwd, control_tx, ordinary_tx, callback_fence, events);
	run_worker(config, errors, state, control_rx, ordinary_rx).await
}

async fn run_worker(
	config: Arc<Config>,
	errors: mpsc::Sender<RuntimeError>,
	mut state: WorkerState,
	mut control_rx: mpsc::UnboundedReceiver<ControlMessage>,
	mut ordinary_rx: mpsc::UnboundedReceiver<OrdinaryMessage>,
) -> Result<(), CriticalError> {
	state.initial_paths = config
		.initial_paths_handler
		.as_ref()
		.map(|_| Default::default());
	let mut config_watch = config.watch();
	let mut runtime_errors = VecDeque::new();
	let mut backlog = Backlog::default();
	let mut pending_ordinary = None;

	let revision = config_watch.next().await;
	state.apply_config(&config)?;
	state.request_ready(revision);

	loop {
		if config_watch.pending() {
			let revision = config_watch.next().await;
			state.apply_config(&config)?;
			state.request_ready(revision);
			continue;
		}

		if state
			.pending_ready
			.as_ref()
			.map_or(false, |ready| ready.topology_fence.is_none())
			&& !state.recursor_has_work()
		{
			state.capture_ready_fence();
		}

		let mut progressed = false;
		// Each topology change looks through the recursor's queue, which has an entry for every
		// path of a directory after a scan. Finish that work first, so that the queue is short.
		let control_allowed = state.control_allowed() && !state.recursor_has_work();
		if control_allowed {
			match control_rx.try_recv() {
				Ok(message) => {
					state.handle_control(message, &mut runtime_errors);
					progressed = true;
				}
				Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected) => {
				}
			}
		}

		if state.recursor_has_work() {
			let step = state
				.recursor
				.as_mut()
				.expect("recursor disappeared")
				.step();
			progressed = true;
			if let Some(paths) = state.initial_paths.as_mut() {
				paths.extend(step.initial_paths);
			}
			for (path, kind) in step.changes {
				// If there's also a native event, the backlog merges them.
				let message = state.found_change(path, kind);
				if state.wants(&message) {
					backlog.push(message);
				}
			}
			runtime_errors.extend(step.errors);
			if step.rebuild_backend {
				// Backend state and finite known-good replay must advance even while
				// the bounded runtime-error channel is backpressured.
				if let Err(critical) = state.rebuild_backend(&mut runtime_errors) {
					deliver_errors_before_critical(&errors, &mut runtime_errors);
					return Err(critical);
				}
			}
		}

		if config_watch.pending() {
			continue;
		}

		if let Some(ready) = state.pending_ready {
			if ready
				.topology_fence
				.map_or(false, |fence| state.processed_topology >= fence)
				&& !state.recursor_has_work()
			{
				state.pending_ready = None;
				state.finish_initial_paths(&config);
				let _ = config.fs_ready.send(());
				progressed = true;
			}
		}

		// Take events from the channel even when they can't be handled yet, to merge repeated ones.
		let redundant = state.undelivered_stands_for_all();
		if redundant {
			backlog = Backlog::default();
			pending_ordinary = None;
		}
		let receive = if redundant {
			ordinary_rx.len()
		} else {
			MAX_RECEIVED_AT_ONCE
		};
		for _ in 0..receive {
			match ordinary_rx.try_recv() {
				Ok(message) => {
					if !redundant && state.wants(&message) {
						backlog.push(message);
					}
					progressed = true;
				}
				Err(_) => break,
			}
		}

		if let Some(event) = state.undelivered.take() {
			match try_deliver(event, &state.events) {
				Ok(None) => progressed = true,
				Ok(undelivered) => state.undelivered = undelivered,
				Err(error) => runtime_errors.push_back(error),
			}
		}

		if state.pending_ready.is_none() && state.undelivered.is_none() {
			if let Some(message) = pending_ordinary.take() {
				if state.ordinary_ready(&message) {
					state.handle_ordinary(message, &mut runtime_errors);
					progressed = true;
				} else {
					pending_ordinary = Some(message);
				}
			}
			if pending_ordinary.is_none() {
				pending_ordinary = backlog.pop();
				progressed |= pending_ordinary.is_some();
			}
		}

		if let Some(error) = runtime_errors.pop_front() {
			match errors.try_send(error) {
				Ok(()) => progressed = true,
				Err(mpsc::error::TrySendError::Full(error)) => {
					runtime_errors.push_front(error);
				}
				Err(mpsc::error::TrySendError::Closed(error)) => {
					return Err(mpsc::error::SendError(error).into());
				}
			}
		}

		if progressed {
			tokio::task::yield_now().await;
			continue;
		}

		let control_allowed = state.control_allowed();
		tokio::select! {
			biased;
			revision = config_watch.next() => {
				state.apply_config(&config)?;
				state.request_ready(revision);
			}
			Some(message) = control_rx.recv(), if control_allowed => {
				state.handle_control(message, &mut runtime_errors);
			}
			result = deliver(state.undelivered.clone(), &state.events), if state.undelivered.is_some() => {
				state.undelivered = None;
				if let Err(error) = result {
					runtime_errors.push_back(error);
				}
			}
			Some(message) = ordinary_rx.recv() => {
				if state.wants(&message) {
					backlog.push(message);
				}
			}
			permit = errors.reserve(), if !runtime_errors.is_empty() => {
				if let Ok(permit) = permit {
					permit.send(runtime_errors.pop_front().expect("error queue emptied"));
				} else {
					let error = runtime_errors.pop_front().expect("error queue emptied");
					return Err(mpsc::error::SendError(error).into());
				}
			}
		}
	}
}

fn topology_messages(event: &notify::Event) -> Vec<Topology> {
	let mut changes = Vec::new();
	if event.need_rescan() {
		changes.push(Topology::Rescan);
	}

	match event.kind {
		EventKind::Create(_) => changes.extend(event.paths.iter().cloned().map(Topology::Create)),
		EventKind::Remove(_) => changes.extend(event.paths.iter().cloned().map(Topology::Remove)),
		EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if event.paths.len() >= 2 => {
			changes.push(Topology::Rename {
				from: event.paths[0].clone(),
				to: event.paths[1].clone(),
			});
			changes.extend(event.paths.iter().skip(2).cloned().map(Topology::Ambiguous));
		}
		EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
			changes.extend(event.paths.iter().cloned().map(Topology::Remove));
		}
		EventKind::Modify(ModifyKind::Name(_)) | EventKind::Any | EventKind::Other => {
			changes.extend(event.paths.iter().cloned().map(Topology::Ambiguous));
		}
		EventKind::Modify(ModifyKind::Metadata(_)) => {
			changes.extend(event.paths.iter().cloned().map(Topology::Metadata));
		}
		_ => {}
	}

	changes
}

fn notify_multi_path_errors(
	kind: Watcher,
	watched_path: WatchedPath,
	mut err: notify::Error,
	rm: bool,
) -> Vec<RuntimeError> {
	let mut paths = take(&mut err.paths);
	if paths.is_empty() {
		paths.push(watched_path.into());
	}

	let generic = err.to_string();
	let mut err = Some(err);

	let mut errs = Vec::with_capacity(paths.len());
	for path in paths {
		let error = err
			.take()
			.unwrap_or_else(|| notify::Error::generic(&generic))
			.add_path(path.clone());

		errs.push(RuntimeError::FsWatcher {
			kind,
			err: if rm {
				FsWatcherError::PathRemove { path, err: error }
			} else {
				FsWatcherError::PathAdd { path, err: error }
			},
		});
	}

	errs
}

const fn file_type_from_kind(kind: EventKind) -> Option<FileType> {
	match kind {
		EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => {
			Some(FileType::Dir)
		}
		EventKind::Create(CreateKind::File) | EventKind::Remove(RemoveKind::File) => {
			Some(FileType::File)
		}
		_ => None,
	}
}

fn process_event(
	nev: Result<notify::Event, notify::Error>,
	kind: Watcher,
	n_events: &priority::Sender<Event, Priority>,
) -> Result<Option<Event>, RuntimeError> {
	let nev = nev.map_err(|err| RuntimeError::FsWatcher {
		kind,
		err: FsWatcherError::Event(err),
	})?;
	let event = convert_event(&nev);
	trace!(?event, "processed notify event into watchexec event");
	try_deliver(event, n_events)
}

fn convert_event(nev: &notify::Event) -> Event {
	let mut tags = Vec::with_capacity(4);
	tags.push(Tag::Source(Source::Filesystem));
	tags.push(Tag::FileEventKind(nev.kind));

	for path in &nev.paths {
		tags.push(Tag::Path {
			file_type: metadata(path)
				.ok()
				.map(|metadata| metadata.file_type().into())
				.or_else(|| file_type_from_kind(nev.kind)),
			path: path.normalize(),
		});
	}

	if let Some(pid) = nev.attrs.process_id() {
		tags.push(Tag::Process(pid));
	}

	let mut event_metadata = HashMap::new();

	if let Some(uid) = nev.attrs.info() {
		event_metadata.insert("file-event-info".to_string(), vec![uid.to_string()]);
	}

	if let Some(src) = nev.attrs.source() {
		event_metadata.insert("notify-backend".to_string(), vec![src.to_string()]);
	}

	Event {
		tags,
		metadata: event_metadata,
	}
}

/// Send an event if there's room, or else return it.
fn try_deliver(
	event: Event,
	n_events: &priority::Sender<Event, Priority>,
) -> Result<Option<Event>, RuntimeError> {
	match n_events.try_send(event, Priority::Normal) {
		Ok(()) => Ok(None),
		Err(priority::TrySendError::Full((event, _))) => {
			trace!("fs watcher event channel is full; waiting");
			Ok(Some(event))
		}
		Err(priority::TrySendError::Closed(event)) => Err(RuntimeError::EventChannelSend {
			ctx: "fs watcher",
			err: priority::SendError(event),
		}),
	}
}

/// Send an event once there's room.
async fn deliver(
	event: Option<Event>,
	n_events: &priority::Sender<Event, Priority>,
) -> Result<(), RuntimeError> {
	if let Some(event) = event {
		n_events
			.send(event, Priority::Normal)
			.await
			.map_err(|err| RuntimeError::EventChannelSend {
				ctx: "fs watcher",
				err,
			})?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::{
		dispatch_callback_event, process_event, recursion_strategy, run_worker,
		strategy_requires_recreation, topology_messages, worker, Backlog, CallbackFence,
		ControlMessage, OrdinaryMessage, RecursionStrategy, Topology, Watcher, WorkerState,
	};
	use crate::{
		error::{FsWatcherError, RuntimeError},
		Config,
	};
	use async_priority_channel as priority;
	use futures::FutureExt as _;
	use notify::{
		event::{Flag, ModifyKind, RemoveKind, RenameMode},
		EventKind,
	};
	use std::{
		collections::VecDeque,
		path::PathBuf,
		sync::{atomic::Ordering, Arc},
	};
	use tokio::sync::mpsc;
	use watchexec_events::{FileType, Priority};

	#[test]
	fn backend_strategy_matches_notify_capabilities() {
		assert_eq!(
			Watcher::Poll(std::time::Duration::from_secs(1)).recursion_strategy(),
			RecursionStrategy::PerDirectory
		);
		assert_eq!(
			recursion_strategy(notify::WatcherKind::Inotify),
			RecursionStrategy::PerDirectory
		);
		assert_eq!(
			recursion_strategy(notify::WatcherKind::ReadDirectoryChangesWatcher),
			RecursionStrategy::PerDirectory
		);
		assert_eq!(
			recursion_strategy(notify::WatcherKind::PollWatcher),
			RecursionStrategy::PerDirectory
		);
		assert_eq!(
			recursion_strategy(notify::WatcherKind::Fsevent),
			RecursionStrategy::RecursiveRoots
		);
		assert_eq!(
			recursion_strategy(notify::WatcherKind::Kqueue),
			RecursionStrategy::NotifyOwned
		);
		assert_eq!(
			recursion_strategy(notify::WatcherKind::NullWatcher),
			RecursionStrategy::NotifyOwned
		);
		let recommended = <notify::RecommendedWatcher as notify::Watcher>::kind();
		let native_kind = Watcher::Native.backend_kind_for(recommended);
		assert_eq!(Watcher::Native.backend_kind(), native_kind);
		assert_eq!(
			Watcher::Native.recursion_strategy(),
			recursion_strategy(native_kind)
		);
	}

	#[test]
	fn recursive_root_strategy_recreates_only_for_retry() {
		assert!(!strategy_requires_recreation(
			RecursionStrategy::RecursiveRoots,
			false,
			false
		));
		assert!(strategy_requires_recreation(
			RecursionStrategy::RecursiveRoots,
			false,
			true
		));
		assert!(!strategy_requires_recreation(
			RecursionStrategy::RecursiveRoots,
			true,
			false
		));
		assert!(strategy_requires_recreation(
			RecursionStrategy::NotifyOwned,
			true,
			false
		));
	}

	#[test]
	fn native_backend_falls_back_from_kqueue_to_poll() {
		assert_eq!(
			Watcher::Native.backend_kind_for(notify::WatcherKind::Kqueue),
			notify::WatcherKind::PollWatcher
		);
	}

	#[test]
	fn native_backend_preserves_other_recommendations() {
		for kind in [
			notify::WatcherKind::Inotify,
			notify::WatcherKind::Fsevent,
			notify::WatcherKind::PollWatcher,
			notify::WatcherKind::ReadDirectoryChangesWatcher,
			notify::WatcherKind::NullWatcher,
		] {
			assert_eq!(Watcher::Native.backend_kind_for(kind), kind);
		}
	}

	#[test]
	fn explicit_poll_ignores_native_recommendation() {
		let poll = Watcher::Poll(std::time::Duration::from_secs(1));
		for recommended in [
			notify::WatcherKind::Inotify,
			notify::WatcherKind::Fsevent,
			notify::WatcherKind::Kqueue,
			notify::WatcherKind::ReadDirectoryChangesWatcher,
			notify::WatcherKind::NullWatcher,
		] {
			assert_eq!(
				poll.backend_kind_for(recommended),
				notify::WatcherKind::PollWatcher
			);
		}
	}

	// A full channel must not be a runtime error (#920), nor lose the event.
	#[test]
	fn process_event_returns_the_event_when_channel_full() {
		let (ev_s, _ev_r) = priority::bounded::<watchexec_events::Event, Priority>(1);
		let nev = || Ok(notify::Event::new(EventKind::Any));
		let first = process_event(nev(), super::Watcher::default(), &ev_s);
		assert!(matches!(first, Ok(None)), "{first:?}");
		let second = process_event(nev(), super::Watcher::default(), &ev_s);
		assert!(matches!(second, Ok(Some(_))), "{second:?}");
	}

	#[test]
	fn backlog_keeps_the_latest_event_of_each_kind_for_each_path() {
		let create = EventKind::Create(notify::event::CreateKind::File);
		let remove = EventKind::Remove(RemoveKind::File);
		let mut backlog = Backlog::default();
		for (generation, kind, path) in [
			(1, create, "a"),
			(2, remove, "a"),
			(3, create, "b"),
			(4, create, "a"),
		] {
			backlog.push(OrdinaryMessage {
				generation,
				topology_sequence: 0,
				event: notify::Event::new(kind).add_path(path.into()),
			});
		}
		let kept: Vec<_> = std::iter::from_fn(|| backlog.pop())
			.map(|message| message.generation)
			.collect();
		// `a` was created last, so its creation must stay after its removal.
		assert_eq!(kept, [2, 3, 4]);
		assert!(backlog.latest.is_empty());
	}

	#[test]
	fn backlog_does_not_grow_with_repeated_events() {
		let mut backlog = Backlog::default();
		for generation in 0..10_000 {
			let path = PathBuf::from((generation % 10).to_string());
			backlog.push(OrdinaryMessage {
				generation,
				topology_sequence: 0,
				event: notify::Event::new(EventKind::Any).add_path(path),
			});
			assert!(backlog.messages.len() < 200);
			assert_eq!(
				backlog
					.messages
					.iter()
					.filter(|slot| slot.is_none())
					.count(),
				backlog.replaced
			);
		}
		// The first ones that are handled still leave the positions of the others right.
		assert_eq!(backlog.pop().unwrap().generation, 9_990);
		backlog.push(OrdinaryMessage {
			generation: 10_000,
			topology_sequence: 0,
			event: notify::Event::new(EventKind::Any).add_path("5".into()),
		});
		let kept: Vec<_> = std::iter::from_fn(|| backlog.pop())
			.map(|message| message.generation)
			.collect();
		assert_eq!(
			kept,
			[9_991, 9_992, 9_993, 9_994, 9_996, 9_997, 9_998, 9_999, 10_000]
		);
	}

	#[test]
	fn process_event_infers_file_type_of_removed_path_from_kind(
	) -> Result<(), Box<dyn std::error::Error>> {
		let (ev_s, ev_r) = priority::bounded::<watchexec_events::Event, Priority>(2);
		let removed = PathBuf::from("/nonexistent/watchexec-test/removed-dir");

		let nev =
			Ok(notify::Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(removed.clone()));
		process_event(nev, super::Watcher::default(), &ev_s)?;

		let nev = Ok(notify::Event::new(EventKind::Remove(RemoveKind::File)).add_path(removed));
		process_event(nev, super::Watcher::default(), &ev_s)?;

		let file_type = |event: &watchexec_events::Event| {
			event
				.paths()
				.next()
				.and_then(|(_, file_type)| file_type.copied())
		};
		let (folder, _) = ev_r.try_recv()?;
		let (file, _) = ev_r.try_recv()?;

		assert_eq!(file_type(&folder), Some(FileType::Dir));
		assert_eq!(file_type(&file), Some(FileType::File));

		Ok(())
	}

	#[test]
	fn process_event_propagates_when_channel_closed() {
		let (ev_s, ev_r) = priority::bounded::<watchexec_events::Event, Priority>(1);
		drop(ev_r);

		let nev = Ok(notify::Event::new(EventKind::Any));
		let res = process_event(nev, super::Watcher::default(), &ev_s);
		assert!(
			matches!(res, Err(RuntimeError::EventChannelSend { .. })),
			"closed channel should propagate as EventChannelSend, got {res:?}",
		);
	}

	#[test]
	fn callback_sends_to_both_lanes_without_waiting() {
		let (control, mut control_rx) = mpsc::unbounded_channel();
		let (ordinary, mut ordinary_rx) = mpsc::unbounded_channel();
		let fence = CallbackFence::default();
		fence.generation.store(1, Ordering::Release);

		dispatch_callback_event(
			1,
			Watcher::Poll(std::time::Duration::from_secs(1)),
			&control,
			&ordinary,
			&fence,
			Ok(notify::Event::new(EventKind::Access(
				notify::event::AccessKind::Any,
			))),
		);
		dispatch_callback_event(
			1,
			Watcher::Poll(std::time::Duration::from_secs(1)),
			&control,
			&ordinary,
			&fence,
			Ok(
				notify::Event::new(EventKind::Create(notify::event::CreateKind::Folder))
					.add_path("/root/new".into()),
			),
		);

		assert!(ordinary_rx.try_recv().is_ok());
		assert!(ordinary_rx.try_recv().is_ok());
		assert!(matches!(
			control_rx.try_recv(),
			Ok(ControlMessage::Topology {
				generation: 1,
				sequence: 1,
				changes,
			}) if changes == vec![Topology::Create(PathBuf::from("/root/new"))]
		));
	}

	#[test]
	fn callback_rejects_obsolete_generation_before_enqueue() {
		let (control, mut control_rx) = mpsc::unbounded_channel();
		let (ordinary, mut ordinary_rx) = mpsc::unbounded_channel();
		let fence = CallbackFence::default();
		fence.generation.store(2, Ordering::Release);

		dispatch_callback_event(
			1,
			Watcher::Native,
			&control,
			&ordinary,
			&fence,
			Ok(
				notify::Event::new(EventKind::Create(notify::event::CreateKind::Folder))
					.add_path("/obsolete".into()),
			),
		);

		assert!(matches!(
			control_rx.try_recv(),
			Err(mpsc::error::TryRecvError::Empty)
		));
		assert!(matches!(
			ordinary_rx.try_recv(),
			Err(mpsc::error::TryRecvError::Empty)
		));
	}

	#[test]
	fn accepted_callback_error_survives_reconfiguration_race() {
		let (control, mut control_rx) = mpsc::unbounded_channel();
		let (ordinary, _ordinary_rx) = mpsc::unbounded_channel();
		let (events, _event_rx) = priority::bounded(1);
		let callback_fence = Arc::new(CallbackFence::default());
		callback_fence.generation.store(1, Ordering::Release);
		let original = Watcher::Poll(std::time::Duration::from_secs(7));
		dispatch_callback_event(
			1,
			original,
			&control,
			&ordinary,
			&callback_fence,
			Err(notify::Error::generic("accepted callback error")),
		);

		let mut state = WorkerState::new(
			PathBuf::from("/work"),
			control,
			ordinary,
			callback_fence,
			events,
		);
		state.generation = 2;
		let mut errors = VecDeque::new();
		state.handle_control(control_rx.try_recv().unwrap(), &mut errors);

		assert!(matches!(
			errors.pop_front(),
			Some(RuntimeError::FsWatcher {
				kind,
				err: FsWatcherError::Event(_),
			}) if kind == original
		));
	}

	#[test]
	fn readiness_captures_topology_only_at_first_quiescence() {
		let (control, _control_rx) = mpsc::unbounded_channel();
		let (ordinary, _ordinary_rx) = mpsc::unbounded_channel();
		let (events, _event_rx) = priority::bounded(1);
		let callback_fence = Arc::new(CallbackFence::default());
		callback_fence.topology_enqueued.store(3, Ordering::Release);
		let mut state = WorkerState::new(
			PathBuf::from("/work"),
			control,
			ordinary,
			callback_fence.clone(),
			events,
		);

		state.request_ready(1);
		assert_eq!(state.pending_ready.unwrap().topology_fence, None);
		callback_fence.topology_enqueued.store(4, Ordering::Release);
		state.capture_ready_fence();

		assert_eq!(state.pending_ready.unwrap().topology_fence, Some(4));
	}

	#[test]
	fn readiness_fence_waits_for_callback_holding_enqueue_gate() {
		let (control, _control_rx) = mpsc::unbounded_channel();
		let (ordinary, _ordinary_rx) = mpsc::unbounded_channel();
		let (events, _event_rx) = priority::bounded(1);
		let callback_fence = Arc::new(CallbackFence::default());
		let mut state = WorkerState::new(
			PathBuf::from("/work"),
			control.clone(),
			ordinary,
			callback_fence.clone(),
			events,
		);
		state.request_ready(1);
		let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
		let (release_tx, release_rx) = std::sync::mpsc::channel();

		std::thread::scope(|scope| {
			let gate = callback_fence.clone();
			scope.spawn(move || {
				let _serial = gate.serial.lock().unwrap();
				acquired_tx.send(()).unwrap();
				release_rx.recv().unwrap();
				let sequence = gate.topology_enqueued.fetch_add(1, Ordering::AcqRel) + 1;
				control
					.send(ControlMessage::Topology {
						generation: 0,
						sequence,
						changes: vec![Topology::Create("/during-reconcile".into())],
					})
					.unwrap();
			});
			acquired_rx.recv().unwrap();
			release_tx.send(()).unwrap();
			state.capture_ready_fence();
		});

		assert_eq!(state.pending_ready.unwrap().topology_fence, Some(1));
	}

	#[test]
	fn paired_rename_preserves_from_to_order() {
		let event = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
			.add_path(PathBuf::from("from"))
			.add_path(PathBuf::from("to"));
		assert_eq!(
			topology_messages(&event),
			vec![Topology::Rename {
				from: PathBuf::from("from"),
				to: PathBuf::from("to"),
			}]
		);
	}

	#[test]
	fn obsolete_generation_does_not_emit_ordinary_event() {
		let (control, _control_rx) = mpsc::unbounded_channel();
		let (ordinary, _ordinary_rx) = mpsc::unbounded_channel();
		let (events, event_rx) = priority::bounded(4);
		let mut state = WorkerState::new(
			PathBuf::from("/work"),
			control,
			ordinary,
			Arc::new(CallbackFence::default()),
			events,
		);
		state.generation = 2;
		let mut errors = VecDeque::new();

		state.handle_ordinary(
			OrdinaryMessage {
				generation: 1,
				topology_sequence: 0,
				event: notify::Event::new(EventKind::Any),
			},
			&mut errors,
		);
		assert!(errors.is_empty());
		assert!(matches!(
			event_rx.try_recv(),
			Err(priority::TryRecvError::Empty)
		));
	}

	#[test]
	fn internally_rebuilt_generation_emits_accepted_ordinary_event() {
		let (control, _control_rx) = mpsc::unbounded_channel();
		let (ordinary, _ordinary_rx) = mpsc::unbounded_channel();
		let (events, event_rx) = priority::bounded(4);
		let mut state = WorkerState::new(
			PathBuf::from("/work"),
			control,
			ordinary,
			Arc::new(CallbackFence::default()),
			events,
		);
		state.generation = 2;
		state.retained_generations.insert(1);
		let mut errors = VecDeque::new();

		state.handle_ordinary(
			OrdinaryMessage {
				generation: 1,
				topology_sequence: 1,
				event: notify::Event::new(EventKind::Any).add_path("/retargeted".into()),
			},
			&mut errors,
		);

		assert!(errors.is_empty());
		assert!(event_rx.try_recv().is_ok());
	}

	#[test]
	fn current_generation_closed_event_error_remains_reliable() {
		let (control, _control_rx) = mpsc::unbounded_channel();
		let (ordinary, _ordinary_rx) = mpsc::unbounded_channel();
		let (events, event_rx) = priority::bounded(4);
		drop(event_rx);
		let mut state = WorkerState::new(
			PathBuf::from("/work"),
			control,
			ordinary,
			Arc::new(CallbackFence::default()),
			events,
		);
		state.generation = 1;
		let mut errors = VecDeque::new();

		state.handle_control(
			ControlMessage::Topology {
				generation: 1,
				sequence: 1,
				changes: vec![Topology::Rescan],
			},
			&mut errors,
		);
		state.handle_ordinary(
			OrdinaryMessage {
				generation: 1,
				topology_sequence: 1,
				event: notify::Event::new(EventKind::Any),
			},
			&mut errors,
		);
		assert!(matches!(
			errors.pop_front(),
			Some(RuntimeError::EventChannelSend { .. })
		));
	}

	#[test]
	fn initial_snapshot_precedes_prequeued_ordinary_delivery() {
		tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap()
			.block_on(async {
				let directory = tempfile::tempdir().unwrap();
				let existing = directory.path().join("existing");
				std::fs::write(&existing, "existing").unwrap();
				// Let the filesystem clock tick, so that the file predates the walk.
				tokio::time::sleep(std::time::Duration::from_millis(50)).await;
				let (events, event_rx) = priority::bounded(16);
				let event_rx = Arc::new(event_rx);
				let snapshot_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
				let mut config = Config::default();
				config.on_initial_paths({
					let event_rx = event_rx.clone();
					let snapshot_called = snapshot_called.clone();
					move |_| {
						assert!(matches!(
							event_rx.try_recv(),
							Err(priority::TryRecvError::Empty)
						));
						snapshot_called.store(true, Ordering::SeqCst);
					}
				});
				config.pathset([directory.path()]);
				let config = Arc::new(config);
				let (control, control_rx) = mpsc::unbounded_channel();
				let (ordinary, ordinary_rx) = mpsc::unbounded_channel();
				ordinary
					.send(OrdinaryMessage {
						generation: 1,
						topology_sequence: 0,
						event: notify::Event::new(EventKind::Any).add_path(existing.clone()),
					})
					.unwrap();
				let state = WorkerState::new(
					std::env::current_dir().unwrap(),
					control,
					ordinary,
					Arc::new(CallbackFence::default()),
					events,
				);
				let (errors, _error_rx) = mpsc::channel(16);
				let task = tokio::spawn(run_worker(config, errors, state, control_rx, ordinary_rx));
				let (delivered, _) =
					tokio::time::timeout(std::time::Duration::from_secs(5), event_rx.recv())
						.await
						.expect("ordinary delivery should follow initial reconciliation")
						.unwrap();
				assert!(snapshot_called.load(Ordering::SeqCst));
				assert_eq!(
					delivered.paths().map(|(path, _)| path).collect::<Vec<_>>(),
					vec![existing.as_path()]
				);
				assert_eq!(
					delivered.tags.iter().find_map(|tag| match tag {
						watchexec_events::Tag::FileEventKind(kind) => Some(*kind),
						_ => None,
					}),
					Some(EventKind::Any)
				);
				task.abort();
				let _ = task.await;
			});
	}

	#[test]
	fn initial_paths_are_reported_once_before_readiness() {
		tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.unwrap()
			.block_on(async {
				for empty in [false, true] {
					let directory = tempfile::tempdir().unwrap();
					let existing = directory.path().join("existing");
					std::fs::write(&existing, "existing").unwrap();
					let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
					let snapshot = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
					let mut config = Config::default();
					config.on_initial_paths({
						let calls = calls.clone();
						let snapshot = snapshot.clone();
						move |paths| {
							*snapshot.lock().unwrap() = paths;
							calls.fetch_add(1, Ordering::SeqCst);
						}
					});
					if !empty {
						config.pathset([directory.path()]);
					}
					let config = Arc::new(config);
					let mut ready = config.fs_ready();
					let (events, _event_rx) = priority::bounded(16);
					let (errors, _error_rx) = mpsc::channel(16);
					let task = tokio::spawn(worker(config.clone(), errors, events));
					tokio::time::timeout(std::time::Duration::from_secs(5), ready.changed())
						.await
						.expect("first reconciliation should finish")
						.unwrap();
					assert_eq!(calls.load(Ordering::SeqCst), 1);
					let initial_paths = snapshot.lock().unwrap().clone();

					config.file_watcher(Watcher::Poll(std::time::Duration::from_millis(100)));
					config.pathset([directory.path(), directory.path()]);
					tokio::time::timeout(std::time::Duration::from_secs(5), ready.changed())
						.await
						.expect("reconfiguration should finish")
						.unwrap();
					assert_eq!(calls.load(Ordering::SeqCst), 1);
					task.abort();
					let _ = task.await;

					if empty {
						assert!(initial_paths.is_empty());
					} else {
						assert!(
							initial_paths.contains(&existing),
							"missing existing file: {initial_paths:?}"
						);
					}
				}
			});
	}

	#[test]
	fn worker_skips_revision_zero_ready_but_signals_same_value_revision() {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
		runtime.block_on(async {
			let config = Arc::new(Config::default());
			let mut ready = config.fs_ready();
			let (events, _event_rx) = priority::bounded(4);
			let (errors, _error_rx) = mpsc::channel(4);
			let task = tokio::spawn(worker(config.clone(), errors, events));

			for _ in 0..4 {
				tokio::task::yield_now().await;
			}
			assert!(ready.changed().now_or_never().is_none());

			config.pathset(Vec::<super::WatchedPath>::new());
			ready.changed().await.unwrap();
			task.abort();
		});
	}

	#[test]
	fn split_rename_and_rescan_produce_reliable_topology() {
		let from = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
			.add_path(PathBuf::from("old"));
		let to = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
			.add_path(PathBuf::from("new"));
		let rescan = notify::Event::new(EventKind::Any).set_flag(Flag::Rescan);

		assert_eq!(
			topology_messages(&from),
			vec![Topology::Remove(PathBuf::from("old"))]
		);
		assert_eq!(
			topology_messages(&to),
			vec![Topology::Ambiguous(PathBuf::from("new"))]
		);
		assert_eq!(topology_messages(&rescan), vec![Topology::Rescan]);
	}
}
