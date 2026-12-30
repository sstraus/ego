//! Native shell startup and environment isolation at the production filter boundary.

use std::time::Duration;

use ego_core::credentials::SecretMaterial;
use ego_core::turn::CancelToken;
use ego_tools::exec::{SecretChildRequest, start_protocol_session};

#[test]
fn powershell_protocol_retains_platform_environment_without_unlisted_values() {
    const UNLISTED: &str = "EGO_PROTOCOL_UNLISTED_SECRET";
    if std::env::var_os(UNLISTED).is_none() {
        crate::reexec::run_child(crate::reexec::child_test!(), |command| {
            command.env(UNLISTED, "must-not-reach-filter");
        });
        return;
    }
    let powershell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let script = r#"while ($null -ne ($line = [Console]::ReadLine())) {
        if (($null -eq [Environment]::GetEnvironmentVariable('EGO_PROTOCOL_UNLISTED_SECRET')) -and
            $env:SystemRoot -and $env:TEMP -and $env:USERPROFILE) {
            [Console]::WriteLine('{"isolated":true}')
        } else {
            [Console]::WriteLine('{"isolated":false}')
        }
    }"#;
    let request = SecretChildRequest {
        argv: vec![
            powershell.into_os_string(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script.into(),
        ],
        cwd: None,
        stdin: None,
        cancel: CancelToken::new(),
        run_deadline: None,
        command_timeout: Duration::from_secs(5),
        termination_grace: Duration::from_millis(100),
    };
    let mut child =
        start_protocol_session(request, 64).expect("start configured PowerShell filter");
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let output = child
            .exchange(SecretMaterial::from("{}"))
            .await
            .expect("native exchange");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(output.expose_secret_bytes()).unwrap(),
            serde_json::json!({"isolated": true})
        );
        child.finish().await.expect("finish filter");
    });
}
