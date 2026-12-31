use parking_lot::Mutex as StdMutex;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::DerefMut,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, RwLock, Semaphore},
    task::JoinSet,
};

use crate::{
    config::{DomainSetHttpProvider, DomainSetProvider, ServerOpts},
    dns::{DnsRequest, DnsResponse, SerialMessage},
    dns_client::DnsClient,
    dns_conf::RuntimeConfig,
    dns_mw::{DnsMiddlewareBuilder, DnsMiddlewareHandler},
    dns_mw_audit::{QUERY_LOG_MAX, QueryLogEntry},
    dns_mw_cache::{DnsCache, persist_entries_to},
    log,
    server::{DnsHandle, IncomingDnsRequest, ServerHandle, refused_response},
    third_ext::FutureJoinAllExt as _,
};

#[derive(Clone)]
pub struct App(Arc<AppState>);

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct StatsSnapshot {
    pub timestamp: u64,
    pub total_queries: u64,
    pub cache_hits: u64,
    /// 采样间隔内的前台查询量；首个点无上一个采样基线，记为 0。
    pub interval_queries: u64,
    /// 采样间隔内的综合平均查询耗时（毫秒）。
    /// 用间隔值而非累计平均：累计平均随查询量增大趋平，无法呈现超时尖峰。
    pub avg_query_time_ms: f64,
    /// 采样间隔内的上游（缓存未命中）平均查询耗时（毫秒），反映上游质量。
    pub cache_miss_avg_query_time_ms: f64,
}

/// 采样间隔超过此秒数时视为会话中断（面板关闭期间无采样），该点不承载
/// 间隔统计意义：否则 7 小时未开面板后首帧会出现数万查询量的假尖峰。
const INTERVAL_STATS_MAX_GAP_SECS: u64 = 300;

/// 统计快照的固定采样间隔（秒）。120 个点覆盖约 20 分钟。
const STATS_SAMPLE_INTERVAL_SECS: u64 = 10;

fn compute_interval_queries(
    cur_queries: u64,
    prev_queries: u64,
    elapsed_secs: u64,
    has_previous: bool,
) -> u64 {
    if !has_previous || elapsed_secs > INTERVAL_STATS_MAX_GAP_SECS {
        0
    } else {
        cur_queries.saturating_sub(prev_queries)
    }
}

/// 由相邻两次快照的累计计数/累计耗时算出间隔平均耗时（毫秒）。
/// 累计值做差用 saturating_sub 防御计数回退；无查询样本或间隔过长时返回 0。
fn compute_interval_avg_ms(
    cur_queries: u64,
    cur_ns: u64,
    prev_queries: u64,
    prev_ns: u64,
    elapsed_secs: u64,
) -> f64 {
    if elapsed_secs > INTERVAL_STATS_MAX_GAP_SECS {
        return 0.0;
    }
    let queries = cur_queries.saturating_sub(prev_queries);
    if queries == 0 {
        return 0.0;
    }
    cur_ns.saturating_sub(prev_ns) as f64 / queries as f64 / 1_000_000.0
}

/// 环形历史容量：120 点 × 10s ≈ 20 分钟。
const STATS_HISTORY_CAP: usize = 120;

/// 把快照追加进环形历史：同一秒只保留一个点（后台定时采样与手动触发可能落在同一秒），
/// 超过容量时丢弃最早的点。
fn push_stats_snapshot(history: &mut Vec<StatsSnapshot>, snapshot: StatsSnapshot) {
    if history
        .last()
        .is_some_and(|last| last.timestamp == snapshot.timestamp)
    {
        return;
    }
    history.push(snapshot);
    if history.len() > STATS_HISTORY_CAP {
        history.remove(0);
    }
}

