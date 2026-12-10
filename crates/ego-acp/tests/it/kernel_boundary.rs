//! The protocol crate resolves independently of Ego session runtime crates.

use std::process::Command;

// Catches: the protocol kernel still bound to ego semantics.
#[test]
fn the_kernel_has_no_ego_core_dependency() {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let output = Command::new(env!("CARGO"))
        .args(["tree", "--offline", "--manifest-path", manifest])
        .args([
            "-p",
            "ego-acp",
            "-e",
            "normal,build,dev",
            "--prefix",
            "none",
        ])
        .output()
        .expect("cargo tree runs");
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).expect("cargo tree writes UTF-8");
    assert!(
        tree.lines()
            .any(|line| line.starts_with("agent-client-protocol ")),
        "the tree names the SDK, so it is the real graph:\n{tree}"
    );
    let bound: Vec<&str> = tree
        .lines()
        .filter(|line| line.starts_with("ego-") && !line.starts_with("ego-acp "))
        .collect();
    assert!(bound.is_empty(), "the kernel depends on {bound:?}");
}
