//! Explicit operator-owned repository lifecycle; never automatic exit cleanup.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cli::{Args, SessionChoice, WorktreeAction};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub version: u32,
    pub id: Uuid,
    pub common_dir: PathBuf,
    pub source: PathBuf,
    pub source_ref: String,
    pub initial_head: String,
    pub branch: String,
    pub worktree: PathBuf,
    pub state: ReceiptState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptState {
    Pending,
    Ready,
    Removed,
}

/// The effect boundary shared by ordinary Git and the existing TUIC owner.
/// Hosted receipts remain owned by TUIC, not adopted into the local store.
pub trait Repository {
    fn create(
        &self,
        source: &Path,
        branch: &str,
    ) -> Result<(PathBuf, String, Option<WorktreeLease>), String>;
}

/// Owns an active checkout until drop, independently of inherited descriptors.
/// The lock file stays in place so later launches lock the same inode.
#[derive(Debug)]
pub struct WorktreeLease {
    file: File,
}

impl Drop for WorktreeLease {
    fn drop(&mut self) {
        // On Unix, fork/dup shares the open file description. Close-on-exec
        // cannot prevent a concurrent child from retaining it before exec.
        // Unlock before closing so that child cannot extend our lease.
        let _ = self.file.unlock();
    }
}

/// Only a held checkout lock is retryable during queued session admission.
#[derive(Debug)]
pub enum LaunchError {
    Busy,
    Failed(String),
}

impl From<String> for LaunchError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("worktree is in use by another ego process"),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

pub struct LocalRepository {
    home: PathBuf,
}

impl LocalRepository {
    pub fn new(home: PathBuf) -> Self {
        Self { home }
    }

    fn directory(&self) -> PathBuf {
        self.home.join("worktrees")
    }

    fn lock(&self) -> Result<fd_lock::RwLock<File>, String> {
        let dir = self.directory();
        fs::create_dir_all(&dir).map_err(error)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Ok(fd_lock::RwLock::new(
            options.open(dir.join("lifecycle.lock")).map_err(error)?,
        ))
    }

    fn lease(&self, id: Uuid) -> Result<WorktreeLease, String> {
        self.try_lease(id).map_err(|error| error.to_string())
    }

