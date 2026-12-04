# SmartDNS-rs 项目审计报告（2026-12-02）

- 审计对象：`D:\workspace\samrtdns-rs`，`main` @ `cc01dc5`，版本 `0.13.9`
- 审计范围：`src/`、`tests/`、`webui/src/`、`.github/workflows/`、`docs/`、`AGENTS.md`、`TODO.md`
- 说明：用户要求「审计后立即修复」，因此每条问题都带**本轮状态**；报告仍按「现状 → 问题 → 建议 → 优先级与并行性」组织，零背景的 Agent 可以直接照单开工。

## 一、现状描述

### 1.1 规模

| 项目 | 数量 |
| :--- | :--- |
| Rust 源文件 | 167 个，32,870 行（`src/`） |
| 集成测试文件 | 1 个（`tests/e2e_dns_test.rs`；审计时的影子测试已删除） |
| WebUI 源码 | 19 个文件（`webui/src/`），`webui/out/` 有 40 个入库构建产物 |
| 文档 | `docs/` 13 份 Markdown（2026-12-04）+ 根目录 `AGENTS.md`、`TODO.md`、`CHANGELOG.md` |
| CI 工作流 | `build.yml`、`nightly.yml`、`nightly-macos.yml`、`test.yml`、`perf.yml`、`web-ui.yml`、`version.yml`、`wfcleanup.yml` |
| 测试基线（审计时） | 419 + 10 = 429 passed / 0 failed / 13 ignored（`--features disable_icmp_ping`） |
| 测试基线（当前） | 472 个非 e2e：460 passed / 12 ignored + 3 e2e passed（2026-12-04，见 `TEST-MATRIX.md`） |
| 覆盖率（当前） | Regions 70.85% / Functions 71.31% / Lines 72.81%（WSL `cargo llvm-cov --workspace`，2026-12-04） |
| WebUI 单测（当前） | 22 个通过（`npm test`，node:test；format/chart/api/dashboard-forms） |

### 1.2 结构

- 入口 `src/main.rs`：CLI（`run` / `service` / `test` 子命令），Linux 下先降权再 `app::serve`。
- 调度与统计 `src/app.rs`：UDP/TCP 收包、前台/后台批次、`active_queries` 限流、统计快照与环形历史。
- 中间件链（`build_middleware`，实际顺序）：
  `force-no-cname → fail-packet → audit → cname → dns64 → addr →
  dnsmasq → zone → hosts → nftset → ipset → cache → dualstack →
  bogus → nameserver`。
- 上游 `src/dns_client.rs`：多上游并发、按 `query_time` 取最快、熔断与半开探测。
- 配置 `src/config/`：自研 nom parser，键集以 `parser/*.rs` 为准；
  未知键会被静默当成空行（已在 AGENTS.md 记录）。
- HTTP API `src/api/`：axum + utoipa，`stats`、`query_log`、
  `domain_set`、`config`、`nameserver` 等。
- 服务管理 `src/service/`：systemd / OpenRC / sysvinit（Linux）、
  OpenWrt procd（放在 initd 脚本里）、launchctl / brew（macOS）、Windows Service。

### 1.3 质量水平

- `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` 本轮收尾时全绿。
- 单元测试集中在各文件末尾；`src/app.rs`、`src/dns_conf.rs`、
  `src/dns_mw_cache.rs`、`src/dnsmasq.rs` 覆盖较厚。
- 文档与 C 版对齐做得细：`docs/port-gap-analysis.md` 逐条记录 114 条 C 指令的移植状态与启用写法。
- 主要短板：网络/策略类路径（`dns_mw_ns.rs`）此前几乎没有单测；`tests/`
  端到端回归只剩 1 个文件；WebUI 测试刚起步（node:test 覆盖
  format/chart/api/dashboard-forms 22 例，组件 DOM 渲染仍未覆盖）。

## 二、问题清单

### 2.1 文档一致性

| ID | 位置 | 问题 | 严重度 | 影响 | 本轮状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| D-1 | `TODO.md` | `log-console`、`audit-console` 未勾选，但解析、默认值与消费逻辑都已实现 | 低 | 后续维护者误判功能缺失 | 已修（勾选） |
| D-2 | `docs/port-gap-analysis.md` | 未记录 Rust 版新增的统计指标（区间查询量、间隔耗时、后台采样） | 低 | 下轮审计可能重复登记为「缺口」 | 已修（新增 §23） |
| D-3 | `AGENTS.md` | Release 章节仍写 15 个 target 同一矩阵、`optional: true` 兜底，与拆分后的 `build-macos` 不符 | 中 | 后续改动会按错误模型加 job，重复踩 cancelled 的坑 | 已修 |

### 2.2 文档缺漏

