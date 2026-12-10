//! Re-exec an integration test with isolated process state and verify libtest ran it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

// The local marker's type path includes its enclosing test function. Strip the
// integration crate prefix that module_path! includes but libtest omits.
macro_rules! child_test {
    () => {{
        fn reexec_marker() {}
        $crate::reexec::test_name(module_path!(), reexec_marker)
    }};
}
pub(crate) use child_test;

pub fn test_name<T>(module: &str, _: T) -> &'static str {
    let path = std::any::type_name::<T>()
        .strip_suffix("::reexec_marker")
        .expect("the child marker must be local to the test");
    assert!(path.starts_with(module));
    path.split_once("::").expect("libtest path").1
}

pub fn run_child(name: &str, configure: impl FnOnce(&mut Command)) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--nocapture"]);
    configure(&mut command);
    assert_one_child_test(&command.output().expect("run libtest child"));
}

// In the shared `it` binary, non-macOS cases only need `run_child`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn run_isolated(
    name: &str,
    (case_var, root_var): (&str, &str),
    root: impl FnOnce() -> tempfile::TempDir,
    dirs: &[&str],
    ego_home: &str,
    configure: impl FnOnce(&mut Command, &Path),
) -> Option<PathBuf> {
    if std::env::var(case_var).as_deref() == Ok(name) {
        return Some(std::fs::canonicalize(std::env::var_os(root_var).unwrap()).unwrap());
    }
    let root = root();
    for dir in dirs {
        std::fs::create_dir(root.path().join(dir)).unwrap();
    }
    run_child(name, |command| {
        command
            .env(case_var, name)
            .env(root_var, root.path())
            .env("HOME", root.path().join("home"))
            .env("TMPDIR", root.path().join("tmp"))
            .env("EGO_HOME", root.path().join(ego_home));
        configure(command, root.path());
    });
    None
}

fn assert_one_child_test(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && stdout
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed;")),
        "child must pass exactly one test\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