impl App {
    fn new(cfg: Arc<RuntimeConfig>) -> (IncomingDnsRequest, Self) {
        let handler = DnsMiddlewareBuilder::new().build(cfg.clone());

        let (rx, dns_handle) = DnsHandle::new();

        (
            rx,
            Self(
                AppState {
                    dns_handle,
                    cfg: RwLock::new(cfg),
                    mw_handler: RwLock::new(Arc::new(handler)),
                    listeners: Default::default(),
                    cache: RwLock::const_new(None),
                    uptime: Instant::now(),
                    loaded_at: RwLock::const_new(Instant::now()),
                    active_queries: Default::default(),
                    total_queries: AtomicU64::new(0),
                    total_query_time_ns: AtomicU64::new(0),
                    cache_hit_queries: AtomicU64::new(0),
                    cache_hit_query_time_ns: AtomicU64::new(0),
                    cache_miss_queries: AtomicU64::new(0),
                    cache_miss_query_time_ns: AtomicU64::new(0),
                    bg_total_queries: AtomicU64::new(0),
                    bg_total_query_time_ns: AtomicU64::new(0),
                    blocked_queries: Arc::new(AtomicU64::new(0)),
                    stats_history: Mutex::const_new(Vec::new()),
                    // 上次快照的累计计数/耗时，用于对当前累计值做差得到间隔耗时。
                    last_snapshot_total_queries: AtomicU64::new(0),
                    last_snapshot_total_query_time_ns: AtomicU64::new(0),
                    last_snapshot_miss_queries: AtomicU64::new(0),
                    last_snapshot_miss_query_time_ns: AtomicU64::new(0),
                    dns_client: RwLock::new(None),
                    query_log: Arc::new(StdMutex::new(VecDeque::with_capacity(QUERY_LOG_MAX))),
                    guard: AppGuard,
                }
                .into(),
            ),
        )
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(cfg: Arc<RuntimeConfig>) -> (IncomingDnsRequest, Self) {
        Self::new(cfg)
    }

    pub async fn cache(&self) -> Option<Arc<DnsCache>> {
        self.cache.read().await.clone()
    }

    pub async fn cfg(&self) -> Arc<RuntimeConfig> {
        self.cfg.read().await.clone()
    }

    /// 运行期上游客户端句柄（用于 WebUI 上游统计）。重载配置后更新。
    pub async fn dns_client(&self) -> Option<Arc<DnsClient>> {
        self.dns_client.read().await.clone()
    }

    /// WebUI 查询日志环形缓冲（内存，非持久化）。
    pub fn query_log(&self) -> Arc<StdMutex<VecDeque<QueryLogEntry>>> {
        self.query_log.clone()
    }

    pub async fn reload(&self) -> anyhow::Result<()> {
        log::info!("reloading configuration...");
        let cfg = self.cfg().await;
        // reload_new 含同步文件 IO 与订阅 HTTP 下载（单 URL 最长 30s），
        // 直接 await 会占死 async worker（HTTP runtime 仅 2 线程，两个并发
        // 保存即冻结整个 WebUI），移到阻塞线程池执行
        let cfg = tokio::task::spawn_blocking(move || cfg.reload_new()).await??;
        *self.cfg.write().await = cfg;
        self.update_middleware_handler().await;
        self.update_listeners().await;
        *self.loaded_at.write().await = Instant::now();
        log::info!("configuration reloaded");
        Ok(())
    }

    pub async fn loaded_at(&self) -> Duration {
        let now = Instant::now();
        now.duration_since(*self.loaded_at.read().await)
    }

    pub fn uptime(&self) -> Duration {
        let now = Instant::now();
        now.duration_since(self.uptime)
    }

    pub fn active_queries(&self) -> usize {
        self.active_queries.load(Ordering::Relaxed)
    }

    pub fn total_queries(&self) -> u64 {
        self.total_queries.load(Ordering::Relaxed)
    }

    pub fn avg_query_time_ms(&self) -> f64 {
        let total = self.total_queries.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        let time_ns = self.total_query_time_ns.load(Ordering::Relaxed);
        time_ns as f64 / total as f64 / 1_000_000.0
    }

    /// 缓存命中查询的平均耗时（毫秒）
    pub fn cache_hit_avg_query_time_ms(&self) -> f64 {
        let hits = self.cache_hit_queries.load(Ordering::Relaxed);
        if hits == 0 {
            return 0.0;
        }
        let time_ns = self.cache_hit_query_time_ns.load(Ordering::Relaxed);
        time_ns as f64 / hits as f64 / 1_000_000.0
    }

    /// 缓存未命中查询的平均耗时（毫秒），反映真实上游查询性能
    pub fn cache_miss_avg_query_time_ms(&self) -> f64 {
        let misses = self.cache_miss_queries.load(Ordering::Relaxed);
        if misses == 0 {
            return 0.0;
        }
        let time_ns = self.cache_miss_query_time_ns.load(Ordering::Relaxed);
        time_ns as f64 / misses as f64 / 1_000_000.0
    }

    /// 缓存命中查询总数
    pub fn cache_hit_queries(&self) -> u64 {
        self.cache_hit_queries.load(Ordering::Relaxed)
    }

    /// 缓存未命中查询总数
    pub fn cache_miss_queries(&self) -> u64 {
        self.cache_miss_queries.load(Ordering::Relaxed)
    }

    pub fn bg_total_queries(&self) -> u64 {
        self.bg_total_queries.load(Ordering::Relaxed)
    }

    pub fn bg_avg_query_time_ms(&self) -> f64 {
        let total = self.bg_total_queries.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        let time_ns = self.bg_total_query_time_ns.load(Ordering::Relaxed);
        time_ns as f64 / total as f64 / 1_000_000.0
    }

    /// address 拦截规则（含 adblock 订阅）命中总数
    pub fn blocked_queries(&self) -> u64 {
        self.blocked_queries.load(Ordering::Relaxed)
    }

    pub async fn add_stats_snapshot(&self, query_hits: u64) {
        let mut history = self.stats_history.lock().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let total = self.total_queries();
        let total_time_ns = self.total_query_time_ns.load(Ordering::Relaxed);
        let miss = self.cache_miss_queries();
        let miss_time_ns = self.cache_miss_query_time_ns.load(Ordering::Relaxed);

        // 用累计值做差得到本采样间隔的平均耗时：累计平均会随样本增多趋平，
        // 趋势图上看不到超时尖峰，间隔值才能反映每个采样窗口的真实查询体验。
        // 注意：即使本秒被去重跳过 push，累计基线也必须 swap 更新，否则下一个点的
        // 间隔做差会把跳过的这段时间都算进去。
        let prev_total = self
            .last_snapshot_total_queries
            .swap(total, Ordering::Relaxed);
        let prev_total_time_ns = self
            .last_snapshot_total_query_time_ns
            .swap(total_time_ns, Ordering::Relaxed);
        let prev_miss = self
            .last_snapshot_miss_queries
            .swap(miss, Ordering::Relaxed);
        let prev_miss_time_ns = self
            .last_snapshot_miss_query_time_ns
            .swap(miss_time_ns, Ordering::Relaxed);

        let elapsed_secs = history
            .last()
            .map(|last| now.saturating_sub(last.timestamp))
            .unwrap_or(0);
        let interval_queries =
            compute_interval_queries(total, prev_total, elapsed_secs, !history.is_empty());
        let avg_query_time_ms = compute_interval_avg_ms(
            total,
            total_time_ns,
            prev_total,
            prev_total_time_ns,
            elapsed_secs,
        );
        let cache_miss_avg_query_time_ms = compute_interval_avg_ms(
            miss,
            miss_time_ns,
            prev_miss,
            prev_miss_time_ns,
            elapsed_secs,
        );

        push_stats_snapshot(
            &mut history,
            StatsSnapshot {
                timestamp: now,
                total_queries: total,
                cache_hits: query_hits,
                interval_queries,
                avg_query_time_ms,
                cache_miss_avg_query_time_ms,
            },
        );
    }

    pub async fn stats_history(&self) -> Vec<StatsSnapshot> {
        self.stats_history.lock().await.clone()
    }

    async fn init(&self) {
        self.update_middleware_handler().await;
        self.update_listeners().await;
        self.spawn_cache_checkpoint();
        crate::banner();
        log::info!("awaiting connections...");
        log::info!("server starting up");
    }

    /// 进程生命周期内唯一的缓存检查点任务。通过 app.cache() 动态取当前缓存，
    /// reload 重建 middleware 时不会累积新任务（旧实现每次 new 都 spawn 一个
    /// 永不退出的检查点任务，20 天后并发数百个任务反复 truncate 写同一文件，
    /// 导致缓存损坏与磁盘 IO 风暴）。
    fn spawn_cache_checkpoint(&self) {
        let app = self.clone();
        tokio::spawn(async move {
            let cfg = app.cfg().await;
            if !cfg.cache_persist() {
                return;
            }
            let cache_file = cfg.cache_file();
            let interval = Duration::from_secs(cfg.cache_checkpoint_time());
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {
                        let Some(cache) = app.cache().await else { continue };
                        let entries = cache.snapshot_entries().await;
                        let cache_file = cache_file.clone();
                        tokio::task::spawn_blocking(move || {
                            match persist_entries_to(entries.iter(), &cache_file) {
                                Ok(_) => log::info!("save DNS cache to file {:?} successfully.", cache_file),
                                Err(err) => log::error!("failed to save DNS cache to file {}: {}", cache_file.display(), err),
                            }
                        });
                    }
                    _ = crate::signal::terminate() => {
                        if let Some(cache) = app.cache().await {
                            cache.persist_to(cache_file.as_path()).await;
                        }
                        break;
                    }
                }
            }
        });
    }

    async fn update_listeners(&self) {
        use crate::server;

        let cfg = self.cfg().await;

        let (new_bind_addrs, shutdowns) = {
            let listeners = self.listeners.read().await;
            let new_bind_addrs = cfg
                .binds()
                .iter()
                .filter(|l| !listeners.contains_key(l))
                .collect::<Vec<_>>();

            let shutdowns = listeners
                .keys()
                .filter(|l| !cfg.binds().contains(l))
                .cloned()
                .collect::<Vec<_>>();

            (new_bind_addrs, shutdowns)
        };

        if !shutdowns.is_empty() {
            let mut listeners = self.listeners.write().await;
            let shutdowns = shutdowns
                .iter()
                .flat_map(|k| listeners.remove(k))
                .collect::<Vec<_>>();
            tokio::spawn(async move {
                for shutdown in shutdowns {
                    shutdown.shutdown().await;
                }
            });
        }

        if !new_bind_addrs.is_empty() {
            let dns_handle = &self.dns_handle;

            let idle_time = cfg.tcp_idle_time();
            let certificate_file = cfg.bind_cert_file();
            let certificate_key_file = cfg.bind_cert_key_file();

            for bind_addr in new_bind_addrs {
                let serve_handle = server::serve(
                    self,
                    &cfg,
                    bind_addr,
                    dns_handle,
                    idle_time,
                    certificate_file,
                    certificate_key_file,
                );

                match serve_handle {
                    Ok(server) => {
                        if let Some(prev_server) = self
                            .listeners
                            .write()
                            .await
                            .insert(bind_addr.clone(), server)
                        {
                            tokio::spawn(async move {
                                prev_server.shutdown().await;
                            });
                        }
                    }
                    Err(err) => {
                        log::error!("{}", err)
                    }
                }
            }
        }
    }

    async fn update_middleware_handler(&self) {
        let cfg = self.cfg.read().await.clone();
        let mut cache = self.cache.write().await;
        let dns_client = cfg.create_dns_client().await;
        let middleware_handler = build_middleware(
            &cfg,
            &self.dns_handle,
            dns_client.clone(),
            &mut cache,
            self.query_log.clone(),
            self.blocked_queries.clone(),
        );

        *self.mw_handler.write().await = middleware_handler;
        *self.dns_client.write().await = Some(Arc::new(dns_client));
    }
}

