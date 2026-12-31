use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
    path::PathBuf,
    slice::Iter,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::{RwLock, Semaphore};

use crate::third_ext::FutureJoinAllExt;
use crate::{
    dns::DnsResponse,
    dns_conf::NameServerInfo,
    dns_error::LookupError,
    log::{self, debug, info, trace, warn},
    proxy::ProxyConfig,
    rustls::TlsClientConfigBundle,
};

use crate::libdns::{
    proto::{
        DnsHandle, ProtoError, ProtoErrorKind,
        op::{Edns, Message, Query, ResponseCode},
        rr::{
            Record, RecordType,
            domain::{IntoName, Name},
            rdata::opt::{ClientSubnet, EdnsOption},
        },
        xfer::{DnsRequest, DnsRequestOptions, FirstAnswer},
    },
    resolver::config::{ResolverOpts, ServerOrderingStrategy},
};
pub use bootstrap::BootstrapResolver;
pub use name_server::NameServer;
pub use name_server_group::NameServerGroup;

/// Maximum TTL as defined in https://tools.ietf.org/html/rfc2181, 2147483647
///   Setting this to a value of 1 day, in seconds
pub const MAX_TTL: u32 = 86400_u32;

/// 单个 NameServer 的并发查询限制器（非 UDP 传输与组播 mDNS）。
///
/// hickory-proto 的 DnsMultiplexer 在活跃请求超过 CHANNEL_BUFFER_SIZE(32) 时
/// 返回 ProtoErrorKind::Busy("resource too busy")。
///
/// 并发数设为 12：实测数据表明降至 8 反而恶化 busy 率 3 倍（342/h→1057/h），
/// 因为较低并发降低吞吐、延长排队，使僵尸请求占比升高。12 在个人电脑场景下
/// 兼顾吞吐与槽位余量。
///
/// 注意：真正的僵尸请求根因已在 NameServerGroup::lookup 中通过 detached task
/// 消除——查询自然完成后释放 DnsMultiplexer 槽位，不再依赖 cancel+retry。
const PER_NAMESERVER_CONCURRENCY: usize = 12;

/// 代理单播 UDP 上游单服务器并发上限：代理 UDP 仍走 `UdpClientStream`（每查询独立临时
/// socket），且所有路径共享的 `DnsExchange` 入口 mpsc 容量为 32、用 `try_send`（满则立即
/// 返回 Busy 并触发 hickory 标记 Failed 重连），因此保守取 24（低于 32 留出余量）。非 UDP
/// 与组播仍用 12。
const PER_NAMESERVER_UDP_CONCURRENCY: usize = 24;

/// 直连单播 UDP（持久 `UdpMuxStream`）单服务器在途并发上限。
///
/// 该许可在整个上游 RTT 内持有。持久 socket 下 `send_message` 同步非阻塞即发即返、不等待
/// 响应，`DnsExchange` 的 mpsc(32) 仅作调用方到后台任务之间微秒级的瞬时缓冲，不再是按在途
/// 数占用的槽位；原 24 许可反而把单上游在途 RTT 并发卡死（约 24 / 2.65ms ≈ 9k QPS）。
/// 放宽到 1024 释放上游在途并行度：前台并发许可改为按单条查询持有后，20/40/80ms
/// 上游延迟下单上游吞吐受限于 `许可数 / (RTT + 处理开销)`。逐级实测：96→192、
/// 192→256、256→384（排队取消基线上 WAN 真实墙钟吞吐 +44.9%–48.5%）、384→512
/// （真实墙钟吞吐 +30.7%–31.7%）持续提升；512→1024 在第 25 轮正式 ABBA×3 中，
/// WAN 报告 QPS 中位 +15.6%–43.3%、真实墙钟吞吐 +15.0%–43.6%（三档不重叠），
/// P50 降 13%–32%，CPU/查询范围重叠，16s 私有内存约 93MiB（低于 512 的约
/// 249MiB），0 客户端超时与 `ns_fail`。代价是慢上游（40/80ms）loser 完成量
/// 近翻倍：WAN `nsq/ok` 由约 1.79 升至 2.06–2.36、上游包放大约 +16%–31%；
/// LAN `nsq/ok` 约 2.64–2.95、被测端约 7/8 核（高吞吐 LAN 接近饱和）。
const PER_NAMESERVER_UDP_MUX_CONCURRENCY: usize = 1024;

fn per_nameserver_concurrency(url: &crate::dns_url::DnsUrl, has_proxy: bool) -> usize {
    let is_unicast_udp = matches!(url.proto(), crate::dns_url::ProtocolConfig::Udp)
        && !url.ip().is_some_and(|ip| ip.is_multicast());
    if is_unicast_udp {
        if has_proxy {
            PER_NAMESERVER_UDP_CONCURRENCY
        } else {
            PER_NAMESERVER_UDP_MUX_CONCURRENCY
        }
    } else {
        PER_NAMESERVER_CONCURRENCY
    }
}

/// 单次上游查询的应用层超时（含 TCP/TLS/QUIC 连接建立阶段）。
///
/// hickory 的 `ResolverOpts.timeout` 仅约束“已建立连接后的报文交换”，
/// 而 DoH/DoT/DoH3 的**连接建立**阶段不受其约束。上游不可达时，
/// 单个查询会一直挂到操作系统级 TCP 超时（分钟级），这正是日志里
/// 出现 500~780s 挂起的根因。这里用 `tokio::time::timeout` 包裹底层
/// `send`，从根上把单次查询的最大耗时限制在 `NS_QUERY_TIMEOUT` 内。
const NS_QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// 单个上游 `lookup` 的整体截止时间。即使发生可重试错误（Busy / 连接断开），
/// 重试也不会超过此时间，避免退避重试风暴把整体延迟拖到几十秒。
const NS_LOOKUP_DEADLINE: Duration = Duration::from_secs(8);

/// 熔断：单个上游连续失败达到该次数后进入冷却，期间不再发查询。
///
/// 配合 NS_COOLDOWN 使用，避免对已确认不可达/极慢的上游反复空耗
/// NS_QUERY_TIMEOUT(3s) + 占用信号量槽位 + 刷 debug 日志。
const NS_FAIL_THRESHOLD: u32 = 3;

/// 熔断冷却时长。冷却期内该上游被整体跳过，冷却结束后才允许再试一次。
const NS_COOLDOWN: Duration = Duration::from_secs(30);

/// 熔断半开探测的最小间隔。
///
/// 整组上游同时冷却时，每 `NS_PROBE_INTERVAL` 才放行一次真实探测：既能在网络恢复后
/// 5s 内自愈，又不会让上游长时间不可用时每条查询都白等一个 `NS_QUERY_TIMEOUT`。
const NS_PROBE_INTERVAL: Duration = Duration::from_secs(5);

/// 检测 ProtoError 是否为 `Busy`（上游多路复用器瞬时过载）。
///
/// Busy 与连接断开/资源耗尽不同：它是“当前槽位已满”的瞬时信号。
/// 此时重试不仅无益（槽位仍满，重试必再次 Busy），还会让 hickory 把本上游标记为
/// Failed 并在下次查询时强制重连（触发全局 200ms socket 速率限制 + TLS 握手），
/// 形成“busy → 重连 → 更慢 → 更 busy”的恶性循环。因此 busy 应快速跳过本上游，
/// 交由 `NameServerGroup` 转向下一个上游，而不是在本上游上空耗。
fn is_busy(err: &ProtoError) -> bool {
    matches!(err.kind(), ProtoErrorKind::Busy)
}

/// 上游返回的否定应答（NXDOMAIN / NODATA）。
///
/// hickory 把这类应答转成 `ProtoErrorKind::NoRecordsFound`，因此在类型上是个
/// `Err`，但它是上游**正常且正确**的回答：域名确实不存在，或该类型无记录。
///
/// 必须与"上游故障"区分开：家庭网络里否定应答占比极高（双栈客户端的 AAAA 查询、
/// PT 站 tracker 域名等），若计入熔断失败计数，连续 3 个不存在的域名就会让健康
/// 上游冷却 30s。实测后果：三个上游被同一批 NXDOMAIN 同步打进冷却，整条查询链
/// 在 µs 级返回 `no connections available`（客户端拿到 SERVFAIL），或只剩最慢的
/// 一个上游可用（尾延迟 1~8s）。
fn is_negative_answer(err: &ProtoError) -> bool {
    match err.kind() {
        ProtoErrorKind::NoRecordsFound(no_records) => {
            matches!(
                no_records.response_code,
                ResponseCode::NoError | ResponseCode::NXDomain
            )
        }
        _ => false,
    }
}

/// 提取上游否定结论的 rcode（兼容 `ResponseCode` 直接变体与 hickory 真实上游
/// NXDOMAIN/NODATA 使用的 `Proto(NoRecordsFound)` 形态），用于组结果回退优先级。
fn group_negative_response_code(err: &LookupError) -> Option<ResponseCode> {
    match err {
        LookupError::ResponseCode(code) => Some(*code),
        LookupError::Proto(p) => match p.kind() {
            ProtoErrorKind::NoRecordsFound(no_records) => Some(no_records.response_code),
            _ => None,
        },
        _ => None,
    }
}

