//! Restic repository operations, built on `rustic_core`.
//!
//! Everything in here works on an already constructed repository, so it does not care whether the data lives
//! in R2, another S3-compatible store or (in the tests) a local directory.

use crate::r2::ResticRepository;
use crate::rustic_backends::r2_backend::R2Backend;
use crate::rustic_progress::ProgressBar;
use anyhow::{Context, anyhow, bail};
use opendal::Operator;
use rustic_core::repofile::SnapshotFile;
use rustic_core::{
    BackupOptions, ConfigOptions, KeyOptions, LocalDestination, LocalSourceFilterOptions,
    LsOptions, OpenStatus, PathList, Repository, RepositoryOptions, RestoreOptions,
    SnapshotOptions,
};
use std::path::{Path, PathBuf};

pub type OpenRepository = Repository<ProgressBar, OpenStatus>;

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

    let snapshot = snapshot_opts.to_snapshot()?;

    repo.backup(&backup_opts, &source, snapshot)
        .context("Backup failed")
}

/// All snapshots in the repository, oldest first.
pub fn snapshots(repo: ResticRepository) -> anyhow::Result<Vec<SnapshotFile>> {
    let repo = open_repository(repo)?;

    let mut snapshots = repo
        .get_all_snapshots()
        .context("Could not list the snapshots")?;
    snapshots.sort_by_key(|snapshot| snapshot.time);

    Ok(snapshots)
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct RestoreRequest {
    /// (Prefix of) a snapshot id, or `latest`.
    pub snapshot: String,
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
    pub destinations: Vec<PathBuf>,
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
    if job.is_file && root.is_dir() {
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
        let on_disk = root.join(&path);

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

        let on_disk = job.destination.join(&path);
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
    node: rustic_core::repofile::Node,
    destination: PathBuf,
    is_file: bool,
}

impl RestoreJob {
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

/// Restore a snapshot, either to the original paths or below `request.target`.
///
/// The work is planned first without touching the disk. `confirm` then gets to see the plan and may veto it;
/// it is not called for dry runs.
pub fn restore(
    repo: ResticRepository,
    request: &RestoreRequest,
    confirm: impl FnOnce(&SnapshotFile, &RestoreSummary) -> bool,
) -> anyhow::Result<RestoreOutcome> {
    let snapshot_id = request.snapshot.trim();
    if snapshot_id.is_empty() || snapshot_id.contains(':') {
        bail!("`{snapshot_id}` is not a snapshot id; use (the start of) an id or `latest`.");
    }

    // look up the snapshot before loading the index, so a typo in the id fails fast
    let repo = open_repository(repo)?;

    let snapshot = repo
        .get_snapshot_from_str(snapshot_id, |_| true)
        .with_context(|| {
            format!(
                "Snapshot `{snapshot_id}` not found (see `r2-d2 snapshots` for what is available)"
            )
        })?;

    let repo = repo
        .to_indexed()
        .context("Could not read the repository index")?;

    // Rustic compares the snapshot against everything below the destination, so "original paths" is done per
    // backed-up path. Restoring the whole tree to `/` would scan (and with `delete`: empty!) the entire disk.
    let jobs: Vec<RestoreJob> = if let Some(target) = &request.target {
        vec![RestoreJob {
            node: repo.node_from_snapshot_and_path(&snapshot, "")?,
            destination: target.clone(),
            is_file: false,
        }]
    } else {
        snapshot
            .paths
            .iter()
            .map(|path| {
                let node = repo.node_from_snapshot_and_path(&snapshot, path)?;
                let is_file = !node.is_dir();

                Ok(RestoreJob {
                    node,
                    destination: PathBuf::from(path),
                    is_file,
                })
            })
            .collect::<anyhow::Result<_>>()?
    };

    if jobs.is_empty() {
        bail!("Snapshot `{}` does not contain any paths.", snapshot.id);
    }

    let restore_opts = RestoreOptions::default()
        .delete(request.delete)
        .verify_existing(request.verify_existing);
    let ls_opts = LsOptions::default().recursive(true);

    // 1. plan, without changing anything on disk
    let mut summary = RestoreSummary::default();
    if request.target.is_none() {
        summary.foreign_host = current_hostname()
            .filter(|hostname| *hostname != snapshot.hostname)
            .map(|_| snapshot.hostname.clone());
    }

    for job in &jobs {
        check_destination(job, repo.ls(&job.node, &ls_opts)?)?;

        // a destination that does not exist yet is planned against an empty directory
        let scratch;
        let destination = if job.destination.exists() {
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

/// Short, human friendly form of a snapshot id (like restic shows them).
pub fn short_id(snapshot: &SnapshotFile) -> String {
    snapshot.id.to_hex().chars().take(8).collect()
}

/// Make a path absolute without requiring it to exist (restore targets are usually new directories).
pub fn absolute_path(path: &Path) -> anyhow::Result<PathBuf> {
    Ok(std::path::absolute(path)?)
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
            snapshots(repository(repo_dir.path(), PASSWORD))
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

        let err = snapshots(repository(repo_dir.path(), PASSWORD)).expect_err("no repo yet");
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

        let err = snapshots(repository(repo_dir.path(), "wrong")).expect_err("wrong password");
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
            snapshots(repository(repo_dir.path(), PASSWORD))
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
        let listed = snapshots(repository(repo_dir.path(), PASSWORD)).expect("list");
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
            snapshots(repository(repo_dir.path(), PASSWORD))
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
            snapshots(repository(repo_dir.path(), PASSWORD))
                .expect("list")
                .len(),
            0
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
        let ours = snapshots(repository(repo_dir.path(), PASSWORD)).expect("list");
        assert_eq!(ours.len(), 2);
        assert_eq!(ours[1].hostname, "restic-host");
    }
}