impl std::ops::Deref for App {
    type Target = AppState;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}

pub struct AppState {
    cfg: RwLock<Arc<RuntimeConfig>>,
    mw_handler: RwLock<Arc<DnsMiddlewareHandler>>,
    dns_handle: DnsHandle,
    listeners: RwLock<HashMap<crate::config::BindAddrConfig, ServerHandle>>,
    cache: RwLock<Option<Arc<DnsCache>>>,
    uptime: Instant,
    loaded_at: RwLock<Instant>,
    active_queries: AtomicUsize,
    total_queries: AtomicU64,
    total_query_time_ns: AtomicU64,
    cache_hit_queries: AtomicU64,
    cache_hit_query_time_ns: AtomicU64,
    cache_miss_queries: AtomicU64,
    cache_miss_query_time_ns: AtomicU64,
    bg_total_queries: AtomicU64,
    bg_total_query_time_ns: AtomicU64,
    /// address 拦截规则（含 adblock 订阅）命中总数（自启动累加，reload 不清零）。
    /// Arc 包装以便共享给审计中间件。
    blocked_queries: Arc<AtomicU64>,
    stats_history: Mutex<Vec<StatsSnapshot>>,
    // 上次快照时的累计计数/耗时基线，仅用于计算间隔耗时。
    last_snapshot_total_queries: AtomicU64,
    last_snapshot_total_query_time_ns: AtomicU64,
    last_snapshot_miss_queries: AtomicU64,
    last_snapshot_miss_query_time_ns: AtomicU64,
    /// 运行期上游客户端句柄（用于 WebUI 上游统计）。
    dns_client: RwLock<Option<Arc<DnsClient>>>,
    /// WebUI 查询日志环形缓冲（内存，非持久化）。
    query_log: Arc<StdMutex<VecDeque<QueryLogEntry>>>,
    guard: AppGuard,
}

/// 首个后台刷新延迟：等监听套接字和启动日志先就位。
const DOMAIN_SET_REFRESH_START_DELAY: Duration = Duration::from_secs(5);
/// HTTP 订阅未配置 interval 时的默认刷新周期。
const DOMAIN_SET_REFRESH_DEFAULT_SECS: u64 = 86_400;
/// 防止配置里写 0/极小值导致刷新风暴。
const DOMAIN_SET_REFRESH_MIN_SECS: u64 = 300;
/// 调度器最长睡眠时间：缩短后新加订阅或配置变更最多一分钟就能被看到。
const DOMAIN_SET_REFRESH_POLL_SECS: u64 = 60;
/// 单个订阅失败后的重试间隔，避免坏 URL 每个调度周期都打一次。
const DOMAIN_SET_REFRESH_RETRY_SECS: u64 = 300;

fn domain_set_provider_interval(provider: &DomainSetHttpProvider) -> Duration {
    let secs = provider
        .interval
        .unwrap_or(DOMAIN_SET_REFRESH_DEFAULT_SECS as usize);
    Duration::from_secs(secs.max(DOMAIN_SET_REFRESH_MIN_SECS as usize) as u64)
}

/// URL 或 interval 改动后必须立即重新排队，否则旧配置的 `next_due`
/// 会让新地址等到原周期（最长 24 小时）才生效。
fn domain_set_provider_changed(
    previous: Option<&DomainSetHttpProvider>,
    current: &DomainSetHttpProvider,
) -> bool {
    previous != Some(current)
}

fn domain_set_refresh_interval(cfg: &RuntimeConfig) -> Duration {
    cfg.domain_set_providers
        .values()
        .flatten()
        .filter_map(|p| match p {
            DomainSetProvider::Http(h) => Some(domain_set_provider_interval(h)),
            DomainSetProvider::File(_) => None,
        })
        .min()
        .unwrap_or(Duration::from_secs(DOMAIN_SET_REFRESH_DEFAULT_SECS))
}

