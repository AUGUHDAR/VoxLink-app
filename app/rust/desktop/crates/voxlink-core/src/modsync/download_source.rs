//! 下载源候选与测速池（对齐 Java 侧 `ModDownloadSource`）。
//!
//! 候选顺序：TURN 额外源 → MCIM 镜像 → 同对象另一 CF CDN 域名 → 原始地址。
//! 测速池按「响应头耗时 + 预估传输耗时 + 失败罚时」排序，每个源先试两次再择优。
//! 池的作用域是单次批量下载，不跨会话持久化。

use std::collections::HashMap;
use std::sync::Mutex;

use crate::modsync::download::mirror_download_url;

/// MCIM 镜像前缀（与 download.rs 的常量保持一致）。
pub const MIRROR_PREFIX: &str = "https://mod.mcimirror.top";

const EDGE_CDN: &str = "edge.forgecdn.net";
const MEDIAFILEZ_CDN: &str = "mediafilez.forgecdn.net";
const MEDIA_CDN: &str = "media.forgecdn.net";

/// 每源初始试测次数（试满后按实测速率排序）。
const TRIALS_PER_SOURCE: u32 = 2;
/// 失败罚时：一次失败按 15 秒成本计入排序。
const FAILURE_PENALTY_MS: f64 = 15_000.0;
/// 无样本时的默认响应头耗时估计。
const DEFAULT_HEADER_MS: f64 = 2_500.0;

/// 为一个下载地址构建候选列表（去重、镜像优先）。
///
/// `extra` 是调用方提供的额外源（如 TURN 中转地址），优先级最高。
pub fn candidates(url: &str, use_mirror: bool, extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |candidate: String| {
        if !candidate.is_empty() && !out.contains(&candidate) {
            out.push(candidate);
        }
    };

    for e in extra {
        push(e.clone());
    }

    if url.is_empty() {
        return out;
    }

    if use_mirror {
        let mirrored = mirror_download_url(url, Some(MIRROR_PREFIX));
        if mirrored != url {
            push(mirrored);
        }
    }

    // CF CDN 双域名：同一不可变对象，绕过单边缘节点的重定向缓存
    if let Ok(parsed) = reqwest::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            let host = host.to_ascii_lowercase();
            if host == EDGE_CDN || host == MEDIAFILEZ_CDN {
                let alt = if host == EDGE_CDN {
                    MEDIAFILEZ_CDN
                } else {
                    EDGE_CDN
                };
                if let Some(swapped) = swap_host(url, alt) {
                    push(swapped);
                }
            }
        }
    }

    push(url.to_owned());

    // media.forgecdn.net 也指向同一对象，作为最后兜底
    if let Ok(parsed) = reqwest::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            let host = host.to_ascii_lowercase();
            if host == EDGE_CDN || host == MEDIAFILEZ_CDN {
                if let Some(swapped) = swap_host(url, MEDIA_CDN) {
                    push(swapped);
                }
            }
        }
    }

    out
}

fn swap_host(url: &str, new_host: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let mut out = format!("https://{new_host}{}", parsed.path());
    if let Some(query) = parsed.query() {
        out.push('?');
        out.push_str(query);
    }
    Some(out)
}

/// 单源观测样本。
#[derive(Default, Clone)]
struct Sample {
    trials: u32,
    samples: u32,
    headers_ms: f64,
    bytes_per_ms: f64,
    failures: u32,
}

impl Sample {
    fn cost(&self, size: u64) -> f64 {
        if self.samples > 0 {
            self.headers_ms
                + size as f64 / self.bytes_per_ms.max(1.0)
                + self.failures as f64 * FAILURE_PENALTY_MS
        } else {
            DEFAULT_HEADER_MS + self.failures as f64 * FAILURE_PENALTY_MS
        }
    }
}

/// 一次批量下载共用的源测速池。线程安全。
#[derive(Default)]
pub struct SourcePool {
    samples: Mutex<HashMap<String, Sample>>,
}

impl SourcePool {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按 origin+路径前缀分桶：同一镜像的不同路径可能落到不同后端。
    fn key(url: &str) -> String {
        match reqwest::Url::parse(url) {
            Ok(parsed) => {
                let origin = format!(
                    "{}://{}",
                    parsed.scheme(),
                    parsed.host_str().unwrap_or_default()
                );
                let path = parsed.path();
                if path.starts_with("/assets/") {
                    format!("{origin}/assets")
                } else if path.starts_with("/maven/") {
                    format!("{origin}/maven")
                } else if path.starts_with("/data/") {
                    format!("{origin}/data")
                } else {
                    origin
                }
            }
            Err(_) => url.to_owned(),
        }
    }

