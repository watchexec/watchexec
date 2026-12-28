//! A backend which asks a [Watchman](https://facebook.github.io/watchman/) server for changes.
//!
//! Watchman says which files are different since some point in time, not what happened to them. So
//! this reports that something was created, removed, or changed, but no renames or accesses.

use std::{
	ffi::OsString,
	path::{Path, PathBuf},
	sync::{mpsc as sync_mpsc, Arc, Mutex},
	thread,
	time::Duration,
};

use notify::{
	event::{CreateKind, Flag, ModifyKind, RemoveKind},
	Event, EventKind, RecursiveMode,
};
use tokio::{sync::mpsc, task::AbortHandle, time::timeout};
use tracing::{debug, warn};
use watchman_client::{prelude::*, SubscriptionData};

use super::backend::{Backend, BatchWatchResult};

#[allow(deprecated)] // `NewField` is not always right, but nothing else tells creations apart
mod file {
	use serde::Deserialize;
	use watchman_client::prelude::*;

	query_result_type! {
		pub struct File {
			pub name: NameField,
			pub exists: ExistsField,
			pub new: NewField,
			pub kind: FileTypeField,
		}
	}
}
use file::File;

/// How long to wait before connecting again, after each failure in a row.
const RETRIES: [Duration; 4] = [
	Duration::from_millis(50),
	Duration::from_millis(500),
	Duration::from_secs(2),
	Duration::from_secs(5),
];

/// How often to ask for changes without being notified of any.
///
/// Watchman only notifies once nothing has changed for a moment, 20 ms by default, in any of the
/// directory that it watches. So a program that writes all the time would keep it quiet forever.
const ASK_ANYWAY: Duration = Duration::from_millis(500);

type Handler = Arc<Mutex<dyn FnMut(notify::Result<Event>) + Send>>;
type Reply<T> = sync_mpsc::SyncSender<T>;

enum Command {
	Watch(PathBuf, RecursiveMode, Reply<notify::Result<AbortHandle>>),
}

/// Dropping this ends its thread, along with every subscription.
pub(super) struct Watchman {
	commands: mpsc::UnboundedSender<Command>,
	watches: std::collections::HashMap<PathBuf, AbortHandle>,
}

impl Watchman {
	pub(super) fn new(mut handler: impl notify::EventHandler) -> notify::Result<Self> {
		let handler: Handler = Arc::new(Mutex::new(move |event| handler.handle_event(event)));
		let (commands, mut receiver) = mpsc::unbounded_channel();
		// The backend is called from inside a runtime, and has to wait for Watchman's answers.
		thread::Builder::new()
			.name("watchman".into())
			.spawn(move || {
				let runtime = match tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()
				{
					Ok(runtime) => runtime,
					Err(error) => {
						(handler.lock().expect("event handler panicked"))(Err(notify::Error::io(
							error,
						)));
						return;
					}
				};
				runtime.block_on(async move {
					while let Some(Command::Watch(path, mode, reply)) = receiver.recv().await {
						let handler = handler.clone();
						tokio::spawn(async move {
							let _ = reply.send(start(path, mode, handler).await);
						});
					}
				});
			})
			.map_err(notify::Error::io)?;
		Ok(Self {
			commands,
			watches: Default::default(),
		})
	}
}

impl Backend for Watchman {
	fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
		let gone = || notify::Error::generic("the Watchman thread has stopped");
		let (reply, answer) = sync_mpsc::sync_channel(1);
		self.commands
			.send(Command::Watch(path.into(), mode, reply))
			.map_err(|_| gone())?;
		let watch = answer.recv().map_err(|_| gone())??;
		if let Some(previous) = self.watches.insert(path.into(), watch) {
			previous.abort();
		}
		Ok(())
	}

	fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
		self.watches
			.remove(path)
			.ok_or_else(notify::Error::watch_not_found)?
			.abort();
		Ok(())
	}

	fn update_batch(
		&mut self,
		unwatches: &[PathBuf],
		watches: &[(PathBuf, RecursiveMode)],
	) -> BatchWatchResult {
		let removed = unwatches
			.iter()
			.map(|path| (path, self.unwatch(path)))
			.collect::<Vec<_>>();
		let errors = removed
			.into_iter()
			.chain(
				watches
					.iter()
					.map(|(path, mode)| (path, self.watch(path, *mode))),
			)
			.filter_map(|(path, result)| Some((path.clone(), result.err()?)))
			.collect();
		BatchWatchResult {
			errors,
			commit_error: None,
		}
	}
}

/// What to subscribe to, for one watched path.
struct Watch {
	/// The path as it was given, which events should start with.
	given: PathBuf,
	/// The canonical path of the watched directory, or of the one which a watched file is in.
	directory: PathBuf,
	/// The name of a watched file.
	file: Option<OsString>,
	mode: RecursiveMode,
}

impl Watch {
	fn expression(&self) -> Option<Expr> {
		if let Some(file) = &self.file {
			Some(Expr::Name(NameTerm {
				paths: vec![file.into()],
				wholename: true,
			}))
		} else if self.mode == RecursiveMode::NonRecursive {
			Some(Expr::DirName(DirNameTerm {
				path: PathBuf::new(),
				depth: Some(RelOp::Equal(0)),
			}))
		} else {
			None
		}
	}

