//! Linux namespace confinement. Capability claims belong to the shared probes.

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use ego_core::permit::{
    BackendIdentity, CanonPath, Confinement, ExecCaps, ProcessError, RunConfinement,
};
use sha2::{Digest as _, Sha256};

use super::backend::{Backend, LaunchPrefix};
use super::dev_roots::DevRoots;

pub(crate) struct BwrapBackend {
    executable: OsString,
    arguments: Vec<OsString>,
    revision: String,
    maximum_caps: ExecCaps,
}

impl BwrapBackend {
    pub(crate) fn prepare(
        policy: &RunConfinement,
        scratch: &CanonPath,
        runtime_roots: &[CanonPath],
        dev: &DevRoots,
    ) -> Result<Self, ProcessError> {
        super::same_repository::validate_scope_exceptions(
            policy,
            &dev.write
                .iter()
                .cloned()
                .map(CanonPath::new)
                .chain(std::iter::once(scratch.clone()))
                .collect::<Vec<_>>(),
        )?;
        if policy.level() != Confinement::Off {
            super::user_config::capture()?;
        }
        if policy.level() == Confinement::Workspace {
            let mut writable = super::user_config::writable_roots(policy, scratch.as_path());
            writable.extend(dev.write.iter().map(|path| path.as_path()));
            super::user_config::reject_overlap(&writable)?;
        }
        // Use the installed system utility, never a model-controlled PATH lookup.
        let executable = fs::canonicalize("/usr/bin/bwrap")
            .map_err(|error| ProcessError::Backend(format!("bwrap unavailable: {error}")))?;
        let metadata = fs::metadata(&executable)
            .map_err(|error| ProcessError::Backend(format!("cannot inspect bwrap: {error}")))?;
        if !metadata.is_file() || !super::has_execute_permission(&metadata) {
            return Err(ProcessError::Backend(
                "bwrap is not an executable file".into(),
            ));
        }
        let image = fs::read(&executable)
            .map_err(|error| ProcessError::Backend(format!("cannot identify bwrap: {error}")))?;
        let mut identity = Sha256::new();
        super::update_digest_field(&mut identity, b"binary", &Sha256::digest(image))?;
        dev.bind_identity(&mut identity)?;
        const CC_ALTERNATIVE: &str = "/etc/alternatives/cc";
        let cc_target = (policy.level() != Confinement::Off
            && runtime_roots
                .iter()
                .any(|root| root.as_path() == Path::new("/usr"))
            && fs::read_link("/usr/bin/cc").is_ok_and(|link| link == Path::new(CC_ALTERNATIVE)))
        .then(|| fs::canonicalize(CC_ALTERNATIVE).ok())
        .flatten()
        .filter(|target| target.starts_with("/usr/bin") && super::is_executable(target));
        if let Some(target) = &cc_target {
            super::update_path_field(&mut identity, b"cc_alternative", target.as_os_str())?;
        }
        let revision = format!("bwrap-namespaces-v4-dev-roots:{:x}", identity.finalize());
        let mut arguments: Vec<OsString> = [
            "--die-with-parent",
            "--unshare-user",
            "--unshare-pid",
            "--cap-drop",
            "ALL",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        if policy.offline() {
            arguments.push("--unshare-net".into());
        }
        if policy.level() == Confinement::Off {
            bind(&mut arguments, "--bind", Path::new("/"));
        } else {
            for root in runtime_roots {
                bind(&mut arguments, "--ro-bind", root.as_path());
            }
            // Canonical runtime binds need the host's loader/shebang aliases too.
            for alias in ["/bin", "/sbin", "/lib", "/lib64"] {
                match fs::read_link(alias) {
                    Ok(target) => {
                        arguments.push("--symlink".into());
                        arguments.push(target.into_os_string());
                        arguments.push(alias.into());
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
                        ) => {}
                    Err(error) => {
                        return Err(ProcessError::Backend(format!(
                            "cannot inspect runtime alias {alias}: {error}"
                        )));
                    }
                }
            }
            // Keep Debian-style cc working without mounting /etc/alternatives.
            if let Some(target) = cc_target {
                arguments.extend([
                    "--symlink".into(),
                    target.into_os_string(),
                    CC_ALTERNATIVE.into(),
                ]);
            }
            bind_perimeter(&mut arguments, policy, scratch, dev);
        }
        // A private PID namespace prevents /proc from exposing host namespace
        // handles. No new session: the common lifecycle owns the process group.
        arguments.extend(["--proc", "/proc"].map(OsString::from));
        // Child launchers open /dev/null read/write to set up null stdio.
        bind(&mut arguments, "--dev-bind", Path::new("/dev/null"));
        for device in ["/dev/zero", "/dev/random", "/dev/urandom"] {
            bind(&mut arguments, "--ro-bind", Path::new(device));
        }
        if policy.level() != Confinement::Off {
            // The empty root's scaffolding is not another writable scratch.
            arguments.extend(["--remount-ro", "/proc", "--remount-ro", "/"].map(OsString::from));
        }
        arguments.push("--".into());
        Ok(Self {
            executable: executable.into_os_string(),
            arguments,
            revision,
            maximum_caps: policy.requirements().required(),
        })
    }
}

/// Policy roots, operator dev roots, the workspace and the scratch directory.
fn bind_perimeter(
    arguments: &mut Vec<OsString>,
    policy: &RunConfinement,
    scratch: &CanonPath,
    dev: &DevRoots,
) {
    for (path, writable) in super::dev_roots::perimeter(policy, scratch, dev) {
        bind(
            arguments,
            if writable { "--bind" } else { "--ro-bind" },
            &path,
        );
    }
}

fn bind(arguments: &mut Vec<OsString>, mode: &str, path: &Path) {
    arguments.push(mode.into());
    arguments.push(path.as_os_str().to_owned());
    arguments.push(path.as_os_str().to_owned());
}

impl Backend for BwrapBackend {
    fn identity(&self) -> BackendIdentity {
        BackendIdentity::new("bwrap", &self.revision)
    }

    fn maximum_demonstrable_caps(&self) -> ExecCaps {
        self.maximum_caps
    }

    fn launch_prefix(&self) -> LaunchPrefix {
        LaunchPrefix {
            program: Some(self.executable.clone()),
            args_before_target: self.arguments.clone(),
        }
    }
}

#[cfg(test)]
#[path = "bwrap_tests.rs"]
mod tests;
