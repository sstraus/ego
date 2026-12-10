use super::*;
use serde_json::json;

fn exec_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["argv"],
        "properties": {
            "argv": { "type": "array", "items": { "type": "string" } },
            "cwd": { "type": ["string", "null"] },
            "timeout_ms": { "type": ["integer", "null"], "minimum": 1 },
            "environment": { "type": "object" }
        },
        "additionalProperties": false
    })
}

#[test]
fn exec_arguments_are_structured_and_nested_values_stay_in_prefilled_fallback() {
    let form = PermissionEditForm::new(
        exec_schema(),
        json!({
            "argv": ["wiz-run", "stories-cli.js", "show", "128-3573"],
            "cwd": "/workspace",
            "timeout_ms": 30000,
            "environment": { "LANG": "C" }
        }),
    )
    .unwrap();

    assert_eq!(
        form.fields
            .iter()
            .map(|field| (field.name.as_str(), field.kind, field.raw.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (
                "argv",
                PermissionFieldKind::StringArray,
                "wiz-run stories-cli.js show 128-3573"
            ),
            ("cwd", PermissionFieldKind::String, "/workspace"),
            ("timeout_ms", PermissionFieldKind::Integer, "30000"),
        ]
    );
    assert_eq!(
        serde_json::Value::Object(form.fallback.clone()),
        json!({ "environment": { "LANG": "C" } })
    );
    assert!(form.has_fallback());
    assert_eq!(
        form.validate().unwrap(),
        json!({
            "argv": ["wiz-run", "stories-cli.js", "show", "128-3573"],
            "cwd": "/workspace",
            "timeout_ms": 30000,
            "environment": { "LANG": "C" }
        })
    );
}

#[test]
fn field_edits_parse_without_json_and_schema_errors_remain_typed() {
    let mut form = PermissionEditForm::new(
        exec_schema(),
        json!({ "argv": ["cargo", "test"], "cwd": null, "timeout_ms": null }),
    )
    .unwrap();
    let argv = form
        .fields
        .iter()
        .position(|field| field.name == "argv")
        .unwrap();
    let timeout = form
        .fields
        .iter()
        .position(|field| field.name == "timeout_ms")
        .unwrap();

    form.set_field(argv, "cargo test -p ego-core".into())
        .unwrap();
    assert!(form.set_field(timeout, "soon".into()).is_err());
    form.set_field(timeout, "0".into()).unwrap();
    assert!(form.validate().unwrap_err().contains("form answer"));
    form.set_field(timeout, "1000".into()).unwrap();
    assert_eq!(
        form.validate().unwrap()["argv"],
        json!(["cargo", "test", "-p", "ego-core"])
    );
}
