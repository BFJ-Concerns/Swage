//! Read permissions follow the content selected, including calls made by
//! old names. A query alone always searches evidence, even for a caller
//! allowed only the cards.
use super::{CallEffect, Grant, JoinedTool, Operation};
use serde_json::{Value, json};

const fn read(grant: &'static Grant) -> Operation {
    Operation {
        id: grant.name,
        grant,
        effect: CallEffect::Observe,
        concurrency: None,
        action: None,
    }
}

static EVIDENCE: Operation = read(&Grant {
    name: "knowledge_search",
    aliases: &[],
    named_only: false,
});
static CARDS: Operation = read(&Grant {
    name: "knowledge_orient",
    aliases: &[],
    named_only: false,
});
static DOCUMENTS: Operation = read(&Grant {
    name: "docs_read",
    aliases: &["reference_read"],
    named_only: false,
});
static MATERIALS: Operation = read(&Grant {
    name: "material_read",
    aliases: &["reference_read"],
    named_only: false,
});
static RESULTS: Operation = read(&Grant {
    name: "tool_result_read",
    aliases: &["reference_read"],
    named_only: false,
});

fn search(args: &Value) -> Option<&'static Operation> {
    match args.get("search_in") {
        Some(v) if v == "cards" => Some(&CARDS),
        Some(v) if v == "evidence" => Some(&EVIDENCE),
        Some(_) => None,
        None if args.get("query").is_none() => Some(&CARDS),
        None => Some(&EVIDENCE),
    }
}

fn reference(args: &Value) -> Option<&'static Operation> {
    let Some(value) = args.get("reference") else {
        return Some(&DOCUMENTS);
    };
    let reference = value.as_str()?.trim();
    Some(if reference.starts_with("tool_call:") {
        &RESULTS
    } else if uuid::Uuid::try_parse(reference).is_ok() {
        &MATERIALS
    } else {
        &DOCUMENTS
    })
}

fn old_reader(name: &str, args: &Value) -> Option<Value> {
    let mut fields = args.as_object()?.clone();
    let key = match name {
        "docs_read" => "name",
        "material_read" => "id",
        "tool_result_read" => return Some(args.clone()),
        _ => return None,
    };
    if fields.contains_key("reference") {
        return None;
    }
    if let Some(value) = fields.remove(key) {
        fields.insert("reference".into(), value);
    }
    Some(Value::Object(fields))
}

pub(super) const TOOLS: &[JoinedTool] = &[
    JoinedTool {
        name: "knowledge_search",
        operations: &[&EVIDENCE, &CARDS],
        select: search,
        adapt: |name, args| {
            if name != "knowledge_orient" || !args.is_object() || args.get("search_in").is_some() {
                return None;
            }
            let mut args = args.clone();
            args["search_in"] = json!("cards");
            Some(args)
        },
    },
    JoinedTool {
        name: "reference_read",
        operations: &[&DOCUMENTS, &MATERIALS, &RESULTS],
        select: reference,
        adapt: old_reader,
    },
];
