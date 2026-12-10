use super::*;
use crate::checkpoint::{CheckpointFs, git};
use ego_core::event::id::SessionId;
use ego_core::permit::{CanonPath, Fs};
use std::io::Write;

// Catches: replacing or deleting a file after a late in-place save, or
// accepting a new inode that happens to contain the same bytes.
#[test]
fn restore_refuses_external_save_after_preparation() {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    git(&root, &["init", "--quiet"], &[]).unwrap();
    let session = SessionId::new();
    let adapter = CheckpointFs::new(session);
    let repo = Repository::discover(&root, session).unwrap().unwrap();
    let mut lock = repo.lock().unwrap();

    for existed in [true, false] {
        for same_content in [false, true] {
            let target = root.join(format!("target-{existed}-{same_content}"));
            if existed {
                fs::write(&target, b"original").unwrap();
            }
            let attempt = adapter.write_attempt(&CanonPath::new(target.clone()), b"postimage");
            attempt.result.unwrap();
            let checkpoint = attempt.checkpoint.unwrap();

            let _guard = lock.write().unwrap();
            let (_, prepared) = PreparedRestore::prepare(&repo, &checkpoint).unwrap();
            let prepared = prepared.expect("the checkpoint changes the worktree");
            let metadata = fs::metadata(&target).unwrap();
            let times = fs::FileTimes::new().set_modified(metadata.modified().unwrap());
            let external_bytes: &[u8] = if same_content {
                let mut save = tempfile::NamedTempFile::new_in(&root).unwrap();
                save.write_all(b"postimage").unwrap();
                save.as_file()
                    .set_permissions(metadata.permissions())
                    .unwrap();
                save.as_file().set_times(times).unwrap();
                save.persist(&target).unwrap();
                b"postimage"
            } else {
                let mut save = fs::OpenOptions::new().write(true).open(&target).unwrap();
                save.write_all(b"edit save").unwrap();
                save.set_times(times).unwrap();
                b"edit save"
            };

            let result = prepared.commit(&repo);
            assert_eq!(fs::read(&target).unwrap(), external_bytes);
            assert!(result.unwrap_err().to_string().contains("external change"));
        }
    }
}

// Catches: claiming an external file's identity or counting an undo as
// completed because a refused restore had staged the same identity and bytes.
#[test]
fn rewind_rejects_identity_from_restore_refused_after_external_save() {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    git(&root, &["init", "--quiet"], &[]).unwrap();
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let target = workspace.join("target");
    let reused_identity = root.join("external-save");
    fs::write(&target, b"original").unwrap();

    let session = SessionId::new();
    let adapter = CheckpointFs::new(session);
    let write = |bytes| {
        let attempt = adapter.write_attempt(&CanonPath::new(target.clone()), bytes);
        attempt.result.unwrap();
        attempt.checkpoint.unwrap()
    };
    let older = write(b"first edit");
    let newer = write(b"second edit");
    let repo = Repository::discover(&root, session).unwrap().unwrap();

    let selected = [&newer[..], &older[..]];
    let history = CheckpointFs::history(&root, session).unwrap();
    let before = CheckpointFs::preview_rewind(&root, session, &selected, &history).unwrap();
    assert!(!before.pending.unwrap().conflict);

    {
        let mut lock = repo.lock().unwrap();
        let _guard = lock.write().unwrap();
        let prepared = PreparedRestore::prepare(&repo, &newer).unwrap().1.unwrap();
        let staged = fs::read_dir(&workspace)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path != &target)
            .unwrap();
        // Keep the staged identity alive to model recycling without relying
        // on the filesystem's inode allocator or timestamp resolution.
        fs::hard_link(staged, &reused_identity).unwrap();
        fs::write(&target, b"operator save").unwrap();
        let error = prepared.commit(&repo).unwrap_err();
        assert!(error.to_string().contains("external change"));
        assert_eq!(fs::read(&target).unwrap(), b"operator save");
    }

    fs::rename(reused_identity, &target).unwrap();
    let history = CheckpointFs::history(&root, session).unwrap();
    let retry = CheckpointFs::preview_rewind(&root, session, &selected, &history).unwrap();
    let older_only = CheckpointFs::preview_rewind(&root, session, &[&older], &history).unwrap();
    assert!(retry.completed.is_empty(), "the refused restore never ran");
    assert!(older_only.pending.unwrap().conflict);
    assert!(CheckpointFs::restore(&root, session, &older).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"first edit");
}