| ID | 位置 | 问题 | 严重度 | 影响 | 本轮状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| D-4 | `AGENTS.md` | CI 工具链 pin、macOS 隔离原因、`cleanliness` 合并未成文 | 中 | 新人/Agent 不知道为何不能回退到 `stable` | 已修（补两段说明） |
| D-5 | `docs/` | 服务管理器支持范围（systemd / OpenRC / sysvinit）没有文档 | 低 | 容器/Alpine 用户遇到「无服务管理器」不知如何处理 | 已修（错误信息 + 本报告；OpenRC 新增） |

### 2.3 架构优化点

| ID | 位置 | 问题 | 严重度 | 影响 | 本轮状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| A-1 | `src/app.rs` | 前台/后台批次的提交逻辑各写一遍，后台那份此前还漏了 permit 排队 | 中 | 两处纪律容易再次分叉 | 已修（后台补齐，逻辑仍各一份；抽公共函数留作后续） |
| A-2 | `src/dns_mw_audit.rs` | 每条查询固定构造 `DnsAuditRecord` + `QueryLogEntry`（5–7 次小分配）并抢一次全局 `Mutex`，即使审计落盘关闭 | 中 | 高 QPS 下的常数开销；但 Top 域名/Top 拦截统计依赖该数据 | 部分修复（无审计消费者时跳过 `DnsAuditRecord`，少 3 次克隆；查询日志仍常开，改语义需产品决策） |
| A-3 | `src/server/udp.rs` | 所有 UDP 报文经单个 `UdpStream` 任务的 mpsc 通道收/发，单点串行 | 高 | 吞吐卡在约 5.4 万 QPS，只有 C 版的三分之一 | 已修（多接收循环 + 直接 `send_to`，实测 27–31 万 QPS） |

### 2.4 代码写法

| ID | 位置 | 问题 | 严重度 | 影响 | 本轮状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| C-1 | `src/app.rs` 后台批次 | `try_acquire_owned` 失败时批次留在调度循环，future 永不 poll | 高 | 请求无应答、`active_queries` 只增不减，最终触顶 `max-query-limit` 把正常查询打成 REFUSED | 已修 |
| C-2 | `src/api/stats.rs` | `GET /api/stats` 内写快照，GET 带副作用 | 中 | 多客户端/重试污染时间轴；不开面板就没有曲线 | 已修（后台 10s 采样） |
| C-3 | `dns_mw_audit.rs`、`api/{stats,query_log,domain_set}.rs` | `Mutex::lock().unwrap()`，一次写 panic 后所有后续查询 panic | 中 | 单点故障放大为全局不可用 | 已修（`into_inner` 容错） |
| C-4 | `src/dns_mw_ns.rs` | `handle_strategy_result` 的 `unreachable!()` 是生产代码 panic 点 | 中 | 上游应答在过滤/别名展开后变化时进程崩溃 | 已修（退回第一个可用应答） |
| C-5 | `src/service/linux/mod.rs`、`runit/mod.rs` | 无 systemd/init.d 时 `unimplemented!()`；`runit` 模块只有 `todo!()` 且从未接线 | 中 | 精简容器执行 `service install` 直接 backtrace | 已修（返回 `Unsupported`，删除死模块） |
| C-6 | `Cargo.toml` | `--features disable_icmp_ping` 构建会报 `surge-ping` 未使用 | 低 | 只影响该 feature 组合，默认构建无告警 | 已知接受（feature 与依赖的固有张力） |
| C-7 | `src/service/installer.rs` | 写文件内容时只开 `create/write`，没有 `truncate`；覆盖较短内容会留下旧文件尾部 | 中 | 安装默认配置或升级服务文件时可能留下脏数据，配置解析结果不可预期 | 已修（`truncate(true)`，并用失败用例复现后锁定） |

### 2.5 测试覆盖率

