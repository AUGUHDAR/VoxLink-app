//! 本地 jar 元数据识别（对齐 Java 侧 `ModJarMeta`）：
//! id / 名称 / 环境（*·client·server）/ provides / 必装依赖 mod id。
//! 只读 jar，不联网、不引入 zip crate：手写最小 ZIP 中央目录解析 + flate2 解压。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::Path;

/// 单个元数据文件读取上限（防 zip 炸弹）。
const MAX_META_BYTES: u64 = 512 * 1024;
/// 平台伪 modId：不算真实前置。
const PLATFORM_IDS: &[&str] = &[
    "minecraft",
    "fabricloader",
    "fabric-loader",
    "fabric_loader",
    "java",
    "quilt_loader",
    "quilt-loader",
    "quilt_base",
    "quilt-base",
    "forge",
    "neoforge",
    "fml",
];
/// 混装时变成必装的互联桥：Forge/NeoForge 宿主 ← Fabric 模组（信雅互联）。
const FORGE_BRIDGE_IDS: &[&str] = &["connector"];
/// Fabric 宿主 ← Forge 模组（Kilt）。
const FABRIC_BRIDGE_IDS: &[&str] = &["kilt"];

/// 识别结果；字段全空表示没认出来。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JarMeta {
    pub mod_id: String,
    pub name: String,
    pub version: String,
    /// 来源：fabric / quilt / neoforge / forge / mcmod。
    pub kind: String,
    /// 加载环境：* / client / server；空 = 未知（按双端处理）。
    pub environment: String,
    /// 本 jar 提供的 mod id 别名（provides）。
    pub provides: Vec<String>,
    /// 必装依赖的 mod id（小写去重，已滤掉平台伪 id）。
    pub depends: Vec<String>,
}

impl JarMeta {
    pub fn is_empty(&self) -> bool {
        self.mod_id.is_empty() && self.name.is_empty()
    }

    /// 无 API 元数据时的回退：只排除纯服务端 mod（client 端也算必装）。
    pub fn required_on_guest(&self) -> bool {
        self.environment != "server"
    }
}

/// sha1 → 元数据；client_side_by_sha1 为 MR client_side（可缺）。
/// 根判定：jar 内元数据优先（environment 只有 server 不进根，client/* 全进）；
/// jar 没写环境（Forge/NeoForge TOML、无元数据）时才回退网络 client_side
/// （required/未知→必装，optional/unsupported→不进）；都没有则入根（宁滥勿缺）；
/// 再沿 depends 在本地 modId/provides 索引上走 BFS 传递闭包。
#[cfg(test)]
pub fn required_closure(
    metas_by_sha1: &HashMap<String, JarMeta>,
    client_side_by_sha1: &HashMap<String, String>,
) -> HashSet<String> {
    required_closure_with_host(metas_by_sha1, client_side_by_sha1, "", &HashMap::new())
}

/// 带宿主加载器与 MR slug 的完整版：混装时（另一加载器格式 jar 存在）强制信雅互联 / Kilt 入根。
pub fn required_closure_with_host(
    metas_by_sha1: &HashMap<String, JarMeta>,
    client_side_by_sha1: &HashMap<String, String>,
    host_loader: &str,
    project_slug_by_sha1: &HashMap<String, String>,
) -> HashSet<String> {
    let mut by_mod_id: HashMap<String, Vec<String>> = HashMap::new();
    for (sha1, meta) in metas_by_sha1 {
        index(&mut by_mod_id, &meta.mod_id, sha1);
        for provided in &meta.provides {
            index(&mut by_mod_id, provided, sha1);
        }
    }

    let bridge_ids = mixed_loader_bridge_ids(metas_by_sha1, host_loader);
    let mut selected: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for (sha1, meta) in metas_by_sha1 {
        let root = is_root(sha1, meta, client_side_by_sha1)
            || is_bridge(sha1, meta, bridge_ids, project_slug_by_sha1);
        if root && selected.insert(sha1.clone()) {
            queue.push_back(sha1.clone());
        }
    }

    while let Some(sha1) = queue.pop_front() {
        let Some(meta) = metas_by_sha1.get(&sha1) else {
            continue;
        };
        for dep in &meta.depends {
            let Some(hits) = by_mod_id.get(dep) else {
                continue;
            };
            for hit in hits {
                if selected.insert(hit.clone()) {
                    queue.push_back(hit.clone());
                }
            }
        }
    }

    selected
}

