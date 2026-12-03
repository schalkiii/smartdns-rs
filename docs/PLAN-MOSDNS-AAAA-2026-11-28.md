# MosDNS AAAA 超时优化计划（待审阅，未执行）

> **历史归档（2026-12-04 标注）**：本计划未执行，现役配置已移除
> `force-aaaa-soa`，上游也已改为 MosDNS + UDP/TCP/DoH 组合；不要按本文
> 去改路由器。当前配置与验证基线见
> `docs/DNS-TROUBLESHOOTING-PLAYBOOK.md`。
> 日期：2026-11-28
> 状态：**计划阶段** — 路由器配置未做任何改动。
> 依据：`openwrt-router-ops` 技能方法论 + 本机 smartdns 运行日志实测。
> 执行前提：需路由器 SSH 凭据（root，密码=WebUI 登录密码）；或由你按下列命令自行执行。

---

## 一、问题证据（已实测，非推测）

| 指标 | 数值 | 来源 |
| --- | --- | --- |
| 今日超时总数 | 542 次 | `smartdns.log` 2026-11-28 |
| 其中 AAAA 超时 | 428 次（79%） | 同上 |
| A 超时 | 115 次 | 同上 |
| 单次超时耗时 | 3.0~7.6 秒 | 同上 |
| 缓存未命中累计平均 | 1286 ms（641 次，824.6 秒） | `/api/stats` |
| 缓存命中平均 | 0.078 ms | `/api/stats` |

**结论**：少数 AAAA 超时把累计平均钉在高位。AAAA 超时的直接原因是上游对部分域名
AAAA 查询无响应——这些域名多为国外/小众域名（`ye.c.lencr.org`、`m247-fi-01.live`、
`dnetsolutions.ru`、`lorluma.ir` 等）。当前上游链路：
`smartdns → MosDNS(192.168.10.1:5335) → CN/国外分流`。

---

## 二、第一步：只读侦察（必须，不可跳过）

技能核心原则：**configuration is not activation**。必须先拉取现役配置，不能凭记忆下结论。

```bash
# 1) 备份 UCI 到持久存储（/tmp 是 tmpfs，重启即失）
ssh root@192.168.10.1 \
  'uci export > /root/uci-backup-$(date +%s).txt && uci show mosdns'

# 2) 现役生成的 MosDNS 配置（不是 UCI，是真正生效的文件）
ssh root@192.168.10.1 \
  'cat /var/etc/mosdns.json 2>/dev/null; ls -la /etc/mosdns/rule/'

# 3) 确认 DNS 链路与端口无冲突
ssh root@192.168.10.1 \
  'netstat -tlnp | grep -E ":53 |:5335"; ps | grep -i mosdns'

# 4) MosDNS 日志中的上游错误
ssh root@192.168.10.1 \
  'grep -c "upstream error" /var/log/mosdns.log; tail -30 /var/log/mosdns.log'

# 5) 国外 DNS 出口可达性（技能强调：先测出口再改配置）
ssh root@192.168.10.1 \
  'curl -m 5 -o /dev/null -w "%{http_code}\n" https://dns.google/dns-query'
```text

本机侧交叉验证（确认 smartdns 看到的 MosDNS 行为）：

```bash
# 直接问 MosDNS 一个超时的 AAAA，测量耗时
nslookup -type=AAAA ye.c.lencr.org 192.168.10.1
```text

---

## 三、候选方案（按推荐度排序，侦察后二选一）

### 方案 A（推荐）：在 MosDNS 层面对 AAAA 返回 NODATA，不向上游查询

**适用**：本机确实不需要 IPv6（当前 `dualstack-ip-selection no`、`force-aaaa-soa` 已移除，
本机对 AAAA 无强需求），且国外 DNS 出口不通（预计是现状，需步骤二第 5 条确认）。

**做法**：在 MosDNS 配置里为 AAAA 查询加一条早返回规则（exact/响应类型匹配），
对 `AAAA` 直接返回空应答（NOERROR/NODATA），跳过 `forward_remote`。
具体 UCI 键名取决于固件 MosDNS 版本——**必须以 `/var/etc/mosdns.json` 的实际结构为准**，
不能照抄通用教程。

