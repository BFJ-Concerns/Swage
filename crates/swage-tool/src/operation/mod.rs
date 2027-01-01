//! Names in rules outlive the tools that first bore them. Keep the smallest
//! independently grantable piece under a stable name, usually the old one.
//! That is what bundles expand to, bounds intersect, and a run holds, asks
//! for, hands on or loses. Only the enclosing tool is registered or called.
//!
//! Each family's TOOLS declares its joined tools. See example.rs for a
//! declaration and Tool::describe_operations. Execution must use the same
//! selector and enforce the classified scope when it opens the target.
//! For StandIn, the handler still refuses the agent's own work and records
//! who acted. Selection alone cannot establish either fact.
//! Reuse a Grant across operations (even across tools) only if every rule
//! reaches them together. Where two routes ask different questions, keep
//! their distinct subjects even if both finish in the same service.
//!
//! The discovery call route unwraps before a record opens. An old tool call
//! is itself the call on the record. Adapt it *inside* dispatch, after hooks,
//! so admission records what actually ran and replay keeps what was raised.

use serde_json::Value;
use swage_core::ToolError;

use crate::{
    session_policy::{CallConcurrency, CallEffect},
    tool::Tool,
};

pub mod agents;
pub mod knowledge;
pub mod surfaces;
pub mod workflows;

#[cfg(test)]
pub(crate) mod example;

fn joins() -> impl Iterator<Item = &'static JoinedTool> {
    const FAMILIES: &[&[JoinedTool]] = &[
        agents::TOOLS,
        knowledge::TOOLS,
        surfaces::TOOLS,
        workflows::TOOLS,
        #[cfg(test)]
        &[example::CUPBOARD],
    ];
    FAMILIES.iter().copied().flatten()
}

/// A rule can name this grant directly or by any of its other names.
/// Include a fresh tool name in aliases only for the work it gives.
/// Aliases are exact selectors, including in bundles. A denial pattern
/// still sees the grant's own name. A retained wire name keeps its
/// previous reach.
#[derive(Debug, PartialEq, Eq)]
pub struct Grant {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// Only the name itself (possibly in a bundle) gives this grant.
    /// Leave aliases empty. Neither a wildcard nor calling the enclosing
    /// tool gives the agent this grant.
    pub named_only: bool,
}

impl Grant {
    pub fn names(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.name).chain(self.aliases.iter().copied())
    }
}

/// Classify from canonical arguments alone. If the target is ambiguous,
/// require enough information to decide its reach before execution.
#[derive(Debug, PartialEq, Eq)]
pub struct Operation {
    /// Identifies the work for projection and execution independently of
    /// the spelling of the old approval action.
    pub id: &'static str,
    pub grant: &'static Grant,
    pub effect: CallEffect,
    /// Overrides the default concurrency implied by `effect` (`Observe` ->
    /// `Concurrent`, everything else -> `Serial`).
    pub concurrency: Option<CallConcurrency>,
    /// The original question's action, or None for a whole grant.
    pub action: Option<&'static str>,
}

impl Operation {
    pub fn concurrency(&self) -> CallConcurrency {
        self.concurrency.clone().unwrap_or_else(|| {
            if self.effect == CallEffect::Observe {
                CallConcurrency::Concurrent
            } else {
                CallConcurrency::Serial
            }
        })
    }
}

struct JoinedTool {
    name: &'static str,
    operations: &'static [&'static Operation],
    select: fn(&Value) -> Option<&'static Operation>,
    /// Recognise only the former call shapes this tool takes over. A
    /// retained name can still call its own tool when no adapter matches.
    adapt: fn(&str, &Value) -> Option<Value>,
}

pub fn operations(name: &str) -> Option<&'static [&'static Operation]> {
    joined(name).map(|join| join.operations)
}

fn joined(name: &str) -> Option<&'static JoinedTool> {
    joins().find(|join| join.name == name)
}

pub(crate) fn grants() -> impl Iterator<Item = &'static Grant> {
    joins().flat_map(|join| join.operations.iter().map(|op| op.grant))
}

pub(crate) fn grant(name: &str) -> Option<&'static Grant> {
    grants().find(|grant| grant.name == name)
}

pub fn named_only(key: &str) -> bool {
    grant(key).is_some_and(|grant| grant.named_only)
}

pub(crate) fn reserved() -> impl Iterator<Item = &'static str> {
    joins()
        .map(|join| join.name)
        .chain(grants().flat_map(Grant::names))
}

/// Use for lists of installed tools when accounting for access. The wire
/// list itself stays intact for registration, display and execution.
pub fn of_tool(name: &str) -> impl Iterator<Item = &str> {
    let join = joined(name);
    join.into_iter()
        .flat_map(|join| join.operations.iter().map(|op| op.grant.name))
        .chain(join.is_none().then_some(name))
}

