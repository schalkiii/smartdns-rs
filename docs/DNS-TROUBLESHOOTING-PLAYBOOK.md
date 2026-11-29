# DNS 解析故障排查方法学

> 来源：2026-11-28 本机 smartdns + 路由器 MosDNS 实测复盘。
> 场景：国外域名 AAAA/A 查询频繁 5 秒超时，面板「上游耗时」显示 1286 ms。
> 结论：根因是 **链路间歇丢包 × UDP 无重传**，不是 DNS 配置错误。

---

## 0. 一句话结论（TL;DR）

DNS「慢/超时」极少是 DNS 软件本身的问题。绝大多数情况是：

链路间歇丢包 → UDP 无重传 → 应用层等满超时（5s/3s）→ 表现为"DNS 挂了"

TCP/DoH 之所以看起来稳，是因为内核有重传机制，几百毫秒自动补上。

---

## 1. 五条核心原则

### 1.1 配置不是激活（configuration is not activation）

`uci` 显示开启 ≠ 生效，`config` 写了 ≠ 在用。必须看**运行态证据**：

- 进程是否存在、端口是否监听

- 生成的配置文件（如 `/var/etc/mosdns.json`）是否含预期上游

- `netstat` 是否真有到上游的 ESTABLISHED 连接

- conntrack 是否有对应标记

本次实例：`turboacc.fastpath='flow_offloading'` 显示开启，但
`iptables-save | grep -c FLOWOFFLOAD` 为 0、nft 规则为空、
conntrack 无 OFFLOAD 标记 → **offload 根本没生效**。

### 1.2 分层定位，不要一上来改配置

按 OSI 自下而上排除，每层都有独立判据：

| 层 | 判据 | 本次实测 |
| --- | --- | --- |
| 链路/物理 | `rx_dropped`/`tx_errors` 是否增长 | eth0 rx_dropped 60s +16 |
| 网络 | ping 多目标丢包率 | 内网 0%、国内 0~33%、8.8.8.8 50% |
| 传输 | 同目标 UDP vs TCP 差异 | UDP 5s 超时、TCP 0.2s 成功 |
| 应用(DNS) | 各上游协议成功率 | UDP 2/4、TCP 4/4、DoH 4/4 |

**关键判据**：`tx_errors = 0` 说明路由器已把包发出，丢包在光猫/线路/运营商侧，
不是路由器网卡或驱动问题。

### 1.3 协议对比是最快的问题定位器

同一目标、同一时刻，分别用 UDP 53 / TCP 53 / DoH 443 查询：

- 三者都失败 → 上游服务端故障或路由不可达

- 仅 UDP 失败 → **链路丢包 + UDP 无重传**（最常见）

- 仅 TCP 失败 → 端口被封或中间设备阻断

- 全部成功但都慢 → 上游本身响应慢，或带宽拥塞

### 1.4 分离变量（本次犯过的错）

我曾在同一轮同时做了「删除坏上游」和「重启服务」两个动作，
导致"错误归零"无法归因。正确做法：

- 一次只改一个变量

- 改完立即验证

- 记录改动前后的对照数据

若无法分离，必须如实标注「无法归因」，不能把功劳归给任一变量。

### 1.5 相关性 ≠ 因果

本次猜测 qB 4 万做种导致丢包。实测分组：

| 分组 | 轮数 | UDP 成功率 | 平均丢包 |
| --- | --- | --- | --- |
| 上行 < 2 MB/s | 3 | 1/3 | 11% |
| 上行 ≥ 2 MB/s | 5 | 2/5 | ~0% |

**上行高时丢包并未更严重** → 相关性不成立，qB 是加剧因素而非根因。
诚实报告这一点，比编造因果链更有价值。

---

## 2. 六步排查流程

### Step 1 界定故障面（先量化，别猜）

- 哪些域名受影响？（国内 / 国外 / 特定后缀）

- 失败率多少？耗时分布？

