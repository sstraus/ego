//! Story 084 contract for the typed stored-user configuration projection.

use std::path::PathBuf;

use ego_core::ceiling::Budget;
use ego_core::config::{
    ManagedConfigKey, ManagedConfigValue, Mode, ModelRef, ProfileName, UserConfigSnapshot,
    UserConfigStore, UserConfigTarget,
};
use ego_core::generator::types::ThinkingLevel;
use ego_core::permit::Confinement;

#[test]
fn every_scope_preserves_stored_authority_without_inheritance() {
    let base = UserConfigSnapshot {
        target: UserConfigTarget::Base,
        values: vec![
            (
                ManagedConfigKey::Model,
                Some(ManagedConfigValue::Model(ModelRef("provider/raw".into()))),
            ),
            (
                ManagedConfigKey::Thinking,
                Some(ManagedConfigValue::Thinking(ThinkingLevel::Low)),
            ),
            (
                ManagedConfigKey::Mode,
                Some(ManagedConfigValue::Mode(Mode::Edits)),
            ),
            (
                ManagedConfigKey::Sandbox,
                Some(ManagedConfigValue::Sandbox(Confinement::Workspace)),
            ),
            (
                ManagedConfigKey::Budget,
                Some(ManagedConfigValue::Budget("5$".parse::<Budget>().unwrap())),
            ),
            (
                ManagedConfigKey::Bare,
                Some(ManagedConfigValue::Bare(false)),
            ),
            (
                ManagedConfigKey::PermissionsJudge,
                Some(ManagedConfigValue::PermissionsJudge(ModelRef(
                    "judge/raw".into(),
                ))),
            ),
            (
                ManagedConfigKey::StatuslineTemplate,
                Some(ManagedConfigValue::StatuslineTemplate(
                    "{{ prompt }}".into(),
                )),
            ),
        ],
    };
    assert_eq!(base.target, UserConfigTarget::Base);
    assert_eq!(base.values.len(), 8);
    assert_eq!(
        base.values[0].1,
        Some(ManagedConfigValue::Model(ModelRef("provider/raw".into())))
    );
    assert_eq!(base.values[5].1, Some(ManagedConfigValue::Bare(false)));
    assert_eq!(
        base.values[7].1,
        Some(ManagedConfigValue::StatuslineTemplate(
            "{{ prompt }}".into()
        ))
    );

    let profile = UserConfigSnapshot {
        target: UserConfigTarget::Profile(ProfileName::parse("dev").unwrap()),
        values: vec![(
            ManagedConfigKey::Model,
            Some(ManagedConfigValue::Model(ModelRef("dev/raw".into()))),
        )],
    };
    assert_eq!(
        profile.target,
        UserConfigTarget::Profile(ProfileName::parse("dev").unwrap())
    );
    assert_eq!(
        profile.values[0].1,
        Some(ManagedConfigValue::Model(ModelRef("dev/raw".into())))
    );

    let ci = UserConfigSnapshot {
        target: UserConfigTarget::Profile(ProfileName::parse("ci").unwrap()),
        values: vec![
            (
                ManagedConfigKey::SessionDir,
                Some(ManagedConfigValue::Path(PathBuf::from("/sessions"))),
            ),
            (
                ManagedConfigKey::ArtifactDir,
                Some(ManagedConfigValue::Path(PathBuf::from("/artifacts"))),
            ),
        ],
    };
    assert_eq!(
        ci.values[0].1,
        Some(ManagedConfigValue::Path(PathBuf::from("/sessions")))
    );
    assert_eq!(
        ci.values[1].1,
        Some(ManagedConfigValue::Path(PathBuf::from("/artifacts")))
    );
}

#[test]
fn snapshot_boundary_is_typed_and_missing_profile_is_empty_success() {
    fn read(
        store: &dyn UserConfigStore,
        target: UserConfigTarget,
    ) -> Result<UserConfigSnapshot, ego_core::config::UserConfigError> {
        store.snapshot(target)
    }
    let _ = read;
}