/// 宿主目录里有另一加载器格式的 jar 时，返回要强制入根的桥 mod id。
fn mixed_loader_bridge_ids(
    metas_by_sha1: &HashMap<String, JarMeta>,
    host_loader: &str,
) -> &'static [&'static str] {
    let loader = host_loader.trim().to_ascii_lowercase();
    let forge_host = loader == "forge" || loader == "neoforge";
    let fabric_host = loader == "fabric" || loader == "quilt";
    if !forge_host && !fabric_host {
        return &[];
    }
    let mut has_fabric = false;
    let mut has_forge = false;
    for meta in metas_by_sha1.values() {
        let kind = meta.kind.to_ascii_lowercase();
        if kind == "fabric" || kind == "quilt" {
            has_fabric = true;
        } else if kind == "forge" || kind == "neoforge" {
            has_forge = true;
        }
    }
    if forge_host && has_fabric {
        FORGE_BRIDGE_IDS
    } else if fabric_host && has_forge {
        FABRIC_BRIDGE_IDS
    } else {
        &[]
    }
}

fn is_bridge(
    sha1: &str,
    meta: &JarMeta,
    bridge_ids: &[&str],
    project_slug_by_sha1: &HashMap<String, String>,
) -> bool {
    if bridge_ids.is_empty() {
        return false;
    }
    let hit = |raw: &str| {
        let id = raw.trim().to_ascii_lowercase();
        bridge_ids.iter().any(|bridge| *bridge == id)
    };
    if hit(&meta.mod_id) || meta.provides.iter().any(|provided| hit(provided)) {
        return true;
    }
    project_slug_by_sha1.get(sha1).is_some_and(|slug| hit(slug))
}

fn is_root(sha1: &str, meta: &JarMeta, client_side_by_sha1: &HashMap<String, String>) -> bool {
    if !meta.environment.is_empty() {
        return meta.required_on_guest();
    }
    if let Some(client_side) = client_side_by_sha1.get(sha1) {
        if !client_side.is_empty() {
            return !client_side.eq_ignore_ascii_case("optional")
                && !client_side.eq_ignore_ascii_case("unsupported");
        }
    }
    true
}

fn index(by_mod_id: &mut HashMap<String, Vec<String>>, raw_id: &str, sha1: &str) {
    let id = raw_id.trim().to_lowercase();
    if id.is_empty() {
        return;
    }
    by_mod_id.entry(id).or_default().push(sha1.to_owned());
}

/// 读一个 jar 的元数据；任何异常都返回空结果（识别失败不影响主流程）。
pub fn read(jar: &Path) -> JarMeta {
    let data = match std::fs::read(jar) {
        Ok(d) => d,
        Err(_) => return JarMeta::default(),
    };
    read_bytes(&data)
}

/// 从 jar 字节读元数据（便于测试）。
pub fn read_bytes(data: &[u8]) -> JarMeta {
    let entries = match parse_central_directory(data) {
        Some(e) => e,
        None => return JarMeta::default(),
    };

    for name in ["fabric.mod.json", "quilt.mod.json"] {
        if let Some(meta) = read_fabric(&entries, data, name) {
            return meta;
        }
    }
    for name in ["META-INF/neoforge.mods.toml", "META-INF/mods.toml"] {
        if let Some(meta) = read_toml(&entries, data, name) {
            return meta;
        }
    }
    read_mcmod(&entries, data).unwrap_or_default()
}

// ---------- ZIP 中央目录解析 ----------