**收益**：AAAA 超时归零，缓存未命中累计平均从 1286ms 逐步回落到正常水平（但注意累计平均
只升不降，已积累的高值需重启 smartdns 清零才见效——本机重启不需要提权）。
**代价**：本机 IPv6 域名解析返回空；若有服务依赖 IPv6 需先确认。
**风险**：低（纯 DNS 层，不改网络/代理）。

### 方案 B：把国外 AAAA 上游切到可达的 CN DoH，接受污染结果

**适用**：需要保留 AAAA 解析，且确认国外 DNS 出口被墙。

**做法**：修改 MosDNS 的 `remote_dns`（服务国外域名），从国外 DoT/DoH 切到
`dns.alidns.com` / `doh.pub` 等国内 DoH。技能明确记录：CN-only 网络下国外
DoT 每次 ~5s 且失败，CN DoH 可达但结果可能被污染——这是明确的 trade-off。

**收益**：AAAA 不再超时，但结果可能污染。
**代价**：国外域名解析准确性下降。
**风险**：中（改变分流语义，需验证 CN 域名仍走 `forward_local`）。

### 不推荐：在本机 smartdns 侧加 per-AAAA 超时

已枚举配置解析器：无 per-AAAA 超时键（仅 `ipset-timeout`/`nftset-timeout`）。
代码层加按查询类型的超时需改 `dns_client.rs` 查询链路，风险大于收益。

---

## 四、执行流程（批准后）

1. **备份**：`uci export > /root/uci-backup-$(date +%s).txt`，并把即将编辑的
   `/etc/config/mosdns` 复制一份到 `/root/`（持久化，不是 /tmp）。

2. **改动**：按侦察结果选 A 或 B，只改 UCI 对应项，不碰其他服务。

3. **生效**：`/etc/init.d/mosdns restart`，确认进程存活、5335 监听。

4. **验证**（技能要求 real event，不只看配置文件）：

   - 本机 `nslookup -type=AAAA ye.c.lencr.org 192.168.10.1` — 应快速返回 NODATA 或 CN 结果

   - 本机 `nslookup -type=A www.baidu.com 192.168.10.1` — CN 域名不受影响

   - 观察 smartdns 日志 10 分钟，AAAA 超时次数应显著下降

   - 重启本机 smartdns 清零累计统计，验证 `cache_miss_avg` 回落到正常值

5. **回滚**：`uci restore` 从备份恢复，或用保存的 `/etc/config/mosdns` 覆盖后 restart。

---

## 五、只读侦察与实测结果（2026-11-28 09:20，未改任何配置）

### 现役配置（从路由器实拉）

- `mosdns v5.3.4`，`enabled=1`、`redirect=1`、`prefer_ipv4=1`

- `bootstrap_dns=119.29.29.29`

- `local_dns`: 119.29.29.29 / 223.5.5.5 / 114.114.114.114 /
  quic://dns.alidns.com / h3://dns.alidns.com

- `remote_dns`: `https://dns.alidns.com/dns-query` +
  `https://doh.360.cn/dns-query`

- `forward_remote_upstream` 已含 `prefer_ipv4`；fallback
  primary=query_is_non_local_ip，threshold=500ms

- 系统 `/etc/resolv.conf` → 127.0.0.1（dnsmasq → mosdns 自引用链路）

### A 组：替代 DoH 上游实测（RFC8484 POST 查 united.lorluma.ir，各 3 次）

| 上游 | 结果 | 耗时 | 判定 |
| --- | --- | --- | --- |
| `dns.alidns.com` | **200 × 3** | 0.19~0.84s，中位 0.81s | ✅ 稳定可用 |
| `doh.360.cn` | 200 × 1 / 超时 × 2 | 7.24~8s | ❌ 不稳定 |
| `doh.pub` | 200 × 1 / 超时 × 2 | 2.36~8s | ❌ 不稳定 |
| `dns.tencent.com` | 非 200 × 3 | — | ❌ 不可用 |

### B 组：bootstrap DNS 实测（解析 DoH 端点域名，各 3 次）