| ID | 位置 | 问题 | 严重度 | 影响 | 本轮状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| T-1 | `src/dns_mw_ns.rs` | 771 行、全项目最复杂的策略逻辑（FirstPing / FastestIp / FastestResponse / most_frequent_ip）只有 1 个联网 `#[ignore]` 测试 | 高 | 策略回归只能靠线上表现发现 | 已修（9 个纯函数单测） |
| T-2 | `tests/stats_test.rs`、`tests/cache_prefetch_test.rs` | 影子实现：自定义 `StatsCounter` / `PrefetchConfig`+`ExponentialBackoff`+`PrefetchRateLimiter`，不复用真实 crate（后者在 `src/` 里根本没有对应类型），改坏真实现测试仍绿 | 中 | 虚假的安全感 | 已修（两个文件都删除；真实逻辑单测在 `app.rs`，prefetch 堆键另有 3 个单测） |
| T-3 | `webui/src/` | WebUI 测试刚起步：node:test 已覆盖 `format.ts`、`chart.ts`、`api.ts` 15 例，组件仍为零覆盖 | 中 | 前端回归仍主要靠手点 | 已修（2026-12-04：新增 `dashboard-forms.ts` 7 例，覆盖配置行和订阅表单请求体、订阅统计；`npm test` 22 例。未引入 DOM 依赖，组件 DOM 渲染仍靠手点） |
| T-4 | `src/service/` | 服务定义、安装项、命令拼装原无单测 | 低 | 平台差异靠人工验证 | 已修（2026-12-04：`Installer` 7 例、Windows 服务定义 1 例、Linux 服务模板 4 例；Linux 已用 WSL 全量 check/clippy/test 验证） |
| T-5 | `tests/` | 端到端链路（UDP 收包 → 缓存 → 假上游 → 应答）无测试文件 | 中 | 调度/限流/中间件顺序缺回归 | 已修（`tests/e2e_dns_test.rs`，2026-12-04） |
| T-8 | `wire::connection_provider_tests` | 信号量并发用例直接抢进程级全局许可，并行用例会短暂占用，`try_acquire` 随机失败 | 中 | 推送/CI 随机红（2026-12-02 实际踩到） | 已修（改用独立实例验证同一并发上限） |

### 2.6 测试严谨性

| ID | 位置 | 问题 | 严重度 | 影响 | 本轮状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| T-6 | 新增的 ns 单测 | 断言到具体 IP、查询名、查询类型与错误类别，不是只断言 `is_some()` | — | — | 符合要求 |
| T-7 | `src/app.rs` 统计测试 | 已改为调用真实 `push_stats_snapshot`，不再复制实现 | — | — | 符合要求 |

### 2.7 工程规范

| ID | 位置 | 问题 | 严重度 | 影响 | 本轮状态 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| E-1 | `build.yml` / `nightly.yml` | darwin 与 Linux/Windows 同矩阵，macOS runner 排队拿不到时 job 被 **cancelled**；`continue-on-error` 只覆盖 failure，不覆盖 cancelled，整轮（含 release/docker）判失败 | 高 | 发版被随机拖红；历史 run `44299869754`、`44081165852`、`43416228190` | 已修（拆 `build-macos` + `nightly-macos.yml`） |
| E-2 | `.github/actions/setup/action.yml` | 默认 Rust 版本是浮动的 `stable`；2026-11-09 升到 1.100 引入新 lint，`cleanliness` 三 job 同红（Test run `44086013978`） | 高 | 代码没改也可能突然红 | 已修（pin `1.100.0`） |
| E-3 | `test.yml` | `cleanliness` 三个 matrix 条目在同一个 ubuntu 上跑完全相同的命令 | 低 | 三倍等待、三倍噪音 | 已修（合并为 1 个 job） |
| E-4 | `perf.yml` | 硬编码 `rust_toolchain: stable`，artifact action 版本落后 | 低 | 与全局 pin 不一致 | 已修 |
| E-5 | `justfile` | `cleanliness` 缺 `--all-targets`，弱于 AGENTS.md 宣称的硬门槛 | 中 | 测试代码的 clippy 问题漏到 CI | 已修 |
| E-6 | `.github/workflows/*` | actions 未按 SHA 固定 | 低 | 供应链风险 | 已知接受（跟随上游 v4/v5 大版本） |

## 三、改进建议

### 3.1 已执行（本轮）