    fn try_lease(&self, id: Uuid) -> Result<WorktreeLease, LaunchError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(self.directory().join(format!("{id}.active")))
            .map_err(error)?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => LaunchError::Busy,
            std::fs::TryLockError::Error(error) => LaunchError::Failed(error.to_string()),
        })?;
        Ok(WorktreeLease { file })
    }

    fn existing_lease(&self, directory: &Path) -> Result<Option<WorktreeLease>, LaunchError> {
        let directory = fs::canonicalize(directory).map_err(error)?;
        let checkouts = self.directory().join("checkouts");
        let Ok(relative) = directory.strip_prefix(checkouts) else {
            return Ok(None);
        };
        let Some(id) = relative
            .components()
            .next()
            .and_then(|part| part.as_os_str().to_str())
        else {
            return Ok(None);
        };
        let id = Uuid::parse_str(id).map_err(error)?;
        let mut lock = self.lock()?;
        let _guard = lock.try_write().map_err(error)?;
        let receipt = self.read(id)?;
        if receipt.state == ReceiptState::Removed {
            return Err(LaunchError::Failed(
                "owned worktree receipt has been removed".into(),
            ));
        }
        self.try_lease(id).map(Some)
    }

    fn publish(&self, receipt: &Receipt) -> Result<(), String> {
        let dir = self.directory();
        let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(error)?;
        serde_json::to_writer_pretty(&mut file, receipt).map_err(error)?;
        file.write_all(b"\n").map_err(error)?;
        file.as_file().sync_all().map_err(error)?;
        file.persist(dir.join(format!("{}.json", receipt.id)))
            .map_err(error)?;
        ego_tools::fs::sync_directory(&dir).map_err(error)
    }

    pub fn read(&self, id: Uuid) -> Result<Receipt, String> {
        let path = self.directory().join(format!("{id}.json"));
        let receipt: Receipt =
            serde_json::from_slice(&fs::read(path).map_err(error)?).map_err(error)?;
        if receipt.version != 1 || receipt.id != id {
            return Err("unknown or mismatched worktree receipt".into());
        }
        if receipt.worktree != self.directory().join("checkouts").join(id.to_string()) {
            return Err("receipt checkout does not match its owned location".into());
        }
        Ok(receipt)
    }

    pub fn cleanup(&self, id: Uuid) -> Result<Receipt, String> {
        let mut lock = self.lock()?;
        let _guard = lock.try_write().map_err(error)?;
        let mut receipt = self.read(id)?;
        let _lease = self.lease(id)?;
        if receipt.state == ReceiptState::Removed {
            return Ok(receipt);
        }
        if !receipt.worktree.try_exists().map_err(error)? {
            // Removal may have completed before the final receipt was durable.
            // Do not remove/prune anything during this recovery observation.
            let registered = git(&receipt.source, &["worktree", "list", "--porcelain", "-z"])?;
            let checkout = ordinary_path(&receipt.worktree)?;
            if registered
                .split('\0')
                .filter_map(|field| field.strip_prefix("worktree "))
                .any(|path| Path::new(path) == checkout)
            {
                return Err(
                    "checkout is missing but Git still registers it; recovery needs inspection"
                        .into(),
                );
            }
            receipt.state = ReceiptState::Removed;
            self.publish(&receipt)?;
            return Ok(receipt);
        }
        // Git's own worktree index and the checkout's metadata must agree with
        // the receipt. A moved/replaced directory is not ours to delete.
        if fs::canonicalize(&receipt.worktree).map_err(error)? != receipt.worktree {
            return Err("checkout path was replaced by a symlink; retaining worktree".into());
        }
        let common = common_dir(&receipt.worktree)?;
        if common != receipt.common_dir {
            return Err("checkout Git identity changed; retaining worktree".into());
        }
        let branch = git(&receipt.worktree, &["symbolic-ref", "--quiet", "HEAD"])?;
        if branch != format!("refs/heads/{}", receipt.branch) {
            return Err("checkout branch changed; retaining worktree".into());
        }
        let status = git(
            &receipt.worktree,
            &[
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=none",
            ],
        )?;
        if !status.is_empty() {
            return Err("worktree has uncommitted changes; cleanup refused".into());
        }
        let head = git(&receipt.worktree, &["rev-parse", "--verify", "HEAD"])?;
        git(
            &receipt.worktree,
            &["merge-base", "--is-ancestor", &head, &receipt.source_ref],
        )
        .map_err(|_| "worktree has unmerged commits; cleanup refused".to_owned())?;
        if head != receipt.initial_head {
            let upstream = git(
                &receipt.worktree,
                &[
                    "rev-parse",
                    "--verify",
                    &format!(
                        "{}@{{upstream}}",
                        receipt
                            .source_ref
                            .strip_prefix("refs/heads/")
                            .unwrap_or(&receipt.source_ref)
                    ),
                ],
            )
            .map_err(|_| "no upstream proof for new commits; cleanup refused".to_owned())?;
            git(
                &receipt.worktree,
                &["merge-base", "--is-ancestor", &head, &upstream],
            )
            .map_err(|_| "worktree has unpushed commits; cleanup refused".to_owned())?;
        }
        // Ignore no files and never pass --force. Git rechecks dirty state and
        // refuses worktrees containing submodules rather than discarding them.
        // Run Git from the source: Windows cannot delete a process's working
        // directory, so removal started inside the checkout always fails there.
        let checkout = ordinary_path(&receipt.worktree)?;
        git(
            &receipt.source,
            &[
                "worktree",
                "remove",
                checkout.to_str().ok_or("non-UTF-8 checkout")?,
            ],
        )?;
        receipt.state = ReceiptState::Removed;
        self.publish(&receipt)?;
        Ok(receipt)
    }
}