| bootstrap | doh.360.cn | dns.alidns.com | 判定 |
| --- | --- | --- | --- |
| 119.29.29.29（当前） | 0/3 | 0/3 | ❌ 全超时 |
| 223.5.5.5 | 0/3 | 2/3 | ⚠️ 部分可用 |
| 114.114.114.114 | 2/3 | 1/3 | ⚠️ 部分可用 |
| 223.6.6.6 / 119.29.29.30 / 1.1.1.1 | 0~1/3 | 0~1/3 | ❌ 均不稳定 |

关键点：所有 bootstrap DNS 对 DoH 域名的解析都极不稳定，连当前生产值 119.29.29.29
也是 0/3。单纯换 bootstrap（方案 B）**无法根治**——没有一个候选是稳定可靠的。

### 真正的根因排序（按 mosdns.log 最近 200 行错误计数）

1. **`114.114.114.114` 96 次** — local_dns 的 `forward_xinfeng_udp` 上游错误

2. **`doh.360.cn` 42 次** — remote_dns 上游 + bootstrap 更新超时

3. alidns 稳定（A 组 3/3 成功），且系统链路能解析到它的 IPv6 `2400:3200::1`

### 结论：建议改动（待你最终批准）

**改 remote_dns：移除 `doh.360.cn`，只保留 `dns.alidns.com`**

理由：alidns 是唯一实测稳定的上游（3/3，0.6~0.8s）；doh.360.cn 在 A 组 2/3 超时、
日志 42 次错误，且它是 bootstrap 更新超时的直接对象。移除它后 `forward_remote`
只剩稳定上游，bootstrap 只需解析一个域名，错误面和等待时间都显著收敛。

**不改 bootstrap_dns**：B 组证明没有任何候选稳定，换它收益不确定、反而引入新变量。
**不动 local_dns 的 114**：虽然它错误 96 次，但属 `forward_xinfeng_udp` 专用链路，
且国内查询有 119.29/223.5 兜底，本轮不扩大改动面（如需处理另开任务）。

**预期效果**：国外域名查询不再等 360 的 5~8s 超时；AAAA 超时大幅下降；
`cache_miss_avg` 在 smartdns 重启清零后回落到正常水平。

**回滚**：`uci add_list mosdns.config.remote_dns='https://doh.360.cn/dns-query' &&
  uci commit mosdns && /etc/init.d/mosdns restart`

## 六、执行结果（2026-11-28 09:45，已执行）

### 已执行的唯一改动

```bash
uci del_list mosdns.config.remote_dns='https://doh.360.cn/dns-query'
uci commit mosdns
/etc/init.d/mosdns restart
```text

- 备份：`/root/uci-backup-20261128-094210.txt`（40KB UCI 全量）、
  `/root/mosdns.config.bak-20261128-094210`（1.6KB 配置文件）

- 结果：`remote_dns` 只剩 `https://dns.alidns.com/dns-query`；
  生成的 `/var/etc/mosdns.json` 中 `forward_remote.upstreams` 仅 alidns 一项。

- 回滚：`uci add_list mosdns.config.remote_dns='https://doh.360.cn/dns-query' &&
  uci commit mosdns && /etc/init.d/mosdns restart`

### 验证结果

- `doh.360.cn` 错误：**0 次**（重启后新日志）

- `bootstrap addr` 错误：**0 次**（此前累计 94 次）

- 之前超时的 `ye.c.lencr.org`：**恢复正常**（0.01s）

- CN 域名（baidu/qq/taobao）：全部正常 0.00s

- `github.com` / `www.google.com`：正常 0.00s

- mosdns 单实例运行（PID 9990）、5335 监听、与 `223.5.5.5:443` 保持 ESTABLISHED 连接

### 未完全解决的部分（诚实记录）

- `united.lorluma.ir`（.ir 极冷门域名）仍 5s 超时，且 mosdns 日志无任何新增
  —— 说明阻塞发生在 mosdns 内部逻辑（fallback primary/secondary 竞争）或该域名在
  阿里 DNS 上本就没有有效应答，不是 360 的问题。

- 残余错误集中在 **local_dns 的 UDP 上游**：`114.114.114.114` 2 次、
  `quic://dns.alidns.com` 1 次、`119.29.29.29` 1 次。

