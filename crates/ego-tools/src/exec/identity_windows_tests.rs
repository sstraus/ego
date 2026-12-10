//! Native security regressions for the identity consumed by MCP admission.

use super::*;

fn spec(image: &Path, cwd: &Path) -> SpawnSpec {
    SpawnSpec::new(
        vec![image.as_os_str().to_owned()],
        Some(CanonPath::new(cwd)),
        None,
        EnvPolicy::Inherited,
    )
    .unwrap()
}

fn junction(link: &Path, target: &Path) {
    let output = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(output.status.success(), "junction creation: {output:?}");
}

// Catches: Windows identities remaining incomplete; same-byte replacement being
// reusable; an open image permitting writes/deletion; reparse target changes
// being invisible; unsupported native handles receiving fabricated identities.
#[test]
fn native_windows_identity_security_contract() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image.exe");
    fs::write(&image, b"native identity payload").unwrap();
    let captured = capture(&spec(&image, dir.path())).unwrap();
    assert!(captured.identity().unwrap().complete(), "{captured:?}");
    assert!(revalidate(&captured).is_ok());
    assert!(revalidate_fresh_approval(&captured).is_ok());
    let original = hash_file(&image).unwrap();

    let pin = open_image(&image).unwrap();
    assert_eq!(
        fs::write(&image, b"modified").unwrap_err().raw_os_error(),
        Some(32)
    );
    let old = dir.path().join("old.exe");
    assert_eq!(
        fs::rename(&image, &old).unwrap_err().raw_os_error(),
        Some(32)
    );
    drop(pin);
    fs::rename(&image, &old).unwrap();
    fs::write(&image, b"native identity payload").unwrap();
    let replaced = hash_file(&image).unwrap();
    assert_eq!(
        original.content, replaced.content,
        "replacement has identical bytes"
    );
    assert_ne!(
        original.platform, replaced.platform,
        "replacement must change native identity"
    );
    assert!(revalidate(&captured).is_err());
    assert!(revalidate_fresh_approval(&captured).is_err());

    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    fs::write(a.join("image.exe"), b"same target bytes").unwrap();
    fs::write(b.join("image.exe"), b"same target bytes").unwrap();
    let link = dir.path().join("alias");
    junction(&link, &a);
    let named = link.join("image.exe");
    let through_alias = capture(&spec(&named, dir.path())).unwrap();
    let identity = through_alias.identity().unwrap();
    assert!(identity.complete());
    assert_eq!(identity.files[0].named.as_path(), named);
    assert_eq!(
        identity.files[0].resolved.as_path(),
        fs::canonicalize(a.join("image.exe")).unwrap()
    );
    assert!(revalidate(&through_alias).is_ok());

    // Exercise junction refusal through the production open boundary.
    assert!(matches!(windows::open(&link), Err(IdentityFailure::Read)));
    fs::remove_dir(&link).unwrap();
    junction(&link, &b);
    assert!(revalidate(&through_alias).is_err());
    assert!(revalidate_fresh_approval(&through_alias).is_err());
    fs::remove_dir(&link).unwrap();

    // NUL is a real native device, not a mock of an unsupported file system.
    // No disk with unsupported file-ID APIs is available in this test fixture.
    let device = File::open("NUL").unwrap();
    assert_eq!(
        windows::stamp(&device),
        Err(IdentityFailure::UnsupportedPlatform),
    );
}