/// 内置订阅刷新：监听器启动后才跑，先拉取 HTTP 订阅写缓存，再热重载规则。
/// 启动路径只读缓存，所以系统 DNS 反过来依赖 smartdns 时也不会再死锁。
///
/// 每个订阅按自己的 `interval` 到期，不能按全局最小值一起刷新——否则一条
/// 5 分钟订阅会把所有 24 小时订阅也拖着每 5 分钟拉一次。
fn spawn_domain_set_refresher(runtime: &tokio::runtime::Runtime, app: Arc<App>) {
    runtime.spawn(async move {
        tokio::time::sleep(DOMAIN_SET_REFRESH_START_DELAY).await;
        let mut next_due: HashMap<String, Instant> = HashMap::new();
        let mut last_config: HashMap<String, DomainSetHttpProvider> = HashMap::new();
        loop {
            let cfg = app.cfg().await;
            let providers = cfg
                .domain_set_providers
                .values()
                .flatten()
                .filter_map(|p| match p {
                    DomainSetProvider::Http(h) => Some(h.clone()),
                    DomainSetProvider::File(_) => None,
                })
                .collect::<Vec<_>>();
            let interval = domain_set_refresh_interval(&cfg);
            let cache_dir = cfg.domain_set_cache_dir();
            drop(cfg);

            let now = Instant::now();
            let mut active = HashSet::with_capacity(providers.len());
            let mut due = Vec::new();
            for provider in &providers {
                let name = provider.name.clone();
                active.insert(name.clone());
                if domain_set_provider_changed(last_config.get(&name), provider) {
                    last_config.insert(name.clone(), provider.clone());
                    next_due.insert(name.clone(), now);
                }
                if next_due.get(&name).is_some_and(|due_at| *due_at <= now) {
                    due.push(provider.clone());
                }
            }
            next_due.retain(|name, _| active.contains(name));
            last_config.retain(|name, _| active.contains(name));

            // 并发拉取：一条 3 MB 订阅串行下载会拖住其它订阅的规则生效。
            // 每个 provider 的到期时间仍由 next_due 独立计算，并发不改变调度语义。
            // 首个成功项立即 reload，慢订阅/超时项不再把已就绪的规则一起拖住；
            // 整批结束后若还有后到的成功项，再补一次 reload。
            use futures::{StreamExt, stream::FuturesUnordered};

            let mut tasks = FuturesUnordered::new();
            for provider in due {
                let name = provider.name.clone();
                let provider_interval = domain_set_provider_interval(&provider);
                let cache_dir = cache_dir.clone();
                tasks.push(async move {
                    let result =
                        tokio::task::spawn_blocking(move || provider.refresh_cache(&cache_dir))
                            .await;
                    (name, provider_interval, result)
                });
            }

            let mut successful: Vec<(String, Duration)> = Vec::new();
            let mut first_reload_done = false;
            let mut reload_failed = false;
            while let Some((name, provider_interval, result)) = tasks.next().await {
                match result {
                    Ok(Ok(count)) => {
                        log::info!("domain-set {} refreshed: {} records", name, count);
                        successful.push((name.clone(), provider_interval));
                        if !first_reload_done {
                            first_reload_done = true;
                            let reload_at = Instant::now();
                            match app.reload().await {
                                Ok(_) => {
                                    next_due.insert(name, reload_at + provider_interval);
                                }
                                Err(err) => {
                                    log::warn!("domain-set reload failed: {err:#}");
                                    reload_failed = true;
                                    next_due.insert(name, reload_at + Duration::from_secs(5));
                                }
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        log::warn!("domain-set {} refresh failed: {err:#}", name);
                        next_due.insert(
                            name,
                            Instant::now()
                                + provider_interval
                                    .min(Duration::from_secs(DOMAIN_SET_REFRESH_RETRY_SECS)),
                        );
                    }
                    Err(err) => {
                        log::warn!("domain-set {} refresh task failed: {err}", name);
                        next_due.insert(
                            name,
                            Instant::now()
                                + provider_interval
                                    .min(Duration::from_secs(DOMAIN_SET_REFRESH_RETRY_SECS)),
                        );
                    }
                }
            }

            // 首次 reload 已覆盖第一项；后到的成功项需要再 reload 才能生效。
            // 首次 reload 失败时不再反复重建，统一 5 秒后重试刷新。
            if successful.len() > 1 {
                if reload_failed {
                    for (name, _) in successful.iter().skip(1) {
                        next_due.insert(name.clone(), Instant::now() + Duration::from_secs(5));
                    }
                } else {
                    let reload_at = Instant::now();
                    match app.reload().await {
                        Ok(_) => {
                            for (name, provider_interval) in successful.iter().skip(1) {
                                next_due.insert(name.clone(), reload_at + *provider_interval);
                            }
                        }
                        Err(err) => {
                            log::warn!("domain-set reload failed: {err:#}");
                            reload_failed = true;
                            for (name, _) in successful.iter().skip(1) {
                                next_due.insert(name.clone(), reload_at + Duration::from_secs(5));
                            }
                        }
                    }
                }
            }

            let sleep_for = if reload_failed {
                Duration::from_secs(5)
            } else {
                interval.min(Duration::from_secs(DOMAIN_SET_REFRESH_POLL_SECS))
            };
            tokio::time::sleep(sleep_for).await;
        }
    });
}

pub fn serve(cfg: Arc<RuntimeConfig>) {
    let (mut incoming_request, app) = App::new(cfg.clone());
    let app = Arc::new(app);

    let log_dispatch = log::make_dispatch(
        cfg.log_file(),
        cfg.log_enabled(),
        cfg.log_level(),
        cfg.log_filter(),
        cfg.log_size(),
        cfg.log_num(),
        cfg.log_file_mode().into(),
        cfg.log_config().console(),
        cfg.log_config().color(),
        cfg.log_config().syslog(),
    );
    let _ = log::FILE_DISPATCH.set(log_dispatch.clone());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cfg.num_workers())
        .enable_all()
        .thread_name("smartdns-runtime")
        .on_thread_start(move || {
            log::LOG_GUARD.replace(Some(log::set_default(&log_dispatch)));
        })
        .on_thread_stop(move || {
            log::LOG_GUARD.take();
        })
        .build()
        .expect("failed to initialize Tokio Runtime");

    let _guard = runtime.enter();

    runtime.block_on(app.init());

    spawn_domain_set_refresher(&runtime, app.clone());

    {
        // 统计快照由后台定时采样，而不是由 GET /api/stats 顺带写入：
        // 1) GET 变成纯读，幂等语义成立，多客户端/重试不会污染时间轴；
        // 2) 没人打开面板时趋势图也持续有数据，而不是“只有看着的时候才有曲线”。
        let app = app.clone();
        runtime.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(STATS_SAMPLE_INTERVAL_SECS));
            // 机器休眠/调度延迟后不要补发一串连击，直接按当前时刻继续。
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                app.add_stats_snapshot(app.cache_hit_queries()).await;
            }
        });
    }

    {
        let app = app.clone();
        runtime.spawn(async move {
            use futures::{FutureExt, StreamExt, stream::FuturesUnordered};

            // todo:// manage concurrent requests.

            let mut inner_join_set = JoinSet::new();

            const BATCH_SIZE: usize = 256;

            // 后台预取按“单条查询”限流，而不是按批放行；每批 256 条若整批并发，
            // 瞬时最多 4×256 条查询会压向同一上游，触发 hickory 的 32 槽上限。
            let background_concurrency = Arc::new(Semaphore::new(12));
            // 前台许可维度是“单条在途查询”而非“微批”：recv_many 常只取到 2–4 条，
            // 若每个微批占 1 个 permit 并持有到整批最慢查询完成，64 个 permit 会把全局
            // 前台在途查询压到百级（实测 WAN 仅约 157 条在途）。4096 低于旧实现的理论
            // 批内并发上限（64×256）与默认 max-query-limit，上游并发仍由各 nameserver
            // 自身的信号量限制。
            let foreground_concurrency = Arc::new(Semaphore::new(4096));
            let mut bg_batch = FuturesUnordered::new();
            let mut requests = Vec::with_capacity(BATCH_SIZE);

            loop {
                let count = incoming_request.recv_many(&mut requests, BATCH_SIZE).await;
                if count == 0 {
                    continue;
                }

                // 先把空闲期已经完成的任务回收掉，再计入新请求。否则循环阻塞在
                // recv_many 时完成的任务仍占着 active_queries，下一批请求会看到
                // 虚高的并发数，在 max-query-limit 较小时被误判为超限。
                let reaped = reap_tasks(&mut inner_join_set);
                app.active_queries.fetch_sub(reaped, Ordering::Relaxed);
                app.active_queries.fetch_add(count, Ordering::Relaxed);
                let foreground = requests
                    .iter()
                    .filter(|(_, opts, _)| !opts.is_background)
                    .count();
                let background = count - foreground;
                app.total_queries
                    .fetch_add(foreground as u64, Ordering::Relaxed);
                app.bg_total_queries
                    .fetch_add(background as u64, Ordering::Relaxed);

                let handler = app.mw_handler.read().await.clone();
                let max_query_limit = app.cfg.read().await.max_query_limit();

                let mut batch = FuturesUnordered::new();

                while let Some((message, server_opts, sender)) = requests.pop() {
                    let handler = handler.clone();
                    let app = app.clone();

                    // 对应 C 版 dns_server.c:483：超过并发上限直接回 REFUSED，不进入处理链
                    if should_refuse_query(
                        max_query_limit,
                        server_opts.is_background,
                        app.active_queries.load(Ordering::Relaxed),
                    ) {
                        warn_query_limit_reached(max_query_limit);
                        let _ = sender.send(refused_response(message));
                        // 该请求已计入 active_queries 但不会进入任何批次，手动归还
                        app.active_queries.fetch_sub(1, Ordering::Relaxed);
                        continue;
                    }

                    if server_opts.is_background {
                        // 背景（预取）请求统一进入 bg_batch，由 background_concurrency 按单条查询限流。
                        // 早期实现曾在「空闲 30min」或队列满时丢弃背景请求，导致 sender
                        // 永久等待、active_queries 计数泄漏；现改为始终处理（让缓存保持新鲜，
                        // 且空闲期预取开销可忽略）。
                        let permits = background_concurrency.clone();
                        bg_batch.push(async move {
                            let _permit = permits
                                .acquire_owned()
                                .await
                                .expect("background semaphore closed");
                            let start = Instant::now();
                            let (result, _from_cache) =
                                process(handler, message, server_opts).await;
                            app.bg_total_query_time_ns
                                .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                            let _ = sender.send(result);
                        });
                    } else {
                        let permits = foreground_concurrency.clone();
                        batch.push(async move {
                            let _permit = permits
                                .acquire_owned()
                                .await
                                .expect("foreground semaphore closed");
                            let start = Instant::now();
                            let (result, from_cache) = process(handler, message, server_opts).await;
                            let elapsed_ns = start.elapsed().as_nanos() as u64;
                            app.total_query_time_ns
                                .fetch_add(elapsed_ns, Ordering::Relaxed);
                            if from_cache {
                                app.cache_hit_queries.fetch_add(1, Ordering::Relaxed);
                                app.cache_hit_query_time_ns
                                    .fetch_add(elapsed_ns, Ordering::Relaxed);
                            } else {
                                app.cache_miss_queries.fetch_add(1, Ordering::Relaxed);
                                app.cache_miss_query_time_ns
                                    .fetch_add(elapsed_ns, Ordering::Relaxed);
                            }
                            let _ = sender.send(result);
                        });
                    }
                }

                if !bg_batch.is_empty() {
                    // 每条后台请求已在 future 内单独拿 permit；这里只负责把这一批跑完。
                    // 不再按批持有 permit，否则一个 permit 会放行整批 256 条查询。
                    let mut batch = FuturesUnordered::new();
                    std::mem::swap(&mut batch, &mut bg_batch);
                    inner_join_set.spawn(async move {
                        let count = batch.len();
                        while (batch.next().await).is_some() {}
                        count
                    });
                }

                if !batch.is_empty() {
                    // 每条前台请求已在 future 内单独 acquire_owned 排队（满时等待而非丢弃，
                    // 也不会像早期 try_acquire 失败那样泄漏 active_queries）；外层任务只负责
                    // 把整批跑完并按完成条数归还 active_queries，不再额外持有批级 permit。
                    inner_join_set.spawn(async move {
                        let count = batch.len();
                        while (batch.next().await).is_some() {}
                        count
                    });
                }

                let finished = reap_tasks(&mut inner_join_set);
                app.active_queries.fetch_sub(finished, Ordering::Relaxed);
            }

            fn reap_tasks(join_set: &mut JoinSet<usize>) -> usize {
                let mut total = 0;
                while let Some(count) = join_set.join_next().now_or_never().flatten() {
                    if let Ok(count) = count {
                        total += count;
                    }
                }
                total
            }
        });
    }

    let shutdown_timeout = Duration::from_secs(5);

    runtime.block_on(async move {
        use crate::signal;
        let _ = signal::terminate().await;
        // close all servers.
        let mut shutdown_listeners = Default::default();
        std::mem::swap(
            app.listeners.write().await.deref_mut(),
            &mut shutdown_listeners,
        );
        shutdown_listeners
            .into_values()
            .map(|server| server.shutdown())
            .join_all()
            .await;
    });

    runtime.shutdown_timeout(shutdown_timeout);
}