struct ZipEntry {
    name: String,
    method: u16,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

/// 找 EOCD（End Of Central Directory），返回 (中央目录起点, 条目数)。
fn find_eocd(data: &[u8]) -> Option<(usize, usize)> {
    if data.len() < 22 {
        return None;
    }
    let start = data.len().saturating_sub(65_557);
    let mut i = data.len() - 22;
    loop {
        if data[i] == 0x50 && data[i + 1] == 0x4b && data[i + 2] == 0x05 && data[i + 3] == 0x06 {
            let count = u16::from_le_bytes([data[i + 10], data[i + 11]]) as usize;
            let cd_offset =
                u32::from_le_bytes([data[i + 16], data[i + 17], data[i + 18], data[i + 19]])
                    as usize;
            return Some((cd_offset, count));
        }
        if i <= start {
            return None;
        }
        i -= 1;
    }
}

fn parse_central_directory(data: &[u8]) -> Option<Vec<ZipEntry>> {
    let (mut pos, count) = find_eocd(data)?;
    let mut out = Vec::with_capacity(count.min(4096));

    for _ in 0..count {
        if pos + 46 > data.len() {
            break;
        }
        if !(data[pos] == 0x50
            && data[pos + 1] == 0x4b
            && data[pos + 2] == 0x01
            && data[pos + 3] == 0x02)
        {
            break;
        }
        let method = u16::from_le_bytes([data[pos + 10], data[pos + 11]]);
        let compressed_size = u32::from_le_bytes([
            data[pos + 20],
            data[pos + 21],
            data[pos + 22],
            data[pos + 23],
        ]) as u64;
        let uncompressed_size = u32::from_le_bytes([
            data[pos + 24],
            data[pos + 25],
            data[pos + 26],
            data[pos + 27],
        ]) as u64;
        let name_len = u16::from_le_bytes([data[pos + 28], data[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([data[pos + 30], data[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([data[pos + 32], data[pos + 33]]) as usize;
        let local_header_offset = u32::from_le_bytes([
            data[pos + 42],
            data[pos + 43],
            data[pos + 44],
            data[pos + 45],
        ]) as u64;

        let name_start = pos + 46;
        if name_start + name_len > data.len() {
            break;
        }
        let name = String::from_utf8_lossy(&data[name_start..name_start + name_len]).to_string();

        out.push(ZipEntry {
            name,
            method,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });

        pos = name_start + name_len + extra_len + comment_len;
    }

    Some(out)
}

/// 读一个条目并解压（仅支持 stored=0 / deflate=8）。
fn read_entry(entries: &[ZipEntry], data: &[u8], name: &str) -> Option<Vec<u8>> {
    let entry = entries.iter().find(|e| e.name == name)?;
    if entry.uncompressed_size > MAX_META_BYTES {
        return None;
    }

    let lh = entry.local_header_offset as usize;
    if lh + 30 > data.len() {
        return None;
    }
    if !(data[lh] == 0x50 && data[lh + 1] == 0x4b && data[lh + 2] == 0x03 && data[lh + 3] == 0x04) {
        return None;
    }
    let name_len = u16::from_le_bytes([data[lh + 26], data[lh + 27]]) as usize;
    let extra_len = u16::from_le_bytes([data[lh + 28], data[lh + 29]]) as usize;
    let body_start = lh + 30 + name_len + extra_len;
    let body_end = body_start.checked_add(entry.compressed_size as usize)?;
    if body_end > data.len() {
        return None;
    }
    let body = &data[body_start..body_end];

    match entry.method {
        0 => Some(body.to_vec()),
        8 => {
            let mut out = Vec::new();
            let mut dec = flate2::read::DeflateDecoder::new(body);
            let mut buf = [0u8; 8192];
            loop {
                match dec.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        out.extend_from_slice(&buf[..n]);
                        if out.len() as u64 > MAX_META_BYTES {
                            return None;
                        }
                    }
                    Err(_) => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

// ---------- 各格式解析 ----------

fn read_fabric(entries: &[ZipEntry], data: &[u8], name: &str) -> Option<JarMeta> {
    let raw = read_entry(entries, data, name)?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let mut meta = JarMeta {
        kind: if name.starts_with("quilt") {
            "quilt"
        } else {
            "fabric"
        }
        .to_owned(),
        ..Default::default()
    };
    meta.mod_id = jstr(&v, "id");
    meta.name = jstr(&v, "name");
    meta.version = jstr(&v, "version");

    if let Some(ql) = v.get("quilt_loader") {
        if meta.name.is_empty() {
            if let Some(md) = ql.get("metadata") {
                meta.name = jstr(md, "name");
                if meta.version.is_empty() {
                    meta.version = jstr(md, "version");
                }
            }
        }
        if meta.mod_id.is_empty() {
            meta.mod_id = jstr(ql, "id");
        }
        let mut env = jstr(&v, "environment");
        if env.is_empty() {
            env = jstr(ql, "environment");
        }
        meta.environment = normalize_env(&env);
        collect_provides(v.get("provides"), &mut meta);
        collect_provides(ql.get("provides"), &mut meta);
        collect_fabric_depends(v.get("depends"), &mut meta);
        collect_quilt_depends(ql.get("depends"), &mut meta);
    } else {
        meta.environment = normalize_env(&jstr(&v, "environment"));
        collect_provides(v.get("provides"), &mut meta);
        collect_fabric_depends(v.get("depends"), &mut meta);
    }

    (!meta.is_empty()).then_some(meta)
}

/// TOML 子集解析：`[[mods]]` 与 `[[dependencies.*]]`（mandatory/type + side）。
fn read_toml(entries: &[ZipEntry], data: &[u8], name: &str) -> Option<JarMeta> {
    let raw = read_entry(entries, data, name)?;
    let text = String::from_utf8_lossy(&raw);
    let mut meta = JarMeta {
        kind: if name.contains("neoforge") {
            "neoforge"
        } else {
            "forge"
        }
        .to_owned(),
        ..Default::default()
    };

    let mut section = 0u8; // 0 none, 1 mods, 2 deps
    let mut triple: Option<String> = None;
    let mut dep_id = String::new();
    let mut dep_side = "BOTH".to_owned();
    let mut dep_type = String::new();
    let mut dep_mandatory: Option<bool> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(q) = &triple {
            if line.contains(q.as_str()) {
                triple = None;
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let header = strip_comment(line);
            let header = header.trim();
            if section == 2 {
                add_toml_dep(&mut meta, &dep_id, &dep_side, &dep_type, dep_mandatory);
            }
            dep_id.clear();
            dep_side = "BOTH".to_owned();
            dep_type.clear();
            dep_mandatory = None;
            if header == "[[mods]]" {
                section = 1;
            } else if header.starts_with("[[dependencies.") && header.ends_with("]]") {
                section = 2;
            } else {
                section = 0;
            }
            continue;
        }
        if section == 0 {
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        let key = line[..eq].trim();
        let raw_val = line[eq + 1..].trim();
        if let Some(q) = triple_quote_prefix(raw_val) {
            if !raw_val[3..].contains(q) {
                triple = Some(q.to_owned());
            }
            continue;
        }
        let val = unquote(&strip_comment(raw_val));
        if section == 1 {
            match key {
                "modId" if meta.mod_id.is_empty() => meta.mod_id = val,
                "displayName" if meta.name.is_empty() => meta.name = val,
                "version" if meta.version.is_empty() => meta.version = val,
                _ => {}
            }
        } else {
            match key {
                "modId" => dep_id = val,
                "side" => dep_side = val,
                "type" => dep_type = val,
                "mandatory" => dep_mandatory = Some(val.eq_ignore_ascii_case("true")),
                _ => {}
            }
        }
    }
    if section == 2 {
        add_toml_dep(&mut meta, &dep_id, &dep_side, &dep_type, dep_mandatory);
    }

    (!meta.is_empty()).then_some(meta)
}

fn triple_quote_prefix(raw: &str) -> Option<&'static str> {
    if raw.starts_with("'''") {
        Some("'''")
    } else if raw.starts_with("\"\"\"") {
        Some("\"\"\"")
    } else {
        None
    }
}

fn add_toml_dep(meta: &mut JarMeta, id: &str, side: &str, kind: &str, mandatory: Option<bool>) {
    if id.is_empty() || side.eq_ignore_ascii_case("SERVER") {
        return;
    }
    let required = if !kind.is_empty() {
        kind.eq_ignore_ascii_case("required")
    } else {
        mandatory.unwrap_or(true)
    };
    if required {
        add_dep(meta, id);
    }
}

/// mcmod.info：数组或 `{"modList": [...]}`，字段 modid/name/version（含旧版依赖）。
fn read_mcmod(entries: &[ZipEntry], data: &[u8]) -> Option<JarMeta> {
    let raw = read_entry(entries, data, "mcmod.info")?;
    let v: serde_json::Value = serde_json::from_slice(&raw).ok()?;

    let mod_obj = if let Some(arr) = v.as_array() {
        arr.first()
    } else {
        let root = v.as_object()?;
        match root.get("modList").and_then(|x| x.as_array()) {
            Some(arr) => arr.first(),
            None => Some(&v),
        }
    }?;

    let mut meta = JarMeta {
        kind: "mcmod".to_owned(),
        ..Default::default()
    };
    meta.mod_id = jstr(mod_obj, "modid");
    meta.name = jstr(mod_obj, "name");
    meta.version = jstr(mod_obj, "version");
    if mod_obj
        .get("clientSideOnly")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
    {
        meta.environment = "client".to_owned();
    }
    if let Some(deps) = mod_obj.get("dependencies").and_then(|x| x.as_array()) {
        for item in deps {
            if let Some(text) = item.as_str() {
                add_old_dep(&mut meta, text);
            }
        }
    }

    (!meta.is_empty()).then_some(meta)
}

fn add_old_dep(meta: &mut JarMeta, raw: &str) {
    let s = raw.trim();
    if s.is_empty() {
        return;
    }
    let low = s.to_lowercase();
    if low.starts_with("after:") || low.starts_with("before:") {
        return;
    }
    let s = if low.starts_with("required-after:")
        || low.starts_with("required-before:")
        || low.starts_with("required:")
    {
        match s.find(':') {
            Some(i) => &s[i + 1..],
            None => s,
        }
    } else {
        s
    };
    let cut = s.find(['@', '[', '(', ' ', '\t']).unwrap_or(s.len());
    add_dep(meta, &s[..cut]);
}

fn normalize_env(raw: &str) -> String {
    let s = raw.trim().to_lowercase();
    if s == "client" || s == "server" {
        s
    } else {
        "*".to_owned()
    }
}

fn collect_provides(el: Option<&serde_json::Value>, meta: &mut JarMeta) {
    let Some(arr) = el.and_then(|x| x.as_array()) else {
        return;
    };
    for item in arr {
        if let Some(text) = item.as_str() {
            add_provide(meta, text);
        } else if item.is_object() {
            add_provide(meta, &jstr(item, "id"));
        }
    }
}

fn collect_fabric_depends(el: Option<&serde_json::Value>, meta: &mut JarMeta) {
    let Some(obj) = el.and_then(|x| x.as_object()) else {
        return;
    };
    for key in obj.keys() {
        add_dep(meta, key);
    }
}

fn collect_quilt_depends(el: Option<&serde_json::Value>, meta: &mut JarMeta) {
    let Some(arr) = el.and_then(|x| x.as_array()) else {
        return;
    };
    for item in arr {
        if let Some(text) = item.as_str() {
            add_dep(meta, text);
        } else if item.is_object() {
            if item
                .get("optional")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            add_dep(meta, &jstr(item, "id"));
        }
    }
}

fn add_dep(meta: &mut JarMeta, raw: &str) {
    let id = raw.trim().to_lowercase();
    if id.is_empty() || PLATFORM_IDS.contains(&id.as_str()) || meta.depends.contains(&id) {
        return;
    }
    meta.depends.push(id);
}

fn add_provide(meta: &mut JarMeta, raw: &str) {
    let id = raw.trim().to_lowercase();
    if id.is_empty() || meta.provides.contains(&id) {
        return;
    }
    meta.provides.push(id);
}

/// 去掉 TOML 行尾注释（引号内的 # 保留）。
fn strip_comment(v: &str) -> String {
    let bytes = v.as_bytes();
    let mut quote: u8 = 0;
    for (i, &c) in bytes.iter().enumerate() {
        if quote != 0 {
            if c == quote && (i == 0 || bytes[i - 1] != b'\\') {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'#' {
            return v[..i].trim().to_owned();
        }
    }
    v.to_owned()
}

/// 去掉 TOML 值的引号（支持单双引号）。
fn unquote(v: &str) -> String {
    let bytes = v.as_bytes();
    if bytes.len() >= 2 {
        let (c0, c1) = (bytes[0], bytes[bytes.len() - 1]);
        if (c0 == b'"' && c1 == b'"') || (c0 == b'\'' && c1 == b'\'') {
            return v[1..v.len() - 1].to_owned();
        }
    }
    v.to_owned()
}

fn jstr(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_owned()
}
