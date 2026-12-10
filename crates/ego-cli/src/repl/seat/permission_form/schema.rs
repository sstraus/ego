use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionFieldKind {
    String,
    Integer,
    Number,
    Boolean,
    StringArray,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PermissionEditField {
    pub(super) name: String,
    kind: PermissionFieldKind,
    nullable: bool,
    required: bool,
    was_present: bool,
    was_null: bool,
    pub(super) raw: String,
}

pub(super) struct PermissionEditForm {
    schema: serde_json::Value,
    pub(super) fields: Vec<PermissionEditField>,
    fallback: serde_json::Map<String, serde_json::Value>,
    fallback_available: bool,
}

impl PermissionEditForm {
    pub(super) fn new(
        schema: serde_json::Value,
        parameters: serde_json::Value,
    ) -> Result<Self, String> {
        let serde_json::Value::Object(parameters) = parameters else {
            return Err("editable tool parameters must be a JSON object".into());
        };
        let properties = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .cloned()
            .unwrap_or_default();
        let required = schema
            .get("required")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect::<std::collections::HashSet<_>>();
        let mut fallback = parameters.clone();
        let mut fields = Vec::new();
        let mut unsupported = false;
        for (name, property) in &properties {
            let Some((kind, nullable)) = permission_field_kind(name, property) else {
                unsupported = true;
                if required.contains(name.as_str()) && !fallback.contains_key(name) {
                    fallback.insert(name.clone(), serde_json::Value::Null);
                }
                continue;
            };
            let current = parameters.get(name);
            let raw = match render_permission_field(kind, current) {
                Some(raw) => raw,
                None => {
                    unsupported = true;
                    continue;
                }
            };
            fallback.remove(name);
            fields.push(PermissionEditField {
                name: name.clone(),
                kind,
                nullable,
                required: required.contains(name.as_str()),
                was_present: current.is_some(),
                was_null: current == Some(&serde_json::Value::Null),
                raw,
            });
        }
        Ok(Self {
            schema,
            fields,
            fallback,
            fallback_available: unsupported || properties.is_empty(),
        })
    }

    pub(super) fn set_field(&mut self, index: usize, raw: String) -> Result<(), String> {
        let field = self
            .fields
            .get_mut(index)
            .ok_or_else(|| "the edited field is no longer available".to_owned())?;
        parse_permission_field(field, &raw)?;
        field.raw = raw;
        Ok(())
    }

    pub(super) fn has_fallback(&self) -> bool {
        self.fallback_available || !self.fallback.is_empty()
    }

    pub(super) fn fallback_json(&self) -> String {
        serde_json::to_string_pretty(&self.fallback).expect("a JSON object always serializes")
    }

    pub(super) fn set_fallback(&mut self, raw: &str) -> Result<(), String> {
        self.fallback = serde_json::from_str(raw)
            .map_err(|error| format!("nested parameters are not a JSON object: {error}"))?;
        Ok(())
    }

    fn value(&self) -> Result<serde_json::Value, String> {
        let mut value = self.fallback.clone();
        for field in &self.fields {
            if let Some(parsed) = parse_permission_field(field, &field.raw)? {
                value.insert(field.name.clone(), parsed);
            } else {
                value.remove(&field.name);
            }
        }
        Ok(serde_json::Value::Object(value))
    }

    pub(super) fn validate(&self) -> Result<serde_json::Value, String> {
        let value = self.value()?;
        let request = QuestionRequest::new(
            "Edit tool parameters",
            QuestionMode::Form {
                schema: self.schema.clone(),
            },
            Vec::new(),
            false,
        );
        let raw = serde_json::to_string(&value).expect("JSON parameters always serialize");
        QuestionAnswer::from_json(&request, &raw)
            .map(|_| value)
            .map_err(|error| error.to_string())
    }
}

fn permission_field_kind(
    name: &str,
    schema: &serde_json::Value,
) -> Option<(PermissionFieldKind, bool)> {
    let mut types = match schema.get("type")? {
        serde_json::Value::String(kind) => vec![kind.as_str()],
        serde_json::Value::Array(kinds) => {
            kinds.iter().filter_map(serde_json::Value::as_str).collect()
        }
        _ => return None,
    };
    let nullable = types.contains(&"null");
    types.retain(|kind| *kind != "null");
    let kind = match types.as_slice() {
        ["string"] => PermissionFieldKind::String,
        ["integer"] => PermissionFieldKind::Integer,
        ["number"] => PermissionFieldKind::Number,
        ["boolean"] => PermissionFieldKind::Boolean,
        ["array"]
            if name == "argv"
                && schema
                    .pointer("/items/type")
                    .and_then(serde_json::Value::as_str)
                    == Some("string") =>
        {
            PermissionFieldKind::StringArray
        }
        _ => return None,
    };
    Some((kind, nullable))
}

fn render_permission_field(
    kind: PermissionFieldKind,
    value: Option<&serde_json::Value>,
) -> Option<String> {
    match value {
        None | Some(serde_json::Value::Null) => Some(String::new()),
        Some(serde_json::Value::String(value)) if kind == PermissionFieldKind::String => {
            Some(value.clone())
        }
        Some(serde_json::Value::Number(value))
            if matches!(
                kind,
                PermissionFieldKind::Integer | PermissionFieldKind::Number
            ) =>
        {
            Some(value.to_string())
        }
        Some(serde_json::Value::Bool(value)) if kind == PermissionFieldKind::Boolean => {
            Some(value.to_string())
        }
        Some(serde_json::Value::Array(values)) if kind == PermissionFieldKind::StringArray => {
            let values = values
                .iter()
                .map(serde_json::Value::as_str)
                .collect::<Option<Vec<_>>>()?;
            Some(shell_words::join(values))
        }
        _ => None,
    }
}

fn parse_permission_field(
    field: &PermissionEditField,
    raw: &str,
) -> Result<Option<serde_json::Value>, String> {
    if raw.is_empty() && !field.required && !field.was_present {
        return Ok(None);
    }
    if raw.is_empty() && field.was_null && field.nullable {
        return Ok(Some(serde_json::Value::Null));
    }
    let value = match field.kind {
        PermissionFieldKind::String => serde_json::Value::String(raw.to_owned()),
        PermissionFieldKind::Integer => serde_json::Value::Number(
            raw.parse::<i64>()
                .map_err(|_| format!("{} must be an integer", field.name))?
                .into(),
        ),
        PermissionFieldKind::Number => {
            let value = raw
                .parse::<f64>()
                .map_err(|_| format!("{} must be a number", field.name))?;
            serde_json::Number::from_f64(value)
                .map(serde_json::Value::Number)
                .ok_or_else(|| format!("{} must be a finite number", field.name))?
        }
        PermissionFieldKind::Boolean => serde_json::Value::Bool(
            raw.parse::<bool>()
                .map_err(|_| format!("{} must be true or false", field.name))?,
        ),
        PermissionFieldKind::StringArray => serde_json::Value::Array(
            shell_words::split(raw)
                .map_err(|error| format!("{} is not a valid argument line: {error}", field.name))?
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        ),
    };
    Ok(Some(value))
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod tests;
