use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::{borrow::Borrow, net::IpAddr, time::Duration};

use crate::dns_client::{LookupOptions, NameServer};

use crate::infra::ipset::{IpMap, IpSet};
use crate::infra::ping::{PingError, PingOutput};
use crate::{
    config::{ResponseMode, SpeedCheckMode, SpeedCheckModeList},
    dns::*,
    dns_client::{DnsClient, GenericResolver, NameServerGroup},
    dns_error::LookupError,
    log::{debug, error, trace},
    middleware::*,
};

use crate::libdns::proto::rr::domain::usage::LOCAL;
use crate::libdns::proto::{AuthorityData, op::ResponseCode, rr::rdata::opt::EdnsCode};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt, future::BoxFuture};
use rr::rdata::opt::EdnsOption;
use tokio::time::sleep;

pub struct NameServerMiddleware {
    client: DnsClient,
}

impl NameServerMiddleware {
    pub fn new(client: DnsClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl Middleware<DnsContext, DnsRequest, DnsResponse, DnsError> for NameServerMiddleware {
    #[inline]
    async fn handle(
        &self,
        ctx: &mut DnsContext,
        req: &DnsRequest,
        _next: crate::middleware::Next<'_, DnsContext, DnsRequest, DnsResponse, DnsError>,
    ) -> Result<DnsResponse, DnsError> {
        let name: &Name = req.query().name().borrow();
        let rtype = req.query().query_type();

        let client = &self.client;

        if rtype.is_ip_addr()
            && let Some(lookup) = client.lookup_nameserver(name.clone(), rtype).await
        {
            debug!(
                "[ns] lookup {} {} -> {:?}",
                name,
                rtype,
                lookup
                    .answers()
                    .iter()
                    .filter_map(|record| record.data().ip_addr())
                    .collect::<Vec<_>>()
            );
            ctx.no_cache = true;
            return Ok(lookup);
        }

        let lookup_options = LookupOptions {
            is_dnssec: req.is_dnssec(),
            record_type: rtype,
            client_subnet: req
                .extensions()
                .as_ref()
                .and_then(|edns| {
                    edns.option(EdnsCode::Subnet).and_then(|opt| match opt {
                        EdnsOption::Subnet(subnet) => Some(*subnet),
                        _ => None,
                    })
                })
                .or_else(|| ctx.domain_rule.get_ref(|r| r.subnet.as_ref()).cloned()),
        };

        // skip nameserver rule
        if ctx.server_opts.no_rule_nameserver() {
            return client.lookup(name.clone(), lookup_options).await;
        }

        let group_name = ctx.server_group_name().to_string();

        let name_server = {
            let in_local_domain = ctx
                .cfg()
                .local_domain()
                .map(|suffix| suffix.zone_of(name))
                .unwrap_or_default();

            let name_server = if (ctx.cfg().mdns_lookup() && LOCAL.zone_of(name)) || in_local_domain
            {
                client.get_server_group("mdns").await
            } else {
                None
            };

            let name_server = match name_server {
                Some(ns) => Some(ns),
                None => client.get_server_group(group_name.as_ref()).await,
            };

            match name_server {
                Some(ns) => ns,
                None => {
                    error!("no available nameserver found for {}", name);
                    return Err(ProtoErrorKind::NoConnections.into());
                }
            }
        };

        trace!(
            "query name: {} type: {}{} via [Group: {}]",
            name,
            rtype,
            match lookup_options.client_subnet.as_ref() {
                Some(subnet) => format!("\tsubnet: {}/{}", subnet.addr(), subnet.scope_prefix()),
                None => String::with_capacity(0),
            },
            group_name
        );

        ctx.source = LookupFrom::Server(group_name.to_string());

        if rtype.is_ip_addr() {
            let cfg = ctx.cfg();
            let (ignore_ip, blacklist_ip, whitelist_ip) = cfg.ip_rule_sets_for(req.src().ip());

            let mut opts = match ctx.domain_rule.as_ref() {
                Some(rule) => LookupIpOptions {
                    response_strategy: rule
                        .get(|n| n.response_mode)
                        .unwrap_or_else(|| cfg.response_mode()),
                    speed_check_mode: match rule.speed_check_mode.as_ref() {
                        Some(mode) => Some(mode.clone()),
                        None => cfg.speed_check_mode().cloned(),
                    },
                    no_speed_check: ctx.server_opts.no_speed_check(),
                    ignore_ip: ignore_ip.clone(),
                    blacklist_ip: blacklist_ip.clone(),
                    whitelist_ip: whitelist_ip.clone(),
                    ip_alias: cfg.ip_alias().clone(),
                    lookup_options,
                },
                None => LookupIpOptions {
                    response_strategy: cfg.response_mode(),
                    speed_check_mode: cfg.speed_check_mode().cloned(),
                    no_speed_check: ctx.server_opts.no_speed_check(),
                    ignore_ip: ignore_ip.clone(),
                    blacklist_ip: blacklist_ip.clone(),
                    whitelist_ip: whitelist_ip.clone(),
                    ip_alias: cfg.ip_alias().clone(),
                    lookup_options,
                },
            };

            if ctx.server_opts.is_background {
                opts.response_strategy = ResponseMode::FastestIp;
            }

            lookup_ip(name_server.deref(), name.clone(), &opts).await
        } else {
            name_server.lookup(name.clone(), lookup_options).await
        }
        .map(|res| res.with_name_server_group(group_name.to_string()))
    }
}

#[derive(Clone)]
struct LookupIpOptions {
    response_strategy: ResponseMode,
    speed_check_mode: Option<SpeedCheckModeList>,
    no_speed_check: bool,
    ignore_ip: Arc<IpSet>,
    whitelist_ip: Arc<IpSet>,
    blacklist_ip: Arc<IpSet>,
    ip_alias: Arc<IpMap<Arc<[IpAddr]>>>,
    lookup_options: LookupOptions,
}

impl Deref for LookupIpOptions {
    type Target = LookupOptions;

    fn deref(&self) -> &Self::Target {
        &self.lookup_options
    }
}

impl From<LookupIpOptions> for LookupOptions {
    fn from(value: LookupIpOptions) -> Self {
        value.lookup_options
    }
}

impl From<&LookupIpOptions> for LookupOptions {
    fn from(value: &LookupIpOptions) -> Self {
        value.lookup_options.clone()
    }
}

/// IP 查询策略执行结果
enum IpStrategyResult {
    /// 直接返回完整 DNS 响应（FastestResponse 策略或 FirstPing 单 IP 场景）
    DirectResponse(Box<DnsResponse>),
    /// 选出了最优 IP，附带成功和失败的任务结果
    SelectedIp(IpAddr, Vec<DnsResponse>, Vec<DnsError>),
    /// 无明确最优 IP，回退到按响应顺序返回
    Fallback(Vec<DnsResponse>, Vec<DnsError>),
    Error(LookupError),
}

/// 将 IpStrategyResult 转换为标准 Result<DnsResponse, LookupError>
fn handle_strategy_result(result: IpStrategyResult) -> Result<DnsResponse, LookupError> {
    match result {
        IpStrategyResult::DirectResponse(response) => Ok(*response),
        IpStrategyResult::SelectedIp(selected_ip, ok_tasks, _err_tasks) => {
            let mut ok_tasks = ok_tasks;
            let found = ok_tasks.iter().position(|res| {
                res.answers()
                    .iter()
                    .any(|r| matches!(r.data().ip_addr(), Some(ip) if ip == selected_ip))
            });

            if let Some(index) = found {
                let mut res = ok_tasks.swap_remove(index);
                if let Some(record) = res
                    .take_answers()
                    .into_iter()
                    .find(|r| matches!(r.data().ip_addr(), Some(ip) if ip == selected_ip))
                {
                    res.add_answer(record);
                    return Ok(res);
                }
            }

            // selected_ip 来自 ok_tasks 的应答，正常不会走到这里；若上游应答在
            // 过滤/别名展开后发生变化，退回第一个可用应答，避免 panic 整个进程。
            error!(
                "selected ip {} not found in answers, fall back to the first response",
                selected_ip
            );
            ok_tasks
                .into_iter()
                .next()
                .ok_or_else(|| ProtoErrorKind::NoConnections.into())
        }
        IpStrategyResult::Fallback(ok_tasks, err_tasks) => match ok_tasks.into_iter().next() {
            Some(lookup) => Ok(lookup),
            None => match err_tasks.into_iter().next() {
                Some(err) => Err(err),
                // 无成功也无失败结果（理论不可达，但避免 panic）：视作无可用上游。
                None => Err(ProtoErrorKind::NoConnections.into()),
            },
        },
        IpStrategyResult::Error(err) => Err(err),
    }
}

async fn lookup_ip(
    server: &NameServerGroup,
    name: Name,
    options: &LookupIpOptions,
) -> Result<DnsResponse, LookupError> {
    use ResponseMode::*;

    assert!(options.record_type.is_ip_addr());

    if server.is_empty() {
        return Err(ProtoErrorKind::NoConnections.into());
    }

    // 本函数按单个上游并发查询，不经过 NameServerGroup::lookup，因此要在这里
    // 做同样的熔断半开：否则整组冷却时每条 A/AAAA 查询都会在 µs 级失败。
    server.allow_probe_if_all_cooling();

    // 速度检查忽略逻辑
    let response_strategy = if options.no_speed_check || options.speed_check_mode.is_none() {
        FastestResponse
    } else {
        options.response_strategy
    };

    let speed_check_mode = options
        .speed_check_mode
        .as_ref()
        .map(|m| m.as_slice())
        .unwrap_or_default();

    let (response_strategy, speed_check_mode) = if speed_check_mode.iter().any(|m| m.is_none()) {
        (FastestResponse, &[][..])
    } else {
        (response_strategy, speed_check_mode)
    };

    let result = match response_strategy {
        FirstPing => lookup_ip_first_ping(server, &name, options, speed_check_mode).await,
        FastestIp => lookup_ip_fastest_ip(server, &name, options, speed_check_mode).await,
        FastestResponse => lookup_ip_fastest_response(server, &name, options).await,
    };

    handle_strategy_result(result)
}

/// FirstPing 策略: ping 最快 IP 优先，无 ping 结果时回退到多数 IP
async fn lookup_ip_first_ping(
    server: &NameServerGroup,
    name: &Name,
    options: &LookupIpOptions,
    speed_check_mode: &[SpeedCheckMode],
) -> IpStrategyResult {
    // 统一事件流：Ping 和 Query 合并到同一个 FuturesUnordered
    enum Event {
        Ping(Option<IpAddr>),
        Query(Box<Result<DnsResponse, LookupError>>),
    }

    let mut events: FuturesUnordered<BoxFuture<'_, Event>> = server
        .iter()
        .map(|ns| {
            async {
                Event::Query(Box::new(
                    per_nameserver_lookup_ip(ns, name.clone(), options, None).await,
                ))
            }
            .boxed()
        })
        .collect();

    let mut ok_tasks: Vec<DnsResponse> = vec![];
    let mut err_tasks: Vec<DnsError> = vec![];
    let mut fastest_ip: Option<IpAddr> = None;

    while let Some(event) = events.next().await {
        match event {
            Event::Ping(ip) => {
                fastest_ip = ip;
                break; // ping 一旦返回，立即结束
            }
            Event::Query(res) => match *res {
                Ok(lookup) => {
                    let ip_addrs = lookup.ip_addrs();
                    if ip_addrs.len() == 1 {
                        return IpStrategyResult::DirectResponse(Box::new(lookup));
                    }
                    ok_tasks.push(lookup);
                    // 该 nameserver 返回多个 IP，发起 ping 测速
                    events.push(
                        async move {
                            Event::Ping(
                                multi_mode_ping_fastest(
                                    name.clone(),
                                    ip_addrs,
                                    speed_check_mode.to_vec(),
                                )
                                .await,
                            )
                        }
                        .boxed(),
                    );
                }
                Err(err) => {
                    err_tasks.push(err);
                }
            },
        }
    }

    if let Some(ip) = fastest_ip {
        IpStrategyResult::SelectedIp(ip, ok_tasks, err_tasks)
    } else {
        // 无 ping 结果，选出现次数最多的 IP
        let ip = most_frequent_ip(&ok_tasks);
        match ip {
            Some(ip) => IpStrategyResult::SelectedIp(ip, ok_tasks, err_tasks),
            None => IpStrategyResult::Fallback(ok_tasks, err_tasks),
        }
    }
}

/// FastestIp 策略: 所有查询完成后选 ping 最快的 IP
async fn lookup_ip_fastest_ip(
    server: &NameServerGroup,
    name: &Name,
    options: &LookupIpOptions,
    speed_check_mode: &[SpeedCheckMode],
) -> IpStrategyResult {
    enum Event {
        Ping(Result<PingOutput, PingError>),
        Query(Box<Result<DnsResponse, LookupError>>),
    }

    let mut events: FuturesUnordered<BoxFuture<'_, Event>> = server
        .iter()
        .map(|ns| {
            async {
                Event::Query(Box::new(
                    per_nameserver_lookup_ip(ns, name.clone(), options, None).await,
                ))
            }
            .boxed()
        })
        .collect();

    let mut ok_tasks: Vec<DnsResponse> = vec![];
    let mut err_tasks: Vec<DnsError> = vec![];
    let mut ip_addr_stats: HashMap<IpAddr, u8> = HashMap::new();
    let mut fastest_ip: Option<PingOutput> = None;

    while let Some(event) = events.next().await {
        match event {
            Event::Ping(res) => {
                if let Ok(out) = res
                    && match fastest_ip.as_ref() {
                        Some(t) => out.elapsed() < t.elapsed(),
                        None => true,
                    }
                {
                    fastest_ip = Some(out);
                }
            }
            Event::Query(res) => match *res {
                Ok(lookup) => {
                    let ip_addrs = lookup.ip_addrs();
                    for &ip_addr in &ip_addrs {
                        *ip_addr_stats.entry(ip_addr).or_insert_with(|| {
                            events.push(
                                async move {
                                    Event::Ping(
                                        multi_mode_ping(
                                            name.clone(),
                                            ip_addr,
                                            speed_check_mode.to_vec(),
                                        )
                                        .await,
                                    )
                                }
                                .boxed(),
                            );
                            0u8
                        }) += 1;
                    }
                    ok_tasks.push(lookup);
                }
                Err(err) => {
                    err_tasks.push(err);
                }
            },
        }
    }

    if let Some(fastest) = fastest_ip {
        IpStrategyResult::SelectedIp(fastest.dest().ip_addr(), ok_tasks, err_tasks)
    } else {
        let ip = most_frequent_ip(&ok_tasks);
        match ip {
            Some(ip) => IpStrategyResult::SelectedIp(ip, ok_tasks, err_tasks),
            None => IpStrategyResult::Fallback(ok_tasks, err_tasks),
        }
    }
}

/// FastestResponse 整组兜底超时：略大于单上游最坏耗时（NS_LOOKUP_DEADLINE 8s +
/// 最后一次 NS_QUERY_TIMEOUT 3s），保证任何情况下返回都有硬上限。
const FASTEST_RESPONSE_GROUP_TIMEOUT: Duration = Duration::from_secs(12);

/// 从 LookupError 提取 DNS 响应码。
///
/// hickory 把真实上游的无应答 `NXDomain`/`NoError` 转换为
/// `ProtoErrorKind::NoRecordsFound(NoRecords { response_code, .. })`，而
/// `LookupError::is_nx_domain()` 只匹配 `ResponseCode` 变体，不能单独依赖。
fn negative_response_code(err: &LookupError) -> Option<ResponseCode> {
    match err {
        LookupError::ResponseCode(code) => Some(*code),
        LookupError::Proto(p) => match p.kind() {
            ProtoErrorKind::NoRecordsFound(no_records) => Some(no_records.response_code),
            _ => None,
        },
        _ => None,
    }
}

/// 是否为明确 NXDOMAIN（域名不存在）。只有 NXDOMAIN 可作为「两个独立上游结论一致」
/// 提前终止整组的依据；Timeout / Busy / IO（如本机 ICMP 10054）/ NoConnections /
/// NODATA 都可能只是单上游或本机瞬时状态，不能据此丢弃仍在查询的健康上游。
fn is_nxdomain_error(err: &LookupError) -> bool {
    negative_response_code(err) == Some(ResponseCode::NXDomain)
}

/// 是否为正常否定结论（NXDOMAIN 或 NODATA）。这类结论是上游的正常回答，不应被随后
/// 到达的 Timeout / IO / Busy / ServFail 等错误覆盖。
fn is_negative_answer_error(err: &LookupError) -> bool {
    matches!(
        negative_response_code(err),
        Some(ResponseCode::NoError | ResponseCode::NXDomain)
    )
}

/// FastestResponse 策略: 返回第一个 NoError 响应，全失败则优先返回否定结论再返回错误。
///
/// 每个上游查询放到独立任务里执行，通过 mpsc 回传结果：首个有效应答返回后，
/// 落选任务不会被 drop/cancel，而是自然完成并释放 DnsMultiplexer 槽位与统计终态
/// （直接 FuturesUnordered 提前 return 会 drop 在途 `ns.send`，制造取消中的请求）。
/// 唯一例外：组查询结束（返回或超时）后仍卡在每上游许可队列里、尚未发包的任务
/// 通过 queue_cancel 干净退出，不再补发客户端早已拿到答案的报文。
async fn lookup_ip_fastest_response(
    server: &NameServerGroup,
    name: &Name,
    options: &LookupIpOptions,
) -> IpStrategyResult {
    lookup_ip_fastest_response_with_timeout(server, name, options, FASTEST_RESPONSE_GROUP_TIMEOUT)
        .await
}

/// 确保组查询无论提前返回、超时回退还是 panic，都通知仍在许可排队的落选任务退出。
struct QueuedLoserCancelGuard(tokio_util::sync::CancellationToken);

impl Drop for QueuedLoserCancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn lookup_ip_fastest_response_with_timeout(
    server: &NameServerGroup,
    name: &Name,
    options: &LookupIpOptions,
    group_timeout: Duration,
) -> IpStrategyResult {
    let total = server.len();
    if total == 0 {
        return IpStrategyResult::Error(ProtoErrorKind::NoConnections.into());
    }

    let queue_cancel = tokio_util::sync::CancellationToken::new();
    let _cancel_guard = QueuedLoserCancelGuard(queue_cancel.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel(total);
    for ns in server.iter() {
        let ns = Arc::clone(ns);
        let name = name.clone();
        let options = options.clone();
        let tx = tx.clone();
        let queue_cancel = queue_cancel.clone();
        tokio::spawn(async move {
            let res =
                per_nameserver_lookup_ip(ns.as_ref(), name, &options, Some(queue_cancel)).await;
            let _ = tx.send(res).await;
        });
    }
    drop(tx);

    let mut last_ok: Option<DnsResponse> = None;
    let mut last_neg: Option<LookupError> = None;
    let mut last_error: Option<LookupError> = None;
    let mut nx_count = 0usize;
    let mut first_nx: Option<LookupError> = None;

    let collect = async {
        let mut received = 0usize;
        while let Some(res) = rx.recv().await {
            received += 1;
            match res {
                // 最快的正常应答直接返回
                Ok(response) if response.response_code() == ResponseCode::NoError => {
                    return Some(IpStrategyResult::DirectResponse(Box::new(response)));
                }
                // 非 NoError 的有效响应也先记下，不能被其它上游的错误掩盖
                Ok(response) => last_ok = Some(response),
                Err(err) if is_nxdomain_error(&err) => {
                    nx_count += 1;
                    if first_nx.is_none() {
                        first_nx = Some(err.clone());
                    }
                    if nx_count >= 2 {
                        let result = match last_ok {
                            Some(ref ok) => IpStrategyResult::DirectResponse(Box::new(ok.clone())),
                            None => IpStrategyResult::Error(first_nx.clone().unwrap_or(err)),
                        };
                        return Some(result);
                    }
                }
                Err(err) if is_negative_answer_error(&err) => {
                    if last_neg.is_none() {
                        last_neg = Some(err);
                    }
                }
                Err(err) => last_error = Some(err),
            }
            if received == total {
                break;
            }
        }
        None
    };

    let timed = tokio::time::timeout(group_timeout, collect).await;
    match timed {
        Ok(Some(result)) => return result,
        Ok(None) => {}
        Err(_) => {
            debug!("FastestResponse group timed out waiting for all nameservers");
            if last_ok.is_none() && last_neg.is_none() && first_nx.is_none() && last_error.is_none()
            {
                return IpStrategyResult::Error(ProtoErrorKind::Timeout.into());
            }
        }
    }

    // 结果优先级：有效响应 > 否定结论（NODATA/NXDOMAIN）> 其它上游错误 > 无连接。
    if let Some(ok) = last_ok {
        IpStrategyResult::DirectResponse(Box::new(ok))
    } else if let Some(neg) = last_neg.or(first_nx) {
        IpStrategyResult::Error(neg)
    } else if let Some(err) = last_error {
        IpStrategyResult::Error(err)
    } else {
        IpStrategyResult::Error(ProtoErrorKind::NoConnections.into())
    }
}

/// 从 DNS 响应列表中找出出现次数最多的 IP 地址
fn most_frequent_ip(ok_tasks: &[DnsResponse]) -> Option<IpAddr> {
    ok_tasks
        .iter()
        .flat_map(|r| r.ip_addrs())
        .fold(HashMap::<IpAddr, usize>::new(), |mut map, ip| {
            map.entry(ip).and_modify(|n| *n += 1).or_insert(1);
            map
        })
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(ip, _)| ip)
}

async fn multi_mode_ping_fastest(
    name: Name,
    ip_addrs: Vec<IpAddr>,
    modes: Vec<SpeedCheckMode>,
) -> Option<IpAddr> {
    use crate::infra::ping::{PingOptions, ping_fastest};
    let duration = Duration::from_millis(200);
    let ping_ops = PingOptions::default().with_timeout_secs(2);

    let mut fastest_ip = None;

    for mode in &modes {
        debug!("Speed test {} {:?} ping {:?}", name, mode, ip_addrs);
        let dests = mode.to_ping_addrs(&ip_addrs);

        let ping_task = ping_fastest(dests, ping_ops).boxed();
        let timeout_task = sleep(duration).boxed();
        match futures_util::future::select(ping_task, timeout_task).await {
            futures::future::Either::Left((ping_res, _)) => {
                match ping_res {
                    Ok(ping_out) => {
                        // ping success
                        let ip = ping_out.dest().ip_addr();
                        debug!(
                            "The fastest ip of {} is {}, delay: {:?}",
                            name,
                            ip,
                            ping_out.elapsed()
                        );
                        fastest_ip = Some(ip);
                        break;
                    }
                    Err(_) => continue,
                }
            }
            futures::future::Either::Right((_, _)) => {
                // timeout
                continue;
            }
        }
    }

    fastest_ip
}

async fn multi_mode_ping(
    name: Name,
    ip_addr: IpAddr,
    modes: Vec<SpeedCheckMode>,
) -> Result<PingOutput, PingError> {
    use crate::infra::ping::{PingOptions, ping};
    let duration = Duration::from_millis(200);
    let ping_ops = PingOptions::default().with_timeout_secs(2);

    for mode in &modes {
        let dest = match mode.to_ping_addr(ip_addr) {
            Some(addr) => addr,
            None => return Err(PingError::NoAddress),
        };

        let ping_task = ping(dest, ping_ops).boxed();
        let timeout_task = sleep(duration).boxed();
        match futures_util::future::select(ping_task, timeout_task).await {
            futures::future::Either::Left((ping_res, _)) => match ping_res {
                Ok(ping_out) => {
                    debug!(
                        "Speed test {} {:?} ping {:?} elapsed {:?}",
                        name,
                        mode,
                        ip_addr,
                        ping_out.elapsed()
                    );
                    return Ok(ping_out);
                }
                Err(_) => continue,
            },
            futures::future::Either::Right((_, _)) => {
                // timeout
                continue;
            }
        }
    }

    Err(PingError::Timeout)
}

async fn per_nameserver_lookup_ip(
    server: &NameServer,
    name: Name,
    options: &LookupIpOptions,
    queue_cancel: Option<tokio_util::sync::CancellationToken>,
) -> Result<DnsResponse, LookupError> {
    assert!(options.lookup_options.record_type.is_ip_addr());

    let res = server
        .lookup_with_queue_cancel(name.clone(), options.into(), queue_cancel)
        .await;

    let ns_opts = server.options();
    let whitelist_on = ns_opts.whitelist_ip;
    let blacklist_on = ns_opts.blacklist_ip;

    let LookupIpOptions {
        whitelist_ip,
        blacklist_ip,
        ip_alias,
        ignore_ip,
        ..
    } = options;

    if !whitelist_on && !blacklist_on && ignore_ip.is_empty() && ip_alias.is_empty() {
        return res;
    }

    let ip_filter = |ip: &IpAddr| {
        // whitelist
        if whitelist_on && whitelist_ip.contains(ip) {
            return true;
        }

        if blacklist_on && blacklist_ip.contains(ip) {
            return false;
        }

        !ignore_ip.contains(ip)
    };

    match res {
        Ok(mut lookup) => {
            let query = lookup.query().clone();

            let answers = lookup.take_answers();
            let answers = {
                let mut new_ans = Vec::new();
                let mut alias_set = Vec::new(); // dedup
                for record in answers {
                    let Some(ip) = record.data().ip_addr().filter(ip_filter) else {
                        continue;
                    };
                    match ip_alias.get(&ip) {
                        None => new_ans.push(record),
                        Some(ip) if !alias_set.contains(&ip.as_ptr()) => {
                            alias_set.push(ip.as_ptr());
                            new_ans.extend(ip.iter().filter_map(|&ip| {
                                let mut record = record.clone();
                                record.set_data(ip.into());
                                match (options.record_type, ip) {
                                    (RecordType::A, IpAddr::V4(_))
                                    | (RecordType::AAAA, IpAddr::V6(_)) => Some(record),
                                    _ => {
                                        lookup.add_additional(record);
                                        None
                                    }
                                }
                            }));
                        }
                        Some(_) => continue,
                    }
                }
                new_ans
            };

            if answers.is_empty() {
                // 域名在上游存在，只是记录被本地 IP 策略过滤清空：属于 NODATA 而非 NXDOMAIN，
                // 不能用 nx_domain=true 触发两个上游 NXDOMAIN 共识而丢弃其它干净上游的有效应答。
                let no_records = AuthorityData::new(Box::new(query), None, true, false, None);
                return Err(ProtoErrorKind::NoRecordsFound(no_records.into()).into());
            }

            *lookup.answers_mut() = answers;
            lookup.set_valid_until_max();

            Ok(lookup)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::str::FromStr;

    use crate::libdns::proto::NoRecords;
    use crate::libdns::proto::op::Query;
    use crate::libdns::proto::rr::rdata::opt::ClientSubnet;

    use super::*;
    use crate::{dns_conf::RuntimeConfig, third_ext::FutureJoinAllExt};

    #[test]
    #[ignore = "requires Internet access; run with --ignored"]
    fn test_edns_client_subnet() {
        async fn inner_test(i: usize) -> bool {
            // https://lite.ip2location.com/ip-address-ranges-by-country

            let servers = [
                "server https://120.53.53.53/dns-query",
                "server https://223.5.5.5/dns-query",
            ];

            let server = servers[i % servers.len()];

            let cfg = RuntimeConfig::builder().with(server).build().unwrap();

            let domain = "www.bing.com";

            let client = cfg.create_dns_client().await;

            let subnets = ["113.65.29.0/24", "103.225.87.0/24", "113.65.29.0/24"];

            let results = subnets
                .into_iter()
                .map(|subnet| {
                    client.lookup(
                        domain,
                        LookupOptions {
                            is_dnssec: false,
                            record_type: RecordType::A,
                            client_subnet: Some(ClientSubnet::from_str(subnet).unwrap()),
                        },
                    )
                })
                .join_all()
                .await
                .into_iter()
                .flatten()
                .map(|lookup| {
                    let mut ips = lookup.ip_addrs();
                    ips.sort();
                    ips
                })
                .collect::<Vec<_>>();

            let t1 = results[0].clone();
            let t2 = results[1].clone();
            let t3 = results[2].clone();
            let success = t1 == t3 && t1 != t2;
            if !success {
                println!("{t1:?}");
                println!("{t2:?}");
                println!("{t3:?}");
            }
            success
        }

        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use futures_util::future::select_all;
                let mut success = false;
                let mut tasks = (0..10).map(|i| inner_test(i).boxed()).collect::<Vec<_>>();

                loop {
                    let (res, _idx, rest) = select_all(tasks).await;

                    if res {
                        success = res;
                        break;
                    }

                    if rest.is_empty() {
                        break;
                    }

                    tasks = rest;
                }
                assert!(success);
            });
    }

    fn a_response(name: &str, ips: &[&str]) -> DnsResponse {
        let name: Name = name.parse().unwrap();
        let query = Query::query(name.clone(), RecordType::A);
        let records = ips
            .iter()
            .map(|ip| {
                let ip: std::net::Ipv4Addr = ip.parse().unwrap();
                Record::from_rdata(name.clone(), 60, RData::A(ip.into()))
            })
            .collect::<Vec<_>>();
        DnsResponse::new_with_max_ttl(query, records)
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn no_records_err(code: ResponseCode) -> LookupError {
        let query = Query::query("nx-predicate.example.".parse().unwrap(), RecordType::A);
        ProtoErrorKind::NoRecordsFound(NoRecords::new(query, code)).into()
    }

    #[test]
    fn test_nxdomain_and_negative_predicates_cover_real_hickory_forms() {
        // 合成 ResponseCode 与真实上游 NoRecordsFound{NXDomain} 两种形态都判为 NXDOMAIN。
        let nx_rcode: LookupError = ResponseCode::NXDomain.into();
        assert!(is_nxdomain_error(&nx_rcode));
        assert!(is_negative_answer_error(&nx_rcode));

        let nx_proto = no_records_err(ResponseCode::NXDomain);
        assert!(is_nxdomain_error(&nx_proto));
        assert!(is_negative_answer_error(&nx_proto));

        // NODATA（NoError 无记录）是否定结论但不是 NXDOMAIN，不能触发双 NXDOMAIN 提前终止。
        let nodata = no_records_err(ResponseCode::NoError);
        assert!(!is_nxdomain_error(&nodata));
        assert!(is_negative_answer_error(&nodata));

        // ServFail / Refused 等错误码的 NoRecordsFound 不属于否定结论。
        let servfail = no_records_err(ResponseCode::ServFail);
        assert!(!is_nxdomain_error(&servfail));
        assert!(!is_negative_answer_error(&servfail));

        for err in [
            LookupError::from(ProtoErrorKind::Timeout),
            LookupError::from(ProtoErrorKind::Busy),
            LookupError::from(ProtoErrorKind::NoConnections),
            LookupError::from(ResponseCode::Refused),
            LookupError::from(ResponseCode::ServFail),
        ] {
            assert!(!is_nxdomain_error(&err), "unexpected nxdomain: {err}");
            assert!(
                !is_negative_answer_error(&err),
                "unexpected negative: {err}"
            );
        }
    }

    #[test]
    fn test_most_frequent_ip_returns_majority() {
        let first = a_response("example.com.", &["1.1.1.1", "2.2.2.2"]);
        let second = a_response("example.com.", &["1.1.1.1"]);

        assert_eq!(most_frequent_ip(&[first, second]), Some(ip("1.1.1.1")));
    }

    #[test]
    fn test_most_frequent_ip_without_answers() {
        assert_eq!(most_frequent_ip(&[]), None);
        assert_eq!(most_frequent_ip(&[a_response("example.com.", &[])]), None);
    }

    #[test]
    fn test_handle_strategy_result_selected_ip_keeps_only_selected_answer() {
        let res = a_response("example.com.", &["1.1.1.1", "2.2.2.2", "3.3.3.3"]);

        let out = handle_strategy_result(IpStrategyResult::SelectedIp(
            ip("2.2.2.2"),
            vec![res],
            vec![],
        ))
        .unwrap();

        assert_eq!(out.ip_addrs(), vec![ip("2.2.2.2")]);
        assert_eq!(out.query().name().to_utf8(), "example.com.");
        assert_eq!(out.query().query_type(), RecordType::A);
    }

    #[test]
    fn test_handle_strategy_result_selected_ip_missing_falls_back() {
        let res = a_response("example.com.", &["1.1.1.1"]);

        let out = handle_strategy_result(IpStrategyResult::SelectedIp(
            ip("9.9.9.9"),
            vec![res],
            vec![],
        ))
        .unwrap();

        assert_eq!(out.ip_addrs(), vec![ip("1.1.1.1")]);
    }

    #[test]
    fn test_handle_strategy_result_selected_ip_without_answers_is_no_connections() {
        let err =
            handle_strategy_result(IpStrategyResult::SelectedIp(ip("9.9.9.9"), vec![], vec![]))
                .unwrap_err();

        assert!(err.is_no_connections());
    }

    #[test]
    fn test_handle_strategy_result_fallback_prefers_success() {
        let ok = a_response("example.com.", &["1.1.1.1"]);
        let timeout: LookupError = ProtoErrorKind::Timeout.into();

        let out =
            handle_strategy_result(IpStrategyResult::Fallback(vec![ok], vec![timeout])).unwrap();

        assert_eq!(out.ip_addrs(), vec![ip("1.1.1.1")]);
    }

    #[test]
    fn test_handle_strategy_result_fallback_without_success_returns_error() {
        let timeout: LookupError = ProtoErrorKind::Timeout.into();

        let err =
            handle_strategy_result(IpStrategyResult::Fallback(vec![], vec![timeout])).unwrap_err();

        assert!(!err.is_no_connections());
    }

    #[test]
    fn test_handle_strategy_result_fallback_without_any_result_is_no_connections() {
        let err = handle_strategy_result(IpStrategyResult::Fallback(vec![], vec![])).unwrap_err();

        assert!(err.is_no_connections());
    }

    #[test]
    fn test_handle_strategy_result_direct_response_and_error() {
        let res = a_response("example.com.", &["1.1.1.1"]);

        let out = handle_strategy_result(IpStrategyResult::DirectResponse(Box::new(res.clone())))
            .unwrap();
        assert_eq!(out, res);

        let no_conn: LookupError = ProtoErrorKind::NoConnections.into();
        let err = handle_strategy_result(IpStrategyResult::Error(no_conn)).unwrap_err();
        assert!(err.is_no_connections());
    }

    fn local_test_nameserver(addr: SocketAddr) -> Arc<NameServer> {
        use crate::dns_conf::NameServerInfo;
        use crate::dns_url::DnsUrl;
        let info = NameServerInfo::from(
            DnsUrl::from_str(&format!("udp://{addr}")).expect("valid udp url"),
        );
        Arc::new(NameServer::new(info, None, None, None, None).expect("local nameserver"))
    }

    fn test_ns_group(servers: Vec<Arc<NameServer>>) -> NameServerGroup {
        NameServerGroup {
            resolver_opts: Arc::new(Default::default()),
            servers,
        }
    }

    #[derive(Clone, Copy)]
    enum MockReply {
        A(Ipv4Addr),
        Rcode(ResponseCode),
        Hang,
    }

    /// 启动本地 UDP 测试上游：`immediate_first` 时首个请求（预热）立即应答，
    /// 后续请求按 `delay` 延迟以 `reply` 应答；`Hang` 只收不回。
    async fn spawn_mock_udp_dns_server(
        reply: MockReply,
        delay: Duration,
        immediate_first: bool,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        use crate::libdns::proto::op::{Header, Message, MessageType};
        use tokio::net::UdpSocket;

        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            let mut first = true;
            loop {
                let Ok((len, peer)) = socket.recv_from(&mut buf).await else {
                    return;
                };
                let Ok(request) = Message::from_vec(&buf[..len]) else {
                    continue;
                };
                if matches!(reply, MockReply::Hang) {
                    first = false;
                    continue;
                }
                let current_delay = if first && immediate_first {
                    Duration::ZERO
                } else {
                    delay
                };
                first = false;
                if !current_delay.is_zero() {
                    tokio::time::sleep(current_delay).await;
                }
                let mut header = Header::response_from_request(request.header());
                let mut response =
                    Message::new(request.id(), MessageType::Response, request.op_code());
                for query in request.queries() {
                    response.add_query(query.clone());
                }
                match reply {
                    MockReply::A(ip) => {
                        header.set_response_code(ResponseCode::NoError);
                        for query in request.queries() {
                            response.add_answer(Record::from_rdata(
                                query.name().clone(),
                                60,
                                RData::A(ip.into()),
                            ));
                        }
                    }
                    MockReply::Rcode(code) => {
                        header.set_response_code(code);
                    }
                    MockReply::Hang => unreachable!(),
                }
                response.set_header(header);
                let _ = socket.send_to(&response.to_vec().unwrap(), peer).await;
            }
        });
        (addr, handle)
    }

    async fn spawn_delayed_udp_dns_server(
        delay: Duration,
        answer: Ipv4Addr,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        spawn_mock_udp_dns_server(MockReply::A(answer), delay, true).await
    }

    fn fast_response_lookup_options() -> LookupIpOptions {
        LookupIpOptions {
            response_strategy: ResponseMode::FastestResponse,
            speed_check_mode: None,
            no_speed_check: false,
            ignore_ip: Arc::new(IpSet::default()),
            whitelist_ip: Arc::new(IpSet::default()),
            blacklist_ip: Arc::new(IpSet::default()),
            ip_alias: Arc::new(IpMap::default()),
            lookup_options: LookupOptions {
                is_dnssec: false,
                record_type: RecordType::A,
                client_subnet: None,
            },
        }
    }

    #[tokio::test]
    async fn test_fastest_response_loser_upstream_completes_naturally() {
        let (fast_addr, _fast_srv) =
            spawn_delayed_udp_dns_server(Duration::ZERO, Ipv4Addr::new(192, 0, 2, 1)).await;
        let (slow_addr, _slow_srv) =
            spawn_delayed_udp_dns_server(Duration::from_millis(500), Ipv4Addr::new(192, 0, 2, 2))
                .await;
        let fast_ns = local_test_nameserver(fast_addr);
        let slow_ns = local_test_nameserver(slow_addr);

        // 预热两条上游连接，避免把首次 socket 创建耗时混入快慢竞速。
        fast_ns
            .lookup("warmup.example.", RecordType::A)
            .await
            .unwrap();
        slow_ns
            .lookup("warmup.example.", RecordType::A)
            .await
            .unwrap();

        let group = test_ns_group(vec![fast_ns, slow_ns.clone()]);
        let name: Name = "loser-test.example.".parse().unwrap();
        let options = fast_response_lookup_options();

        let res = handle_strategy_result(lookup_ip_fastest_response(&group, &name, &options).await)
            .unwrap();
        assert_eq!(res.ip_addrs(), vec![ip("192.0.2.1")]);

        // 给慢上游充足的响应时间：若实现是 detached task，慢上游应自然完成并计入统计；
        // 若实现提前 drop 了落选 future，慢上游查询会计数不到（仍为预热的 1 次）。
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            slow_ns.query_count(),
            2,
            "落选上游的查询不应被取消丢弃，应在后台自然完成"
        );
        assert_eq!(slow_ns.success_count(), 2);
    }

