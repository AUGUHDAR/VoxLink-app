use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub fn flatten_json(raw: &[u8]) -> Option<BTreeMap<String, String>> {
    let nested: Value = serde_json::from_slice(raw).ok()?;
    let object = nested.as_object()?;
    let mut output = BTreeMap::new();
    flatten_object("", object, &mut output);
    Some(output)
}

fn flatten_object(
    prefix: &str,
    object: &Map<String, Value>,
    output: &mut BTreeMap<String, String>,
) {
    for (key, value) in object {
        let full_key = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            Value::Object(child) => flatten_object(&full_key, child, output),
            Value::String(text) => {
                output.insert(full_key, text.clone());
            }
            _ => {}
        }
    }
}

pub fn candidates(tag: &str) -> Vec<String> {
    let normalized = tag.trim().to_ascii_lowercase().replace('_', "-");
    let mut output = vec![normalized.clone()];
    let base = normalized.split('-').next().unwrap_or("").to_owned();
    output.push(base.clone());
    match base.as_str() {
        "zh" => {
            if normalized.contains("hk") || normalized.contains("tw") || normalized.contains("mo") {
                output.extend(["zh_tw", "zh_hk", "zh_cn"].map(str::to_owned));
            } else {
                output.extend(["zh_cn", "zh_hk", "zh_tw"].map(str::to_owned));
            }
            output.push("lzh".to_owned());
        }
        "en" => output.push("en_us".to_owned()),
        "pt" => output.push("pt_br".to_owned()),
        "es" => output.push("es_es".to_owned()),
        "fr" => output.push("fr_fr".to_owned()),
        "de" => output.push("de_de".to_owned()),
        "ru" => output.push("ru_ru".to_owned()),
        "ja" => output.push("ja_jp".to_owned()),
        "ko" => output.push("ko_kr".to_owned()),
        "ar" => output.push("ar_sa".to_owned()),
        _ => {}
    }
    output
}

#[derive(Debug, Default)]
pub struct LanguageStore {
    packs: BTreeMap<String, BTreeMap<String, String>>,
}

impl LanguageStore {
    pub fn embedded() -> Self {
        let mut store = Self::default();
        macro_rules! pack {
            ($code:literal) => {
                store.register(
                    $code,
                    // 用 CARGO_MANIFEST_DIR 定位仓库资源：不再依赖 crate 与 lang/ 的层级深度。
                    include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../lang/",
                        $code,
                        ".json"
                    )),
                );
            };
        }
        pack!("ar_sa");
        pack!("de_de");
        pack!("en_us");
        pack!("es_es");
        pack!("fr_fr");
        pack!("ja_jp");
        pack!("ko_kr");
        pack!("lzh");
        pack!("pt_br");
        pack!("ru_ru");
        pack!("zh_cn");
        pack!("zh_hk");
        pack!("zh_tw");
        store
    }

    pub fn load_directory(directory: impl AsRef<Path>) -> Self {
        let mut store = Self::default();
        let Ok(entries) = fs::read_dir(directory) else {
            return store;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|value| value.to_str()) != Some("json")
            {
                continue;
            }
            let Some(code) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            if let Ok(raw) = fs::read(&path) {
                store.register(code, &raw);
            }
        }
        store
    }

    pub fn register(&mut self, code: &str, raw: &[u8]) {
        if let Some(pack) = flatten_json(raw) {
            if !pack.is_empty() {
                self.packs.insert(code.to_owned(), pack);
            }
        }
    }

    pub fn resolve(&self, setting: &str, system_languages: &[&str]) -> String {
        if !setting.is_empty() && setting != "auto" && self.packs.contains_key(setting) {
            return setting.to_owned();
        }
        for language in system_languages {
            for candidate in candidates(language) {
                if self.packs.contains_key(&candidate) {
                    return candidate;
                }
            }
        }
        if self.packs.contains_key("zh_cn") {
            "zh_cn".to_owned()
        } else {
            "en_us".to_owned()
        }
    }

    pub fn pack(&self, code: &str) -> Option<&BTreeMap<String, String>> {
        self.packs.get(code)
    }

    pub fn codes(&self) -> Vec<String> {
        self.packs.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattens_nested_language_keys() {
        let raw = r#"{"room":{"create":"创建房间","count":3},"cancel":"取消"}"#;
        let pack = flatten_json(raw.as_bytes()).unwrap();
        assert_eq!(pack.get("room.create").unwrap(), "创建房间");
        assert_eq!(pack.get("cancel").unwrap(), "取消");
        assert_eq!(pack.len(), 2);
    }

    #[test]
    fn language_candidates_follow_go_fallbacks() {
        assert_eq!(
            candidates("zh_HK"),
            vec!["zh-hk", "zh", "zh_tw", "zh_hk", "zh_cn", "lzh"]
        );
        assert_eq!(candidates("pt-BR"), vec!["pt-br", "pt", "pt_br"]);
        assert_eq!(candidates("en-US"), vec!["en-us", "en", "en_us"]);
    }

    #[test]
    fn resolves_explicit_then_system_then_chinese() {
        let mut store = LanguageStore::default();
        store.register("zh_cn", r#"{"a":"中"}"#.as_bytes());
        store.register("en_us", br#"{"a":"en"}"#);
        assert_eq!(store.resolve("en_us", &["zh-CN"]), "en_us");
        assert_eq!(store.resolve("auto", &["zh-CN"]), "zh_cn");
        assert_eq!(store.resolve("unknown", &["fr-FR"]), "zh_cn");
    }
}
