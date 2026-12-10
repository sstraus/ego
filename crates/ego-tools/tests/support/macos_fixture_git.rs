use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// Resolve Apple Git before confinement so the fixture does not run Xcode
/// license and SDK checks on each confined Git invocation.
pub fn binary() -> OsString {
    static GIT: OnceLock<OsString> = OnceLock::new();
    GIT.get_or_init(|| {
        let output = Command::new("/usr/bin/xcrun")
            .args(["--find", "git"])
            .output()
            .expect("run xcrun --find git");
        assert!(output.status.success(), "xcrun --find git: {output:?}");
        let git = OsString::from(String::from_utf8(output.stdout).unwrap().trim());
        assert!(Path::new(&git).is_absolute(), "expected absolute Git path");
        git
    })
    .clone()
}
