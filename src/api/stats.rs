use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use axum::{Json, extract::Query, extract::State};
use serde::Serialize;

use super::openapi::{IntoRouter, ToSchema, http::get, routes};
use super::{ServeState, StatefulRouter};

pub fn routes() -> StatefulRouter {
    let mut router = routes![stats].into_router();
    router = router.merge(routes![top_domains].into_router());
    router = router.merge(routes![clients].into_router());
    router = router.merge(routes![query_types].into_router());
    router
}

#[derive(Debug, Clone, Serialize, ToSchema)]
struct DnsStats {
    uptime_secs: u64,
    active_queries: usize,
    cache_size: usize,
    cache_hits: u64,
    cache_query_hits: u64,
    total_queries: u64,
    bg_total_queries: u64,
    cache_hit_rate: f64,
    avg_query_time_ms: f64,
    cache_hit_avg_query_time_ms: f64,
    cache_miss_avg_query_time_ms: f64,
    cache_hit_queries: u64,
    cache_miss_queries: u64,
    bg_avg_query_time_ms: f64,
    version: &'static str,
    history: Vec<crate::app::StatsSnapshot>,
}

#[get("/stats", tag = "Stats")]
async fn stats(State(state): State<Arc<ServeState>>) -> Json<DnsStats> {
    let app = &state.app;
    // 命中口径统一：对外一律用 App.cache_hit_queries()（前台、自启动累加、reload 不清零），
    // 与分母 total_queries 同口径。此前用缓存层 query_hits，reload 后缓存重建会归零，
    // 导致命中率骤降且趋势图出现假象。缓存层 query_hits 仍保留供内部统计，但不对外暴露。
    let cache_size = if let Some(c) = app.cache().await {
        c.entry_count().await
    } else {
        0
    };
    let cache_hits = app.cache_hit_queries();
    let cache_query_hits = cache_hits;

    let total_queries = app.total_queries();
    let bg_total_queries = app.bg_total_queries();
    let cache_hit_rate = if total_queries > 0 {
        (cache_query_hits as f64 / total_queries as f64 * 100.0).min(100.0)
    } else {
        0.0
    };
    let avg_query_time_ms = app.avg_query_time_ms();
    let cache_hit_avg_query_time_ms = app.cache_hit_avg_query_time_ms();
    let cache_miss_avg_query_time_ms = app.cache_miss_avg_query_time_ms();
    let cache_hit_queries = app.cache_hit_queries();
    let cache_miss_queries = app.cache_miss_queries();
    let bg_avg_query_time_ms = app.bg_avg_query_time_ms();

    // 快照由 App 的后台定时器每 10s 采样一次；GET 只读，不再有写副作用。
    let history = app.stats_history().await;

    Json(DnsStats {
        uptime_secs: app.uptime().as_secs(),
        active_queries: app.active_queries(),
        cache_size,
        cache_hits,
        cache_query_hits,
        total_queries,
        bg_total_queries,
        cache_hit_rate,
        avg_query_time_ms,
        cache_hit_avg_query_time_ms,
        cache_miss_avg_query_time_ms,
        cache_hit_queries,
        cache_miss_queries,
        bg_avg_query_time_ms,
        version: crate::BUILD_VERSION,
        history,
    })
}

/// 名称 + 计数（及平均耗时），用于热门域名 / 客户端等排行。
#[derive(Debug, Clone, Serialize, ToSchema)]
struct NameCount {
    name: String,
    count: u64,
    avg_time_ms: f64,
}

#[derive(serde::Deserialize)]
struct RankParams {
    limit: Option<usize>,
}

/// 查询日志里的域名通常带末尾点（DNS 规范形式），统计时去掉，
/// 否则 `example.com` 与 `example.com.` 会被拆成两个排行项。
pub(crate) fn domain_key(domain: &str) -> String {
    let domain = domain.trim_end_matches('.');
    if domain.is_empty() {
        ".".to_string()
    } else {
        domain.to_string()
    }
}

/// 客户端统计按 IP 聚合，不按 `IP:端口` 拆分；同一客户端换源端口不应
/// 在排行榜里出现多次。IPv4 映射的 IPv6 地址（`::ffff:127.0.0.1`）归并到
/// IPv4，否则同一台机器会因监听协议不同被拆成两条。非 SocketAddr 文本原样保留。
pub(crate) fn client_key(client: &str) -> String {
    client
        .parse::<std::net::SocketAddr>()
        .map(|addr| addr.ip().to_canonical().to_string())
        .unwrap_or_else(|_| client.to_string())
}

