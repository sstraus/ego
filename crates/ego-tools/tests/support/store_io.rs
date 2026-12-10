//! Explicit pass-through methods for filesystem spies and fault injectors.

// Each double lists only the methods it delegated before. In particular,
// optional StoreIo methods retain their defaults unless explicitly listed.
macro_rules! forward_store_io {
    ($receiver:ident => $target:expr; $($method:ident),+ $(,)?) => {
        $(crate::store_io::forward_store_io!(@method $receiver, $target, $method);)+
    };
    (@method $receiver:ident, $target:expr, file_revision) => {
        fn file_revision(&$receiver, path: &std::path::Path) -> std::io::Result<Option<ego_tools::store::FileRevision>> {
            ($target).file_revision(path)
        }
    };
    (@method $receiver:ident, $target:expr, replace_atomic_private) => {
        fn replace_atomic_private(&$receiver, path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
            ($target).replace_atomic_private(path, bytes)
        }
    };
    (@method $receiver:ident, $target:expr, create_new) => {
        fn create_new(&$receiver, path: &std::path::Path) -> std::io::Result<()> {
            ($target).create_new(path)
        }
    };
    (@method $receiver:ident, $target:expr, visit_file) => {
        fn visit_file(
            &$receiver,
            path: &std::path::Path,
            visitor: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
        ) -> std::io::Result<bool> {
            ($target).visit_file(path, visitor)
        }
    };
    (@method $receiver:ident, $target:expr, publish_new) => {
        fn publish_new(&$receiver, staging: &std::path::Path, target: &std::path::Path) -> std::io::Result<bool> {
            ($target).publish_new(staging, target)
        }
    };
    (@method $receiver:ident, $target:expr, list_files) => {
        fn list_files(&$receiver, path: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
            ($target).list_files(path)
        }
    };
    (@method $receiver:ident, $target:expr, append_line) => {
        fn append_line(&$receiver, path: &std::path::Path, line: &[u8]) -> std::io::Result<()> {
            ($target).append_line(path, line)
        }
    };
    (@method $receiver:ident, $target:expr, fsync) => {
        fn fsync(&$receiver, path: &std::path::Path) -> std::io::Result<()> {
            ($target).fsync(path)
        }
    };
    (@method $receiver:ident, $target:expr, read) => {
        fn read(&$receiver, path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
            ($target).read(path)
        }
    };
    (@method $receiver:ident, $target:expr, exists) => {
        fn exists(&$receiver, path: &std::path::Path) -> std::io::Result<bool> {
            ($target).exists(path)
        }
    };
    (@method $receiver:ident, $target:expr, replace_atomic) => {
        fn replace_atomic(&$receiver, path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
            ($target).replace_atomic(path, bytes)
        }
    };
    (@method $receiver:ident, $target:expr, replace_atomic_publication) => {
        fn replace_atomic_publication(&$receiver, path: &std::path::Path, bytes: &[u8]) -> std::io::Result<ego_tools::store::AtomicReplacePublication> {
            ($target).replace_atomic_publication(path, bytes)
        }
    };
    (@method $receiver:ident, $target:expr, truncate) => {
        fn truncate(&$receiver, path: &std::path::Path, len: u64) -> std::io::Result<()> {
            ($target).truncate(path, len)
        }
    };
    (@method $receiver:ident, $target:expr, remove_file) => {
        fn remove_file(&$receiver, path: &std::path::Path) -> std::io::Result<()> {
            ($target).remove_file(path)
        }
    };
    (@method $receiver:ident, $target:expr, list_dirs) => {
        fn list_dirs(&$receiver, path: &std::path::Path) -> std::io::Result<Vec<std::path::PathBuf>> {
            ($target).list_dirs(path)
        }
    };
}

pub(crate) use forward_store_io;

