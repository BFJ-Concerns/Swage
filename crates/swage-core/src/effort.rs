//! Effort resolution: one provider-neutral intent becomes the control a
//! particular model actually accepts, with the outcome recorded.
//!
//! The user chooses an [`Effort`]; the model declares an
//! [`EffortCapability`]; [`resolve_effort`] is the only place the two meet.
//! Every provider adapter consumes the resolved control, never the intent,
//! so a clamp or a substitution happens once and is written into the audit
//! trail rather than re-derived — and possibly differently — per adapter.

pub use swage_protocol::client::settings::{Effort, EffortCapability};
pub use swage_protocol::provider::{EffortControl, ResolvedEffort};

fn honoured(requested: Effort, control: EffortControl) -> ResolvedEffort {
    ResolvedEffort {
        requested,
        control,
        clamped_to: None,
        note: None,
        parameters: None,
    }
}

fn substituted(
    requested: Effort,
    control: EffortControl,
    clamped_to: Effort,
    note: String,
) -> ResolvedEffort {
    ResolvedEffort {
        requested,
        control,
        clamped_to: Some(clamped_to),
        note: Some(note),
        parameters: None,
    }
}

/// The level a turn is shown as served at when it asks a model with
/// `capability` for `requested`: the level itself where the model takes it,
/// the level it is clamped to where the model lacks it, none where no
/// request carries an effort, and for a reasoning switch the level asked,
/// which reads as on unless it is `off`.
pub fn served_effort_level(requested: Effort, capability: &EffortCapability) -> Option<Effort> {
    let resolved = resolve_effort(requested, capability);
    match resolved.control {
        EffortControl::Omitted => None,
        EffortControl::Enabled => Some(resolved.requested),
        _ => resolved.served_level(),
    }
}

