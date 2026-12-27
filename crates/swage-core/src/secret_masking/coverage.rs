use super::*;

fn check_splits(input: &str, values: &[String], expected: &str) {
    check_streams(input, values, |shown| shown == expected);
}

/// The safety property shared by all record fixtures, independently of
/// whether a preview preserves exactly the same JSON layout as a file.
pub(super) fn check_boundaries(input: &str, values: &[String]) {
    check_streams(input, values, |_| true);
}

#[test]
fn encoded_endings_that_start_another_match() {
    for (value, input) in [
        ("Fpass/", "Fpass%5C%2F done"),
        ("blue/sky+", "blue%5C/sky%2b done"),
        ("9 blue café", r#"result="9\\ blue\\ caf\u00e9""#),
        ("9 blue café", r#"{"output":"9\\ blue\\ caf\u00e9"}"#),
    ] {
        check_boundaries(input, &[value.into()]);
    }
}

#[test]
fn a_shorter_match_does_not_destroy_a_longer_one() {
    let values = [
        r#"outer{"a":1}tail"#.into(),
        r#"{"a":1}"#.into(),
        "outer".into(),
    ];
    let input = r#"begin outer{"a":1}tail done"#;
    let expected = "begin [REDACTED_SECRET] done";
    let mut text = input.to_owned();
    mask_record_text(&mut text, &values);
    assert_eq!(text, expected);
    check_splits(input, &values, expected);
}

#[test]
fn form_decoding_can_precede_another_percent_pass() {
    check_encoded("two words+more!", "two+words%2Bmore%2521");
}

#[test]
fn decoding_continues_after_a_json_string() {
    let input = "%22pass%5Cu00252Fword%22";
    let values = ["pass/word".into()];
    let mut record = input.to_owned();
    assert!(mask_record_text(&mut record, &values));
    assert_eq!(record, REDACTED_SECRET);
    // Encoded delimiters are public in a live fragment. A follower
    // still withholds the complete field.
    check_delivery(input, &values, |records, shown| {
        shown
            == if records {
                REDACTED_SECRET
            } else {
                "%22[REDACTED_SECRET]%22"
            }
    });
}

#[test]
fn a_document_with_encoded_fields_is_still_a_document_secret() {
    let value = r#"{"name":"two words"}"#;
    let input = r#"{"name":"two%20words"}"#;
    let values = [value.to_owned()];
    let mut record = serde_json::json!({"nested":{"name":"two%20words"},"visible":7});
    check_boundaries(&record.to_string(), &values);
    assert!(mask_json_strings(&mut record, &values));
    assert_eq!(
        record,
        serde_json::json!({"nested":REDACTED_SECRET,"visible":7})
    );
    check_boundaries(input, &values);
    let mut text = input.to_owned();
    assert!(mask_record_text(&mut text, &values));
    assert_eq!(text, serde_json::json!(REDACTED_SECRET).to_string());
}

#[test]
fn encoded_json_is_recognised_in_streams() {
    check_encoded(
        r#"{"name":"two words"}"#,
        "%7B%22name%22%3A%22two%20words%22%7D",
    );
}

#[test]
fn escaped_reformatted_documents_in_prose_are_recognised() {
    let values = [r#"{"name":"two words"}"#.to_owned()];
    let input = r#"before { \"name\": \"two words\" } after"#;
    let mut text = input.to_owned();
    assert!(mask_record_text(&mut text, &values));
    assert_eq!(text, "before [REDACTED_SECRET] after");
    check_splits(input, &values, &text);
}

fn check_encoded(value: &str, input: &str) {
    let values = [value.to_owned()];
    let mut text = input.to_owned();
    assert!(mask_record_text(&mut text, &values), "{input}");
    assert_eq!(text, REDACTED_SECRET);
    check_splits(input, &values, REDACTED_SECRET);
}

#[test]
fn the_same_record_is_safe_one_character_at_a_time() {
    for (value, input) in [
        ("two words+more!", "two+words%2Bmore%2521"),
        ("pass/word", r#"%22pass%5Cu00252Fword%22"#),
        (
            r#"{"name":"two words"}"#,
            "%7B%22name%22%3A%22two%20words%22%7D",
        ),
        (
            r#"{"name":"two words"}"#,
            r#"before { \"name\": \"two words\" } after"#,
        ),
        ("password", r#"note={"k":"%255Cu0070assword"}"#),
    ] {
        let values = [value.to_owned()];
        check_streams(input, &values, |shown| shown.contains(REDACTED_SECRET));
    }
}

#[test]
fn repeated_documents_keep_each_public_gap() {
    check_boundaries("result [1,2] result [1,2] ", &["[1,2]".into()]);
    let mut input = "result [1,2] ".repeat(20_000);
    assert!(mask_record_text(&mut input, &["[1,2]".into()]));
    assert_eq!(input, "result [REDACTED_SECRET] ".repeat(20_000));
}

#[test]
fn a_prefix_before_a_document_does_not_hide_its_structure() {
    let values = ["sample".into(), "73918264".into()];
    check_boundaries("s[73918264]", &values);
    for parts in [["s", "[7391", "8264]"], ["s", "", "[73918264]"]] {
        let mut stream = StreamMasking::records();
        let mut output = String::new();
        for part in parts {
            output += &stream.push(part, &values);
        }
        output += &stream.finish(&values);
        assert_eq!(output, r#"s["[REDACTED_SECRET]"]"#);
    }
}

#[test]
fn encoded_fields_also_match_on_the_answer_path() {
    let values = [r#"{"name":"two words"}"#.to_owned()];
    let mut answer = serde_json::json!({"nested":{"na%6De":"two+words"},"visible":7});
    check_boundaries(&answer.to_string(), &values);
    assert!(mask_answer(&mut answer, &values, &HashSet::new()));
    assert_eq!(
        answer,
        serde_json::json!({"nested":REDACTED_SECRET,"visible":7})
    );
}

#[test]
fn a_url_pass_can_activate_a_json_escape_in_a_structured_field() {
    for secret in [r#"{"name":"pass/word"}"#, "pass/word"] {
        let mut record = serde_json::json!({"nested":{"name":"pass%5C/word"},"public":7});
        check_boundaries(&record.to_string(), &[secret.into()]);
        assert!(mask_json_strings(&mut record, &[secret.to_owned()]));
        assert_eq!(record["public"], 7);
        assert!(!record.to_string().contains("pass"));
    }
}

#[test]
fn a_decoded_key_cannot_count_for_two_distinct_fields() {
    let mut record = serde_json::json!({"a b":1,"a+b":1});
    check_boundaries(&record.to_string(), &[r#"{"a b":1,"other":2}"#.into()]);
    assert!(!mask_json_strings(
        &mut record,
        &[r#"{"a b":1,"other":2}"#.to_owned()]
    ));
}

#[test]
fn shell_output_is_masked_in_prose_json_and_across_pieces() {
    for (value, spelling) in [
        ("Autumn's pears", r"Autumn\'s\ pears"),
        ("Autumn's pears", r"Autumn'\''s pears"),
        ("Autumn's pears", r#"Autumn'"'"'s pears"#),
        ("Autumn's pears", r"Autumn\'s pears"),
        ("one\ntwo's", r"one\ntwo\'s"),
        ("line\twith\nbreak", r"line\twith\nbreak"),
        ("#a,$@ ^", r"\#a\,\$@\ \^"),
        ("shell $HOME", r"shell \$HOME"),
        ("a\u{1b}b\u{7}c", r"a\Eb\ac"),
        ("café bleu", r"caf\303\251 bleu"),
        ("one\\two'!", r"one\\two\'\!"),
    ] {
        let values = [value.to_owned()];
        let input = format!("show {spelling} here");
        let expected = "show [REDACTED_SECRET] here";
        let mut text = input.clone();
        assert!(mask_record_text(&mut text, &values), "{input}");
        assert_eq!(text, expected);
        check_splits(&input, &values, expected);
        let mut json = serde_json::json!({"output":input,"count":2}).to_string();
        let expected = serde_json::json!({"output":expected,"count":2}).to_string();
        check_splits(&json, &values, &expected);
        assert!(mask_record_text(&mut json, &values));
        assert_eq!(json, expected);
    }
}

#[test]
fn a_pause_does_not_release_a_prefix_of_a_quoted_value() {
    let values = ["Autumn's pears".into()];
    let mut stream = StreamMasking::records();
    check_boundaries(r"check 'Autumn'\''s pears' now", &values);
    assert_eq!(stream.push(r"check 'Autumn'\", &values), "check '");
    assert_eq!(stream.pause(&values), "");
    assert_eq!(
        stream.push("''s pears' now", &values),
        "[REDACTED_SECRET]' now"
    );
    assert_eq!(stream.finish(&values), "");
}

#[test]
fn shell_delimiters_and_surrounding_output_survive() {
    let values = ["fruit's bowl".into(), "fruit's\nbowl".into()];
    for (input, expected) in [
        (r"+ echo 'fruit'\''s bowl'", r"+ echo '[REDACTED_SECRET]'"),
        (r"+ echo $'fruit\'s\nbowl'", r"+ echo $'[REDACTED_SECRET]'"),
    ] {
        let mut text = input.to_owned();
        assert!(mask_record_text(&mut text, &values));
        assert_eq!(text, expected);
        check_splits(input, &values, expected);
    }
}

#[test]
fn ordinary_lookalikes_survive() {
    let values = ["Autumn's pears".to_owned(), "line\nbreak".to_owned()];
    for input in [
        r"Autumn\'s\ peaches",
        r"Autumn pears",
        r"line\\break",
        r"AutumnX's pears",
        r"$'line\nbrew'",
        "https://example.test/?q=Autumn+pear%20pie",
    ] {
        assert!(!mask_record_text(&mut input.to_owned(), &values));
        check_splits(input, &values, input);
    }
}

fn check_all_pieces(value: &str, input: &str) {
    let values = [value.to_owned()];
    let mut record = input.to_owned();
    assert!(mask_record_text(&mut record, &values), "record {input}");
    check_streams(input, &values, |shown| shown.contains(REDACTED_SECRET));
}

fn check_streams(input: &str, values: &[String], safe: impl Fn(&str) -> bool) {
    check_delivery(input, values, |_, shown| safe(shown));
}

fn check_delivery(input: &str, values: &[String], safe: impl Fn(bool, &str) -> bool) {
    for pieces in (0..=input.len())
        .filter(|&cut| input.is_char_boundary(cut))
        .map(|cut| vec![&input[..cut], &input[cut..]])
        .chain([input
            .char_indices()
            .map(|(i, c)| &input[i..i + c.len_utf8()])
            .collect()])
    {
        for (records, mut stream) in [
            (false, StreamMasking::default()),
            (true, StreamMasking::records()),
        ] {
            let mut shown = String::new();
            for piece in &pieces {
                shown += &stream.push(piece, values);
            }
            shown += &stream.finish(values);
            let mut checked = shown.clone();
            assert!(
                !mask_record_text(&mut checked, values),
                "joined stream still needs masking: {pieces:?} gave {shown:?} then {checked:?}"
            );
            assert!(
                safe(records, &shown),
                "records={records} pieces {pieces:?} gave {shown}"
            );
        }
    }
}

#[test]
fn shell_words_with_prefixes_and_adjacent_quoted_segments() {
    for (value, body) in [
        ("#blue sky", r"token=#blue\ sky"),
        ("~blue sky", r"arg~blue\ sky"),
        ("~blue sky", r"arg=\~blue\ sky"),
        ("café bleu", r"'caf'$'\303\251'' bleu'"),
        ("café\tbleu", r"'caf'$'\303\251\t''bleu'"),
        ("a\nb\tc", r"'a'$'\n''b'$'\t''c'"),
        ("blue\npears", r"'blue'$'\n''pears'"),
        ("blue\n\tpears", r"'blue'$'\n\t''pears'"),
        ("blue's\npear", r"'blue'\''s'$'\n''pear'"),
        ("\nblue\u{1b}", r"''$'\n''blue'$'\033'"),
        ("a\n'b", r"'a'$'\n'\''b'"),
    ] {
        check_all_pieces(value, body);
        check_all_pieces(value, &serde_json::json!({"out":body}).to_string());
    }
}

#[test]
fn url_then_json_across_pieces() {
    for input in [
        r"pass%5C/word",
        r"pass%5Cu002Fword",
        r"https://example.test/?q=pass%5Cu002Fword&foo=1",
        r#"{"key":"pass%5Cu002Fword"}"#,
        r"pass%255cu002fword",
        r"%70ass%5Cu002Fword",
    ] {
        check_all_pieces("pass/word", input);
    }
}

#[test]
fn mixed_encodings_in_prose_and_beside_unrelated_quotes() {
    for input in [
        r#"note={"q":"pass\u00252Fword"}"#,
        r#""pass\u00252Fword""#,
        r#"pass%5C/word "other""#,
        r#""other" pass%5Cu002Fword"#,
        r#"note={"pass\u00252Fword":1}"#,
        r#"["pass\u00252Fword"]"#,
        r#"pass\u0025252Fword"#,
    ] {
        check_all_pieces("pass/word", input);
    }
    check_all_pieces("two words", r#""two\u002bwords""#);
}

#[test]
fn unicode_shell_words_in_embedded_json() {
    for (value, body) in [
        ("café bleu", r"caf\u00e9\\ bleu"),
        ("Autumn's café", r"Autumn\\'s\\ caf\u00E9"),
        ("🍎 pie", r"\ud83c\udf4e\\ pie"),
        ("café bleu", r"\u0063af\u00E9\u005c bleu"),
    ] {
        for input in [
            format!(r#"{{"output": "{body}"}}"#),
            format!(r#"result={{"output": "{body}"}} done"#),
            format!(r#"result={{"{body}": 1}} done"#),
            format!(r#""{body}""#),
        ] {
            check_all_pieces(value, &input);
        }
    }
}

#[test]
fn unicode_escapes_preserve_nearby_prose_and_lookalikes() {
    let values = ["café bleu".into(), "🍎 pie".into()];
    let mut text=r#"log "start" {"first":"caf\u00e9\\ bleu", "second":"\ud83c\udf4e\\ pie","third":"caf\u00e9\\ vert"} end"#.to_owned();
    let expected = r#"log "start" {"first":"[REDACTED_SECRET]", "second":"[REDACTED_SECRET]","third":"caf\u00e9\\ vert"} end"#;
    // A complete object sent on its own can be serialised afresh.
    // Compare the public field by value in both stream modes.
    check_boundaries(&text, &values);
    for cut in 0..=text.len() {
        for mut stream in [StreamMasking::default(), StreamMasking::records()] {
            let mut shown = stream.push(&text[..cut], &values);
            shown += &stream.push(&text[cut..], &values);
            shown += &stream.finish(&values);
            let object = shown
                .strip_prefix(r#"log "start" "#)
                .unwrap()
                .strip_suffix(" end")
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(object).unwrap(),
                serde_json::json!({"first":REDACTED_SECRET,"second":REDACTED_SECRET,"third":r"café\ vert"})
            );
        }
    }
    assert!(mask_record_text(&mut text, &values));
    assert_eq!(text, expected);
}

#[test]
fn overlapping_matches_stay_together_across_stream_boundaries() {
    for (values, input) in [
        (vec!["abc123abc123".into()], "abc123abc123abc123"),
        (
            vec!["abcdef".into(), "efghi".into(), "hijk".into()],
            "abcdefghijk",
        ),
    ] {
        check_splits(input, &values, REDACTED_SECRET);
        for mut stream in [StreamMasking::default(), StreamMasking::records()] {
            let mut shown = String::new();
            for ch in input.chars() {
                shown += &stream.push(&ch.to_string(), &values);
            }
            shown += &stream.finish(&values);
            assert_eq!(shown, REDACTED_SECRET);
        }
    }
}

#[test]
fn encoded_document_fields_stay_inside_their_json_strings_in_prose() {
    for (secret, spelling) in [
        (r#"{"key":"blue\npears"}"#, r#"{"key":"blue%0Apears"}"#),
        (r#"{"key":"a\"b"}"#, r#"{"key":"a%22b"}"#),
        (r#"{"a\"b":"c\\d"}"#, r#"{"a%22b":"c%5Cd"}"#),
        (r#"["blue\tpears"]"#, r#"["blue%2509pears"]"#),
        (r#"{"key":"a\"b"}"#, r#"{"key":"a\u002522b"}"#),
    ] {
        for input in [
            format!("result={spelling} done"),
            format!(r#"note=[{{"inside":{spelling}}}] done"#),
        ] {
            check_all_pieces(secret, &input);
        }
    }
}

#[test]
fn overwritten_members_cannot_leave_a_secret_in_the_source() {
    for (secret, value) in [
        ("blue sky", r#""blue\\ sky""#),
        ("pass/word", r#""pass%5Cu002Fword""#),
        ("pass/word", r#""pass\u00252Fword""#),
        ("café bleu", r#""caf\u00e9\\ bleu""#),
        ("blue sky", r#"{"nested":["blue\\ sky"]}"#),
        ("blue sky", r#"{"blue\\ sky":true}"#),
        ("123456", "123456"),
        ("true", "true"),
        ("null", "null"),
        (r#"{"key":"blue\npears"}"#, r#"{"key":"blue%0Apears"}"#),
    ] {
        let values = [secret.to_owned()];
        let object = format!(r#"{{"x":{value},"x":"public"}}"#);
        for input in [
            object.clone(),
            format!(r#"[{{"x":{value},"\u0078":"public"}}]"#),
            format!(r#"{{"x":"first","x":{value},"x":"public"}}"#),
        ] {
            let mut record = input.clone();
            assert!(mask_record_text(&mut record, &values), "{input}");
            assert!(!record.contains(value));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&record).unwrap(),
                serde_json::from_str::<serde_json::Value>(&input).unwrap()
            );
            check_streams(&input, &values, |shown| {
                // A fragment preview masks the earlier member in place.
                // A complete document keeps the final member.
                shown == record || (shown.contains(REDACTED_SECRET) && !shown.contains(value))
            });
        }
        let prose = format!("note={object} done");
        let mut record = prose.clone();
        assert!(mask_record_text(&mut record, &values));
        assert!(!record.contains(value));
        check_streams(&prose, &values, |shown| !shown.contains(value));
    }
}

#[test]
fn public_repeated_members_keep_their_original_spelling() {
    let values = ["blue sky".to_owned()];
    let input = r#"{ "x":"blue\\ sea", "x":"public" }"#;
    let mut record = input.to_owned();
    assert!(!mask_record_text(&mut record, &values));
    assert_eq!(record, input);
    check_streams(input, &values, |shown| shown == input);
}

#[test]
fn git_shell_quoting_keeps_only_the_outer_quotes() {
    for (secret, quoted) in [
        ("blue!pears", r"'blue'\!'pears'"),
        ("Autumn's pears!", r"'Autumn'\''s pears'\!''"),
        ("!start", r"''\!'start'"),
        ("!!'!!", r"''\!''\!''\'''\!''\!''"),
        ("one\\!two", r"'one\'\!'two'"),
        ("café!bleu", r"'café'\!'bleu'"),
    ] {
        let values = [secret.to_owned()];
        let trace = format!("trace: git show {quoted} --");
        let masked = "trace: git show '[REDACTED_SECRET]' --";
        let json = |line: &str| serde_json::json!({"trace":line}).to_string();
        for (input, expected) in [
            (trace.clone(), masked.to_owned()),
            (json(&trace), json(masked)),
        ] {
            let mut record = input.clone();
            assert!(mask_record_text(&mut record, &values), "{input}");
            assert_eq!(record, expected);
            check_streams(&input, &values, |shown| shown == expected);
        }
    }
    let values = ["blue!pears".to_owned()];
    let public = r"'blue'\!'peaches'";
    assert!(!mask_record_text(&mut public.to_owned(), &values));
    check_streams(public, &values, |shown| shown == public);
}

#[test]
fn a_stream_uses_the_current_registration_even_with_a_pending_prefix() {
    for mut stream in [StreamMasking::default(), StreamMasking::records()] {
        assert_eq!(stream.push("public blue", &["blue sky".into()]), "public ");
        assert_eq!(
            stream.push(" sea.", &["blue sea".into()]),
            "[REDACTED_SECRET]."
        );
        assert_eq!(stream.push("blue sea.", &[]), "blue sea.");
        assert_eq!(stream.push("blue sea.", &["blue sky".into()]), "blue sea.");
    }
}

#[test]
fn shell_quoted_json_keeps_its_public_surroundings() {
    // The payloads use JSON Unicode escapes before the shell quotes them.
    for (secret, body) in [
        ("Say \"café\"", r#"Say\ \\\"caf\\u00e9\\\""#),
        ("Autumn's \"café\"", r#"Autumn\'s\ \\\"caf\\u00e9\\\""#),
        ("Say \"&\"", r#"Say\ \\\"\\u0026\\\""#),
        ("a\\path \"b\"", r#"a\\\\path\ \\\"b\\\""#),
        ("a\n$\"é\"", r#"a\\n\$\\\"\\u00e9\\\""#),
        ("a😀 \"b\"", r#"a\\ud83d\\ude00\ \\\"b\\\""#),
        ("foo=~hi \"café\"", r#"foo=\~hi\ \\\"caf\\u00e9\\\""#),
        ("a & b", r#"a\ \\u0026\ b"#),
        ("a<\"b\">", r#"a\\u003C\\\"b\\\"\\u003E"#),
        ("line\nwith spaces", r#"line\\nwith\ spaces"#),
        ("a\\b \\\"c\"", r#"a\\\\b\ \\\\\\\"c\\\""#),
    ] {
        let values = [secret.to_owned()];
        let line = |word: &str| format!(r#"result=\{{\"key\":\ \"{word}\"\}} done"#);
        let input = line(body);
        let expected = line(REDACTED_SECRET);
        let wrap = |text: &str| serde_json::json!({"output":text,"other":42});
        let mut answer = wrap(&input);
        assert!(
            mask_answer(&mut answer, &values, &HashSet::new()),
            "{input}"
        );
        assert_eq!(answer, wrap(&expected));
        for (source, masked) in [
            (input.clone(), expected.clone()),
            (wrap(&input).to_string(), wrap(&expected).to_string()),
        ] {
            let mut record = source.clone();
            assert!(mask_record_text(&mut record, &values), "{source}");
            assert_eq!(record, masked);
            check_splits(&source, &values, &masked);
        }
    }
}

#[test]
fn shell_quoted_json_does_not_change_similar_public_text() {
    let values = ["Say \"café\"".to_owned(), "blue sky now".to_owned()];
    let public = r#"blue\ sky now; result=\{\"key\":\ \"Say\ \\\"caf\\u00e8\\\"\"\}"#;
    assert!(!mask_record_text(&mut public.to_string(), &values));
    check_splits(public, &values, public);
}

#[test]
fn live_url_matches_preserve_every_public_byte() {
    for (secret, spelling) in [
        ("pass/word", "pass%2Fword"),
        ("pass/word", "pass%5Cu002Fword"),
        ("pass/word", r"pass\u00252Fword"),
        ("pass/word", "pass%252Fword"),
        ("two words", "two+words"),
        ("two words", "two%2Bwords"),
        ("café bleu", "caf%C3%A9+bleu"),
        ("blue sky", "blue%5C%20sky"),
        ("Fpass/", "Fpass%5C%2F"),
    ] {
        let values = [secret.to_owned()];
        for (before, after) in [
            ("Public start ", " Public end."),
            ("https://example.test/?q=", "&other=kept"),
            (r#"{ "key": "start "#, r#" end", "other": 1 }"#),
            ("é %FF %F0%9F + ", " %20 public"),
        ] {
            let input = format!("{before}{spelling}{after}");
            let expected = format!("{before}{REDACTED_SECRET}{after}");
            check_delivery(&input, &values, |records, shown| {
                records || shown == expected
            });
        }
    }

    let values = ["pass/word".to_string(), "word more".into()];
    check_delivery(
        "a pass%2Fword+more b pass/word c pass%2Fword d",
        &values,
        |records, shown| {
            records || shown == "a [REDACTED_SECRET] b [REDACTED_SECRET] c [REDACTED_SECRET] d"
        },
    );
}

/// What a page has of `text` before the reply ends, sent a character at a time.
fn shown_so_far(text: &str, values: &[String]) -> String {
    let mut stream = StreamMasking::default();
    text.chars()
        .map(|ch| stream.push(&ch.to_string(), values))
        .collect()
}

const STORED: &str = r#"{"type":"service_account","project_id":"garden","scopes":["read all","write"],"port":7391,"nested":{"key":"a\nb"}}"#;

#[test]
fn unrelated_documents_appear_as_they_are_written() {
    let values = [
        STORED.to_owned(),
        r#"["read all",12,{"key":"blue"}]"#.into(),
    ];
    for text in [
        r#"Here: [{"id":1,"name":"rake"},{"id":2,"name":"ho"#,
        r#"{"type":"plant","name":"a long description"#,
        r#"{"path":"a.json","content":"{\"type\":\"plant\",\"name\":\"ros"#,
        r#"["read about soil"#,
        r#"["read all",13,{"key":"a long"#,
        r#"["read all",12,{"key":"blue"},"mor"#,
        r#"["read all",12,{"key":"red"},"#,
        r#"{"unfinished": [[[1, 2, {"deep": "text"#,
        "%7B%22id%22%3A1%2C%22note%22%3A%22wat",
        "fn main() { let rows = [first, second]; if rows.len() > 1 { pri",
    ] {
        let shown = shown_so_far(text, &values);
        let held = text
            .strip_prefix(shown.as_str())
            .unwrap_or_else(|| panic!("{shown}"));
        assert!(held.len() <= 3, "{text} was held from {held:?}");
    }
}

#[test]
fn only_the_part_that_could_become_a_stored_document_waits() {
    let values = [STORED.to_owned()];
    for (text, shown) in [
        ("see [1, {", "see [1, "),
        (r#"see {"type":"service_acc"#, "see "),
        // Another name shows that this is a different document.
        (
            r#"see {"type":"plant","name""#,
            r#"see {"type":"plant","name""#,
        ),
        // The same names can still be written again with the stored values.
        (r#"see {"type":"plant","port":1"#, "see "),
        (r#"see {"type":"plant"} and"#, r#"see {"type":"plant"} and"#),
        (r#"[{"type":"plant"}, {"port""#, r#"[{"type":"plant"}, "#),
        (r#"see {"proj%65ct_id":"x"#, "see "),
        (r#"see { \"type\" : \"serv"#, "see "),
    ] {
        assert_eq!(shown_so_far(text, &values), shown, "{text}");
    }
}

#[test]
fn a_stored_document_is_hidden_however_it_is_spaced_ordered_and_split() {
    let reordered = r#"{"nested":{"key":"a\u000ab"},"port":7391,"scopes":["read%20all","write"],"project_id":"g\u0061rden","type":"service_account"}"#;
    let repeated = STORED.replacen('{', r#"{"port":1,"nested":[{"key":"other"}],"#, 1);
    let pretty =
        serde_json::to_string_pretty(&serde_json::from_str::<serde_json::Value>(STORED).unwrap())
            .unwrap();
    let values = [STORED.to_owned()];
    for document in [STORED, reordered, repeated.as_str(), pretty.as_str()] {
        let quoted = serde_json::to_string(document).unwrap();
        let encoded =
            percent_encoding::utf8_percent_encode(document, percent_encoding::NON_ALPHANUMERIC)
                .to_string();
        for input in [
            format!("Here it is: {document} done"),
            format!(r#"[{{"id":1}},{document},{{"id":2}}]"#),
            format!(r#"{{"type":"plant","inner":{document}}}"#),
            format!(r#"{{"path":"a","content":{quoted}}}"#),
            format!("?key={encoded}&more=1"),
        ] {
            check_delivery(&input, &values, |_, shown| {
                shown.contains(REDACTED_SECRET)
                    && !shown.contains("garden")
                    && !shown.contains("rden")
                    && !shown.contains("7391")
            });
        }
    }
}

#[test]
fn a_stored_list_is_hidden_when_it_holds_an_empty_one() {
    let values = [r#"["credential",[],{}]"#.to_owned()];
    for document in [
        r#"["credential",[],{}]"#,
        r#"[ "credential", [ ], { } ]"#,
        "[\n  \"credential\",\n  [],\n  {}\n]",
    ] {
        check_delivery(&format!("Here: {document} done"), &values, |_, shown| {
            shown.contains(REDACTED_SECRET) && !shown.contains("credential")
        });
    }
}