use ego_tools::store::{AtomicReplacePublication, FileRevision, OsIo, StoreIo};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Append,
    Fsync,
    Read,
    Exists,
    Replace,
    Publish,
    Truncate,
    Remove,
    CreateNew,
    AppendBytes,
    PublishNew,
    ListDirs,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum Fault {
    #[default]
    Pass,
    Fail(&'static str),
    FailKind(io::ErrorKind, &'static str),
    PublishUncertain(&'static str),
}

type FaultHook = dyn Fn(Operation, &Path) -> Fault + Send + Sync;

/// Record each call before applying the scenario's fault at the filesystem edge.
#[derive(Clone)]
pub(crate) struct FaultIo {
    hook: Arc<FaultHook>,
    file_revisions: bool,
    calls: Arc<[AtomicUsize; Operation::ListDirs as usize + 1]>,
}

impl FaultIo {
    pub(crate) fn new(hook: impl Fn(Operation, &Path) -> Fault + Send + Sync + 'static) -> Self {
        Self {
            hook: Arc::new(hook),
            file_revisions: false,
            calls: Default::default(),
        }
    }

    pub(crate) fn with_file_revisions(mut self) -> Self {
        self.file_revisions = true;
        self
    }

    pub(crate) fn calls(&self, operation: Operation) -> usize {
        self.calls[operation as usize].load(Ordering::SeqCst)
    }

    fn fault(&self, operation: Operation, path: &Path) -> io::Result<Fault> {
        self.calls[operation as usize].fetch_add(1, Ordering::SeqCst);
        match (self.hook)(operation, path) {
            Fault::Fail(message) => Err(io::Error::other(message)),
            Fault::FailKind(kind, message) => Err(io::Error::new(kind, message)),
            fault => Ok(fault),
        }
    }
}

impl StoreIo for FaultIo {
    fn file_revision(&self, path: &Path) -> io::Result<Option<FileRevision>> {
        if self.file_revisions {
            OsIo.file_revision(path)
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "file revisions unavailable",
            ))
        }
    }

    fn create_new(&self, path: &Path) -> io::Result<()> {
        self.fault(Operation::CreateNew, path)?;
        OsIo.create_new(path)
    }

    fn append_bytes(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.fault(Operation::AppendBytes, path)?;
        OsIo.append_bytes(path, bytes)
    }

    fn publish_new(&self, staging: &Path, target: &Path) -> io::Result<bool> {
        self.fault(Operation::PublishNew, target)?;
        OsIo.publish_new(staging, target)
    }

    fn visit_file(
        &self,
        path: &Path,
        visitor: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<bool> {
        OsIo.visit_file(path, visitor)
    }

    fn list_files(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        OsIo.list_files(path)
    }

    fn append_line(&self, path: &Path, line: &[u8]) -> io::Result<()> {
        self.fault(Operation::Append, path)?;
        OsIo.append_line(path, line)
    }

    fn fsync(&self, path: &Path) -> io::Result<()> {
        self.fault(Operation::Fsync, path)?;
        OsIo.fsync(path)
    }

    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        self.fault(Operation::Read, path)?;
        OsIo.read(path)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.fault(Operation::Exists, path)?;
        OsIo.exists(path)
    }

    fn replace_atomic(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.fault(Operation::Replace, path)?;
        OsIo.replace_atomic(path, bytes)
    }

    fn replace_atomic_publication(
        &self,
        path: &Path,
        bytes: &[u8],
    ) -> io::Result<AtomicReplacePublication> {
        match self.fault(Operation::Publish, path)? {
            Fault::PublishUncertain(diagnostic) => {
                OsIo.replace_atomic(path, bytes)?;
                Ok(AtomicReplacePublication::PublishedDurabilityUncertain {
                    diagnostic: diagnostic.into(),
                })
            }
            _ => OsIo.replace_atomic_publication(path, bytes),
        }
    }

    fn truncate(&self, path: &Path, len: u64) -> io::Result<()> {
        self.fault(Operation::Truncate, path)?;
        OsIo.truncate(path, len)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.fault(Operation::Remove, path)?;
        OsIo.remove_file(path)
    }

    fn list_dirs(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.fault(Operation::ListDirs, path)?;
        OsIo.list_dirs(path)
    }
}
