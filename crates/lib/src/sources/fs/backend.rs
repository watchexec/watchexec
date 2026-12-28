use std::path::{Path, PathBuf};

use notify::{PathOp, RecursiveMode, UpdatePathsError, WatchPathConfig, Watcher as _};

use crate::error::FsWatcherError;

use super::Watcher;

pub(super) struct BatchWatchResult {
	pub(super) errors: Vec<(PathBuf, notify::Error)>,
	pub(super) commit_error: Option<notify::Error>,
}

/// The backend seam used by the recursor. Managed recursion must only pass
/// `NonRecursive` to individual registrations.
pub(super) trait Backend: Send {
	fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()>;
	fn unwatch(&mut self, path: &Path) -> notify::Result<()>;

	/// Remove and add registrations together, carrying on past individual failures.
	///
	/// The events of registrations in neither list must not be lost. `FSEvents` cannot change a
	/// running stream, so Notify replaces the stream once per batch and resumes it from where the
	/// previous one stopped.
	fn update_batch(
		&mut self,
		unwatches: &[PathBuf],
		watches: &[(PathBuf, RecursiveMode)],
	) -> BatchWatchResult;
}

/// Temporary backend used only while the worker synchronously recreates a
/// failed watcher. No recursor step is run while this is installed.
pub(super) struct DisconnectedBackend;

impl Backend for DisconnectedBackend {
	fn watch(&mut self, _path: &Path, _mode: RecursiveMode) -> notify::Result<()> {
		Err(notify::Error::generic("filesystem backend is disconnected"))
	}

	fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
		Err(notify::Error::generic("filesystem backend is disconnected"))
	}

	fn update_batch(
		&mut self,
		_unwatches: &[PathBuf],
		_watches: &[(PathBuf, RecursiveMode)],
	) -> BatchWatchResult {
		BatchWatchResult {
			errors: Vec::new(),
			commit_error: Some(notify::Error::generic("filesystem backend is disconnected")),
		}
	}
}

impl<T> Backend for T
where
	T: notify::Watcher + Send,
{
	fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
		notify::Watcher::watch(self, path, mode)
	}

	fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
		notify::Watcher::unwatch(self, path)
	}

	#[allow(
		clippy::result_large_err,
		reason = "the error type is notify's UpdatePathsError"
	)]
	fn update_batch(
		&mut self,
		unwatches: &[PathBuf],
		watches: &[(PathBuf, RecursiveMode)],
	) -> BatchWatchResult {
		let ops = unwatches
			.iter()
			.map(|path| PathOp::Unwatch(path.clone()))
			.chain(
				watches
					.iter()
					.map(|(path, mode)| PathOp::Watch(path.clone(), WatchPathConfig::new(*mode))),
			)
			.collect();
		apply_batch(ops, |ops| notify::Watcher::update_paths(self, ops))
	}
}

/// Apply a batch of path operations, carrying on past individual failures.
///
/// `update_paths` stops at the first failed operation and hands back the ones
/// it did not attempt. This records the failure against the operation's path
/// and retries with the rest, so one bad path doesn't prevent the others from
/// being watched. A failure not tied to an operation (such as the backend
/// failing to apply the batch as a whole) is returned as the commit error and
/// ends the batch, as the caller then replans and rebuilds the backend.
fn apply_batch(
	mut ops: Vec<PathOp>,
	mut update: impl FnMut(Vec<PathOp>) -> Result<(), UpdatePathsError>,
) -> BatchWatchResult {
	let mut errors = Vec::new();
	let mut commit_error = None;
	while !ops.is_empty() {
		let Err(UpdatePathsError {
			source,
			origin,
			remaining,
			..
		}) = update(ops)
		else {
			break;
		};

		let Some(origin) = origin else {
			commit_error = Some(source);
			break;
		};

		errors.push((origin.into_path(), source));
		ops = remaining;
	}

	BatchWatchResult {
		errors,
		commit_error,
	}
}

/// The settings which a watcher has to be created again for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WatcherOptions {
	pub(super) follow_symlinks: bool,
	pub(super) access_events: bool,
}

pub(super) fn create_notify(
	kind: Watcher,
	options: WatcherOptions,
	handler: impl notify::EventHandler,
) -> notify::Result<Box<dyn Backend>> {
	#[cfg(feature = "watchman")]
	if kind == Watcher::Watchman {
		return super::watchman::Watchman::new(handler).map(|backend| Box::new(backend) as _);
	}
	create_notify_for_recommended(
		kind,
		<notify::RecommendedWatcher as notify::Watcher>::kind(),
		options,
		handler,
	)
	.map(|(backend, _)| backend)
}