| ID | 做法 | 涉及文件 | 验证方式 |
| :--- | :--- | :--- | :--- |
| C-1 | 后台批次改为在 spawn 的任务里 `acquire_owned().await`，permit 随任务释放 | `src/app.rs` | `cargo test`；人工核对 permit 生命周期 |
| C-2 | `serve()` 启动固定 10s 采样任务；`push_stats_snapshot` 负责同秒去重与 120 点上限；GET 删除写调用 | `src/app.rs`、`src/api/stats.rs` | `test_stats_snapshot_history_cap_and_dedupe`；GET 连打两次对比历史长度 |
| C-3 | 锁中毒统一改用 `PoisonError::into_inner` 取回内部值 | `dns_mw_audit.rs`、`api/{stats,query_log,domain_set}.rs` | `cargo test`；人为毒化锁后查询仍返回 |
| C-4 | 选中 IP 不在应答时记 error 并返回第一个可用应答；无应答返回 `NoConnections` | `src/dns_mw_ns.rs` | 新增 9 个单测（含缺失 IP、空应答） |
| C-5 | `create_service_definition` 返回 `io::Result`；无管理器返回 `Unsupported`；删除 `runit` | `src/service/linux/mod.rs`、`src/service/mod.rs`、`src/main.rs`、删除 `src/service/linux/runit/mod.rs` | `cargo check`（Windows）；Linux 容器手工执行 `service install` 看错误文本 |
| T-1 | 为 `most_frequent_ip`、`handle_strategy_result` 补边界/异常用例 | `src/dns_mw_ns.rs` | `cargo test dns_mw_ns`：9 passed |
| T-2 | 删除影子测试，保留 `app.rs` 内真实逻辑单测；prefetch 堆键补 3 个单测 | 删除 `tests/stats_test.rs`、`tests/cache_prefetch_test.rs`；`src/dns_mw_cache.rs` | 全量测试仍绿 |
| T-5 | 新增真实进程级 e2e：`smartdns run` 子进程 + 假 UDP 上游，覆盖缓存命中、`address` 拦截不访问上游、`max-query-limit` 回 REFUSED；顺带修复空闲期 `active_queries` 不归还 | `tests/e2e_dns_test.rs`、`src/app.rs` | `cargo test --test e2e_dns_test`；连跑 3 次通过 |
| A-3 | UDP 改为多个接收循环，处理完直接 `send_to`，去掉单点 `UdpStream` 通道 | `src/server/udp.rs` | 新增真实 UDP 收发单测；dnsperf 对照见 `docs/PARITY-AND-PERF-2026-12-02.md` |
| A-2 | 无审计消费者时跳过 `DnsAuditRecord`，直接填查询日志条目 | `src/dns_mw_audit.rs` | 全量测试；dnsperf 压测 |
| C-7 | 内容写入改为 `truncate(true)`，覆盖时清掉旧尾部；补 Backup/Preserve/Keep/RemoveIfEmpty 与截断回归用例 | `src/service/installer.rs` | `cargo test service::installer::tests`：7 passed；全量测试 |
| T-4 | 补 Windows 服务定义命令快照测试，验证 `sc.exe` 安装/卸载/启停/状态参数与 `binpath` | `src/service/windows/mod.rs`、`src/service/service_manager.rs` | `cargo test service::windows::tests`：1 passed |
| D-6 | 新增 `docs/CI.md`：workflow 拓扑、reusable build 权限、Rust/Node pin、macOS cancelled/release 缺包/crates.io 失败排查；`AGENTS.md` 加指针 | `docs/CI.md`、`AGENTS.md`、`docs/README.md` | markdownlint；YAML 解析 |
| T-8 | 信号量用例改用独立实例，构造逻辑抽 `new_socket_create_semaphore()` | `src/libdns/custom/connection_provider.rs`、`connection_provider_tests.rs` | 全量测试连跑；推送前门禁通过 |
| E-1 | darwin 拆独立 job/workflow；`release`、`build-docker` 要求完整产物集 | `.github/workflows/{build,nightly,nightly-macos}.yml` | `python -c yaml.safe_load` 校验；`gh workflow view` |
| E-2 | composite setup 默认 `rust_toolchain: 1.100.0` | `.github/actions/setup/action.yml` | 本地 `cargo +1.100.0 fmt/clippy` |
| E-3/E-4/E-5 | 合并 cleanliness、去 stable pin、artifact v5、justfile 加 `--all-targets` | `test.yml`、`perf.yml`、`justfile` | YAML 校验 + 本地 `cargo clippy --all-targets` |
| D-1..D-5 | 勾选 TODO、补 port-gap §23、补 AGENTS CI 说明与 job 表 | `TODO.md`、`docs/port-gap-analysis.md`、`AGENTS.md` | 通读比对代码 |

### 3.2 待办（按优先级）

| ID | 做法 | 涉及文件 | 验证方式 | 优先级 | 并行性 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| A-2 | 查询日志惰性化：仅在 WebUI 查询日志被访问时收集；Top 统计改用计数器而非保存全量条目 | `src/dns_mw_audit.rs`、`src/api/query_log.rs`、`src/api/stats.rs` | 压测前后 QPS 对比；Top 域名结果与旧版一致 | P2（剩余部分需产品决策） | 串行 |
| T-3 | WebUI 测试：继续用现有 node:test（不引入 vitest），下一步覆盖组件交互 | `webui/src/lib/*.test.ts`、`webui/src/app/**` | `npm test` 已进 WebUI CI | P2（剩余组件） | 可并行 |
| T-4 | ~~为 `initd`/`systemd` 的服务文件内容补快照测试~~ 已完成；Linux 全量已在 WSL 验证 | `src/service/mod.rs` | `cargo test service::tests`：4 passed；WSL `cargo test --workspace`：432 passed / 12 ignored | 已关闭 | — |

## 四、优先级与并行性

- **P0（已完成）**：C-1、E-1、E-2、T-1、T-2、A-3。分别对应
  「请求挂死」「发版随机红」「CI 随机红」「核心策略无测试」「假测试」
  「UDP 单点吞吐」。