- 前台查询受影响，还是仅后台预取？

本次关键区分：`[bg]` 标记的后台 AAAA 预取超时 **不影响**用户查询
（前台已 3 ms 返回）。若不做这个区分会误判为"全都坏了"。

### Step 2 只读侦察（不写任何配置）

```bash
# 备份 UCI 到持久存储（/tmp 是 tmpfs，重启即失）
uci export > /root/uci-backup-$(date +%s).txt
cp /etc/config/mosdns /root/mosdns.config.bak-$(date +%s)

# 现役配置（UCI 与生成的 json 都要看，二者可能不一致）
uci show mosdns
cat /var/etc/mosdns.json

# 运行态
ps | grep -E '[m]osdns|[s]martdns'
netstat -tlnp | grep -E ':53 |:5335'
netstat -an | grep -E ':53 |:443 ' | grep -v LISTEN   # 真实出站连接

# 日志
tail -50 /var/log/mosdns.log
```text

### Step 3 协议对比矩阵

对同一批**不存在缓存**的真实域名，依次测三种协议：

```bash
# UDP 53
/usr/bin/time -f "T=%e" timeout 6 nslookup <domain> 223.5.5.5

# TCP 53（需 2 字节长度前缀，构造二进制报文后用 nc）
echo <base64-tcp-dns-query> | base64 -d > /tmp/tq.bin
timeout 6 nc 223.5.5.5 53 < /tmp/tq.bin > /tmp/tr.bin
wc -c < /tmp/tr.bin    # >12 字节说明有应答

# DoH 443
echo <base64-dns-query> | base64 -d > /tmp/dq.bin
curl -sS -m 6 -o /tmp/dr.bin -w '%{http_code}' \
  -H 'content-type: application/dns-message' \
  --data-binary @/tmp/dq.bin https://dns.alidns.com/dns-query
```text

**采样纪律**：每次间隔 ≥1 秒。连续快速查询会触发上游限速，
产生假阴性（我因此一度误判所有 bootstrap DNS 都不可用）。

### Step 4 分层对照（建立基线）

必须有对照，否则无法定位：

| 对照项 | 目的 | 本次结果 |
| --- | --- | --- |
| ping 本机 LAN IP | 排除内网问题 | 0% 丢包 |
| ping 国内 DNS | 国内段质量 | 0~33% 波动 |
| ping 8.8.8.8 | 国际出口 | 50%（属常态，不算故障） |
| `tx_errors` | 是否本机发出 | 0（已发出） |
| `rx_dropped` 增量 | 入站是否持续丢 | 60s +16 |
| flow offloading 四层核查 | 是否绕过 netfilter | 未生效 |

### Step 5 逐条排除假设（不凭记忆）

每一条"已知结论"都要在**当前环境**复验。本次剔除了三条历史结论：

- 「doh.360.cn 直连死」→ 实测 HTTP 200 / 0.14 s（网络已变）

- 「bootstrap DNS 不可用」→ 实测是采样过密触发限速

- 「tcp://119.29.29.29 可用」→ 实测 0/2，腾讯 53 不开放 TCP

### Step 6 最小改动 + 立即验证 + 回滚预案

改动模板：

```text
1) 备份到持久存储（/root/，不是 /tmp）
2) 只改一个变量，逐条打印改动确认
3) commit + restart
4) 立即健康检查：进程 / 端口 / 真实查询
5) 失败 → 立即用备份还原 + restart
6) 记录改动前后对照数据
```text

---

## 3. DNS 慢的分层决策树

