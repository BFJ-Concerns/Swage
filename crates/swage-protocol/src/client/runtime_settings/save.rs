//! General saves replace only the fields owned by that route: a field the
//! Security settings save stays in the running section as it was. What a
//! save changed is then written to the file from the running settings
//! before and after it (`PartialRuntimeSettings::write_changes`).

use super::SettingsSection;

pub(super) trait GeneralSettingsSave<S: SettingsSection> {
    fn apply(self, running: &mut S);
}

macro_rules! declare_section {
    ($(#[$attr:meta])* section $table:ident $(via $route:ident)?
        as $section:ident / $partial:ident $fields:tt $(problems($value:ident) $rules:block)?) => {
        crate::settings_section! {
            $(#[$attr])*
            section (stringify!($table)) as $section / $partial $fields
            $(problems($value) $rules)?
        }
        declare_section!(@save $section / $partial $($route)?);
    };
    (@save $section:ident / $partial:ident scoped_security) => {};
    (@save $section:ident / $partial:ident) => {
        impl $crate::client::runtime_settings::save::GeneralSettingsSave<$section> for $section {
            fn apply(self, running: &mut $section) { *running = self; }
        }
    };
    ($(#[$attr:meta])* section $table:ident as $section:ident / $partial:ident {
        $($(#[$general_attr:meta])* $field:ident: $ty:ty = $default:expr $(=> $control:tt)?),+ $(,)?
    } $(flatten { $group:ident: $group_ty:ty => $group_update:ty })*
    $(problems($value:ident) $rules:block)? $(scoped_security {
        $($(#[$scoped_attr:meta])* $scoped:ident: $scoped_ty:ty = $scoped_default:expr $(=> $scoped_control:tt)?),+ $(,)?
    })? update $update:ident / $partial_update:ident) => {
        crate::settings_section! {
            $(#[$attr])*
            section (stringify!($table)) as $section / $partial {
                $($(#[$general_attr])* $field: $ty = $default $(=> $control)?,)+
                $($($(#[$scoped_attr])* #[schemars(extend("x-settings-save-route" = "scoped_security"))]
                    $scoped: $scoped_ty = $scoped_default $(=> $scoped_control)?,)+)?
            }
            $(flatten { $group: $group_ty })*
            $(problems($value) $rules)?
        }

        crate::settings_section! {
            #[doc = concat!("Fields of `", stringify!($table), "` accepted by general Settings.")]
            section (stringify!($table)) as $update / $partial_update {
                $($(#[$general_attr])* $field: $ty = $default $(=> $control)?,)+
            }
            $(flatten { $group: $group_update })*
            $(problems($value) $rules)?
        }

        impl $crate::client::runtime_settings::save::GeneralSettingsSave<$section> for $update {
            fn apply(self, running: &mut $section) {
                $(running.$field = self.$field;)+
                $($crate::client::runtime_settings::save::GeneralSettingsSave::<$group_ty>::apply(
                    self.$group, &mut running.$group);)*
            }
        }
    };
}

pub(super) use declare_section;