- **P1（已完成）**：T-5（app 级端到端回归，见 §3.1）。
- **P2**：T-3、T-4、A-2 剩余部分，写集互不重叠，可并行。
- **P3（已完成）**：D-6。

`affected_files` 汇总（并行门禁输入）：

- A-2：`src/dns_mw_audit.rs`、`src/api/query_log.rs`、`src/api/stats.rs`、`src/app.rs`
- T-3：`webui/src/lib/chart.ts`、`webui/src/lib/api.ts`、`webui/src/lib/*.test.ts`、`webui/src/app/**`
- T-4：`src/service/mod.rs`（Linux 模板快照已补；无剩余写集）

## 五、验证记录（本轮）

```text
cargo fmt --all -- --check                       exit 0
cargo clippy --all-targets -- -D warnings        exit 0（零 warning）
cargo test --workspace                           437 passed / 0 failed / 12 ignored
cargo test --test e2e_dns_test                    2 passed / 0 failed
WSL: cargo check --bin smartdns                  exit 0（Linux 目标）
WSL: cargo clippy --all-targets -- -D warnings   exit 0（Linux 目标）
WSL: cargo test --workspace                      432 passed / 0 failed / 12 ignored
cd webui && npm test                             22 passed / 0 failed
cd webui && npm run build                        exit 0
python -c "yaml.safe_load(...)"                  8 个 workflow + composite action 全部通过
```

性能对照（WSL2，同机 C 版 `f378526` vs Rust 版，dnsperf `-l 8 -c 64 -T 8`，两轮）：

| 场景 | C 版 QPS | Rust 版 QPS | Rust 平均延迟 |
| :--- | ---: | ---: | ---: |
| static | 139,263 – 141,291 | 272,494 – 308,589 | 0.23 – 0.28 ms |
| hosts | 140,851 – 145,966 | 218,003 – 236,263 | 0.26 – 0.28 ms |

全部 0 丢包、100% NOERROR。完整方法与口径见
`docs/PARITY-AND-PERF-2026-12-02.md`。

Windows 的 `contrib/perf/run_perf_suite.py` 用 Python 客户端，单机上限约
2.3 万 QPS（本轮 21.8k–23.8k，成功率 100%），只适合回归，不能衡量服务端吞吐。

## 六、遗留与需要拍板

1. `bind-cert-key-pass` 仍只解析不解密（`docs/port-gap-analysis.md` §22.9），加密私钥需先手工解密。
2. OpenRC 已补服务定义和 init 脚本，Procd 已由 OpenWrt initd 脚本覆盖；两者
   本机只做了模板静态检查，实际启停仍需 OpenRC/OpenWrt 环境验证。
3. A-2 的剩余部分（查询日志惰性收集）会改变 WebUI「打开面板就能看到最近查询」的语义，属于产品决策，需确认后再动。
4. T-3 已确定用 Node 内置 `node:test`，不再引入 vitest；表单请求体和订阅统计已抽成
   `dashboard-forms.ts` 并覆盖，组件 DOM 渲染不增加前端依赖，仍靠手点。

## 七、后续进展（2026-12-04）

- T-5 已完成：新增 `tests/e2e_dns_test.rs`，启动真实 `smartdns run` 子进程和
  假 UDP 上游，覆盖缓存命中、`address` 拦截不访问上游、`max-query-limit`
  回 REFUSED。
- 该用例顺带暴露并修复：调度循环阻塞在 `recv_many` 时，上一批已完成的请求
  不会归还 `active_queries`，低上限下下一批请求会被误拒。现在收到新批次后
  先回收已完成任务，再计入本批请求。
- T-3 完成（本地可验证部分）：dashboard 的五条趋势 series 组装抽到
  `webui/src/lib/chart.ts`，由 `chart.test.ts` 覆盖历史映射、空历史兜底、
  stats 为空和输入不可变；`api.test.ts` 覆盖请求封装与查询参数；加上原有
  `format.test.ts` 和新增 `dashboard-forms.test.ts`（配置行增删改、订阅
  新增/编辑请求体、interval 归一化、订阅规则汇总），`npm test` 共 22 例
  通过。`web-ui.yml` 的 Node 升到 22，并在构建前跑 `npm test`。组件 DOM
  渲染仍由手点覆盖，不引入 jsdom/testing-library。