/// 检测 ProtoError 是否可重试（连接断开、资源耗尽等临时性错误）。
///
/// 通过匹配 `ProtoErrorKind` 判断，避免对错误字符串/OS 码做脆弱嗅探。
/// 可重试的错误类型：
/// - `ProtoErrorKind::Canceled`：连接断开导致待处理请求被取消
///   （旧实现靠嗅探 "receiver was canceled" 字符串，现直接匹配枚举）
/// - `ProtoErrorKind::Io` 且为 OS 资源耗尽码（WSAENOBUFS=10055 / ENOBUFS=105）
///
/// 注意：`ProtoErrorKind::Busy` 不再视为可重试——见 `is_busy` 说明，busy 应快速跳过。
fn is_retryable(err: &ProtoError) -> bool {
    match err.kind() {
        // 连接断开导致待处理请求被取消，重试时创建新连接。
        ProtoErrorKind::Canceled(_) => true,
        // IO 错误中的 OS 资源耗尽码（缓冲区/端口耗尽），属临时性。
        ProtoErrorKind::Io(io_err) => {
            io_err.raw_os_error() == Some(10055) || io_err.raw_os_error() == Some(105)
        }
        _ => false,
    }
}

#[derive(Default)]
pub struct DnsClientBuilder {
    server_infos: Vec<NameServerInfo>,
    ca_file: Option<PathBuf>,
    ca_path: Option<PathBuf>,
    proxies: Arc<HashMap<String, ProxyConfig>>,
    client_subnet: Option<ClientSubnet>,
}

impl DnsClientBuilder {
    pub fn add_servers<S: Into<NameServerInfo>>(self, servers: Vec<S>) -> Self {
        servers.into_iter().fold(self, |b, s| b.add_server(s))
    }

    pub fn add_server<S: Into<NameServerInfo>>(mut self, server: S) -> Self {
        self.server_infos.push(server.into());
        self
    }

    pub fn with_ca_file(mut self, file: PathBuf) -> Self {
        self.ca_file = Some(file);
        self
    }

    pub fn with_ca_path(mut self, file: PathBuf) -> Self {
        self.ca_path = Some(file);
        self
    }

    pub fn with_proxies(mut self, proxies: Arc<HashMap<String, ProxyConfig>>) -> Self {
        self.proxies = proxies;

        self
    }

    pub fn with_client_subnet<S: Into<ClientSubnet>>(mut self, subnet: S) -> Self {
        self.client_subnet = Some(subnet.into());
        self
    }

    pub async fn build(self) -> DnsClient {
        let DnsClientBuilder {
            server_infos,
            ca_file,
            ca_path,
            proxies,
            client_subnet,
        } = self;

        let tls_client_config = TlsClientConfigBundle::new(ca_path, ca_file);

        let mut server_instances = HashMap::<&NameServerInfo, _>::new();
        let mut make_server = |server_config, resolver, dedup| {
            let entry = server_instances.entry(server_config);
            if let std::collections::hash_map::Entry::Occupied(_) = entry
                && dedup
            {
                return None;
            }
            let server = entry.or_insert_with(|| {
                let proxy = server_config
                    .proxy
                    .as_deref()
                    .and_then(|n| match proxies.get(n) {
                        Some(p) => Some(p.clone()),
                        None => {
                            warn!(
                                "proxy '{}' referenced by upstream {} not found, ignoring",
                                n, server_config.server
                            );
                            None
                        }
                    });
                match NameServer::new(
                    server_config.clone(),
                    proxy,
                    Some(tls_client_config.clone()),
                    resolver,
                    client_subnet,
                ) {
                    Ok(server) => Some(Arc::new(server)),
                    Err(err) => {
                        let url = server_config.server.to_string();
                        log::error!("failed to create nameserver {url}, error: {err}");
                        None
                    }
                }
            });
            server.clone()
        };

        let mut bootstrap_servers;
        let bootstrap = {
            bootstrap_servers = server_infos
                .iter()
                .filter(|info| info.bootstrap_dns)
                .filter(|info| {
                    let ok = info.server.has_ip();
                    if !ok {
                        warn!("bootstrap-dns must use ip addess, {:?}", info.server.host());
                    }
                    ok
                })
                .collect::<Vec<_>>();

            if bootstrap_servers.is_empty() {
                bootstrap_servers = server_infos
                    .iter()
                    .filter(|info| info.server.has_ip() && info.proxy.is_none())
                    .collect::<Vec<_>>()
            }

            if bootstrap_servers.is_empty() {
                warn!("not bootstrap-dns found, use system_conf instead.");
            }

            if !bootstrap_servers.is_empty() {
                for info in &bootstrap_servers {
                    info!("bootstrap-dns {}", info.server.to_string());
                }
            }

            let boot = Arc::new(BootstrapResolver::from_system_conf());

            let resolver: Arc<BootstrapResolver> = if !bootstrap_servers.is_empty() {
                let servers = bootstrap_servers
                    .iter()
                    .flat_map(|server_config| make_server(server_config, None, true))
                    .collect();

                let new_resolver = NameServerGroup {
                    resolver_opts: boot.resolver_opts.clone(),
                    servers,
                };

                Arc::new(BootstrapResolver::new(new_resolver.into()))
            } else {
                boot
            };

            resolver
        };

        assert!(!bootstrap.is_empty(), "no bootstrap nameserver found.");

        let mut server_config_groups = HashMap::<Option<&str>, HashSet<&NameServerInfo>>::new();
        for (g, server_config) in server_infos.iter().flat_map(|serv_conf| {
            let group = serv_conf.group.iter().map(move |g| (Some(&**g), serv_conf));
            let default = (!serv_conf.exclude_default_group).then_some((None, serv_conf));
            group.chain(default)
        }) {
            server_config_groups
                .entry(g)
                .or_default()
                .insert(server_config);
        }

        let mut server_groups = HashMap::with_capacity(server_config_groups.len());
        let mut default_group_servers = (*bootstrap).clone();

        let resolver_opts = Arc::new(bootstrap.options().clone());

        for (group_name, group) in &server_config_groups {
            let servers = group
                .iter()
                .flat_map(|server_config| {
                    make_server(*server_config, Some(bootstrap.clone()), false)
                })
                .collect();

            let server_group = NameServerGroup {
                resolver_opts: resolver_opts.clone(),
                servers,
            };

            debug!(
                "create nameserver group {:?}, servers {}",
                group_name,
                server_group.len()
            );

            if let Some(group_name) = group_name {
                server_groups.insert(group_name.to_string(), Arc::new(server_group));
            } else {
                default_group_servers = Arc::new(server_group);
            }
        }

        server_groups.values().map(|s| s.warmup()).join_all().await;

        DnsClient {
            default: default_group_servers,
            bootstrap,
            servers: server_groups,
        }
    }
}

#[derive(Clone)]
pub struct DnsClient {
    default: Arc<NameServerGroup>,
    bootstrap: Arc<BootstrapResolver>,
    servers: HashMap<String, Arc<NameServerGroup>>,
}

impl DnsClient {
    pub fn builder() -> DnsClientBuilder {
        DnsClientBuilder::default()
    }

    /// 默认上游组（公开的只读访问，避免与 `Deref` 目标字段冲突）。
    pub fn default_server_group(&self) -> Arc<NameServerGroup> {
        self.default.clone()
    }

    /// 命名上游组映射（公开的只读访问）。
    pub fn named_server_groups(&self) -> &HashMap<String, Arc<NameServerGroup>> {
        &self.servers
    }

    pub async fn default(&self) -> Arc<NameServerGroup> {
        self.deref().clone()
    }

    pub async fn get_server_group(&self, name: &str) -> Option<Arc<NameServerGroup>> {
        if name.is_empty() || name.eq_ignore_ascii_case("default") {
            return Some(self.default.clone());
        }
        self.servers.get(name).cloned()
    }

    pub async fn lookup_nameserver(
        &self,
        name: Name,
        record_type: RecordType,
    ) -> Option<DnsResponse> {
        self.bootstrap.local_lookup(name, record_type).await
    }
}

impl std::ops::Deref for DnsClient {
    type Target = Arc<NameServerGroup>;

    fn deref(&self) -> &Self::Target {
        &self.default
    }
}

#[derive(Clone)]
pub struct NameServerOpts {
    /// filter result with blacklist ip
    pub blacklist_ip: bool,

    /// filter result with whitelist ip,  result in whitelist-ip will be accepted.
    pub whitelist_ip: bool,

    /// result must exist edns RR, or discard result.
    pub check_edns: bool,

    pub client_subnet: Option<ClientSubnet>,

    resolver_opts: ResolverOpts,
}

impl NameServerOpts {
    #[inline]
    pub fn new(
        blacklist_ip: bool,
        whitelist_ip: bool,
        check_edns: bool,
        client_subnet: Option<ClientSubnet>,
        resolver_opts: ResolverOpts,
    ) -> Self {
        Self {
            blacklist_ip,
            whitelist_ip,
            check_edns,
            client_subnet,
            resolver_opts,
        }
    }

    pub fn with_resolver_opts(mut self, resolver_opts: ResolverOpts) -> Self {
        self.resolver_opts = resolver_opts;
        self
    }
}

impl Default for NameServerOpts {
    fn default() -> Self {
        let mut resolver_opts = ResolverOpts::default();
        resolver_opts.edns0 = true;

        Self {
            blacklist_ip: Default::default(),
            whitelist_ip: Default::default(),
            check_edns: Default::default(),
            client_subnet: Default::default(),
            resolver_opts,
        }
    }
}

impl Deref for NameServerOpts {
    type Target = ResolverOpts;

    fn deref(&self) -> &Self::Target {
        &self.resolver_opts
    }
}

#[derive(Clone)]
pub struct LookupOptions {
    pub is_dnssec: bool,
    pub record_type: RecordType,
    pub client_subnet: Option<ClientSubnet>,
}

impl Default for LookupOptions {
    fn default() -> Self {
        Self {
            is_dnssec: false,
            record_type: RecordType::A,
            client_subnet: Default::default(),
        }
    }
}

mod name_server_group {
    use super::*;

    #[derive(Default)]
    pub struct NameServerGroup {
        pub resolver_opts: Arc<ResolverOpts>,
        pub servers: Vec<Arc<NameServer>>,
    }