struct AppGuard;

async fn process(
    handler: Arc<DnsMiddlewareHandler>,
    message: SerialMessage,
    server_opts: ServerOpts,
) -> (SerialMessage, bool) {
    use crate::libdns::proto::ProtoError;
    use crate::libdns::proto::op::{Header, Message, MessageType, OpCode, ResponseCode};

    let addr = message.addr();
    let protocol = message.protocol();

    match DnsRequest::try_from(message) {
        Ok(request) => {
            match request.message_type() {
                MessageType::Query => {
                    match request.op_code() {
                        OpCode::Query => {
                            // start process
                            let request_header = request.header();
                            let mut response_header = Header::response_from_request(request_header);

                            response_header.set_recursion_available(true);
                            response_header.set_authoritative(false);

                            let (response, from_cache) = {
                                let start = Instant::now();
                                let qid = request.id();
                                // qname 不提前 to_string()：tracing 宏惰性求值，
                                // 日志级别未启用时零分配
                                let qname = request.query().original();
                                let qtype = request.query().query_type();
                                let bg = server_opts.is_background;

                                // 请求前日志，包含查询 ID 用于串联整个请求链路
                                log::debug!(
                                    "[qid={}] {}query: {} {}",
                                    qid,
                                    if bg { "[bg] " } else { "" },
                                    qname,
                                    qtype,
                                );

                                let res = handler.search(&request, &server_opts).await;

                                match res {
                                    Ok(lookup) => {
                                        // 缓存命中/否定缓存转换出的 NXDOMAIN 以 Ok(DnsResponse) 返回，
                                        // 其 rcode 在 lookup 自身 header 中；下方 into_message 会用
                                        // response_header 覆盖整份 header，这里需同步 NXDomain 码。
                                        if lookup.response_code() == ResponseCode::NXDomain {
                                            response_header
                                                .set_response_code(ResponseCode::NXDomain);
                                        }
                                        let record_count = lookup.record_iter().count();
                                        let from_cache = lookup.is_from_cache();
                                        log::debug!(
                                            "[qid={}] {}done: {} {} -> {} record(s), {:?}",
                                            qid,
                                            if bg { "[bg] " } else { "" },
                                            qname,
                                            qtype,
                                            record_count,
                                            start.elapsed()
                                        );
                                        (lookup, from_cache)
                                    }
                                    Err(e) => {
                                        if e.is_nx_domain() {
                                            log::debug!(
                                                "[qid={}] {}nxdomain: {} {}, {:?}",
                                                qid,
                                                if bg { "[bg] " } else { "" },
                                                qname,
                                                qtype,
                                                start.elapsed()
                                            );
                                            response_header
                                                .set_response_code(ResponseCode::NXDomain);
                                        }
                                        let original = request.query().original();
                                        let code = e.response_code();
                                        if let Some(code) = code {
                                            response_header.set_response_code(code);
                                        }
                                        match e.as_soa(original) {
                                            Some(soa) => (soa, false),
                                            None if code.is_some() => {
                                                let mut res = DnsResponse::empty();
                                                res.add_query(original.to_owned());
                                                (res, false)
                                            }
                                            None => {
                                                // NODATA 是正常应答；后台预取的 Busy 是过载噪音。
                                                // 两者都不该按 WARN 刷屏，降级到 debug。
                                                if e.is_no_records_found() || (bg && e.is_busy()) {
                                                    log::debug!(
                                                        "[qid={}] {}failed: {} {} -> {}, {:?}",
                                                        qid,
                                                        if bg { "[bg] " } else { "" },
                                                        qname,
                                                        qtype,
                                                        e,
                                                        start.elapsed()
                                                    );
                                                } else {
                                                    log::warn!(
                                                        "[qid={}] {}failed: {} {} -> {}, {:?}",
                                                        qid,
                                                        if bg { "[bg] " } else { "" },
                                                        qname,
                                                        qtype,
                                                        e,
                                                        start.elapsed()
                                                    );
                                                }
                                                response_header
                                                    .set_response_code(ResponseCode::ServFail);
                                                let mut res = DnsResponse::empty();
                                                res.add_query(original.to_owned());
                                                (res, false)
                                            }
                                        }
                                    }
                                }
                            };

                            let response_message: Message =
                                response.into_message(Some(response_header));

                            (
                                SerialMessage::raw(response_message, addr, protocol),
                                from_cache,
                            )
                        }
                        OpCode::Status | OpCode::Notify | OpCode::Update | OpCode::Unknown(_) => {
                            log::debug!(
                                "unsupported op code {:?} from {}",
                                request.op_code(),
                                addr
                            );
                            let mut response_header =
                                Header::response_from_request(request.header());
                            response_header.set_response_code(ResponseCode::NotImp);
                            let mut response_message = Message::query().to_response();
                            response_message.set_header(response_header);
                            (SerialMessage::raw(response_message, addr, protocol), false)
                        }
                    }
                }
                MessageType::Response => {
                    log::debug!("unexpected response message as query from {}", addr);
                    let mut response_header = Header::response_from_request(request.header());
                    response_header.set_response_code(ResponseCode::Refused);
                    let mut response_message = Message::query().to_response();
                    response_message.set_header(response_header);
                    (SerialMessage::raw(response_message, addr, protocol), false)
                }
            }
        }
        Err(ProtoError { kind, .. }) if kind.as_form_error().is_some() => {
            // We failed to parse the request due to some issue in the message, but the header is available, so we can respond
            let (request_header, error) = match kind.into_form_error() {
                Ok(form_error) => form_error,
                // 匹配守卫已确认存在，正常不会到达；保守返回空响应而非 panic。
                Err(_) => {
                    log::debug!("form_error vanished after guard; dropping malformed request");
                    return (SerialMessage::raw(Message::query(), addr, protocol), false);
                }
            };

            // debug for more info on why the message parsing failed
            log::debug!(
                "request:{id} src:{proto}://{addr}#{port} type:{message_type} {op}:FormError:{error}",
                id = request_header.id(),
                proto = protocol,
                addr = addr.ip(),
                port = addr.port(),
                message_type = request_header.message_type(),
                op = request_header.op_code(),
                error = error,
            );

            let mut response_header = Header::response_from_request(&request_header);
            response_header.set_response_code(ResponseCode::FormErr);
            let mut response_message = Message::query().to_response();
            response_message.set_header(response_header);
            (SerialMessage::raw(response_message, addr, protocol), false)
        }
        _ => (SerialMessage::raw(Message::query(), addr, protocol), false),
    }
}

