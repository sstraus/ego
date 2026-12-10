use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    stamp();

    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }

    let stack = match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => "/STACK:8388608",
        Ok("gnu") => "-Wl,--stack,8388608",
        _ => return,
    };
    // The OAuth fixture calls the production main and needs the same process stack.
    for binary in ["ego", "ego-oauth-pty-fixture"] {
        println!("cargo::rustc-link-arg-bin={binary}={stack}");
    }
}

/// Name the build in the binary: the commit it was cut from and its profile.
///
/// `EGO_BUILD_COMMIT` overrides the lookup for a build outside a git checkout
/// (a source archive, a packaging sandbox). Without git and without the override
/// the answer is `unknown`; the build never fails over it.
fn stamp() {
    println!("cargo::rerun-if-env-changed=EGO_BUILD_COMMIT");
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let commit = std::env::var("EGO_BUILD_COMMIT")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| git_commit(&manifest));
    println!("cargo::rustc-env=EGO_BUILD_COMMIT={commit}");
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "unknown".to_owned());
    println!("cargo::rustc-env=EGO_BUILD_PROFILE={profile}");
}

fn git_commit(manifest: &Path) -> String {
    // HEAD records checkout changes. Its private reflog also records commits
    // on the checked-out branch, even when HEAD itself does not change.
    // Watching the shared packed-refs file would rebuild on unrelated updates.
    if let Some(path) = git(manifest, &["rev-parse", "--git-path", "HEAD"]) {
        let path = manifest.join(path);
        println!("cargo::rerun-if-changed={}", path.display());
    }
    let reflog = git(manifest, &["rev-parse", "--git-path", "logs/HEAD"])
        .map(|path| manifest.join(path))
        .filter(|path| path.is_file());
    // When the reflog is absent, use the exact branch ref. Cargo treats a
    // missing loose ref as dirty, so packed branches still get a fresh stamp.
    let changed = reflog.or_else(|| {
        let reference = git(manifest, &["symbolic-ref", "-q", "HEAD"])?;
        git(manifest, &["rev-parse", "--git-path", &reference]).map(|path| manifest.join(path))
    });
    if let Some(path) = changed {
        println!("cargo::rerun-if-changed={}", path.display());
    }
    git(manifest, &["rev-parse", "--short=9", "HEAD"]).unwrap_or_else(|| "unknown".to_owned())
}

fn git(directory: &Path, arguments: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}
