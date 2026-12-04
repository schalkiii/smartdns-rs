# 测试矩阵（2026-12-04）

本文件只记录当前基线，不再保留逐目录的历史计数。旧的 2026-10-26 数字
（370 个单测等）已经过期，不能用于判断现在的覆盖率。

## 基线

| 项 | 当前值 |
| :--- | :--- |
| 分支 | `main`（`cc01dc5` 起） |
| 全量命令 | `cargo test --workspace` |
| 结果 | 457 个非 e2e 用例：445 passed / 12 ignored；另 3 个 e2e 全通过（2026-12-04） |
| Linux 交叉验证 | WSL Ubuntu + Rust 1.100.0：`cargo check --bin smartdns`、`cargo clippy --all-targets -- -D warnings`、`cargo test --workspace` 全通过；432 passed / 12 ignored + 2 e2e（平台专属用例数量不同） |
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

完整问题清单与验收方式见 `docs/AUDIT-REPORT-2026-12-02.md`。