/// 并发超限判定（对应 C 版 `dns_server.c:483`）：
/// `max-query-limit` 为 0 表示不限；超过上限（严格大于）且不是后台预取时才拒绝。
fn should_refuse_query(max_query_limit: usize, is_background: bool, active_queries: usize) -> bool {
    max_query_limit > 0 && !is_background && active_queries > max_query_limit
}

/// 并发超限告警按 120s 节流，避免高负载时刷屏（对齐 C 版行为）。
fn warn_query_limit_reached(max_query_limit: usize) {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static LAST_WARN_SECS: AtomicU64 = AtomicU64::new(0);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let last = LAST_WARN_SECS.load(AtomicOrdering::Relaxed);

    if now.saturating_sub(last) >= 120
        && LAST_WARN_SECS
            .compare_exchange(last, now, AtomicOrdering::Relaxed, AtomicOrdering::Relaxed)
            .is_ok()
    {
        log::warn!("maximum number of dns queries reached, max: {max_query_limit}");
    }
}

fn build_middleware(
    cfg: &Arc<RuntimeConfig>,
    dns_handle: &DnsHandle,
    dns_client: DnsClient,
    dns_cache: &mut Option<Arc<DnsCache>>,
    query_log: Arc<StdMutex<VecDeque<QueryLogEntry>>>,
    blocked_counter: Arc<AtomicU64>,
) -> Arc<DnsMiddlewareHandler> {
    use crate::dns_mw_addr::AddressMiddleware;
    use crate::dns_mw_audit::DnsAuditMiddleware;
    use crate::dns_mw_bogus::DnsBogusMiddleware;
    use crate::dns_mw_cache::DnsCacheMiddleware;
    use crate::dns_mw_cname::{DnsCNameMiddleware, DnsForceNoCnameMiddleware};
    use crate::dns_mw_debug::DnsFailPacketMiddleware;
    use crate::dns_mw_dns64::Dns64Middleware;
    use crate::dns_mw_dnsmasq::DnsmasqMiddleware;
    use crate::dns_mw_dualstack::DnsDualStackIpSelectionMiddleware;
    use crate::dns_mw_hosts::DnsHostsMiddleware;
    use crate::dns_mw_ns::NameServerMiddleware;
    use crate::dns_mw_zone::DnsZoneMiddleware;

    let middleware_handler = {
        let mut builder = DnsMiddlewareBuilder::new();

        // 最外层：force-no-CNAME 必须在整条链返回后再裁剪应答
        if cfg.force_no_cname() {
            builder = builder.with(DnsForceNoCnameMiddleware);
        }

        // 最外层：失败请求落盘，覆盖整条链路的失败
        if cfg.debug_save_fail_packet() {
            builder = builder.with(DnsFailPacketMiddleware);
        }

        // 审计中间件：始终注册以填充 WebUI 查询日志环形缓冲；仅在启用审计文件时写入磁盘。
        let audit_file = if cfg.audit_enable() {
            cfg.audit_file().map(|p| p.to_path_buf())
        } else {
            None
        };
        let audit_syslog = cfg.audit_enable() && cfg.audit_syslog();

        let audit_options = crate::dns_mw_audit::AuditOptions {
            file: audit_file,
            size: cfg.audit_size(),
            num: cfg.audit_num(),
            mode: Some(cfg.audit_file_mode()),
            soa: cfg.audit_soa(),
            console: cfg.audit_console(),
            syslog: audit_syslog,
        };
        builder = builder.with(DnsAuditMiddleware::new(
            query_log.clone(),
            blocked_counter,
            audit_options,
        ));

        if cfg.rule_groups().values().any(|x| !x.cnames.is_empty()) {
            builder = builder.with(DnsCNameMiddleware);
        }

        if let Some(dns64_prefix) = cfg.dns64_prefix {
            builder = builder.with(Dns64Middleware::new(dns64_prefix));
        }

        builder = builder.with(AddressMiddleware);

        let dnsmasq_lease = cfg.dnsmasq_lease_file().filter(|path| path.is_file());
        let odhcpd_lease = cfg.odhcpd_lease_file().filter(|path| path.is_file());
        match (dnsmasq_lease, odhcpd_lease) {
            (Some(dnsmasq), Some(odhcpd)) => {
                builder = builder.with(
                    DnsmasqMiddleware::new(dnsmasq, cfg.domain().cloned()).with_odhcpd_file(odhcpd),
                );
            }
            (Some(dnsmasq), None) => {
                builder = builder.with(DnsmasqMiddleware::new(dnsmasq, cfg.domain().cloned()));
            }
            (None, Some(odhcpd)) => {
                builder =
                    builder.with(DnsmasqMiddleware::new_odhcpd(odhcpd, cfg.domain().cloned()));
            }
            (None, None) => {}
        }

        builder = builder.with(DnsZoneMiddleware::with_local_ptr(cfg.local_ptr_enable()));

        if cfg.resolv_hostanme() {
            builder = builder.with(DnsHostsMiddleware::new());
        }

        // nftset
        #[cfg(all(feature = "nft", target_os = "linux"))]
        {
            use crate::dns_mw_nftset::DnsNftsetMiddleware;
            builder = builder.with(DnsNftsetMiddleware);
        }

        // ipset（Linux 通过 ipset CLI 下发）
        #[cfg(target_os = "linux")]
        if cfg.ipset_no_speed().is_some()
            || cfg.rule_groups().values().any(|g| !g.ipsets.is_empty())
        {
            use crate::dns_mw_ipset::DnsIpsetMiddleware;
            builder = builder.with(DnsIpsetMiddleware);
        }

        // check if cache enabled.
        if cfg.cache_size() > 0 {
            let cache_middleware = DnsCacheMiddleware::new(cfg, dns_handle.clone());
            dns_cache.replace(cache_middleware.cache().clone());
            builder = builder.with(cache_middleware);
        }

        builder = builder.with(DnsDualStackIpSelectionMiddleware);

        if !cfg.bogus_nxdomain().is_empty() {
            builder = builder.with(DnsBogusMiddleware);
        }

        builder = builder.with(NameServerMiddleware::new(dns_client));

        builder.build(cfg.clone())
    };

    Arc::new(middleware_handler)
}

