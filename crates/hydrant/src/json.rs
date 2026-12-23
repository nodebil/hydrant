use serde_json::Value;

pub fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// An id written as a number or as text.
pub fn id(value: Option<&Value>) -> Option<u64> {
    let id = match value? {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (id > 0).then_some(id)
}

/// A post's name in its URL, safe to put in another URL.
pub fn slug(value: Option<&Value>) -> Option<String> {
    text(value).filter(|slug| {
        !slug.starts_with('-') && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}