impl Repository for LocalRepository {
    fn create(
        &self,
        source: &Path,
        branch: &str,
    ) -> Result<(PathBuf, String, Option<WorktreeLease>), String> {
        validate_branch(source, branch)?;
        let mut lock = self.lock()?;
        let _guard = lock.try_write().map_err(error)?;
        let source = fs::canonicalize(source).map_err(error)?;
        let common_dir = common_dir(&source)?;
        let head = git(&source, &["rev-parse", "--verify", "HEAD"])?;
        let source_ref =
            git(&source, &["symbolic-ref", "--quiet", "HEAD"]).unwrap_or_else(|_| head.clone());
        let id = Uuid::new_v4();
        let worktree = self.directory().join("checkouts").join(id.to_string());
        let parent = worktree.parent().ok_or("missing checkout parent")?;
        fs::create_dir_all(parent).map_err(error)?;
        let checkout = git_directory(parent)?.join(id.to_string());
        let mut receipt = Receipt {
            version: 1,
            id,
            common_dir,
            source,
            source_ref,
            initial_head: head,
            branch: branch.to_owned(),
            worktree,
            state: ReceiptState::Pending,
        };
        // Intent survives Git failure, process death and uncertain publication.
        self.publish(&receipt)?;
        let lease = self.lease(id)?;
        git(
            &receipt.source,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                checkout.to_str().ok_or("non-UTF-8 checkout")?,
                &receipt.initial_head,
            ],
        )
        .map_err(|message| format!("{message}; retained receipt {id}"))?;
        receipt.state = ReceiptState::Ready;
        self.publish(&receipt)
            .map_err(|message| format!("{message}; retain checkout and inspect receipt {id}"))?;
        let text = serde_json::to_string(&receipt).map_err(error)?;
        Ok((receipt.worktree, text, Some(lease)))
    }
}

struct TuicRepository {
    executable: PathBuf,
}

impl TuicRepository {
    fn detect(session: Option<&OsStr>, path: Option<&OsStr>) -> Option<Self> {
        ego_tools::exec::tuic_binary(session, path).map(|executable| Self { executable })
    }
}

impl Repository for TuicRepository {
    fn create(
        &self,
        source: &Path,
        branch: &str,
    ) -> Result<(PathBuf, String, Option<WorktreeLease>), String> {
        validate_branch(source, branch)?;
        let request = serde_json::json!({
            "action": "worktree_create", "path": fs::canonicalize(source).map_err(error)?,
            "branch": branch, "spawn_session": false
        });
        let output = Command::new(&self.executable)
            .args(["mcp", "repo", &request.to_string()])
            .stdin(Stdio::null())
            .output()
            .map_err(error)?;
        if !output.status.success() {
            return Err(format!(
                "TUIC worktree creation failed: {}; no local fallback",
                output.status
            ));
        }
        let text = String::from_utf8(output.stdout).map_err(error)?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(error)?;
        let path = value["worktree_path"]
            .as_str()
            .ok_or("TUIC returned no worktree_path; retain host ownership and inspect TUIC")?;
        let path = fs::canonicalize(path).map_err(error)?;
        if common_dir(&path)? != common_dir(source)?
            || git(&path, &["symbolic-ref", "--quiet", "HEAD"])? != format!("refs/heads/{branch}")
        {
            return Err(
                "TUIC checkout does not match requested repository and branch; inspect TUIC".into(),
            );
        }
        Ok((path, text, None))
    }
}

fn validate_branch(source: &Path, branch: &str) -> Result<(), String> {
    if branch.is_empty() || branch.starts_with('-') || branch == "HEAD" {
        return Err("--worktree requires an explicit new branch name".into());
    }
    git(source, &["check-ref-format", "--branch", branch])?;
    // --branch accepts @{-1} shorthand. It is not exact branch consent.
    if branch.contains("@{") {
        return Err("worktree branch must be literal, not a checkout shorthand".into());
    }
    Ok(())
}

fn common_dir(source: &Path) -> Result<PathBuf, String> {
    let path = git(
        source,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    fs::canonicalize(path).map_err(error)
}

/// The ordinary spelling of a canonical path, without resolving aliases.
/// Keep the original canonical spelling for filesystem identity and receipts;
/// Git for Windows and launch hosts also use the non-verbatim spelling.
pub(crate) fn ordinary_path(path: &Path) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let text = path.to_str().ok_or("non-UTF-8 Git path")?;
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(disk) = text.strip_prefix(r"\\?\") {
            if matches!(
                disk.as_bytes(),
                [b'A'..=b'Z' | b'a'..=b'z', b':', b'\\', ..]
            ) {
                return Ok(PathBuf::from(disk));
            }
            return Err("Git does not support this verbatim Windows path".into());
        }
    }
    Ok(path.to_path_buf())
}

fn git_directory(path: &Path) -> Result<PathBuf, String> {
    let ordinary = ordinary_path(path)?;
    if ordinary != path && fs::canonicalize(&ordinary).map_err(error)? != path {
        return Err("ordinary Git path does not identify the canonical directory".into());
    }
    Ok(ordinary)
}

