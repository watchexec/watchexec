use std::{
	collections::HashSet,
	io,
	path::{Path, PathBuf},
};

use ignore_files::{IgnoreFile, IgnoreFilesFromOriginArgs};
use miette::{miette, IntoDiagnostic, Result};
use project_origins::ProjectType;
use tracing::{debug, info, warn};
use watchexec::paths::common_prefix;

use crate::args::{command::CommandArgs, filtering::FilteringArgs, Args};

/// The home directory, canonicalised. One that cannot be resolved, as when HOME names a
/// directory that does not exist, is treated as no home directory.
async fn canonical_home(home: Option<PathBuf>) -> Option<PathBuf> {
	let home = home?;
	match canonicalize(&home).await {
		Ok(dir) => Some(dir),
		Err(err) => {
			debug!(?home, %err, "home directory cannot be resolved, ignoring it");
			None
		}
	}
}

pub async fn project_origin(
	FilteringArgs {
		project_origin,
		recursive_paths,
		non_recursive_paths,
		..
	}: &FilteringArgs,
	CommandArgs { workdir, .. }: &CommandArgs,
) -> Result<PathBuf> {
	let project_origin = if let Some(origin) = project_origin {
		debug!(?origin, "project origin override");
		canonicalize(origin).await.into_diagnostic()?
	} else {
		let homedir = canonical_home(dirs::home_dir()).await;
		debug!(?homedir, "home directory");

		// The watched paths aren't resolved yet at this point (that needs the origin), so do it
		// here against the workdir, without canonicalising, so that missing paths aren't fatal.
		let paths = watch_candidates(recursive_paths, non_recursive_paths, workdir.as_deref());
		debug!(?paths, "candidate paths for origin discovery");

		let homedir_requested = homedir
			.as_ref()
			.map_or(false, |home| paths.iter().any(|path| path == home));
		debug!(
			?homedir_requested,
			"resolved whether the homedir is explicitly requested"
		);

		let mut origins = HashSet::new();
		for path in &paths {
			origins.extend(project_origins::origins(path).await);
		}

		match (homedir, homedir_requested) {
			(Some(ref dir), false) if origins.contains(dir) => {
				debug!("removing homedir from origins");
				origins.remove(dir);
			}
			_ => {}
		}

		if origins.is_empty() {
			debug!("no origins, using current directory");
			origins.insert(workdir.clone().unwrap());
		}

		debug!(?origins, "resolved all project origins");

		canonicalize(
			common_prefix(&origins)
				.ok_or_else(|| miette!("no common prefix, but this should never fail"))?,
		)
		.await
		.into_diagnostic()?
	};
	debug!(?project_origin, "resolved common/project origin");

	Ok(project_origin)
}

/// `dunce::canonicalize` only strips the `\\?\` prefix off verbatim *disk* paths, so canonicalising
/// inside a network share yields `\\?\UNC\server\share\...`, which many programs (notably the Go
/// toolchain) refuse as a working directory. In that case keep the uncanonicalised path, as long as
/// it isn't verbatim itself.
fn prefer_non_verbatim(canonical: PathBuf, original: PathBuf) -> PathBuf {
	if is_verbatim(&canonical) && !is_verbatim(&original) {
		original
	} else {
		canonical
	}
}

fn is_verbatim(path: &Path) -> bool {
	path.as_os_str().as_encoded_bytes().starts_with(br"\\?\")
}

/// Canonicalises without leaving a verbatim `\\?\C:\...` path behind, which is what
/// `tokio::fs::canonicalize` returns on Windows and what the rest of the CLI avoids.
pub(crate) async fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
	let path = path.as_ref();
	let canonical = tokio::fs::canonicalize(path).await?;
	Ok(prefer_non_verbatim(
		dunce::simplified(&canonical).to_owned(),
		path.to_owned(),
	))
}

