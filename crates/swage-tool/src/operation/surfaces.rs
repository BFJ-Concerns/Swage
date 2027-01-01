//! A surface in the calling session and one in any session can be the
//! same page. The arguments must still say which grant the call uses,
//! before a page, module, note or library entry is looked up.

use serde_json::{Value, json};

use super::{Grant, JoinedTool, Operation};
use crate::session_policy::CallEffect::{self, Act, Observe};

pub const READ: &str = "surface_read";
pub const WRITE: &str = "surface_write";
pub const LIBRARY: &str = "surface_library";
pub const ANY: &str = "surface";

const fn grant(name: &'static str) -> Grant {
    Grant {
        name,
        aliases: &[],
        named_only: false,
    }
}

const fn own(grant: &'static Grant, id: &'static str, effect: CallEffect) -> Operation {
    Operation {
        id,
        grant,
        effect,
        concurrency: None,
        action: None,
    }
}

const WIDE: Grant = grant(ANY);

const fn wide(id: &'static str, route: &'static str, effect: CallEffect) -> Operation {
    Operation {
        id,
        grant: &WIDE,
        effect,
        concurrency: None,
        action: Some(route),
    }
}

// Both grants use the same actions. Only the wider one is reviewed by
// route. Old calls asking what a route takes never change anything.
macro_rules! actions {
    ($grant:ident; $($local:literal => $route:literal, $effect:ident;)* wide: $($extra:literal => $other:literal, $other_effect:ident;)*) => {
        &[
            $(&own(&grant($grant), $local, $effect),
              &wide($local, $route, $effect),
              &wide("explain", $route, Observe),)*
            $(&wide($extra, $other, $other_effect),
              &wide("explain", $other, Observe),)*
        ]
    };
}

const READS: &[&Operation] = actions!(READ;
    "list" => "list_surfaces", Observe;
    "open" => "get_surface", Observe;
    wide:
);
const WRITES: &[&Operation] = actions!(WRITE;
    "create" => "create_surface", Act;
    "rename" => "rename_surface", Act;
    "append" => "write_surface_module", Act;
    "edit" => "write_surface_module", Act;
    "rewrite" => "write_surface_module", Act;
    "move" => "move_surface_module", Act;
    "remove" => "delete_surface_module", Act;
    "add_note" => "create_surface_annotation", Act;
    "resolve_note" => "resolve_surface_annotation", Act;
    "save_to_library" => "save_surface_to_library", Act;
    wide:
    "restore" => "restore_surface_module", Act;
    "edit_note" => "update_surface_annotation", Act;
    "remove_note" => "delete_surface_annotation", Act;
    "restore_note" => "restore_surface_annotation", Act;
);
const LIBRARY_ACTIONS: &[&Operation] = actions!(LIBRARY;
    "list" => "list_library", Observe;
    "add" => "create_surface", Act;
    wide:
    "open" => "get_library_entry", Observe;
    "update" => "update_library_entry", Act;
    "remove" => "delete_library_entry", Act;
);

pub(super) const TOOLS: &[JoinedTool] = &[
    JoinedTool {
        name: READ,
        operations: READS,
        select: |args| select(READ, READS, args),
        adapt: |name, args| legacy(name, READS, args),
    },
    JoinedTool {
        name: WRITE,
        operations: WRITES,
        select: |args| select(WRITE, WRITES, args),
        adapt: |name, args| {
            legacy(name, WRITES, args)
                .or_else(|| (name == WRITE).then(|| old_write(args)).flatten())
        },
    },
    JoinedTool {
        name: LIBRARY,
        operations: LIBRARY_ACTIONS,
        select: |args| select(LIBRARY, LIBRARY_ACTIONS, args),
        adapt: |name, args| {
            legacy(name, LIBRARY_ACTIONS, args)
                .or_else(|| (name == LIBRARY).then(|| old_library(args)).flatten())
        },
    },
];

fn legacy(name: &str, ops: &[&Operation], args: &Value) -> Option<Value> {
    if name != ANY {
        return None;
    }
    let route = args["operation"].as_str()?;
    // A create seeded from the library belongs to add, a blank one to create.
    let seeded = !args["body"]["library_entry_id"].is_null();
    ops.iter()
        .any(|op| {
            op.action == Some(route)
                && (route != "create_surface" || op.id == if seeded { "add" } else { "create" })
        })
        .then(|| args.clone())
}

