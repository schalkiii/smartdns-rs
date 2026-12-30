# Changelog

本文件记录 smartdns-rs 的变更历史。格式遵循
[Conventional Commits](https://www.conventionalcommits.org/) 。

> 这是历史记录，不是当前配置说明。运行行为以 `AGENTS.md`、`README*` 和
> `docs/` 的现役文档为准；旧版本段落里的目标矩阵、CI 机制等只代表当时状态。

## [Unreleased]

### fix(cache): 消除检查点任务累积泄漏与缓存文件损坏

长期运行时每小时 adblock 订阅刷新触发 `configuration reloaded`，每次重建
`DnsCacheMiddleware` 都会 spawn 一个永不退出的缓存检查点任务；连续运行 20 天
后累积约 280 个任务，每 600 秒并发序列化整个缓存并 truncate 写同一文件，
造成磁盘 IO 风暴、查询积压与缓存文件损坏（实测重启前 13.5 小时保存 19066 次，
平均每 2.5 秒一次、同一毫秒最多 13 次；`failed to read DNS cache file` 10 次）。

- 检查点任务改由 `App::init()` 在进程生命周期内只启动一次，通过
  `app.cache()` 动态取当前缓存，reload 不再累积任务；`DnsCacheMiddleware::new`
  仅保留磁盘缓存加载。
- 缓存落盘统一改为写临时文件 + `sync_all` + `rename` 原子替换，避免
  `unexpected end of input` / `incorrect rdata length` 等半截读取错误。
- `test_cache_persist` 补充原子写重复覆盖与临时文件清理断言。

### fix(api): 排行统计按域名和客户端 IP 归一化

- `/api/adblock/stats`、`/api/stats/top-domains`、`/api/stats/clients` 统一
  去掉域名末尾的 DNS 根点，并把客户端 `IP:端口` 归并为 IP；IPv4 映射的
  IPv6 地址（`::ffff:127.0.0.1`）也归并到 IPv4。同一域名不再因为
  `example.com` / `example.com.` 被拆成两项，同一客户端换源端口或监听协议
  也不再重复上榜。
- 新增域名、IPv4/IPv6 客户端与聚合去重的单元测试，e2e 断言同步改为无末尾点。

### test(api): 覆盖配置编辑与上游协议标签

- 新增 `/api/config/options` 更新、别名规范化和四类非法值用例，覆盖
  “先校验后落盘”的失败路径；新增 `/api/config/lines` 的 add/update/delete
  与未知家族、跨家族键、缺索引、越界索引用例。
- 新增上游协议标签和平均耗时用例，覆盖 UDP/TCP/System/DHCP/DoT/DoH/DoQ/DoH3。
- 非 e2e 用例 469 个（457 passed / 12 ignored）；WSL llvm-cov 为
  Regions 70.85% / Functions 71.31% / Lines 72.81%，`api/config.rs` 行覆盖
  71.69% → 95.36%，`api/nameserver.rs` 61.73% → 83.48%。

### test(api): 临时配置目录加进程内序号

- 并行 API 用例的临时目录原来只用 pid + 100ns 时间戳，同一 tick 创建的两个
  实例可能撞名，一个 Drop 会删掉另一个的配置文件，导致 CI 上
  `GET /api/config/options` 偶发 500（os error 3）。加原子序号后本地连续
  10 次 API 用例全过。

### fix(api): DoH JSON 的 AD/CD 使用真实 DNS 头部

- `DnsResponse` 之前把 `AD` 映射成 authoritative、把 `CD` 硬编码为 `true`，
  与 Cloudflare DoH JSON 语义不符；改为 `authentic_data()` 和
  `checking_disabled()`，并加回归断言。

### fix(domain-set): 并发拉取到期订阅

- 多个 HTTP 订阅同时到期时改为 `FuturesUnordered` 并发下载；首个成功项立即
  reload，后到的成功项在批末补一次 reload。3 MB 的 `GOODBYEADS` 即使超时，
  也不会再把已刷新完成的 `AWAvenue` 规则拖到重试结束才生效。
- 失败重试和 reload 失败 5 秒后重试的语义不变。

### test(api): 覆盖 DoH、dashboard 与查询日志

- 进程内 router 新增 DoH 用例：JSON 查询、wire 请求、非法域名 500；
  `api/serve_dns.rs` 行覆盖 2.83% → 83.96%。
- 新增 dashboard 静态资源与回退用例、`/dashboard/` 307 重定向；
  `api/web_ui.rs` 行覆盖 10.34% → 93.10%。
- 新增查询日志过滤与分页用例；`api/query_log.rs` 行覆盖 54.29% → 94.29%。
- `cargo test --workspace` 为 452 passed / 12 ignored + 3 e2e；WSL llvm-cov
  为 Regions 70.02% / Functions 70.82% / Lines 71.94%。

### fix(domain-set): 独立刷新周期、缓存路径与订阅解析加固

- 刷新调度从“所有订阅按全局最小 interval 一起拉”改为每个 HTTP 订阅按自己的
  `interval` 到期；配置里的 URL/interval 变化会立即重新排队，reload 失败时
  5 秒后重试，避免缓存已换但运行时仍是旧规则。
- 缓存路径改为 `data-dir/domain-sets`（未配置 `data-dir` 时用配置文件目录下的
  `data/domain-sets`），不再依赖进程工作目录；缓存写入改为先写临时文件再原子
  替换。
- 订阅解析支持 tab/多空格分隔，并去掉行首 UTF-8 BOM；HTTP 订阅启动阶段仍然
  只读缓存，不发起网络请求。
- `PUT /api/domain-sets` 允许 file provider 只改名；显式给 file provider 传
  interval 返回 400。删除空的 `PUT /api/addresses` 路由，重复 address 改为 400。
- WebUI 的 interval 输入拒绝小数，避免后端 `Option<usize>` 反序列化 422。
- 新增 domain-set 调度、缓存原子写、BOM、file provider 更新和 stats 聚合测试；
  `cargo test --workspace` 为 449 passed / 12 ignored + 3 e2e。
- 新增 `src/api/mod.rs` 进程内 router 用例，直接覆盖 GET 列表接口、缓存刷新、
  address 新增/重复/删除、domain-set 新增/改名/删除与热加载。
- 新增 `dns_client.rs` 本地 UDP 假上游用例，覆盖成功应答与统计、连续 SERVFAIL
  触发熔断、组内最快非空应答；`dns_client.rs` 行覆盖从 34.70% 升到 52.72%。
- WSL llvm-cov 为 Regions 69.20% / Functions 70.03% / Lines 71.08%。
- 新增 `http_api_exposes_live_state` e2e：真实进程启动 `bind-http`，逐个请求主要
  WebUI API，并断言 DNS 查询进入 `/api/stats`、`/api/query-log` 和
  `/api/stats/top-domains`。

### test(webui): 覆盖 dashboard 表单请求体与订阅统计

- 新增 `webui/src/lib/dashboard-forms.ts`，把配置行新增/编辑/删除和
  domain-set 新增/编辑的请求体归一化、订阅规则数汇总抽成纯函数。
- `ConfigLinesEditor`、`AdblockTab` 改用这些函数，提交时继续 trim 值、
  空注释转 `null`、非数字更新间隔转 `null`。
- `dashboard-forms.test.ts` 新增 7 例；`npm test` 共 22 例通过，仍不引入 DOM
  测试依赖。

### test(ping): 让最快地址选择用例不依赖 ICMP 和外网

- `test_ping_fatest` 原来用 `127.0.0.1` ICMP 和公网 TCP 地址；WSL 等没有
  ICMP 权限的环境会先完成公网 TCP，断言随机失败。
- 改为一个本机监听端口加一个绑定后释放的端口，只断言可连接端点被选中，
  Windows 和 WSL 都能稳定通过。

### feat(service): 支持 OpenRC

- 新增 OpenRC 服务定义：安装 `/etc/init.d/smartdns-rs`，用 `rc-update add`
  注册到 `default`，用 `rc-service` 启停、重启和查状态。
- 检测顺序为 systemd → OpenRC → sysvinit；OpenRC 也使用 `/etc/init.d`，
  必须排在通用 sysvinit 之前，否则会被误判。
- 新增 OpenRC 脚本静态快照测试，锁定 `openrc-run` 解释器、二进制路径、配置
  路径、pid 文件和后台启动参数。

### test(service): 补 Linux 服务模板快照

- systemd unit 与三份 initd 脚本新增 3 个跨平台静态快照用例，锁定
  `/usr/sbin/smartdns`、`/var/run/smartdns.pid`、systemd 的
  `ExecStart`/`WantedBy` 以及 Debian/OpenWrt/others 各自的启动入口。
- 本机是 Windows，Linux 专属模块不参与编译；这些用例让模板内容在本地也能
  被门禁检查，命令拼装仍由 Linux CI 编译验证。

### docs(ci): 补工作流拓扑与排查手册

- 新增 `docs/CI.md`：记录 Test/WebUI/Performance/Nightly/Version/Build 的触发
  与职责、reusable build 的四段拓扑和权限、Rust/Node pin 升级流程，以及
  macOS runner cancelled、release 缺资产、crates.io publish 失败等排查方法。
- `AGENTS.md` 的发布段和 `docs/README.md` 索引加入口，避免 CI 操作只靠记忆。

### fix(service): 覆盖安装内容时截断旧文件并补安装器测试

- `Installer` 写内嵌内容时补 `truncate(true)`：目标文件原来的内容比新内容长
  时，旧尾部不会再残留；默认配置和服务文件覆盖场景因此不会写出脏数据。
- 新增 7 个跨平台安装器用例，覆盖 `Backup`、`Preserve`、`Keep`、
  `RemoveIfEmpty` 和覆盖写截断；Windows 服务定义补 1 个命令快照用例。

### fix(scheduler): 空闲期完成的请求及时归还 active_queries

- 调度循环阻塞在 `recv_many` 时不会执行 `reap_tasks`，上一批已完成的任务仍
  占着 `active_queries`；下一批请求到达时会被误判为超限，在
  `max-query-limit` 较小时直接回 REFUSED。
- 现在收到新批次后先回收已完成任务、扣减 `active_queries`，再计入本批请求。
- 新增 `tests/e2e_dns_test.rs`：启动真实 `smartdns run` 子进程和假 UDP 上游，
  覆盖缓存命中、`address` 拦截不访问上游、`max-query-limit` 回 REFUSED。

### test(webui): 趋势图数据转换覆盖并接入 npm test

- dashboard 的五条趋势 series 组装抽到 `webui/src/lib/chart.ts`，
  `chart.test.ts` 覆盖历史映射、空历史兜底、stats 为空和输入不可变。
- `webui` 使用 Node 内置 `node:test`，`npm test` 共 15 例通过；
  `web-ui.yml` 的 Node 升到 22，并在构建前执行 `npm test`。
- `api.test.ts` 覆盖 GET/POST/DELETE/PUT 的成功与空响应、错误正文/状态码
  回退，以及查询日志参数拼接。

### fix(adblock): 拦截域名返回 NXDOMAIN，内置订阅刷新不再阻塞启动

- `dns_mw_addr`：`#` 与 `0.0.0.0`/`::` 地址规则命中统一返回 NXDOMAIN 并标记
  `blocked`；不再把 SOA 放进 answer（A/AAAA 查询会被编码成 0.0.0.0/::）。
- `domain_set`：HTTP 订阅在启动阶段只读 `data/domain-sets/<name>.txt` 缓存，
  缺失时返回空集、不发起网络请求；监听器起来后由 `app.rs` 的后台任务按最小
  `interval` 刷新（默认 24h，下限 300s），每个 provider 重试 3 次，解析出非空
  集合才覆盖缓存，成功后 `app.reload()` 热重载。
- `app.rs`：后台预取改为每条查询单独限流（12 并发），`[bg]` 的 Busy 与 NODATA
  日志降到 debug；`dns_client.rs` 等上游并发名额加了 deadline，避免无限排队。
- 结果：启动不再因“smartdns 等 DNS、DNS 等 smartdns”卡 30 秒；测试
  `cargo test --bin smartdns` 426 passed / 12 ignored。

### perf(udp): 收包改为多循环直发，吞吐较 C 版高约 90%

- 旧实现在单个 `UdpStream` 任务里收包、再经 mpsc 通道统一发包，所有 UDP
  请求排在一个任务上，成为吞吐天花板（dnsperf 实测约 5.4 万 QPS）。
- 现在按 CPU 数（上限 8）开多个接收循环，每个请求处理完直接在同一个
  socket 上 `send_to`，收发都不再经过单点通道。
- 同机对照 C 原版（`dnsperf -c 64 -T 8`）：static 场景 28.0–31.4 万 QPS
  对 14.1–16.4 万，hosts 场景 28.6–31.0 万对 15.3–16.4 万，平均延迟
  0.22–0.26ms 对 0.59–0.68ms，两个场景均 0 丢包、100% NOERROR。
- `[profile.release]` 的 `opt-level` 从 `"z"` 改为 `3`：同一份代码实测
  吞吐再高约 8%；代价是 Linux 二进制从 11.4MB 增至 15.5MB。

### test(socket): 信号量并发用例不再抢全局许可

- `test_semaphore_limits_concurrency` 直接对进程级全局信号量做 `try_acquire`，
  并行用例短暂占用许可时会随机失败（2026-12-02 推送前门禁实际踩到）。
  现在用独立的 `new_socket_create_semaphore()` 实例验证同一并发上限，并断言
  新实例带满许可，结果可复现。

### test(cache): 删除影子预取测试，补真实 prefetch 堆键单测

- 删除 `tests/cache_prefetch_test.rs`：它自定义 `PrefetchConfig` /
  `ExponentialBackoff` / `PrefetchRateLimiter`，而 `src/` 里根本没有这些类型，
  11 个用例测的是不存在的抽象，真实现改坏也不会红。
- 为真实的 `PrefetchKey`（就绪堆排序键）与 `shard_index_of` 补 3 个单测：
  只按到期时间排序、同一时刻不同 Query 相等、分片索引稳定且在范围内。

### ci: 修复 macOS runner 抽风导致的整轮失败，CI 工具链改为固定版本

- darwin 目标从 `build` 主矩阵拆成独立 job `build-macos`（`macos-15-intel`），
  Nightly 拆出 `.github/workflows/nightly-macos.yml`。此前 runner 排队拿不到时
  整个 run 变 cancelled，而 `continue-on-error` 只覆盖 failure、不覆盖 cancelled，
  连带 release / docker 一起挂。
- `release` 只在主矩阵与 macOS 都成功（或显式跳过 macOS）时发布；
  `build-docker` 同样要求完整产物集，避免推出缺平台的版本。
- composite setup 的默认 Rust 版本从浮动的 `stable` 固定为 `1.100.0`：
  2026-11-09 stable 升到 1.100 引入的新 lint 曾让 cleanliness 三个 job 同时变红。
- `cleanliness` 三个完全相同的 matrix 条目合并成一个 job；`justfile` 的
  `cleanliness` 补 `--all-targets`，与 AGENTS.md 的硬门槛一致。

### fix(scheduler): 后台批次查询在信号量排队，避免请求永久挂起

- 后台 `bg_batch` 原先用 `try_acquire_owned`：拿不到 permit 时批次留在调度循环里，
  其中的 future 永远不会被 poll，客户端等不到应答，`active_queries` 只增不减，
  最终触顶 `max-query-limit` 把正常查询打成 REFUSED。现改为在 spawn 的任务里
  `acquire_owned().await` 排队，与前台批次同一纪律。

### fix(stats): 快照改为固定 10s 后台采样，`GET /api/stats` 变纯读

- 后台每 10 秒采样一次，环形历史 120 点（约 20 分钟）；没人打开面板时趋势图
  也持续有数据，不再依赖前端轮询触发。
- `GET /api/stats` 删除写副作用，多客户端、重试和探针不会污染时间轴。

### fix(api): 查询日志等共享锁中毒不再 panic

- `dns_mw_audit`、`api::stats`、`api::query_log`、`api::domain_set` 的
  `Mutex::lock().unwrap()` 改为 `unwrap_or_else(|poisoned| poisoned.into_inner())`：
  一次写 panic 不再让后续所有查询和管理接口一起崩。

### fix(service): 无 systemd / init.d 时返回错误而不是 panic

- `smartdns service install` 在既没有 systemd 也没有 `/etc/init.d` 的环境
  （精简容器、非主流 init）会走到 `unimplemented!()`。现在返回
  `Unsupported` 错误并打印可读提示。
- 删除从未接线的 `runit` 模块（里面只有 `todo!()`）。

### test(ns): 补 nameserver 策略结果与 IP 频次单测

- 新增 9 个用例覆盖 `most_frequent_ip`、`handle_strategy_result` 的
  SelectedIp / Fallback / DirectResponse / Error 分支，包括「选中的 IP 不在应答里」
  的容错路径（原实现此处 `unreachable!()` panic，现退回第一个可用应答）。
- 删除 `tests/stats_test.rs`：它自带一份影子 `StatsCounter`，完全不复用真实实现，
  改坏真代码测试仍然绿，属「跑通即通过」。

### fix(stats): 采样间隔过长时区间统计归零，消除假尖峰

面板关闭期间无采样，重新打开时相邻快照可能相隔数小时；累计查询数做差会得到
数万级的 `interval_queries`，在时间轴曲线上表现为单点假尖峰，间隔耗时均值同样失真。

- 新增 `INTERVAL_STATS_MAX_GAP_SECS = 300`：相邻快照间隔超过 5 分钟时，
  `interval_queries`、`avg_query_time_ms`、`cache_miss_avg_query_time_ms` 均记 0，
  表示该点不承载间隔统计意义；累计基线仍正常 swap，下一采样点恢复正确。
- 补充 `test_interval_stats_long_gap_returns_zero` 覆盖 7 小时跨度与阈值边界。

### feat(webui): 查询趋势加入区间查询量并统一整数坐标轴

- 左右 Y 轴刻度统一四舍五入为整数，修复左轴浮点尾零与右轴固定 1 位小数；悬浮提示仍保留耗时 1 位小数。
- `StatsSnapshot` 新增 `interval_queries`，由相邻采样的累计前台查询数做差得到；
  首个点无采样基线记 0，避免长时间运行后首次打开面板出现累计假尖峰。
  趋势图新增「区间查询量（独立刻度）」，避免小增量被累计值压成平线。
- 概览统计轮询从 5 秒调整为 10 秒，请求量减半；120 点窗口由约 10 分钟
  延长到约 20 分钟。区间耗时卡片改称「最新采样间隔均值」，不再硬编码 5 秒。

### fix(api): 订阅 update 校验与错误语义修复（P0-1）

审计 P0-1 三处缺陷一并修复，错误语义对齐 HTTP 标准：

- `ApiError` 新增 `BadRequest(String)` 变体（400）：此前所有客户端输入
  错误（非法 URL、名称重复、未知 content_type 等）都返 500。
- update 路径 `Url::parse` 失败此前被静默吞掉、fallback 保留旧 URL，
  用户改订阅地址失败却收到 204 成功——现显式报 400，且与 create 路径
  共用 `parse_subscription_url`（scheme 限定 http/https）。
- `UpdateDomainSet.interval` 改 `Option<Option<usize>>` 双层语义：
  未传 = 保留原值，显式传 null = 清除自动更新，传数字 = 设新值。
  此前前端清空输入框传 null 被旧代码当「未传」处理，永远无法清除。
- `domain_set.rs` 补 10 个单元测试（此前 0 测试，P0-4）：URL/scheme/
  名称/路径/双层 interval 语义 + 配置 round-trip + address 联动行。

### fix(api): 配置行值含 `#` 的 round-trip 破坏拦截（N-6）

`POST /config/lines` 的值含 `" #"` 时被尾注释规则误拆，写回再读出后值
被截断。现 `validate_conf_line` 增加 round-trip 检查：重建行经
`split_conf_line` 回读，值必须与输入一致，否则拒绝。nftset 的无空白
`#`（如 `/a.com/#4:ip#t#s`）不受影响。config API 全部客户端错误从
500 统一改 400。

### chore: 移除仓库杂物与误入库的私钥

- 删除根目录 4 个历史遗留杂物：`PERFORMANCE_REVIEW.html`、
  `CACHE_HITRATE_AUDIT_V3.html`、`replay.sh`、`vibe-coding.sh`。
- 删除 `localhost.key`（开发用私钥，.gitignore 原注释放行系失误），
  恢复 .gitignore 对 localhost 证书的忽略。
  ⚠️ git 历史中该私钥仍可见，仅为本地开发证书，如有顾虑需改密钥或
  重写历史（需要 force push，暂未执行）。
- 审计更正：`swagger-ui.html`（`openapi.rs include_str!`）与
  `RESOLVE_EXAMPLES.txt`（`resolver.rs after_help`）为编译期依赖，
  不是杂物，保留。

### feat(webui): 全量配置设置页（77 标量项 + 23 结构族，悬浮说明）

- 新增「配置设置」页：按 11 个分组渲染 conf 全部 77 个单值选项
  （开关/数值/文本/下拉），每项带 ⓘ 悬浮配置说明（含取值建议与
  未接线警告）；脏项标记、批量保存后自动热更新、恢复默认（注释化）、
  空值拦截。高级选项折叠区收纳 15 个低频结构族编辑器。
- 结构性选项嵌入既有页面：上游服务器页新增「上游 DNS 服务器 /
  监听地址 / 代理服务器」行编辑器（server*/bind*/proxy-server），
  规则管理页拆为地址规则 / 转发规则 / 静态记录 / IP 过滤四个子页。
- 后端新增 `GET/PUT /api/config/options` 与 `GET/POST /api/config/lines`：
  行级文本外科手术（保留注释与未知行），写入前经真实 `parse_config`
  校验，组深度作用域定位，陈旧索引守卫；保存即热更新。
- 键集完整度对账：解析器全部键 vs API 键集，补齐遗漏的 `bind-http`
  （HTTP API 监听，此前监听地址编辑器不显示也无法添加）。

### fix(api): routes! 宏按路径拆分（fork 语义陷阱）

mokeyish/utoipa fork 的 `routes!` 把调用内所有 handler 折叠进同一个
MethodRouter 并挂到每个路径上：同方法多 handler 启动即 panic，多路径
合调则跨路径泄漏方法。`config.rs` 按路径拆分修复启动 panic；顺带修复
`cache.rs` 的既有泄漏（POST /caches 会误触 flush、GET /caches/flush
会误返缓存列表）。AGENTS.md 补记该陷阱与正确写法。

### fix(api): 修复订阅保存卡死与热更新日志静默丢失

WebUI 添加订阅「一直卡在保存中」的两个代码根因：

- `server/http`：HTTP 独立 runtime（2 worker）未安装线程级日志 guard，
  API 路径（含配置热更新、订阅加载失败）的日志全部静默丢弃，故障无痕迹。
  现经 `log::FILE_DISPATCH` 共享 dispatch，HTTP 线程与主 runtime 同样装
  `LOG_GUARD`。
- `app::reload`：`reload_new` 含同步文件 IO 与订阅 HTTP 下载（单 URL 最长
  30s），直接在 async worker 上执行会占死线程——HTTP runtime 仅 2 线程，
  两个并发保存即冻结整个 WebUI。现移入 `spawn_blocking` 执行。

### fix(conf): 修复非 smartdns 命名目录下订阅/address API 全 404

`RuntimeConfig::load` 原先只在配置文件父目录名恰为 `smartdns` 时才推导
`conf_dir`，导致发行包目录（`smartdns-<target>-<ver>`）等场景 `managed_dir`
为空，WebUI 添加订阅报 `404 managed_dir not found`。现改为始终取配置文件
所在目录为 `conf_dir`（裸相对文件名回退工作目录），并补回归测试。

### fix: 新特性审查修复（TCP 背压 / 拦截统计 / 邻居缓存 / 订阅 API 安全）

对 #748 / #740 / adblock 订阅这批新改动的审查修复：

- `server/tcp`：pipelined 并发应答加每连接 in-flight 上限（32，与 hickory
  出站队列同容量）——读循环等空位形成背压，单连接不再能无界 spawn 饿死
  全局查询槽，也避免队满时 `try_send` 静默丢应答。
- `dns_mw_addr`：`ctx.blocked` 仅对 SOA 族 address 规则命中置位；
  force-AAAA-SOA / force-qtype-SOA 全局策略与 IP 改写不再计入 adblock
  拦截统计（默认配置含 `force-qtype-soa 65`，此前开箱即失真）。
- `dnsmasq`：邻居缓存仅 Linux 启用（其它平台不再每次 IPv6 PTR 白起 `ip`
  进程）；`ip -6 neigh` 加 2s 超时与 single-flight，失败也退避 2s；解析成功
  才整表 swap（失败不清缓存）；刷新移出租约写锁、PTR/正向查询走
  `spawn_blocking` 不占 tokio worker；恢复 A/AAAA 类型守卫；占位符 `*`
  改按 label 比较（fqdn 后缀使 `to_string() == "*"` 恒不成立）；修正
  「邻居路径」测试实际走直连 IP 分支的问题并补占位符用例。
- `api/domain-sets`：name 限定 `[A-Za-z0-9_-]{1,64}`、file 禁空白/控制字符
  （序列化 round-trip 安全）、url 仅 http/https；托管配置读-改-写与
  address API 共享串行锁并原子写回（临时文件+rename）；改名联动迁移
  address 拦截行；unlink 只认领 SOA 族行，不误删用户手写 IP 绑定。
- `infra/http_client`：下载加 30s 全局超时与 32MiB 体积上限（ureq/reqwest
  两后端），慢 URL/巨文件不再无限阻塞或 OOM 热更新路径。

### fix(webui): 修复 package-lock.json 与静态产物入库损坏（TSD 污染）

0e1c1396 提交时 `webui/package-lock.json` 与 `webui/out/` 40 个文件被沙箱
node 写盘透明加密污染（`%TSD-Header-###%` 二进制），导致 CI `npm ci` EUSAGE
失败。恢复明文 lockfile 并以干净重建产物替换；入库 blob 已逐个验证为明文。

### ci: windows-gnu cross 镜像升级到 main

GitHub 2026-10~11 将 ubuntu-latest 从 24.04 迁到 26.04 后，cross 0.2.5 的
windows-gnu 老镜像（Ubuntu 18.04 基底）在容器启动阶段静默 exit 1。
Cross.toml 补齐 `[target.x86_64-pc-windows-gnu]` 的 `:main` 镜像配置，
与其余目标对齐。

### feat(webui): adblock 订阅管理界面（订阅 CRUD + 拦截统计）

后端：新增 `/api/domain-sets` CRUD（托管 managed/domain-set.conf + 热更新）与
`/api/adblock/stats`（拦截总数 + 查询日志聚合 Top 拦截域名/客户端）；
`DnsContext.blocked` 标记 address 拦截命中，审计中间件递增 `App.blocked_queries`，
拦截的 SOA-only 应答始终写入查询日志（否则 Top 拦截统计恒空）；
`DomainSetStat` 提供 per-provider 规则数/例外数/来源统计。
订阅增删联动维护 `managed/address.conf` 的 `address /domain-set:<name>/#` 行
（订阅语义：添加即拦截、删除即放行）；`/dashboard/` 尾斜杠 307 重定向
（axum 0.8 nest 不匹配尾斜杠路径）。

前端：AdblockTab 统计卡片 + 订阅列表增删改对话框（含 AWAvenue 示例快捷填入）

- Top 拦截域名/客户端；`useDashboardTab` 抽至 dashboard-context.ts
（Next 16 layout 不允许导出非标准函数）。

E2E（AWAvenue 真实订阅）：969 条规则加载、`aaid.umeng.com` 及子域 SOA 拦截、
`@@` 例外放行、blocked 计数与查询日志标记、DELETE 后恢复解析。

### feat(dnsmasq): IPv6 反向解析支持邻居缓存（来自上游 #740）

`ip -6 neigh` 输出解析 + 租约 MAC 索引：IPv6 地址不在 dnsmasq/odhcpd 租约文件中时，
通过内核邻居表反查 MAC，再经 MAC 索引找到对应主机名。与本地 odhcpd 双租约文件
支持融合（保留双文件 mtime 合并检查，新增 MAC 维度索引）。

### fix(server): TCP 连接内并发应答（来自上游 #748）

原实现对同一 TCP 连接内的查询逐条串行等待应答（前一条应答发出前不读下一条），
客户端 pipeline 化查询时排队延迟线性叠加。改为读/应答并发处理，同一连接内的
多条查询可以并行走中间件链。新增 2 个 TCP pipelining 回归用例。

### perf: 消除热路径的三处确定性分配

- `dns_mw_audit`：每请求的 `res.clone()`（全量 DnsResponse/Message 深拷贝）改为
  轻量摘要（`result_ok` + 按需格式化的 `result_detail`）；仅在存在磁盘/syslog
  审计消费者时才格式化明细。顺带修复无消费者时接收端已 drop、`try_send` 必失败
  导致的每请求一条 "audit queue full" WARN 噪声。
- `app`：请求入口的 `qname.to_string()` 提前求值改为借用，tracing 惰性求值保证
  debug 未启用时零分配。
- `dns_mw_cache::entry_size`：`to_utf8()` String 分配改为 `Name::len()`（编码长度，
  与 utf8 差至多 1，估算足够）。
- 审计报告：`docs/AUDIT-REPORT-2026-11-11.md`（含未实施的候选优化清单）。

### fix(tests): stress UDP bind 测试与条件节流机制对齐

`c0f0e618` 把 socket 限速器改为条件节流后，stress 测试的 `elapsed >= 2800ms`
断言仍在验证旧的无条件节流行为，健康环境下必败。改为注入 `mark_resource_busy()`
进入节流态后验证 (total-1)×200ms 串行下限，并与其它限速用例互斥串行。
全量 394 passed / 0 failed。

### docs: adblock 格式订阅支持可行性评估

`docs/EVAL-ADBLOCK-SUPPORT.md`：结论可行、难度低-中（1-2 天）、零新依赖。
方案为新增 `domain-set -type adblock`，解析 `||domain^`（拦截集）/`@@||`（例外集，
优先放行）/hosts 混合行，跳过 `##`/`$`/正则等浏览器层语法。

### ci: Test 工作流不再重复占用 macOS runner

一次 push 会同时排 `test`、`cleanliness`、`compatibility` 三个 macOS 任务；macOS runner 抢不到时
任务空转 15 分钟被取消（`runner_id=0`、`steps=0`），整个 run 判失败但没有任何代码问题。
`compatibility` 里的两个 darwin 目标已移除——它们的编译与打包本来就由 `build.yml` 在发版时覆盖，
Test 里保留 `test x86_64-apple-darwin` 验证 macOS 运行时行为。

## [v0.13.9] - 2026-10-30

### fix(ns): 熔断跳过的上游不再被当成结论（健康上游被丢弃 / 否定应答被 SERVFAIL 覆盖）

v0.13.8 修掉了否定应答误触发熔断，但实测残留仍有 µs 级 `no connections available`（49 小时 765 条）。
定位到 `lookup_ip_fastest_response` 的提前收尾逻辑：

- 原实现把「两个上游报同样的错」当作提前结束条件。熔断跳过返回的也是 `NoConnections`，
  于是两个处于冷却的上游就能让整条查询在 µs 级失败，并**丢掉仍在查询中的健康上游**；
  即使健康上游几毫秒后就能给出答案。
- 同样地，先到的有效否定应答（NXDOMAIN / NODATA）会被后到的 `NoConnections` 覆盖成 SERVFAIL，
  否定缓存也因此拿不到结果。

修复：

- `NoConnections` 不参与「结论一致」的提前收尾（`LookupError::is_no_connections`）；
- 否定应答优先于上游错误返回，只有全是错误时才回 SERVFAIL。
- 熔断半开补到 A/AAAA 主路径：`lookup_ip` 按单个上游并发查询，不经过
  `NameServerGroup::lookup`，此前完全没有半开保护；同时按 `NS_PROBE_INTERVAL`(5s) 限速探测，
  避免上游长时间不可用时每条查询都白等一个 `NS_QUERY_TIMEOUT`。

验证（debug 实例，双死一活三上游）：两个上游熔断后，8 个真实域名仍全部由健康上游在 **8–11ms**
解析（修复前同场景为 µs 级 SERVFAIL）；三上游全死时大部分查询 2–3ms 快速失败、每 ~5s 放行一次
~3s 真实探测，且三个上游都真正参与查询（此前第三个会被提前返回直接丢掉，`query_total` 恒为 0）。

### test: 限速器用例改为注入 busy 标志

`test_socket_rate_limiter_interval` 在全量套件并发运行时偶发失败：用例依赖进程级
「资源耗尽」标记，其它用例并发调用 `mark_resource_busy`/清理逻辑会改变它。
`socket_rate_limit_with(busy)` 把标志改为参数注入，三条用例不再读写全局状态；
359 passed / 0 failed / 11 ignored，clippy 0，fmt 0。

### docs: README 增加 Web UI 界面截图

- 新增 `docs/images/webui-overview.png` 、 `webui-upstreams.png` 、
  `webui-cache.png` 三张实机截图；
  中英文 README 的 Web UI 章节各加「界面截图 / Screenshots」小节。

## [v0.13.8] - 2026-10-28

### fix(dns): 否定应答不再触发上游熔断（瞬时 SERVFAIL 与 1~8s 尾延迟的真正根因）

**现象**：WebUI「上游查询耗时」均值 1120ms、未命中均值 1.7s；运行日志里 4003 条
`no connections available` 以微秒级返回，其中 1169 条是前台客户端查询——客户端直接
拿到 SERVFAIL。审计日志的耗时分位数同时给出「p50 = 21µs、p75 = 1.3ms，但有 10.6%
的查询超过 1s」的双峰分布。

**根因**：熔断器把上游的正常否定应答当成了失败。hickory 用 `ProtoErrorKind::NoRecordsFound`
表达 NXDOMAIN / NODATA，类型上是个 `Err`，于是「域名不存在」也在累加连续失败计数；
3 条就令健康上游冷却 30s。而 `fastest-response` 会把同一域名并行发给组内全部上游，
所以一批不存在的域名会让三个上游**同步**冷却：整条链在 µs 级失败，或只剩最慢的一个
上游可用（1~8s 尾延迟）。家庭网络里这类域名占比极高（IPv4-only 主机的 AAAA 查询、
失效的 PT 站 tracker），因此该缺陷在真实流量下必然复现。

- 新增 `dns_client::is_negative_answer`：`NoRecordsFound` 且 response_code 为
  `NXDomain` / `NoError` 视为正常回答（清零失败计数、按成功计统计），错误本身仍原样
  上抛，否定缓存行为不变；`ServFail` / `Refused` / 超时 / IO 错误仍计入熔断。
- 新增熔断半开保护：`NameServerGroup::lookup` 发现整组上游都在冷却时清空计数，
  放行一次真实探测，避免网络已恢复却被整个 30s 冷却窗口锁死。

**验证**（三上游 debug 实例，19053/18083，修复前后同一负载对照）：连打 24 个唯一
不存在域名，修复前仅 6 次到达上游、6 次全记为失败、42 条 `in cooldown, skipping`，
第二批 12 条全部 µs 级 SERVFAIL；修复后 72 次上游查询、0 失败、0 冷却跳过。

**测试**：新增 `test_negative_answer_is_not_an_upstream_failure`、
`test_servfail_and_timeout_are_upstream_failures` ；358 passed / 0 failed / 11
ignored，
clippy 0 warning，fmt 0。README 与 README_zh-CN 的「瞬时 SERVFAIL」小节由「根因尚未定位」
改写为根因 + 修复 + 实测数据。

## [v0.13.7] - 2026-10-28

### fix(client): 稳态不再强制 200ms socket 创建间隔（端到端延迟 200ms → 个位数毫秒）

为规避 Windows `WSAENOBUFS` 加的**全局 socket 创建限速器**原先无条件生效：任意两次 socket 创建
之间强制 sleep 200ms。每个查询都要新建 socket，因此每条未命中查询都固定多付约 200ms
（实测上游 1–8ms，经过 smartdns 变成 200–400ms；日志却完全干净，没有任何 WARN）。

改为**按需节流**：只有最近 60s 内真的出现过 `resource busy`（`WSAENOBUFS`/`ENOBUFS`）时才启用
200ms 间隔，命中该错误即记录并进入节流窗口；稳态下直接返回。QUIC/H3 的同步限速器同样处理。

验证（同一份配置、同一批上游，源码构建实例）：`www.github.com` A 211ms → **8ms**、
AAAA → 9ms；`www.npmjs.com` → 2ms/7ms；`docs.rs` → 11ms/69ms。
新增回归用例 `test_socket_rate_limiter_no_delay_when_healthy`（无资源耗尽时 5 次调用 < 100ms）；
356 + 10 + 7 全绿，clippy 0，fmt 0。

### fix(dualstack): 空测速模式短路、等另一族加超时、测速改为整体预算

- `speed-check-mode` 为空时（含未配置）直接放行：原先仍会并发查询另一族并白等，纯开销。
  取值改为「域规则优先、回落到全局配置」，此前只读域规则。
- A 先返回、AAAA 未返回时，等待上限从「无上限（直到上游 5s 超时）」改为 500ms；
  超时按「对方更快」处理，AAAA 查询返回空让客户端立刻走 A。
- 测速预算从「每种模式各 200ms」改为「一次查询共用 200ms」（`timeout_at` 单一 deadline）。
- 355 + 10 + 7 全绿，clippy 0，fmt 0。

## [v0.13.6] - 2026-10-26

### test: 解锁并补上 cname 改写 → address 规则链路用例

- 定位到此前失败的两个根因，均非产品缺陷：夹具用相对名建键（规则改写后为 FQDN，hickory 区分二者）、
  测试链序与生产相反（生产是 cname 在外、addr 在内）。
- 用例按生产顺序组装，断言答案含 CNAME 记录且 address 规则覆盖上游地址；mock 记录改用全限定名。
- 测试总量 355 + 10 + 7。

### test: 双栈切换判定补齐「无结果」分支

- 从 `which_faster` 抽出纯函数 `decide_that_faster(this, that, threshold)`：对方无结果不切换、
  本族无结果且对方有则切换、双方都有结果时才比较阈值；补 4 条边界用例。
- 判定层至此全覆盖（`is_that_faster` 4 例 + `decide_that_faster` 4 例）；仅剩 ICMP 采样与超时循环
  依赖真实网络，已在 `docs/TEST-MATRIX.md` G4 记录。
- 测试总量 354 + 10 + 7。

### test: 补 server socket 绑定用例

- `server::net` 新增 2 例：端口 0 时 UDP/TCP 均绑定成功（含 `socket-buff-size` 路径）、
  端口被占用时返回 Err 而不是 panic（回归 R2 的 `bind_to` 行为）。
- 尝试补 zone 身份查询用例未通过（`server-name` TXT 返回 NoRecordsFound），已回退，
  原因与复现条件记入 `docs/TEST-MATRIX.md` 的阻塞章节。
- 测试总量 353 + 10 + 7。

### test: 补 bogus-nxdomain 用例并产出覆盖率矩阵

- `test_bogus_nxdomain_filters_mocked_ip` ：命中 `bogus-nxdomain` 的 A 记录整条应答转
  NXDOMAIN，
  未命中的照常返回（顺带覆盖 `LookupError::response_code()`）。
- 新增 `docs/TEST-MATRIX.md`：按目录给出文件/行数/用例/零测试文件数，列出 7 类关键缺口、
  本轮新增用例清单、已知阻塞（含证据）与复现命令。
- 测试总量 351 + 10 + 7；零测试源文件 79 → 77。

### test: 覆盖并发上限判定与双栈切换判据

- `src/app.rs`：把 `max-query-limit` 的判定抽成 `should_refuse_query`，补 4 条用例
  （0=不限、等于上限放行、严格超过才拒绝、后台预取豁免）。
- `src/dns_mw_dualstack.rs`：把「另一地址族明显更快」抽成 `is_that_faster`，补 4 条边界用例
  （差值必须严格大于 `dualstack-ip-selection-threshold`）。
- 测试总量 350 + 10 + 7；仍未覆盖的部分：并发门的真实链路（需完整 App 装配）、
  dualstack 的 ping 注入（现依赖真实 ICMP，CI 下被禁用）、跨中间件端到端用例
  （`DnsMockMiddleware` 以 `query.original()` 取键，cname 改写后的查询无法命中）。

### fix(cache): rr-ttl / rr-ttl-min / rr-ttl-max 同时作用于缓存 TTL

C 版在**入库时**就用 `_dns_server_get_conf_ttl` 计算缓存 TTL（`cache.c:140`），本移植版此前只在回复时
夹取，缓存存的是上游原始 TTL：开 `rr-ttl-min` 时条目比配置更早过期（命中率低、上游查询多），
开 `rr-ttl-max` 时长 TTL 记录会突破上限继续驻留。

现在抽出 `rr_ttl_bounds` / `clamp_ttl_bounds` （ `src/dns_mw_addr.rs` ），addr（回复）与
cache（入库）共用；
`rr-ttl-reply-max` 维持只压回复、不参与缓存寿命（与 C 一致）。新增 2 个单测覆盖边界折叠与夹取顺序。
测试：348 + 10 + 7 全绿，clippy 0，fmt 0。

### fix(dns): 校验 ECS 前缀，伪造前缀不再触发请求任务 panic

hickory 的 `EcsOption` 解析把 `source_prefix` 当裸 `u8` 读入、不做范围校验，客户端可以给出
> 32（v4）/ > 128（v6）的值；原实现直接 `Ipv4Net::new(..).unwrap()`，会 panic 掉该请求任务。
现改为经 `ipnet_from_subnet` 返回 `Option`，非法前缀按「未携带 ECS」处理、回落客户端源 IP。
新增 3 个单测：合法 v4/v6、非法 33/129、IPv4-mapped IPv6。

### fix(infra): 缓存持久化写锁中毒不再连锁 panic

`src/infra/mapped_file.rs` 的 `Mutex::lock().unwrap()` 改为
`unwrap_or_else(|e| e.into_inner())` ，
写线程 panic 后后续 checkpoint 仍能继续（与 `dns_client.rs` 既有的毒性恢复写法一致）。

### docs: 新增 v0.13.5 代码审计报告，并补齐接口安全说明

- `docs/AUDIT-REPORT-2026-10-25.md`：七维排查（文档一致性/缺漏、架构、代码写法、测试覆盖与严谨性、工程规范）
  - 问题清单 + 逐条建议 + 优先级与并行性，末尾附处置状态表；含「未做穷尽逐函数比对」的覆盖声明。
- 两份 README：Web UI 段落补出可写接口清单（缓存清空、配置重载、address 增删改）与「置于反代+认证之后」的
建议；预取批量/间隔的表述校正为环境变量 `PREFETCH_MAX_BATCH` / `PREFETCH_MIN_INTERVAL` （不是 conf
选项）。

### docs: 记录配置静默忽略行为与瞬时 SERVFAIL 症状

- `AGENTS.md` 新增「不认识的指令会被静默吞掉」：`RuntimeConfig::config()` 对未知键和非法取值不报错
  （`dns_conf.rs` 的 `Ok((_, None)) => ()`），并给出 `usize` 类与 `Byte` 类数值键的后缀差异、
  哪些写法属于空写，以及为什么不能用 `/api/config` 或「启动没报错」判断生效。
- `AGENTS.md` 的 Linux 门控段落补上 `dns_mw_ipset`：模块声明无条件编译，但 ipset CLI 下发在
  `#[cfg(target_os = "linux")]` 分支里，Windows 同样检不到。
- `README.md` / `README_zh-CN.md` 故障排查新增 `no connections available`
  小节：亚毫秒级失败的观测特征、
  可排除的原因（不是上游组为空，也不是版本回归，v0.13.2 同配置同样复现），根因标注为未定位。
- `README_zh-CN.md` 补齐英文版已有的「与 C 版配置对齐」特性条目，恢复两份 README 的内容一致。
- `docs/port-gap-analysis.md` §22.7： `socket-buff-size` 补上「只接受纯整数，写 `512K`
  被静默忽略」，
  并去掉与 `cache-mem-size` 重复的 `Byte` 后缀说明。
- `docs/port-gap-analysis.md` §22.1：说清 `cache-mem-size` 与 `cache-size`
  是两条独立上限、谁先到谁生效，
  内存充裕建议直接写 0；本机 2026-10-25 实测常驻 222 条时 32 MiB 上限未触顶，命中率下降与该上限无关。

### docs: 同步 C 版指令对齐结论与逐项启用建议

- `docs/port-gap-analysis.md` 新增 §22：按主题给出全部补齐项的可粘贴写法、取值建议、平台/feature
  限制与「是否建议进默认配置」；§1 表格里 `socket-buff-size`、`nftset-no-speed` 两行状态已过期，改为已实现。
- 记录两处易踩的坑：`srv-record` 的值顺序是 `<target>,<port>,<priority>,<weight>`（不是 C 版顺序）；
  `server-http3`/`server-h3` 只在未写 scheme 时补默认值，写 `https://...` 会静默退化成 DoH。
- `TODO.md`：勾掉 12 项实际已实现的指令（`ipset*` / `nftset*` / `dns64` / `server-quic` /
  `serve-expired-prefetch-time` / `dualstack-ip-selection*`），并补一节 v0.13.5 补齐清单。
- `README.md`：新增「Configuration parity with the C version」特性条目并指向缺口评审文档。

### ci: 暴露 crates.io 发布失败，不再静默

- `version.yml` 的 `Publish to crates.io` 带 `continue-on-error: true` ，失败时 job
  仍是绿的。
  补一个 `steps.publish.outcome == 'failure'` 的 warning 注解步骤，避免「以为发到 crates.io 了」。
- 实测 v0.13.5 该步失败原因： `hickory-proto` / `hickory-resolver` / `rustls-pki-types`
  只有 git 依赖
  （fork 补丁，crates.io 无对应版本），`cargo publish` 在 manifest 校验阶段即报错；本 fork 也未配置
  `CARGO_REGISTRY_TOKEN`。`AGENTS.md` 的 Release 段落据此改写，不再声称发布到 crates.io。

## [v0.13.5] - 2026-10-25

### feat(conf): 支持 acl-enable 客户端白名单

- 开启后未匹配任何 `client-rules` 的客户端返回 REFUSED（后台预取豁免）。
- 错误处理保留携带的 DNS 响应码，不再统一覆盖为 ServFail。
测试： `test_acl_refuses_unmatched_client` 、 `test_parity_directives` ；cargo test
343+10+7 全绿。

### feat(firewall): 支持 ipset / ipset-timeout / ipset-no-speed

- `ipset /domain/<set>`：应答 IP 通过 `ipset add ... -exist` 下发（Linux，调用 ipset CLI）。
- `ipset-timeout`：条目超时取 TTL*3；`ipset-no-speed`：探测不可达的 IP 写入指定 set。
实现见 `src/dns_mw_ipset.rs`，与 nftset 中间件对称。
测试： `test_build_add_args` 、 `test_parse` 、 `test_parity_directives` ；cargo test
342+10+7 全绿。

### feat(conf): 支持 ip-rules 按客户端 CIDR 的过滤规则

`ip-rules <cidr> [-blacklist-ip|-whitelist-ip|-bogus-nxdomain|-ignore-ip]`
，可组合多个 flag。
按请求源 IP 合并进 ignore/blacklist/whitelist 集合（无匹配时零拷贝复用全局集合）；
bogus-nxdomain 在响应阶段按客户端规则过滤。
测试：`test_parse`、`test_ip_rules_per_client`；cargo test 340+10+7 全绿。

### feat(log): 支持 log-syslog 与 audit-syslog

- `log-syslog`：unix 上把日志额外转发到 syslog；非 unix 打印一条不支持告警。
- `audit-syslog`：审计记录改发 syslog（需开启 audit-enable）。
- `DnsAuditMiddleware::new` 参数收敛为 `AuditOptions`，消除 too_many_arguments 告警。
测试：`test_parity_directives`；cargo test 338+10+7 全绿，clippy 0。

### feat(tls): 支持 bind-cert-generate 自签证书家族

- `bind-cert-generate`：未配置证书时自动生成/复用自签证书（落在 data-dir）。
- `bind-cert-san`：额外 SAN（自动带 localhost/127.0.0.1/::1）。
- `bind-cert-validity-days`：证书有效期。
- `bind-cert-root-key-file`：用 PEM 根密钥作为 CA 签发，否则自签。
实现见 `src/rustls_self_signed.rs`（rcgen 0.14），接入 `create_cert_resolver`。
测试：`test_generate_self_signed`、`test_parity_directives`；cargo test 338+10+7 全绿。

### feat(nft): 支持 nftset-no-speed

- 配置 `nftset-no-speed <set>` 后，应答中的 IP 会做一次可达性探测，不可达者写入该 set。
- 只在启用该指令时探测；Linux + feature nft 下生效。
测试： `test_parse_nftset_no_speed_list` 、 `test_parity_directives` ；cargo test
336+10+7 全绿。

### feat(conf): 支持 group-match 组匹配语法糖

`group-match -g <group> -d <domain> -c <cidr>` 翻译为既有的 `nameserver /domain/group`
与 `client-rules <cidr> -group <group>`，不新增运行时路径。
测试：`test_parse`、`test_group_match_sugar`；cargo test 335+10+7 全绿。

### feat(debug): 支持 debug-save-fail-packet / -dir

- 查询失败时把请求报文写入 `<dir>/client-<qname>-<unix>.pkt`（默认目录 `/tmp/smartdns`）。
- 最外层中间件捕获全链路失败；写盘走阻塞线程，序列化/写盘失败只记 warn。
测试：`test_write_fail_packet`、`test_parity_directives`；cargo test 333+10+7 全绿。

### feat(cache): 支持 cache-mem-size 缓存内存上限

- `cache-mem-size [bytes]`：按估算占用（结构体 + 名称 + 每条记录保守常量）统计，
  超过上限时按分片轮转淘汰 LRU 条目；0 表示不限制（对齐 C 版默认）。
- 覆盖正向/否定/持久化加载三条插入路径，`clear()` 同步重置计数。
- 新增 `DnsCache::used_bytes()` 便于观测。
测试：`test_cache_mem_size_evicts_entries`；cargo test 332+10+7 全绿。

### feat(conf): 支持 odhcpd-lease-file，与 dnsmasq 租约合并

- `odhcpd-lease-file`：读取 OpenWrt odhcpd DHCPv6 租约，与 dnsmasq 租约合并到同一份映射；
任一文件 mtime 变化即重载。解析规则对齐 C 版（ `# <iface> <duid> <iaid> <host> ... <addr/prefix>`
）。
- 可由 odhcpd 单独提供租约（未配置 dnsmasq 租约时也可用）。
- 与 `local-domain` 联动：`<host>.<local-domain>` 与裸主机名均可解析。
测试： `test_parse_odhcpd_line` 、 `test_odhcpd_store_lookup` 、
`test_odhcpd_lease_with_local_domain` 。

### feat(conf): 支持 local-domain，并稳定网络型测试

- `local-domain <domain>`：该后缀下的查询走 mDNS 服务组（与 C 版注册 local/mdns 组一致）；
  hosts 查询自动剥离后缀命中基数名并改写记录名，等价于 C 版给 hosts 条目展开后缀；
  `local-domain -` 清除设置。
- `dns_client::tests::test_with_default` 、
  `dns_mw_ns::tests::test_edns_client_subnet` 依赖真实外网，
  在并行负载下偶发超时（CI 偶发红的原因之一），标记 `#[ignore]`，需要时 `cargo test -- --ignored`。
测试： `config::parser::local_domain::tests::test_parse` 、
`dns_mw_hosts::tests::test_local_domain_base` 、
`test_parity_directives`；cargo test 328+10+7 全绿（11 ignored），clippy 零告警，fmt 干净。

### feat(conf): 补齐 server-http3、data-dir、log-color 与审计开关

- `server-http3`：`server-h3` 的等价别名（h3://）。
- `data-dir`：相对 `cache-file` 以此目录为基准；绝对路径不变。
- `log-color`：控制台日志 ANSI 着色，默认开启（对齐 C 版默认）。
- `audit-SOA`：默认关闭；只有 SOA、没有地址记录的应答不写审计（C `audit.c:127`）。
- `audit-console`：审计记录同时打印到控制台（C `audit.c:200`）。
测试：`test_parity_directives`、`test_data_dir_resolves_relative_cache_file`、
`test_config_nameserver`；cargo test 328+10+7 全绿，clippy 零告警，fmt 干净。

### feat(conf): 补齐 nftset 超时/调试与监听 socket 缓冲配置

- `nftset-timeout`：开启后 nftset 元素带 `TTL * 3` 的超时（原来恒为 0，即永不过期），
  对应 C 版 `context.c:672`。
- `nftset-debug`：打开后逐条记录下发的 IP、set 名与超时。
- `socket-buff-size`：监听 socket 在 bind 前设置收发缓冲区，UDP/TCP/DoT/DoH/DoH3/DoQ
  全部监听器生效。
- 顺带把 nftset 中间件里 v4/v6 重复的下发循环收敛成 `add_addrs`。
测试：`test_parity_directives` 覆盖两个新指令；gating 用 `feature = "nft"`。

### feat(conf): srv-record 支持同域名多值累积

`srv-record` 同一域名写多行时，原实现后者覆盖前者，只剩最后一条 SRV；C 版是把它们
追加到同一规则、作为同一个 SRV RRset 返回。现改为 `DomainRule.srv: Option<Vec<SRV>>`
并累积，`ZoneProvider` 一次返回全部记录，查询类名与 TTL 保持与单条时一致。

测试：`dns_mw_zone::tests::test_srv_record_multiple`（断言两条记录的目标名都在）。
`cargo test --bin smartdns srv` 通过。

### feat(conf): 补齐并发限制、CNAME 裁剪、本地 PTR 开关与过期预取窗口

继续对照 C 原版补齐配置面，四项均已按原版语义接线并测试：

- `max-query-limit`（默认 65535，0 为不限）：并发请求数超过上限时直接回 `REFUSED`，
  不进入处理链，告警按 120s 节流——对应 C 版 `dns_server.c:483`。落点 `app.rs` 调度循环
  与 `server::refused_response`（复用原有的 REFUSED 应答构造）。
- `force-no-CNAME`：新增最外层 `DnsForceNoCnameMiddleware`，应答中裁掉 CNAME 记录只保留
  解析结果；`CNAME` 类型查询本身的答案不裁。
- `local-ptr-enable`（默认开启）：关闭后不再注册 `LocalPtrZoneProvider`，本机地址的 PTR
  查询回落到上游，对应 C 版 `ptr.c:269`。
- `serve-expired-prefetch-time`：命中即预取的剩余 TTL 阈值改为读配置，未配置时沿用原有
  600s 默认，避免改变默认行为。

同时把 C 版配置指令普查的剩余项重排了优先级，详见 `docs/port-gap-analysis.md`
（37 项已补 5 项，剩余 32 项）。
测试： `test_parity_directives` 、 `test_strip_cname_records` ； `cargo test` 326 +
10 + 7 全绿，
clippy 零告警，fmt 干净。

### feat(conf): 支持 txt-record 静态 TXT 记录，对齐 C 原版行为

对照 `pymumu/smartdns`（C 原版）做配置指令普查后补齐的第一个缺口：C 版有 `txt-record`，
本移植版缺失。

- 语法与 C 版一致：`txt-record /example.com/text`；不写 `/domain/` 前缀时落到根域，
  整行作为文本（对应 C 的 `_get_domain`）。
- 同一域名的多条 `txt-record` 累积为同一个 TXT RRset，而不是后者覆盖前者
  （对应 C 的 `_conf_domain_rule_txt_record` 追加链表语义）。
- TXT 查询由 `ZoneProvider` 在本地直接应答，TTL 与其它静态记录一致（`MAX_TTL`）。
- 新增测试：`config::parser::txt::tests::test_parse`、
  `dns_conf::tests::test_txt_record_accumulates_per_domain`。
  `cargo test` 全绿（324 + 10 + 7），clippy 零告警，fmt 干净。
- 指令普查结论与后续缺口清单见 `docs/port-gap-analysis.md`（C 版 114 个指令中仍有 36 个未覆盖，
  已按影响与优先级排序）。

## [v0.13.4] - 2026-10-11

### feat(conf): 发行包与服务安装默认配置改为开箱即用

原来 `etc/smartdns/smartdns.conf` 是上游 C SmartDNS 那份几乎全是注释的模板，有效指令只有
`bind [::]:53` 、 `cache-size 32768` 、 `force-qtype-SOA 65` 、 `log-level info`
——**一个上游服务器都没有**。
而该文件同时被 `src/main.rs` 以 `include_str!` 编成 `DEFAULT_CONF` ，即
`smartdns service install`
写入系统的配置，也即发行包与 MSI 附带的那份配置，于是"解压即用"其实解析不了任何域名。

- `etc/smartdns/smartdns.conf`：改为参考当前部署配置整理的开箱即用版本——bootstrap 引导组、
UDP 兜底（223.5.5.5 / 223.6.6.6 / 114.114.114.119）、加密上游（doh.pub / dns.alidns.com /
cloudflare DoH / 8.8.8.8:853 DoT）、 `response-mode fastest-response` 、
`cache-size 65536` 、
  `prefetch-domain` + `serve-expired`、`force-qtype-soa 65`、`log-level info`。
- Web 管理面板默认只绑回环 `bind-http 127.0.0.1:8080`：面板无鉴权，默认不应暴露到局域网，
  README 补充了按需开放的说明与风险。
- `force-aaaa-soa` 以注释形式保留并标注适用条件（IPv6 链路差时再开），纯 IPv6 环境开启会失效。
- 原模板重命名为 `etc/smartdns/example.conf` 作为完整选项参考，`build.rs` 的模板下载目标同步改到
  该文件——否则会在新克隆时把整理好的默认配置覆盖回空模板。
- `justfile` 的 `package-prepare` 与 `web-ui.yml` 的打包清单同时附带 `example.conf`；MSI 经
  `wix.wxs` 的 `SourceDir/**` 通配自动带上，无需改动。
- 新增回归测试 `dns_conf::tests::test_shipped_confs_parse_and_default_conf_is_usable`
  ：逐行校验两份
  配置的非注释指令都能被完整解析（无残留参数），并断言默认配置确实有监听、有上游、且为
  `fastest-response`。`cargo test` 全绿（322 lib + 10 + 7）。

### fix(ci): 修复并发发布丢资产，Windows x86_64 包重新进入 release

矩阵中的每个 build job 各自调用 `softprops/action-gh-release` 写同一个 tag，并发写同一
release 时会互相覆盖，导致部分平台的安装包没有出现在 release 上（v0.13.3 的
`smartdns-x86_64-pc-windows-msvc` 即因此缺失，当时该 job 构建、打包、artifact 全部正常）。

- `build.yml`：build job 只上传 artifact；新增 `release` job 在 `needs: build` 之后下载全部
  artifact，一次性发布到同一个 release。
- `release` job 汇总所有安装包生成 `SHA256SUMS-<version>.txt`，并从 `CHANGELOG.md` 抽取对应
  版本段落作为 release 正文；抽取不到时保留原有正文不覆盖。
- `build.yml`：目标矩阵扩为 15 个，新增并通过的有 `i686-unknown-linux-musl`、
  `armv7-unknown-linux-musleabihf`、`armv7-linux-androideabi`。另有一批目标以 `optional`
  （映射到 job 级 `continue-on-error`）试加后连续构建失败，已移出矩阵：
`x86_64-pc-windows-gnu` （runner 缺 MinGW linker；且 `wix.wxs` 的 Package 与 Component
GUID
  写死，GNU 安装包会与 MSVC 版共用 UpgradeCode 互相覆盖安装）、`riscv64gc-unknown-linux-musl`、
  `x86_64-unknown-freebsd`、`x86_64-linux-android`。`optional` 机制保留，供以后新目标试跑时隔离。
- `Cross.toml`：为通过构建的 `armv7-linux-androideabi` 固定 cross 镜像。
- `version.yml`：调用 `build.yml` 的 job 显式声明 `contents:write` + `packages:write`——
  caller 的权限是 reusable workflow 的天花板，缺失会触发 `startup_failure`。
- `version.yml` ：补 workflow 级 `permissions: contents: write` 。本仓库 Actions 的默认
  token 权限是
  `read`，而 bump job 要把版本提交和 tag 推回 main，此前 "Push changes" 步骤必然 403
  （所以 v0.13.3 是手工 `chore(release)` 提交的，该工作流在此 fork 从未跑通过）。
- `README.md` / `README_zh-CN.md`：安装章节新增平台资产对照表与 `SHA256SUMS` 校验说明。
- `AGENTS.md`：新增 Release & Packaging 章节，固化"禁止在 build 矩阵 job 内直接发布"的约束。

> 本节为 CI/发布流程变更，不涉及运行时代码；回归测试由 release 资产清单验证
> （确认 `x86_64/i686/aarch64-pc-windows-msvc` 的 zip 与 msi 同时出现在 release 上）。

## [v0.13.3] - 2026-10-08

### feat(webui): 对标原版 smartdns WebUI——查询日志页面与上游运行统计

**新增能力**（对标原版 smartdns WebUI 的日志中心与上游统计）：

- **查询日志页面**（新导航项"查询日志"）：展示最近 1000
  条查询记录（内存环形缓冲，非持久化，重启清空），支持域名/客户端/记录类型过滤、自动刷新开关（5s）与手动刷新。
- **上游服务器页面增强**：每台上游展示
  IP、端口、协议（UDP/TCP/DoT/DoH/DoQ/DoH3）、安全性（加密/明文）、运行状态（正常/异常）、查询次数、成功次数、失败次数、平均耗时、
  成功率（进度条），并新增总查询/总成功/总失败与总体成功率汇总卡片。
- **总览页新增**：热门域名 Top 10、活跃客户端 Top 10 排行。

**后端实现**：

- `dns_client.rs` ： `NameServer`
  增加原子计数器（query/success/failure/total_time_ns），在查询终态（成功/ServFail/busy/超时/连接错误）记录
  ；被组内竞速 cancel 的请求不计数，保证 `查询次数 = 成功 + 失败` 。新增 `default_server_group()` /
  `named_server_groups()` 公开访问器。
- `dns_mw_audit.rs` ：审计中间件重构为始终注册——内存环形缓冲（ `QUERY_LOG_MAX=1000` ）始终写入供 WebUI
  使用，磁盘审计文件仅在 `audit-enable` 时写入。
- `app.rs`：`AppState` 持有 `DnsClient` 句柄与查询日志环形缓冲，重载配置时同步更新。
- 新增 API： `/api/query-log` （支持 limit/offset/domain/client/qtype 过滤）、
  `/api/stats/top-domains` 、 `/api/stats/clients` 、 `/api/stats/query-types` ；
  `/api/nameservers` 响应扩展为含运行统计的完整模型。
- 前端（ `webui/` ）： `lib/api.ts` 新增 `useQueryLog` / `useTopDomains` / `useClients`
  ，仪表盘新增 `querylog` 页签； `webui/out` 产物随仓库更新。

**注意**： `utoipa_axum::routes!` 多 handler 形式存在路径合并冲突（panic "Overlapping method
route"），统计路由改为单 handler `routes!` 后 `merge` 的方式注册。

### ci(docker): 为 build-docker 添加 packages:write 权限，修复 ghcr.io 推送被拒

`build-docker` job 推送镜像到 ghcr.io 时报
`denied: installation not allowed to Write organization package` ——workflow 级
`permissions` 仅声明 `contents: write` ，缺少 `packages: write` 。给 `build-docker` job
单独添加 `permissions: { contents: read, packages: write }` （job 级覆盖 workflow
级，遵循最小权限）。

### ci: 修复 cleanliness job 的 clippy/fmt 失败

- `proxy.rs` ： `connect_udp` 的 HTTP 分支移除 `needless_return` （改为表达式），通过
  `cargo clippy -- -D warnings` 。
- 运行 `cargo fmt --all` 统一格式（address.rs / config-parser / dns_client /
  dns_mw_cache / server/tls），通过 `cargo fmt --check` 。

### ci(build): build.yml 的 workflow_dispatch 支持 version/prerelease 输入

手动触发 `build.yml` 时可指定 `version` （git tag，如 `v0.13.2` ）与 `prerelease` ，配合
`softprops/action-gh-release` 发布 release；不传时回退使用分支名。

## [v0.13.2] - 2026-08-19

### build(webui): webui/out 静态产物入库，修复默认特性 CI 编译失败

`web-ui` 已加入默认特性，而 RustEmbed 编译期需要 `webui/out` 目录。将该目录从 `.gitignore` 移除并入库，保证
clone 与 CI（test/cleanliness/compatibility/build）在默认特性下可直接编译，无需先构建前端。

### fix(dns_client): Busy 快速失败，切断“busy→重连→更慢”恶性循环

**问题**：运行十余天后 WebUI “上游查询耗时”升至 700~800ms（日志实测 prefetch median=210ms / mean=222ms
/ p95=437ms， `resource too busy` 占查询约 32%）。

**根因**：hickory `DnsMultiplexer::send_message` 在 `active_requests` 超过
`CHANNEL_BUFFER_SIZE(32)` 时返回 `ProtoErrorKind::Busy` 。此前 `is_retryable` 把 Busy
当可重试错误，重试时占用 per-NameServer 信号量槽位空耗；且 hickory `NameServerState::send` 对任意发送错误都
`set_status(Failed)` ，下次查询强制重连（触发全局 200ms socket 速率限制 + TLS 握手），形成“busy → 重连 →
更慢 → 更多 busy”的恶性循环，直接推高延迟。

**修复**：新增 `is_busy()` （匹配 `ProtoErrorKind::Busy` ）并从 `is_retryable()` 中剥离；
`NameServer::lookup` 增加 busy 快速失败分支——不重试、不占槽等待，立即返回错误让 `NameServerGroup`
转向下一个上游。配合既有 `PER_NAMESERVER_CONCURRENCY` 信号量（<32）从源头抑制 busy。

### feat(build): web-ui 加入默认特性

`default = ["common", "self-update"]` →
`default = ["common", "self-update", "web-ui"]` ，默认构建即嵌入 Web 仪表盘，无需显式
`--features web-ui` 。

### fix(config/api): address 托管配置回写避免 panic

**问题**： `ConfigItem::Display` 仅实现了 `Address` / `Server` / `ForwardRule`
等少数变体，其余约 70 个变体均为 `todo!()` 。WebUI 地址管理 API（ `api/address.rs` 的 `create` /
`delete` ）改写 `address.conf` 时会对整份 `ConfigFile` 调用 `format!("{config}")`
序列化写回；只要该文件包含任何非 `Address` 的配置行（如用户手改混入），即触发 `todo!()` **panic**，导致请求失败、配置写回中断。

**修复**：

- `config/parser/mod.rs` ：将 `ConfigItem::Display` 全部 `todo!()` 改为安全占位（输出
  `# unsupported config item: {:?}` 形式），任何变体序列化都不会 panic 并保留原始信息。
- `api/address.rs` ：改写前先 `retain` 仅保留 `Address` 规则与注释/空行，确保托管文件只承载 address
  规则，彻底避免触碰未实现变体。

### fix(dns_client): 空上游组 lookup 避免 panic

`NameServerGroup::lookup` 在 `servers` 为空时以 `mpsc::channel(0)` 创建容量为 0 的通道会直接
**panic**，且后续 `recv()` 无意义空等。改为在开头判断空组直接返回 `NoConnections` 错误。补充单测
`test_name_server_group_empty_lookup_no_panic` 与
`test_config_item_unsupported_display_no_panic` 。

### fix(dns_mw_cache): 修复 get_expired 与 insert 的锁顺序反转死锁

**问题**： `get_expired` 在持有 `prefetch_heap` 锁的整个扫描期内逐个 `await` 各分片锁，而 `insert`
路径是「分片→堆」顺序。两者构成**锁顺序反转**，在预取 worker 与缓存写入并发时相互等待、双向挂起，导致相关查询永久挂起（间歇性脑裂式无响应）。

**修复**： `get_expired` 改为每次只从堆弹出一个候选、立即释放堆锁，再单独锁分片判定；需保留的条目统一放回堆。同步 `clear()` 补清
`prefetch_heap` 。

### fix(proxy): UDP 上游误配 HTTP 代理不再 panic

`connect_udp` 的 `ProxyProtocol::Http` 分支原为 `unimplemented!()` （panic）。改为返回
`io::Error(Unsupported)` ，由 dns_client 正常降级。

### fix(server): 单个监听器 bind 失败不再整进程 panic

`bind_to` 原为绑定失败即 `panic!("cound not bind...")` 。改为返回 `io::Result<T>` ，7 处调用点以
`?` 上抛 `crate::Error` ，单地址失败不再拖垮其它监听器。

### fix(server): DoT 握手加超时（防 slowloris）

`tls_acceptor.accept()` 外包 `tokio::time::timeout(timeout, ...)`
，客户端建连后不完成握手即关闭连接，避免 task + socket 被半开连接长期占用。

### fix(dns_mw_audit): 审计发送不再阻塞请求返回路径

`audit_sender.send().await` （有界通道 cap=100）原本在请求返回路径上阻塞，写盘慢时所有 DNS 响应延迟被审计速度拖住。改为
`try_send` ，满则丢弃（审计允许丢失）。

### fix(dns_conf): conf-file 加载失败 / 未知指令不再 panic 或静默

- `conf-file` 指向无读权限文件时原为 `load_file().expect(...)`（启动 panic），改为 `error!` 后继续加载。
- 拼写错误或未知指令原为 `warn!`（默认日志级不可见），升级为 `error!`。

### fix(dns_mw_cache): clear() 同步清空预取就绪堆

重载/`rcache` 清空缓存后，原 `prefetch_heap` 残留旧 Query；现一并 `clear()`。

### fix(dns_mw_audit): 审计写线程 into_inner 失败不再 panic

后台审计 task 内 `writer.into_inner().expect(...)` 失败会导致审计静默停止，改为 `if let Ok` 失败则
`warn!` 。

### fix(resolver): CLI 非 UTF-8 参数不再 panic

`arg.into_string().expect(...)` 改为返回 `Err`，由上层报错退出。

### fix(server): alt_svc 响应头构建失败不再 panic

`HeaderValue::from_str(...).expect(...)` 改为
`unwrap_or_else(|_| HeaderValue::from_static(""))` 。

### fix(dns_mw_addr): 防御性 unreachable!() 改为 return None

`match query_type { A=>, AAAA=>, _ => unreachable!() }` 改为 `_ => return None`
，避免未来扩展 IP 类记录类型时变真实 panic。

### fix(app): 修复背景（预取）请求被静默丢弃导致的 active_queries 计数泄漏

**问题**：请求循环对背景请求采用「空闲 30min 或 `bg_batch` 满时丢弃」策略，但丢弃既不入 `bg_batch` 也不入 `batch`
，导致 `sender` 永不回送、等待方 task 永久阻塞，且 `active_queries` 原子计数只增不减（泄漏），最终统计/广告栏失真。

**修复**：移除脆弱的空闲丢弃逻辑，背景（预取）请求统一进入 `bg_batch` （由 `background_concurrency=4`
限流）。空闲期预取开销可忽略且缓存保持新鲜；所有请求均被处理， `active_queries` 计数严格平衡。

### fix(app): 消除 process() 热路径上的 todo!() panic

**问题**： `OpCode::Status/Notify/Update/Unknown` 与 `MessageType::Response` 在
`process()` 中走 `todo!()` （即 `panic!` ）。客户端一旦发出此类报文，处理 task 崩溃、查询永久挂起（若
`panic=abort` 更会拖垮整个进程）。

**修复**：不支持的 opcode 返回 `ResponseCode::NotImp` 、意外收到的 Response 报文返回
`ResponseCode::Refused` ，均为合法空响应，不再 panic。

### fix(dns_client): SERVFAIL/REFUSED 现在触发上游熔断

**问题**： `NameServer::lookup` 对 `Ok(response)` 一律 `record_success()` 。但
SERVFAIL/REFUSED 是**合法 DNS 响应**（ `first_answer()` 返回 `Ok`
），于是持续出错的上游被误判为健康，永不进入熔断冷却，反复空耗 3s 超时 + 占信号量槽位。

**修复**：在 `Ok(response)` 分支检查 `response.response_code()` ； `ServFail` / `Refused`
改调 `record_failure()` （仍回传响应，由 `NameServerGroup` 继续尝试其它上游），连续 3 次失败即触发 30s 冷却跳过。

### fix(dns_client): 提升 is_retryable 鲁棒性（匹配 ProtoErrorKind）

**问题**： `is_retryable` 用 `err.to_string().contains("receiver was canceled")` 与
OS 错误码嗅探来判断可否重试。hickory 一旦改动错误文案或平台码，重试逻辑即静默失效。

**修复**：直接匹配 `ProtoErrorKind::Busy` / `Canceled(_)` / `Io(资源耗尽码 10055/105)`
，消除对错误字符串与 OS 码的脆弱依赖。

### fix(dns_client): Mutex 中毒时不再 panic

`NameServer::in_cooldown` / `record_failure` 对 `last_failure` 标准 Mutex 使用
`.unwrap()` ，在 Mutex 中毒时会 panic。改为 `.unwrap_or_else(|e| e.into_inner())` 。

### fix(dns_mw_ns): 双栈回退空结果不再 unreachable!() panic

`IpStrategyResult::Fallback` 的 ok/err 任务均为空时原走 `unreachable!()` ，理论不可达但一旦触发即
panic。改为返回 `Err(ProtoErrorKind::NoConnections)` 。

### fix(app): FormError 分支去脆弱 expect

报文解析失败分支原为 `kind.into_form_error().expect(...)` （匹配守卫已确认存在）。改为 `match` 的
`Ok/Err` 分支，异常时保守返回空响应而非 panic。

### fix(dns_client): 上游引用不存在的代理名时给出告警

构建 `NameServer` 时若上游 `proxy` 字段引用的代理名未在 `proxies` 表中找到，原静默降级为直连；现改为 `warn!`
提示，便于发现配置错误。

### chore: 多项小修（注释/命名对齐）

- `dns_client.rs` 注释「并发数设为 16」对齐真实常量 `PER_NAMESERVER_CONCURRENCY = 12`。
- `app.rs` `add_stats_snapshot` 形参 `cache_hits` 改名为 `query_hits` ，与调用处传入的
  `cache_query_hits` 语义一致。

### fix(dns_mw_cache): 修复预取扫描循环定时器泄漏导致的长期运行性能劣化

**问题**：实例长时间运行后网络明显劣化（上游查询耗时飙到 400ms+），命令行被预取 DEBUG 日志刷屏（
`Domain prefetch check will be performed in 39718.2160968s.` 与
`[prefetch] check: cache=4067 entries, elapsed ...` 每 30~90s 重复）。

**根因**： `DomainPrefetchingNotify::notify_after` 每次调用都 `tokio::spawn` 一个
**detached `sleep` 定时器任务**，且永不取消前一个任务。两个调用点中：

1. `handle()` 的缓存**未命中写入**路径（ `notify_after(Duration::from_secs(ttl))` ， `ttl`
   为真实记录 TTL，可达数万秒）在每次缓存写入时都派生一个长生命周期定时器；
2. 预取扫描循环自身每轮也派生一个（由堆驱动、有界，本无问题）。

随运行时间累积，成千上万个挂着 `tokio::time::Sleep` 的永久 future 占据 tokio timer 堆，且各自到点后
`notify_one()` **误唤醒**扫描循环 → 触发 `get_expired` 持锁扫描 +
刷屏日志。这就是"长期运行后性能劣化"的真凶（之前排查的"网页打不开"实为本地代理 `127.0.0.1:7890` 问题，与此无关）。

**修复**：

- `DomainPrefetchingNotify` 改为轻量唤醒器：去掉 `tick` / `RwLock` / `notify_after` ，只保留
  `notify_one()` （零任务派生）。
- 预取扫描循环改用**单个可重置定时器**： `tokio::select!` 在 `sleep_until(next_check)`
  （依据堆中最近过期时间重置）与 `notified()` （插入路径立即唤醒）之间等待，彻底消除定时器泄漏。
- `handle()` 未命中写入路径由 `notify_after(ttl)` 改为仅 `notify_one()`
  唤醒扫描循环，实际调度完全交给扫描循环。
- 删除 `[prefetch] check: cache=...` 刷屏日志（其 `entry_count()`
  还需持全部分片锁全表遍历），并将每条查询都打印的 `[cache] hit` / `bg-refresh queued` 由 `debug!` 降级为
  `trace!` ，使 `log-level debug` 不再刷屏。

**验证**： `cargo check --features web-ui` 通过；
`cargo test --bin smartdns dns_mw_cache` 9 项全过。部署后日志不再出现上述两行预取刷屏，且无需再派生 detached
定时器。

### fix(dns_mw_cache): 恢复否定缓存（negative caching）以提升命中率

**问题**：Web UI 显示缓存命中率长期仅 44%，而原版 smartdns 可达 90%+。

**根因**： `dns_mw_cache.rs` 中 `negative_ttl` 相关逻辑被注释掉，导致 NXDOMAIN /
NODATA（否定应答）完全不被缓存。实测最近 1 小时真实客户端查询中 **47.1% 为否定应答**（绝大多数是双栈域名的 AAAA 查询无 AAAA
记录），这些每次都被重新向上游解析，全部计为未命中。

**验证**（直连 127.0.0.1:9053 受控实测）：

- 正向缓存（5 个真实域名各查 2 次）→ 第二次 100% 命中 ✅
- serve-expired（24 个已过期条目）→ 83% 命中 ✅（说明 600s TTL 硬上限被 7 天陈旧窗口掩盖，非命中率主因）
- 否定缓存（`rdelivery.qq.com` AAAA，已知 NXDOMAIN，查 2 次）→ miss +2、hit +0 ❌

**修复**：

- `dns_mw_cache.rs` ：对 NXDOMAIN / NODATA 响应调用新增 `insert_negative()` ，按 SOA
  minimum TTL（限幅 60s~3600s）入缓存；命中时原样返回并计为 hit。SERVFAIL / REFUSED 仍不缓存；否定条目不进
  prefetch 堆。
- `dns_conf.rs` / `config/cache.rs`：新增 `cache-negative` 配置（默认 `yes`，对齐原版）。
- `smartdns.conf`：已显式加 `cache-negative yes`。

**说明**：命中率公式 `cache_query_hits / total_queries` 本身正确（ `hits + misses == total`
自洽）；界面 `cache_hits` 字段为各条目命中计数之和（跨重启累加），与 `total_queries` 不可比，仅为展示用，不影响真实命中率。

### perf(stats): 消除 `/stats` 每次轮询的全缓存克隆

**问题**： `src/api/stats.rs` 每次 `/stats` （Web UI 高频轮询）都调用 `cached_records()`
，**克隆最多 `cache-size` (65536) 条记录**，只为算出有歧义的 `cache_hits` 字段（各条目命中计数之和，跨重启累加、与
`total_queries` 不可比）。这是 dashboard 刷新时的隐藏 O(缓存大小) 扫描。

**修复**：

- `cache_hits` 与 `cache_query_hits` 统一改用 O(1) 的全局命中原子计数 `DnsCache::query_hits()`
  ；
- `cache_size` 改用 `DnsCache::entry_count()` （仅跨 16 个分片各取 `.len()` ，O(分片数) 而非
  O(条目数)）； `entry_count` 提升为 `pub` 。
- `cached_records()` 仍保留给缓存管理列表接口（`api/cache.rs:35`），不受影响。

**收益**：dashboard 轮询从「克隆数万条记录」降为「几次原子读 + 16 次轻量锁」，长缓存下延迟尖刺消除。

### perf(dns_mw_cache): 命中即预取去冗余，削减热域名后台查询量

**问题**： `handle()` 在**每一次**缓存命中（Valid / Expired 分支）都调用 `try_prefetch`
向后台入队一次上游重查。堆驱动预取（ `get_expired` ）本已在到期时刷新，命中即预取只是补充，但「每个命中都打上游」对长 TTL
热域名是持续无谓的查询量与日志量（受 channel 容量与信号量限流，但仍有常驻后台流量）。

**修复**：新增门槛常量 `ON_HIT_PREFETCH_REMAINING_TTL = 600` (秒)。仅当缓存条目**剩余 TTL < 600s**
时才在命中时触发后台刷新；serve-stale 条目 TTL 已被改写为回复 TTL（远低于门槛），照常刷新。临近过期即刷新的保鲜效果不变，长 TTL
条目的无谓后台流量被消除。

### fix(dns_mw_cache): 修复双栈 NODATA（CNAME+SOA）响应漏缓存导致命中率偏低

**问题**：即便已恢复否定缓存，Web UI 命中率仍长期停在 ~76%，明显低于原版 smartdns 的 90%+。

**根因**： `is_negative_response()` 将 NODATA 判定为「 `NoError` 且**应答区为空**」。但双栈域名的 AAAA
查询在只返回 `CNAME + SOA` （无 AAAA 记录）时，应答区**非空**（含 CNAME），于是：

1. 阴性判定不满足 → 阴性缓存分支绕过；
2. `handle()` 的 bypass 分支（应答里没有与查询类型匹配的记录）又直接跳过缓存。
两道关卡叠加，这类高频 NODATA 响应**永不进缓存**，每次都打到上游。这正是原版会缓存、本分支漏掉的那 ~14 个百分点。

**修复**：将 NODATA 判定改为 RFC 2308 定义——「 `NoError` 且**应答区没有查询类型的记录**」（如 AAAA 查询无
AAAA，仅有 CNAME 亦算 NODATA）。 `is_negative_response(resp, query)` 现在接收原始 `Query`
以比对记录类型； `handle()` 中性判定位于 bypass 之前，故 CNAME+NODATA 会在 bypass 前被当作阴性响应缓存。
`insert_negative()` 存的是完整 `DnsResponse` （含 CNAME+SOA），命中时原样返回，不留破损响应。

**验证**（直连 127.0.0.1:9053 受控实测）：

- 修复前： `www.csdn.net` / `www.oschina.net` AAAA（仅返回 CNAME）查 2 次，第 2 次仍
  55~69ms（打到上游），不计入命中 ❌
- 修复后：第 2 次应 <5ms（缓存命中）✅（由 `test_is_negative_response_cname_nodata` 单元测试锁定）

**说明**：实测家庭网络中此类双栈 NODATA 占否定应答的绝大部分，修复后稳态命中率应接近原版 90%+ 量级。

### fix(dns_mw_addr): 修复 AddressMiddleware 重建响应丢失 from_cache 标记

**问题**：Web UI 仪表盘显示矛盾的缓存统计——命中率显示 76.6%（4414 命中 / 5766 总查询），但下方却显示"0 命中 + 5766
未命中"、"缓存命中耗时 0.0ms（0 次命中）"、"上游查询耗时 1290.5ms（5766 次未命中）"。

**根因**： `AddressMiddleware` 在 `next.run()` 返回后，当 records 被修改（ `Cow::Owned` 路径）时用
`DnsResponse::new_with_deadline` 重建响应。该构造函数重置 `from_cache: false` 和
`name_server_group: None` ，丢失缓存命中标记。用户配置了 `max-reply-ip-num` 、 `rr-ttl-min` 、
`rr-ttl-max` 、 `rr-ttl-reply-max` 都会触发 `Cow::Owned` 路径，导致几乎所有缓存命中的响应都被误算作未命中。

**数据流**：缓存命中时 `dns_mw_cache.rs` 调用 `res.mark_from_cache()` 和 `query_hits +1`
（两个计数器都正确），但响应返回经过 `AddressMiddleware` 时被重建， `from_cache` 丢失。 `app.rs` 的
`lookup.is_from_cache()` 返回 false， `cache_hit_queries` 始终为 0。前端命中率用
`cache_query_hits` （正确），但命中/未命中数用 `cache_hit_queries` （错误，恒 0）和
`cache_miss_queries` （错误，等于总查询数）。

**修复**：在 `Cow::Owned` 重建后保留原 lookup 的 `from_cache` 和 `name_server_group`
标记。添加两个回归测试验证 TTL 调整和 `max-reply-ip-num` 截断场景下 `from_cache` 标记的保留。

### style: 修复 CI cleanliness 检查失败

`cargo fmt --check` 在 5 个文件检测到格式 diff（行宽换行），导致 GitHub Actions 的 cleanliness job
全平台失败。运行 `cargo fmt --all`
统一格式后通过。涉及文件：app.rs、dns_client.rs、dns_mw_cache.rs、dns_mw_ns.rs、connection_provid
er_tests.rs。

### fix(dns_client): 消除 NameServerGroup 僵尸请求根因

**问题**：长时间运行后出现大量 `resource too busy` 错误（实测 1057 次/h），并伴随网络查询异常。

**根因**： `NameServerGroup` 使用 `FuturesUnordered` + 早期 return，首个有效结果返回时 drop 其余
future。被 cancel 的请求在 `DnsMultiplexer` 的 `active_requests` 中遗留 request
ID，形成"僵尸请求"。慢速上游服务器（5s 超时）让僵尸长期占用 32 个槽位，导致新请求触发 `Busy` 错误。

**修复**：改用 detached task + mpsc channel，每个服务器查询独立 spawn。首个有效结果返回后，其余 task
在后台自然完成并释放槽位，不产生僵尸。 `PER_NAMESERVER_CONCURRENCY` 恢复为 16（实测数据表明降至 8 反而恶化 busy 率 3
倍）。

### merge: 同步上游 upstream/main (v0.13.1)

同步上游 7 个提交：

- **feat: PTR 反向查询支持 LAN 主机** — 解析 PTR 查询名称提取 IP 地址，从 dhcp.leases 文件查找主机名，返回 PTR
  记录。支持 IPv4/IPv6。
- **feat: 中间件重排序** — `DnsmasqMiddleware` 提前到 `DnsZoneMiddleware` /
  `DnsHostsMiddleware` 之前，使 dnsmasq 租约查找优先于 hosts 文件。
- **tweak: 依赖更新 + let-chain 重构** — 大规模依赖版本更新，移除 patch-crate，代码统一使用
  `if let X && let Y` 语法。
- **docs: AGENTS.md 代码原则、贡献指南、git 提交策略**
- **chore: 版本升至 0.13.1**

### feat(stats): 区分缓存命中/未命中/预取的查询时间统计

Web UI 实时显示四项指标：综合平均查询时间、缓存命中耗时、上游查询耗时、后台预取耗时。

### fix(dns_client): per-NameServer 信号量替代全局信号量

每个服务器独立限制并发请求数，避免 `NameServerGroup` cancel 产生的僵尸请求连锁影响其他服务器。

### fix: DNS 查询并发限制与重试逻辑

- 添加全局 DNS 查询并发限制器
- 为 `resource too busy` 错误添加重试逻辑（指数退避 50ms→1s，最多 5 次）
- 扩展重试覆盖 `receiver was canceled` 错误
- 修复重试死循环

### perf: DNS 中间件管线冗余分配优化

### refactor: 拆分 lookup_ip 策略

将 `lookup_ip` 策略拆分为独立函数（ `FirstPing` 、 `FastestIp` 、 `FastestResponse` ），用
`FuturesUnordered` 替代 `select_all` ，缓存 `server_group_name` 。

## [0.13.0] - 2026-06

### feat: Web UI 仪表盘

内置 Web 仪表盘，支持系统概览、上游服务器检查、缓存管理（搜索/刷新）和规则管理。

### feat: 高级统计与监控

分别跟踪前台和后台查询指标，包括查询次数和平均响应时间。

### feat: 缓存预取优化

智能缓存预取，可配置批量限制、最小间隔和指数退避。