/// Resolves the paths given with `-w` / `-W` against the workdir, for use as starting points of
/// origin discovery. Relative paths are joined onto the workdir; the `/dev/null` sentinel (which
/// means "watch nothing") is skipped. If nothing is left, the workdir itself is the only candidate.
fn watch_candidates(
	recursive_paths: &[PathBuf],
	non_recursive_paths: &[PathBuf],
	workdir: Option<&Path>,
) -> Vec<PathBuf> {
	let mut paths: Vec<PathBuf> = recursive_paths
		.iter()
		.chain(non_recursive_paths)
		.filter(|path| path.as_path() != Path::new("/dev/null"))
		.map(|path| {
			if path.is_absolute() {
				path.clone()
			} else {
				workdir.map_or_else(|| path.clone(), |wd| wd.join(path))
			}
		})
		.collect();

	if paths.is_empty() {
		if let Some(workdir) = workdir {
			paths.push(workdir.to_owned());
		}
	}

	paths
}

pub async fn vcs_types(origin: &Path) -> Vec<ProjectType> {
	let vcs_types = project_origins::types(origin)
		.await
		.into_iter()
		.filter(|pt| pt.is_vcs())
		.collect::<Vec<_>>();
	info!(?vcs_types, "effective vcs types");
	vcs_types
}

pub async fn ignores(args: &Args) -> Result<Vec<IgnoreFile>> {
	let origin = args.filtering.project_origin.clone().unwrap();
	// Relative paths are looked up in the project origin first, then where watchexec was started.
	let explicit_ignores = args.filtering.ignore_files.iter().map(|path| {
		let in_origin = origin.join(path);
		if in_origin.exists() {
			in_origin
		} else {
			path.clone()
		}
	});
	if args.filtering.no_discover_ignore {
		return Ok(explicit_ignores
			.rev()
			.map(|path| IgnoreFile {
				path,
				applies_in: Some(origin.clone()),
				applies_to: None,
			})
			.collect());
	}

	let vcs_types = vcs_types(&origin).await;
	let mut skip_git_global_excludes = false;
	let mut project_git_global_excludes = Vec::new();

	let mut ignores = if args.filtering.no_project_ignore {
		Vec::new()
	} else {
		let (mut ignores, errors) = ignore_files::from_origin(
			IgnoreFilesFromOriginArgs::new_unchecked(
				&origin,
				args.filtering.paths.iter().map(PathBuf::from),
				explicit_ignores,
			)
			.canonicalise()
			.await
			.into_diagnostic()?,
		)
		.await;

		for err in errors {
			warn!("while discovering project-local ignore files: {}", err);
		}
		debug!(?ignores, "discovered ignore files from project origin");

		if !vcs_types.is_empty() {
			let mut filtered = Vec::with_capacity(ignores.len());
			for ig in ignores {
				if let Some(pt) = ig.applies_to {
					if pt.is_vcs() && !vcs_types.contains(&pt) {
						continue;
					}
				}
				if matches!(
					ig,
					IgnoreFile {
						applies_to: Some(ProjectType::Git),
						applies_in: None,
						..
					}
				) {
					warn!("project git config overrides the global excludes");
					skip_git_global_excludes = true;
					project_git_global_excludes.push(ig);
				} else {
					filtered.push(ig);
				}
			}
			ignores = filtered;
			debug!(?ignores, "filtered ignores to only those for project vcs");
		}

		ignores
	};

	let global_ignores = if args.filtering.no_global_ignore {
		Vec::new()
	} else {
		let (mut global_ignores, errors) = ignore_files::from_environment(Some("watchexec")).await;
		for err in errors {
			warn!("while discovering global ignore files: {}", err);
		}
		debug!(?global_ignores, "discovered ignore files from environment");

		if skip_git_global_excludes {
			global_ignores = global_ignores
				.into_iter()
				.filter(|gig| {
					!matches!(
						gig,
						IgnoreFile {
							applies_to: Some(ProjectType::Git),
							applies_in: None,
							..
						}
					)
				})
				.collect::<Vec<_>>();
			debug!(
				?global_ignores,
				"filtered global ignores to exclude global git ignores"
			);
		}

		global_ignores
	};

	ignores.extend(global_ignores.into_iter().filter(|ig| match ig.applies_to {
		Some(pt) if pt.is_vcs() => vcs_types.contains(&pt),
		_ => true,
	}));
	ignores.extend(project_git_global_excludes);
	debug!(
		?ignores,
		?vcs_types,
		"combined and applied overall vcs filter over ignores"
	);

	if args.filtering.no_project_ignore {
		ignores = ignores
			.into_iter()
			.filter(|ig| {
				!ig.applies_in
					.as_ref()
					.map_or(false, |p| p.starts_with(&origin))
			})
			.collect::<Vec<_>>();
		debug!(
			?ignores,
			"filtered ignores to exclude project-local ignores"
		);
	}

	if args.filtering.no_global_ignore {
		ignores = ignores
			.into_iter()
			.filter(|ig| ig.applies_in.is_some())
			.collect::<Vec<_>>();
		debug!(?ignores, "filtered ignores to exclude global ignores");
	}

	if args.filtering.no_vcs_ignore {
		ignores = ignores
			.into_iter()
			.filter(|ig| ig.applies_to.is_none())
			.collect::<Vec<_>>();
		debug!(?ignores, "filtered ignores to exclude VCS-specific ignores");
	}

	// These were asked for by name, so they're added after the filters above, which are for
	// discovered files. Earlier files take precedence, and the last flag should win.
	ignores.splice(
		0..0,
		args.filtering
			.ignore_files
			.iter()
			.rev()
			.map(|ig| IgnoreFile {
				applies_to: None,
				applies_in: None,
				path: if ig.exists() {
					ig.clone()
				} else {
					origin.join(ig)
				},
			}),
	);
	debug!(
		?ignores,
		?args.filtering.ignore_files,
		"combined with ignore files from command line / env"
	);

	info!(files=?ignores.iter().map(|ig| ig.path.as_path()).collect::<Vec<_>>(), "found some ignores");
	Ok(ignores)
}