- T-4 完成（本地可验证部分）：`Installer` 新增 7 个跨平台用例，覆盖 Backup/Preserve/
  Keep/RemoveIfEmpty 和覆盖写截断；Windows 服务定义新增 1 个命令快照用例；
  systemd unit、三份 initd 脚本和 OpenRC 脚本新增 4 个跨平台静态快照用例，
  锁定 `/usr/sbin/smartdns`、`/var/run/smartdns.pid` 和各发行版入口。覆盖写
  旧文件较长时曾残留尾部，已用回归用例锁定并改为 `truncate(true)`。Linux
  专属模块已在 WSL 用 Rust 1.100.0 跑过 `cargo check`、`cargo clippy
  --all-targets` 和 `cargo test --workspace`，432 passed / 12 ignored。当前
  Windows 全量为 437 个非 e2e + 2 个 e2e 通过。
- D-6 完成：新增 `docs/CI.md`，记录各 workflow 的触发/职责、reusable build
  四段拓扑与权限、Rust/Node pin 升级流程，以及 macOS runner cancelled、
  release 缺资产、crates.io publish 失败和 WebUI 产物过期的排查方法。
  `AGENTS.md` 的 Release 段和 `docs/README.md` 索引已加指针。

## 八、复查记录（2026-12-04，PR #4）

七维结论：