### 更深层根因（新发现，未处理）
**路由器 UDP 53 出站本身不可靠**（实测各 3 个域名）：
`119.29.29.29` 成功 1/3、`223.5.5.5` 2/3、`114.114.114.114` 2/3，失败均表现为 5s 超时。
这是家宽运营商对 UDP 53 的典型干扰。它导致：

1. mosdns 的 bootstrap（用 UDP 解析 DoH 域名）间歇失败 → 已通过减少上游数量缓解

2. `forward_local` 的 UDP 上游间歇超时 → 仍是残余错误来源

**若要继续优化，方向是把 local_dns 也改为 DoH/DoT（走 TCP 443）**，但这会影响
所有 CN 查询路径，风险面大，需单独评估。

## 八、协议对比与 qB 做种影响实测（2026-11-28 10:25，未改任何配置）

### 8.1 三协议对比（同一批域名，各 1 次）

| 域名 | UDP 53（直连 223.5.5.5） | TCP 53 | DoH 443 |
| --- | --- | --- | --- |
| www.zhihu.com | **TIMEOUT 5.00s** | OK | **OK 0.21s** |
| www.sina.com.cn | **TIMEOUT 5.00s** | OK | **OK 0.20s** |
| www.163.com | OK 0.01s | OK | OK 0.21s |
| www.taobao.com | OK 2.51s | OK | **OK 0.21s** |
| **成功率** | **2/4** | **4/4** | **4/4** |

**结论**：改用 TCP 或 DoH 可把 DNS 成功率从 ~50% 提升到 100%；DoH 延迟最稳定
（0.20~0.21s，几乎无波动），代价是每次比 UDP 多约 200ms（UDP 命中时 0.01s）。

### 8.2 qB 做种的影响（实测相关性）

| 观测项 | 数值 |
| --- | --- |
| WAN 上行占用 | 1.5~3.6 MB/s 波动（12~29 Mbps），下行仅 0.2 MB/s |
| `dport=53` conntrack 会话 | **895 个**（持续背景 DNS 压力） |
| conntrack 总量 | 10631 / 65535（16%，不饱和） |
| 到 qB 端口（6881-6999）会话 | 125 个 |
| 内网 ping（192.168.10.111） | 0% 丢包 |
| ICMP 到 223.5.5.5 | 0%~50% 波动 |
| ICMP 到 8.8.8.8 | 50%（国际出口 QoS，属常态） |
| `eth0 rx_dropped` | 60 秒增 16（持续微量入站丢弃） |
| `eth0 tx_errors` | 0（包已发出，丢失在光猫/线路侧） |
| flow offloading | 规则 0、nft 空、conntrack 无 OFFLOAD → **未生效** |

**相关性分组**（8 轮采样，每轮 4 秒）：

| 分组 | 轮数 | UDP 成功率 | 平均丢包 | 平均耗时 |
| --- | --- | --- | --- | --- |
| 上行 < 2 MB/s | 3 | 1/3 | 11% | 3.34s |
| 上行 ≥ 2 MB/s | 5 | 2/5 | ~0% | 4.00s |

**未发现强因果**：上行高时丢包并未更严重。但 qB 确实贡献了两项持续背景压力：
895 个并发 DNS 会话、上行长期占用 1.5~3.6 MB/s。若家宽上行仅 30Mbps，
2.9 MB/s 已达 77% 占用，队列延迟会让无重传的 UDP 小包更容易被丢弃。

### 8.3 综合判断

1. **链路存在间歇性丢包**（ICMP 0~50% 波动、`eth0 rx_dropped` 持续增长、
   `tx_errors=0` 说明丢在路由器之后），这是 UDP DNS 超时的根本原因。

2. **UDP 无重传放大了问题**：丢一个包要等满 5s 应用层超时；TCP 有内核重传，
   同样丢包下几百毫秒就补上，所以 TCP/DoH 看起来稳定。

3. **qB 做种是加剧因素而非唯一原因**：持续 DNS 会话 + 高上行占用抬高了丢包概率，
   但实测未建立单一强因果。

4. **不是 MosDNS 长期运行问题**：绕开 MosDNS 的直连 UDP 测试同样失败，ICMP 同样丢包。

