//! Restic repository operations, built on `rustic_core`.
//!
//! Everything in here works on an already constructed repository, so it does not care whether the data lives
//! in R2, another S3-compatible store or (in the tests) a local directory.

use crate::r2::ResticRepository;
use crate::rustic_backends::r2_backend::R2Backend;
use crate::rustic_progress::ProgressBar;
use anyhow::{Context, anyhow, bail};
use opendal::Operator;
use rustic_core::repofile::{SnapshotFile, SnapshotId};
use rustic_core::{
    BackupOptions, ConfigOptions, FullIndex, IndexedStatus, KeepOptions, KeyOptions, LimitOption,
    LocalDestination, LocalSourceFilterOptions, LsOptions, OpenStatus, PathList, PruneOptions,
    Repository, RepositoryOptions, RestoreOptions, SnapshotGroupCriterion, SnapshotOptions,
    StringList,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub type OpenRepository = Repository<ProgressBar, OpenStatus>;
/// An opened repository with its complete index in memory.
type IndexedRepository = Repository<ProgressBar, IndexedStatus<FullIndex, OpenStatus>>;

/// Gitignore-style file that excludes paths from backups, looked up in every backed-up directory.
pub const IGNORE_FILENAME: &str = ".r2ignore";

/// Build a (not yet opened) repository on top of any opendal operator.
pub fn repository_from_operator(
    operator: Operator,
    location: String,
    password: &str,
    use_cache: bool,
) -> anyhow::Result<ResticRepository> {
    let repo_opts = RepositoryOptions::default()
        .password(password)
        .no_cache(!use_cache);

    let backends = R2Backend::from_operator(operator, location)?.into_backends();

    Ok(Repository::new_with_progress(
        &repo_opts,
        &backends,
        ProgressBar::default(),
    )?)
}

/// Whether a restic repository was already initialized at this location.
pub fn is_initialized(repo: &ResticRepository) -> anyhow::Result<bool> {
    Ok(repo
        .config_id()
        .context("Could not check the bucket for an existing restic repository")?
        .is_some())
}

/// Open an existing repository, with readable errors for the two usual problems:
/// nothing was initialized yet, or the password is wrong.
pub fn open_repository(repo: ResticRepository) -> anyhow::Result<OpenRepository> {
    if !is_initialized(&repo)? {
        bail!("No restic repository found in this bucket. Run `r2-d2 init` first.");
    }

    repo.open().map_err(|err| {
        if err.is_incorrect_password() {
            anyhow!("The repository password (`R2_REPO_PASSWORD`) does not match this repository.")
        } else {
            anyhow::Error::from(err).context("Could not open the restic repository")
        }
    })
}

/// Initialize the repository unless that already happened.
///
/// Returns `true` when a new repository was created.
/// An existing repository is opened once, to make sure the configured password fits.
pub fn init_repository(repo: ResticRepository) -> anyhow::Result<bool> {
    if is_initialized(&repo)? {
        open_repository(repo)?;
        return Ok(false);
    }

    repo.init(&KeyOptions::default(), &ConfigOptions::default())
        .context("Could not initialize the restic repository")?;

    Ok(true)
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct BackupRequest {
    pub paths: Vec<PathBuf>,
    /// Exclude patterns, see [`exclude_to_glob`].
    pub excludes: Vec<String>,
    /// Files with one exclude pattern per line.
    pub exclude_files: Vec<PathBuf>,
    pub tags: Vec<String>,
    pub host: Option<String>,
    /// Time to store in the snapshot instead of now (RFC 3339, e.g. `2026-01-31T12:00:00+01:00`).
    pub time: Option<String>,
    /// Go through the motions without writing anything to the repository.
    pub dry_run: bool,
}

/// Turn a restic-style exclude pattern into the glob override that rustic expects.
///
/// - `*.log` or `node_modules` match at any depth,
/// - `build/cache` also matches at any depth (like restic, unlike a `.gitignore`),
/// - `/abs/path` only matches that exact absolute path.
///
/// Returns `None` for blank lines and `#` comments (useful for exclude files).
/// Negated patterns (`!keep.txt`, "do back this up after all") are refused: rustic's overrides have no
/// equivalent, and guessing would silently leave files out of the backup.
pub fn exclude_to_glob(pattern: &str) -> anyhow::Result<Option<String>> {
    let pattern = pattern.trim();

    if pattern.is_empty() || pattern.starts_with('#') {
        return Ok(None);
    }

    if pattern.starts_with('!') {
        bail!(
            "Exclude pattern `{pattern}` is not supported: patterns starting with `!` (re-include) can not be combined with excludes. Use a `{IGNORE_FILENAME}` file for that, it follows the .gitignore rules."
        );
    }

    let inner = pattern.trim_end_matches('/');
    let is_anchored = pattern.starts_with('/') || pattern.starts_with("**/");

    // rustic treats a bare glob as "only include this" and a `!glob` as "exclude this".
    if !is_anchored && inner.contains('/') {
        Ok(Some(format!("!**/{pattern}")))
    } else {
        Ok(Some(format!("!{pattern}")))
    }
}

fn collect_exclude_globs(request: &BackupRequest) -> anyhow::Result<Vec<String>> {
    let mut globs = Vec::new();

    for pattern in &request.excludes {
        globs.extend(exclude_to_glob(pattern)?);
    }

    for file in &request.exclude_files {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("Could not read exclude file `{}`", file.display()))?;

        for line in text.lines() {
            let glob = exclude_to_glob(line)
                .with_context(|| format!("In exclude file `{}`", file.display()))?;
            globs.extend(glob);
        }
    }

    Ok(globs)
}

/// Restic stores absolute paths in its snapshots, which is also what makes restoring to the original
/// location possible. So resolve everything up front (this also verifies that the paths exist).
fn absolute_sources(paths: &[PathBuf]) -> anyhow::Result<PathList> {
    if paths.is_empty() {
        bail!("Nothing to back up: no paths given.");
    }

    let absolute = paths
        .iter()
        .map(|path| {
            path.canonicalize()
                .with_context(|| format!("Can not back up `{}`", path.display()))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    Ok(absolute.into_iter().collect::<PathList>().merge())
}

/// Create a new snapshot of the requested paths.
///
/// Deduplication and the choice of a parent snapshot (to skip unchanged files) are handled by rustic.
pub fn backup(
    repo: ResticRepository,
    request: &BackupRequest,
) -> anyhow::Result<SnapshotFile> {
    let source = absolute_sources(&request.paths)?;
    let globs = collect_exclude_globs(request)?;

    let repo = open_repository(repo)?
        .to_indexed_ids()
        .context("Could not read the repository index")?;

    let filter_opts = LocalSourceFilterOptions::default()
        .globs(globs)
        .custom_ignorefiles(vec![IGNORE_FILENAME.to_string()]);

    let backup_opts = BackupOptions::default()
        .dry_run(request.dry_run)
        .ignore_filter_opts(filter_opts);

    let mut snapshot_opts = SnapshotOptions::default();
    for tag in &request.tags {
        snapshot_opts = snapshot_opts.add_tags(tag)?;
    }
    if let Some(host) = &request.host {
        snapshot_opts = snapshot_opts.host(host.clone());
    }
    if let Some(time) = &request.time {
        snapshot_opts.time = Some(time.trim().parse().map_err(|_| {
            anyhow!(
                "`{time}` is not a valid --time: use a date and time with UTC offset, like `2026-01-31T12:00:00+01:00`."
            )
        })?);
    }

    let snapshot = snapshot_opts.to_snapshot()?;

    repo.backup(&backup_opts, &source, snapshot)
        .context("Backup failed")
}

/// The snapshots in the repository that match the filter, oldest first.
pub fn snapshots(
    repo: ResticRepository,
    filter: &SnapshotFilter,
) -> anyhow::Result<Vec<SnapshotFile>> {
    let repo = open_repository(repo)?;

    let mut snapshots = repo
        .get_matching_snapshots(|snapshot| filter.matches(snapshot))
        .context("Could not list the snapshots")?;
    snapshots.sort_by_key(|snapshot| snapshot.time);

    Ok(snapshots)
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct RestoreRequest {
    /// (Prefix of) a snapshot id, or `latest`.
    pub snapshot: String,
    /// Which snapshots `latest` chooses from; a snapshot given by id has to match as well.
    pub filter: SnapshotFilter,
    /// Restore only this file or directory of the snapshot (restic: `snapshot:path`), an absolute path.
    /// Below a `target` the contents of a directory go directly into the target.
    pub subpath: Option<PathBuf>,
    /// Restore only these files and directories of the snapshot (absolute paths). Below a `target` they keep
    /// their full path, like a complete restore does.
    pub includes: Vec<PathBuf>,
    /// Restore below this directory instead of to the original paths.
    pub target: Option<PathBuf>,
    /// Remove files in the destination that are not part of the snapshot.
    pub delete: bool,
    /// Compare existing files by content instead of trusting size and modification time.
    pub verify_existing: bool,
    /// Only work out what would happen.
    pub dry_run: bool,
}

/// What a restore is going to do (or, for a dry run, would do).
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct RestoreSummary {
    /// The paths in the snapshot that are restored, and for each where it goes (same order).
    pub sources: Vec<String>,
    pub destinations: Vec<PathBuf>,
    /// Whether only a part of the snapshot was asked for (`snapshot:path` or includes).
    pub is_partial: bool,
    /// Files that do not exist yet.
    pub files_new: u64,
    /// Existing files whose content differs from the snapshot; these get overwritten.
    pub files_overwritten: u64,
    /// Existing files that already match the snapshot.
    pub files_unchanged: u64,
    pub dirs_new: u64,
    /// Files and directories in the destination that are not in the snapshot (removed with `delete`).
    pub additional: u64,
    /// Bytes that have to be fetched from the repository.
    pub restore_size: u64,
    /// Set when the snapshot goes back to its original paths but was made on another machine.
    pub foreign_host: Option<String>,
}

impl RestoreSummary {
    /// Whether the restore changes or removes anything that is currently on disk.
    pub const fn is_destructive(
        &self,
        delete: bool,
    ) -> bool {
        self.files_overwritten > 0 || (delete && self.additional > 0) || self.foreign_host.is_some()
    }
}

/// The hostname rustic would store in a snapshot made right now.
fn current_hostname() -> Option<String> {
    SnapshotOptions::default()
        .to_snapshot()
        .ok()
        .map(|snapshot| snapshot.hostname)
}

/// Refuse restores that would end up somewhere else than the plan suggests.
///
/// Rustic plans without following symlinks but writes through them, and it treats an existing directory
/// as the place to restore into even when the snapshot holds a single file. Both would touch files that the
/// snapshot does not cover, so they are reported instead (nothing is read or changed besides `lstat`).
fn check_destination(
    job: &RestoreJob,
    nodes: impl Iterator<Item = rustic_core::RusticResult<(PathBuf, rustic_core::repofile::Node)>>,
) -> anyhow::Result<()> {
    let root = &job.destination;
    let hint = "Move it out of the way first, or restore somewhere else with --target.";

    let is_symlink = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
    };

    if is_symlink(root) && !job.node.is_symlink() {
        bail!(
            "`{}` is a symbolic link now, restoring would write to wherever it points. {hint}",
            root.display()
        );
    }
    // a link on disk that takes the place of a link from the snapshot is replaced, wherever it points
    let replaces_link = job.node.is_symlink() && is_symlink(root);

    if job.is_file && root.is_dir() && !replaces_link {
        bail!(
            "`{}` is a file in the snapshot but a directory on disk. {hint}",
            root.display()
        );
    }
    if !job.is_file && root.exists() && !root.is_dir() {
        bail!(
            "`{}` is a directory in the snapshot but a file on disk. {hint}",
            root.display()
        );
    }

    for entry in nodes {
        let (path, node) = entry?;
        let on_disk = job.on_disk(&path);

        if !node.is_symlink() && is_symlink(&on_disk) {
            bail!(
                "`{}` is a symbolic link now, restoring would write to wherever it points. {hint}",
                on_disk.display()
            );
        }
    }

    Ok(())
}

/// Symbolic links from the snapshot that are also a symbolic link on disk, and whether that one points
/// somewhere else now.
///
/// Rustic only knows how to create a link, which fails when there already is one: a changed link would be
/// left as it is (with a warning), an unchanged one gives the same warning for nothing. So these are
/// removed right before restoring, and rustic puts them back as they are in the snapshot.
fn existing_symlinks(
    job: &RestoreJob,
    nodes: impl Iterator<Item = rustic_core::RusticResult<(PathBuf, rustic_core::repofile::Node)>>,
) -> anyhow::Result<Vec<(PathBuf, bool)>> {
    let mut links = Vec::new();

    for entry in nodes {
        let (path, node) = entry?;
        if !node.is_symlink() {
            continue;
        }

        let on_disk = job.on_disk(&path);
        if let Ok(target) = std::fs::read_link(&on_disk) {
            let changed = target != node.node_type.to_link();
            links.push((on_disk, changed));
        }
    }

    Ok(links)
}

fn changed_symlinks(
    job: &RestoreJob,
    nodes: impl Iterator<Item = rustic_core::RusticResult<(PathBuf, rustic_core::repofile::Node)>>,
) -> anyhow::Result<u64> {
    let links = existing_symlinks(job, nodes)?;

    Ok(links.iter().filter(|(_, changed)| *changed).count() as u64)
}

fn remove_existing_symlinks(
    job: &RestoreJob,
    nodes: impl Iterator<Item = rustic_core::RusticResult<(PathBuf, rustic_core::repofile::Node)>>,
) -> anyhow::Result<()> {
    for (link, _) in existing_symlinks(job, nodes)? {
        std::fs::remove_file(&link)
            .with_context(|| format!("Could not replace the link `{}`", link.display()))?;
    }

    Ok(())
}

#[derive(Debug, Clone)]
pub struct RestoreOutcome {
    pub snapshot: SnapshotFile,
    pub summary: RestoreSummary,
    /// `false` for a dry run or when the confirmation was declined.
    pub restored: bool,
}

/// One part of a snapshot together with the place it has to go to.
struct RestoreJob {
    /// Path of this part in the snapshot.
    source: String,
    node: rustic_core::repofile::Node,
    destination: PathBuf,
    is_file: bool,
}

impl RestoreJob {
    /// Where an entry of this job ends up. For a single file or link rustic lists the item under its own
    /// name, while the destination already is that item.
    fn on_disk(
        &self,
        relative: &Path,
    ) -> PathBuf {
        if self.is_file {
            self.destination.clone()
        } else {
            self.destination.join(relative)
        }
    }

    /// The job is one symbolic link, not a file or a directory.
    const fn is_single_link(&self) -> bool {
        self.is_file && self.node.is_symlink()
    }

    fn destination(
        &self,
        create: bool,
    ) -> anyhow::Result<LocalDestination> {
        let Some(path) = self.destination.to_str() else {
            bail!(
                "Destination `{}` is not valid unicode.",
                self.destination.display()
            );
        };

        Ok(LocalDestination::new(path, create, self.is_file)?)
    }
}

/// An empty scratch directory, removed again when dropped.
struct EmptyDir(PathBuf);

impl EmptyDir {
    fn new() -> anyhow::Result<Self> {
        let path = std::env::temp_dir().join(format!("r2-d2-plan-{}", rustic_core::Id::random()));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for EmptyDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// Find the snapshot to restore: `latest` (among the snapshots the filter accepts) or (the start of) an id.
fn find_snapshot(
    repo: &OpenRepository,
    snapshot_id: &str,
    filter: &SnapshotFilter,
) -> anyhow::Result<SnapshotFile> {
    if snapshot_id != "latest" && !is_snapshot_id(snapshot_id) {
        bail!("`{snapshot_id}` is not a snapshot id; use (the start of) an id or `latest`.");
    }

    let snapshot = repo
        .get_snapshot_from_str(snapshot_id, |snapshot| filter.matches(snapshot))
        .with_context(|| {
            if snapshot_id == "latest" && !filter.is_empty() {
                format!(
                    "No snapshot found for {} (see `r2-d2 snapshots` for what is available)",
                    filter.describe()
                )
            } else {
                format!(
                    "Snapshot `{snapshot_id}` not found (see `r2-d2 snapshots` for what is available)"
                )
            }
        })?;

    // rustic only applies the filter to `latest`; a snapshot that was asked for by id but is not what the
    // filter describes is more likely a mistake than the intention
    if !filter.matches(&snapshot) {
        bail!(
            "Snapshot `{}` (host `{}`, paths `{}`) does not match {}.",
            short_id(&snapshot),
            snapshot.hostname,
            snapshot.paths,
            filter.describe()
        );
    }

    Ok(snapshot)
}

/// A path given on the command line, the way the snapshot stores it.
///
/// `backup` resolves symbolic links in the paths it is given, but stores links inside those as links. So only
/// the part up to a backed-up path is resolved here (`~/project/a` when `~/project` is a link to what was
/// backed up); the rest is taken literally, also when it is a link on disk now.
fn path_in_snapshot(
    roots: &[PathBuf],
    path: &Path,
) -> PathBuf {
    if roots.iter().any(|root| path.starts_with(root)) {
        return path.to_path_buf();
    }

    for ancestor in path.ancestors() {
        let Ok(resolved) = ancestor.canonicalize() else {
            continue;
        };

        if roots.contains(&resolved)
            && let Ok(rest) = path.strip_prefix(ancestor)
        {
            return resolved.join(rest).components().collect();
        }
    }

    // a directory above the backed-up paths (which needs a target): there are no stored links to mix up
    match path.canonicalize() {
        Ok(resolved) if roots.iter().any(|root| root.starts_with(&resolved)) => resolved,
        _ => path.to_path_buf(),
    }
}

/// Split a restore into the parts of the snapshot that are wanted and where each of them goes.
fn restore_jobs(
    repo: &IndexedRepository,
    snapshot: &SnapshotFile,
    request: &RestoreRequest,
) -> anyhow::Result<Vec<RestoreJob>> {
    let roots: Vec<PathBuf> = snapshot.paths.iter().map(PathBuf::from).collect();

    // a file or directory of the snapshot, by its (absolute) path
    let part = |path: &Path| -> anyhow::Result<(PathBuf, String, rustic_core::repofile::Node)> {
        let path = &path_in_snapshot(&roots, path);

        // Without a target the destination is the path itself, and rustic compares (and with `delete`:
        // empties) everything below it. So it has to be something that was backed up, not a directory above
        // it that the snapshot only passes through.
        if request.target.is_none() && !roots.iter().any(|root| path.starts_with(root)) {
            bail!(
                "`{}` is not inside what snapshot {} backed up ({}), so it can only be restored somewhere else: add --target.",
                path.display(),
                short_id(snapshot),
                snapshot.paths
            );
        }

        let Some(source) = path.to_str().filter(|_| path.is_absolute()) else {
            bail!(
                "`{}` is not an absolute, unicode path in the snapshot.",
                path.display()
            );
        };

        let node = repo
            .node_from_snapshot_and_path(snapshot, source)
            .map_err(|_| {
                anyhow!(
                    "`{source}` is not part of snapshot {} (which holds: {}).",
                    short_id(snapshot),
                    snapshot.paths
                )
            })?;

        Ok((path.clone(), source.to_string(), node))
    };

    // Rustic compares the snapshot against everything below the destination, so "original paths" is done per
    // backed-up path. Restoring the whole tree to `/` would scan (and with `delete`: empty!) the entire disk.
    let jobs: Vec<RestoreJob> = if let Some(subpath) = &request.subpath {
        let (subpath, source, node) = part(subpath)?;
        let is_file = !node.is_dir();

        let destination = match &request.target {
            None => subpath.clone(),
            // a single file needs a name below the target; a directory brings its contents
            Some(target) if is_file => target.join(subpath.file_name().unwrap_or_default()),
            Some(target) => target.clone(),
        };

        vec![RestoreJob {
            source,
            node,
            destination,
            is_file,
        }]
    } else if !request.includes.is_empty() {
        let mut includes = request.includes.clone();
        includes.sort();
        includes.dedup();
        for (position, include) in includes.iter().enumerate() {
            // sorted, so a parent directory always comes before what is inside it
            if let Some(parent) = includes[..position]
                .iter()
                .find(|earlier| include.starts_with(earlier))
            {
                bail!(
                    "`{}` is already covered by `{}`; include one of the two.",
                    include.display(),
                    parent.display()
                );
            }
        }

        includes
            .iter()
            .map(|include| {
                let (include, source, node) = part(include)?;
                let is_file = !node.is_dir();

                // below a target: the full path, like a complete restore lays things out
                let destination = request.target.as_ref().map_or_else(
                    || include.clone(),
                    |target| target.join(include.strip_prefix("/").unwrap_or(&include)),
                );

                Ok(RestoreJob {
                    source,
                    node,
                    destination,
                    is_file,
                })
            })
            .collect::<anyhow::Result<_>>()?
    } else if let Some(target) = &request.target {
        vec![RestoreJob {
            source: "/".to_string(),
            node: repo.node_from_snapshot_and_path(snapshot, "")?,
            destination: target.clone(),
            is_file: false,
        }]
    } else {
        snapshot
            .paths
            .iter()
            .map(|path| {
                let node = repo.node_from_snapshot_and_path(snapshot, path)?;
                let is_file = !node.is_dir();

                Ok(RestoreJob {
                    source: path.clone(),
                    node,
                    destination: PathBuf::from(path),
                    is_file,
                })
            })
            .collect::<anyhow::Result<_>>()?
    };

    Ok(jobs)
}

/// Restore a snapshot, either to the original paths or below `request.target`.
///
/// The work is planned first without touching the disk. `confirm` then gets to see the plan and may veto it;
/// it is not called for dry runs.
pub fn restore(
    repo: ResticRepository,
    request: &RestoreRequest,
    confirm: impl FnOnce(&SnapshotFile, &RestoreSummary) -> bool,
) -> anyhow::Result<RestoreOutcome> {
    if request.subpath.is_some() && !request.includes.is_empty() {
        bail!("Use either `snapshot:path` or --include, not both.");
    }

    // look up the snapshot before loading the index, so a typo in the id fails fast
    let repo = open_repository(repo)?;
    let snapshot = find_snapshot(&repo, request.snapshot.trim(), &request.filter)?;

    let repo = repo
        .to_indexed()
        .context("Could not read the repository index")?;

    let jobs = restore_jobs(&repo, &snapshot, request)?;

    if jobs.is_empty() {
        bail!("Snapshot `{}` does not contain any paths.", snapshot.id);
    }

    let restore_opts = RestoreOptions::default()
        .delete(request.delete)
        .verify_existing(request.verify_existing);
    let ls_opts = LsOptions::default().recursive(true);

    // 1. plan, without changing anything on disk
    let mut summary = RestoreSummary {
        is_partial: request.subpath.is_some() || !request.includes.is_empty(),
        ..Default::default()
    };
    if request.target.is_none() {
        summary.foreign_host = current_hostname()
            .filter(|hostname| *hostname != snapshot.hostname)
            .map(|_| snapshot.hostname.clone());
    }

    for job in &jobs {
        check_destination(job, repo.ls(&job.node, &ls_opts)?)?;

        // a destination that does not exist yet is planned against an empty directory
        let scratch;
        // (a single link is never compared with what the link on disk points to)
        let destination = if job.destination.exists() && !job.is_single_link() {
            job.destination(false)?
        } else {
            scratch = EmptyDir::new()?;
            LocalDestination::new(&scratch.0.to_string_lossy(), false, false)?
        };

        let plan = repo
            .prepare_restore(
                &restore_opts,
                repo.ls(&job.node, &ls_opts)?,
                &destination,
                true,
            )
            .with_context(|| format!("Could not plan restoring `{}`", job.destination.display()))?;

        summary.sources.push(job.source.clone());
        summary.destinations.push(job.destination.clone());
        // rustic does not count links; one that points elsewhere now is an overwrite like any other
        summary.files_overwritten += changed_symlinks(job, repo.ls(&job.node, &ls_opts)?)?;
        summary.files_new += plan.stats.files.restore;
        summary.files_overwritten += plan.stats.files.modify;
        summary.files_unchanged += plan.stats.files.unchanged + plan.stats.files.verified;
        summary.dirs_new += plan.stats.dirs.restore;
        summary.additional += plan.stats.files.additional + plan.stats.dirs.additional;
        summary.restore_size += plan.restore_size;
    }

    if request.dry_run || !confirm(&snapshot, &summary) {
        return Ok(RestoreOutcome {
            snapshot,
            summary,
            restored: false,
        });
    }

    // 2. actually restore
    for job in &jobs {
        // rustic looks at what the destination is now; a link to a directory would make it restore into
        // that directory, so the link on disk goes first
        if job.is_single_link() {
            remove_existing_symlinks(job, repo.ls(&job.node, &ls_opts)?)?;
        }

        let destination = job.destination(true)?;
        let nodes = repo.ls(&job.node, &ls_opts)?;

        let plan = repo
            .prepare_restore(&restore_opts, nodes.clone(), &destination, false)
            .with_context(|| format!("Could not prepare `{}`", job.destination.display()))?;

        remove_existing_symlinks(job, repo.ls(&job.node, &ls_opts)?)?;

        repo.restore(plan, &restore_opts, nodes, &destination)
            .with_context(|| format!("Restoring to `{}` failed", job.destination.display()))?;
    }

    Ok(RestoreOutcome {
        snapshot,
        summary,
        restored: true,
    })
}

/// Which snapshots a command looks at. An empty filter matches every snapshot.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct SnapshotFilter {
    /// Only snapshots made on one of these hosts.
    pub hosts: Vec<String>,
    /// Only snapshots that were made of all of these (absolute) paths, like restic's `--path`.
    pub paths: Vec<String>,
    /// Each entry is a comma separated list of tags. A snapshot matches when it carries every tag of at least
    /// one entry, like restic's `--tag`.
    pub tags: Vec<String>,
}

impl SnapshotFilter {
    pub const fn is_empty(&self) -> bool {
        self.hosts.is_empty() && self.paths.is_empty() && self.tags.is_empty()
    }

    pub fn matches(
        &self,
        snapshot: &SnapshotFile,
    ) -> bool {
        let tags: Vec<StringList> = self.tags.iter().map(|tags| string_list(tags)).collect();

        (self.hosts.is_empty() || self.hosts.contains(&snapshot.hostname))
            && self.paths.iter().all(|path| snapshot.paths.contains(path))
            && snapshot.tags.matches(&tags)
    }

    /// The filter in words, for messages like "no snapshot found for host `x`".
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();

        if !self.hosts.is_empty() {
            parts.push(format!("host `{}`", self.hosts.join("` or `")));
        }
        if !self.paths.is_empty() {
            parts.push(format!("path `{}`", self.paths.join("` and `")));
        }
        if !self.tags.is_empty() {
            parts.push(format!("tag `{}`", self.tags.join("` or `")));
        }

        parts.join(", ")
    }
}

/// A comma separated list as rustic's own list type; surrounding whitespace and empty entries are dropped.
fn string_list(list: &str) -> StringList {
    let mut result = StringList::default();
    for entry in list.split(',').map(str::trim) {
        if !entry.is_empty() {
            result.add(entry.to_string());
        }
    }
    result
}

/// Which snapshots `forget` keeps, the same rules as restic's `--keep-*` options.
///
/// A count of `-1` keeps all snapshots of that kind.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct KeepPolicy {
    pub last: Option<i32>,
    pub hourly: Option<i32>,
    pub daily: Option<i32>,
    pub weekly: Option<i32>,
    pub monthly: Option<i32>,
    pub yearly: Option<i32>,
    /// Durations like `2y5m7d3h`, see [`parse_keep_duration`]; counted back from the newest snapshot.
    pub within: Option<String>,
    pub within_hourly: Option<String>,
    pub within_daily: Option<String>,
    pub within_weekly: Option<String>,
    pub within_monthly: Option<String>,
    pub within_yearly: Option<String>,
    /// Keep snapshots with these tags (each entry a comma separated list, all of which must be present).
    pub tags: Vec<String>,
}

impl KeepPolicy {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn to_keep_options(&self) -> anyhow::Result<KeepOptions> {
        let count = |name: &str, value: Option<i32>| match value {
            Some(value) if value < -1 => {
                bail!(
                    "--keep-{name} {value} is not valid: use a number, or -1 to keep all of them."
                )
            },
            // "keep zero" is the same as not giving the option, which is also how restic reads it
            Some(0) | None => Ok(None),
            Some(value) => Ok(Some(value)),
        };
        let within = |name: &str, value: &Option<String>| {
            value
                .as_deref()
                .map(|value| {
                    parse_keep_duration(value)
                        .with_context(|| format!("Invalid value for --keep-{name}"))
                })
                .transpose()
        };

        // `KeepOptions` can not be built with a struct expression (it is non-exhaustive), and its setters would
        // need `humantime` types by name; plain assignments avoid both.
        let mut options = KeepOptions::default();
        options.keep_last = count("last", self.last)?;
        options.keep_hourly = count("hourly", self.hourly)?;
        options.keep_daily = count("daily", self.daily)?;
        options.keep_weekly = count("weekly", self.weekly)?;
        options.keep_monthly = count("monthly", self.monthly)?;
        options.keep_yearly = count("yearly", self.yearly)?;
        options.keep_within = within("within", &self.within)?.map(Into::into);
        options.keep_within_hourly = within("within-hourly", &self.within_hourly)?.map(Into::into);
        options.keep_within_daily = within("within-daily", &self.within_daily)?.map(Into::into);
        options.keep_within_weekly = within("within-weekly", &self.within_weekly)?.map(Into::into);
        options.keep_within_monthly =
            within("within-monthly", &self.within_monthly)?.map(Into::into);
        options.keep_within_yearly = within("within-yearly", &self.within_yearly)?.map(Into::into);
        options.keep_tags = self
            .tags
            .iter()
            .map(|tags| string_list(tags))
            .filter(|tags| *tags != StringList::default())
            .collect();

        Ok(options)
    }
}

/// Parse a duration the way restic's `--keep-within` writes them: `2y5m7d3h` is two years, five months, seven
/// days and three hours. Every part is optional, the order is fixed.
///
/// Unlike restic this does not count on the calendar: a month is 30.44 days and a year 365.25 days.
pub fn parse_keep_duration(text: &str) -> anyhow::Result<Duration> {
    const HOUR: u64 = 60 * 60;
    const DAY: u64 = 24 * HOUR;
    // the average month and year, the same numbers `humantime` (and with it rustic) uses
    const MAX_YEARS: u64 = 1000;
    const UNITS: [(char, u64); 4] = [('y', 31_557_600), ('m', 2_630_016), ('d', DAY), ('h', HOUR)];

    let invalid = || {
        anyhow!(
            "`{text}` is not a duration. Use years, months, days and hours in that order, like `2y5m7d3h`, `30d` or `12h`."
        )
    };

    let mut seconds: u64 = 0;
    let mut digits = String::new();
    let mut next_unit = 0;

    for character in text.trim().chars() {
        if character.is_ascii_digit() {
            digits.push(character);
            continue;
        }

        let position = UNITS[next_unit..]
            .iter()
            .position(|(unit, _)| *unit == character)
            .ok_or_else(invalid)?;
        let amount: u64 = digits.parse().map_err(|_| invalid())?;

        seconds = amount
            .checked_mul(UNITS[next_unit + position].1)
            .and_then(|part| seconds.checked_add(part))
            .ok_or_else(invalid)?;

        next_unit += position + 1;
        digits.clear();
    }

    if !digits.is_empty() || next_unit == 0 {
        return Err(invalid());
    }
    // far more than any backup is old, and short of what date arithmetic can take
    if seconds > MAX_YEARS * UNITS[0].1 {
        bail!("`{text}` is too long: --keep-within takes at most {MAX_YEARS} years.");
    }

    Ok(Duration::from_secs(seconds))
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct ForgetRequest {
    /// Remove exactly these snapshots ((the start of) their ids). Can not be combined with a policy or filter.
    pub ids: Vec<String>,
    pub keep: KeepPolicy,
    /// Only look at these snapshots; the others are neither listed nor removed.
    pub filter: SnapshotFilter,
    /// How snapshots are grouped before the policy is applied to each group: a comma separated list of
    /// `host`, `paths` and `tags`. Defaults to `host,paths`, like restic.
    pub group_by: Option<String>,
    /// Only work out what would happen.
    pub dry_run: bool,
    /// Also prune the repository afterwards, so the storage is given back too.
    pub prune: Option<PruneRequest>,
}

/// What `forget` decided for one snapshot.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ForgetDecision {
    pub snapshot: SnapshotFile,
    pub keep: bool,
    /// Why it is kept (`last`, `daily`, ...); for snapshots that go: why, when there is a special reason.
    pub reasons: Vec<String>,
}

/// The snapshots of one group (by default: same host and same paths), oldest first.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ForgetGroupPlan {
    /// Empty when there is only one, unnamed group (snapshots given by id).
    pub title: String,
    pub snapshots: Vec<ForgetDecision>,
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct ForgetPlan {
    pub groups: Vec<ForgetGroupPlan>,
}

impl ForgetPlan {
    fn decisions(&self) -> impl Iterator<Item = &ForgetDecision> {
        self.groups.iter().flat_map(|group| group.snapshots.iter())
    }

    pub fn remove_ids(&self) -> Vec<SnapshotId> {
        self.decisions()
            .filter(|decision| !decision.keep)
            .map(|decision| decision.snapshot.id)
            .collect()
    }

    pub fn remove_count(&self) -> usize {
        self.decisions().filter(|decision| !decision.keep).count()
    }

    pub fn keep_count(&self) -> usize {
        self.decisions().filter(|decision| decision.keep).count()
    }
}

#[derive(Debug, Clone)]
pub struct ForgetOutcome {
    pub plan: ForgetPlan,
    /// `false` for a dry run, when nothing had to go, or when the confirmation was declined.
    pub removed: bool,
    /// Filled when a prune was asked for; for a dry run this is what the prune would do.
    pub prune: Option<PruneSummary>,
}

fn forget_plan(
    repo: &OpenRepository,
    request: &ForgetRequest,
) -> anyhow::Result<ForgetPlan> {
    if !request.ids.is_empty() {
        if !request.keep.is_empty() || !request.filter.is_empty() {
            bail!(
                "Give either snapshot ids or --keep-* options (with filters), not both: ids are removed as they are."
            );
        }
        if let Some(id) = request.ids.iter().find(|id| !is_snapshot_id(id)) {
            bail!(
                "`{id}` is not a snapshot id; `forget` wants (the start of) ids, see `r2-d2 snapshots`."
            );
        }

        let mut snapshots = repo.get_snapshots(&request.ids).context(
            "Could not find the snapshots to forget (see `r2-d2 snapshots` for what is available)",
        )?;
        snapshots.sort_by_key(|snapshot| snapshot.time);
        snapshots.dedup_by_key(|snapshot| snapshot.id);

        return Ok(ForgetPlan {
            groups: vec![ForgetGroupPlan {
                title: String::new(),
                snapshots: snapshots
                    .into_iter()
                    .map(|snapshot| ForgetDecision {
                        snapshot,
                        keep: false,
                        reasons: vec!["given by id".to_string()],
                    })
                    .collect(),
            }],
        });
    }

    if request.keep.is_empty() {
        bail!(
            "Nothing to forget: give at least one --keep-* option (for example --keep-last 7), or the ids of the snapshots to remove."
        );
    }

    let keep = request.keep.to_keep_options()?;
    let group_by: SnapshotGroupCriterion = match request.group_by.as_deref() {
        // restic's default; rustic would also group by its own `label`
        None => SnapshotGroupCriterion::new().hostname(true).paths(true),
        Some(group_by) => group_by.parse().map_err(|_| {
            anyhow!("`{group_by}` is not a valid --group-by: use a comma separated list of host, paths, tags (or an empty value for one big group).")
        })?,
    };

    let groups = repo
        .get_forget_snapshots(&keep, group_by, |snapshot| request.filter.matches(snapshot))
        .context("Could not work out which snapshots to forget")?;

    let mut plan = ForgetPlan::default();

    for group in groups.0 {
        let mut snapshots: Vec<ForgetDecision> = group
            .snapshots
            .into_iter()
            .map(|decision| ForgetDecision {
                snapshot: decision.snapshot,
                keep: decision.keep,
                reasons: decision.reasons,
            })
            .collect();
        snapshots.sort_by_key(|decision| decision.snapshot.time);

        let title = if group.group.is_empty() {
            "all snapshots".to_string()
        } else {
            group.group.to_string()
        };

        // A policy that keeps nothing at all is far more likely a mistake (a `--keep-tag` nobody uses) than
        // the intention; restic refuses this as well.
        if !snapshots.is_empty() && snapshots.iter().all(|decision| !decision.keep) {
            bail!(
                "This policy would remove every snapshot of {title}. Refusing: if that is really what you want, pass the snapshot ids to `r2-d2 forget`."
            );
        }

        plan.groups.push(ForgetGroupPlan { title, snapshots });
    }

    plan.groups.sort_by(|a, b| a.title.cmp(&b.title));

    Ok(plan)
}

/// Whether `text` could be (the start of) a snapshot id, as opposed to `latest` or a typo.
fn is_snapshot_id(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|character| character.is_ascii_hexdigit())
}

/// Remove snapshots, either the given ones or whatever the keep policy does not want to keep.
///
/// The plan is made first. `confirm` then gets to see it and may veto it; it is only called when there is
/// something to remove, and never for dry runs. A requested prune also runs when nothing is removed. Removing a snapshot does not free any storage by itself,
/// that is what [`prune`] (or `request.prune`) is for.
pub fn forget(
    repo: ResticRepository,
    request: &ForgetRequest,
    confirm: impl FnOnce(&ForgetPlan) -> bool,
) -> anyhow::Result<ForgetOutcome> {
    let repo = open_repository(repo)?;
    let plan = forget_plan(&repo, request)?;
    let remove = plan.remove_ids();

    if request.dry_run {
        // what a prune would do if these snapshots were gone
        let prune = request
            .prune
            .as_ref()
            .map(|prune| {
                let mut prune = prune.clone();
                prune.dry_run = true;
                prune_open(&repo, &prune, &remove)
            })
            .transpose()?;

        return Ok(ForgetOutcome {
            plan,
            removed: false,
            prune,
        });
    }

    let removed = !remove.is_empty();

    if removed {
        if !confirm(&plan) {
            return Ok(ForgetOutcome {
                plan,
                removed: false,
                prune: None,
            });
        }

        repo.delete_snapshots(&remove)
            .context("Could not remove the snapshots")?;
    }

    // also when there was nothing to forget: packs that an earlier prune marked may be due by now
    let prune = request
        .prune
        .as_ref()
        .map(|prune| prune_open(&repo, prune, &[]))
        .transpose()
        .with_context(|| {
            if removed {
                format!(
                    "{} snapshot(s) were removed, but the prune after that failed (run `r2-d2 prune` to try again)",
                    remove.len()
                )
            } else {
                "No snapshots were removed, and the prune failed".to_string()
            }
        })?;

    Ok(ForgetOutcome {
        plan,
        removed,
        prune,
    })
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct PruneRequest {
    /// Only work out what would happen.
    pub dry_run: bool,
    /// Delete unused pack files right away instead of marking them first, see [`prune`].
    pub instant_delete: bool,
    /// How much unused data may stay behind in packs that are still partly in use: a percentage of the
    /// repository size (`5%`, the default), a size (`500MB`) or `unlimited`.
    pub max_unused: Option<String>,
    /// How much data may be rewritten to get there: `10%` (the default), a size or `unlimited`.
    pub max_repack: Option<String>,
}

/// What a prune did (or, for a dry run, would do). Sizes are in bytes.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct PruneSummary {
    pub dry_run: bool,
    pub instant_delete: bool,
    /// Data in the repository before the prune.
    pub total: u64,
    /// The part of that which no snapshot uses anymore.
    pub unused: u64,
    /// Unused data this prune drops (its pack files are removed, or marked for removal).
    pub dropped: u64,
    /// Unused data that stays, because repacking for it is not worth it (see `max_unused`).
    pub unused_after: u64,
    /// Data that is still in use and gets rewritten into new pack files.
    pub repacked: u64,
    /// Pack files deleted by this prune, and their size.
    pub packs_deleted: u64,
    pub size_deleted: u64,
    /// Pack files that are (now) marked for removal; a later prune deletes them.
    pub packs_marked: u64,
    pub size_marked: u64,
}

/// Packs marked for removal are only deleted by a prune that runs at least this much later.
pub const PRUNE_KEEP_MARKED_HOURS: u64 = 23;

fn prune_open(
    repo: &OpenRepository,
    request: &PruneRequest,
    ignore_snapshots: &[SnapshotId],
) -> anyhow::Result<PruneSummary> {
    let limit = |name: &str, value: &Option<String>| {
        value
            .as_deref()
            .map(|value| {
                value.trim().parse::<LimitOption>().map_err(|_| {
                    anyhow!(
                        "`{value}` is not a valid --{name}: use a percentage (`5%`), a size (`500MB`) or `unlimited`."
                    )
                })
            })
            .transpose()
    };

    let mut options = PruneOptions::default()
        .instant_delete(request.instant_delete)
        .ignore_snaps(ignore_snapshots.to_vec());
    if let Some(max_unused) = limit("max-unused", &request.max_unused)? {
        options = options.max_unused(max_unused);
    }
    if let Some(max_repack) = limit("max-repack", &request.max_repack)? {
        options = options.max_repack(max_repack);
    }
    options.keep_delete = Duration::from_secs(PRUNE_KEEP_MARKED_HOURS * 60 * 60).into();

    let plan = repo
        .prune_plan(&options)
        .context("Could not work out what to prune")?;

    let stats = &plan.stats;
    let sizes = stats.size_sum();
    // packs that were marked by an earlier prune: `remove` are due now, `keep` have to wait, and `recover`
    // turned out to be needed after all
    let (due, waiting) = (stats.packs_to_delete, stats.size_to_delete);
    // packs that are not needed anymore as of this prune: fully unused, repacked, or not in any index
    let fresh_packs = stats.packs.unused + stats.packs.repack + stats.packs_unref;
    let fresh_size = sizes.remove + sizes.repack + stats.size_unref;

    let mut summary = PruneSummary {
        dry_run: request.dry_run,
        instant_delete: request.instant_delete,
        total: sizes.total(),
        unused: sizes.unused,
        dropped: sizes.remove + sizes.repackrm,
        unused_after: sizes.unused_after_prune(),
        repacked: sizes.repack - sizes.repackrm,
        ..Default::default()
    };

    if request.instant_delete {
        summary.packs_deleted = fresh_packs + due.remove + due.keep;
        summary.size_deleted = fresh_size + waiting.remove + waiting.keep;
    } else {
        summary.packs_deleted = due.remove;
        summary.size_deleted = waiting.remove;
        summary.packs_marked = fresh_packs + due.keep;
        summary.size_marked = fresh_size + waiting.keep;
    }

    if !request.dry_run {
        repo.prune(&options, plan).context("Prune failed")?;
    }

    Ok(summary)
}

/// Remove data that no snapshot uses anymore (after `forget`, or left behind by an interrupted backup).
///
/// Pack files that are completely unused go away, and packs that are partly unused are rewritten when that
/// is worth it. By default this happens in two steps, which is rustic's way of staying safe without locks:
/// a pack is first only marked in the index, and deleted by a later prune (at least
/// [`PRUNE_KEEP_MARKED_HOURS`] hours later). A backup that runs at the same time and still refers to such a
/// pack is noticed by that later prune, which then keeps it. `instant_delete` skips the waiting; only use it
/// when nothing else is writing to the repository.
///
/// Either way the repository stays a valid restic repository: restic ignores the marks and sees the waiting
/// packs as unreferenced files.
pub fn prune(
    repo: ResticRepository,
    request: &PruneRequest,
) -> anyhow::Result<PruneSummary> {
    prune_open(&open_repository(repo)?, request, &[])
}

/// Short, human friendly form of a snapshot id (like restic shows them).
pub fn short_id(snapshot: &SnapshotFile) -> String {
    snapshot.id.to_hex().chars().take(8).collect()
}

/// Make a path absolute without requiring it to exist (restore targets are usually new directories).
pub fn absolute_path(path: &Path) -> anyhow::Result<PathBuf> {
    // collecting the components drops a trailing slash
    Ok(std::path::absolute(path)?.components().collect())
}

/// A path the way a snapshot stores it: absolute, with symbolic links resolved as far as the path still
/// exists (`backup` resolves them too; what is to be restored is often gone from disk).
pub fn snapshot_path(path: &Path) -> anyhow::Result<PathBuf> {
    let absolute = absolute_path(path)?;

    for ancestor in absolute.ancestors() {
        if let (Ok(resolved), Ok(rest)) = (ancestor.canonicalize(), absolute.strip_prefix(ancestor))
        {
            return Ok(resolved.join(rest).components().collect());
        }
    }

    Ok(absolute)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendal::services::Fs;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    const PASSWORD: &str = "correct horse battery staple";

    /// A repository in a local directory, going through the same opendal backend as R2 does.
    fn repository(
        dir: &Path,
        password: &str,
    ) -> ResticRepository {
        let root = dir.to_str().expect("temp dirs are unicode");
        let operator = Operator::new(Fs::default().root(root))
            .expect("valid fs config")
            .finish();

        repository_from_operator(operator, root.to_string(), password, false)
            .expect("repository can be built")
    }

    fn all_snapshots(
        dir: &Path,
        password: &str,
    ) -> anyhow::Result<Vec<SnapshotFile>> {
        snapshots(repository(dir, password), &SnapshotFilter::default())
    }

    fn write(
        path: &Path,
        content: &str,
    ) {
        fs::create_dir_all(path.parent().expect("has parent")).expect("mkdir");
        fs::write(path, content).expect("write");
    }

    /// Source tree with a bit of everything that the excludes should (not) catch.
    fn source_tree() -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        write(&root.join("readme.md"), "hello");
        write(&root.join("src/main.rs"), "fn main() {}");
        write(
            &root.join("src/deep/data.bin"),
            &"0123456789".repeat(10_000),
        );
        write(&root.join("debug.log"), "noise");
        write(&root.join("src/deep/trace.log"), "more noise");
        write(&root.join("node_modules/pkg/index.js"), "module");
        write(&root.join("build/cache/blob"), "cached");
        write(&root.join("build/output.txt"), "kept");
        write(&root.join("secrets/token.txt"), "from exclude file");
        write(&root.join("tmp/scratch.txt"), "from ignore file");
        write(&root.join(IGNORE_FILENAME), "/tmp/\n");

        dir
    }

    fn request_with_excludes(
        source: &Path,
        exclude_file: &Path,
    ) -> BackupRequest {
        fs::write(exclude_file, "# comment\n\nsecrets\n").expect("write exclude file");

        BackupRequest {
            paths: vec![source.to_path_buf()],
            excludes: vec![
                "*.log".to_string(),
                "node_modules".to_string(),
                "build/cache".to_string(),
            ],
            exclude_files: vec![exclude_file.to_path_buf()],
            tags: vec!["test".to_string()],
            host: Some("testhost".to_string()),
            time: None,
            dry_run: false,
        }
    }

    fn restore_request(target: Option<&Path>) -> RestoreRequest {
        RestoreRequest {
            snapshot: "latest".to_string(),
            target: target.map(Path::to_path_buf),
            ..Default::default()
        }
    }

    /// All files below `root`, relative, sorted.
    fn files_in(root: &Path) -> Vec<String> {
        fn walk(
            dir: &Path,
            root: &Path,
            found: &mut Vec<String>,
        ) {
            for entry in fs::read_dir(dir).expect("readable dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    walk(&path, root, found);
                } else {
                    let relative = path.strip_prefix(root).expect("below root");
                    found.push(relative.to_string_lossy().into_owned());
                }
            }
        }

        let mut found = Vec::new();
        walk(root, root, &mut found);
        found.sort();
        found
    }

    #[test]
    fn exclude_patterns_become_rustic_globs() {
        let glob = |pattern: &str| exclude_to_glob(pattern).expect("valid pattern");

        assert_eq!(glob("*.log").as_deref(), Some("!*.log"));
        assert_eq!(glob("node_modules").as_deref(), Some("!node_modules"));
        assert_eq!(glob("cache/").as_deref(), Some("!cache/"));
        assert_eq!(glob("build/cache").as_deref(), Some("!**/build/cache"));
        assert_eq!(glob("/abs/path").as_deref(), Some("!/abs/path"));
        assert_eq!(glob("**/x/y").as_deref(), Some("!**/x/y"));
        assert_eq!(glob("  spaced  ").as_deref(), Some("!spaced"));
        assert_eq!(glob(""), None);
        assert_eq!(glob("   "), None);
        assert_eq!(glob("# comment"), None);

        // "include this after all" has no equivalent; refusing beats silently excluding the file
        let err = exclude_to_glob("!keep.txt").expect_err("negation");
        assert!(err.to_string().contains("!keep.txt"), "{err}");
    }

    #[test]
    fn negated_patterns_in_exclude_files_are_refused() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = source_tree();
        let exclude_file = repo_dir.path().join("excludes.txt");
        fs::write(&exclude_file, "*.txt\n!keep.txt\n").expect("write");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![source.path().to_path_buf()],
            exclude_files: vec![exclude_file],
            ..Default::default()
        };

        let err = backup(repository(repo_dir.path(), PASSWORD), &request).expect_err("negation");
        assert!(format!("{err:#}").contains("excludes.txt"), "{err:#}");
        assert_eq!(
            all_snapshots(repo_dir.path(), PASSWORD)
                .expect("list")
                .len(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_never_writes_through_symlinks() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("project");
        let outside = parent.path().join("outside");
        write(&root.join("data/f.txt"), "from the snapshot");
        write(&root.join("top.txt"), "from the snapshot");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![root.clone()],
            ..Default::default()
        };
        backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        // a directory is replaced by a link to a place the snapshot knows nothing about
        write(&outside.join("f.txt"), "precious");
        fs::remove_dir_all(root.join("data")).expect("remove");
        std::os::unix::fs::symlink(&outside, root.join("data")).expect("symlink");

        let err = restore(
            repository(repo_dir.path(), PASSWORD),
            &restore_request(None),
            |_, _| true,
        )
        .expect_err("symlinked directory");
        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert_eq!(
            fs::read_to_string(outside.join("f.txt")).expect("read"),
            "precious"
        );

        // same for a single file that became a link
        fs::remove_file(root.join("data")).expect("remove link");
        write(&root.join("data/f.txt"), "from the snapshot");
        write(&outside.join("top.txt"), "precious");
        fs::remove_file(root.join("top.txt")).expect("remove");
        std::os::unix::fs::symlink(outside.join("top.txt"), root.join("top.txt")).expect("symlink");

        let delete = RestoreRequest {
            delete: true,
            ..restore_request(None)
        };
        let err = restore(repository(repo_dir.path(), PASSWORD), &delete, |_, _| true)
            .expect_err("symlinked file");
        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert_eq!(
            fs::read_to_string(outside.join("top.txt")).expect("read"),
            "precious"
        );

        // and for the backed-up directory itself
        fs::remove_dir_all(&root).expect("remove");
        std::os::unix::fs::symlink(&outside, &root).expect("symlink");
        let err = restore(repository(repo_dir.path(), PASSWORD), &delete, |_, _| true)
            .expect_err("symlinked root");
        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert_eq!(files_in(&outside), vec!["f.txt", "top.txt"]);
    }

    #[test]
    fn file_that_became_a_directory_is_not_restored_into() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        let file = source.path().join("notes.txt");
        write(&file, "important");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![file.clone()],
            ..Default::default()
        };
        backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        fs::remove_file(&file).expect("remove");
        write(&file.join("unrelated.txt"), "keep me");

        let delete = RestoreRequest {
            delete: true,
            ..restore_request(None)
        };
        let err = restore(repository(repo_dir.path(), PASSWORD), &delete, |_, _| true)
            .expect_err("type changed");
        assert!(err.to_string().contains("directory on disk"), "{err}");
        assert_eq!(
            fs::read_to_string(file.join("unrelated.txt")).expect("read"),
            "keep me"
        );
    }

    #[test]
    fn snapshots_from_other_hosts_need_confirmation_for_original_paths() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("tempdir");
        let source = source_tree();

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![source.path().to_path_buf()],
            host: Some("some-other-machine".to_string()),
            ..Default::default()
        };
        backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        // nothing on disk changed, but this snapshot is not from here: ask first
        let dry = RestoreRequest {
            dry_run: true,
            ..restore_request(None)
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &dry, |_, _| true).expect("dry run");
        assert_eq!(
            outcome.summary.foreign_host.as_deref(),
            Some("some-other-machine")
        );
        assert_eq!(outcome.summary.files_overwritten, 0);
        assert!(outcome.summary.is_destructive(false));

        // restoring into a separate directory is harmless
        let to_target = RestoreRequest {
            dry_run: true,
            ..restore_request(Some(&scratch.path().join("target")))
        };
        let outcome = restore(repository(repo_dir.path(), PASSWORD), &to_target, |_, _| {
            true
        })
        .expect("dry run");
        assert_eq!(outcome.summary.foreign_host, None);
        assert!(!outcome.summary.is_destructive(false));
    }

    #[test]
    fn init_is_idempotent() {
        let repo_dir = tempfile::tempdir().expect("tempdir");

        assert!(!is_initialized(&repository(repo_dir.path(), PASSWORD)).expect("check"));
        assert!(init_repository(repository(repo_dir.path(), PASSWORD)).expect("first init"));
        assert!(is_initialized(&repository(repo_dir.path(), PASSWORD)).expect("check"));
        assert!(!init_repository(repository(repo_dir.path(), PASSWORD)).expect("second init"));
    }

    #[test]
    fn uninitialized_repository_is_reported() {
        let repo_dir = tempfile::tempdir().expect("tempdir");

        let err = all_snapshots(repo_dir.path(), PASSWORD).expect_err("no repo yet");
        assert!(err.to_string().contains("r2-d2 init"), "{err}");

        let source = source_tree();
        let request = BackupRequest {
            paths: vec![source.path().to_path_buf()],
            ..Default::default()
        };
        let err = backup(repository(repo_dir.path(), PASSWORD), &request).expect_err("no repo");
        assert!(err.to_string().contains("r2-d2 init"), "{err}");
    }

    #[test]
    fn wrong_password_is_reported() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");

        let err = all_snapshots(repo_dir.path(), "wrong").expect_err("wrong password");
        assert!(err.to_string().contains("R2_REPO_PASSWORD"), "{err}");

        // init on an existing repository checks the password as well
        let err = init_repository(repository(repo_dir.path(), "wrong")).expect_err("wrong");
        assert!(err.to_string().contains("R2_REPO_PASSWORD"), "{err}");
    }

    #[test]
    fn backup_of_missing_path_fails() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");

        let request = BackupRequest {
            paths: vec![repo_dir.path().join("does-not-exist")],
            ..Default::default()
        };
        let err = backup(repository(repo_dir.path(), PASSWORD), &request).expect_err("missing");
        assert!(err.to_string().contains("does-not-exist"), "{err}");

        let err = backup(
            repository(repo_dir.path(), PASSWORD),
            &BackupRequest::default(),
        )
        .expect_err("no paths");
        assert!(err.to_string().contains("no paths"), "{err}");
    }

    #[test]
    fn round_trip_with_excludes() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("tempdir");
        let source = source_tree();
        let source_path = source.path().canonicalize().expect("canonical");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        assert_eq!(
            all_snapshots(repo_dir.path(), PASSWORD)
                .expect("list")
                .len(),
            0
        );

        // backup
        let request = request_with_excludes(source.path(), &scratch.path().join("excludes.txt"));
        let first = backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        assert_eq!(first.hostname, "testhost");
        assert!(first.tags.contains("test"));
        assert_eq!(
            first.paths.iter().collect::<Vec<_>>(),
            vec![&source_path.display().to_string()]
        );

        let summary = first.summary.as_ref().expect("summary");
        assert_eq!(summary.files_new, 5, "only the files that are not excluded");

        // list
        let listed = all_snapshots(repo_dir.path(), PASSWORD).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, first.id);
        assert_eq!(short_id(&listed[0]).len(), 8);

        // a second backup finds nothing new: unchanged files are recognised and no data is added
        let second = backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup 2");
        let summary = second.summary.as_ref().expect("summary");
        assert_eq!(summary.files_new, 0);
        assert_eq!(summary.files_changed, 0);
        assert_eq!(summary.files_unmodified, 5);
        assert_eq!(summary.data_added_files, 0);
        assert_eq!(second.parent, Some(first.id));
        assert_eq!(
            all_snapshots(repo_dir.path(), PASSWORD)
                .expect("list")
                .len(),
            2
        );

        // restore below a target directory: the full original path is recreated in there
        let target = scratch.path().join("restored");
        let outcome = restore(
            repository(repo_dir.path(), PASSWORD),
            &restore_request(Some(&target)),
            |_, summary| {
                assert_eq!(summary.files_new, 5);
                assert_eq!(summary.files_overwritten, 0);
                true
            },
        )
        .expect("restore");
        assert!(outcome.restored);
        assert_eq!(outcome.snapshot.id, second.id);

        let restored_root = target.join(source_path.strip_prefix("/").expect("absolute"));
        assert_eq!(
            files_in(&restored_root),
            vec![
                ".r2ignore",
                "build/output.txt",
                "readme.md",
                "src/deep/data.bin",
                "src/main.rs",
            ]
        );
        for file in files_in(&restored_root) {
            assert_eq!(
                fs::read(restored_root.join(&file)).expect("restored file"),
                fs::read(source_path.join(&file)).expect("source file"),
                "{file} differs"
            );
        }

        // restoring a specific (older) snapshot by the start of its id
        let by_id = RestoreRequest {
            snapshot: short_id(&first),
            target: Some(scratch.path().join("by-id")),
            ..Default::default()
        };
        let outcome = restore(repository(repo_dir.path(), PASSWORD), &by_id, |_, _| true)
            .expect("restore by id");
        assert_eq!(outcome.snapshot.id, first.id);

        // unknown snapshots give a helpful error
        let unknown = RestoreRequest {
            snapshot: "ffffffff".to_string(),
            ..Default::default()
        };
        let err = restore(repository(repo_dir.path(), PASSWORD), &unknown, |_, _| true)
            .expect_err("unknown snapshot");
        assert!(err.to_string().contains("r2-d2 snapshots"), "{err}");

        let with_path = RestoreRequest {
            snapshot: "latest:/etc".to_string(),
            ..Default::default()
        };
        assert!(
            restore(repository(repo_dir.path(), PASSWORD), &with_path, |_, _| {
                true
            })
            .is_err()
        );
    }

    #[test]
    fn restore_to_original_paths() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = source_tree();
        let root = source.path();

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![root.to_path_buf()],
            excludes: vec!["*.log".to_string()],
            ..Default::default()
        };
        backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        // damage the source: one file changed, one removed, one added
        fs::write(root.join("readme.md"), "changed!").expect("modify");
        fs::remove_file(root.join("src/main.rs")).expect("remove");
        write(&root.join("new-file.txt"), "not in the snapshot");
        let before = files_in(root);

        // a dry run reports the work but changes nothing
        let dry = RestoreRequest {
            dry_run: true,
            ..restore_request(None)
        };
        let outcome = restore(repository(repo_dir.path(), PASSWORD), &dry, |_, _| {
            panic!("no confirmation for dry runs")
        })
        .expect("dry run");
        assert!(!outcome.restored);
        assert_eq!(outcome.summary.files_new, 1);
        assert_eq!(outcome.summary.files_overwritten, 1);
        assert!(outcome.summary.additional >= 1);
        assert!(outcome.summary.is_destructive(false));
        assert_eq!(files_in(root), before);
        assert_eq!(
            fs::read_to_string(root.join("readme.md")).expect("read"),
            "changed!"
        );

        // declining the confirmation changes nothing either
        let outcome = restore(
            repository(repo_dir.path(), PASSWORD),
            &restore_request(None),
            |_, _| false,
        )
        .expect("declined");
        assert!(!outcome.restored);
        assert_eq!(files_in(root), before);
        assert_eq!(
            fs::read_to_string(root.join("readme.md")).expect("read"),
            "changed!"
        );

        // the real thing: overwrites the changed file, brings back the removed one, keeps extra files
        let outcome = restore(
            repository(repo_dir.path(), PASSWORD),
            &restore_request(None),
            |_, _| true,
        )
        .expect("restore");
        assert!(outcome.restored);
        assert_eq!(
            fs::read_to_string(root.join("readme.md")).expect("read"),
            "hello"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/main.rs")).expect("read"),
            "fn main() {}"
        );
        assert!(root.join("new-file.txt").exists());
        assert!(
            root.join("debug.log").exists(),
            "excluded files are not touched"
        );

        // with `delete` everything that is not in the snapshot goes away
        let delete = RestoreRequest {
            delete: true,
            ..restore_request(None)
        };
        let outcome = restore(
            repository(repo_dir.path(), PASSWORD),
            &delete,
            |_, summary| {
                assert!(summary.is_destructive(true));
                true
            },
        )
        .expect("restore with delete");
        assert!(outcome.restored);
        assert!(!root.join("new-file.txt").exists());
        assert!(!root.join("debug.log").exists());
        assert!(root.join("readme.md").exists());
    }

    #[test]
    fn existing_symlinks_are_restored_without_complaints() {
        use std::os::unix::fs::symlink;

        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = source_tree();
        let root = source.path();
        symlink("readme.md", root.join("same.md")).expect("symlink");
        symlink("readme.md", root.join("moved.md")).expect("symlink");
        symlink("readme.md", root.join("gone.md")).expect("symlink");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![root.to_path_buf()],
            ..Default::default()
        };
        backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        // one link points elsewhere now, one is gone, one is untouched
        fs::remove_file(root.join("moved.md")).expect("remove");
        symlink("src/main.rs", root.join("moved.md")).expect("symlink");
        fs::remove_file(root.join("gone.md")).expect("remove");

        // the changed link is part of the plan, and a dry run leaves it alone
        let dry = RestoreRequest {
            dry_run: true,
            ..restore_request(None)
        };
        let outcome = restore(repository(repo_dir.path(), PASSWORD), &dry, |_, _| {
            panic!("no confirmation for dry runs")
        })
        .expect("dry run");
        assert_eq!(outcome.summary.files_overwritten, 1);
        assert!(outcome.summary.is_destructive(false));
        assert_eq!(
            fs::read_link(root.join("moved.md")).expect("link"),
            Path::new("src/main.rs")
        );

        let outcome = restore(
            repository(repo_dir.path(), PASSWORD),
            &restore_request(None),
            |_, _| true,
        )
        .expect("restore");
        assert!(outcome.restored);

        for name in ["same.md", "moved.md", "gone.md"] {
            assert_eq!(
                fs::read_link(root.join(name)).expect("link"),
                Path::new("readme.md"),
                "{name}"
            );
        }
        // the file the changed link pointed at was not written through
        assert_eq!(
            fs::read_to_string(root.join("src/main.rs")).expect("read"),
            "fn main() {}"
        );
    }

    #[test]
    fn restore_recreates_a_removed_directory() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("project");
        write(&root.join("a/b.txt"), "content");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![root.clone()],
            ..Default::default()
        };
        backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        fs::remove_dir_all(&root).expect("remove everything");

        let outcome = restore(
            repository(repo_dir.path(), PASSWORD),
            &restore_request(None),
            |_, summary| {
                assert!(!summary.is_destructive(false));
                true
            },
        )
        .expect("restore");
        assert!(outcome.restored);
        assert_eq!(outcome.summary.files_new, 1);
        assert_eq!(
            fs::read_to_string(root.join("a/b.txt")).expect("read"),
            "content"
        );
    }

    #[test]
    fn single_file_round_trip() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        let file = source.path().join("notes.txt");
        let sibling = source.path().join("sibling.txt");
        write(&file, "important");
        write(&sibling, "not backed up");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![file.clone()],
            ..Default::default()
        };
        backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        fs::write(&file, "overwritten").expect("modify");

        let delete = RestoreRequest {
            delete: true,
            ..restore_request(None)
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &delete, |_, _| true).expect("restore");
        assert!(outcome.restored);
        assert_eq!(fs::read_to_string(&file).expect("read"), "important");
        assert!(
            sibling.exists(),
            "files next to a restored file are left alone"
        );
    }

    #[test]
    fn dry_run_backup_stores_nothing() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = source_tree();

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![source.path().to_path_buf()],
            dry_run: true,
            ..Default::default()
        };
        let snapshot = backup(repository(repo_dir.path(), PASSWORD), &request).expect("dry run");

        assert!(snapshot.summary.expect("summary").files_new > 0);
        assert_eq!(
            all_snapshots(repo_dir.path(), PASSWORD)
                .expect("list")
                .len(),
            0
        );
    }

    /// Back up `source` after writing `content` to its `data.txt`, as `host` at noon (UTC) on `day`.
    fn backup_on(
        repo_dir: &Path,
        source: &Path,
        host: &str,
        day: &str,
        tags: &[&str],
        content: &str,
    ) -> SnapshotFile {
        write(&source.join("data.txt"), content);

        let request = BackupRequest {
            paths: vec![source.to_path_buf()],
            tags: tags.iter().map(ToString::to_string).collect(),
            host: Some(host.to_string()),
            time: Some(format!("{day}T12:00:00+00:00")),
            ..Default::default()
        };

        backup(repository(repo_dir, PASSWORD), &request).expect("backup")
    }

    fn remaining_ids(repo_dir: &Path) -> Vec<SnapshotId> {
        all_snapshots(repo_dir, PASSWORD)
            .expect("list")
            .iter()
            .map(|snapshot| snapshot.id)
            .collect()
    }

    fn keep_last(count: i32) -> ForgetRequest {
        ForgetRequest {
            keep: KeepPolicy {
                last: Some(count),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Number of pack files in a repository directory.
    fn pack_count(repo_dir: &Path) -> usize {
        files_in(&repo_dir.join("data")).len()
    }

    fn restic_cli(
        repo_dir: &Path,
        args: &[&str],
    ) -> Option<String> {
        if Command::new("restic").arg("version").output().is_err() {
            eprintln!("restic is not installed, skipping the compatibility check");
            return None;
        }

        let output = Command::new("restic")
            .arg("--repo")
            .arg(repo_dir)
            .arg("--no-cache")
            .args(args)
            .env("RESTIC_PASSWORD", PASSWORD)
            .output()
            .expect("restic runs");
        assert!(
            output.status.success(),
            "restic {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );

        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    #[test]
    fn keep_durations_are_written_like_restic_does() {
        const HOUR: u64 = 3600;
        const DAY: u64 = 24 * HOUR;

        let seconds = |text: &str| parse_keep_duration(text).expect(text).as_secs();

        assert_eq!(seconds("12h"), 12 * HOUR);
        assert_eq!(seconds("30d"), 30 * DAY);
        assert_eq!(seconds("7d12h"), 7 * DAY + 12 * HOUR);
        assert_eq!(seconds(" 1y "), 31_557_600);
        assert_eq!(seconds("2m"), 2 * 2_630_016, "m means months");
        assert_eq!(
            seconds("1y5m7d2h"),
            31_557_600 + 5 * 2_630_016 + 7 * DAY + 2 * HOUR
        );

        for invalid in [
            "", "7", "d", "7x", "7d5", "1h7d", "7d7d", "-1d", "1.5d", "7 d", "1w",
        ] {
            let error = parse_keep_duration(invalid).expect_err(invalid);
            assert!(error.to_string().contains("is not a duration"), "{error}");
        }
        assert!(parse_keep_duration("99999999999999999999y").is_err());
        assert_eq!(seconds("1000y"), 1000 * 31_557_600);
        for too_long in ["1001y", "300000y", "1000y1h"] {
            let error = parse_keep_duration(too_long).expect_err(too_long);
            assert!(error.to_string().contains("at most 1000 years"), "{error}");
        }
    }

    #[test]
    fn filter_matches_on_host_path_and_tags() {
        let snapshot: SnapshotFile = serde_json::from_str(
            r#"{
                "time": "2026-12-10T03:04:05+00:00",
                "tree": "1111111111111111111111111111111111111111111111111111111111111111",
                "paths": ["/home/user/project", "/etc/app"],
                "hostname": "laptop",
                "tags": ["nightly", "full"]
            }"#,
        )
        .expect("valid snapshot");

        let filter = |hosts: &[&str], paths: &[&str], tags: &[&str]| SnapshotFilter {
            hosts: hosts.iter().map(ToString::to_string).collect(),
            paths: paths.iter().map(ToString::to_string).collect(),
            tags: tags.iter().map(ToString::to_string).collect(),
        };

        assert!(SnapshotFilter::default().is_empty());
        assert!(SnapshotFilter::default().matches(&snapshot));

        assert!(filter(&["laptop"], &[], &[]).matches(&snapshot));
        assert!(filter(&["server", "laptop"], &[], &[]).matches(&snapshot));
        assert!(!filter(&["server"], &[], &[]).matches(&snapshot));

        assert!(filter(&[], &["/etc/app"], &[]).matches(&snapshot));
        assert!(filter(&[], &["/etc/app", "/home/user/project"], &[]).matches(&snapshot));
        assert!(
            !filter(&[], &["/etc/app", "/var"], &[]).matches(&snapshot),
            "all paths have to be part of the snapshot"
        );
        assert!(
            !filter(&[], &["/home/user"], &[]).matches(&snapshot),
            "a parent directory is another path"
        );

        assert!(filter(&[], &[], &["nightly"]).matches(&snapshot));
        assert!(filter(&[], &[], &["full, nightly"]).matches(&snapshot));
        assert!(!filter(&[], &[], &["nightly,weekly"]).matches(&snapshot));
        assert!(
            filter(&[], &[], &["nightly,weekly", "full"]).matches(&snapshot),
            "one of the tag lists is enough"
        );

        assert!(!filter(&["laptop"], &["/var"], &["nightly"]).matches(&snapshot));
        assert_eq!(
            filter(&["a", "b"], &["/x"], &["t"]).describe(),
            "host `a` or `b`, path `/x`, tag `t`"
        );
    }

    #[test]
    fn forget_keeps_the_last_snapshots_of_every_host() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");

        let mut laptop = Vec::new();
        for day in ["2026-01-01", "2026-01-02", "2026-01-03", "2026-01-04"] {
            laptop.push(backup_on(repo_dir.path(), source.path(), "laptop", day, &[], day).id);
        }
        let server = backup_on(
            repo_dir.path(),
            source.path(),
            "server",
            "2025-06-01",
            &[],
            "old",
        )
        .id;

        // a dry run only reports ...
        let dry_run = ForgetRequest {
            dry_run: true,
            ..keep_last(2)
        };
        let outcome = forget(repository(repo_dir.path(), PASSWORD), &dry_run, |_| {
            panic!("a dry run does not ask")
        })
        .expect("dry run");
        assert!(!outcome.removed);
        assert_eq!(outcome.plan.remove_ids(), vec![laptop[0], laptop[1]]);
        assert_eq!(outcome.plan.keep_count(), 3);
        assert_eq!(outcome.plan.groups.len(), 2, "one group per host");
        assert!(outcome.plan.groups[0].title.contains("laptop"));
        assert_eq!(
            outcome.plan.groups[0]
                .snapshots
                .iter()
                .map(|decision| (decision.keep, decision.reasons.join(",")))
                .collect::<Vec<_>>(),
            vec![
                (false, String::new()),
                (false, String::new()),
                (true, "last".to_string()),
                (true, "last".to_string()),
            ],
            "oldest first, with the reason for keeping"
        );
        assert_eq!(remaining_ids(repo_dir.path()).len(), 5);

        // ... a declined confirmation removes nothing either ...
        let outcome = forget(
            repository(repo_dir.path(), PASSWORD),
            &keep_last(2),
            |plan| {
                assert_eq!(plan.remove_count(), 2);
                false
            },
        )
        .expect("declined");
        assert!(!outcome.removed);
        assert_eq!(remaining_ids(repo_dir.path()).len(), 5);

        // ... and the real thing removes exactly what was announced.
        let outcome = forget(repository(repo_dir.path(), PASSWORD), &keep_last(2), |_| {
            true
        })
        .expect("forget");
        assert!(outcome.removed);
        assert!(outcome.prune.is_none());

        let remaining = remaining_ids(repo_dir.path());
        assert_eq!(remaining.len(), 3);
        assert!(
            remaining.contains(&server),
            "the only snapshot of a host stays"
        );
        assert!(remaining.contains(&laptop[2]) && remaining.contains(&laptop[3]));

        // nothing left to do: the confirmation is not even asked
        let outcome = forget(repository(repo_dir.path(), PASSWORD), &keep_last(2), |_| {
            panic!("nothing to confirm")
        })
        .expect("second run");
        assert!(!outcome.removed);
        assert_eq!(outcome.plan.remove_count(), 0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn forget_policies_follow_time_tags_filters_and_groups() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");

        let dir = repo_dir.path();
        let src = source.path();
        let important = backup_on(dir, src, "laptop", "2025-11-15", &["important"], "a").id;
        let november = backup_on(dir, src, "laptop", "2025-11-30", &[], "b").id;
        let december = backup_on(dir, src, "laptop", "2025-12-20", &[], "c").id;
        let new_year = backup_on(dir, src, "laptop", "2026-01-01", &[], "d").id;
        let latest = backup_on(dir, src, "laptop", "2026-01-02", &[], "e").id;
        let server = backup_on(dir, src, "server", "2026-01-02", &[], "f").id;

        let plan = |request: ForgetRequest| {
            let request = ForgetRequest {
                dry_run: true,
                ..request
            };
            forget(repository(dir, PASSWORD), &request, |_| false).map(|outcome| outcome.plan)
        };
        let kept = |request: ForgetRequest| -> Vec<SnapshotId> {
            let plan = plan(request).expect("plan");
            let removed = plan.remove_ids();
            // in backup order, which makes the expectations below easy to read
            [important, november, december, new_year, latest, server]
                .into_iter()
                .filter(|id| {
                    plan.groups
                        .iter()
                        .flat_map(|group| &group.snapshots)
                        .any(|decision| decision.snapshot.id == *id)
                        && !removed.contains(id)
                })
                .collect()
        };
        let policy = |keep: KeepPolicy| ForgetRequest {
            keep,
            filter: SnapshotFilter {
                hosts: vec!["laptop".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };

        // one per month, for the last three months that have a snapshot
        assert_eq!(
            kept(policy(KeepPolicy {
                monthly: Some(3),
                ..Default::default()
            })),
            vec![november, december, latest]
        );

        // within a period, counted back from the latest snapshot (not from today)
        assert_eq!(
            kept(policy(KeepPolicy {
                within: Some("14d".to_string()),
                ..Default::default()
            })),
            vec![december, new_year, latest]
        );

        // a tag is kept next to whatever else the policy keeps
        assert_eq!(
            kept(policy(KeepPolicy {
                last: Some(1),
                tags: vec!["important".to_string()],
                ..Default::default()
            })),
            vec![important, latest]
        );

        // -1 keeps everything
        assert_eq!(
            kept(policy(KeepPolicy {
                daily: Some(-1),
                ..Default::default()
            }))
            .len(),
            5
        );

        // the server snapshot was not part of any of this; without the filter it is, as its own group ...
        assert_eq!(kept(keep_last(1)), vec![latest, server]);

        // ... unless everything is thrown into one group (the two newest are equally old; the tie goes to the
        // one rustic sorts last, which is not what this test is about)
        let one_group = kept(ForgetRequest {
            group_by: Some(String::new()),
            ..keep_last(1)
        });
        assert_eq!(one_group.len(), 1);
        assert!(one_group[0] == latest || one_group[0] == server);

        // mistakes are refused
        let error = |request: ForgetRequest| plan(request).expect_err("refused").to_string();

        assert!(error(ForgetRequest::default()).contains("Nothing to forget"));
        assert!(
            error(policy(KeepPolicy {
                tags: vec!["no-such-tag".to_string()],
                ..Default::default()
            }))
            .contains("would remove every snapshot"),
        );
        assert!(
            error(ForgetRequest {
                group_by: Some("colour".to_string()),
                ..keep_last(1)
            })
            .contains("not a valid --group-by")
        );
        assert!(
            format!(
                "{:#}",
                plan(policy(KeepPolicy {
                    within: Some("soon".to_string()),
                    ..Default::default()
                }))
                .expect_err("refused")
            )
            .contains("--keep-within")
        );
        assert!(
            error(policy(KeepPolicy {
                last: Some(-5),
                ..Default::default()
            }))
            .contains("--keep-last -5")
        );

        assert_eq!(remaining_ids(dir).len(), 6, "all of that was planning only");
    }

    #[test]
    fn forget_by_id_removes_exactly_those_snapshots() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");

        let first = backup_on(repo_dir.path(), source.path(), "h", "2026-01-01", &[], "1").id;
        let second = backup_on(repo_dir.path(), source.path(), "h", "2026-01-02", &[], "2").id;
        let third = backup_on(repo_dir.path(), source.path(), "h", "2026-01-03", &[], "3").id;

        let by_ids = |ids: &[&str]| ForgetRequest {
            ids: ids.iter().map(ToString::to_string).collect(),
            ..Default::default()
        };
        let refused = |request: ForgetRequest| {
            forget(repository(repo_dir.path(), PASSWORD), &request, |_| true)
                .expect_err("refused")
                .to_string()
        };

        assert!(refused(by_ids(&["latest"])).contains("is not a snapshot id"));
        assert!(refused(by_ids(&["ffffffffffff"])).contains("Could not find"));
        assert!(
            refused(ForgetRequest {
                ids: vec![first.to_hex().to_string()],
                ..keep_last(1)
            })
            .contains("not both")
        );
        assert_eq!(remaining_ids(repo_dir.path()).len(), 3);

        // a short id and a full one; the newest snapshot may go as well when it is named
        let short: String = first.to_hex().chars().take(8).collect();
        let outcome = forget(
            repository(repo_dir.path(), PASSWORD),
            &by_ids(&[&short, third.to_hex().as_str()]),
            |plan| {
                assert_eq!(plan.remove_ids(), vec![first, third]);
                true
            },
        )
        .expect("forget");

        assert!(outcome.removed);
        assert_eq!(remaining_ids(repo_dir.path()), vec![second]);
    }

    #[test]
    fn forget_with_prune_also_prunes_when_nothing_is_forgotten() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        backup_on(repo_dir.path(), source.path(), "h", "2026-01-01", &[], "1");

        // a pack file that no index knows, like an interrupted backup leaves behind
        let stray = repo_dir.path().join("data/ff").join("ff".repeat(32));
        write(&stray, "left behind");
        let packs = pack_count(repo_dir.path());

        let request = ForgetRequest {
            prune: Some(PruneRequest {
                instant_delete: true,
                ..Default::default()
            }),
            ..keep_last(5)
        };
        let outcome = forget(repository(repo_dir.path(), PASSWORD), &request, |_| {
            panic!("nothing to confirm")
        })
        .expect("forget");

        assert!(!outcome.removed);
        assert_eq!(outcome.prune.expect("pruned anyway").packs_deleted, 1);
        assert_eq!(pack_count(repo_dir.path()), packs - 1);
        assert!(!stray.exists());
        assert_eq!(remaining_ids(repo_dir.path()).len(), 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn prune_gives_storage_back_and_restic_still_reads_the_repository() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");

        let dir = repo_dir.path();
        // every snapshot brings its own, incompressible data
        let noise = |seed: &str| -> String {
            (0..4000)
                .map(|_| rustic_core::Id::random().to_hex().to_string())
                .collect::<String>()
                + seed
        };
        let (old_content, new_content) = (noise("old"), noise("new"));
        backup_on(dir, source.path(), "h", "2026-01-01", &[], &old_content);
        backup_on(dir, source.path(), "h", "2026-01-02", &[], &noise("middle"));
        let newest = backup_on(dir, source.path(), "h", "2026-01-03", &[], &new_content);

        // nothing is unused yet
        let summary = prune(repository(dir, PASSWORD), &PruneRequest::default()).expect("prune");
        assert_eq!(
            (summary.unused, summary.packs_deleted, summary.packs_marked),
            (0, 0, 0)
        );
        let packs_before = pack_count(dir);

        // `forget --prune --dry-run` already knows what a prune would free, without touching anything
        let with_prune = |dry_run: bool| ForgetRequest {
            dry_run,
            prune: Some(PruneRequest::default()),
            ..keep_last(1)
        };
        let outcome =
            forget(repository(dir, PASSWORD), &with_prune(true), |_| true).expect("dry run");
        let planned = outcome.prune.expect("prune was planned");
        assert!(planned.dry_run);
        assert!(planned.unused > 100_000, "{planned:?}");
        assert_eq!(planned.dropped, planned.unused);
        assert!(planned.packs_marked >= 2, "{planned:?}");
        assert_eq!(planned.packs_deleted, 0);
        assert_eq!(remaining_ids(dir).len(), 3);
        assert_eq!(pack_count(dir), packs_before);

        // the real run marks the packs of the two forgotten snapshots, but leaves the files for now
        let outcome =
            forget(repository(dir, PASSWORD), &with_prune(false), |_| true).expect("forget");
        let marked = outcome.prune.expect("pruned");
        assert!(outcome.removed);
        assert_eq!(
            (marked.packs_marked, marked.size_marked, marked.dropped),
            (planned.packs_marked, planned.size_marked, planned.dropped),
            "the dry run told the truth"
        );
        assert_eq!(remaining_ids(dir), vec![newest.id]);
        assert_eq!(pack_count(dir), packs_before);

        // restic is fine with a repository in that state
        restic_cli(dir, &["check", "--read-data"]);

        // pruning again right away changes nothing: the marked packs have to wait
        let again = prune(repository(dir, PASSWORD), &PruneRequest::default()).expect("prune");
        assert_eq!(again.packs_deleted, 0);
        assert_eq!(again.packs_marked, marked.packs_marked);
        assert_eq!(pack_count(dir), packs_before);

        // unless they are deleted on request
        let instant = PruneRequest {
            instant_delete: true,
            ..Default::default()
        };
        let dry_run = prune(
            repository(dir, PASSWORD),
            &PruneRequest {
                dry_run: true,
                ..instant.clone()
            },
        )
        .expect("dry run");
        assert_eq!(dry_run.packs_deleted, marked.packs_marked);
        assert_eq!(pack_count(dir), packs_before);

        let deleted = prune(repository(dir, PASSWORD), &instant).expect("prune");
        assert_eq!(deleted.packs_deleted, marked.packs_marked);
        assert!(deleted.size_deleted > 100_000, "{deleted:?}");
        assert_eq!(deleted.packs_marked, 0);
        assert_eq!(
            pack_count(dir) as u64,
            packs_before as u64 - deleted.packs_deleted,
            "the files are really gone"
        );

        // what is left is a healthy repository, for restic ...
        if let Some(listed) = restic_cli(dir, &["snapshots", "--json"]) {
            let listed: serde_json::Value = serde_json::from_str(&listed).expect("json");
            assert_eq!(listed.as_array().expect("array").len(), 1);
            assert_eq!(listed[0]["id"], newest.id.to_hex().as_str());
        }
        restic_cli(dir, &["check", "--read-data"]);

        // ... and for us: the remaining snapshot restores completely
        let target = scratch.path().join("restored");
        restore(
            repository(dir, PASSWORD),
            &restore_request(Some(&target)),
            |_, _| true,
        )
        .expect("restore");
        let restored_root = target.join(
            source
                .path()
                .canonicalize()
                .expect("canonical")
                .strip_prefix("/")
                .expect("absolute"),
        );
        assert_eq!(
            fs::read_to_string(restored_root.join("data.txt")).expect("restored"),
            new_content
        );

        // invalid limits are reported before anything happens
        let error = prune(
            repository(dir, PASSWORD),
            &PruneRequest {
                max_unused: Some("lots".to_string()),
                ..Default::default()
            },
        )
        .expect_err("refused");
        assert!(
            error.to_string().contains("not a valid --max-unused"),
            "{error}"
        );
    }

    #[test]
    fn restic_and_r2d2_prune_each_others_leftovers() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let source = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let dir = repo_dir.path();

        backup_on(dir, source.path(), "h", "2026-01-01", &[], "one");
        backup_on(dir, source.path(), "h", "2026-01-02", &[], "two");
        let newest = backup_on(dir, source.path(), "h", "2026-01-03", &[], "three");

        let request = ForgetRequest {
            prune: Some(PruneRequest::default()),
            ..keep_last(1)
        };
        forget(repository(dir, PASSWORD), &request, |_| true).expect("forget");

        // restic's own prune cleans up the packs we only marked ...
        if restic_cli(dir, &["prune"]).is_none() {
            return;
        }
        restic_cli(dir, &["check", "--read-data"]);

        // ... and we are fine with what restic left behind
        let summary = prune(repository(dir, PASSWORD), &PruneRequest::default()).expect("prune");
        assert_eq!(summary.packs_deleted, 0);
        assert_eq!(remaining_ids(dir), vec![newest.id]);
        restic_cli(dir, &["check", "--read-data"]);
    }

    /// A repository with one snapshot of [`source_tree`] (without excludes). Returns the canonical source path.
    fn repository_with_source_tree(repo_dir: &Path) -> (TempDir, PathBuf) {
        let source = source_tree();
        let source_path = source.path().canonicalize().expect("canonical");

        init_repository(repository(repo_dir, PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![source_path.clone()],
            host: Some("testhost".to_string()),
            ..Default::default()
        };
        backup(repository(repo_dir, PASSWORD), &request).expect("backup");

        (source, source_path)
    }

    #[test]
    fn a_directory_of_a_snapshot_can_be_restored_on_its_own() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("tempdir");
        let (_source, source_path) = repository_with_source_tree(repo_dir.path());

        // below a target: the contents of the directory, without the path that led to it
        let target = scratch.path().join("only-src");
        let request = RestoreRequest {
            subpath: Some(source_path.join("src")),
            ..restore_request(Some(&target))
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");

        assert!(outcome.restored && outcome.summary.is_partial);
        assert_eq!(
            outcome.summary.sources,
            vec![source_path.join("src").display().to_string()]
        );
        assert_eq!(outcome.summary.destinations, vec![target.clone()]);
        assert_eq!(outcome.summary.files_new, 3);
        assert_eq!(
            files_in(&target),
            vec!["deep/data.bin", "deep/trace.log", "main.rs"]
        );

        // a single file below a target keeps its name
        let target = scratch.path().join("one-file");
        let request = RestoreRequest {
            subpath: Some(source_path.join("src/main.rs")),
            ..restore_request(Some(&target))
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");
        assert_eq!(outcome.summary.files_new, 1);
        assert_eq!(files_in(&target), vec!["main.rs"]);
        assert_eq!(
            fs::read_to_string(target.join("main.rs")).expect("restored"),
            "fn main() {}"
        );
    }

    #[test]
    fn includes_restore_parts_of_a_snapshot_at_their_full_path() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("tempdir");
        let (_source, source_path) = repository_with_source_tree(repo_dir.path());

        let target = scratch.path().join("partial");
        let request = RestoreRequest {
            includes: vec![source_path.join("build"), source_path.join("readme.md")],
            ..restore_request(Some(&target))
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");

        let restored_root = target.join(source_path.strip_prefix("/").expect("absolute"));
        assert_eq!(outcome.summary.files_new, 3);
        assert_eq!(
            outcome.summary.destinations,
            vec![restored_root.join("build"), restored_root.join("readme.md")]
        );
        assert_eq!(
            files_in(&target)
                .iter()
                .map(|file| Path::new(file)
                    .strip_prefix(source_path.strip_prefix("/").expect("absolute"))
                    .expect("full path below the target")
                    .display()
                    .to_string())
                .collect::<Vec<_>>(),
            vec!["build/cache/blob", "build/output.txt", "readme.md"]
        );

        // mistakes are reported, and nothing is written for them
        let refused = |request: RestoreRequest| {
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| {
                panic!("nothing to confirm")
            })
            .expect_err("refused")
            .to_string()
        };
        let elsewhere = scratch.path().join("never");

        let error = refused(RestoreRequest {
            includes: vec![source_path.join("no/such/file")],
            ..restore_request(Some(&elsewhere))
        });
        assert!(error.contains("is not part of snapshot"), "{error}");
        assert!(
            error.contains(&source_path.display().to_string()),
            "{error}"
        );

        let error = refused(RestoreRequest {
            includes: vec![
                source_path.join("src/deep"),
                source_path.join("build"),
                source_path.join("src"),
            ],
            ..restore_request(Some(&elsewhere))
        });
        assert!(error.contains("is already covered by"), "{error}");

        let error = refused(RestoreRequest {
            subpath: Some(source_path.join("src")),
            includes: vec![source_path.join("build")],
            ..restore_request(Some(&elsewhere))
        });
        assert!(error.contains("not both"), "{error}");

        let error = refused(RestoreRequest {
            subpath: Some(PathBuf::from("relative/path")),
            ..restore_request(Some(&elsewhere))
        });
        assert!(error.contains("is not an absolute"), "{error}");

        assert!(!elsewhere.exists());
    }

    /// A repository with one snapshot of `<dir>/project`, which holds `real/a.txt` and the link `link -> real`.
    fn repository_with_link(
        repo_dir: &Path,
        dir: &Path,
    ) -> PathBuf {
        let project = dir.canonicalize().expect("canonical").join("project");
        write(&project.join("real/a.txt"), "from the backup");
        std::os::unix::fs::symlink("real", project.join("link")).expect("symlink");

        init_repository(repository(repo_dir, PASSWORD)).expect("init");
        let request = BackupRequest {
            paths: vec![project.clone()],
            host: Some("testhost".to_string()),
            ..Default::default()
        };
        backup(repository(repo_dir, PASSWORD), &request).expect("backup");

        project
    }

    #[test]
    fn a_directory_above_the_backup_is_never_restored_in_place() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let dir = tempfile::tempdir().expect("tempdir");
        let project = repository_with_link(repo_dir.path(), dir.path());
        let parent = project.parent().expect("has parent").to_path_buf();
        write(&parent.join("not-in-the-backup.txt"), "keep me");

        for (subpath, includes) in [
            (Some(parent.clone()), vec![]),
            (Some(PathBuf::from("/")), vec![]),
            (None, vec![parent.clone()]),
            (None, vec![PathBuf::from("/")]),
        ] {
            let request = RestoreRequest {
                subpath,
                includes,
                delete: true,
                ..restore_request(None)
            };
            let error = restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| {
                panic!("nothing to confirm")
            })
            .expect_err("refused")
            .to_string();

            assert!(error.contains("add --target"), "{error}");
        }
        assert_eq!(
            fs::read_to_string(parent.join("not-in-the-backup.txt")).expect("still there"),
            "keep me"
        );

        // somewhere else it is fine: the directories that lead to the backup come along
        let target = dir.path().join("elsewhere");
        let request = RestoreRequest {
            subpath: Some(parent),
            ..restore_request(Some(&target))
        };
        restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");
        assert_eq!(
            fs::read_to_string(target.join("project/real/a.txt")).expect("restored"),
            "from the backup"
        );
        assert_eq!(
            fs::read_link(target.join("project/link")).expect("a link"),
            PathBuf::from("real")
        );
    }

    #[test]
    fn links_inside_a_snapshot_are_taken_literally() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let dir = tempfile::tempdir().expect("tempdir");
        let project = repository_with_link(repo_dir.path(), dir.path());

        // the link itself is what is asked for, not the directory it points to
        let target = dir.path().join("target");
        let request = RestoreRequest {
            subpath: Some(project.join("link")),
            ..restore_request(Some(&target))
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");
        assert_eq!(
            outcome.summary.sources,
            vec![project.join("link").display().to_string()]
        );
        assert_eq!(
            fs::read_link(target.join("link")).expect("a link"),
            PathBuf::from("real")
        );

        // in place: a link that points somewhere else now is put back, and what it points to is left alone
        write(&project.join("other/a.txt"), "not from the backup");
        fs::remove_file(project.join("link")).expect("remove");
        std::os::unix::fs::symlink("other", project.join("link")).expect("symlink");

        let request = RestoreRequest {
            subpath: Some(project.join("link")),
            ..restore_request(None)
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");
        assert_eq!(outcome.summary.files_overwritten, 1);
        assert_eq!(
            fs::read_link(project.join("link")).expect("a link"),
            PathBuf::from("real")
        );
        assert_eq!(
            fs::read_to_string(project.join("other/a.txt")).expect("untouched"),
            "not from the backup"
        );

        // a path through that link is not in the snapshot (the file is stored as `real/a.txt`)
        let request = RestoreRequest {
            subpath: Some(project.join("link/a.txt")),
            ..restore_request(None)
        };
        let error = restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true)
            .expect_err("refused")
            .to_string();
        assert!(error.contains("is not part of snapshot"), "{error}");

        // a link that leads to the backed-up directory is resolved, like `backup` does
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&project, &alias).expect("symlink");
        write(&project.join("real/a.txt"), "changed");

        let request = RestoreRequest {
            subpath: Some(alias.join("real/a.txt")),
            ..restore_request(None)
        };
        let outcome =
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");
        assert_eq!(
            outcome.summary.destinations,
            vec![project.join("real/a.txt")]
        );
        assert_eq!(
            fs::read_to_string(project.join("real/a.txt")).expect("restored"),
            "from the backup"
        );
    }

    #[test]
    fn a_single_file_goes_back_to_where_it_was() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let (_source, source_path) = repository_with_source_tree(repo_dir.path());

        // two files changed since the backup, one is gone; only one of them is asked back
        write(&source_path.join("readme.md"), "changed");
        write(&source_path.join("build/output.txt"), "changed too");
        fs::remove_file(source_path.join("src/main.rs")).expect("remove");

        let in_place = |path: &str, by_include: bool| {
            let path = source_path.join(path);
            let request = RestoreRequest {
                subpath: (!by_include).then(|| path.clone()),
                includes: if by_include { vec![path] } else { Vec::new() },
                ..restore_request(None)
            };
            restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true)
                .expect("restore")
                .summary
        };

        // (the snapshot is from "testhost", so going back to the original paths asks for confirmation)
        let summary = in_place("readme.md", false);
        assert_eq!((summary.files_new, summary.files_overwritten), (0, 1));
        assert_eq!(summary.destinations, vec![source_path.join("readme.md")]);

        let summary = in_place("src/main.rs", true);
        assert_eq!((summary.files_new, summary.files_overwritten), (1, 0));

        assert_eq!(
            fs::read_to_string(source_path.join("readme.md")).expect("read"),
            "hello"
        );
        assert_eq!(
            fs::read_to_string(source_path.join("src/main.rs")).expect("read"),
            "fn main() {}"
        );
        assert_eq!(
            fs::read_to_string(source_path.join("build/output.txt")).expect("read"),
            "changed too",
            "what was not asked for is left alone"
        );

        // a directory in place, with delete: only that directory is cleaned up
        write(&source_path.join("src/extra.rs"), "not in the snapshot");
        write(&source_path.join("extra.txt"), "not in the snapshot either");
        let request = RestoreRequest {
            subpath: Some(source_path.join("src")),
            delete: true,
            ..restore_request(None)
        };
        restore(repository(repo_dir.path(), PASSWORD), &request, |_, _| true).expect("restore");
        assert!(!source_path.join("src/extra.rs").exists());
        assert!(source_path.join("extra.txt").exists());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn filters_decide_what_latest_means() {
        let repo_dir = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("tempdir");
        let project = tempfile::tempdir().expect("tempdir");
        let other = tempfile::tempdir().expect("tempdir");
        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");

        let dir = repo_dir.path();
        let laptop = backup_on(
            dir,
            project.path(),
            "laptop",
            "2026-01-01",
            &["a"],
            "laptop",
        );
        let server = backup_on(
            dir,
            project.path(),
            "server",
            "2026-01-02",
            &["b"],
            "server",
        );
        let newest = backup_on(dir, other.path(), "server", "2026-01-03", &["b"], "other");
        let project_path = project.path().canonicalize().expect("canonical");

        let filter = |host: Option<&str>, path: Option<&Path>, tag: Option<&str>| SnapshotFilter {
            hosts: host.iter().map(ToString::to_string).collect(),
            paths: path.iter().map(|path| path.display().to_string()).collect(),
            tags: tag.iter().map(ToString::to_string).collect(),
        };
        let latest = |filter: SnapshotFilter| {
            let request = RestoreRequest {
                filter,
                dry_run: true,
                ..restore_request(Some(&scratch.path().join("unused")))
            };
            restore(repository(dir, PASSWORD), &request, |_, _| true)
                .map(|outcome| outcome.snapshot.id)
        };

        assert_eq!(latest(SnapshotFilter::default()).expect("any"), newest.id);
        assert_eq!(
            latest(filter(Some("laptop"), None, None)).expect("host"),
            laptop.id
        );
        assert_eq!(
            latest(filter(Some("server"), None, None)).expect("host"),
            newest.id
        );
        assert_eq!(
            latest(filter(None, Some(&project_path), None)).expect("path"),
            server.id
        );
        assert_eq!(
            latest(filter(Some("server"), Some(&project_path), Some("b"))).expect("all"),
            server.id
        );
        assert_eq!(
            latest(filter(None, None, Some("a"))).expect("tag"),
            laptop.id
        );

        let error = latest(filter(Some("desktop"), None, None)).expect_err("no such host");
        assert!(
            error
                .to_string()
                .contains("No snapshot found for host `desktop`"),
            "{error}"
        );

        // a snapshot named by id has to fit the filter as well
        let by_id = |id: &SnapshotFile, host: &str| {
            let request = RestoreRequest {
                snapshot: id.id.to_hex().to_string(),
                filter: filter(Some(host), None, None),
                dry_run: true,
                ..restore_request(Some(&scratch.path().join("unused")))
            };
            restore(repository(dir, PASSWORD), &request, |_, _| true)
        };
        assert_eq!(
            by_id(&laptop, "laptop").expect("fits").snapshot.id,
            laptop.id
        );
        let error = by_id(&laptop, "server").expect_err("does not fit");
        assert!(
            error.to_string().contains("does not match host `server`"),
            "{error}"
        );

        // the same filters for listing
        let listed = |filter: SnapshotFilter| -> Vec<SnapshotId> {
            snapshots(repository(dir, PASSWORD), &filter)
                .expect("list")
                .iter()
                .map(|snapshot| snapshot.id)
                .collect()
        };
        assert_eq!(listed(SnapshotFilter::default()).len(), 3);
        assert_eq!(
            listed(filter(Some("server"), None, None)),
            vec![server.id, newest.id]
        );
        assert_eq!(
            listed(filter(None, Some(&project_path), None)),
            vec![laptop.id, server.id]
        );
        assert_eq!(listed(filter(Some("desktop"), None, None)), Vec::new());
    }

    #[test]
    fn snapshot_paths_are_absolute_and_resolved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().canonicalize().expect("canonical").join("real");
        fs::create_dir_all(&real).expect("mkdir");
        std::os::unix::fs::symlink(&real, dir.path().join("link")).expect("symlink");

        // through a link, with a part that does not exist (anymore), and with a trailing slash
        assert_eq!(
            snapshot_path(&dir.path().join("link/gone/file.txt")).expect("path"),
            real.join("gone/file.txt")
        );
        assert_eq!(
            snapshot_path(Path::new(&format!("{}/", real.display()))).expect("path"),
            real
        );
        assert!(
            snapshot_path(Path::new("relative"))
                .expect("path")
                .is_absolute()
        );
        assert_eq!(
            absolute_path(Path::new("/a/b/")).expect("path"),
            PathBuf::from("/a/b")
        );
    }

    /// The repository has to stay readable by the real restic. Skipped when restic is not installed.
    #[test]
    fn restic_cli_can_read_the_repository() {
        if Command::new("restic").arg("version").output().is_err() {
            eprintln!("restic is not installed, skipping the compatibility check");
            return;
        }

        let repo_dir = tempfile::tempdir().expect("tempdir");
        let scratch = tempfile::tempdir().expect("tempdir");
        let source = source_tree();
        let source_path = source.path().canonicalize().expect("canonical");

        init_repository(repository(repo_dir.path(), PASSWORD)).expect("init");
        let request = request_with_excludes(source.path(), &scratch.path().join("excludes.txt"));
        let snapshot = backup(repository(repo_dir.path(), PASSWORD), &request).expect("backup");

        let restic = |args: &[&str]| {
            let output = Command::new("restic")
                .arg("--repo")
                .arg(repo_dir.path())
                .arg("--no-cache")
                .args(args)
                .env("RESTIC_PASSWORD", PASSWORD)
                .output()
                .expect("restic runs");
            assert!(
                output.status.success(),
                "restic {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };

        // restic sees our snapshot ...
        let listed: serde_json::Value =
            serde_json::from_str(&restic(&["snapshots", "--json"])).expect("json");
        let listed = listed.as_array().expect("array");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], snapshot.id.to_hex().as_str());
        assert_eq!(listed[0]["hostname"], "testhost");
        assert_eq!(listed[0]["paths"][0], source_path.display().to_string());

        // ... considers the repository healthy, including all pack contents ...
        restic(&["check", "--read-data"]);

        // ... and restores the same bytes.
        let target = scratch.path().join("restic-restore");
        restic(&[
            "restore",
            "latest",
            "--target",
            target.to_str().expect("unicode"),
        ]);

        let restored_root = target.join(source_path.strip_prefix("/").expect("absolute"));
        assert_eq!(
            files_in(&restored_root),
            vec![
                ".r2ignore",
                "build/output.txt",
                "readme.md",
                "src/deep/data.bin",
                "src/main.rs",
            ]
        );
        assert_eq!(
            fs::read(restored_root.join("src/deep/data.bin")).expect("restored"),
            fs::read(source_path.join("src/deep/data.bin")).expect("source")
        );

        // and the other way around: a snapshot made by restic shows up for us
        restic(&[
            "backup",
            source_path.to_str().expect("unicode"),
            "--host",
            "restic-host",
        ]);
        let ours = all_snapshots(repo_dir.path(), PASSWORD).expect("list");
        assert_eq!(ours.len(), 2);
        assert_eq!(ours[1].hostname, "restic-host");
    }
}
