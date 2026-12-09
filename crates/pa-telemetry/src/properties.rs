use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Properties(Map<String, Value>);

impl Properties {
    #[must_use]
    pub fn new() -> Self {
        Self(Map::new())
    }

    pub fn set(&mut self, key: &str, value: Value) {
        if !is_primitive(&value) {
            tracing::warn!(key, value = %value, "rejected non-primitive telemetry property");
            return;
        }
        self.0.insert(key.to_string(), value);
    }

    pub(crate) fn insert_validated(&mut self, key: &str, value: Value) {
        self.0.insert(key.to_string(), value);
    }

    pub fn merge(&mut self, other: &Properties) {
        for (key, value) in other.iter() {
            self.0.insert(key.clone(), value.clone());
        }
    }

    pub fn set_map(&mut self, key: &str, value: &Properties) {
        self.0
            .insert(key.to_string(), Value::Object(value.0.clone()));
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.0.iter()
    }

    pub(crate) fn to_map(&self) -> &Map<String, Value> {
        &self.0
    }
}

impl From<Properties> for Map<String, Value> {
    fn from(value: Properties) -> Self {
        value.0
    }
}

pub(crate) fn is_primitive(value: &Value) -> bool {
    matches!(
        value,
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_structured_values() {
        let mut p = Properties::new();
        let structured = [
            Value::Array(vec![Value::from(1)]),
            Value::Object(Map::new()),
        ];
        for value in structured {
            p.set("bad", value.clone());
        }
        assert_eq!(p.get("bad"), None);
        assert!(p.is_empty());
    }

    #[test]
    fn merge_later_wins() {
        let mut base = Properties::new();
        base.set("a", Value::from(1));
        base.set("shared", Value::from("base"));
        let mut over = Properties::new();
        over.set("b", Value::from(2));
        over.set("shared", Value::from("over"));
        base.merge(&over);
        assert_eq!(base.get("shared"), Some(&Value::from("over")));
        assert_eq!(base.get("b"), Some(&Value::from(2)));
        assert_eq!(base.len(), 3);
    }
}
