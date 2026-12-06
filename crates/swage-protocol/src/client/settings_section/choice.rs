//! A settings choice uses the same names in TOML, JSON, storage and controls.
//! Declare a field as `T`, `Option<T>` or `Vec<T>`. The inline control schema
//! carries the choices in `enum` for a scalar and `items.enum` for a list.

macro_rules! settings_choice {
    ($(#[$attr:meta])* pub enum $name:ident {
        $($(#[$variant_attr:meta])* $variant:ident => $wire:literal),+ $(,)?
    }) => {
        #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema, ts_rs::TS)]
        $(#[$attr])*
        pub enum $name {
            $($(#[$variant_attr])* #[serde(rename = $wire)] $variant,)+
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self { $(Self::$variant => $wire,)+ })
            }
        }

        impl std::str::FromStr for $name {
            type Err = String;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($wire => Ok(Self::$variant),)+
                    other => Err(format!("unknown value {other:?}, expected one of {}",
                        [$($wire),+].join(", "))),
                }
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                // Unit variants also admit a tagged object in serde. A setting
                // is a string wherever it occurs, including inside a list.
                let name = <std::borrow::Cow<'de, str> as serde::Deserialize>::deserialize(d)?;
                name.parse().map_err(serde::de::Error::custom)
            }
        }

        impl $crate::client::settings_section::SettingsField for $name {
            const KIND: $crate::client::settings_section::SettingsFieldKind =
                $crate::client::settings_section::SettingsFieldKind::String;
            type Layer = Self;
            fn into_layer(self) -> Self { self }
            fn resolve(layer: Self, _: Self) -> Self { layer }
        }
    };
}

pub(crate) use settings_choice;
