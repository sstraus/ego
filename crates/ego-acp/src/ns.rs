//! The ACP extension namespace ego owns.
//!
//! `_meta` keys are `it.straus.ego/<name>`; custom methods and enum values are
//! `_it.straus.ego/<name>`. See `docs/integrations/acp-deviation-register.md`.

macro_rules! namespace {
    ($prefix:literal; methods { $($method:ident => $name:literal),+ };
     keys { $($key:ident => $field:literal),+ }) => {
        /// The reverse-domain prefix of every ego extension name.
        pub const NS: &str = $prefix;
        $(pub const $method: &str = concat!("_", $prefix, "/", $name);)+
        $(pub const $key: &str = concat!($prefix, "/", $field);)+
    };
}

namespace!("it.straus.ego";
    methods {
        COMPACT => "compact",
        STEER => "steer",
        RETRY => "retry",
        PAUSE => "pause",
        RESUME => "resume",
        PAUSED => "paused",
        CARD => "card"
    };
    keys {
        CARD_REPLAY => "cardReplay"
    }
);

/// The namespaced `_meta` key for `name`.
pub fn key(name: &str) -> String {
    format!("{NS}/{name}")
}

/// A display path to a namespaced `_meta` field.
pub fn field(name: &str) -> String {
    format!("_meta[{}]", key(name))
}

/// The namespaced custom-method or enum value for `name`: `_it.straus.ego/<name>`.
pub fn method(name: &str) -> String {
    format!("_{NS}/{name}")
}

/// A `_meta` map.
pub type Meta = serde_json::Map<String, serde_json::Value>;

/// The value under the namespaced key `name` in `meta`.
pub fn get<'a>(meta: Option<&'a Meta>, name: &str) -> Option<&'a serde_json::Value> {
    meta?.get(&key(name))
}

/// A `_meta` map holding exactly `name` -> `value`.
pub fn one(name: &str, value: serde_json::Value) -> Meta {
    Meta::from_iter([(key(name), value)])
}

/// Set the namespaced key `name` in `meta`.
pub fn set(meta: &mut Meta, name: &str, value: serde_json::Value) {
    meta.insert(key(name), value);
}

/// A JSON object spread into one namespaced `_meta` key per field.
pub fn spread(fields: serde_json::Value) -> Meta {
    let serde_json::Value::Object(fields) = fields else {
        return Meta::new();
    };
    fields
        .into_iter()
        .map(|(name, value)| (key(&name), value))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Catches: a key losing its reverse-DNS prefix (unprefixed keys are reserved by ACP).
    #[test]
    fn names_carry_the_namespace() {
        assert_eq!(key("notice"), "it.straus.ego/notice");
        assert_eq!(method("steer"), "_it.straus.ego/steer");
        let meta = one("force", serde_json::json!(true));
        assert_eq!(get(Some(&meta), "force"), Some(&serde_json::json!(true)));
    }
}
