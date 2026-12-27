//! How a field participates in the Global, Topic, Agent configuration cascade.

use super::{SettingsFieldKind, SettingsProblem};
use std::collections::{BTreeMap, HashMap};

/// A present field in a file can itself be sparse, as with a nested table.
/// `merge` combines two file layers before defaults are applied.
pub trait SettingsField: Sized + Clone + PartialEq {
    const KIND: SettingsFieldKind;
    type Layer;

    fn into_layer(self) -> Self::Layer;
    fn merge(_base: Self::Layer, child: Self::Layer) -> Self::Layer {
        child
    }
    fn resolve(layer: Self::Layer, base: Self) -> Self;

    /// Write into `file`, the layer one file holds of this field, the
    /// change of the field from `before` to `after`, which differ. A value
    /// is written whole. A type whose file layer can be sparse writes only
    /// what changed, so that whatever else the file says there, loaded or
    /// not yet, stays as it is.
    /// An absent collection stands for its declared default at next start.
    fn write_change(
        file: &mut Option<Self::Layer>,
        _before: &Self,
        after: &Self,
        _field: &str,
        _default: impl FnOnce() -> Self,
    ) {
        *file = Some(after.clone().into_layer());
    }

    fn child_problems(&self) -> Vec<SettingsProblem> {
        Vec::new()
    }
}

pub fn overlay_field<T: SettingsField>(
    base: Option<T::Layer>,
    child: Option<T::Layer>,
) -> Option<T::Layer> {
    match (base, child) {
        (Some(base), Some(child)) => Some(T::merge(base, child)),
        (base, child) => child.or(base),
    }
}

/// Omission inherits. In a format that admits null, a present null reaches
/// the field type, so a nullable field can clear its inherited value.
pub fn present_field<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A range or choice constrains the supplied value of a nullable scalar.
pub trait SettingsScalar {
    type Value;
    const NULLABLE: bool = false;
    fn present(&self) -> Option<&Self::Value>;
}

/// JSON Schema's enum constrains null as well as strings.
pub fn choice_values<T: SettingsScalar>(choices: &[&'static str]) -> Vec<Option<&'static str>> {
    let mut values: Vec<_> = choices.iter().copied().map(Some).collect();
    if T::NULLABLE {
        values.push(None);
    }
    values
}

macro_rules! scalar_fields {
    ($($ty:ty => $kind:ident),+ $(,)?) => {$(
        impl SettingsField for $ty {
            const KIND: SettingsFieldKind = SettingsFieldKind::$kind;
            type Layer = Self;
            fn into_layer(self) -> Self { self }
            fn resolve(layer: Self, _: Self) -> Self { layer }
        }

        impl SettingsScalar for $ty {
            type Value = Self;
            fn present(&self) -> Option<&Self> { Some(self) }
        }
    )+};
}

scalar_fields! {
    u16 => Integer, u32 => Integer, u64 => Integer, usize => Integer,
    i32 => Integer, i64 => Integer, f64 => Float, bool => Boolean, String => String,
}

impl<T: SettingsScalar> SettingsScalar for Option<T> {
    type Value = T::Value;
    const NULLABLE: bool = true;
    fn present(&self) -> Option<&Self::Value> {
        self.as_ref().and_then(T::present)
    }
}

impl<T: SettingsField + Default> SettingsField for Option<T> {
    const KIND: SettingsFieldKind = T::KIND;
    type Layer = Option<T::Layer>;

    fn into_layer(self) -> Self::Layer {
        self.map(T::into_layer)
    }
    fn merge(base: Self::Layer, child: Self::Layer) -> Self::Layer {
        // An explicitly cleared value masks the parent. Two present tables overlay.
        child.map(|child| match base {
            Some(base) => T::merge(base, child),
            None => child,
        })
    }
    fn resolve(layer: Self::Layer, base: Self) -> Self {
        layer.map(|layer| T::resolve(layer, base.unwrap_or_default()))
    }
    fn write_change(
        file: &mut Option<Self::Layer>,
        before: &Self,
        after: &Self,
        field: &str,
        default: impl FnOnce() -> Self,
    ) {
        *file = Some(match (before, after) {
            // Set before and after: the change is one within the value.
            (Some(before), Some(after)) => {
                let mut held = file.take().flatten();
                T::write_change(&mut held, before, after, field, || {
                    default().unwrap_or_default()
                });
                held
            }
            _ => after.clone().map(T::into_layer),
        });
    }
    fn child_problems(&self) -> Vec<SettingsProblem> {
        self.as_ref().map(T::child_problems).unwrap_or_default()
    }
}

impl<T: Clone + PartialEq> SettingsField for Vec<T> {
    const KIND: SettingsFieldKind = SettingsFieldKind::Array;
    type Layer = Self;
    fn into_layer(self) -> Self {
        self
    }
    fn resolve(layer: Self, _: Self) -> Self {
        layer
    }
    fn write_change(
        file: &mut Option<Self>,
        before: &Self,
        after: &Self,
        field: &str,
        default: impl FnOnce() -> Self,
    ) {
        *file = Some(if crate::client::settings_change::edits_members(field) {
            let held = file.take().unwrap_or_else(default);
            crate::client::settings_change::edited_choices(before, after, &held)
        } else {
            after.clone()
        });
    }
}

// Each named entry replaces the entry with that name as a unit. An omitted
// name survives. The value type supplies additionalProperties in JSON Schema.
macro_rules! named_fields {
    ($map:ident) => {
        impl<T: SettingsField + Default> SettingsField for $map<String, T> {
            const KIND: SettingsFieldKind = SettingsFieldKind::Table;
            type Layer = $map<String, T::Layer>;
            fn into_layer(self) -> Self::Layer {
                self.into_iter()
                    .map(|(name, value)| (name, value.into_layer()))
                    .collect()
            }
            fn merge(mut base: Self::Layer, child: Self::Layer) -> Self::Layer {
                base.extend(child);
                base
            }
            fn resolve(layer: Self::Layer, mut defaults: Self) -> Self {
                layer
                    .into_iter()
                    .map(|(name, value)| {
                        let base = defaults.remove(&name).unwrap_or_default();
                        (name, T::resolve(value, base))
                    })
                    .collect()
            }
            fn write_change(
                file: &mut Option<Self::Layer>,
                before: &Self,
                after: &Self,
                field: &str,
                default: impl FnOnce() -> Self,
            ) {
                let entries = file.get_or_insert_with(|| default().into_layer());
                entries.retain(|name, _| after.contains_key(name) || !before.contains_key(name));
                for (name, value) in after {
                    if before.get(name) != Some(value) {
                        let mut held = entries.remove(name);
                        T::write_change(
                            &mut held,
                            before.get(name).unwrap_or(&T::default()),
                            value,
                            field,
                            T::default,
                        );
                        if let Some(updated) = held {
                            entries.insert(name.clone(), updated);
                        }
                    }
                }
            }
            fn child_problems(&self) -> Vec<SettingsProblem> {
                self.iter()
                    .flat_map(|(name, value)| {
                        value.child_problems().into_iter().map(|p| p.under(name))
                    })
                    .collect()
            }
        }
    };
}
named_fields!(BTreeMap);
named_fields!(HashMap);