```text
DNS 查询超时/slow
├─ 是否仅 [bg] 后台预取超时？
│   └─ 是 → 不影响用户，可忽略或加 force-aaaa-soa
├─ 三种协议是否都失败？
│   ├─ 是 → 上游故障 / 路由不可达 / 端口被封锁
│   └─ 否 → 继续
├─ 仅 UDP 失败、TCP/DoH 成功？
│   └─ 是 → 链路丢包 + UDP 无重传（本案例）
│       ├─ 缓解：上游改 TCP 或 DoH（有重传）
│       ├─ 若上游是域名形式 → 需可靠 bootstrap
│       └─ 排查丢包源：tx_errors / rx_dropped / 上行占用
├─ DoH 成功但慢（>1s）？
│   └─ → 上游响应慢 / 带宽拥塞 / bootstrap 解析慢
└─ 全部成功且快，但客户端仍报错？
    └─ → 不是 DNS，查 egress / 代理 / 应用层
```text

---

## 4. 上游协议选型参考（实测数据）

同环境、同域名、同一时刻：

| 协议 | 成功率 | 耗时 | 特点 |
| --- | --- | --- | --- |
| UDP 53 | 2/4 | 0.01 s ~ 5 s 超时 | 最快但无重传，丢包即失败 |
| TCP 53 | 4/4 | ~0.2 s | 有重传，稍慢 |
| DoH 443 | 4/4 | 0.20~0.21 s 恒定 | 有重传 + TLS，最稳 |

**推荐组合（三层抗丢包）**：

```text
UDP 快速路径（命中缓存时 0.01s）
  + TCP 同 IP 兜底（UDP 丢包时接管）
  + DoH 最终保障（最稳）
```text

MosDNS 侧：`concurrent` 数应与上游数量一致，确保全部并发竞争。

---

## 5. 工具陷阱清单（本次踩过的）

| 陷阱 | 表现 | 规避 |
| --- | --- | --- |
| BusyBox `nslookup` | `-type=AAAA` 逐字符报错 | 用 `nslookup <name> <server>` |
| BusyBox `date +%s%N` | 只返回秒，纳秒为 0 | 用 `/usr/bin/time -f %e` 计时 |
| OpenWrt 无 python3 | `python3: not found` | 用 shell + `nc`/`curl` 构造查询 |
| PowerShell 5.1 | 不支持 `? :` 三元运算符 | 用 `if/else` 赋值 |
| `nc` 读 DNS TCP | 需 2 字节长度前缀 | `struct.pack('!H', len(q)) + q` |
| 采样过密 | 上游限速 → 假阴性 | 每次间隔 ≥1 s |
| `/tmp` 是 tmpfs | 重启丢失 | 备份写到 `/root/` 或数据分区 |
| 日志历史累计值 | 误当当前速率 | 按时间戳过滤后统计 |

---

## 6. 本项目当前配置（作为基线参考）

路由器 MosDNS：

```text
local_dns  = 223.5.5.5, tcp://223.5.5.5, https://dns.alidns.com/dns-query
remote_dns = https://dns.alidns.com/dns-query
bootstrap  = 119.29.29.29
concurrent = 3
```text

本机 smartdns：

```text
server 192.168.10.1:5335 -b                      # 内网 MosDNS，兼作 bootstrap
server 223.5.5.5                                 # UDP 快速
server-tcp 223.5.5.5                             # TCP 兜底
server-https https://dns.alidns.com/dns-query    # DoH 最终保障
```text

设计要点：

- **内网链路无丢包**，用它做 bootstrap 最可靠（公网 UDP 不可信）

- smartdns **没有跳过证书验证的选项**，DoH 必须用域名 + bootstrap

- MosDNS 的 init 脚本对 `local_dns` 原样透传（仅特殊处理 `h3://`）

---

## 7. 验证基线（回归时对照）

| 检查项 | 期望值 |
| --- | --- |
| 国内域名 A 查询 | 10/10 成功，2~20 ms |
| 前台 AAAA 查询 | 100% 成功，<300 ms |
| 上游错误日志 | 重启后 0 条 |
| 到上游的 ESTABLISHED 连接 | TCP 53 或 443 至少各 1 条 |
| `tx_errors` | 0（若非 0 查网卡/驱动） |