/// 从 WebUI 查询日志环形缓冲聚合统计（最近 N 条，内存非持久化）。
fn aggregate(
    ring: &Arc<Mutex<VecDeque<crate::dns_mw_audit::QueryLogEntry>>>,
    classify: impl Fn(&crate::dns_mw_audit::QueryLogEntry) -> Option<String>,
) -> Vec<NameCount> {
    let q = ring.lock();
    let mut map: HashMap<String, (u64, f64)> = HashMap::new();
    for e in q.iter() {
        if let Some(key) = classify(e) {
            let entry = map.entry(key).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += e.elapsed_ms;
        }
    }
    let mut v: Vec<NameCount> = map
        .into_iter()
        .map(|(name, (count, total))| NameCount {
            name,
            count,
            avg_time_ms: if count > 0 { total / count as f64 } else { 0.0 },
        })
        .collect();
    v.sort_by(|a, b| {
        b.count.cmp(&a.count).then(
            b.avg_time_ms
                .partial_cmp(&a.avg_time_ms)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    v
}

#[get("/stats/top-domains", tag = "Stats")]
async fn top_domains(
    State(state): State<Arc<ServeState>>,
    Query(params): Query<RankParams>,
) -> Json<Vec<NameCount>> {
    let ring = state.app.query_log();
    let mut v = aggregate(&ring, |e| Some(domain_key(&e.domain)));
    let limit = params.limit.unwrap_or(10).clamp(1, 100);
    v.truncate(limit);
    Json(v)
}

#[get("/stats/clients", tag = "Stats")]
async fn clients(
    State(state): State<Arc<ServeState>>,
    Query(params): Query<RankParams>,
) -> Json<Vec<NameCount>> {
    let ring = state.app.query_log();
    let mut v = aggregate(&ring, |e| Some(client_key(&e.client)));
    let limit = params.limit.unwrap_or(10).clamp(1, 100);
    v.truncate(limit);
    Json(v)
}

#[get("/stats/query-types", tag = "Stats")]
async fn query_types(State(state): State<Arc<ServeState>>) -> Json<Vec<NameCount>> {
    let ring = state.app.query_log();
    let v = aggregate(&ring, |e| Some(e.query_type.to_string()));
    Json(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns_mw_audit::QueryLogEntry;
    use crate::libdns::proto::rr::RecordType;

    fn entry(domain: &str, client: &str, query_type: &str, elapsed_ms: f64) -> QueryLogEntry {
        QueryLogEntry {
            time: chrono::Local::now(),
            client: client.to_string(),
            domain: domain.to_string(),
            query_type: query_type.parse().unwrap(),
            elapsed_ms,
            result: true,
            speed_ms: None,
            source: "test".into(),
            blocked: false,
        }
    }

    #[test]
    fn test_aggregate_counts_and_sorts_by_count_then_latency() {
        let ring = Arc::new(Mutex::new(VecDeque::from([
            entry("a.com", "192.0.2.1", "A", 10.0),
            entry("b.com", "192.0.2.2", "A", 99.0),
            entry("a.com", "192.0.2.1", "A", 30.0),
        ])));

        let ranked = aggregate(&ring, |e| Some(e.domain.clone()));
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].name, "a.com");
        assert_eq!(ranked[0].count, 2);
        assert_eq!(ranked[0].avg_time_ms, 20.0);
        assert_eq!(ranked[1].name, "b.com");
        assert_eq!(ranked[1].count, 1);

        // 数量相同时按平均耗时降序，保证排行榜稳定可解释
        let ring = Arc::new(Mutex::new(VecDeque::from([
            entry("fast.com", "c1", "A", 1.0),
            entry("slow.com", "c2", "A", 50.0),
        ])));
        let ranked = aggregate(&ring, |e| Some(e.domain.clone()));
        assert_eq!(ranked[0].name, "slow.com");
        assert_eq!(ranked[1].name, "fast.com");
    }

    #[test]
    fn test_aggregate_skips_unclassified_and_handles_empty_ring() {
        let ring = Arc::new(Mutex::new(VecDeque::from([
            entry("skip.com", "c1", "A", 1.0),
            entry("keep.com", "c2", "AAAA", 2.0),
        ])));
        let ranked = aggregate(&ring, |e| {
            (e.query_type == RecordType::AAAA).then(|| e.domain.clone())
        });
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].name, "keep.com");
        assert_eq!(ranked[0].count, 1);
        assert_eq!(ranked[0].avg_time_ms, 2.0);

        let empty = Arc::new(Mutex::new(VecDeque::new()));
        assert!(aggregate(&empty, |e| Some(e.domain.clone())).is_empty());
    }

    #[test]
    fn test_domain_key_strips_trailing_dot_without_turning_root_into_empty() {
        assert_eq!(domain_key("8le8le.com."), "8le8le.com");
        assert_eq!(domain_key("8le8le.com"), "8le8le.com");
        assert_eq!(domain_key("."), ".");
    }

    #[test]
    fn test_client_key_groups_by_ip_not_ephemeral_port() {
        assert_eq!(client_key("127.0.0.1:43319"), "127.0.0.1");
        assert_eq!(client_key("127.0.0.1:21409"), "127.0.0.1");
        assert_eq!(client_key("[::ffff:127.0.0.1]:62713"), "127.0.0.1");
        assert_eq!(client_key("[::1]:62713"), "::1");
        assert_eq!(client_key("not-a-socket"), "not-a-socket");
    }

    #[test]
    fn test_aggregate_merges_dotted_domains_and_client_ports() {
        let ring = Arc::new(Mutex::new(VecDeque::from([
            entry("8le8le.com.", "127.0.0.1:1000", "A", 0.0),
            entry("8le8le.com", "127.0.0.1:2000", "A", 0.0),
            entry("8le8le.com.", "[::ffff:127.0.0.1]:3000", "A", 0.0),
        ])));

        let domains = aggregate(&ring, |e| Some(domain_key(&e.domain)));
        assert_eq!(domains.len(), 1);
        assert_eq!(domains[0].name, "8le8le.com");
        assert_eq!(domains[0].count, 3);

        let clients = aggregate(&ring, |e| Some(client_key(&e.client)));
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].name, "127.0.0.1");
        assert_eq!(clients[0].count, 3);
    }
}
