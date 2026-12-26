use serde_json::{json, Value};
use std::collections::BTreeMap;
use voxlink_core::language::LanguageStore;

pub struct LangStore {
    store: LanguageStore,
}

impl LangStore {
    pub fn available_codes() -> Vec<String> {
        [
            "ar_sa", "de_de", "en_us", "es_es", "fr_fr", "ja_jp", "ko_kr", "lzh", "pt_br", "ru_ru",
            "zh_cn", "zh_hk", "zh_tw",
        ]
        .iter()
        .map(|code| (*code).to_owned())
        .collect()
    }

    /// Embed the existing language sources so the executable stays portable.
    pub fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let mut store = LanguageStore::default();
        macro_rules! pack {
            ($code:literal) => {
                store.register(
                    $code,
                    include_bytes!(concat!("../../lang/", $code, ".json")),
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
        Ok(Self { store })
    }

    pub fn resolve(&self, setting: &str, requested: &str) -> Value {
        let code = self.store.resolve(setting, &[requested]);
        let strings = self.store.pack(&code).cloned().unwrap_or_default();
        json!({ "code": code, "strings": strings })
    }

    pub fn pack(code: &str) -> Option<&BTreeMap<String, String>> {
        LANG_STORE
            .get_or_init(|| Self::load().expect("内嵌语言包必须有效"))
            .store
            .pack(code)
    }
}

static LANG_STORE: std::sync::OnceLock<LangStore> = std::sync::OnceLock::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_packs_are_embedded_and_flattened() {
        let store = LangStore::load().unwrap();
        assert_eq!(store.store.codes().len(), 13);
        assert!(!store.store.pack("zh_cn").unwrap().is_empty());
        assert!(store
            .store
            .pack("en_us")
            .unwrap()
            .keys()
            .any(|key| key.contains('.')));
    }

    #[test]
    fn explicit_setting_wins_over_system_tag() {
        let store = LangStore::load().unwrap();
        let pack = store.resolve("zh_tw", "en-US");
        assert_eq!(pack["code"], "zh_tw");
    }

    #[test]
    fn auto_resolution_handles_regions_and_fallback() {
        let store = LangStore::load().unwrap();
        // 与 Go resolveLangCode 一致：zh-HK 回落到繁体（zh_tw），不直接命中 zh_hk。
        assert_eq!(store.resolve("auto", "zh-HK")["code"], "zh_tw");
        assert_eq!(store.resolve("auto", "pt-BR")["code"], "pt_br");
        assert_eq!(store.resolve("auto", "unknown")["code"], "zh_cn");
    }
}
