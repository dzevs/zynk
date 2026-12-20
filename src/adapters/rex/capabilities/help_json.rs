//! Preserve help-specific ambiguity before serde_json::Value discards it.
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::fmt;

pub(in crate::adapters::rex) struct HelpJson {
    pub(in crate::adapters::rex) value: Value,
    pub(in crate::adapters::rex) ambiguous: bool,
    pub(in crate::adapters::rex) ambiguous_identity: bool,
}

impl HelpJson {
    pub(in crate::adapters::rex) fn parse(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        // Both callers enforce the dedicated help byte limit. Keep serde's
        // recursion bound, and allocate only nodes present in those bytes.
        serde_json::from_slice(bytes)
    }

    fn scalar(value: Value) -> Self {
        Self {
            value,
            ambiguous: false,
            ambiguous_identity: false,
        }
    }
}

impl<'de> Deserialize<'de> for HelpJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HelpVisitor;
        impl<'de> Visitor<'de> for HelpVisitor {
            type Value = HelpJson;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("bounded Rex help JSON")
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(HelpJson::scalar(Value::Bool(value)))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(HelpJson::scalar(Value::Number(value.into())))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(HelpJson::scalar(Value::Number(value.into())))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Number::from_f64(value)
                    .map(Value::Number)
                    .map(HelpJson::scalar)
                    .ok_or_else(|| E::custom("invalid JSON number"))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(HelpJson::scalar(Value::String(value.into())))
            }
            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(HelpJson::scalar(Value::String(value)))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(HelpJson::scalar(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                let mut ambiguous = false;
                while let Some(child) = seq.next_element::<HelpJson>()? {
                    ambiguous |= child.ambiguous;
                    values.push(child.value);
                }
                Ok(HelpJson {
                    value: Value::Array(values),
                    ambiguous,
                    ambiguous_identity: false,
                })
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = Map::new();
                let mut ambiguous = false;
                let mut ambiguous_identity = false;
                while let Some((name, child)) = map.next_entry::<String, HelpJson>()? {
                    let duplicate = values.contains_key(&name);
                    ambiguous |= duplicate || child.ambiguous;
                    ambiguous_identity |= duplicate
                        && matches!(name.as_str(), "type" | "id")
                        && values.get(&name) != Some(&child.value);
                    values.insert(name, child.value);
                }
                Ok(HelpJson {
                    value: Value::Object(values),
                    ambiguous,
                    ambiguous_identity,
                })
            }
        }
        deserializer.deserialize_any(HelpVisitor)
    }
}