    #[tokio::test]
    async fn test_fastest_response_two_local_errors_do_not_abort_healthy_upstream() {
        use tokio::net::UdpSocket;

        // 绑定后立即释放，得到两个本地关闭的 UDP 端口（发送触发 ICMP port unreachable）。
        let s1 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let s2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let closed1 = s1.local_addr().unwrap();
        let closed2 = s2.local_addr().unwrap();
        drop(s1);
        drop(s2);

        let (healthy_addr, _healthy_srv) =
            spawn_delayed_udp_dns_server(Duration::from_millis(300), Ipv4Addr::new(192, 0, 2, 30))
                .await;
        let ns1 = local_test_nameserver(closed1);
        let ns2 = local_test_nameserver(closed2);
        let healthy = local_test_nameserver(healthy_addr);
        healthy
            .lookup("warmup.example.", RecordType::A)
            .await
            .unwrap();

        let group = test_ns_group(vec![ns1, ns2, healthy]);
        let name: Name = "io-error-race.example.".parse().unwrap();
        let options = fast_response_lookup_options();

        let res = handle_strategy_result(lookup_ip_fastest_response(&group, &name, &options).await);

        match res {
            Ok(resp) => assert_eq!(resp.ip_addrs(), vec![ip("192.0.2.30")]),
            Err(err) => panic!("两个上游的本地 IO 错误不应终止仍在查询的健康上游，实际返回: {err}"),
        }
    }