fn select(name: &str, ops: &'static [&Operation], args: &Value) -> Option<&'static Operation> {
    if let Some(route) = args.get("operation") {
        let route = route.as_str()?;
        return ops.iter().copied().find(|op| {
            op.action == Some(route) && (op.id == "explain") == (args["explain"] == true)
        });
    }
    let action = if name == READ {
        if args.get("surface_id").is_some() || args.get("surface_name").is_some() {
            "open"
        } else {
            "list"
        }
    } else {
        args["action"].as_str()?
    };
    let wide = args.get("session_id").is_some() || args["resolved_notes"] == true;
    ops.iter()
        .copied()
        .find(|op| op.id != "explain" && op.id == action && (!wide || op.grant.name == ANY))
}

/// A caller with only the wider grant still opens its own pages by
/// default. Make that session explicit once so later checks, including
/// those after a pause, use the same grant and approval action.
pub(crate) fn bind_session(
    name: &str,
    args: &mut Value,
    session: &str,
    held: impl Fn(&str) -> bool,
) {
    if matches!(name, READ | WRITE | LIBRARY)
        && !held(name)
        && held(ANY)
        && super::permission_name(name, args).is_ok_and(|key| key == name)
        && let Some(fields) = args.as_object_mut()
    {
        fields.insert("session_id".into(), json!(session));
    }
}

pub fn old_library(args: &Value) -> Option<Value> {
    let fields = args.as_object()?;
    if fields
        .keys()
        .any(|key| !matches!(key.as_str(), "tag" | "add" | "title"))
    {
        return None;
    }
    if fields.values().any(|v| !v.is_string()) {
        return None;
    }
    // The old catalogue accepted a filter alongside an add, and a title
    // alongside a list. Neither was used in that combination.
    let mut fields = fields.clone();
    let action = if let Some(entry) = fields.remove("add") {
        fields.remove("tag");
        fields.insert("entry_id".into(), entry);
        "add"
    } else {
        fields.remove("title");
        "list"
    };
    fields.insert("action".into(), json!(action));
    Some(Value::Object(fields))
}

pub fn old_write(args: &Value) -> Option<Value> {
    const SELECTORS: &[&str] = &[
        "title",
        "rename",
        "source",
        "replace",
        "move_to",
        "remove",
        "annotation",
        "resolve_annotation",
        "save_as",
    ];
    let fields = args.as_object()?;
    if fields.keys().any(|key| {
        !SELECTORS.contains(&key.as_str())
            && !matches!(
                key.as_str(),
                "surface_id"
                    | "surface_name"
                    | "module_id"
                    | "kind"
                    | "expected_revision"
                    | "tags"
                    | "description"
            )
    }) {
        return None;
    }
    // Older providers fill in every unused field. An empty source is
    // itself a write, unless a different operation was supplied.
    let mut fields = fields.clone();
    fields.retain(|key, value| match value {
        Value::Null => false,
        Value::String(text) => key == "source" || !text.is_empty(),
        Value::Array(items) if key == "tags" => !items.is_empty(),
        Value::Object(edit) if key == "replace" => !edit
            .iter()
            .all(|(k, v)| matches!(k.as_str(), "old" | "new") && (v.is_null() || v == "")),
        Value::Bool(false) if key == "remove" => false,
        _ => true,
    });
    if fields.get("source").is_some_and(|v| v == "")
        && SELECTORS
            .iter()
            .any(|&key| key != "source" && fields.contains_key(key))
    {
        fields.remove("source");
    }
    let mut selected = SELECTORS
        .iter()
        .copied()
        .filter(|&key| fields.contains_key(key));
    let key = selected.next()?;
    if selected.next().is_some() {
        return None;
    }
    let value = fields.remove(key)?;
    let (action, renamed) = match key {
        // Without an explicit action a title and an existing target
        // disagree about whether this is a new page.
        "title"
            if ["module_id", "surface_id", "surface_name"]
                .iter()
                .any(|key| fields.contains_key(*key)) =>
        {
            return None;
        }
        "title" => ("create", "title"),
        "rename" => ("rename", "title"),
        "source" => {
            let rewrite = fields.contains_key("module_id");
            if let Some(kind) = fields.remove("kind")
                && !(kind == "document" || (rewrite && kind.is_string()))
            {
                return None;
            }
            if !rewrite && fields.get("expected_revision").is_some_and(Value::is_i64) {
                fields.remove("expected_revision");
            }
            (if rewrite { "rewrite" } else { "append" }, "source")
        }
        "move_to" => ("move", "position"),
        "remove" if value == true => ("remove", ""),
        "annotation" => ("add_note", "note"),
        "resolve_annotation" => ("resolve_note", "note_id"),
        "save_as" => ("save_to_library", "name"),
        "replace" if value.as_object()?.len() == 2 => {
            fields.insert("old_text".into(), value.get("old")?.clone());
            fields.insert("new_text".into(), value.get("new")?.clone());
            ("edit", "")
        }
        _ => return None,
    };
    if !renamed.is_empty() {
        fields.insert(renamed.into(), value);
    }
    fields.insert("action".into(), json!(action));
    Some(Value::Object(fields))
}
