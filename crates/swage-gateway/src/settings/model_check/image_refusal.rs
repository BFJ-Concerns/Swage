//! Reading a refusal of a request that carried a picture.
//!
//! A provider refuses a picture for many reasons: it could not read it, it
//! does not take that kind of file, something on the way damaged it. Only a
//! refusal that says the model or endpoint takes no pictures at all tells
//! that a model is blind.
//!
//! A statement missed here leaves the question open: pictures are still sent,
//! and the provider's own refusal is shown. One wrongly taken stops every
//! picture. So the statements are those providers are known to make, and
//! anything else is left unread.

use std::sync::LazyLock;

use regex::{Regex, RegexSet};

/// Pictures as a kind of input, and not one picture.
const PICTURES: &str = "(image (inputs?|content|modality)|image input modality|images|vision)";
/// The statement ends here, or goes on to name the model. `images larger
/// than` is a limit on pictures, not a refusal of them all.
const ENDS: &str = r#"(\s*$|\s*["'`.,;:!?)}\\-]| (for|by|on|with|in) ((this|the|your) (model|endpoint)|models?/))"#;

static TAKES_NONE: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(
        [
            // Anthropic, OpenRouter, LM Studio, xAI, Mistral, Gemini, llama.cpp.
            r"\bdoes not (currently )?support PICTURESENDS",
            r"\bno endpoints found that support PICTURESENDS",
            r"\bPICTURES (is|are) not (currently )?(supported|enabled)ENDS",
            // Bedrock.
            r"\bdoes not support the image content block\b",
            // OpenAI, over each of its APIs.
            r"\bimage_url is only supported by certain models\b",
            r"\binvalid value\W{1,6}input_image\W{1,6}supported values\b",
            // DeepSeek, and others whose messages have only a text part.
            r"\bunknown variant\W{1,6}image_url\W{1,6}expected\W{1,6}text\b",
            r"\bunsupported content type\W{1,6}image_url\b",
            // Groq.
            r"\bcontent must be a string\b",
            // vLLM.
            r"\bat most 0 image",
            r"\bis not a (multi-?modal|vision) model\b",
            // Ollama.
            r"\bmissing data required for image input\b",
            // Said by any that take text and nothing else.
            r"\b(takes|supports|accepts|is) (only text|text[ -]only)\b",
            r"\bonly (takes|supports|accepts) text\b",
        ]
        .map(|statement| {
            statement
                .replace("PICTURES", PICTURES)
                .replace("ENDS", ENDS)
        }),
    )
    .expect("the statements are regular expressions")
});

/// What a complaint of one picture, or of how it was sent, speaks of. A
/// refusal that has any of it may be of that picture alone.
static FAULTS_THIS_ONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(formats?|dimensions?|resolutions?|pixels?|sizes?|mime|media type|file|jpe?g|png|gif|webp",
        r"|too (small|large|big)|corrupt(ed)?|malformed|damaged|truncated|decod\w*|base64",
        r"|download\w*|fetch\w*|policy|safety|flagged",
        r"|(this|your|provided|attached|uploaded) image)\b",
    ))
    .expect("the complaints are a regular expression")
});

/// The picture itself, given back in the refusal.
static GIVEN_BACK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"data:image/[^\s"'\\]*"#).expect("a regular expression"));

/// Whether `refusal` says that the model or its endpoint takes no pictures.
pub(super) fn takes_no_pictures(refusal: &str) -> bool {
    let said = refusal
        .to_lowercase()
        .replace('’', "'")
        .replace("n't ", " not ");
    let said = GIVEN_BACK.replace_all(&said, "");
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    TAKES_NONE.is_match(&said) && !FAULTS_THIS_ONE.is_match(&said)
}

#[cfg(test)]
mod tests {
    use super::takes_no_pictures;

    #[test]
    fn a_refusal_that_says_no_pictures_are_taken_is_told() {
        for incapable in [
            "This model does not support image input",
            "The model gpt-3.5-turbo doesn't support images.",
            "'claude-2.1' does not support image input.",
            "Model doesn’t support vision",
            "Model does not support images. Please use a model that does.",
            "Invalid content type. image_url is only supported by certain models.",
            "Invalid value: 'input_image'. Supported values are: 'input_text'.",
            "Failed to deserialize the JSON body into the target type: messages[0]: unknown variant `image_url`, expected `text` at line 1 column 211",
            r#"{"error":{"message":"Unsupported content type: 'image_url'","code":"invalid_request"}}"#,
            r#"{"error":{"message":"No endpoints found that support image input","code":404}}"#,
            "At most 0 image(s) may be provided in one prompt.",
            "/models/llama is not a multimodal model None",
            "image input is not supported - hint: if this is unexpected, you may need to provide the mmproj",
            "Image input modality is not enabled for models/gemma-3-1b-it",
            "Image input is not enabled for this model",
            "Image inputs are not supported by this model.",
            "This model doesn't support the image content block that you provided. Remove it and try again.",
            "messages[0].content must be a string",
            "this model is missing data required for image input",
            "this model takes text only",
            "This model only supports text input",
        ] {
            assert!(takes_no_pictures(incapable), "{incapable}");
        }
    }

    #[test]
    fn a_refusal_that_says_anything_else_tells_nothing_of_the_model() {
        for other in [
            "Could not process image",
            "Unable to process input image. Please retry or report",
            "You uploaded an unsupported image. Please make sure your image is valid image data",
            r#"{"error":{"code":"image_parse_error"}}"#,
            "cannot identify image file <_io.BytesIO>",
            "Provided image is not valid.",
            "Image could not be processed",
            "Image does not match the provided media type image/png",
            "Bad request",
            "context length exceeded",
            "This model does not support images larger than 2048 pixels",
            "This model does not support images with transparency",
            "This model does not support images and tools together",
            "Model does not support images in this format",
            "Image input is not supported: the PNG is malformed",
            "Images are not supported in this region",
            "Unsupported content type: image/png",
            "This image is not supported",
            "Image URLs are not supported",
            "Images are not supported with an alpha channel",
            "Invalid 'messages[0].content[1].image_url.url'. Expected a base64-encoded data URL",
            "messages[0].content[1].image_url.url must be a string",
        ] {
            assert!(!takes_no_pictures(other), "{other}");
        }
    }
}