    #[tokio::test]
    async fn test_fastest_response_empty_group_returns_no_connections() {
        let group = test_ns_group(vec![]);
        let name: Name = "empty-group.example.".parse().unwrap();
        let options = fast_response_lookup_options();

        let res = lookup_ip_fastest_response(&group, &name, &options).await;
        match res {
            IpStrategyResult::Error(err) => assert!(err.is_no_connections()),
            _ => panic!("空上游组应返回 NoConnections"),
        }
    }

    #[tokio::test]
    async fn test_fastest_response_real_nxdomain_pair_terminates_early() {
        // 两个真实 UDP NXDOMAIN（hickory 转为 Proto(NoRecordsFound{NXDomain})）+ 一个挂起上游。
        let (nx1_addr, _nx1_srv) = spawn_mock_udp_dns_server(
            MockReply::Rcode(ResponseCode::NXDomain),
            Duration::ZERO,
            false,
        )
        .await;
        let (nx2_addr, _nx2_srv) = spawn_mock_udp_dns_server(
            MockReply::Rcode(ResponseCode::NXDomain),
            Duration::ZERO,
            false,
        )
        .await;
        let (hang_addr, _hang_srv) =
            spawn_mock_udp_dns_server(MockReply::Hang, Duration::ZERO, false).await;
        let group = test_ns_group(vec![
            local_test_nameserver(nx1_addr),
            local_test_nameserver(nx2_addr),
            local_test_nameserver(hang_addr),
        ]);
        let name: Name = "two-nxdomain.example.".parse().unwrap();
        let options = fast_response_lookup_options();

        let start = tokio::time::Instant::now();
        let res = lookup_ip_fastest_response_with_timeout(
            &group,
            &name,
            &options,
            Duration::from_secs(10),
        )
        .await;
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(1500),
            "两个 NXDOMAIN 应立即提前终止，不应等待挂起上游或单上游 3s 超时，实际耗时 {elapsed:?}"
        );
        match res {
            IpStrategyResult::Error(err) => {
                assert!(is_nxdomain_error(&err), "期望返回 NXDOMAIN，实际: {err}");
            }
            _ => panic!("全部否定且无有效应答时应返回 NXDOMAIN 错误"),
        }
    }

    #[tokio::test]
    async fn test_fastest_response_nodata_not_overwritten_by_later_errors() {
        // NODATA 先到（2ms），ServFail 后到（80ms），挂起上游触发组超时回退：
        // 最终必须保留否定结论 NODATA，而不是被 ServFail 或 Timeout 覆盖。
        let (nodata_addr, _nodata_srv) = spawn_mock_udp_dns_server(
            MockReply::Rcode(ResponseCode::NoError),
            Duration::from_millis(2),
            false,
        )
        .await;
        let (servfail_addr, _servfail_srv) = spawn_mock_udp_dns_server(
            MockReply::Rcode(ResponseCode::ServFail),
            Duration::from_millis(80),
            false,
        )
        .await;
        let (hang_addr, _hang_srv) =
            spawn_mock_udp_dns_server(MockReply::Hang, Duration::ZERO, false).await;
        let group = test_ns_group(vec![
            local_test_nameserver(nodata_addr),
            local_test_nameserver(servfail_addr),
            local_test_nameserver(hang_addr),
        ]);
        let name: Name = "nodata-preserve.example.".parse().unwrap();
        let options = fast_response_lookup_options();

        let res = lookup_ip_fastest_response_with_timeout(
            &group,
            &name,
            &options,
            Duration::from_millis(300),
        )
        .await;
        match res {
            IpStrategyResult::Error(err) => {
                assert_eq!(
                    negative_response_code(&err),
                    Some(ResponseCode::NoError),
                    "NODATA 不应被后续 ServFail/Timeout 覆盖，实际: {err}"
                );
            }
            _ => panic!("NODATA 结论应作为否定应答返回"),
        }
    }

    #[tokio::test]
    async fn test_fastest_response_group_timeout_without_any_result_returns_timeout() {
        let (hang1, _srv1) =
            spawn_mock_udp_dns_server(MockReply::Hang, Duration::ZERO, false).await;
        let (hang2, _srv2) =
            spawn_mock_udp_dns_server(MockReply::Hang, Duration::ZERO, false).await;
        let group = test_ns_group(vec![
            local_test_nameserver(hang1),
            local_test_nameserver(hang2),
        ]);
        let name: Name = "group-timeout-empty.example.".parse().unwrap();
        let options = fast_response_lookup_options();

        let start = tokio::time::Instant::now();
        let res = lookup_ip_fastest_response_with_timeout(
            &group,
            &name,
            &options,
            Duration::from_millis(200),
        )
        .await;
        assert!(start.elapsed() < Duration::from_secs(2));

        match res {
            IpStrategyResult::Error(LookupError::Proto(p)) => {
                assert!(
                    matches!(p.kind(), ProtoErrorKind::Timeout),
                    "全空组超时错误应为 Timeout，实际 kind: {:?}",
                    p.kind()
                );
            }
            _ => panic!("组超时且无任何结果时应返回 Proto(Timeout)"),
        }
    }

    #[tokio::test]
    async fn test_fastest_response_all_errors_falls_back_to_last_error() {
        let (sf1, _s1) = spawn_mock_udp_dns_server(
            MockReply::Rcode(ResponseCode::ServFail),
            Duration::ZERO,
            false,
        )
        .await;
        let (sf2, _s2) = spawn_mock_udp_dns_server(
            MockReply::Rcode(ResponseCode::ServFail),
            Duration::ZERO,
            false,
        )
        .await;
        let group = test_ns_group(vec![local_test_nameserver(sf1), local_test_nameserver(sf2)]);
        let name: Name = "all-errors.example.".parse().unwrap();
        let options = fast_response_lookup_options();

        let res = lookup_ip_fastest_response_with_timeout(
            &group,
            &name,
            &options,
            Duration::from_secs(2),
        )
        .await;
        match res {
            IpStrategyResult::Error(err) => {
                assert_eq!(
                    negative_response_code(&err),
                    Some(ResponseCode::ServFail),
                    "全部错误且无否定结论时应回退到上游错误，实际: {err}"
                );
            }
            _ => panic!("全错误组应返回 IpStrategyResult::Error"),
        }
    }

    #[tokio::test]
    async fn test_fastest_response_local_ignore_filter_does_not_abort_clean_upstream() {
        // 前两个上游 20ms 返回的 IP 均被本地 ignore_ip 过滤清空；第三个上游 150ms 返回干净 IP。
        // 本地过滤清空属于 NODATA，不能凑成两个伪 NXDOMAIN 提前终止并丢弃干净上游。
        let (ns1_addr, _s1) = spawn_mock_udp_dns_server(
            MockReply::A(Ipv4Addr::new(192, 0, 2, 99)),
            Duration::from_millis(20),
            false,
        )
        .await;
        let (ns2_addr, _s2) = spawn_mock_udp_dns_server(
            MockReply::A(Ipv4Addr::new(192, 0, 2, 99)),
            Duration::from_millis(20),
            false,
        )
        .await;
        let (clean_addr, _s3) = spawn_mock_udp_dns_server(
            MockReply::A(Ipv4Addr::new(192, 0, 2, 30)),
            Duration::from_millis(150),
            false,
        )
        .await;
        let group = test_ns_group(vec![
            local_test_nameserver(ns1_addr),
            local_test_nameserver(ns2_addr),
            local_test_nameserver(clean_addr),
        ]);
        let mut options = fast_response_lookup_options();
        options.ignore_ip = Arc::new(IpSet::new(["192.0.2.99/32".parse().unwrap()]));
        let name: Name = "local-filter-clean.example.".parse().unwrap();

        let res = lookup_ip_fastest_response(&group, &name, &options).await;
        let out =
            handle_strategy_result(res).expect("两个本地过滤清空不应丢弃第三个上游返回的干净 IP");
        assert_eq!(out.ip_addrs(), vec![ip("192.0.2.30")]);
    }
}