fn create_notify_for_recommended(
	kind: Watcher,
	recommended: notify::WatcherKind,
	options: WatcherOptions,
	handler: impl notify::EventHandler,
) -> notify::Result<(Box<dyn Backend>, notify::WatcherKind)> {
	let config = notify_config(kind, options);
	if kind.backend_kind_for(recommended) == notify::WatcherKind::PollWatcher {
		notify::PollWatcher::new(handler, config).map(|watcher| {
			(
				Box::new(watcher) as Box<dyn Backend>,
				<notify::PollWatcher as notify::Watcher>::kind(),
			)
		})
	} else {
		notify::RecommendedWatcher::new(handler, config).map(|watcher| {
			(
				Box::new(watcher) as Box<dyn Backend>,
				<notify::RecommendedWatcher as notify::Watcher>::kind(),
			)
		})
	}
}

fn notify_config(kind: Watcher, options: WatcherOptions) -> notify::Config {
	let mut config = notify::Config::default().with_follow_symlinks(options.follow_symlinks);
	if !options.access_events {
		let event_kinds = config.event_kinds() - notify::EventKindMask::ALL_ACCESS;
		config = config.with_event_kinds(event_kinds);
	}
	match kind {
		Watcher::Native => config,
		Watcher::Poll(delay) => config.with_poll_interval(delay),
		#[cfg(feature = "watchman")]
		Watcher::Watchman => config,
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResourceError {
	Watches,
	Handles,
}

impl ResourceError {
	pub(super) const fn into_fs_error(self, error: notify::Error) -> FsWatcherError {
		match self {
			Self::Watches => FsWatcherError::TooManyWatches(error),
			Self::Handles => FsWatcherError::TooManyHandles(error),
		}
	}
}

pub(super) fn classify_resource_error(error: &notify::Error) -> Option<ResourceError> {
	if matches!(error.kind, notify::ErrorKind::MaxFilesWatch)
		|| (cfg!(any(target_os = "linux", target_os = "android"))
			&& matches!(error.kind, notify::ErrorKind::Io(ref error) if error.raw_os_error() == Some(28)))
	{
		Some(ResourceError::Watches)
	} else if (cfg!(unix)
		&& matches!(error.kind, notify::ErrorKind::Io(ref error) if matches!(error.raw_os_error(), Some(23 | 24))))
		|| (cfg!(windows)
			&& matches!(error.kind, notify::ErrorKind::Io(ref error) if error.raw_os_error() == Some(4)))
	{
		Some(ResourceError::Handles)
	} else {
		None
	}
}

#[cfg(test)]
mod tests {
	#[cfg(any(unix, windows))]
	use std::io;

	use super::*;

	const OPTIONS: WatcherOptions = WatcherOptions {
		follow_symlinks: true,
		access_events: true,
	};

	fn ignore_events(_: notify::Result<notify::Event>) {}

	#[test]
	fn factory_constructs_poll_for_kqueue_recommendation() {
		let (_, actual) = create_notify_for_recommended(
			Watcher::Native,
			notify::WatcherKind::Kqueue,
			OPTIONS,
			ignore_events,
		)
		.unwrap();
		assert_eq!(actual, notify::WatcherKind::PollWatcher);
	}

	#[test]
	fn factory_constructs_selected_native_backend() {
		let (_, actual) = create_notify_for_recommended(
			Watcher::Native,
			<notify::RecommendedWatcher as notify::Watcher>::kind(),
			OPTIONS,
			ignore_events,
		)
		.unwrap();
		assert_eq!(actual, Watcher::Native.backend_kind());
	}

	#[test]
	fn factory_constructs_poll_for_explicit_poll() {
		let (_, actual) = create_notify_for_recommended(
			Watcher::Poll(std::time::Duration::from_millis(1234)),
			<notify::RecommendedWatcher as notify::Watcher>::kind(),
			OPTIONS,
			ignore_events,
		)
		.unwrap();
		assert_eq!(actual, notify::WatcherKind::PollWatcher);
	}

	#[test]
	fn native_poll_uses_notify_default_interval() {
		assert_eq!(
			notify_config(Watcher::Native, OPTIONS).poll_interval(),
			notify::Config::default().poll_interval()
		);
	}

	#[test]
	fn explicit_poll_uses_configured_interval() {
		let interval = std::time::Duration::from_millis(1234);
		assert_eq!(
			notify_config(Watcher::Poll(interval), OPTIONS).poll_interval(),
			Some(interval)
		);
	}

	#[test]
	fn notify_config_preserves_symlink_policy() {
		for follow_symlinks in [true, false] {
			let options = WatcherOptions {
				follow_symlinks,
				..OPTIONS
			};
			assert_eq!(
				notify_config(Watcher::Native, options).follow_symlinks(),
				follow_symlinks
			);
		}
	}

	#[test]
	fn notify_config_only_leaves_out_access_events() {
		let all = notify_config(Watcher::Native, OPTIONS).event_kinds();
		assert_eq!(all, notify::Config::default().event_kinds());
		let options = WatcherOptions {
			access_events: false,
			..OPTIONS
		};
		assert_eq!(
			notify_config(Watcher::Native, options).event_kinds(),
			notify::EventKindMask::CORE
		);
	}

	fn watch_op(path: &str) -> PathOp {
		PathOp::watch_non_recursive(path)
	}

	#[test]
	#[allow(
		clippy::result_large_err,
		reason = "the error type is notify's UpdatePathsError"
	)]
	fn batch_carries_on_after_failed_operations() {
		let mut attempted = Vec::new();
		let result = apply_batch(
			vec![watch_op("a"), watch_op("b"), watch_op("c"), watch_op("d")],
			|ops| {
				let mut ops = ops.into_iter();
				while let Some(op) = ops.next() {
					attempted.push(op.as_path().to_owned());
					if matches!(op.as_path().to_str(), Some("b" | "c")) {
						return Err(UpdatePathsError::new(
							notify::Error::path_not_found(),
							Some(op),
							ops.collect(),
						));
					}
				}
				Ok(())
			},
		);

		assert_eq!(
			attempted,
			["a", "b", "c", "d"].map(PathBuf::from).to_vec(),
			"every operation should be attempted once"
		);
		assert_eq!(
			result
				.errors
				.iter()
				.map(|(path, _)| path.clone())
				.collect::<Vec<_>>(),
			["b", "c"].map(PathBuf::from).to_vec()
		);
		assert!(result
			.errors
			.iter()
			.all(|(_, error)| matches!(error.kind, notify::ErrorKind::PathNotFound)));
		assert!(result.commit_error.is_none());
	}

	#[test]
	#[allow(
		clippy::result_large_err,
		reason = "the error type is notify's UpdatePathsError"
	)]
	fn batch_failure_without_an_operation_is_a_commit_error() {
		let mut calls = 0;
		let result = apply_batch(vec![watch_op("a"), watch_op("b")], |_| {
			calls += 1;
			Err(UpdatePathsError::new(
				notify::Error::generic("stream failed to start"),
				None,
				vec![watch_op("b")],
			))
		});

		assert_eq!(calls, 1, "a batch-wide failure should not be retried");
		assert!(result.errors.is_empty());
		assert!(matches!(
			result.commit_error.map(|error| error.kind),
			Some(notify::ErrorKind::Generic(message)) if message == "stream failed to start"
		));
	}

	#[test]
	fn native_batch_watches_the_paths_around_a_missing_one(
	) -> Result<(), Box<dyn std::error::Error>> {
		let dir = tempfile::tempdir()?;
		let first = dir.path().join("first");
		let missing = dir.path().join("missing");
		let last = dir.path().join("last");
		std::fs::create_dir(&first)?;
		std::fs::create_dir(&last)?;

		let mut watcher =
			notify::RecommendedWatcher::new(ignore_events, notify::Config::default())?;
		let result = Backend::update_batch(
			&mut watcher,
			&[],
			&[
				(first.clone(), RecursiveMode::NonRecursive),
				(missing.clone(), RecursiveMode::NonRecursive),
				(last.clone(), RecursiveMode::NonRecursive),
			],
		);

		assert!(result.commit_error.is_none(), "{:?}", result.commit_error);
		assert_eq!(
			result
				.errors
				.iter()
				.map(|(path, _)| path.clone())
				.collect::<Vec<_>>(),
			vec![missing]
		);
		if let Ok(registrations) = notify::Watcher::watched_paths(&watcher) {
			let paths: Vec<_> = registrations.into_iter().map(|reg| reg.path).collect();
			assert!(paths.contains(&first), "{paths:?}");
			assert!(paths.contains(&last), "{paths:?}");
		}
		Ok(())
	}

	#[test]
	fn max_files_watch_is_always_a_resource_error() {
		let error = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
		assert_eq!(
			classify_resource_error(&error),
			Some(ResourceError::Watches)
		);
	}

	#[cfg(any(target_os = "linux", target_os = "android"))]
	#[test]
	fn linux_enospc_is_too_many_watches() {
		let watches = notify::Error::io(io::Error::from_raw_os_error(28));
		assert_eq!(
			classify_resource_error(&watches),
			Some(ResourceError::Watches)
		);
	}

	#[cfg(unix)]
	#[test]
	fn unix_handle_errno_values_are_classified() {
		let process_handles = notify::Error::io(io::Error::from_raw_os_error(24));
		let system_handles = notify::Error::io(io::Error::from_raw_os_error(23));
		assert_eq!(
			classify_resource_error(&process_handles),
			Some(ResourceError::Handles)
		);
		assert_eq!(
			classify_resource_error(&system_handles),
			Some(ResourceError::Handles)
		);
	}

	#[cfg(windows)]
	#[test]
	fn windows_error_four_is_too_many_handles() {
		let error = notify::Error::io(io::Error::from_raw_os_error(4));
		assert_eq!(
			classify_resource_error(&error),
			Some(ResourceError::Handles)
		);
	}
}
