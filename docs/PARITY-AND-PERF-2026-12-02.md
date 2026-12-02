# 移植忠实度与性能对照（2026-12-02）

本文记录两件事：

1. C 版配置指令在 Rust 版里的覆盖情况（机械核对，不靠印象）；
2. 同一台机器上 C 版与 Rust 版的 DNS 吞吐/延迟对照（dnsperf）。

## 一、配置指令覆盖

- 从 C 源码 `src/dns_conf/dns_conf.c` 提取 `CONF_*(...)` 指令名，共 **114 个**。
- Rust 解析器逐个比对后，C 有而 Rust 没有的只有 5 个：
  `ddns-domain`、`no-daemon`、`no-pidfile`、`plugin`、`restart-on-crash`。
- 这 5 个都在 `docs/port-gap-analysis.md` §15 标为不适用（Rust 版用服务管理、
  日志轮转和内置能力替代，没有对应语义）。
- `group-end` 曾被视为缺口，实为误报：Rust 用 `config_name("group-end")`
  注册，正则没覆盖到。

结论：**114 条指令全部有交代，0 个意外缺口。**

## 二、性能对照

### 环境

| 项 | 值 |
| :--- | :--- |
| 机器 | 同一台 PC 的 WSL2 Ubuntu，14 vCPU / 8 GB |
| C 版 | `D:\workspace\_refs\smartdns`，HEAD `f378526`，`make` 默认 `-O2` |
| Rust 版 | 本仓库 `v0.13.9`，`cargo build --release`（opt-level 3 + LTO） |
| 压测工具 | dnsperf 2.15.0 |
| 参数 | `-l 8 -c 64 -T 8`，UDP，两轮取范围 |

### 场景

| 场景 | 配置 | 查询名 |
| :--- | :--- | :--- |
| static | `cache-size 0` + `address /perf.test/1.2.3.4` | `perf.test A` |
| hosts | `cache-size 0` + 12000 条 hosts 记录 | `host-11999.perf A` |

两个场景都不走上游，测的是「收包 → 中间件 → 应答」的本机热路径。

### 结果

| 场景 | C 版 QPS | Rust 版 QPS | 倍数 | C 平均延迟 | Rust 平均延迟 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| static | 139,263 – 141,291 | 272,494 – 308,589 | 1.9 – 2.2x | 0.68 – 0.69 ms | 0.23 – 0.28 ms |
| hosts | 140,851 – 145,966 | 218,003 – 236,263 | 1.5 – 1.7x | 0.66 – 0.68 ms | 0.26 – 0.28 ms |

两轮共 4 组对照，全部 **0 丢包、100% NOERROR**。

### 这轮做了什么

1. **UDP 收包从单通道改为多循环直发**（`src/server/udp.rs`）。
   旧实现所有报文都经过一个 `UdpStream` 任务的 mpsc 通道收/发，单点串行，
   实测卡在约 5.4 万 QPS。现在按 CPU 数（上限 8）开多个接收循环，每个请求
   处理完直接在同一个 socket 上 `send_to`。
2. **`[profile.release]` 的 `opt-level` 从 `"z"` 改为 `3`**。
   同一份代码实测再高约 8%；代价是 Linux 二进制 11.4 MB → 15.5 MB。
3. **审计中间件快路径**（`src/dns_mw_audit.rs`）。
   没有文件/syslog/console 审计消费者时，不再构造完整 `DnsAuditRecord`，
   直接填 WebUI 查询日志条目，省掉 client/query/source 三次克隆。

### 怎么复现

```bash
# WSL 内，两个仓库都已编译好
cargo build --release --offline              # Rust
make -C /path/to/smartdns                    # C

printf 'perf.test A\n' > /tmp/q.txt
dnsperf -s 127.0.0.1 -p 15360 -d /tmp/q.txt -l 8 -c 64 -T 8
```

服务端配置见 `contrib/perf/` 与 `/tmp/bench/*.conf`（`bind 127.0.0.1:15360`）。

### 口径说明

- 这是**本机合成负载**，不含上游递归、TLS、真实网络抖动；数字用于同机对照，
  不等于公网解析能力。
- Windows 上的 `contrib/perf/run_perf_suite.py` 用的是 Python 客户端，
  单机上限约 2.3 万 QPS，已压不出服务端差异，只适合做回归（成功率、延迟分布），
  吞吐结论以 dnsperf 为准。
- C 版的 dnsmasq 场景没法对照：套件配置用了 Rust 专有的 `domain perf.lan`，
  C 不认，会退化成转发查询。
- `dnsperf` 的 `-Q 0` 会导致不发包，脚本里不要加。
