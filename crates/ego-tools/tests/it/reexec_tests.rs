use crate::reexec::{child_test, run_child};

// Catches a stale exact name passing because libtest exits zero on an empty run.
#[test]
#[should_panic(expected = "child must pass exactly one test")]
fn reexec_rejects_missing_child_test() {
    run_child("missing_child_test_359", |_| {});
}

#[test]
fn reexec_accepts_one_successful_child_test() {
    if std::env::var_os("EGO_REEXEC_SELF_TEST").is_none() {
        run_child(child_test!(), |command| {
            command.env("EGO_REEXEC_SELF_TEST", "1");
        });
    }
}

#[test]
#[should_panic(expected = "child must pass exactly one test")]
fn reexec_rejects_failed_child_process() {
    run_child(child_test!(), |command| {
        command.arg("--invalid-libtest-option-359");
    });
}