    impl NameServerGroup {
        pub async fn warmup(&self) {
            let futures = self.servers.iter().map(|server| {
                tokio::time::timeout(std::time::Duration::from_secs(5), server.warmup())
            });
            futures.join_all().await;
        }
        #[inline]
        pub fn iter(&self) -> Iter<'_, Arc<NameServer>> {
            self.servers.iter()
        }

        #[inline]
        pub fn len(&self) -> usize {
            self.servers.len()
        }

        #[inline]
        pub fn is_empty(&self) -> bool {
            self.servers.is_empty()
        }

        /// 熔断半开：整组上游都在冷却时清空计数，让本轮真实探测一次。
        ///
        /// 冷却只该省掉"明知会超时"的空耗，不该把整组锁死：整组同时冷却通常意味着
        /// 那批失败来自同一个瞬时故障，必须真实探测才能及时恢复。否则网络恢复后
        /// 客户端还要在整个冷却窗口里继续吃 SERVFAIL。
        ///
        /// 探测按 `NS_PROBE_INTERVAL` 限速：上游长时间不可用时若每条查询都去探测，
        /// 每条都要白等一个 `NS_QUERY_TIMEOUT`。
        ///
        /// 同时供 `lookup_ip` 使用——它按单个上游并发查询，不经过 `lookup`。
        pub(crate) fn allow_probe_if_all_cooling(&self) {
            if self.servers.is_empty() || !self.servers.iter().all(|ns| ns.is_failing()) {
                return;
            }
            if self
                .servers
                .iter()
                .any(|ns| ns.since_last_failure() < NS_PROBE_INTERVAL)
            {
                return;
            }
            log::debug!(
                "[ns] all {} nameservers in cooldown, allowing probe",
                self.servers.len()
            );
            for ns in &self.servers {
                ns.allow_probe();
            }
        }

        fn options(&self) -> &Arc<ResolverOpts> {
            &self.resolver_opts
        }
    }

    #[async_trait::async_trait]
    impl GenericResolver for NameServerGroup {
        fn options(&self) -> &ResolverOpts {
            &self.resolver_opts
        }

        async fn lookup<N: IntoName + Send, O: Into<LookupOptions> + Send + Clone>(
            &self,
            name: N,
            options: O,
        ) -> Result<DnsResponse, LookupError> {
            let name = name.into_name()?;
            let options: LookupOptions = options.into();

            // 用 detached task 替代 FuturesUnordered 的早期 return，消除僵尸请求。
            //
            // 原方案：FuturesUnordered + 首个有效结果 return，会 drop 其余 future。
            // 被 cancel 的请求在 DnsMultiplexer 的 active_requests 中遗留 request ID，
            // 直到上游响应到达或超时才释放——这就是"僵尸请求"。慢速上游（5s 超时）
            // 让僵尸长期占用 32 个槽位，导致新请求触发 Busy 错误（实测 1057 次/h）。
            //
            // 新方案：每个服务器查询 spawn 为独立 task，通过 mpsc channel 回传结果。
            // 首个有效结果返回后，其余 task 在后台自然完成并释放 DnsMultiplexer 槽位，
            // 不产生僵尸。代价是慢速服务器的查询多占用少量带宽，但 per-NameServer
            // semaphore 会自然限流，且 task 会在超时后自动结束。
            // 空上游组直接返回无连接错误：否则 mpsc::channel(0) 在容量为 0 时会 panic，
            // 且后续 recv() 也将无意义地空等。
            if self.servers.is_empty() {
                return Err(crate::libdns::proto::ProtoErrorKind::NoConnections.into());
            }

            // 熔断半开保护：整组上游同时处于冷却时，冷却判断可能已经过期（网络恢复、
            // 或此前的一批失败本是同一故障）。全部跳过会让客户端在整个冷却窗口内只拿到
            // SERVFAIL，因此清空计数让本轮真实发一次探测；探测若再次失败会重新累计。
            self.allow_probe_if_all_cooling();

            let total = self.servers.len();
            let (tx, mut rx) = tokio::sync::mpsc::channel(total);

            for ns in &self.servers {
                let ns = Arc::clone(ns);
                let name = name.clone();
                let options = options.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let res = GenericResolver::lookup(ns.as_ref(), name, options).await;
                    let _ = tx.send(res).await;
                });
            }
            drop(tx);

            // 结果归并：首个带记录的正常 Ok 立即返回；未出现有效记录时按
            // last_neg（NODATA）/ last_ok（无记录 Ok）> first_nx（NXDOMAIN）
            // > last_error（Timeout/ServFail/Refused 等）回退，避免晚到的瞬时错误
            // 覆盖先到上游给出的否定结论，把 NXDOMAIN/NODATA 误变成 SERVFAIL。
            let mut received = 0;
            let mut last_ok: Option<DnsResponse> = None;
            let mut last_neg: Option<LookupError> = None;
            let mut first_nx: Option<LookupError> = None;
            let mut last_error: Option<LookupError> = None;

            while let Some(res) = rx.recv().await {
                received += 1;
                match res {
                    Ok(lookup) if !lookup.records().is_empty() => return Ok(lookup),
                    Ok(lookup) => {
                        if last_ok.is_none() {
                            last_ok = Some(lookup);
                        }
                    }
                    Err(err) => match group_negative_response_code(&err) {
                        Some(ResponseCode::NoError) => {
                            if last_neg.is_none() {
                                last_neg = Some(err);
                            }
                        }
                        Some(ResponseCode::NXDomain) => {
                            if first_nx.is_none() {
                                first_nx = Some(err);
                            }
                        }
                        _ => last_error = Some(err),
                    },
                }
                if received == total {
                    break;
                }
            }

            if let Some(neg) = last_neg {
                return Err(neg);
            }
            if let Some(ok) = last_ok {
                return Ok(ok);
            }
            if let Some(nx) = first_nx {
                return Err(nx);
            }
            if let Some(err) = last_error {
                return Err(err);
            }

            Err(crate::libdns::proto::ProtoErrorKind::NoConnections.into())
        }
    }
}

mod name_server {
    use super::*;
    use crate::libdns::custom::{
        connection_provider::{Connection, ConnectionProvider},
        warmup::DnsHandleWarmpup,
    };

    pub struct NameServer {
        options: Arc<NameServerOpts>,
        connection: Connection,
        // per-NameServer 并发限制器，防止 DnsMultiplexer 过载
        semaphore: Arc<Semaphore>,
        // 熔断状态：连续失败计数 + 最近一次失败时间（用于冷却跳过）
        fail_streak: AtomicU32,
        last_failure: Mutex<Option<Instant>>,
        // 配置快照（用于 WebUI 关联统计与展示）
        info: NameServerInfo,
        // 运行期统计（原子计数，只读访问无需加锁）
        query_count: AtomicU64,
        success_count: AtomicU64,
        failure_count: AtomicU64,
        total_time_ns: AtomicU64,
    }

    impl NameServer {
        pub fn new(
            config: NameServerInfo,
            proxy: Option<ProxyConfig>,
            tls_client_config: Option<TlsClientConfigBundle>,
            resolver: Option<Arc<BootstrapResolver>>,
            default_client_subnet: Option<ClientSubnet>,
        ) -> anyhow::Result<Self> {
            let url = &config.server;
            let info = config.clone();

            if !url.has_ip() && resolver.is_none() {
                anyhow::bail!("Parameter resolver is required for non-ip upstream");
            }

            let tls_config = if url.proto().is_encrypted() {
                let Some(tls_client_config) = tls_client_config else {
                    anyhow::bail!("Parameter tls_client_config is required for Encrypted upstream");
                };

                let config = if !url.ssl_verify() {
                    tls_client_config.verify_off
                } else if url.sni_off() {
                    tls_client_config.sni_off
                } else {
                    tls_client_config.normal
                };

                Some(config)
            } else {
                None
            };

            let mut options = NameServerOpts::new(
                config.blacklist_ip,
                config.whitelist_ip,
                config.check_edns,
                config.subnet.map(|x| x.into()).or(default_client_subnet),
                resolver
                    .as_ref()
                    .map(|r| r.options().clone())
                    .unwrap_or_default(),
            );

            if let Some(tls_config) = tls_config.as_deref() {
                options.resolver_opts.tls_config = tls_config.clone();
            }

            options.resolver_opts.server_ordering_strategy =
                ServerOrderingStrategy::QueryStatistics;

            let so_mark = config.so_mark;
            let device = config.interface;

            let max_concurrency = per_nameserver_concurrency(url, proxy.is_some());
            let connection = ConnectionProvider::new(
                config.server,
                Arc::new(options.deref().clone()),
                resolver,
                proxy,
                so_mark,
                device,
            );

            Ok(Self {
                options: options.into(),
                connection,
                semaphore: Arc::new(Semaphore::new(max_concurrency)),
                fail_streak: AtomicU32::new(0),
                last_failure: Mutex::new(None),
                info,
                query_count: AtomicU64::new(0),
                success_count: AtomicU64::new(0),
                failure_count: AtomicU64::new(0),
                total_time_ns: AtomicU64::new(0),
            })
        }

        /// 上游是否处于熔断冷却中。连续失败达阈值且距上次失败仍在冷却窗口内返回 true。
        fn in_cooldown(&self) -> bool {
            let streak = self.fail_streak.load(Ordering::Relaxed);
            if streak < NS_FAIL_THRESHOLD {
                return false;
            }
            match *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) {
                Some(t) => t.elapsed() < NS_COOLDOWN,
                None => false,
            }
        }

        /// 记录一次成功，清零失败计数。
        fn record_success(&self) {
            self.fail_streak.store(0, Ordering::Relaxed);
        }

