//! 中继节点预热：只拉列表并探测，不 allocate。
//!
//! 会话开打即后台刷新，20s 一拍；单任务不重叠，会话结束取消。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::api::ApiClient;
use crate::protocol::turn_client::{
    turn_cached_probe_results, turn_fetch_node_list_refresh, turn_probe_nodes,
    turn_store_probe_results,
};

use super::lock;

/// 预热刷新周期。
pub const PREWARM_INTERVAL: Duration = Duration::from_secs(20);
const PREWARM_CHECK: Duration = Duration::from_millis(200);

struct Handle {
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

static PREWARM: Mutex<Option<Handle>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 开预热（重复调用替换旧任务）。
pub fn start(api: ApiClient, base: String) {
    if base.is_empty() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    let generation = GENERATION.fetch_add(1, SeqCst) + 1;
    let flag = stop.clone();
    let task = handle.spawn(async move {
        loop {
            if flag.load(SeqCst) || GENERATION.load(SeqCst) != generation {
                return;
            }
            if let Ok(nodes) = turn_fetch_node_list_refresh(&api, &base).await {
                if !nodes.is_empty() {
                    let probed = turn_probe_nodes(&nodes).await;
                    if !probed.is_empty()
                        && !flag.load(SeqCst)
                        && GENERATION.load(SeqCst) == generation
                    {
                        turn_store_probe_results(&base, &probed);
                    }
                }
            }
            let ticks = PREWARM_INTERVAL.as_millis() / PREWARM_CHECK.as_millis();
            for _ in 0..ticks {
                tokio::time::sleep(PREWARM_CHECK).await;
                if flag.load(SeqCst) || GENERATION.load(SeqCst) != generation {
                    return;
                }
            }
        }
    });
    let previous = lock(&PREWARM).replace(Handle { stop, task });
    if let Some(previous) = previous {
        previous.stop.store(true, SeqCst);
        previous.task.abort();
    }
}

/// 停预热（会话结束调用，幂等）。
pub fn stop() {
    GENERATION.fetch_add(1, SeqCst);
    if let Some(handle) = lock(&PREWARM).take() {
        handle.stop.store(true, SeqCst);
        handle.task.abort();
    }
}

pub fn cached(base: &str) -> bool {
    turn_cached_probe_results(base).is_some()
}
