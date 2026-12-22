use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

pub const SUPPLEMENTARY_CHARACTER_MODES: &[&str] = &["unicode", "entities"];

/// Replace each character above U+FFFF with a decimal HTML numeric entity
/// (U+1F916 becomes "&#129302;"). Workaround for Jira Server 7.x databases
/// using 3-byte UTF-8 (MySQL utf8) that reject 4-byte characters with HTTP 500.
pub fn encode_supplementary_characters(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let cp = ch as u32;
        if cp >= 0x10000 {
            out.push_str(&format!("&#{cp};"));
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn should_encode_entities(mode: Option<&str>) -> bool {
    matches!(mode, Some("entities"))
}

pub fn encode_comment_text(text: &str, mode: Option<&str>) -> String {
    if should_encode_entities(mode) {
        encode_supplementary_characters(text)
    } else {
        text.to_string()
    }
}

/// Encode the `body` of every operation in an edit or transition `update.comment`
/// list, such as `[{ add: { body } }, { edit: { id, body } }]`.
pub fn encode_comment_operations(update: &Value, mode: Option<&str>) -> Value {
    if !should_encode_entities(mode) {
        return update.clone();
    }
    let Some(obj) = update.as_object() else {
        return update.clone();
    };
    let Some(Value::Array(ops)) = obj.get("comment") else {
        return update.clone();
    };
    let encoded_ops: Vec<Value> = ops
        .iter()
        .map(|op| {
            let Some(op_obj) = op.as_object() else {
                return op.clone();
            };
            let mut new_op = Map::new();
            for (verb, val) in op_obj {
                if let Some(val_obj) = val.as_object() {
                    if let Some(Value::String(body)) = val_obj.get("body") {
                        let mut new_val = val_obj.clone();
                        new_val.insert(
                            "body".to_string(),
                            Value::String(encode_supplementary_characters(body)),
                        );
                        new_op.insert(verb.clone(), Value::Object(new_val));
                        continue;
                    }
                }
                new_op.insert(verb.clone(), val.clone());
            }
            Value::Object(new_op)
        })
        .collect();
    let mut copy = obj.clone();
    copy.insert("comment".to_string(), Value::Array(encoded_ops));
    Value::Object(copy)
}

fn entity_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"&#(?:[xX]([0-9a-fA-F]{5,6})|(\d{5,7}));").unwrap())
}

fn literal_open_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\{(code|noformat)(?::[^}]*)?\}").unwrap())
}

fn decode_entities(text: &str) -> String {
    entity_regex()
        .replace_all(text, |caps: &regex::Captures| {
            let cp = if let Some(hex) = caps.get(1) {
                u32::from_str_radix(hex.as_str(), 16).ok()
            } else if let Some(dec) = caps.get(2) {
                dec.as_str().parse::<u32>().ok()
            } else {
                None
            };
            if let Some(cp) = cp {
                if (0x10000..=0x10FFFF).contains(&cp) {
                    if let Some(ch) = char::from_u32(cp) {
                        return ch.to_string();
                    }
                }
            }
            caps[0].to_string()
        })
        .into_owned()
}

/// Show stored comment text as the Jira page does: entities above U+FFFF become
/// their characters, except inside `{code}` and `{noformat}` blocks (matching
/// case-insensitively and treating unclosed blocks as running to EOF).
pub fn decode_supplementary_entities(text: &str) -> String {
    let open_re = literal_open_regex();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;

    while pos < text.len() {
        let Some(m) = open_re.find(&text[pos..]) else {
            out.push_str(&decode_entities(&text[pos..]));
            break;
        };
        let block_start = pos + m.start();
        let after_open = pos + m.end();
        out.push_str(&decode_entities(&text[pos..block_start]));

        let caps = open_re.captures(&text[block_start..after_open]).unwrap();
        let tag = caps.get(1).unwrap().as_str().to_ascii_lowercase();
        let close_needle = format!("{{{tag}}}");

        // Find closing tag case-insensitively
        let rest_lower = text[after_open..].to_ascii_lowercase();
        if let Some(rel_close) = rest_lower.find(&close_needle) {
            let block_end = after_open + rel_close + close_needle.len();
            out.push_str(&text[block_start..block_end]);
            pos = block_end;
        } else {
            // Unclosed block runs to the end of text
            out.push_str(&text[block_start..]);
            break;
        }
    }
    out
}

pub fn insert_decoded_view(map: &mut Map<String, Value>, field_name: &str, text: Option<&str>) {
    if let Some(t) = text {
        let decoded = decode_supplementary_entities(t);
        if decoded != t {
            map.insert(field_name.to_string(), Value::String(decoded));
        }
    }
}
