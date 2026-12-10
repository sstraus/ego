use ego_core::permit::{
    AdaptivePerimeter, CanonPath, Confinement, EnvPolicy, RunConfinement, SandboxAccess,
    SandboxGrant, SpawnSpec, StreamProvenance, ToolContentBlock, ToolOutputEncoding,
    ToolOutputProvenance, ToolResult,
};

// Catches: the portable refusal diagnostic suppresses the exact owner question
// for an instruction file beyond the workspace before the native backend can widen it.
#[test]
fn shared_instruction_names_offer_exact_owner_write() {
    let temporary = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(temporary.path()).unwrap();
    let workspace = home.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let workspace = CanonPath::new(workspace);
    let policy = RunConfinement::new(Confinement::Adaptive, false, workspace.clone())
        .unwrap()
        .with_adaptive_perimeter(AdaptivePerimeter {
            home: CanonPath::new(&home),
            writable: vec![],
            credentials: vec![],
            controls: vec![],
        });
    for name in ego_core::instruction_files::NAMES {
        let target = home.join(name);
        std::fs::write(&target, "original").unwrap();
        let spec = SpawnSpec::new(
            vec!["/usr/bin/touch".into(), target.as_os_str().into()],
            Some(workspace.clone()),
            None,
            EnvPolicy::Inherited,
        )
        .unwrap();
        let result = ToolResult::new(vec![ToolContentBlock {
            text: format!("touch: {}: Operation not permitted", target.display()),
            provenance: ToolOutputProvenance::Process {
                stream: StreamProvenance::Stderr,
                encoding: ToolOutputEncoding::Utf8,
                truncated: false,
                omitted_bytes: 0,
            },
            full_output: None,
        }]);
        assert_eq!(
            super::analyze(&spec, &result, &policy, &[])
                .unwrap()
                .request,
            Some(SandboxGrant::new(
                CanonPath::new(target),
                SandboxAccess::Write
            ))
        );
    }
}