| 维度 | 结论 |
| :--- | :--- |
| 文档一致性 | 发现并修复：`TEST-MATRIX.md`、本报告测试基线仍写 445/437；`AGENTS.md` 覆盖率命令仍写 `cargo tarpaulin`，与本机实际使用的 WSL `cargo llvm-cov` 不符。均已同步。 |
| 文档缺漏 | 新增进程内 API router 用例后，在 `TEST-MATRIX.md`、`AGENTS.md`、`CHANGELOG.md` 补了用途与覆盖率口径；未发现新的关键缺口。 |
| 架构优化点 | 直接测试需要构造 `App`，最初把 `App::new` 提到 `pub(crate)`，扩大了生产可见性；已改为 `#[cfg(test)] App::new_for_test` 包装，生产签名保持不变。 |
| 代码写法 | 新增测试只使用临时目录和 `Drop` 清理，无生产代码改动；未发现重复实现或隐藏 panic。 |
| 测试覆盖率 | 新增 `src/api/mod.rs` 进程内 router 用例后，WSL llvm-cov：Regions 69.20%、Functions 70.03%、Lines 71.08%（此前 62.59/60.74/63.62）。API 模块从大量 0% 提升到 59%–100%；随后补 `dns_client.rs` 的本地 UDP 成功、SERVFAIL 熔断、组内最快应答三例，`dns_client.rs` 行覆盖从 34.70% 升到 52.72%。剩余低点仍是 `app.rs` 43.57%、`server/mod.rs` 28.57%、`dns_mw_ns.rs` 25.53%、`resolver.rs` 37.54%。 |
| 测试严谨性 | 用例断言 HTTP 状态、JSON 条目内容、重复 address 返回 400、file provider 改名后仍列出、删除后列表为空，不是只断言 200。 |
| 工程规范 | `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、Windows 全量测试、WSL 全量测试和 markdownlint 均通过；未新增运行时依赖，只加 `tower` 的 `util` dev-feature。 |

本轮没有发现需要登记的新的高/中严重度问题；§五的验证数字是 2026-12-02
时点，最新数字以本节和 `docs/TEST-MATRIX.md` 为准。

## 九、复查记录（2026-12-04，PR #5）

PR #4 合并后 `main` CI（Test、Performance、WebUI Build）全部通过，release
已部署并完成 API/DNS/adblock live verify。部署观察到一个新的低严重度问题：
多个 HTTP 订阅同时到期时是串行下载，3 MB 的 `GOODBYEADS` 会把 977 条的
`AWAvenue` 规则生效时间拖后约 80 秒。PR #5 先改为并发拉取；PR #7 的 live
verify 又发现整批等待才 reload 仍会被最慢项拖住，已改为首个成功项立即
reload，见 §十一。

七维结论：

| 维度 | 结论 |
| :--- | :--- |
| 文档一致性 | `TEST-MATRIX.md`、本报告基线更新到 452 passed / 12 ignored + 3 e2e、覆盖率 70.02/70.82/71.94；`AGENTS.md` 的 domain-set 段补并发拉取说明。 |
| 文档缺漏 | 新增 DoH、dashboard、查询日志用例后，在 `TEST-MATRIX.md` 和 `CHANGELOG.md` 记录了覆盖范围；未发现新的关键缺口。 |
| 架构优化点 | 订阅刷新保持“启动只读缓存、监听器起来后后台刷新”的边界；并发只发生在到期批次内部，`next_due` 仍按每个 provider 独立计算。 |
| 代码写法 | `join_all` 只并发 `spawn_blocking` 的下载任务，结果汇总后统一 reload；未改变失败重试和 reload 失败 5 秒重试的语义。 |
| 测试覆盖率 | 新增 DoH JSON/wire/非法域名、dashboard 静态资源回退、查询日志过滤分页用例；`api/serve_dns.rs` 2.83% → 83.96%，`api/web_ui.rs` 10.34% → 93.10%，`api/query_log.rs` 54.29% → 94.29%，总量 69.20/70.03/71.08 → 70.02/70.82/71.94。 |
| 测试严谨性 | DoH 用例断言 JSON 的 `status`/问题段、wire 的 `Content-Type` 与非空 body、非法域名返回 500；dashboard 用例断言 HTML 回退和 `/dashboard/` 307；查询日志用例断言过滤后的 `total` 和分页结果。 |
| 工程规范 | `cargo fmt --check`、`cargo clippy --all-targets`、Windows `cargo test --workspace`、WSL llvm-cov 全绿；未新增生产依赖。 |

本轮仍未发现需要登记的高/中严重度问题。`docs/TEST-MATRIX.md` 已把
Regions ≥ 70% / Functions ≥ 70% / Lines ≥ 71% 写成 golden 交付门槛；当前
70.02/70.82/71.94 刚过线，后续新增代码必须自带用例。

## 十、复查记录（2026-12-04，PR #6）

补 DoH 用例时发现 `api/serve_dns.rs` 的 JSON 字段映射错误：

- `AD` 取的是 `message.authoritative()`（AA 位），应取 `authentic_data()`；
- `CD` 硬编码为 `true`，应反映请求/应答头的 `checking_disabled()`。

已修正并加断言：默认查询的 `AD`/`CD` 都应为 `false`。其余六个维度未发现
新的高/中严重度问题；`api/serve_dns.rs` 行覆盖保持 83.96% 以上。

## 十一、复查记录（2026-12-04，PR #7）

PR #5 部署后 live verify 发现：`AWAvenue` 缓存 13:21:22 已写好，但
`GOODBYEADS` 直到 13:22:47 超时失败后才触发 reload，已就绪的 977 条规则
实际晚生效约 85 秒。根因是 `join_all` 要等所有任务结束才进入 reload。

改为 `FuturesUnordered` 逐项处理：首个成功项立即 reload，后到的成功项在批末
补一次 reload；失败项仍按自身 `interval`（上限 300 秒）重试。这样慢订阅或
超时项只影响自己，不再拖住其它订阅的规则生效。失败重试和 reload 失败 5 秒
重试的语义不变。

其余六个维度未发现新的高/中严重度问题；本次改动不改变测试计数和覆盖率。

## 十二、复查记录（2026-12-04，PR #8）

PR #7 合并后 main 的 Windows Test 偶发失败：`GET /api/config/options` 返回
500，底层是 `std::fs::read_to_string` 的 os error 3（找不到路径）。

定位到测试夹具的临时目录命名：`smartdns-api-test-{pid}-{nanos}`。并行用例在
Windows 的 100ns 时钟粒度下可能拿到同一个 nanos，两个 `TestApi` 共用目录；
先结束的用例 `Drop` 删除目录后，另一个用例读配置就失败。加进程内原子序号后
目录名唯一，本地连续跑 10 次 API 用例全过，PR CI 全绿，main CI（Test、
Performance、WebUI Build）也全绿。

本次只改测试代码，不影响 release 二进制行为；部署仍使用 `988ef4c` 构建。
其余六个维度未发现新的高/中严重度问题。

## 十三、复查记录（2026-12-04，PR #10）

复查覆盖率时发现 Regions 已降到 69.96%，低于 golden 门槛的 70%。缺口集中在
两个模块：

- `api/config.rs` 71.69%：只测了 GET，PUT options 的校验失败分支和
  `/config/lines` 的增删改都没覆盖；
- `api/nameserver.rs` 61.73%：协议标签、平均耗时和运行期统计聚合未覆盖。

新增 5 个用例（2 个配置 API、3 个上游辅助函数），覆盖合法更新、别名规范化、
非法数值、空值、未知键、注释分隔符、增删改和四类错误请求。复查后
`api/config.rs` 行覆盖 95.36%，`api/nameserver.rs` 83.48%，总量
Regions 70.85% / Functions 71.31% / Lines 72.81%，回到门槛以上。

未发现新的高/中严重度问题；测试只改 `src/api` 的 `#[cfg(test)]` 代码，
不改变 release 行为。

## 十四、交付与验收（PR #7/#8/#10 轮次，2026-12-04）

PR #7（早刷新）、#8（测试临时目录撞名）、#10（配置编辑与上游标签覆盖）已合并，
代码基线为 `c74d4fb`（PR #11 仅文档收尾）。release 从该提交重新构建并部署到
`C:\CommonTools\smartdns-x86_64-pc-windows-msvc`，部署前备份
`smartdns.exe.bak-20261204-before-c74d4fb`，当前进程 PID 115080。

live verify 结果：

