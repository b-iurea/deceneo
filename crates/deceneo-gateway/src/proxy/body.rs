//! Reading the two fields of a request body that matter, and replacing one.

use std::fmt;
use std::ops::Range;

use bytes::Bytes;
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;

/// What the gateway reads of a request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peeked {
    /// The name the client asked for.
    pub model: String,
    /// `"stream": true`; anything else, or no such field, is `false`.
    pub stream: bool,
}

/// Why a request body is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BodyError {
    #[error("the body is not a JSON object")]
    NotJson,
    #[error("the body has no \"model\" field holding a string")]
    MissingModel,
    #[error("the body repeats the \"model\" or the \"stream\" field")]
    DuplicateField,
}

/// Reads `model` and `stream` at the top of `body`. A repeated field is
/// refused: the gateway, which checks what the client may use, and the engine
/// could take different ones.
pub fn peek(body: &[u8]) -> Result<Peeked, BodyError> {
    let fields = Fields::read(body)?;
    Ok(Peeked {
        model: fields.model()?.1,
        stream: fields.stream.is_some_and(|value| value.get() == "true"),
    })
}

/// `body` with `send_as` as its model. Every other byte stays as it is: the
/// rest is never parsed into values and written again.
pub fn replace_model(body: &Bytes, send_as: &str) -> Result<Bytes, BodyError> {
    let (raw, _) = Fields::read(body)?.model()?;
    let Range { start, end } = position(body, raw);
    let name = serde_json::Value::from(send_as).to_string();
    let (before, after) = (body.get(..start), body.get(end..));
    Ok([
        before.unwrap_or_default(),
        name.as_bytes(),
        after.unwrap_or_default(),
    ]
    .concat()
    .into())
}

/// Where in `body` the value is that was read from it.
fn position(body: &[u8], value: &RawValue) -> Range<usize> {
    // `value` borrows from `body`, so the difference is an index into it.
    let start = value.get().as_ptr() as usize - body.as_ptr() as usize;
    start..start + value.get().len()
}

/// The values of the two fields, as they are written in the body.
#[derive(Default)]
struct Fields<'a> {
    model: Option<&'a RawValue>,
    stream: Option<&'a RawValue>,
    repeated: bool,
}

impl<'a> Fields<'a> {
    fn read(body: &'a [u8]) -> Result<Self, BodyError> {
        let fields: Self = serde_json::from_slice(body).map_err(|_| BodyError::NotJson)?;
        if fields.repeated {
            return Err(BodyError::DuplicateField);
        }
        Ok(fields)
    }

    /// The model, as written and as read.
    fn model(&self) -> Result<(&'a RawValue, String), BodyError> {
        let raw = self.model.ok_or(BodyError::MissingModel)?;
        let name = serde_json::from_str(raw.get()).map_err(|_| BodyError::MissingModel)?;
        Ok((raw, name))
    }
}

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = Fields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = Fields::default();
                while let Some(key) = map.next_key::<String>()? {
                    let field = match key.as_str() {
                        "model" => &mut fields.model,
                        "stream" => &mut fields.stream,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                    };
                    fields.repeated |= field.replace(map.next_value()?).is_some();
                }
                Ok(fields)
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn peeked(model: &str, stream: bool) -> Result<Peeked, BodyError> {
        Ok(Peeked {
            model: model.to_owned(),
            stream,
        })
    }

    fn replaced(body: &str, name: &str) -> Result<String, BodyError> {
        let bytes = replace_model(&Bytes::copy_from_slice(body.as_bytes()), name)?;
        Ok(String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[test]
    fn reads_model_and_stream_wherever_they_are() {
        assert_eq!(peek(br#"{"model":"m"}"#), peeked("m", false));
        assert_eq!(
            peek(
                b" { \"stream\" : true , \"x\":[{\"model\":\"no\"}], \"model\" : \"a\\u002fb\" } "
            ),
            peeked("a/b", true)
        );
        for stream in ["false", "null", "1", "\"true\""] {
            let body = format!(r#"{{"model":"m","stream":{stream}}}"#);
            assert_eq!(peek(body.as_bytes()), peeked("m", false), "{stream}");
        }
    }

    #[test]
    fn refuses_what_is_not_an_object() {
        for body in ["", "hello", "[1]", "\"model\"", "{", r#"{"model":"m"} x"#] {
            assert_eq!(peek(body.as_bytes()), Err(BodyError::NotJson), "{body}");
        }
    }

    #[test]
    fn refuses_a_missing_model() {
        for body in [
            "{}",
            r#"{"model":null}"#,
            r#"{"model":7}"#,
            r#"{"Model":"m"}"#,
        ] {
            assert_eq!(
                peek(body.as_bytes()),
                Err(BodyError::MissingModel),
                "{body}"
            );
        }
    }

    /// Also when one of the two is spelled with an escape: the engine may read
    /// the other one.
    #[test]
    fn refuses_a_repeated_field() {
        for body in [
            r#"{"model":"a","model":"b"}"#,
            r#"{"model":"a","mod\u0065l":"b"}"#,
            r#"{"model":"a","model":7}"#,
            r#"{"model":"a","stream":true,"stream":false}"#,
        ] {
            assert_eq!(
                peek(body.as_bytes()),
                Err(BodyError::DuplicateField),
                "{body}"
            );
            assert_eq!(replaced(body, "x"), Err(BodyError::DuplicateField));
        }
    }

    #[test]
    fn nesting_has_no_limit() {
        let deep = "[".repeat(5000) + &"]".repeat(5000);
        let body = format!(r#"{{"x":{deep},"model":"m"}}"#);
        assert_eq!(peek(body.as_bytes()), peeked("m", false));
    }

    #[test]
    fn replaces_only_the_bytes_of_the_model() {
        let body = "{ \"b\":1.50,\t\"model\" :  \"old\\\"name\"  ,\n \"n\":12345678901234567890123, \"é\":\"\\u00e9\",\"unknown\":{\"model\":\"old\"} }\n";
        let expected = "{ \"b\":1.50,\t\"model\" :  \"gufo/new \\\"x\\\"\"  ,\n \"n\":12345678901234567890123, \"é\":\"\\u00e9\",\"unknown\":{\"model\":\"old\"} }\n";
        assert_eq!(replaced(body, "gufo/new \"x\"").unwrap(), expected);
        // It can be done again on the result.
        assert_eq!(replaced(expected, "old\"name").unwrap(), body);
    }

    #[test]
    fn replacing_needs_a_model() {
        assert_eq!(replaced("{}", "x"), Err(BodyError::MissingModel));
        assert_eq!(replaced("nope", "x"), Err(BodyError::NotJson));
    }
}