	fn event(&self, file: &File) -> Option<Event> {
		let directory = matches!(*file.kind, FileType::Directory);
		let kind = if !*file.exists {
			EventKind::Remove(if directory {
				RemoveKind::Folder
			} else {
				RemoveKind::File
			})
		} else if *file.new {
			EventKind::Create(if directory {
				CreateKind::Folder
			} else {
				CreateKind::File
			})
		} else if directory {
			// This is from something in it, which is reported by itself.
			return None;
		} else {
			EventKind::Modify(ModifyKind::Any)
		};
		let path = if self.file.is_some() {
			self.given.clone()
		} else {
			self.given.join(&*file.name)
		};
		Some(Event::new(kind).add_path(path))
	}
}

async fn start(
	path: PathBuf,
	mode: RecursiveMode,
	handler: Handler,
) -> notify::Result<AbortHandle> {
	let metadata = std::fs::metadata(&path).map_err(|error| {
		if error.kind() == std::io::ErrorKind::NotFound {
			notify::Error::path_not_found().add_path(path.clone())
		} else {
			notify::Error::io(error).add_path(path.clone())
		}
	})?;
	let canonical = |directory: &Path| {
		std::fs::canonicalize(directory)
			.map_err(|error| notify::Error::io(error).add_path(directory.into()))
	};
	let watch = if metadata.is_dir() {
		Watch {
			directory: canonical(&path)?,
			file: None,
			given: path,
			mode,
		}
	} else {
		Watch {
			directory: canonical(path.parent().unwrap_or(&path))?,
			file: path.file_name().map(ToOwned::to_owned),
			given: path,
			mode,
		}
	};

	let mut clock = None;
	// Connect before returning, to report errors, and so that no change after this is missed.
	let connection = Connection::new(&watch, &mut clock).await.map_err(|error| {
		notify::Error::generic(&error.to_string()).add_path(watch.given.clone())
	})?;
	Ok(tokio::spawn(run(watch, connection, clock, handler)).abort_handle())
}

struct Connection {
	client: Client,
	root: ResolvedRoot,
	/// Only tells when to ask what has changed. This way, nothing is reported twice.
	subscription: watchman_client::Subscription<NameOnly>,
}

impl Connection {
	/// Subscribe to changes. This sets the clock to now, if it isn't set yet.
	async fn new(
		watch: &Watch,
		clock: &mut Option<ClockSpec>,
	) -> Result<Self, watchman_client::Error> {
		// This starts the server if needed.
		let client = Connector::new().connect().await?;
		let root = client
			.resolve_root(CanonicalPath::with_canonicalized_path(
				watch.directory.clone(),
			))
			.await?;
		debug!(?root, "watching through Watchman");
		let since = if let Some(clock) = clock.clone() {
			clock
		} else {
			clock
				.insert(client.clock(&root, SyncTimeout::Default).await?)
				.clone()
		};
		let (subscription, _) = client
			.subscribe::<NameOnly>(
				&root,
				SubscribeRequest {
					since: Some(Clock::Spec(since)),
					expression: watch.expression(),
					empty_on_fresh_instance: true,
					..Default::default()
				},
			)
			.await?;
		Ok(Self {
			client,
			root,
			subscription,
		})
	}

	/// What has changed since the clock, which this moves.
	async fn changes(
		&self,
		watch: &Watch,
		clock: &mut Option<ClockSpec>,
	) -> Result<Vec<Event>, watchman_client::Error> {
		let result = self
			.client
			.query::<File>(
				&self.root,
				QueryRequestCommon {
					since: clock.clone().map(Clock::Spec),
					expression: watch.expression(),
					empty_on_fresh_instance: true,
					// Otherwise, it writes a file to know that it's up to date.
					sync_timeout: SyncTimeout::DisableCookie,
					..Default::default()
				},
			)
			.await?;
		if let Clock::Spec(now) = result.clock {
			*clock = Some(now);
		}
		if result.is_fresh_instance {
			// The server started again, or lost track, and doesn't know what changed.
			return Ok(vec![Event::new(EventKind::Other)
				.set_flag(Flag::Rescan)
				.add_path(watch.given.clone())]);
		}
		let mut files = result.files.unwrap_or_default();
		// The newest change is first.
		files.reverse();
		Ok(files.iter().filter_map(|file| watch.event(file)).collect())
	}
}

/// Pass on changes. If the connection is lost, resume from where it was.
async fn run(
	watch: Watch,
	mut connection: Connection,
	mut clock: Option<ClockSpec>,
	handler: Handler,
) {
	let send = |event| (handler.lock().expect("event handler panicked"))(event);
	loop {
		let error = loop {
			match timeout(ASK_ANYWAY, connection.subscription.next()).await {
				Err(_) | Ok(Ok(SubscriptionData::FilesChanged(_))) => {}
				Ok(Ok(SubscriptionData::Canceled)) => {
					send(Err(notify::Error::generic("Watchman stopped watching")
						.add_path(watch.given.clone())));
					return;
				}
				Ok(Ok(_)) => continue,
				Ok(Err(error)) => break error,
			}
			match connection.changes(&watch, &mut clock).await {
				Ok(events) => events.into_iter().for_each(|event| send(Ok(event))),
				Err(error) => break error,
			}
		};

		warn!(%error, "lost the connection to Watchman");
		let mut last = error;
		let mut again = None;
		for delay in RETRIES {
			tokio::time::sleep(delay).await;
			match Connection::new(&watch, &mut clock).await {
				Ok(new) => {
					again = Some(new);
					break;
				}
				Err(error) => last = error,
			}
		}
		let Some(new) = again else {
			send(Err(notify::Error::generic(&format!(
				"lost the connection to Watchman: {last}"
			))
			.add_path(watch.given.clone())));
			return;
		};
		connection = new;
	}
}