        /// 记录一次失败：仅在本次尝试发出后没有任何其它成功完成时，才递增连续失败计数
        /// 并刷新最近失败时间。
        ///
        /// 高并发下不同请求在途窗口重叠：若一次 3s 超时在途期间已有大量查询成功返回，
        /// 说明上游链路仍然存活，该超时只是孤立丢包，不能与同批其它超时拼成“连续失败”
        /// 误触发 30s 熔断（否则 99.97% 成功率的上游也会因同刻到期的丢包批量进入冷却）。
        /// 串行查询或上游彻底无响应（期间无任何成功）时，行为与原连续失败阈值完全一致。
        fn record_failure(&self, success_at_start: u64) {
            if self.success_count.load(Ordering::Relaxed) != success_at_start {
                return;
            }
            self.fail_streak.fetch_add(1, Ordering::Relaxed);
            *self.last_failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }

        /// 记录一次成功并累加耗时（ns）。
        ///
        /// 仅在查询到达终态时调用：被组内 cancel 的竞速落败请求不会走到这里，
        /// 因此 query_count 语义为"已完成查询数"（= 成功 + 失败）。
        fn record_success_time(&self, took: Duration) {
            self.query_count.fetch_add(1, Ordering::Relaxed);
            self.success_count.fetch_add(1, Ordering::Relaxed);
            self.total_time_ns
                .fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
        }

        /// 记录一次失败（含 busy/超时/连接错误）并累加耗时（ns）。
        fn record_failure_time(&self, took: Duration) {
            self.query_count.fetch_add(1, Ordering::Relaxed);
            self.failure_count.fetch_add(1, Ordering::Relaxed);
            self.total_time_ns
                .fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
        }

        /// 累计查询次数（已建立一次上游查询尝试）。
        pub fn query_count(&self) -> u64 {
            self.query_count.load(Ordering::Relaxed)
        }

        /// 累计成功次数（上游返回非 ServFail/Refused 响应）。
        pub fn success_count(&self) -> u64 {
            self.success_count.load(Ordering::Relaxed)
        }

        /// 累计失败次数（busy/超时/连接错误/ServFail/Refused）。
        pub fn failure_count(&self) -> u64 {
            self.failure_count.load(Ordering::Relaxed)
        }

        /// 平均响应耗时（毫秒）。
        pub fn avg_time_ms(&self) -> f64 {
            let q = self.query_count.load(Ordering::Relaxed);
            if q == 0 {
                0.0
            } else {
                self.total_time_ns.load(Ordering::Relaxed) as f64 / q as f64 / 1_000_000.0
            }
        }

        /// 累计耗时（纳秒），用于跨上游聚合。
        pub fn total_time_ns(&self) -> u64 {
            self.total_time_ns.load(Ordering::Relaxed)
        }

        /// 上游是否处于熔断冷却（视为异常/不可用状态）。
        pub fn is_failing(&self) -> bool {
            self.in_cooldown()
        }

        /// 熔断半开：清零连续失败计数，使本上游立即重新参与查询（见 NameServerGroup::lookup）。
        pub fn allow_probe(&self) {
            self.fail_streak.store(0, Ordering::Relaxed);
        }

        /// 距最近一次失败的时长；从未失败时返回 `Duration::MAX`。
        pub fn since_last_failure(&self) -> Duration {
            self.last_failure
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .map(|t| t.elapsed())
                .unwrap_or(Duration::MAX)
        }

        /// 关联的服务器配置快照。
        pub fn info(&self) -> &NameServerInfo {
            &self.info
        }

        pub async fn warmup(&self) -> Result<(), ProtoError> {
            self.connection.warmup().await?;
            Ok(())
        }

        #[inline]
        pub fn options(&self) -> &NameServerOpts {
            &self.options
        }

        #[cfg(test)]
        pub fn semaphore_handle(&self) -> Arc<Semaphore> {
            self.semaphore.clone()
        }

        /// 执行一次上游查询；`queue_cancel` 仅作用于「仍在信号量许可队列中、尚未向
        /// hickory 发包」的阶段。用于 fastest-response 组查询已得出结论后，让仍排在
        /// 许可队列里的落选查询干净退出（不占用上游在途槽位、不补发无人接收的报文），
        /// 而已拿到许可进入 send 的查询绝不取消，仍自然完成并释放槽位。
        /// 实测 20/40/80ms 三上游 128x64 负载下，不清理时慢上游 loser 排队至约 8s
        /// 许可死线（16s 稳态私有内存约 2.41GiB），开启排队取消后慢上游区间平均耗时
        /// 稳定在约 0.12–0.43s（同负载私有内存约 240MiB，吞吐保持相当）。
        pub async fn lookup_with_queue_cancel(
            &self,
            name: Name,
            options: LookupOptions,
            queue_cancel: Option<tokio_util::sync::CancellationToken>,
        ) -> Result<DnsResponse, LookupError> {
            let query = Query::query(name, options.record_type);
            // 在 query 被 build_message 移动前捕获名称与类型，供超时日志使用
            let query_name = query.name().to_utf8();
            let query_type = query.query_type();

            // 熔断：冷却期内直接跳过该上游，避免对已死/极慢服务器空耗 3s + 占槽 + 刷日志。
            if self.in_cooldown() {
                log::debug!("[ns] {} {} in cooldown, skipping", query_name, query_type,);
                return Err(ProtoErrorKind::NoConnections.into());
            }

            // 进入实际查询：开始计时（查询/成功/失败计数在终态统一记录）。
            let start = Instant::now();

            let client_subnet = options.client_subnet.or(self.options().client_subnet);

            if options.client_subnet.is_none()
                && let Some(subnet) = client_subnet.as_ref()
            {
                log::debug!(
                    "[ns] query: {} {} subnet: {}/{}",
                    query.name(),
                    query.query_type(),
                    subnet.addr(),
                    subnet.scope_prefix(),
                );
            }

            let request_options = {
                let opts = &self.options();
                let mut request_opts = DnsRequestOptions::default();
                request_opts.recursion_desired = opts.recursion_desired;
                request_opts.use_edns = opts.edns0 || client_subnet.is_some();
                request_opts
            };

            let req = DnsRequest::new(
                build_message(query, request_options, client_subnet, options.is_dnssec),
                request_options,
            );

            // per-NameServer 并发限制：防止单个服务器的 DnsMultiplexer 过载。
            // 每个服务器独立限制并发，避免 NameServerGroup cancel 产生的僵尸请求
            // 连锁影响其他服务器。
            let semaphore = self.semaphore.clone();
            let mut retries = 2u32;
            let mut backoff_ms = 50u64;
            let deadline = tokio::time::Instant::now() + NS_LOOKUP_DEADLINE;

            loop {
                // 等并发名额也必须受总截止时间约束；否则上游卡住时，
                // 后续查询会无限排队，出现分钟级“挂起”。
                // biased 保证空闲许可优先于取消信号被获取：有现成槽位时落选任务照常发包完成。
                let acquire = tokio::time::timeout_at(deadline, semaphore.acquire());
                let permit_res = match &queue_cancel {
                    Some(token) => {
                        tokio::pin!(acquire);
                        tokio::select! {
                            biased;
                            res = &mut acquire => res,
                            _ = token.cancelled() => {
                                log::debug!(
                                    "[ns] queued loser cancelled on {} {} (no upstream packet sent)",
                                    query_name,
                                    query_type,
                                );
                                return Err(ProtoErrorKind::Timeout.into());
                            }
                        }
                    }
                    None => acquire.await,
                };
                let _permit = match permit_res {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        log::debug!("[ns] semaphore closed on {} {}", query_name, query_type);
                        return Err(ProtoErrorKind::NoConnections.into());
                    }
                    Err(_) => {
                        log::debug!(
                            "[ns] acquire permit timed out after {}ms on {} {}",
                            NS_LOOKUP_DEADLINE.as_millis(),
                            query_name,
                            query_type,
                        );
                        return Err(ProtoErrorKind::Timeout.into());
                    }
                };
                // 应用层总超时：包裹底层 send，连 TCP/TLS/QUIC 的连接建立阶段也受约束。
                // 上游不可达时单个查询最多挂 NS_QUERY_TIMEOUT，而不是分钟级。
                let success_at_start = self.success_count.load(Ordering::Relaxed);
                let res = match tokio::time::timeout(NS_QUERY_TIMEOUT, {
                    let ns = &self.connection;
                    ns.send(req.clone()).first_answer()
                })
                .await
                {
                    Ok(inner) => inner,
                    Err(_elapsed) => {
                        log::debug!(
                            "[ns] lookup timed out after {}ms on {} {}",
                            NS_QUERY_TIMEOUT.as_millis(),
                            query_name,
                            query_type,
                        );
                        // 超时错误不可重试：让 NameServerGroup 立即尝试下一个上游，
                        // 而不是在此上游上空耗 retries 次 × NS_QUERY_TIMEOUT。
                        Err(ProtoErrorKind::Timeout.into())
                    }
                };

                match res {
                    Ok(response) => {
                        // SERVFAIL/REFUSED 是有效的 DNS 响应，但仍视为上游失败：
                        // 记录失败以触发熔断冷却，避免对持续出错的上游反复空耗。
                        // 响应本身仍回传（无记录），由 NameServerGroup 继续尝试其它上游。
                        let took = start.elapsed();
                        match response.response_code() {
                            ResponseCode::ServFail | ResponseCode::Refused => {
                                self.record_failure(success_at_start);
                                self.record_failure_time(took);
                            }
                            _ => {
                                self.record_success();
                                self.record_success_time(took);
                            }
                        }
                        return Ok(From::<Message>::from(response.into()));
                    }
                    // Busy 是上游多路复用器瞬时过载（active_requests 超过上限）。
                    // 此情形下重试只会加剧拥塞，且 hickory 收到任意发送错误后都会把本上游
                    // 标记为 Failed 并在下次查询时强制重连（全局 200ms socket 速率限制 +
                    // TLS 握手），形成“busy → 重连 → 更慢 → 更 busy”的恶性循环。
                    // 因此 busy 不重试、不占槽等待，立即失败让 NameServerGroup 转向下一个上游。
                    Err(err) if is_busy(&err) => {
                        log::debug!(
                            "[ns] lookup busy (multiplexer overloaded), skipping {} {}",
                            query_name,
                            query_type,
                        );
                        self.record_failure_time(start.elapsed());
                        return Err(err.into());
                    }
                    Err(err)
                        if is_retryable(&err)
                            && retries > 0
                            && tokio::time::Instant::now() < deadline =>
                    {
                        retries -= 1;
                        log::debug!(
                            "[ns] lookup retryable error: {err}, retries left: {}, waiting {}ms",
                            retries,
                            backoff_ms,
                        );
                        // 持 permit 等待：阻止新请求涌入，让复用器排空或连接重建。
                        // 不丢 permit，防止其他请求立即填补空位导致 busy 死循环。
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        // 指数退避：50ms → 100ms → 200ms → 400ms → 800ms，最大 1 秒
                        backoff_ms = (backoff_ms * 2).min(1000);
                    }
                    Err(err) => {
                        // 非重试错误：否定应答算正常回答，其余（超时/SERVFAIL/IO 错误）
                        // 计入失败并触发熔断冷却。
                        let took = start.elapsed();
                        if is_negative_answer(&err) {
                            self.record_success();
                            self.record_success_time(took);
                        } else {
                            self.record_failure(success_at_start);
                            self.record_failure_time(took);
                        }
                        return Err(err.into());
                    }
                }
            }
        }
    }

    #[async_trait::async_trait]
    impl GenericResolver for NameServer {
        fn options(&self) -> &ResolverOpts {
            &self.options().resolver_opts
        }

        async fn lookup<N: IntoName + Send, O: Into<LookupOptions> + Send + Clone>(
            &self,
            name: N,
            options: O,
        ) -> Result<DnsResponse, LookupError> {
            self.lookup_with_queue_cancel(name.into_name()?, options.into(), None)
                .await
        }
    }

    struct ClientHandle {
        connection: Arc<Connection>,
    }

    /// > An EDNS buffer size of 1232 bytes will avoid fragmentation on nearly all current networks.
    /// > https://dnsflagday.net/2020/
    const MAX_PAYLOAD_LEN: u16 = 1232;

    fn build_message(
        query: Query,
        request_options: DnsRequestOptions,
        client_subnet: Option<ClientSubnet>,
        is_dnssec: bool,
    ) -> Message {
        // build the message

        let mut message = Message::query();
        // TODO: This is not the final ID, it's actually set in the poll method of DNS future
        message
            .add_query(query)
            .set_recursion_desired(request_options.recursion_desired);

        // Extended dns
        if client_subnet.is_some() || request_options.use_edns || is_dnssec {
            message
                .extensions_mut()
                .get_or_insert_with(Edns::new)
                .set_max_payload(MAX_PAYLOAD_LEN)
                .set_version(0);

            if let (Some(client_subnet), Some(edns)) = (client_subnet, message.extensions_mut()) {
                edns.options_mut().insert(EdnsOption::Subnet(client_subnet));
            }

            if let (true, Some(edns)) = (is_dnssec, message.extensions_mut()) {
                edns.set_dnssec_ok(is_dnssec);
            }
        }
        message
    }
}