// Catches: matching a different Windows file by creation time and bytes alone,
// including a legacy checkpoint that has no handle-based identity.
#[test]
fn checkpoint_windows_identity_refuses_creation_time_collision() {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    git(&root, &["init", "--quiet"], &[]).unwrap();
    let session = SessionId::new();
    let target = root.join("edited");
    let before = b"before";
    let after = b"after";
    fs::write(&target, before).unwrap();
    let attempt = CheckpointFs::new(session).write_attempt(&CanonPath::new(target.clone()), after);
    attempt.result.unwrap();
    let repo = Repository::discover(&root, session).unwrap().unwrap();
    let mut record = repo.record(&attempt.checkpoint.unwrap()).unwrap();
    let mut current = ObservedFile::read(&target).unwrap().unwrap();
    // Inject handle IDs at the durable identity comparison, not filesystem
    // timestamps: the fixture must not depend on Windows timestamp precision.
    current.version.identity.windows_file_id = Some((1, 2));
    let mut recorded = current.version.identity.clone();
    for id in [Some((1, 2)), Some((1, 3)), Some((2, 2)), None] {
        recorded.windows_file_id = id;
        record.postimage_identity = Some(recorded.clone());
        let checkpoint = repo.save(&record, before, after).unwrap();
        let record = repo.record(&checkpoint).unwrap();
        let (preview, _) = repo
            .compare(&checkpoint, &record, true, Some(&current), |_, _| Ok(false))
            .unwrap();
        assert_eq!(preview.conflict, id != Some((1, 2)), "{id:?}");
    }
}

// Catches: requiring provenance for an already absent path after interrupted
// erase, or presenting convergence as a fresh removal on retry.
#[test]
fn rewind_converges_after_interrupted_erase_without_attribution() {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    git(&root, &["init", "--quiet"], &[]).unwrap();
    let session = SessionId::new();
    let target = root.join("created-by-session");
    let attempt =
        CheckpointFs::new(session).write_attempt(&CanonPath::new(target.clone()), b"created");
    attempt.result.unwrap();
    let checkpoint = attempt.checkpoint.unwrap();
    let repo = Repository::discover(&root, session).unwrap().unwrap();
    {
        let mut lock = repo.lock().unwrap();
        let _guard = lock.write().unwrap();
        let (_, prepared) = PreparedRestore::prepare(&repo, &checkpoint).unwrap();
        drop(prepared.expect("durable erase intent"));
        assert!(target.is_file(), "erase did not run");
    }
    fs::remove_file(&target).unwrap();

    let history = CheckpointFs::history(&root, session).unwrap();
    let preview = CheckpointFs::preview_rewind(&root, session, &[&checkpoint], &history).unwrap();
    assert!(preview.pending.is_none());
    assert_eq!(preview.completed.len(), 1);
    assert_eq!(preview.completed[0].checkpoint, checkpoint);
    assert!(preview.completed[0].already_original);
    assert!(!preview.completed[0].conflict);
}

// A durable erase intent alone must not make rewind skip an unremoved file.
#[test]
fn rewind_retries_an_interrupted_erase_while_the_postimage_remains() {
    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    git(&root, &["init", "--quiet"], &[]).unwrap();
    let session = SessionId::new();
    let target = root.join("created-by-session");
    let attempt =
        CheckpointFs::new(session).write_attempt(&CanonPath::new(target.clone()), b"created");
    attempt.result.unwrap();
    let checkpoint = attempt.checkpoint.unwrap();
    let repo = Repository::discover(&root, session).unwrap().unwrap();
    {
        let mut lock = repo.lock().unwrap();
        let _guard = lock.write().unwrap();
        let (_, prepared) = PreparedRestore::prepare(&repo, &checkpoint).unwrap();
        drop(prepared.expect("durable erase intent"));
    }

    let history = CheckpointFs::history(&root, session).unwrap();
    assert!(history.first().unwrap().restoration);
    let preview = CheckpointFs::preview_rewind(&root, session, &[&checkpoint], &history).unwrap();
    assert!(preview.completed.is_empty());
    let pending = preview.pending.unwrap();
    assert!(!pending.already_original && !pending.conflict);
    assert_eq!(fs::read(&target).unwrap(), b"created");

    CheckpointFs::restore(&root, session, &checkpoint).unwrap();
    assert!(!target.exists());
    let history = CheckpointFs::history(&root, session).unwrap();
    let result = CheckpointFs::preview_rewind(&root, session, &[&checkpoint], &history).unwrap();
    assert!(result.pending.is_none());
    assert_eq!(result.completed.len(), 1);
    assert!(result.completed[0].already_original);
}