#[cfg(test)]
mod tests {
	use clap::Parser;

	use super::*;
	use crate::args::Args;

	fn args_in(workdir: &Path, extra: &[&str]) -> Args {
		let mut args = Args::parse_from(
			std::iter::once("watchexec")
				.chain(extra.iter().copied())
				.chain(std::iter::once("true")),
		);
		args.command.workdir = Some(workdir.to_owned());
		args
	}

	#[tokio::test]
	async fn explicit_ignore_files_are_found_in_the_origin_or_the_launch_directory() {
		// Tests run in the crate directory, so this file is in the launch directory.
		let file = Path::new("Cargo.toml");
		let tmp = tempfile::tempdir().unwrap();
		let origin = dunce::canonicalize(tmp.path()).unwrap();
		let paths = |flags: &'static [&'static str]| {
			let mut args = args_in(&origin, flags);
			args.filtering.project_origin = Some(origin.clone());
			args.filtering.ignore_files = vec![file.into()];
			async move {
				let files = ignores(&args).await.unwrap();
				files.into_iter().map(|ig| ig.path).collect::<Vec<_>>()
			}
		};

		for flags in [
			&[][..],
			&["--no-discover-ignore"],
			&["--no-project-ignore"],
			&["--no-global-ignore"],
			&["--no-project-ignore", "--no-global-ignore"],
			&[
				"--no-project-ignore",
				"--no-global-ignore",
				"--no-vcs-ignore",
			],
		] {
			let found = paths(flags).await;
			assert!(
				found.iter().any(|path| path.ends_with(file)),
				"{flags:?}: {found:?}"
			);
			assert!(
				found.iter().all(|path| path.exists()),
				"{flags:?}: {found:?}"
			);
		}