mod bootstrap {
    use super::*;
    use crate::{dns_url::DnsUrl, libdns::resolver::config::ResolverConfig};

    pub struct BootstrapResolver<T: GenericResolver = NameServerGroup>
    where
        T: Send + Sync,
    {
        resolver: Arc<T>,
        ip_store: RwLock<HashMap<Query, Arc<[Record]>>>,
    }

    impl<T: GenericResolver + Sync + Send> BootstrapResolver<T> {
        pub fn new(resolver: Arc<T>) -> Self {
            Self {
                resolver,
                ip_store: Default::default(),
            }
        }

        pub fn with_new_resolver(self, resolver: Arc<T>) -> Self {
            Self {
                resolver,
                ip_store: self.ip_store,
            }
        }

        pub async fn local_lookup(
            &self,
            name: Name,
            record_type: RecordType,
        ) -> Option<DnsResponse> {
            let query = Query::query(name.clone(), record_type);
            let store = self.ip_store.read().await;

            let lookup = store.get(&query).cloned();

            lookup.map(|records| DnsResponse::new_with_max_ttl(query, records.to_vec()))
        }
    }

    impl BootstrapResolver<NameServerGroup> {
        pub fn from_system_conf() -> Self {
            let (resolv_config, resolv_opts) =
                crate::libdns::resolver::system_conf::read_system_conf().unwrap_or_else(|err| {
                    warn!("read system conf failed, {}", err);

                    use crate::preset_ns::{ALIDNS, CLOUDFLARE};

                    let name_servers = ALIDNS.https().chain(CLOUDFLARE.https()).collect::<Vec<_>>();

                    (
                        ResolverConfig::from_parts(None, vec![], name_servers),
                        ResolverOpts::default(),
                    )
                });
            let mut name_servers = vec![];

            for config in resolv_config.name_servers() {
                if let Ok(ns) = NameServer::new(DnsUrl::from(config).into(), None, None, None, None)
                {
                    name_servers.push(Arc::new(ns));
                }
            }

            let resolv_opts = Arc::new(resolv_opts);

            Self::new(Arc::new(NameServerGroup {
                resolver_opts: resolv_opts.clone(),
                servers: name_servers,
            }))
        }
    }

    impl<T: GenericResolver + Sync + Send> std::ops::Deref for BootstrapResolver<T> {
        type Target = Arc<T>;

        fn deref(&self) -> &Self::Target {
            &self.resolver
        }
    }

    #[async_trait::async_trait]
    impl<T: GenericResolver + Sync + Send> GenericResolver for BootstrapResolver<T> {
        fn options(&self) -> &ResolverOpts {
            self.resolver.options()
        }

        #[inline]
        async fn lookup<N: IntoName + Send, O: Into<LookupOptions> + Send + Clone>(
            &self,
            name: N,
            options: O,
        ) -> Result<DnsResponse, LookupError> {
            let name = name.into_name()?;
            let options: LookupOptions = options.into();
            let record_type = options.record_type;
            if let Some(lookup) = self.local_lookup(name.clone(), record_type).await {
                return Ok(lookup);
            }

            match GenericResolver::lookup(self.resolver.as_ref(), name.clone(), options).await {
                Ok(lookup) => {
                    let records = lookup.records().to_vec();

                    trace!(
                        "lookup nameserver {} {}, {:?}",
                        name,
                        record_type,
                        records
                            .iter()
                            .flat_map(|r| r.data().ip_addr())
                            .collect::<Vec<_>>()
                    );

                    self.ip_store.write().await.insert(
                        Query::query(
                            {
                                let mut name = name.clone();
                                name.set_fqdn(true);
                                name
                            },
                            record_type,
                        ),
                        records.into(),
                    );

                    Ok(lookup)
                }
                err => err,
            }
        }
    }

    impl<T: GenericResolver + Sync + Send> From<Arc<T>> for BootstrapResolver<T> {
        fn from(resolver: Arc<T>) -> Self {
            Self::new(resolver)
        }
    }

    impl<T: GenericResolver + Sync + Send> From<&BootstrapResolver<T>> for Arc<T> {
        fn from(value: &BootstrapResolver<T>) -> Self {
            value.resolver.clone()
        }
    }
}

// async_trait 宏展开的生成函数在部分 clippy 版本会触发 clippy::double_must_use（宏产物误报，
// 非人为标注）；用 allow 兜底：既抑制旧版误报，又不会在新版 lint 未触发时因 expect 落空报错。
#[allow(
    clippy::double_must_use,
    reason = "async_trait 生成函数触发，宏产物误报"
)]
#[async_trait::async_trait]
pub trait GenericResolver {
    fn options(&self) -> &ResolverOpts;

    /// Lookup any RecordType
    ///
    /// # Arguments
    ///
    /// * `name` - name of the record to lookup, if name is not a valid domain name, an error will be returned
    /// * `record_type` - type of record to lookup, all RecordData responses will be filtered to this type
    ///
    /// # Returns
    ///
    ///  A future for the returned Lookup RData
    async fn lookup<N: IntoName + Send, O: Into<LookupOptions> + Send + Clone>(
        &self,
        name: N,
        options: O,
    ) -> Result<DnsResponse, LookupError>;
}

// 同上：async_trait 宏产物误报，allow 兜底。
#[allow(
    clippy::double_must_use,
    reason = "async_trait 生成函数触发，宏产物误报"
)]
#[async_trait::async_trait]
pub trait GenericResolverExt {
    /// Performs a dual-stack DNS lookup for the IP for the given hostname.
    ///
    /// See the configuration and options parameters for controlling the way in which A(Ipv4) and AAAA(Ipv6) lookups will be performed. For the least expensive query a fully-qualified-domain-name, FQDN, which ends in a final `.`, e.g. `www.example.com.`, will only issue one query. Anything else will always incur the cost of querying the `ResolverConfig::domain` and `ResolverConfig::search`.
    ///
    /// # Arguments
    /// * `host` - string hostname, if this is an invalid hostname, an error will be returned.
    async fn lookup_ip<N: IntoName + Send>(&self, host: N) -> Result<DnsResponse, LookupError>;
}

