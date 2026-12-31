use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

/// Zero-network QQ face ID -> name resolver backed by `data/qq_face_map.json`.
#[derive(Debug, Clone, Default)]
pub struct QqFaceMap {
    map: HashMap<String, String>,
}

impl QqFaceMap {
    pub fn load_from_file(path: &Path) -> Self {
        let mut map = HashMap::new();
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(obj) = val.as_object()
        {
            for (k, v) in obj {
                let name = match v {
                    Value::String(s) => Some(s.trim().to_string()),
                    Value::Object(sub) => sub
                        .get("name")
                        .or_else(|| sub.get("QDes"))
                        .and_then(Value::as_str)
                        .map(|s| s.trim().trim_start_matches('/').to_string()),
                    _ => None,
                };
                if let Some(n) = name
                    && !n.is_empty()
                {
                    map.insert(k.clone(), n);
                }
            }
        }
        Self { map }
    }

    pub fn resolve(&self, face_id: &str) -> Option<&str> {
        self.map.get(face_id.trim()).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}