#[cfg(test)]
mod tests {
    use super::{
        DOMAIN_SET_REFRESH_DEFAULT_SECS, DOMAIN_SET_REFRESH_MIN_SECS, INTERVAL_STATS_MAX_GAP_SECS,
        STATS_HISTORY_CAP, StatsSnapshot, compute_interval_avg_ms, compute_interval_queries,
        domain_set_provider_changed, domain_set_provider_interval, push_stats_snapshot,
        should_refuse_query,
    };
    use crate::config::{DomainSetContentType, DomainSetHttpProvider};
    use std::time::Duration;

    fn http_provider(interval: Option<usize>) -> DomainSetHttpProvider {
        DomainSetHttpProvider {
            name: "test-list".into(),
            url: "https://example.com/list.txt".parse().unwrap(),
            interval,
            content_type: DomainSetContentType::List,
        }
    }

    #[test]
    fn test_domain_set_provider_interval_defaults_and_clamps() {
        assert_eq!(
            domain_set_provider_interval(&http_provider(None)),
            Duration::from_secs(DOMAIN_SET_REFRESH_DEFAULT_SECS)
        );
        assert_eq!(
            domain_set_provider_interval(&http_provider(Some(0))),
            Duration::from_secs(DOMAIN_SET_REFRESH_MIN_SECS)
        );
        assert_eq!(
            domain_set_provider_interval(&http_provider(Some(1))),
            Duration::from_secs(DOMAIN_SET_REFRESH_MIN_SECS)
        );
        assert_eq!(
            domain_set_provider_interval(&http_provider(Some(3600))),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn test_domain_set_provider_changed_detects_url_and_interval_edits() {
        let provider = http_provider(Some(3600));
        assert!(domain_set_provider_changed(None, &provider));
        assert!(!domain_set_provider_changed(Some(&provider), &provider));

        let mut changed_url = provider.clone();
        changed_url.url = "https://example.com/other.txt".parse().unwrap();
        assert!(domain_set_provider_changed(Some(&provider), &changed_url));

        let mut changed_interval = provider.clone();
        changed_interval.interval = Some(600);
        assert!(domain_set_provider_changed(
            Some(&provider),
            &changed_interval
        ));
    }

    /// 区间查询量：首个点无基线记 0；之后用累计值做差，计数回退也返回 0。
    #[test]
    fn test_interval_queries_uses_delta() {
        assert_eq!(compute_interval_queries(100, 0, 10, false), 0);
        assert_eq!(compute_interval_queries(100, 0, 10, true), 100);
        assert_eq!(compute_interval_queries(300, 100, 10, true), 200);
        assert_eq!(compute_interval_queries(100, 100, 10, true), 0);
        assert_eq!(compute_interval_queries(50, 100, 10, true), 0);
    }

    /// 采样间隔过长（面板关闭期间无采样）时区间统计归零，避免假尖峰。
    #[test]
    fn test_interval_stats_long_gap_returns_zero() {
        let gap = INTERVAL_STATS_MAX_GAP_SECS + 1;
        // 7 小时未开面板：38822 次查询不应表现为单个采样点的尖峰
        assert_eq!(compute_interval_queries(44099, 5277, gap, true), 0);
        assert_eq!(
            compute_interval_avg_ms(44099, 800_000_000, 5277, 100_000_000, gap),
            0.0
        );
        // 阈值边界内仍正常计算
        assert_eq!(
            compute_interval_queries(300, 100, INTERVAL_STATS_MAX_GAP_SECS, true),
            200
        );
    }

    /// 间隔耗时：用累计值做差，而非直接返回累计平均（后者趋平、看不到超时尖峰）。
    #[test]
    fn test_interval_avg_ms_uses_delta() {
        // 第 1 个间隔：100 次查询共 200ms → 2ms
        assert_eq!(compute_interval_avg_ms(100, 200_000_000, 0, 0, 10), 2.0);
        // 第 2 个间隔：累计 300 次 / 800ms，减去上次 100 次 / 200ms → 200 次 / 600ms = 3ms
        assert_eq!(
            compute_interval_avg_ms(300, 800_000_000, 100, 200_000_000, 10),
            3.0
        );
    }

    /// 无新查询样本时间隔耗时为 0（趋势图上的 0 点表示"窗口内无样本"）。
    #[test]
    fn test_interval_avg_ms_no_samples() {
        assert_eq!(
            compute_interval_avg_ms(100, 200_000_000, 100, 200_000_000, 10),
            0.0
        );
    }

    /// 计数回退（reload 等）时 saturating_sub 保证不产生负耗时。
    #[test]
    fn test_interval_avg_ms_counter_rollback() {
        assert_eq!(
            compute_interval_avg_ms(50, 100_000_000, 100, 300_000_000, 10),
            0.0
        );
    }

    /// 快照环形上限 120 点：第 121 个点丢弃最早的点；同一秒重复采样只保留一个。
    #[test]
    fn test_stats_snapshot_history_cap_and_dedupe() {
        let snapshot = |timestamp: u64| StatsSnapshot {
            timestamp,
            total_queries: timestamp,
            cache_hits: 0,
            interval_queries: 0,
            avg_query_time_ms: 0.0,
            cache_miss_avg_query_time_ms: 0.0,
        };

        let mut history: Vec<StatsSnapshot> = (0..STATS_HISTORY_CAP as u64).map(snapshot).collect();
        assert_eq!(history.len(), STATS_HISTORY_CAP);

        // 同一秒重复采样：不新增点。
        push_stats_snapshot(&mut history, snapshot(STATS_HISTORY_CAP as u64 - 1));
        assert_eq!(history.len(), STATS_HISTORY_CAP);

        // 新的一秒：追加并丢弃最早点。
        push_stats_snapshot(&mut history, snapshot(120));
        assert_eq!(history.len(), STATS_HISTORY_CAP);
        assert_eq!(history.first().unwrap().timestamp, 1);
        assert_eq!(history.last().unwrap().timestamp, 120);
    }

    /// `max-query-limit` 语义（对齐 C `dns_server.c:483`）：0 不限、等于上限放行、严格超过才拒绝、
    /// 后台预取豁免。
    #[test]
    fn test_should_refuse_query() {
        assert!(!should_refuse_query(0, false, usize::MAX), "0 表示不限");
        assert!(!should_refuse_query(10, false, 10), "等于上限仍放行");
        assert!(should_refuse_query(10, false, 11), "严格超过才拒绝");
        assert!(
            !should_refuse_query(10, true, 100),
            "后台预取不受并发上限约束"
        );
    }
}