#[async_trait::async_trait]
impl<T> GenericResolverExt for T
where
    T: GenericResolver + Sync,
{
    /// * `host` - string hostname, if this is an invalid hostname, an error will be returned.
    async fn lookup_ip<N: IntoName + Send>(&self, host: N) -> Result<DnsResponse, LookupError> {
        let mut finally_ip_addr: Option<Record> = None;
        let maybe_ip = host.to_ip();
        let maybe_name: Result<Name, ProtoError> = host.into_name();

        // if host is a ip address, return directly.
        if let Some(ip_addr) = maybe_ip {
            let ip_addr = ip_addr.into();
            let name = maybe_name.clone().unwrap_or_default();
            let record = Record::from_rdata(name.clone(), MAX_TTL, Clone::clone(&ip_addr));

            // if ndots are greater than 4, then we can't assume the name is an IpAddr
            //   this accepts IPv6 as well, b/c IPv6 can take the form: 2001:db8::198.51.100.35
            //   but `:` is not a valid DNS character, so technically this will fail parsing.
            //   TODO: should we always do search before returning this?
            if self.options().ndots > 4 {
                finally_ip_addr = Some(record);
            } else {
                let query = Query::query(name, ip_addr.record_type());
                let lookup = DnsResponse::new_with_max_ttl(query, vec![record]);
                return Ok(lookup);
            }
        }

        let name = match (maybe_name, finally_ip_addr.as_ref()) {
            (Ok(name), _) => name,
            (Err(_), Some(ip_addr)) => {
                // it was a valid IP, return that...
                let query = Query::query(ip_addr.name().clone(), ip_addr.record_type());
                let lookup = DnsResponse::new_with_max_ttl(query, vec![ip_addr.clone()]);
                return Ok(lookup);
            }
            (Err(err), None) => {
                return Err(err.into());
            }
        };

        let strategy = self.options().ip_strategy;
        use crate::libdns::resolver::config::LookupIpStrategy::*;

        match strategy {
            Ipv4Only => self.lookup(name.clone(), RecordType::A).await,
            Ipv6Only => self.lookup(name.clone(), RecordType::AAAA).await,
            Ipv4AndIpv6 => {
                use futures_util::future::{Either, select};
                match select(
                    self.lookup(name.clone(), RecordType::A),
                    self.lookup(name.clone(), RecordType::AAAA),
                )
                .await
                {
                    Either::Left((res, _)) => res,
                    Either::Right((res, _)) => res,
                }
            }
            Ipv6thenIpv4 => match self.lookup(name.clone(), RecordType::AAAA).await {
                Ok(lookup) => Ok(lookup),
                Err(_err) => self.lookup(name.clone(), RecordType::A).await,
            },
            Ipv4thenIpv6 => match self.lookup(name.clone(), RecordType::A).await {
                Ok(lookup) => Ok(lookup),
                Err(_err) => self.lookup(name.clone(), RecordType::AAAA).await,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_per_nameserver_concurrency_only_raises_direct_unicast_udp() {
        use std::str::FromStr;

        // 无代理直连 UDP 走持久 UdpMuxStream，使用更高的在途许可上限。
        for url in ["udp://1.1.1.1:53", "udp://1.1.1.1:53?ip=1.1.1.1"] {
            let u = crate::dns_url::DnsUrl::from_str(url).unwrap();
            assert_eq!(
                per_nameserver_concurrency(&u, false),
                PER_NAMESERVER_UDP_MUX_CONCURRENCY,
                "url={url}"
            );
        }

        // 有代理的 UDP 仍走 UdpClientStream，保持保守的 24 许可避免 mpsc Busy。
        for url in ["udp://1.1.1.1:53", "udp://1.1.1.1:53?ip=1.1.1.1"] {
            let u = crate::dns_url::DnsUrl::from_str(url).unwrap();
            assert_eq!(
                per_nameserver_concurrency(&u, true),
                PER_NAMESERVER_UDP_CONCURRENCY,
                "url={url}"
            );
        }

        // TCP/TLS/组播 UDP 无论是否代理都保持 12。
        for url in [
            "tcp://1.1.1.1:53",
            "tls://1.1.1.1:853",
            "udp://224.0.0.251:5353",
        ] {
            let u = crate::dns_url::DnsUrl::from_str(url).unwrap();
            for has_proxy in [false, true] {
                assert_eq!(
                    per_nameserver_concurrency(&u, has_proxy),
                    PER_NAMESERVER_CONCURRENCY,
                    "url={url} has_proxy={has_proxy}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_name_server_group_empty_lookup_no_panic() {
        use super::GenericResolver;
        use super::name_server_group::NameServerGroup;
        // 空上游组必须返回错误，而非在 mpsc::channel(0) 处 panic。
        let group = NameServerGroup::default();
        let result = group.lookup("example.com", LookupOptions::default()).await;
        assert!(result.is_err(), "空上游组 lookup 应返回错误而非 panic");
    }

    use crate::{
        dns_url::DnsUrl,
        preset_ns::{ALIDNS, CLOUDFLARE},
        third_ext::{FutureJoinAllExt, FutureTimeoutExt},
    };
    use std::net::IpAddr;
    use std::str::FromStr;

    use crate::libdns::proto::{op::MessageType, rr::RData};
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::UdpSocket;
    use tokio::task::JoinHandle;

    /// 启动只回答 `requests` 次的本地 UDP DNS 服务，返回地址与任务句柄。
    /// 用真实 UDP 往返覆盖 NameServer 的建连、超时和统计路径，不依赖外网。
    async fn spawn_udp_dns_server(
        response_code: ResponseCode,
        delay: Duration,
        answer: Ipv4Addr,
        requests: usize,
    ) -> (SocketAddr, JoinHandle<()>) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            for _ in 0..requests {
                let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                    return;
                };
                let request = Message::from_vec(&buf[..len]).unwrap();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }

                let mut response =
                    Message::new(request.id(), MessageType::Response, request.op_code());
                response.set_response_code(response_code);
                response.set_recursion_desired(request.recursion_desired());
                response.set_recursion_available(true);
                for query in request.queries() {
                    response.add_query(query.clone());
                    if response_code == ResponseCode::NoError {
                        response.add_answer(Record::from_rdata(
                            query.name().clone(),
                            60,
                            RData::A(answer.into()),
                        ));
                    }
                }
                let _ = socket.send_to(&response.to_vec().unwrap(), peer).await;
            }
        });
        (addr, handle)
    }

    fn local_name_server(addr: SocketAddr) -> Arc<NameServer> {
        let info = NameServerInfo::from(DnsUrl::from_str(&format!("udp://{addr}")).unwrap());
        Arc::new(NameServer::new(info, None, None, None, None).unwrap())
    }

    #[tokio::test]
    async fn test_local_udp_nameserver_success_and_stats() {
        let answer = Ipv4Addr::new(192, 0, 2, 1);
        let (addr, server) =
            spawn_udp_dns_server(ResponseCode::NoError, Duration::ZERO, answer, 1).await;
        let ns = local_name_server(addr);

        let response = ns.lookup("example.com.", RecordType::A).await.unwrap();
        assert_eq!(
            response.ip_addrs(),
            vec![IpAddr::V4(answer)],
            "local UDP answer should be decoded"
        );
        assert_eq!(ns.query_count(), 1);
        assert_eq!(ns.success_count(), 1);
        assert_eq!(ns.failure_count(), 0);
        assert!(ns.avg_time_ms() < NS_QUERY_TIMEOUT.as_millis() as f64);
        assert!(!ns.is_failing());

        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_queue_cancel_only_aborts_when_permit_unavailable() {
        // 服务端应答 2 次：一次是空闲许可即使 token 已取消也照常完成的查询，
        // 一次是释放许可后的正常查询。
        let answer = Ipv4Addr::new(192, 0, 2, 7);
        let (addr, server) =
            spawn_udp_dns_server(ResponseCode::NoError, Duration::ZERO, answer, 2).await;
        let ns = local_name_server(addr);
        let semaphore = ns.semaphore_handle();
        let opts: LookupOptions = RecordType::A.into();

        // 1) 许可全部占满 + token 已取消：立即退出，不发包、不计数、不误报失败。
        let held: Vec<_> = (0..semaphore.available_permits())
            .map(|_| semaphore.try_acquire().unwrap())
            .collect();
        let cancelled = tokio_util::sync::CancellationToken::new();
        cancelled.cancel();
        let start = Instant::now();
        let res = ns
            .lookup_with_queue_cancel(
                "queued.example.".parse().unwrap(),
                opts.clone(),
                Some(cancelled.clone()),
            )
            .await;
        assert!(res.is_err(), "许可满且已取消的排队任务应退出");
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(ns.query_count(), 0);
        assert_eq!(ns.failure_count(), 0);

        // 2) 释放许可后立即恢复正常查询，确认被取消的 acquire 未泄漏许可。
        drop(held);
        ns.lookup("after-release.example.", RecordType::A)
            .await
            .unwrap();
        assert_eq!(ns.query_count(), 1);

        // 3) 空闲许可 + token 已取消：biased 优先取许可，落选任务仍自然完成。
        let res2 = ns
            .lookup_with_queue_cancel(
                "free-permit.example.".parse().unwrap(),
                opts,
                Some(cancelled),
            )
            .await
            .expect("有空闲许可时不应响应排队取消");
        assert_eq!(res2.ip_addrs(), vec![IpAddr::V4(answer)]);
        assert_eq!(ns.query_count(), 2);
        assert_eq!(ns.success_count(), 2);
        assert_eq!(ns.failure_count(), 0);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_local_udp_servfail_opens_circuit_breaker() {
        let (addr, server) = spawn_udp_dns_server(
            ResponseCode::ServFail,
            Duration::ZERO,
            Ipv4Addr::UNSPECIFIED,
            NS_FAIL_THRESHOLD as usize,
        )
        .await;
        let ns = local_name_server(addr);

        for _ in 0..NS_FAIL_THRESHOLD {
            let result = ns.lookup("example.com.", RecordType::A).await;
            assert!(
                result.is_err(),
                "SERVFAIL without records is surfaced as an upstream error"
            );
        }
        assert_eq!(ns.failure_count(), NS_FAIL_THRESHOLD as u64);
        assert_eq!(ns.success_count(), 0);
        assert!(ns.is_failing(), "consecutive SERVFAIL should open breaker");

        // 熔断后不再发 UDP 请求，直接返回 NoConnections。
        let skipped = ns.lookup("example.com.", RecordType::A).await;
        assert!(skipped.is_err(), "cooldown lookup should fail fast");
        assert_eq!(ns.query_count(), NS_FAIL_THRESHOLD as u64);

        server.await.unwrap();
    }

    /// 每个报文独立 spawn 回复任务的 UDP mock：`bad.*` 返回 ServFail（慢），其余回 A 记录（快）。
    /// 返回的 JoinHandle 在测试结束时需 `abort()`。
    async fn spawn_concurrent_rule_dns_server(
        good_delay: Duration,
        bad_delay: Duration,
    ) -> (SocketAddr, JoinHandle<()>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = socket.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                    return;
                };
                let request = Message::from_vec(&buf[..len]).unwrap();
                let is_bad = request
                    .queries()
                    .first()
                    .map(|q| q.name().to_utf8().starts_with("bad."))
                    .unwrap_or(false);
                let delay = if is_bad { bad_delay } else { good_delay };
                let socket = Arc::clone(&socket);
                tokio::spawn(async move {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let mut response =
                        Message::new(request.id(), MessageType::Response, request.op_code());
                    response.set_response_code(if is_bad {
                        ResponseCode::ServFail
                    } else {
                        ResponseCode::NoError
                    });
                    response.set_recursion_desired(request.recursion_desired());
                    response.set_recursion_available(true);
                    for query in request.queries() {
                        response.add_query(query.clone());
                        if !is_bad {
                            response.add_answer(Record::from_rdata(
                                query.name().clone(),
                                60,
                                RData::A(Ipv4Addr::new(192, 0, 2, 77).into()),
                            ));
                        }
                    }
                    let _ = socket.send_to(&response.to_vec().unwrap(), peer).await;
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_failures_overlapping_successes_do_not_trip_breaker() {
        let (addr, server) =
            spawn_concurrent_rule_dns_server(Duration::from_millis(5), Duration::from_millis(60))
                .await;
        let ns = local_name_server(addr);

        // 3 个慢失败请求（60ms）与 30 个快成功请求（5ms）并发在途：失败完成时，
        // 它们各自的 60ms 在途窗口内已经发生了大量上游成功，不应拼成连续 3 连败。
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..NS_FAIL_THRESHOLD {
            let ns = Arc::clone(&ns);
            set.spawn(async move { ns.lookup("bad.example.", RecordType::A).await });
        }
        for _ in 0..30 {
            let ns = Arc::clone(&ns);
            set.spawn(async move { ns.lookup("good.example.", RecordType::A).await });
        }
        while let Some(joined) = set.join_next().await {
            drop(joined.unwrap());
        }

        assert_eq!(ns.failure_count(), NS_FAIL_THRESHOLD as u64);
        assert_eq!(ns.success_count(), 30);
        assert!(
            !ns.is_failing(),
            "isolated failures overlapping proven upstream successes must not open breaker"
        );

        // 未进入冷却：后续真实查询仍会发往上游并正常应答。
        let follow_up = ns.lookup("good.example.", RecordType::A).await;
        assert!(follow_up.is_ok());
        assert_eq!(ns.query_count(), NS_FAIL_THRESHOLD as u64 + 31);

        server.abort();
    }

    /// 固定 rcode（无 answer 记录）按指定延迟独立回复的 UDP mock；结束需 `abort()`。
    async fn spawn_fixed_rcode_dns_server(
        response_code: ResponseCode,
        delay: Duration,
    ) -> (SocketAddr, JoinHandle<()>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = socket.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                    return;
                };
                let request = Message::from_vec(&buf[..len]).unwrap();
                let socket = Arc::clone(&socket);
                tokio::spawn(async move {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let mut response =
                        Message::new(request.id(), MessageType::Response, request.op_code());
                    response.set_response_code(response_code);
                    response.set_recursion_desired(request.recursion_desired());
                    response.set_recursion_available(true);
                    for query in request.queries() {
                        response.add_query(query.clone());
                    }
                    let _ = socket.send_to(&response.to_vec().unwrap(), peer).await;
                });
            }
        });
        (addr, handle)
    }

    fn group_with_servers(servers: Vec<Arc<NameServer>>) -> NameServerGroup {
        NameServerGroup {
            resolver_opts: Arc::new(ResolverOpts::default()),
            servers,
        }
    }

    #[tokio::test]
    async fn test_group_lookup_nxdomain_not_overwritten_by_late_servfail() {
        let (nx_addr, nx_srv) =
            spawn_fixed_rcode_dns_server(ResponseCode::NXDomain, Duration::from_millis(10)).await;
        let (sf_addr, sf_srv) =
            spawn_fixed_rcode_dns_server(ResponseCode::ServFail, Duration::from_millis(150)).await;
        let group =
            group_with_servers(vec![local_name_server(nx_addr), local_name_server(sf_addr)]);

        let res = group.lookup("missing.example.", RecordType::TXT).await;
        let err = res.expect_err("NXDOMAIN lookup should return Err");
        assert_eq!(
            group_negative_response_code(&err),
            Some(ResponseCode::NXDomain),
            "late ServFail must not overwrite upstream NXDOMAIN"
        );

        nx_srv.abort();
        sf_srv.abort();
    }

    #[tokio::test]
    async fn test_group_lookup_nodata_not_overwritten_by_late_refused() {
        let (nd_addr, nd_srv) =
            spawn_fixed_rcode_dns_server(ResponseCode::NoError, Duration::from_millis(10)).await;
        let (rf_addr, rf_srv) =
            spawn_fixed_rcode_dns_server(ResponseCode::Refused, Duration::from_millis(150)).await;
        let group =
            group_with_servers(vec![local_name_server(nd_addr), local_name_server(rf_addr)]);

        let res = group.lookup("nodata-txt.example.", RecordType::TXT).await;
        let err = res.expect_err("NODATA without records is surfaced as NoRecordsFound");
        assert_eq!(
            group_negative_response_code(&err),
            Some(ResponseCode::NoError),
            "late Refused error must not overwrite upstream NODATA"
        );

        nd_srv.abort();
        rf_srv.abort();
    }

    #[tokio::test]
    async fn test_group_lookup_all_transient_errors_still_returns_error() {
        let (sf1_addr, sf1_srv) =
            spawn_fixed_rcode_dns_server(ResponseCode::ServFail, Duration::from_millis(10)).await;
        let (sf2_addr, sf2_srv) =
            spawn_fixed_rcode_dns_server(ResponseCode::ServFail, Duration::from_millis(150)).await;
        let group = group_with_servers(vec![
            local_name_server(sf1_addr),
            local_name_server(sf2_addr),
        ]);

        let res = group.lookup("servfail.example.", RecordType::TXT).await;
        let err = res.expect_err("all upstreams failing must return an error");
        assert_eq!(
            group_negative_response_code(&err),
            Some(ResponseCode::ServFail)
        );

        sf1_srv.abort();
        sf2_srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_failures_without_successes_trip_breaker() {
        let (addr, server) =
            spawn_concurrent_rule_dns_server(Duration::from_millis(30), Duration::from_millis(30))
                .await;
        let ns = local_name_server(addr);

        // 3 个并发失败期间没有任何成功完成（上游真正无响应），仍应立即触发熔断。
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..NS_FAIL_THRESHOLD {
            let ns = Arc::clone(&ns);
            set.spawn(async move { ns.lookup("bad.example.", RecordType::A).await });
        }
        while let Some(joined) = set.join_next().await {
            drop(joined.unwrap());
        }

        assert_eq!(ns.failure_count(), NS_FAIL_THRESHOLD as u64);
        assert_eq!(ns.success_count(), 0);
        assert!(
            ns.is_failing(),
            "concurrent failures without successes must trip breaker"
        );

        let skipped = ns.lookup("bad.example.", RecordType::A).await;
        assert!(skipped.is_err(), "cooldown lookup should fail fast");
        assert_eq!(ns.query_count(), NS_FAIL_THRESHOLD as u64);

        server.abort();
    }

    #[tokio::test]
    async fn test_group_returns_first_non_empty_answer() {
        let fast_answer = Ipv4Addr::new(192, 0, 2, 10);
        let slow_answer = Ipv4Addr::new(192, 0, 2, 20);
        let (fast, fast_server) =
            spawn_udp_dns_server(ResponseCode::NoError, Duration::ZERO, fast_answer, 2).await;
        let (slow, slow_server) = spawn_udp_dns_server(
            ResponseCode::NoError,
            // 2 秒足够让本机快上游先回包，又不会顶到 3 秒的单次查询超时；
            // 原来 150ms 在 Windows 高负载下会被 socket 创建节流反超，测试随机拿到慢应答。
            Duration::from_secs(2),
            slow_answer,
            1,
        )
        .await;

        // 先把快上游的连接建好，避免组内竞速时把 UDP socket 创建耗时算进快慢比较。
        let fast_ns = local_name_server(fast);
        let warmup = fast_ns
            .lookup("warmup.example.", RecordType::A)
            .await
            .unwrap();
        assert_eq!(warmup.ip_addrs(), vec![IpAddr::V4(fast_answer)]);

        let group = NameServerGroup {
            resolver_opts: Arc::new(ResolverOpts::default()),
            servers: vec![fast_ns, local_name_server(slow)],
        };
        let response = group.lookup("example.com.", RecordType::A).await.unwrap();
        assert_eq!(
            response.ip_addrs(),
            vec![IpAddr::V4(fast_answer)],
            "group should return the first non-empty answer"
        );

        fast_server.await.unwrap();
        slow_server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Internet access; run with --ignored"]
    async fn test_with_default() {
        let client = DnsClient::builder().build().await;
        let lookup_ip = client
            .lookup("dns.alidns.com", RecordType::A)
            .await
            .unwrap();
        assert!(
            lookup_ip
                .ip_addrs()
                .into_iter()
                .any(|i| i == "223.5.5.5".parse::<IpAddr>().unwrap()
                    || i == "223.6.6.6".parse::<IpAddr>().unwrap())
        );
    }

    async fn query_google(client: &DnsClient) -> bool {
        let name = "dns.google";
        let addrs = match client
            .lookup_ip(name)
            .timeout(std::time::Duration::from_secs(5))
            .await
        {
            Ok(Ok(lookup)) => lookup
                .ip_addrs()
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(" "),
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        };
        // println!("name: {} addrs => {}", name, addrs);
        addrs.contains("8.8.8.8") || addrs.contains("8.8.4.4")
    }

    async fn query_alidns(client: &DnsClient) -> bool {
        let name = "dns.alidns.com";
        let addrs = match client
            .lookup_ip(name)
            .timeout(std::time::Duration::from_secs(5))
            .await
        {
            Ok(Ok(lookup)) => lookup
                .ip_addrs()
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(" "),
            Ok(Err(e)) => e.to_string(),
            Err(e) => e.to_string(),
        };

        // println!("name: {} addrs => {}", name, addrs);
        addrs.contains("223.5.5.5") || addrs.contains("223.6.6.6")
    }

    #[tokio::test]
    #[cfg(feature = "dns-over-tls")]
    #[ignore = "requires stable external network connectivity to multiple DNS-over-TLS providers"]
    async fn test_nameserver_tls_resolve() {
        let urls = [
            DnsUrl::from_str("tls://dns.google?enable_sni=false").unwrap(),
            DnsUrl::from_str("tls://dns.cloudflare.com?enable_sni=false").unwrap(),
            DnsUrl::from_str("tls://dns.quad9.net?enable_sni=false").unwrap(),
            DnsUrl::from_str("tls://dns.alidns.com").unwrap(),
            DnsUrl::from_str("tls://dot.pub").unwrap(),
        ];

        let results = urls
            .into_iter()
            .map(|url| async move {
                let client = DnsClient::builder().add_server(url).build().await;
                query_google(&client).await && query_alidns(&client).await
            })
            .join_all()
            .await;

        let total = results.len() as f32;
        let success = results.into_iter().filter(|r| *r).count();
        println!("test_nameserver_tls_resolve, success: {success}/{total}");
        assert!(success > 0);
    }

    #[tokio::test]
    #[cfg(feature = "dns-over-https")]
    #[ignore = "requires stable external network connectivity to multiple DNS-over-HTTPS providers"]
    async fn test_nameserver_https_resolve() {
        let urls = [
            DnsUrl::from_str("https://dns.cloudflare.com/dns-query").unwrap(),
            DnsUrl::from_str("https://dns.alidns.com/dns-query").unwrap(),
            DnsUrl::from_str("https://223.5.5.5/dns-query").unwrap(),
            DnsUrl::from_str("https://doh.pub/dns-query").unwrap(),
            DnsUrl::from_str("https://dns.adguard-dns.com/dns-query").unwrap(),
            DnsUrl::from_str("https://dns.quad9.net/dns-query").unwrap(),
        ];

        let results = urls
            .into_iter()
            .map(|url| async move {
                let client = DnsClient::builder().add_server(url).build().await;
                query_google(&client).await && query_alidns(&client).await
            })
            .join_all()
            .await;

        assert!(results.into_iter().any(|r| r));
    }

    #[tokio::test]
    #[cfg(feature = "dns-over-h3")]
    #[ignore = "requires stable external network connectivity (H3/QUIC may be blocked by firewalls)"]
    async fn test_nameserver_h3_resolve() {
        let urls = [DnsUrl::from_str("h3://dns.adguard-dns.com/dns-query").unwrap()];

        let results = urls
            .into_iter()
            .map(|url| async move {
                let client = DnsClient::builder().add_server(url).build().await;
                query_google(&client).await && query_alidns(&client).await
            })
            .join_all()
            .await;

        assert!(results.into_iter().all(|r| r));
    }

    #[tokio::test]
    #[cfg(feature = "dns-over-h3")]
    async fn test_nameserver_h3_with_ipv6_address_resolve() {
        // Skip the test if the IPv6 address is not reachable.
        if crate::infra::ping::ping(
            "https://2001:4860:4860::8888".parse().unwrap(),
            Default::default(),
        )
        .await
        .is_err()
        {
            return;
        }

        let urls = [DnsUrl::from_str("h3://[2001:4860:4860::8888]").unwrap()];

        let results = urls
            .into_iter()
            .map(|url| async move {
                let client = DnsClient::builder().add_server(url).build().await;
                query_google(&client).await && query_alidns(&client).await
            })
            .join_all()
            .await;

        assert!(results.into_iter().all(|r| r));
    }

    #[tokio::test]
    #[ignore = "requires stable external network connectivity (Cloudflare/AliDNS may be blocked or unreliable in CI)"]
    async fn test_nameserver_cloudflare_resolve() {
        let dns_urls = CLOUDFLARE
            .ips
            .iter()
            .copied()
            .map(DnsUrl::from)
            .collect::<Vec<_>>();

        let client = DnsClient::builder().add_servers(dns_urls).build().await;
        assert!(query_google(&client).await);
        assert!(query_alidns(&client).await);
    }

    #[tokio::test]
    #[ignore = "requires stable external network connectivity (Cloudflare/AliDNS may be blocked or unreliable in CI)"]
    async fn test_nameserver_alidns_resolve() {
        let dns_urls = ALIDNS
            .ips
            .iter()
            .copied()
            .map(DnsUrl::from)
            .collect::<Vec<_>>();
        let client = DnsClient::builder().add_servers(dns_urls).build().await;
        assert!(query_google(&client).await);
        assert!(query_alidns(&client).await);
    }

    #[tokio::test]
    #[cfg(feature = "dns-over-quic")]
    #[ignore = "requires stable external network connectivity (QUIC may be blocked by firewalls)"]
    async fn test_nameserver_quic_resolve() {
        let urls = [
            DnsUrl::from_str("quic://dns.adguard-dns.com").unwrap(),
            DnsUrl::from_str("quic://unfiltered.adguard-dns.com?enable_sni=true").unwrap(),
        ];

        let results = urls
            .into_iter()
            .map(|url| async move {
                let client = DnsClient::builder().add_server(url).build().await;
                query_google(&client).await && query_alidns(&client).await
            })
            .join_all()
            .await;

        assert!(results.into_iter().all(|r| r));
    }

    #[tokio::test]
    #[cfg(feature = "dns-over-quic")]
    #[ignore = "requires stable external network connectivity (QUIC may be blocked by firewalls)"]
    async fn test_nameserver_quic_over_proxy_resolve() {
        let urls = [
            DnsUrl::from_str("quic://dns.adguard-dns.com").unwrap(),
            DnsUrl::from_str("quic://unfiltered.adguard-dns.com?enable_sni=true").unwrap(),
        ];

        let results = urls
            .into_iter()
            .map(|url| async move {
                let client = DnsClient::builder().add_server(url).build().await;
                query_google(&client).await && query_alidns(&client).await
            })
            .join_all()
            .await;

        assert!(results.into_iter().all(|r| r));
    }

    fn no_records_err(code: ResponseCode) -> ProtoError {
        use crate::libdns::proto::NoRecords;
        let query = Query::query(
            Name::from_ascii("nonexistent.example.com.").unwrap(),
            RecordType::A,
        );
        ProtoError::from(ProtoErrorKind::NoRecordsFound(NoRecords::new(query, code)))
    }

    #[test]
    fn test_negative_answer_is_not_an_upstream_failure() {
        // NXDOMAIN（域名不存在）与 NODATA（该类型无记录）都是上游的正常回答，
        // 绝不能计入熔断失败计数，否则一批不存在的域名就会打死健康上游。
        assert!(is_negative_answer(&no_records_err(ResponseCode::NXDomain)));
        assert!(is_negative_answer(&no_records_err(ResponseCode::NoError)));
    }

    #[test]
    fn test_servfail_and_timeout_are_upstream_failures() {
        // SERVFAIL/REFUSED 说明上游没能完成解析，超时说明链路故障：仍需触发熔断。
        assert!(!is_negative_answer(&no_records_err(ResponseCode::ServFail)));
        assert!(!is_negative_answer(&no_records_err(ResponseCode::Refused)));
        assert!(!is_negative_answer(&ProtoError::from(
            ProtoErrorKind::Timeout
        )));
        assert!(!is_negative_answer(&ProtoError::from(ProtoErrorKind::Busy)));
    }

    // #[test]
    // fn test_bootstrap_resolver() {
    //     assert_eq!(bootstrap::RESOLVER.deref(), &99);
    //     *once_cell::sync::Lazy::force_mut(&mut lazy) = 88;
    //     assert_eq!(bootstrap::RESOLVER.deref(), &88);
    // }
}