### 8.4 建议（按改动成本排序，均待用户决定）

| 方案 | 预期效果 | 成本/风险 |
| --- | --- | --- |
| **qB 侧降低 tracker 汇报频率 / 限上传** | 减少 DNS 会话与上行占用，间接改善 | 低风险，不动路由器；但影响做种效率 |
| **local_dns 增加 TCP 上游** | UDP 超时基本消除（实测 TCP 4/4） | 中；首次多一次握手，可回滚 |
| **local_dns 改 DoH** | 最稳定（0.20s 恒定） | 最高；影响全部 CN 查询路径 |

> 本轮**未修改 local_dns**，仅做实测。

## 九、当前配置终态

### 9.1 路由器 MosDNS（2026-11-28 10:41 变更）

```bash
# local_dns 改为三层：UDP 快速 + TCP 抗丢包 + DoH 最稳
uci delete mosdns.config.local_dns
uci add_list mosdns.config.local_dns='223.5.5.5'
uci add_list mosdns.config.local_dns='tcp://223.5.5.5'
uci add_list mosdns.config.local_dns='https://dns.alidns.com/dns-query'
uci commit mosdns && /etc/init.d/mosdns restart
```text

- `remote_dns`: `https://dns.alidns.com/dns-query`（360 已于 09:42 移除）

- `bootstrap_dns`: `119.29.29.29`（未改）

- `concurrent`: 3（与上游数一致，全部并发）

-
  备份：`/root/uci-backup-20261128-104108.txt`、`/root/mosdns.config.bak-20261128-104108`

- 回滚：`cp /root/mosdns.config.bak-20261128-104108 /etc/config/mosdns &&
  /etc/init.d/mosdns restart`

**验证结果**：

- 12 个不同域名 **12/12 成功，平均 0.01s**

- 上游错误 **0 条**（重启后新日志）

- `netstat` 确认 `223.5.5.5:53`（TCP，ESTABLISHED + TIME_WAIT）与
  `223.5.5.5:443`/`223.6.6.6:443`（DoH，ESTABLISHED）均在活跃使用

- 生成的 `/var/etc/mosdns.json` 中 `forward_local.upstreams` 正确包含三项

### 9.2 本机 smartdns（2026-11-28 10:43 变更）

```conf
# 国内上游 -> 路由器 MosDNS + 三层抗丢包
server 192.168.10.1:5335 -b          # 内网无丢包，兼作 bootstrap
server 223.5.5.5                     # UDP 快速路径
server-tcp 223.5.5.5                 # TCP 抗 UDP 丢包
server-https https://dns.alidns.com/dns-query   # DoH 最终保障
```text

- 移除 `119.29.29.29`（实测 UDP 仅 1/3 成功、TCP 53 不通，价值低）

- 备份：`smartdns.conf.bak-20261128-1045`

- 回滚：`copy smartdns.conf.bak-20261128-1045 smartdns.conf` 后重启

- 配置校验：`smartdns.exe test -c smartdns.conf` 通过（exit 0）

**验证结果**：

- A 记录 **10/10 成功**，2~16ms（首个 501ms 为冷启动）

- 前台 AAAA **4/4 成功**，3~228ms

- 残余：`[bg]` 后台 AAAA 预取仍有个别 3s 超时（如 `i.loli.net`、`hdvideo.one`），
  但这些域名本就无 AAAA 记录，且属后台预取，**不影响用户查询**（前台已 3ms 返回）

### 9.3 关键设计说明

- **MosDNS 的 `tcp://` 语法**：init 脚本对 `local_dns` 原样透传（仅特殊处理 `h3://`），
  MosDNS v5.3.4 原生支持 `tcp://`。经 `netstat` 实测确认 TCP 连接建立。

- **smartdns 无「跳过证书验证」选项**，故 DoH 必须用域名形式并依赖 bootstrap；
  `server 192.168.10.1:5335 -b` 让内网 MosDNS 承担 bootstrap，避免公网 UDP 丢包影响解析。

- **`tcp://119.29.29.29` 不通**（实测 0/2），腾讯 53 端口 TCP 不可用，故 TCP 上游只能选阿里。
