//! 本地 jar 元数据识别（对齐 Java 侧 `ModJarMeta`）。
//!
//! 只读 jar 内的元数据文件，不联网、不引入 zip crate：
//! 手写最小 ZIP 中央目录解析 + flate2 解压，够读
//! `fabric.mod.json` / `quilt.mod.json` / `META-INF/*.toml` / `mcmod.info`。
//!
//! 识别出的 mod id/名称用于 MR 搜索前缩小范围，避免只靠文件名瞎猜。

use std::io::Read;
use std::path::Path;

/// 单个元数据文件读取上限（防 zip 炸弹）。
const MAX_META_BYTES: u64 = 512 * 1024;

/// 识别结果；字段全空表示没认出来。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JarMeta {
    pub mod_id: String,
    pub name: String,
    pub version: String,
    /// 来源：fabric / quilt / neoforge / forge / mcmod。
    pub kind: String,
}

impl JarMeta {
    pub fn is_empty(&self) -> bool {
        self.mod_id.is_empty() && self.name.is_empty()
    }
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

    if meta.name.is_empty() {
        if let Some(ql) = v.get("quilt_loader") {
            meta.mod_id = if meta.mod_id.is_empty() {
                jstr(ql, "id")
            } else {
                meta.mod_id.clone()
            };
            if let Some(md) = ql.get("metadata") {
                meta.name = jstr(md, "name");
                if meta.version.is_empty() {
                    meta.version = jstr(md, "version");
                }
            }
        }
    }

    (!meta.is_empty()).then_some(meta)
}

/// TOML 子集解析：只取第一个 `[[mods]]` 段里的 modId / displayName / version。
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

    let mut in_mods = false;
    let mut got_first = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_mods = line == "[[mods]]";
            if !in_mods && got_first {
                break;
            }
            continue;
        }
        if !in_mods {
            continue;
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        let key = line[..eq].trim();
        let val = unquote(line[eq + 1..].trim());
        match key {
            "modId" if meta.mod_id.is_empty() => {
                meta.mod_id = val;
                got_first = true;
            }
            "displayName" if meta.name.is_empty() => meta.name = val,
            "version" if meta.version.is_empty() => meta.version = val,
            _ => {}
        }
    }

    (!meta.is_empty()).then_some(meta)
}

/// mcmod.info：数组或 `{"modList": [...]}`，字段 modid/name/version。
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

    (!meta.is_empty()).then_some(meta)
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
