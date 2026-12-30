//! What the fake needs to read from the body of an inference request.

use std::fmt;

use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;

/// The fields of a request body that the fake acts on. Everything else in
/// the body is ignored (and kept as it came, in the record of requests).
pub(super) struct Fields {
    /// The name the client asked for: a model or an alias.
    pub(super) model: String,
    /// `"stream": true`; anything else, or no such field, is `false`.
    pub(super) stream: bool,
}

/// The fields of `body`, or `None` if it is not a JSON object with exactly
/// one `model` field holding a string.
pub(super) fn parse(body: &[u8]) -> Option<Fields> {
    serde_json::from_slice(body).ok()
}

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = Fields;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object with one \"model\" string")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields, A::Error> {
                let mut model = None;
                let mut stream = false;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "model" => {
                            // A repeated `model` is ambiguous (parsers disagree
                            // on which one counts), so it is refused.
                            if model.is_some() {
                                return Err(de::Error::duplicate_field("model"));
                            }
                            model = Some(map.next_value::<String>()?);
                        }
                        "stream" => stream = map.next_value::<Value>()?.as_bool() == Some(true),
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let model = model.ok_or_else(|| de::Error::missing_field("model"))?;
                Ok(Fields { model, stream })
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}