		// A file in the origin still wins when only one of them is read.
		std::fs::write(origin.join(file), "").unwrap();
		assert_eq!(paths(&["--no-discover-ignore"]).await, [origin.join(file)]);
	}

	async fn origin_in(workdir: &Path, extra: &[&str]) -> PathBuf {
		let args = args_in(workdir, extra);
		project_origin(&args.filtering, &args.command)
			.await
			.expect("origin should resolve")
	}

	/// The origin has to be discovered by walking up from the watched paths (or the workdir when
	/// there are none), so running from anywhere inside a project must find the same origin, not
	/// whichever directory happens to be current.
	#[tokio::test]
	async fn discovers_the_same_origin_from_anywhere_in_the_project() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let root = tmp.path().join("project");
		let deep = root.join("deep");
		let sub = deep.join("sub");
		std::fs::create_dir_all(&sub).expect("create dirs");
		std::fs::write(root.join("Cargo.toml"), "").expect("write marker");

		let from_root = origin_in(&root, &[]).await;
		let from_deep = origin_in(&deep, &[]).await;
		let from_sub = origin_in(&sub, &[]).await;

		assert_eq!(
			from_deep, from_root,
			"origin from {deep:?} should be the same as from {root:?}"
		);
		assert_eq!(
			from_sub, from_root,
			"origin from {sub:?} should be the same as from {root:?}"
		);
		assert_ne!(
			from_sub, sub,
			"origin should not just be the current directory"
		);
	}

	/// Same, but for a path given with '-w' rather than the workdir.
	#[tokio::test]
	async fn discovers_the_origin_of_a_watched_path() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let root = tmp.path().join("project");
		let sub = root.join("deep").join("sub");
		let outside = tmp.path().join("outside");
		std::fs::create_dir_all(&sub).expect("create dirs");
		std::fs::create_dir_all(&outside).expect("create dirs");
		std::fs::write(root.join("Cargo.toml"), "").expect("write marker");

		let watched = origin_in(&outside, &["-w", sub.to_str().expect("utf-8 path")]).await;
		assert_eq!(
			watched,
			origin_in(&root, &[]).await,
			"origin of watched {sub:?} should be the project origin"
		);
	}

	/// A home directory that does not exist, as HOME is in a Nix build or for a service with no
	/// home, is no home directory: it must not stop watchexec from starting.
	#[tokio::test]
	async fn a_missing_home_directory_is_none() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let missing = tmp.path().join("homeless-shelter");
		assert_eq!(canonical_home(Some(missing)).await, None);
		assert_eq!(
			canonical_home(Some(tmp.path().to_owned())).await,
			Some(canonicalize(tmp.path()).await.expect("canonicalize"))
		);
	}

	/// Only Windows canonicalises to the verbatim form, but the handling is not platform-specific.
	#[tokio::test]
	async fn canonicalize_does_not_return_a_verbatim_path() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let path = canonicalize(tmp.path()).await.expect("canonicalize");
		assert!(
			!path.as_os_str().as_encoded_bytes().starts_with(br"\\?\"),
			"{path:?} is verbatim, so it cannot compare equal to a discovered origin"
		);
	}

	#[test]
	fn keeps_uncanonicalised_path_when_canonical_is_verbatim_unc() {
		assert_eq!(
			prefer_non_verbatim(
				PathBuf::from(r"\\?\UNC\Mac\my-directory"),
				PathBuf::from(r"Z:\my-directory"),
			),
			PathBuf::from(r"Z:\my-directory"),
		);
	}

	#[test]
	fn keeps_canonical_path_when_it_is_not_verbatim() {
		assert_eq!(
			prefer_non_verbatim(PathBuf::from(r"Z:\real"), PathBuf::from(r"Z:\link")),
			PathBuf::from(r"Z:\real"),
		);
	}

	#[test]
	fn keeps_canonical_path_when_original_is_verbatim_too() {
		assert_eq!(
			prefer_non_verbatim(
				PathBuf::from(r"\\?\UNC\Mac\my-directory"),
				PathBuf::from(r"\\?\UNC\Mac\other"),
			),
			PathBuf::from(r"\\?\UNC\Mac\my-directory"),
		);
	}

	#[test]
	fn watch_candidates_resolve_against_the_workdir() {
		let workdir = Path::new("/work/dir");
		assert_eq!(
			watch_candidates(
				&[PathBuf::from("rel"), PathBuf::from("/abs")],
				&[PathBuf::from("nonrec")],
				Some(workdir),
			),
			vec![
				PathBuf::from("/work/dir/rel"),
				PathBuf::from("/abs"),
				PathBuf::from("/work/dir/nonrec"),
			]
		);
	}

	#[test]
	fn watch_candidates_fall_back_to_the_workdir() {
		let workdir = Path::new("/work/dir");
		assert_eq!(
			watch_candidates(&[], &[], Some(workdir)),
			vec![PathBuf::from("/work/dir")]
		);
		assert_eq!(
			watch_candidates(&[PathBuf::from("/dev/null")], &[], Some(workdir)),
			vec![PathBuf::from("/work/dir")],
			"/dev/null means watch nothing, so it isn't a discovery starting point"
		);
	}
}