    /// 按预测成本排序；未试满的源优先（保证每个源都被真实测过）。
    pub fn order(&self, urls: &[String], size: u64) -> Vec<String> {
        if urls.len() < 2 {
            return urls.to_vec();
        }

        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        let sample_of = |key: &str| -> Sample { guard.get(key).cloned().unwrap_or_default() };

        let trial = urls
            .iter()
            .find(|u| {
                let s = sample_of(&Self::key(u));
                s.trials < TRIALS_PER_SOURCE && s.failures == 0
            })
            .cloned();

        let mut sorted: Vec<String> = urls.to_vec();
        sorted.sort_by(|a, b| {
            let at = trial.as_deref() == Some(a.as_str());
            let bt = trial.as_deref() == Some(b.as_str());
            if at != bt {
                return if at {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
            }
            let ca = sample_of(&Self::key(a)).cost(size);
            let cb = sample_of(&Self::key(b)).cost(size);
            ca.partial_cmp(&cb).unwrap_or(std::cmp::Ordering::Equal)
        });

        if let Some(t) = trial {
            guard.entry(Self::key(&t)).or_default().trials += 1;
        }

        sorted
    }

    /// 记录一次成功传输的实测值（指数平滑，首次直接取值）。
    pub fn observe(&self, url: &str, headers_ms: u64, body_ms: u64, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        let sample = guard.entry(Self::key(url)).or_default();
        let weight = if sample.samples == 0 { 1.0 } else { 0.25 };
        let headers = headers_ms.max(1) as f64;
        let rate = bytes as f64 / body_ms.max(1) as f64;
        sample.headers_ms += (headers - sample.headers_ms) * weight;
        sample.bytes_per_ms += (rate - sample.bytes_per_ms) * weight;
        sample.samples += 1;
        sample.failures = sample.failures.saturating_sub(1);
    }

    /// 记录一次失败（最多累计 4 次罚时）。
    pub fn fail(&self, url: &str) {
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        let sample = guard.entry(Self::key(url)).or_default();
        sample.failures = (sample.failures + 1).min(4);
    }

    /// 该源是否已被判定为不可用（连续多次失败）。
    pub fn is_dead(&self, url: &str) -> bool {
        let guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&Self::key(url))
            .map(|s| s.failures >= 4)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_precedes_origin() {
        let url = "https://cdn.modrinth.com/data/AAAA/versions/1/mod.jar";
        let list = candidates(url, true, &[]);
        assert!(list[0].starts_with(MIRROR_PREFIX));
        assert!(list.contains(&url.to_owned()));
    }

    #[test]
    fn cf_cdn_dual_host_is_added() {
        let url = "https://edge.forgecdn.net/files/1/2/mod.jar";
        let list = candidates(url, false, &[]);
        assert!(list.iter().any(|u| u.contains(MEDIAFILEZ_CDN)));
        assert!(list.iter().all(|u| !u.starts_with(MIRROR_PREFIX)));
    }

    #[test]
    fn extra_sources_come_first() {
        let url = "https://cdn.modrinth.com/data/x/y/mod.jar";
        let extra = vec!["http://127.0.0.1:37000/mods/abc".to_owned()];
        let list = candidates(url, true, &extra);
        assert_eq!(list[0], "http://127.0.0.1:37000/mods/abc");
    }

    #[test]
    fn unknown_host_is_not_rewritten() {
        let url = "https://example.com/a.jar";
        let list = candidates(url, true, &[]);
        assert_eq!(list, vec![url.to_owned()]);
    }

    #[test]
    fn pool_prefers_untrialed_source() {
        let pool = SourcePool::new();
        let a = "https://a.example/x.jar".to_owned();
        let b = "https://b.example/x.jar".to_owned();
        // 让 a 有两次失败样本（成本远高于默认 2500ms），b 从未试过
        pool.fail(&a);
        pool.fail(&a);
        let ordered = pool.order(&[a.clone(), b.clone()], 1024);
        assert_eq!(ordered[0], b, "未试过的源应优先于已失败过的源");
    }

    #[test]
    fn pool_marks_dead_after_failures() {
        let pool = SourcePool::new();
        let url = "https://dead.example/x.jar";
        for _ in 0..4 {
            pool.fail(url);
        }
        assert!(pool.is_dead(url));
    }
}
