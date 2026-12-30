//! One spelling table for typed operator selections and their serialized values.

macro_rules! control_vocabulary {
    (
        $(#[$enum_attr:meta])*
        pub enum $name:ident {
            $( $(#[$variant_attr:meta])* $variant:ident => $spelling:literal $(| $alias:literal)* ),+ $(,)?
            $(; internal $internal:ident => $internal_spelling:literal)?
        }
    ) => {
        $(#[$enum_attr])*
        pub enum $name {
            $(
                $(#[$variant_attr])*
                #[serde(rename = $spelling $(, alias = $alias)*)]
                $variant,
            )+
            $(#[serde(rename = $internal_spelling)] $internal,)?
        }

        impl $name {
            /// Alternate input spellings, in declaration order.
            pub const ALIASES: &'static [&'static str] = &[$($($alias,)*)+];

            /// Canonical names in selection order.
            pub const NAMES: &'static [&'static str] = &[$($spelling),+];

            /// Typed values in selection order.
            pub const ALL: [Self; Self::NAMES.len()] = [$(Self::$variant),+];

            /// The canonical name used for display and serialization.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $spelling,)+
                    $(Self::$internal => $internal_spelling,)?
                }
            }

            /// Parse an input name, including any declared aliases.
            pub fn parse_name(value: &str) -> Option<Self> {
                match value {
                    $($spelling $(| $alias)* => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

pub(crate) use control_vocabulary;
