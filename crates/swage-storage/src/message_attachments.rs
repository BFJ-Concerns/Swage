use serde_json::Value;
use swage_core::secret_masking::{REDACTED_SECRET, mask_record_text};
use swage_protocol::client::turn::MessageAttachment;

/// Mask attachment content while keeping the kind and the attachment list
/// readable by clients and by the next turn.
pub fn mask_message_attachments(attachments: &mut [MessageAttachment], secrets: &[String]) {
    if attachments.is_empty() || secrets.is_empty() {
        return;
    }
    let documents: Vec<Value> = secrets
        .iter()
        .filter(|secret| secret.trim_start().starts_with(['[', '{']))
        .filter_map(|secret| serde_json::from_str(secret).ok())
        .collect();
    let whole_list = !documents.is_empty()
        && documents.contains(&serde_json::to_value(&*attachments).expect("attachments serialise"));
    for attachment in attachments {
        let whole_part = whole_list
            || (!documents.is_empty()
                && documents
                    .contains(&serde_json::to_value(&*attachment).expect("attachment serialises")));
        let MessageAttachment::ImageUrl { url } = attachment;
        if whole_part {
            *url = REDACTED_SECRET.into();
        } else {
            mask_record_text(url, secrets);
        }
    }
}

pub(crate) fn mask_attachment_record(json: &mut String, secrets: &[String]) {
    if secrets.is_empty() {
        return;
    }
    if let Ok(mut attachments) = serde_json::from_str::<Vec<MessageAttachment>>(json) {
        mask_message_attachments(&mut attachments, secrets);
        // Serialise the contract fields so ignored fields cannot carry content.
        *json = serde_json::to_string(&attachments).expect("attachments serialise");
    } else {
        mask_record_text(json, secrets);
    }
}
