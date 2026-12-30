//! Only the person's message parts count. In particular an echoed sentence
//! in a tool result, an assistant reply or the wrapper's headers cannot
//! settle a queued input. Native adapters strip ids and may join neighbours.

use serde_json::Value;
use swage_core::{ChatMessage, ContentPart};

pub(super) fn carries(request: &Value, input: &ChatMessage, count: usize) -> bool {
    if request["provider"] == "generic" {
        let expected = serde_json::json!(input);
        return request["body"]["messages"]
            .as_array()
            .is_some_and(|messages| messages.contains(&expected));
    }
    count > 0 && occurrences(request, input).is_some_and(|actual| actual >= count)
}

/// Count the same complete input in the preview and in the attempt. If
/// one of several identical copies goes missing we cannot tell which.
pub(super) fn occurrences(request: &Value, input: &ChatMessage) -> Option<usize> {
    let [ContentPart::Text { text: expected }, attachments @ ..] = input.content() else {
        return None;
    };
    let body = &request["body"];
    let protocol = request["protocol"].as_str()?;
    let messages = match protocol {
        "chat_completions" | "messages" => &body["messages"],
        "responses" => &body["input"],
        "generate_content" => &body["contents"],
        _ => return None,
    };
    let mut count = 0;
    for message in messages.as_array()?.iter().filter(|m| m["role"] == "user") {
        let content = if protocol == "generate_content" {
            &message["parts"]
        } else {
            &message["content"]
        };
        if let Some(text) = content.as_str() {
            if attachments.is_empty() {
                count += text_copies(protocol, text, expected);
            }
            continue;
        }
        let Some(parts) = content.as_array() else {
            continue;
        };
        for (i, part) in parts.iter().enumerate() {
            let text = match (protocol, part["type"].as_str()) {
                ("generate_content", None) if part["thought"] != true => part["text"].as_str(),
                ("responses", Some("input_text"))
                | ("messages" | "chat_completions", Some("text")) => part["text"].as_str(),
                _ => None,
            };
            if attachments.is_empty() {
                if let Some(text) = text {
                    count += text_copies(protocol, text, expected);
                }
                continue;
            }
            // An image-only submission may lose its empty leading text part.
            let start = if expected.is_empty() {
                i
            } else if text == Some(expected.as_str()) {
                i + 1
            } else {
                continue;
            };
            if let Some(images) = parts.get(start..start + attachments.len())
                && images
                    .iter()
                    .zip(attachments)
                    .all(|(image, attachment)| {
                        matches!(attachment, ContentPart::ImageUrl { url } if matches_image(protocol, image, url))
                    })
            {
                count += 1;
            }
        }
    }
    Some(count)
}

fn text_copies(protocol: &str, text: &str, expected: &str) -> usize {
    if expected.is_empty() {
        return 0;
    }
    if protocol != "chat_completions" {
        return usize::from(text == expected);
    }
    // Chat Completions folds adjacent text messages into one string.
    text.match_indices(expected)
        .filter(|(start, _)| {
            let end = *start + expected.len();
            (*start == 0 || text[..*start].ends_with("\n\n"))
                && (end == text.len() || text[end..].starts_with("\n\n"))
        })
        .count()
}

fn matches_image(protocol: &str, part: &Value, url: &str) -> bool {
    match protocol {
        "chat_completions" => part["type"] == "image_url" && part["image_url"]["url"] == url,
        "responses" => part["type"] == "input_image" && part["image_url"] == url,
        "messages" if part["type"] == "image" => {
            let source = &part["source"];
            match source["type"].as_str() {
                Some("url") => source["url"] == url,
                Some("base64") => inline(url, &source["media_type"], &source["data"]),
                _ => false,
            }
        }
        "generate_content" => {
            let data = &part["inlineData"];
            part["fileData"]["fileUri"] == url || inline(url, &data["mimeType"], &data["data"])
        }
        _ => false,
    }
}

fn inline(url: &str, mime_type: &Value, data: &Value) -> bool {
    url.strip_prefix("data:")
        .and_then(|url| url.split_once(";base64,"))
        .is_some_and(|(mime, bytes)| mime_type == mime && data == bytes)
}