- `/api/version` 返回 `0.13.9`，`version` marker 为 `Commit: c74d4fb+local`。
- `/api/system/status`、`/api/stats`、`/api/config/options`、`/api/nameservers`
  均 200；`/api/domain-sets` 返回 2 个订阅（AWAvenue 977 条、GOODBYEADS
  121898 条）。
- DoH JSON 查询 `example.com` 返回 `AD=false`、`CD=false`，与 PR #6 的头部
  映射修复一致。
- `doubleclick.net` 与 AWAvenue 独有域名 `8le8le.com` 都返回 `0.0.0.0` / `::`。
- 14:39 启动轮次：AWAvenue 14:39:15.656 刷新完成即 reload，14:39:16.427
  完成；GOODBYEADS 14:39:20.877 完成后再补一次 reload。慢订阅不再拖住
  已就绪的规则。

知识收尾：`AGENTS.md`、`CHANGELOG.md`、`docs/TEST-MATRIX.md` 与本报告已同步
当前提交、测试数、覆盖率和部署状态。工作区只删除了 `webui/out/_next/` 下一个
空目录（Next 构建残留），无未跟踪文件。

仍为 pending / out-of-scope：`bind-cert-key-pass` 未解密私钥、查询日志惰性
收集需产品确认、Windows 服务未注册为开机自启、OpenRC 未在真实系统启停、
WebUI 组件 DOM 渲染未自动化。这些是已知边界，不是本轮新发现的高/中问题。

## 十五、交付后复查：统计归一化（2026-12-04）

第十四节记录的是 `c8a8790` 轮次。最终 live verify 时又发现一个展示层问题：
`/api/adblock/stats` 的排行把 `8le8le.com` 与 DoH 查询产生的
`8le8le.com.` 当成两个域名；客户端又按 `IP:端口` 拆分，同一客户端换一个
源端口就多一条记录。`/api/stats/top-domains` 与 `/api/stats/clients` 有同样
的键。

修复只动统计聚合，不改 DNS 应答：

- 新增 `domain_key()` 去掉域名末尾根点（根域 `.` 保持为 `.`）。
- 新增 `client_key()` 把 `IP:端口` 解析成 IP；IPv6 的 `[addr]:port` 同样
  归并，IPv4 映射的 IPv6（`::ffff:127.0.0.1`）进一步归并到 IPv4，非
  SocketAddr 文本原样保留。
- `/api/adblock/stats`、`/api/stats/top-domains`、`/api/stats/clients` 全部
  改用上述键。
- 新增 3 个单元测试（根点、IPv4/IPv6 客户端、聚合去重），e2e 的
  top-domains 断言改为无末尾点。

顺带定性了之前怀疑的“DoH 与 UDP 拦截应答不一致”：用原始 UDP 报文查
`8le8le.com`，smartdns 返回 `rcode=3`（NXDOMAIN）、`ancount=0`，与 DoH
一致；`nslookup` 显示的 `0.0.0.0` 是它自身按端口探测时的旁路结果，不是
smartdns 的应答。`doubleclick.net` 不在两份订阅的精确规则里，UDP 看到的
`0.0.0.0` 来自上游 AdGuard Home，也不是本地 domain-set 命中。

PR #12 所有 checks 通过，squash merge 为 `8a87344`。非 e2e 用例从 469 增至
472（460 passed / 12 ignored），3 个 e2e 全通过。PR #13 只同步本报告与
`TEST-MATRIX.md`，不改二进制。

部署后 live verify 又发现同一台机器会以 `127.0.0.1` 和 `::ffff:127.0.0.1`
两条出现在客户端排行里。PR #14 在 `client_key()` 里调用 `to_canonical()`，
把 IPv4 映射的 IPv6 归并到 IPv4，并补了 `[::ffff:127.0.0.1]:port` 的断言；
所有 checks 通过，squash merge 为 `266c796`。

最终 release 从 `266c796` 构建（4m38s），部署到
`C:\CommonTools\smartdns-x86_64-pc-windows-msvc`，部署前备份
`smartdns.exe.bak-20261204-before-266c796`，当前进程 PID 104972，version
marker 为 `Commit: 266c796+local`，二进制 SHA256
`C89066C7C21D4C651D592F3DAE0A71D2C727B5DF7DC2EA1A74020E139D101D51`。

复验结果：

- `/api/version` 返回 `0.13.9`，`/api/system/status` 正常，`/api/domain-sets`
  仍有 2 个订阅。
- DoH 与原始 UDP 查询 `8le8le.com` 都返回 NXDOMAIN，`ancount=0`。
- 连续 3 次被拦截查询后，`/api/adblock/stats` 只返回一个域名
  `8le8le.com`（count 3）和一个客户端 `127.0.0.1`（count 3），确认根点与
  IPv4 映射地址都已归并。