fn git_command(source: &Path) -> Result<Command, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(git_directory(source)?)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "submodule.recurse=false",
            "-c",
            "core.fsmonitor=false",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null());
    Ok(command)
}

fn git(source: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = git_command(source)?;
    let output = command.args(args).output().map_err(error)?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map(|s| s.trim_end_matches(['\r', '\n']).to_owned())
        .map_err(error)
}

fn error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn home() -> Result<PathBuf, String> {
    let path =
        ego_tools::paths::ego_home().ok_or("worktree lifecycle requires EGO_HOME or HOME")?;
    fs::create_dir_all(&path).map_err(error)?;
    fs::canonicalize(path).map_err(error)
}

// Managed worktrees also need the local CLI to send repository requests.
fn tuic_repository() -> Option<TuicRepository> {
    TuicRepository::detect(
        ego_tools::host::session_marker().as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// Run before trust/config/provider admission: all subsequent consumers use
/// the actual checkout directory, not the source repository's directory.
pub fn launch(args: &mut Args) -> Result<Option<WorktreeLease>, LaunchError> {
    let source = args
        .directory
        .clone()
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
        .map_err(error)?;
    let Some(branch) = args.worktree.take() else {
        return if tuic_repository().is_some() {
            Ok(None)
        } else {
            LocalRepository::new(home()?).existing_lease(&source)
        };
    };
    if !matches!(args.session, SessionChoice::New) {
        return Err(LaunchError::Failed(
            "--worktree requires a new unnamed session".into(),
        ));
    }
    let adapter: Box<dyn Repository> = match tuic_repository() {
        Some(repository) => Box::new(repository),
        None => Box::new(LocalRepository::new(home()?)),
    };
    let (path, receipt, lease) = adapter.create(&source, &branch)?;
    eprintln!("Retained worktree receipt: {receipt}");
    args.directory = Some(path);
    Ok(lease)
}

pub fn execute(action: &WorktreeAction) -> Result<String, String> {
    if tuic_repository().is_some() {
        return Err("TUIC owns hosted worktrees; use its repo lifecycle and receipts".into());
    }
    let repository = LocalRepository::new(home()?);
    let receipt = match action {
        WorktreeAction::Show { receipt } => repository.read(*receipt)?,
        WorktreeAction::Cleanup { receipt } => repository.cleanup(*receipt)?,
    };
    serde_json::to_string_pretty(&receipt).map_err(error)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // Catches: Seatbelt grants a non-executable tuic that worktree lookup skips.
    #[cfg(target_os = "macos")]
    #[test]
    fn hosted_tuic_lookups_agree_with_non_executable_first_on_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let decoy = first.path().join("tuic");
        let runnable = second.path().join("tuic");
        fs::write(&decoy, "").unwrap();
        fs::set_permissions(&decoy, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&runnable, "").unwrap();
        fs::set_permissions(&runnable, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        let session = Some(OsStr::new("test-host"));
        let selected = TuicRepository::detect(session, Some(&path)).map(|repo| repo.executable);
        assert_eq!(selected.as_deref(), Some(runnable.as_path()));
        assert_eq!(ego_tools::exec::tuic_binary(session, Some(&path)), selected);
        let empty = Some(OsStr::new(""));
        assert!(TuicRepository::detect(empty, Some(&path)).is_none());
        assert_eq!(ego_tools::exec::tuic_binary(empty, Some(&path)), None);
    }

    // Catches: a fork-inherited open file description keeps a dropped launch active.
    #[test]
    fn inherited_descriptor_does_not_extend_worktree_lease_lifetime() {
        let home = tempfile::tempdir().unwrap();
        let repository = LocalRepository::new(home.path().to_owned());
        fs::create_dir_all(repository.directory()).unwrap();
        let id = Uuid::new_v4();
        let lease = repository.lease(id).unwrap();
        // dup and fork share the same kernel open file description. Keep the
        // duplicate alive to hold the pre-exec child interval deterministically.
        let inherited = lease.file.try_clone().unwrap();
        assert!(
            repository.lease(id).is_err(),
            "live owner must exclude cleanup"
        );
        drop(lease);
        let replacement = repository
            .lease(id)
            .expect("owner drop must release the lock while the duplicate is alive");
        drop(inherited);
        assert!(
            repository.lease(id).is_err(),
            "old child must not release new owner"
        );
        drop(replacement);
        assert!(
            repository.lease(id).is_ok(),
            "replacement drop must release its lock"
        );
    }
}
