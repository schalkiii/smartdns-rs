# 测试矩阵（2026-12-04）

本文件只记录当前基线，不再保留逐目录的历史计数。旧的 2026-10-26 数字
（370 个单测等）已经过期，不能用于判断现在的覆盖率。

## 基线

| 项 | 当前值 |
| :--- | :--- |
| 分支 | `main` @ `988ef4c`；当前 PR #10 分支 `test/api-config-coverage` |
| 全量命令 | `cargo test --workspace` |
| 结果 | 469 个非 e2e 用例：457 passed / 12 ignored；另 3 个 e2e 全通过（2026-12-04） |
| Linux 交叉验证 | WSL Ubuntu + Rust 1.100.0：`cargo llvm-cov --workspace` 全量通过（含新增 API 用例） |
| 覆盖率 | WSL `cargo llvm-cov --workspace`：Regions 70.85% / Functions 71.31% / Lines 72.81%（2026-12-04） |
| WebUI 单测 | 22 例通过（`npm test`，node:test；`format.ts`、`chart.ts`、`api.ts`、`dashboard-forms.ts`） |
| 门禁 | `cargo fmt --check`、`cargo clippy --all-targets`、markdownlint |

## 分层

| 层 | 位置 | 说明 |
| :--- | :--- | :--- |
| 单元测试 | 各文件末尾 `#[cfg(test)]` | 覆盖解析、规则、缓存、统计等纯逻辑 |
| 集成测试 | `tests/` | 跨模块组合；样例在 `tests/test_data/` |
| 端到端 | `tests/e2e_dns_test.rs` | 真实 `smartdns run` 子进程 + 假 UDP 上游 |
| 联网用例 | 各 resolver/nameserver 测试 | 默认 `#[ignore]`，需要外网时手动跑 |

## 当前重点

- e2e 覆盖缓存命中、`address` 拦截不访问上游、`max-query-limit` 返回
  REFUSED；同时回归空闲期 `active_queries` 归还。真实进程另起 `bind-http`
  监听器，验证主要 WebUI API 路由、查询日志和统计联动。
- `src/api/mod.rs` 的进程内 router 用例直接覆盖 GET 列表接口、缓存刷新、
  address 新增/重复/删除、domain-set 新增/改名/删除与热加载；另覆盖 DoH 的
  JSON/wire 请求与非法域名、dashboard 静态资源回退、查询日志过滤与分页。
  它弥补了 e2e 子进程不计入 llvm-cov 的缺口。
- 调度、限流、缓存、domain-set 改动后至少跑
  `cargo test --test e2e_dns_test`，再跑全量。

## 已知缺口

- T-3：WebUI 已用 Node 内置 node:test 覆盖 `format.ts`、`chart.ts`、`api.ts`、
  `dashboard-forms.ts`；组件交互产生的请求体与统计逻辑已覆盖，未引入 DOM
  测试依赖；`npm test` 已进 WebUI CI。
- T-4：`Installer` 的安装/卸载策略已有 7 个跨平台用例，Windows 服务定义命令
  有 1 个用例；systemd unit、三份 initd 脚本和 OpenRC 脚本已有 4 个跨平台
  静态快照用例。Linux 专属模块已在 WSL 做过 check/clippy/test 验证。
- A-2：查询日志仍常开；惰性收集涉及产品语义，未动。
- Linux 门控代码（nftset/ipset）在 Windows 上编译不到，需 Linux CI 或
  临时去门控验证。

## 覆盖率缺口（2026-12-04）

总量：WSL `cargo llvm-cov --workspace --show-missing-lines`，Regions 70.85% /
Functions 71.31% / Lines 72.81%（21258 行中 5781 行未覆盖）。

| 模块 | 行覆盖 | 未覆盖行 | 主要缺口 / 下一步 |
| :--- | ---: | ---: | :--- |
| `dns_client.rs` | 52.72% | 383 | 本地 UDP 用例已覆盖成功应答、SERVFAIL 熔断、组内最快应答；`DnsClient::lookup` 的多组路由、TCP/DoT 失败回退和超时分支仍未覆盖 |
| `app.rs` | 43.17% | 491 | 直接 router 用例已覆盖 reload/调度入口；`serve` 主循环、后台任务回收、缓存预热分支仍未覆盖 |
| `server/mod.rs` | 32.26% | 147 | 监听器启动/关闭、协议组合和错误分支未覆盖；UDP/TCP 数据面已在 `server/{udp,tcp}.rs` 与 e2e 覆盖 |
| `dns_mw_ns.rs` | 25.53% | 350 | 策略选择主路径仍依赖联网 `#[ignore]`；缺 `FastestResponse`/`FirstPing`/`most_frequent_ip` 的端到端中间件用例 |
| `resolver.rs` | 37.54% | 188 | 系统解析器探测、失败回退和并发合并分支未覆盖 |
| `api/nameserver.rs` | 83.48% | 19 | 已覆盖全部协议标签、平均耗时和空统计；只剩运行期上游统计聚合（需要真实 `DnsClient`）未覆盖 |

已完成：`api/serve_dns.rs` 行覆盖从 2.83% 升到 83.96%，`api/web_ui.rs`
10.34% → 93.10%，`api/query_log.rs` 54.29% → 94.29%，`api/config.rs`
71.69% → 95.36%，`api/nameserver.rs` 61.73% → 83.48%。

## Golden 交付门槛（2026-12-04 起）

本项目把以下条件作为可交付基线，任一不满足不得标记 golden：

- `cargo fmt --check`、`cargo clippy --all-targets` 零警告。
- Windows `cargo test --workspace` 全绿；WSL `cargo llvm-cov --workspace`
  全绿（同时作为 Linux 交叉验证）。
- 覆盖率不低于 Regions 70% / Functions 70% / Lines 71%；当前为
  70.85% / 71.31% / 72.81%，新增代码必须自带用例，不能把余量吃回去。
- `tests/e2e_dns_test.rs` 3 例全过，覆盖缓存命中、address 拦截和
  `max-query-limit`。
- 审计无高/中严重度问题；低覆盖模块被改动时必须补对应用例，不能整体拉低。
- release 部署后完成 live verify：`/api/version`、`/api/system/status`、
  `/api/domain-sets`、普通 DNS 查询和 adblock 拦截均符合预期。

完整问题清单与验收方式见 `docs/AUDIT-REPORT-2026-12-02.md`。