/// Resolve an intent against a model's declared capability.
///
/// - A level the model expresses natively is sent as that level.
/// - A level it lacks clamps to the nearest level it supports, downward
///   where one exists below the request and to the lowest level otherwise;
///   the clamp is recorded.
/// - `off` sends the model's own disable where it has one, and otherwise
///   clamps to the lowest supported level with "off unsupported" recorded.
/// - A budget-only model receives its native budget, spread monotonically
///   across its declared range so a higher intent never resolves to a
///   smaller budget.
/// - A model whose control is only a switch is switched off for `off` and
///   on for every other level, which it reasons at its own depth; the note
///   says the level itself was not sent.
/// - A model declaring no control has the control omitted.
pub fn resolve_effort(requested: Effort, capability: &EffortCapability) -> ResolvedEffort {
    match capability {
        EffortCapability::OffOnly if requested == Effort::Off => {
            honoured(requested, EffortControl::Disabled)
        }
        EffortCapability::OffOnly => ResolvedEffort {
            note: Some(format!("model accepts only off; {requested} omitted")),
            ..honoured(requested, EffortControl::Omitted)
        },
        EffortCapability::None => ResolvedEffort {
            requested,
            control: EffortControl::Omitted,
            clamped_to: None,
            note: Some("model declares no effort control; omitted".into()),
            parameters: None,
        },
        EffortCapability::Switch => {
            if requested == Effort::Off {
                honoured(requested, EffortControl::Disabled)
            } else {
                ResolvedEffort {
                    note: Some(format!(
                        "model takes no level; reasoning switched on for {requested}"
                    )),
                    ..honoured(requested, EffortControl::Enabled)
                }
            }
        }
        EffortCapability::Levels {
            levels,
            can_disable,
        } => {
            let mut supported: Vec<Effort> = levels
                .iter()
                .copied()
                .filter(|level| *level != Effort::Off)
                .collect();
            supported.sort();
            supported.dedup();
            let lowest = supported
                .first()
                .copied()
                .expect("a validated Levels capability declares at least one level");
            if requested == Effort::Off {
                return if *can_disable {
                    honoured(requested, EffortControl::Disabled)
                } else {
                    substituted(
                        requested,
                        EffortControl::Level { level: lowest },
                        lowest,
                        format!("off unsupported; clamped to {lowest}"),
                    )
                };
            }
            if supported.contains(&requested) {
                return honoured(requested, EffortControl::Level { level: requested });
            }
            let nearest = supported
                .iter()
                .rev()
                .find(|level| **level < requested)
                .copied()
                .unwrap_or(lowest);
            substituted(
                requested,
                EffortControl::Level { level: nearest },
                nearest,
                format!("{requested} unsupported; clamped to {nearest}"),
            )
        }
        EffortCapability::Budget {
            min_tokens,
            max_tokens,
            can_disable,
        } => {
            if requested == Effort::Off {
                return if *can_disable {
                    honoured(requested, EffortControl::Disabled)
                } else {
                    substituted(
                        requested,
                        EffortControl::Budget {
                            tokens: *min_tokens,
                        },
                        Effort::Minimal,
                        format!("off unsupported; budget {min_tokens} tokens (minimal)"),
                    )
                };
            }
            // Six non-off levels spread across the range; the last always
            // lands on max_tokens and the first on min_tokens.
            let step = (requested as u32).saturating_sub(1);
            let span = u64::from(max_tokens.saturating_sub(*min_tokens));
            let tokens = min_tokens + u32::try_from(span * u64::from(step) / 5).unwrap_or(u32::MAX);
            honoured(requested, EffortControl::Budget { tokens })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(levels: &[Effort], can_disable: bool) -> EffortCapability {
        EffortCapability::Levels {
            levels: levels.to_vec(),
            can_disable,
        }
    }

    #[test]
    fn a_switch_turns_reasoning_off_for_off_and_on_for_every_other_level() {
        let off = resolve_effort(Effort::Off, &EffortCapability::Switch);
        assert_eq!(off.control, EffortControl::Disabled);
        assert_eq!(off.clamped_to, None);
        assert_eq!(off.note, None);
        for level in [Effort::Minimal, Effort::Medium, Effort::Max] {
            let on = resolve_effort(level, &EffortCapability::Switch);
            assert_eq!(on.control, EffortControl::Enabled);
            assert_eq!(on.clamped_to, None);
            assert!(on.note.unwrap().contains("reasoning switched on"));
        }
        assert_eq!(
            EffortCapability::Switch.levels_served_as_asked(),
            vec![Effort::Off]
        );
    }

    #[test]
    fn a_native_level_is_sent_as_itself() {
        let resolved = resolve_effort(
            Effort::High,
            &levels(&[Effort::Low, Effort::Medium, Effort::High], true),
        );
        assert_eq!(
            resolved.control,
            EffortControl::Level {
                level: Effort::High
            }
        );
        assert_eq!(resolved.clamped_to, None);
        assert_eq!(resolved.note, None);
    }

    #[test]
    fn an_unsupported_level_clamps_down_and_is_recorded() {
        let resolved = resolve_effort(
            Effort::Max,
            &levels(
                &[Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh],
                true,
            ),
        );
        assert_eq!(
            resolved.control,
            EffortControl::Level {
                level: Effort::Xhigh
            }
        );
        assert_eq!(resolved.clamped_to, Some(Effort::Xhigh));
        assert_eq!(
            resolved.note.as_deref(),
            Some("max unsupported; clamped to xhigh")
        );
    }

    #[test]
    fn a_level_below_the_lowest_supported_clamps_to_that_level_even_with_off() {
        let resolved = resolve_effort(Effort::Low, &levels(&[Effort::Medium, Effort::High], true));
        assert_eq!(
            resolved.control,
            EffortControl::Level {
                level: Effort::Medium
            }
        );
        assert_eq!(resolved.clamped_to, Some(Effort::Medium));
    }

    #[test]
    fn off_disables_where_possible_and_clamps_honestly_otherwise() {
        let disabled = resolve_effort(Effort::Off, &levels(&[Effort::Low, Effort::High], true));
        assert_eq!(disabled.control, EffortControl::Disabled);
        assert_eq!(disabled.note, None);

        let clamped = resolve_effort(Effort::Off, &levels(&[Effort::Low, Effort::High], false));
        assert_eq!(clamped.control, EffortControl::Level { level: Effort::Low });
        assert_eq!(
            clamped.note.as_deref(),
            Some("off unsupported; clamped to low")
        );
    }

    #[test]
    fn a_budget_model_receives_a_monotone_budget_across_its_range() {
        let capability = EffortCapability::Budget {
            min_tokens: 1000,
            max_tokens: 6000,
            can_disable: false,
        };
        let budgets: Vec<u32> = Effort::ALL
            .iter()
            .map(|level| match resolve_effort(*level, &capability).control {
                EffortControl::Budget { tokens } => tokens,
                other => panic!("budget model resolved to {other:?}"),
            })
            .collect();
        assert_eq!(budgets, [1000, 1000, 2000, 3000, 4000, 5000, 6000]);
        assert!(
            budgets.windows(2).all(|pair| pair[0] <= pair[1]),
            "a higher intent never resolves to a smaller budget"
        );
        let off = resolve_effort(Effort::Off, &capability);
        assert_eq!(off.clamped_to, Some(Effort::Minimal));
        assert!(off.note.as_deref().unwrap().starts_with("off unsupported"));
    }

    #[test]
    fn a_model_without_a_control_omits_it_and_says_so() {
        let resolved = resolve_effort(Effort::High, &EffortCapability::None);
        assert_eq!(resolved.control, EffortControl::Omitted);
        assert!(
            resolved
                .note
                .as_deref()
                .unwrap()
                .contains("no effort control")
        );
    }

    #[test]
    fn resolution_is_monotone_over_named_levels() {
        let capability = levels(&[Effort::Low, Effort::High, Effort::Max], true);
        let sent: Vec<Option<Effort>> = Effort::ALL
            .iter()
            .map(|level| match resolve_effort(*level, &capability).control {
                EffortControl::Level { level } => Some(level),
                EffortControl::Disabled => None,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            sent,
            [
                None,
                Some(Effort::Low),
                Some(Effort::Low),
                Some(Effort::Low),
                Some(Effort::High),
                Some(Effort::High),
                Some(Effort::Max)
            ]
        );
    }
}