/// Expand a single rule or requested tool independently of any bundle.
/// Keep unknown names, including tools that may be registered later.
pub fn keys(name: &str) -> Vec<&str> {
    let mut keys = Vec::new();
    for grant in grants() {
        if (grant.name == name || (!grant.named_only && grant.aliases.contains(&name)))
            && !keys.contains(&grant.name)
        {
            keys.push(grant.name);
        }
    }
    if keys.is_empty() {
        keys.push(name);
    }
    keys
}

/// Rule names also serve as selectors for skills and name-filtered hooks.
/// Hooks still receive the call as raised and may change its operation.
pub fn matches(name: &str, key: &str) -> bool {
    name == key || grant(key).is_some_and(|grant| grant.aliases.contains(&name))
}

pub fn select(name: &str, args: &Value) -> Result<Option<&'static Operation>, ToolError> {
    let Some(join) = joined(name) else {
        return Ok(None);
    };
    (join.select)(args)
        .filter(|op| join.operations.contains(op))
        .map(Some)
        .ok_or_else(|| invalid(name))
}

pub fn permission_name<'a>(name: &'a str, args: &Value) -> Result<&'a str, ToolError> {
    Ok(select(name, args)?.map_or(name, |op| op.grant.name))
}

/// A former name may only select its own grant, even where its
/// arguments now identify another operation of the same tool.
pub(crate) fn grant_for_call<'a>(
    raised: &str,
    target: &'a str,
    args: &Value,
) -> Result<&'a str, ToolError> {
    let key = permission_name(target, args)?;
    if raised != target && !matches(raised, key) {
        return Err(invalid(raised));
    }
    Ok(key)
}

/// The grant and effect come from the same operation. Ordinary tools
/// retain their own effect calculation.
pub(crate) fn authority<'a>(
    tool: &'a dyn Tool,
    args: &Value,
) -> Result<(&'a str, CallEffect), ToolError> {
    Ok(match select(tool.name(), args)? {
        Some(op) => (op.grant.name, op.effect),
        None => (tool.name(), tool.effect(args)),
    })
}

/// Whether this call may run alongside neighbouring calls in the same reply.
/// Joined tools use their operation's concurrency (respecting a tool-level
/// `Serial` override on `fixed_concurrency` only when an operation doesn't
/// explicitly declare concurrency); ordinary tools use `Tool::concurrency`.
pub(crate) fn concurrency(tool: &dyn Tool, args: &Value) -> Result<CallConcurrency, ToolError> {
    Ok(match select(tool.name(), args)? {
        Some(op) => op.concurrency(),
        None => tool.concurrency(args),
    })
}

pub fn invalid(name: &str) -> ToolError {
    ToolError::InvalidParameters {
        name: name.to_owned(),
        message: "The arguments do not identify one operation of this tool.".into(),
    }
}

/// One translation at most. Check the result against the former name after
/// normalisation, including when a caller supplies a conflicting selector.
pub(crate) fn adapt(name: &str, args: Value) -> Result<(&str, Value), ToolError> {
    let mut targets = joins()
        .filter(|join| {
            join.operations
                .iter()
                .any(|op| op.grant.names().any(|n| n == name))
        })
        .filter_map(|join| (join.adapt)(name, &args).map(|args| (join.name, args)));
    let Some(target) = targets.next() else {
        return Ok((name, args));
    };
    if targets.next().is_some() {
        return Err(invalid(name));
    }
    Ok(target)
}

pub(crate) fn project(
    tool: &dyn Tool,
    part: Option<&str>,
    visible: impl Fn(&str) -> bool,
) -> Option<(String, Value)> {
    let Some(join) = joined(tool.name()) else {
        return tool
            .describe_with_grants(&[], &visible)
            .or_else(|| Some((tool.description().to_owned(), tool.parameters())));
    };
    let operations: Vec<_> = join
        .operations
        .iter()
        .copied()
        .filter(|op| visible(op.grant.name) && part.is_none_or(|id| op.id == id))
        .collect();
    if operations.is_empty() {
        return None;
    }
    tool.describe_with_grants(&operations, &visible)
}

/// Expanding a grant a second time must never give more work. A shared
/// name must have the same reach whichever tool is registered first.
#[test]
fn a_grant_survives_repeated_narrowing_by_its_own_name() {
    for grant in grants() {
        assert_eq!(keys(grant.name), [grant.name]);
        assert_eq!(self::grant(grant.name), Some(grant));
        assert!(!grant.named_only || grant.aliases.is_empty());
    }
}
