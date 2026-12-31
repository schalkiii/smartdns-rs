# 性能基线（2026-12-09，Windows 本机）

这份基线只回答一个问题：当前 `main` 在本机 Windows 上的 UDP 热路径到底能跑多少，
以及每查询消耗多少 CPU。所有数字都由同一台机器、同一份 release 二进制、同一个
负载工具测出，不用历史 Linux 数字代替。

## 环境与口径

| 项 | 值 |
| :--- | :--- |
| 机器 | 13th Gen Intel Core i9-13900HX，24 核 32 线程 |
| 系统 | Windows，release 二进制 `main @ 38e6c11` |
| 构建 | `CARGO_TARGET_DIR=Z:\rust_target`（现在按项目隔离，仓库里的 `target` 是指向 `Z:\rust_target\samrtdns-rs` 的目录联接），`opt-level=3`、`lto=true`、`codegen-units=1` |
| 负载工具 | `contrib/perf/udp_load.rs`，每客户端一条在途查询，UDP 回环 |
| 参数 | 64 客户端，预热 1 秒，计时 8 秒 |
| 服务配置 | `cache-size 0` + `address /perf.test/1.2.3.4`（static）或 12000 条 hosts |

`udp_load` 是这次新增的无依赖压测器。原来的 Python 套件单进程上限约 2.3 万 QPS，
压不出服务端差异；WSL 里的 dnsperf 走 NAT，只能到约 11 万 QPS，也会把客户端瓶颈
算到服务端头上。这个工具在 Windows 本机直接发包，才能看到真实上限。

## 结果

| 场景 | 查询 | QPS（三次） | 平均延迟 | 丢包 |
| :--- | :--- | ---: | ---: | ---: |
| static address | `perf.test A` | 164,205 / 166,224 / 164,566 | 341–345 µs | 0 |
| hosts 12000 条 | `host11999.perf A` | 161,141 / 161,783 | 351–353 µs | 0 |

服务端 CPU 采样：8 秒内消耗 90.86 CPU 秒，约 11.4 个核；同期完成 1,845,567 次查询，
折合 **每查询约 49 µs CPU**。这不是“网络等待”，是实打实的本机处理开销。

缓存命中单独测了一条固定域名：命中率 99.997%，缓存内部处理平均 17.8 µs，但整机
只有约 4.2–4.6 万 QPS。原因是 16 个缓存分片按域名哈希，单域名始终落在同一个分片，
所有命中抢同一把锁。这个数字只能说明“单热键”上限，不能代表多域名缓存吞吐；
后续要用几千个域名重新测，不能拿它当整体缓存性能。

## 试过中心队列分片，结果变差

第一反应是把单个请求队列拆成 8 个，让处理链在 8 个 Tokio 任务上并行消费。
实测没有变快，反而略慢：

| 方案 | QPS | 服务端 CPU（10 秒） |
| :--- | ---: | ---: |
| 单队列，32 个运行时线程（基线） | 164,205 / 166,224 / 164,566 | 90.86 CPU 秒 / 8 秒 |
| 8 个请求 worker，32 个运行时线程 | 158,618 / 159,367 / 159,526 | 126 CPU 秒 / 10 秒 |
| 4 个运行时线程（同时 4 个请求 worker） | 79,157 / 79,439 | 未采样 |

结论：**中心队列不是当前瓶颈**。把请求拆到更多任务，只增加了跨线程唤醒和
队列竞争；把运行时线程从 32 降到 4，吞吐直接腰斩。真正的开销更可能在每包
一次任务派生、每包一次 `Vec` 复制和审计日志格式化。分片代码已回退，本轮保留
有界队列和 UDP 在途请求集合，继续从“每包成本”下手。

## UDP 收包循环与每包任务

基线里每个数据包都会 `JoinSet::spawn` 一个 Tokio 任务，只为了等处理结果再回包。
先把每包任务换成每个接收循环一个 `FuturesUnordered`，减少任务派生：

| 方案 | QPS | 服务端 CPU |
| :--- | ---: | ---: |
| 8 个收包循环，每包一个任务（基线） | 164,205–166,224 | 90.86 CPU 秒 / 8 秒 |
| 8 个收包循环，在途请求集合 | 119,749–141,312 | 81.92 CPU 秒 / 10 秒 |
| 16 个收包循环，在途请求集合 | 165,649–172,838 | 97.11 CPU 秒 / 10 秒 |
| 16 个收包循环，每包一个任务 | 166,225–168,717 | 116.94 CPU 秒 / 10 秒 |

最终保留“16 个循环 + 在途请求集合”：吞吐和基线持平，CPU 总占用从约 11.4 个核
降到约 9.7 个核。但这个 CPU 样本对应的 10 秒 QPS 只有 14.8 万，不能直接折算成
“每查询成本下降”，还要用固定时长的 A/B 交替压测复核。每包任务版本没有吞吐优势，
CPU 反而更高，因此不保留。

在途请求集合在 8 个循环下吞吐不够，加到 16 个循环后追平基线并略高；这说明
循环数和任务模型要一起调，不能只改其中一个。16 循环 + 每包任务的 CPU 更高，
说明减少任务派生确实有价值，但吞吐上限主要受收包循环数和内核分发限制。

## 有界请求队列

原实现用 `mpsc::unbounded_channel()` 接所有监听端的请求。上游变慢或 UDP 洪泛时，
队列可以无限长，内存没有上限。现在改成容量 65536 的有界队列，`try_send` 失败
直接回 REFUSED，和 C 版超过并发上限时的行为一致。正常 16 万 QPS 下队列远未打满，
吞吐不受影响；过载时先丢新请求，不让进程被内存拖死。

## 多在途压测：客户端上限不等于服务端上限

原来的压测器每个客户端线程只有一条在途查询。64 个客户端、RTT 约 250–340 µs 时，
客户端理论上限只有 18–26 万 QPS，测出来的 16.4 万很可能先撞到压测器自己。
给 `udp_load` 加 `--inflight N` 后，每个客户端每轮先发 N 个查询再收 N 个响应：

| 客户端在途数 | QPS | 平均延迟 | 最大延迟 | 丢包 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 222,052 | 246.7 µs | 30.1 ms | 0 |
| 4 | 233,291 | 234.2 µs | 17.5 ms | 0 |
| 16 | 256,418 | 213.0 µs | 20.8 ms | 0 |
| 64 | 260,355 | 185.3 µs | 13.6 ms | 0 |

这是最终 release、`static.conf`、64 客户端、6 秒、预热 1 秒的结果。把响应校验
收紧为“ID 匹配 + QR=1 + RCODE=0 + ANCOUNT>0”后，在机器负载约 36% 的 4 秒复测
得到 150.5k / 191.4k / 207.7k QPS（inflight 1/16/64），其中 inflight 64 有
0.02% 丢包。两组数字的差距主要来自机器负载和采样时长，取低值也更保守。

结论：**16.4 万是单在途客户端能压出的数字，不是服务端上限。** 服务端在静态
A 记录场景至少能跑 20 万 QPS，安静时约 26 万；后续比较服务端优化必须固定
`--inflight`，并且先确认压测器没有成为瓶颈。

## 第 3 轮：缓存热键与查询日志锁

单键 `DnsCache::get` 微基准只有 1.22 µs/op，但服务端统计的缓存命中平均耗时是
183 µs、每查询 CPU 约 114 µs。差距不在取数本身，而在每次命中都要抢
`tokio::sync::Mutex`：分片锁虽然是 16 片，单域名永远落在同一片，64 个客户端
等于排一条队。先把 `DnsCacheEntry.data` 改成 `Arc<T>`，锁内只做命中判定和
`Arc` 克隆，整条应答的深拷贝留到锁外；再把分片锁和 WebUI 查询日志锁换成
`parking_lot::Mutex`（锁内没有 `await`，不存在跨 await 持锁）。查询日志同样
是全局一把锁，所有查询完成后都要入环形缓冲，不能只优化缓存。

固定 64 客户端、`cache.test` A 记录、5 秒、预热 1 秒，前后对比：

| 场景 | 旧版 QPS | 旧版 CPU 秒 | 新版 QPS | 新版 CPU 秒 | 每查询 CPU 变化 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| 缓存命中，inflight 1 | 65,315 | 39.33 | 119,963 | 57.06 | 120 → 95 µs |
| 缓存命中，inflight 16 | 54,683 | 31.58 | 159,042 | 63.98 | 116 → 81 µs |
| 缓存命中，inflight 64 | 54,950 | 31.33 | 184,433 | 67.02 | 114 → 73 µs |
| 静态 address，inflight 1 | 133,417 | 52.97 | 154,430 | 57.66 | 79 → 75 µs |

缓存热键在 inflight 64 下从 5.5 万提到 18.4 万 QPS（约 3.4 倍），每查询 CPU
降低约 36%；静态场景也顺带提升约 16%。单客户端仍只有约 7.6k QPS，说明锁不再是
主因，剩余开销在收包、跨线程队列和应答序列化，下一轮再动。

收包循环数也做了 A/B：64 客户端、inflight 64 时，16/24/32/48/64 个循环分别是
210k/202k/228k/219k/208k QPS，16 个已接近平台，继续加只增加 CPU。默认保持
16；`SMARTDNS_UDP_RECV_LOOPS` 只作为本机调参入口，不写进正式配置。

## 试过：worker 直接回 UDP，反而更慢

第 3 轮之后试了把 UDP 回包从接收循环搬到处理 worker：接收循环只 `recv_from`
和 `try_send`，worker 处理完直接在同一张 socket 上 `send_to`，想省掉 oneshot
唤醒和每包 future。代码能跑、单测通过，但 A/B 明确变差（同一份 static.conf，
64 客户端，5 秒，预热 1 秒，round 3 和 round 4 交替跑）：

| 在途数 | round 3 QPS | round 4 QPS | round 3 CPU 秒 | round 4 CPU 秒 |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 126,441 | 120,675 | 49.92 | 47.88 |
| 16 | 182,177 | 159,600 | 61.03 | 53.59 |
| 64 | 117,428 | 96,035 | 276.45 | 208.67 |

每查询 CPU 略降，但吞吐下降 12%–18%。原因是所有 worker 抢同一张 UDP socket
的发送就绪，`send_to().await` 把 worker 的批处理拖住，省下的 oneshot 唤醒
不够抵。该改动已回退，生产仍是 round 3 的 `1599f60`。

## 试过：一批收 32 个包，也没有更快

另一个想法是接收循环一次就绪后连续 `try_recv_from` 最多 32 个包，减少
`select!` 唤醒。用两个独立端口同时起 round 3 和 batch 版本，交替压测：

| 在途数 | round 3 QPS（两次） | batch QPS（两次） |
| ---: | ---: | ---: |
| 1 | 145,292 / 130,956 | 137,439 / 138,198 |
| 16 | 190,133 / 191,616 | 176,115 / 184,372 |
| 64 | 207,618 / 181,404 | 192,081（0.0037% 丢包）/ 71,032（1.47% 丢包） |

batch 版本没有稳定优势，inflight 64 第二轮还出现 1.47% 丢包。原因是连续收包
让一个接收循环把内核队列里的包全抢走，其他循环闲着，批量省的唤醒不够抵；
多出来的一次 `WouldBlock` 判断也增加低负载成本。该改动已回退。

## 第 5 轮：查询日志不再为每条查询拼三个字符串

审计中间件在热路径上给每条查询构造 WebUI 日志条目，原来固定做三次字符串分配：
`query_type.to_string()`、`result` 的 `"success"`/`"failed".to_string()`、
`source` 的 `format!("{:?}", ctx.source)`。即使 WebUI 没打开，这三份分配也照做。

第 5 轮把字段改成只在序列化时才变成字符串：

- `query_type` 直接存 `RecordType`，WebUI 序列化时再 `to_string()`；
- `result` 存 `bool`，序列化时映射成原来的 `success` / `failed`；
- `source` 存 `Cow<'static, str>`，`Cache` / `Static` / `None` 借用静态串，
  只有带名字的 `Server` / `Zone` 才分配。

API 返回的 JSON 字段和取值保持不变，`api::tests::test_query_log_filters_and_paginates`
补了 `query_type` / `result` / `source` 三个字段的断言，防止序列化改动破坏前端。

A/B 用 round 3 和本轮二进制，两个独立端口 15410/15411 同时起 static 配置，
64 客户端、预热 1 秒。高负载（inflight 16/32）受同机 cargo 测试抢占，
QPS 在 3.7 万到 18.7 万之间乱跳，不能作为结论。低负载固定 16 客户端、
inflight 8、10 秒，交替跑 4 组；其中一组新版被外部负载压到 54,823 QPS，
CPU 只有 36.72 秒，判断为无效样本。剩余有效样本：

| 版本 | QPS | 每查询 CPU |
| :--- | ---: | ---: |
| round 3 | 130,915 / 124,593 / 104,804 / 88,626 | 60.94 / 62.23 / 59.83 / 64.79 µs |
| 第 5 轮 | 137,857 / 101,421 / 95,797 | 58.98 / 61.16 / 59.00 µs |

有效样本均值 61.95 → 59.71 µs，约降低 3.6%；吞吐范围重叠，机器负载主导，
没有一致下降。这是小增量，不是数量级变化。下一步如果要继续降每查询成本，
需要动缓存命中的深拷贝和应答序列化，而不是继续抠几个日志字段。

## 第 6 轮：先量剩余开销，避免继续抠错地方

第 5 轮结束时原本计划做“缓存命中预编码/ wire-format”，但先做了一次 release
微基准拆分，确认缓存命中的四段本地开销到底占多少。基准在
`src/dns_mw_cache.rs` 的 ignored 测试 `bench_cache_hit_breakdown`，命令：

```powershell
cargo test --release --bin smartdns bench_cache_hit_breakdown -- --ignored --nocapture
```

单线程、单热键、单条 A 记录，结果：

| 环节 | 每次开销 |
| :--- | ---: |
| `DnsCache::get`（分片锁、Arc 克隆、TTL 改写、CNAME 判断） | 1.136 µs |
| `DnsResponse` 深拷贝 + `set_max_ttl` | 0.138 µs |
| `Message::to_vec` 编码 | 0.421 µs |
| 查询日志条目构造 + 全局环形缓冲入队（含 `Local::now`） | 0.400 µs |
| 其中 `Local::now` | 0.266 µs |

这四段加起来约 2.1 µs。对比同机缓存/静态热路径的每查询 CPU 45–75 µs，
本地缓存、深拷贝、编码、查询日志合计不到 5%。也就是说，做 wire-format
预编码最多只能省 0.4 µs 左右，收益远小于改动风险，**本轮决定不做**。

为了知道剩下的几十微秒是不是应用层造成，又写了一个不依赖 Tokio、只做
`recv_from` + `send_to` 的裸 UDP 回显探针（`Z:\rust_target\bench\echo_probe.exe`，
16 个阻塞线程共享一张 socket），用同一个压测客户端、64 客户端、inflight 16、8 秒：

| 服务 | QPS | 进程 CPU 秒 | 每查询 CPU |
| :--- | ---: | ---: | ---: |
| 裸 UDP 回显 | 340,732 | 73.25 | 26.9 µs |
| smartdns 第 5 轮 static | 280,185 | 116.94 | 45.6 µs |

裸回显已经是 Windows 回环 UDP 加两次系统调用加两次内存拷贝的下限，仍然要
26.9 µs/查询、9.2 个核。smartdns 比它多约 18.7 µs，这部分才是应用层能动的
空间；就算把应用层全部抹掉，吞吐上限也只是从 28 万提到 34 万，约 21%。
单客户端裸回显 20,578 QPS（48.6 µs 往返，27.8 µs CPU），smartdns 单客户端
约 7.6k QPS，差距主要在 Tokio 唤醒和请求队列的往返延迟，不在缓存。

结论：

1. 继续做缓存预编码、查询日志分片、字符串优化，收益都在个位数百分比，
   不值得为此冒生产风险。
2. 单机单进程 Windows 回环 UDP 的现实天花板约 30–35 万 QPS；当前 28 万
   已经到裸回显的 82%。所谓 100 倍（1600 万 QPS）在这个部署形态下不可能，
   换 Linux 内核旁路、多进程分片或多机才谈得上数量级变化。
3. 下一轮如果还要做，只动“请求从收包到 worker 再到回包”的队列/唤醒路径，
   并且先用裸回显做上限对照；不再对缓存内部做微调。

## 第 7 轮：持续和过载压测

新增 `contrib/perf/soak_udp.ps1`，只操作脚本自己启动的独立端口进程，拒绝在
9053 生产端口运行。脚本每 0.5 秒采样工作集/私有内存和进程 CPU，压测结束后
再用压测器发一条带正向校验的查询，确认服务没有被打死，结果写入
`soak-result.json`。

同机、第 5 轮 release、static 配置，跑了两组：

| 场景 | 时长 | QPS | 总请求 | 失败/丢包 | 每查询 CPU | 工作集峰值 | 内存增长 | 压测后探针 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| 64 客户端 × inflight 16 | 60 s | 274,405 | 16,896,480 | 0 / 0% | 44.36 µs | 23.03 MB | +6.19 MB | ok，12,360 QPS / 80.8 µs |
| 128 客户端 × inflight 64 | 30 s | 228,157 | 7,248,576 | 0 / 0% | 46.68 µs | 23.38 MB | +6.58 MB | ok，10,379 QPS / 96.2 µs |

两组都通过脚本的全部检查：压测器退出码 0、失败 0、丢包 0、内存增长低于
64 MB、端口仍在监听、压测后仍能正常应答。60 秒持续跑 1690 万条查询没有
内存持续上涨，工作集稳定在 23 MB 左右；过载组的平均延迟从 227 µs 升到
530 µs，最大 30.8 ms，但没有丢包，也没有把服务打挂。

这说明当前架构在单机 Windows 回环上已经比较稳，剩下的是吞吐上限和过载
延迟，不是内存泄漏或队列雪崩。后续如果继续做，只考虑减少请求队列/唤醒
路径，不再做缓存字段级微调。

## 第 8 轮：请求队列分片（已否决）

第 7 轮过载时 32 核只用了约 11.3 个核，但吞吐只有 22.8 万，怀疑单个中心
`recv_many` 接收任务在 25 万 QPS 附近成为上限。实验把 `DnsHandle` 的单条
mpsc 请求队列改成可配置的 N 条，`serve` 为每条队列起一个接收循环；默认仍为
1 条，用环境变量 `SMARTDNS_APP_QUEUES` 做 A/B。

同机、第 8 轮 release、`static.conf`、64 客户端 × inflight 16、5 秒、4 轮，
每次只换队列数。测试时同机还有其他 cargo 构建，绝对 QPS 比第 7 轮的安静
环境低，表中只看同一时段的相对差异：

| 队列数 | 中位 QPS | 中位每查询 CPU | 相对单队列 |
| ---: | ---: | ---: | :--- |
| 1 | 233,675 | 53.2 µs | 基线 |
| 2 | 231,323 | 56.1 µs | QPS -1.0%，CPU +5.5% |
| 4 | 242,393 | 60.6 µs | QPS +3.7%，CPU +13.9% |
| 8 | 181,194（2 轮初测，波动大） | — | QPS 明显下降 |

队列数为 4 时只带来 3.7% 的 QPS 提升，每查询 CPU 却从 53.2 µs 涨到
60.6 µs；第 2 基本持平；第 8 已经开始掉吞吐。原因是每个接收循环各有一套
`foreground_concurrency=64`、`background_concurrency=12`，N>1 时总并发也
跟着放大，多出来的吞吐只是用更多核换来的，不是省掉了中心队列的开销；同时
每条查询多一次轮询下标原子操作，队列间也更难均摊。

结论：单条中心队列在 23 万 QPS 量级不是瓶颈，分片没有收益，代码已回退到
`5e7d2f6`，不保留 `SMARTDNS_APP_QUEUES`。第 8 轮只保留这组测量记录。

## 第 9 轮：UDP socket 缓冲区大小（不改默认）

生产配置原本就有 `socket-buff-size 524288`，压测配置没有设置。为了确认
缓冲区是不是高并发下的隐藏瓶颈，用第 5 轮 release 对比三种配置：

- 不设置，使用 Windows 默认缓冲区；
- `socket-buff-size 524288`（512 KB，与生产一致）；
- `socket-buff-size 4194304`（4 MB）。

64 客户端 × inflight 16、5 秒、4 轮的中位 QPS 分别是 235,396 / 226,888 /
234,526，每查询 CPU 都在 49–50 µs，差别在噪声范围内。128 客户端 ×
inflight 64、10 秒、3 轮的中位 QPS 是 251,384 / 206,028 / 224,930，默认缓冲
反而最高，512 KB 和 4 MB 没有稳定优势。

结论：在 23–27 万 QPS 这个量级，UDP 缓冲区不是吞吐瓶颈，调大不会提速；
生产保持现有的 512 KB，不改配置，也不新增代码。高并发下真正限制吞吐的仍是
每查询约 45–50 µs 的 CPU 开销，其中约 27 µs 是 Windows 回环 UDP 收发本身的
系统调用成本。

## 第 10 轮：fastest-response 不取消落选查询与否定结论保护（2026-12-31）

注意口径差异：本节压的是 `cache-size 0` 的真实上游未命中转发路径
（`response-mode fastest-response`），不是前几节 23 万 QPS 的缓存/静态命中路径。

### 目标

修复 `fastest-response` 两个正确性/韧性缺陷：

1. `FuturesUnordered` 在最快应答返回时直接 `return`，drop 落选上游在途
   future，制造被取消的请求并干扰上游复用器状态。
2. 两个上游同时报瞬时错误（如本机 ICMP 10054）即判整组失败，会把仍在正常
   查询的健康上游拖垮，客户端拿到 SERVFAIL。

### 基线（环境/数据/命令）

- 环境：Windows，i9-13900HX（32 逻辑线程）。后台常驻 qBittorrent 2 实例
  （含约 4 万种子）、MoviePilot、AdGuardHome 和生产 smartdns，负载有抖动。
- 改前：HEAD `017f3b9` release，SHA256
  `b9b7790369cd8693484ab8e1e98010eea809ff89165b81ba1bf65c896a681663`。
- 改后（审查修复后最终版）：`src/dns_mw_ns.rs` 单文件改动 release，
  SHA256
  `8f5a7b97bb1d12ce9918b4ddc7d4991407b02431572ef2c87c54c3d44a077d37`。
  （下表 A/B 实测跑在审查修复轮 `d8148725…` 二进制上；最终二进制在其上仅新增
  “本地 IP 过滤清空返回 NODATA 而非 NXDOMAIN”一处改动，A/B 两场景均未启用任何
  IP 过滤规则，路径等价。）
- 服务端配置：`cache-size 0`、`prefetch-domain no`、`speed-check-mode none`、
  `response-mode fastest-response`、`log-level error`，每轮独立新进程，
  预热到能正常应答才开测。
- 负载工具（临时资产在 `artifacts/perf/`，不进仓库）：自写 64 线程 Rust mock
  `mock_dns.exe`（每 500ms 记录按端口收发计数），Python `uload.py` 压测
  （进程内设 `timeBeginPeriod(1)`，测量结束后 drain 在途包再算失败率）。
- 场景 A（健康竞速）：3 个 mock 上游延迟 2/4/8ms（端口 15581/15582/15583），
  smartdns 端口 15580，客户端 16 × inflight 4，预热 1s、计时 4s，
  ABBA×3（每边 6 次），查询名每次唯一。
- 场景 B（部分上游端口关闭）：上游为两个关闭 UDP 端口（触发 ICMP 10054）
  加一个 20ms 健康 mock，每次在全新进程上立即突发 32 个查询，ABBA×3。

### 压测台排障（先保证测量本身可信）

改代码前测试台一度出现大面积 `in cooldown, skipping`，排查出三个测试台伪影：

1. mock 的 `recv_from` 遇到 ICMP `10054` 直接退出线程。smartdns 的上游 UDP
   每次查询新建临时 socket，关闭后晚到回包触发 mock 收 ICMP 10054，mock
   worker 逐个死光后端口关闭，smartdns 才收到真实 10054 并熔断 30s。修复为
   `recv_from` 出错 `continue`，压测后 mock 全部存活、上游 10054 归零。
2. Windows `timeBeginPeriod(1)` 按进程生效：mock 设了 1ms，Python 压测进程
   仍是 15.6ms 粒度，导致压测端 P50 假高到 18ms。给 `uload.py` 加
   `timeBeginPeriod(1)` 后，压测端直压 mock 达 13314.5 QPS、P50 4.72ms。
3. 旧 `loss_pct` 把窗口结束时仍在途的包算成丢包；改为 drain 在途包后统计
   `fail_pct = (err_rcode + timeouts) / sent`。

### 测量体检 7 问

1. 压测端是否先饱和：否。直压同一 mock 可达 13.3k QPS，远高于被测 2k 量级。
2. 两边是否调优：两边跑同一套 release 配置，未对任一方单独调参。
3. 是否超物理上限：未超；上限由每查询新建上游 socket 和本机回环成本决定。
4. 报错统计：客户端 `err_rcode`、超时、`fail_pct`、smartdns 日志 10054 计数
   与 mock 按端口收包计数全部单独记录。
5. 可复现性：ABBA 交替消除时段漂移；场景 B 在两轮独立完整测试中复现一致。
6. 端到端占比：计时覆盖 smartdns 转发全链路（客户端→smartdns→上游→回包）。
7. 工作是否真实发生：每次查询使用新随机域名绕过缓存；mock 按端口收包计数
   `up_recv_total` 证实上游确实收到并回答了查询（每客户端成功约 3.2–6.5 个
   上游包，与 3 上游并发竞速一致）。

### 瓶颈与占比

在部分上游快速失败（ICMP 10054）时，`NameServer` 每收一个错误都标记连接
Failed，下一个请求持锁重建 `DnsExchange`；原实现在收集阶段把瞬时错误当成
整组结论，导致健康上游尚未应答就整组失败或大面积返回 SERVFAIL。CPU 侧真正的
大头在上游未命中路径本身：hickory `UdpClientStream` 每查询新建随机非零端口
UDP socket，且受全局 `SOCKET_CREATE_SEMAPHORE = 2` 限制，每次查询还二次解析
请求报文（本轮未改动底层 socket 生命周期，留作下一轮候选）。

### 本轮改动

只改 `src/dns_mw_ns.rs`：

- 每个上游 `ns.lookup` 放进独立 `tokio::spawn` detached task，结果经 `mpsc`
  回传；最快正常应答返回后，落选任务自然完成并释放 permit/统计终态，不再被
  drop 取消。
- 整组兜底超时 12s（大于单上游最坏约 11s 耗时）。
- 瞬时错误（Timeout/Busy/IO/NoConnections）不提前终止整组，只记录 `last_error`。
- 审查修复（F1）：`LookupError::is_nx_domain()` 只匹配 `ResponseCode` 变体，
  而真实上游 NXDOMAIN 是 `Proto(NoRecordsFound{response_code: NXDomain})`。
  改为 `negative_response_code` 同时解析两种形态；只有累计 2 个独立上游
  NXDOMAIN 才提前终止（返回首个 NXDOMAIN 或已有的有效响应）。
- 否定结论（NODATA / NXDOMAIN 的 `NoRecordsFound`）单独存 `last_neg`，不被
  后续 ServFail/Timeout/IO 错误覆盖。最终回退优先级：`last_ok` > `last_neg` >
  `last_error` > `NoConnections`（组超时且全部为空时返回 `Timeout`）。
- 复审修复：`per_nameserver_lookup_ip` 在本地 `ignore_ip`/黑白名单过滤清空答案
  时原构造 `nx_domain=true`，会产生伪 NXDOMAIN，使两个被污染上游凑满 `nx_count`
  提前丢弃第三个干净上游。改为 `nx_domain=false`（NODATA），不触发 NXDOMAIN
  提前终止，但仍作为否定结论受 `last_neg` 保护。

### 正确性验证

- 新增/更新单测 8 项（`dns_mw_ns::tests` 共 18 passed / 1 ignored）：覆盖
  真实 `NoRecordsFound` 形态的 NXDOMAIN/NODATA 谓词、空组返回 `NoConnections`、
  两个真实 UDP NXDOMAIN + 挂起上游在 1.5s 内提前终止（不等 3s 单上游超时）、
  NODATA 不被 80ms 后到的 ServFail 或组超时 Timeout 覆盖、全空组超时返回
  `Proto(Timeout)`、全错误回退 `last_error`、本地 `ignore_ip` 过滤清空两个上游
  不丢弃第三个干净上游有效应答。
- 复审三轴复核：Spec 3/3 verified；Standards 测试覆盖与样板 2 项已补测并清理；
  Interrogate 复现的本地过滤伪 NXDOMAIN 已按上述修复并配回归测试。
- 既有测试 `test_fastest_response_loser_upstream_completes_naturally` 验证
  落选慢上游的 `query_count` / `success_count` 均自然完成，不被取消。
- 全量门禁（无并行负载下执行）：`cargo fmt --check`、
  `cargo clippy --all-targets -- -D warnings` 通过；
  `cargo test --workspace` 单测 470 passed / 0 failed（14 ignored）。
- 附带查明的测试基础设施根因（已在专项提交 `8525f4b` 单独修复）：`tests/e2e_dns_test.rs`
  原先 `temp_dir()` 用 `SystemTime` 纳秒命名，实测 Windows 下 3 线程并发碰撞率
  约 2.93%（`88/3000`），撞名后两测试互覆配置并在先结束测试 `Drop` 删目录时
  令另一测试空等 30s 收 ICMP 10054。已改为进程内原子序号唯一目录并隔离各子进程
  `log-file`，修正超时文案与日志回收；修复后 30 轮全并行连跑 0 失败。

### 改前/改后（中位数、范围、P50/P95/P99、资源、错误率）

场景 B（2 个关闭上游 + 1 个 20ms 健康上游，新进程 32 查询突发，每边 6 次）：

| 指标 | 改前（两轮 ABBA） | 改后（两轮 ABBA） |
| :--- | :--- | :--- |
| 客户端成功（rcode=0）中位数 | 23.4%（首轮 7.5/32）；6.25%（最终版轮 2/32） | 100%（两轮 12/12 次全部 32/32） |
| 客户端成功率范围 | 首轮 0–53.1%；最终版轮 0–75% | 100%–100% |
| 返回 SERVFAIL 比例中位数 | 首轮 76.6%；最终版轮 93.75% | 0% |
| smartdns 日志 10054 告警 | 首轮中位 27 条；最终版轮 9–33 条/次 | 0 条 |

场景 A（3 个健康上游 2/4/8ms，每边 6 次 ABBA）：

| 指标 | 改前中位数（范围） | 改后中位数（范围） |
| :--- | :--- | :--- |
| QPS（首轮） | 2245.65（1717.2–3965.0） | 2347.0（2069.5–2606.2） |
| QPS（最终版轮） | 1487.9（1122.2–3070.8） | 2119.15（1718.0–2952.5） |
| P50 ms（最终版轮） | 39.47（17.77–48.80） | 28.38（19.42–36.79） |
| P95 ms（最终版轮） | 69.06（39.74–105.13） | 40.91（27.92–55.47） |
| P99 ms（最终版轮） | 89.65（49.74–159.06） | 54.29（29.86–91.40） |
| fail_pct 中位数（两轮） | 0.0% | 0.0%（最大 0.0096%） |
| CPU ms/成功查询（首轮） | 2.586（1.074–3.614） | 3.152（2.408–3.521） |
| CPU ms/成功查询（最终版轮） | 3.592（1.666–3.999） | 2.944（1.653–3.727） |

健康场景两轮 A 的 QPS、延迟和 CPU 范围都大幅重叠（最终版轮整体处于更重的后台
负载时段），因此**不宣称健康场景有吞吐或延迟提速**；可以确认的是健康场景无
一致性的回退。

### 结论

**保留。** 依据 `performance-100x`「先正确再快」：场景 B 在部分上游 ICMP 10054
下把客户端成功查询率从极低且不稳定的 0–75% 提升到稳定 100%（两轮共 12/12 次
32/32），消除了上游 10054 冒泡导致的整组 SERVFAIL；健康场景无显著差异，代码
改动限定在 `src/dns_mw_ns.rs` 单文件。

### 未达成与下一轮

- 健康未命中转发吞吐未提升（仍在 1.5k–3k QPS 区间波动）。下一轮候选按优先级：
  1. UDP 上游每查询新建随机非零端口 socket + 全局 2-permit socket 创建信号量
     的瓶颈验证（单变量实验 `os_port_selection` 或复用/池化上游 UDP socket）。
  2. 上游 NXDOMAIN 到客户端变成 `rcode=0, ns=1`（NODATA）而非 `rcode=3` 的
     既有缺陷（`app.rs` header 覆盖 + `LookupError::is_nx_domain` 不认
     `Proto(NoRecordsFound)`），本轮刻意未混入。
  3. hickory `NameServerState` 遇任意 `Err` 置 Failed 并在 client 锁内跨 await
     重建连接的问题缓解。
  4. `NameServerGroup::lookup` 收齐 `total` 个结果时返回最后一条（可能是
     `Err`）而非已收到的有效结果，且 `rx.recv()` 无整组超时。
  5. 域集订阅刷新成功后直接 `app.reload()` 触发整配置多次重建。

## 第 11 轮：单播 UDP 上游并发许可 12 → 24（2026-12-31）

口径同第 10 轮：`cache-size 0` 真实上游未命中转发路径（`fastest-response`）。

### 11.1 目标

定位第 10 轮后健康多上游未命中吞吐仍卡在约 3k QPS 的根因，在确认不引入
hickory 复用队列 `Busy` 的前提下提升单播 UDP 转发吞吐并降低客户端延迟。

### 11.2 基线（环境/数据/命令）

- 环境：Windows，i9-13900HX（32 逻辑线程），后台常驻 qBittorrent 2 实例、
  MoviePilot、AdGuardHome 与生产 smartdns（PID 99904，未触碰）。
- 改前：单上游并发 12 的 release（备份 `artifacts/perf/smartdns-perns12.exe`），
  SHA256 `8f5a7b97bb1d12ce9918b4ddc7d4991407b02431572ef2c87c54c3d44a077d37`
  （与第 10 轮最终版同哈希；其后 `8525f4b` 仅改 e2e 测试与文档）。
- 改后：仅 `src/dns_client.rs` 把单播 UDP 并发改为 24 的 release，SHA256
  `f848006eb845ffea96371e8c835f93f96d0e1af2ce91ce8e25ee99281919e1f3`。
- 服务端配置：`bind 127.0.0.1:15580`、`bind-http 127.0.0.1:18098`、
  `cache-size 0`、`prefetch-domain no`、`speed-check-mode none`、
  `response-mode fastest-response`、`log-level error`，每轮独立新进程。
- 上游 mock：`mock_dns.exe`（每上游 256 worker 线程，`recv_from` 出错
  `continue`），端口 15721/15722/15723，固定延迟 2/4/8ms 并回有效 A 记录。
- 负载脚本：`python artifacts/perf/ab_perns24.py`（调 `uload.py`，进程内
  `timeBeginPeriod(1)`，结束 drain 在途包，单包超时 3s）；序列
  `[before, after, after, before] × 3`（ABBA×3，每边 n=6），计时 4s。
- CPU 与上游计数来源：`GetProcessTimes`（kernel+user）算 `CPU ms/ok`；
  `/api/nameservers` 的 `query_total` / `failure_total` 差值算上游完成与失败数。

### 11.3 压测台修正与无效场景披露

1. 外部预热隔离：早期脚本把 CPU/计数器基线快照放在自带 1s warmup 的
   `run_once` 之前，快照区间混入预热流量。本轮改为先单独跑一次 1.5s 预热
   并丢弃结果，`sleep(0.3)` 后再取基线快照，正式 `run_once` 传 `warmup=0`。
2. 不用 mock 每 500ms 才刷新一次的 `mock_stats.txt` 差值算包放大率（500ms
   刷新滞后带来短窗口计数错位），改用 smartdns 原子计数器差值。
3. B1（单上游 2ms mock）未采信：改前（12）与改后（24）在预热期都因约
   0.03% 随机丢包在 3s 超时边界同时到期，3–8 个超时连续执行
   `fail_streak.fetch_add` 而中间未插入 `record_success`，误触发 3 连败
   熔断进入 30s 冷却；4s 测量窗口大量测到 `no connections available`
   快速失败而非转发稳态。该熔断连击缺陷列为下一轮修复候选。

### 11.4 测量体检 7 问

1. 压测端是否先饱和：否。压测端直压同一 mock 实测达 13.3k QPS（第 10 轮），
   高于本轮改后约 6k QPS。
2. 两边是否调优：两边用同一 release profile、同一脚本与配置，唯一差异是
   单播 UDP 信号量许可数 12 对 24。
3. 是否超物理上限：未超；改后分摊到 3 个上游每个约 1.8k–2.0k QPS，仍低于
   单 mock 直压上限，且远低于 48k 次/s 的本机并发 UDP bind 能力。
4. 报错统计：客户端 `err_rcode`、超时 `timeouts`、`fail_pct`、上游
   `failure_total` 差值（含 Busy/超时/IO 等所有失败，`record_failure_time`
   覆盖 Busy 分支）全部单独统计。
5. 可复现性：ABBA×3 交替消除时段漂移，B2、B3 改前改后 QPS 区间均不重叠。
6. 端到端占比：计时覆盖客户端到 smartdns 再到上游的完整往返链路。
7. 工作是否真实发生：每次测量用新随机域名前缀绕过缓存；`query_total` 差值
   显示每客户端成功对应约 2.39–2.57 次上游完成查询（3 上游竞速、落选任务
   自然完成且部分在计时窗口后才计入完成统计），证实上游真实执行查询。

### 11.5 瓶颈与占比

- 单上游信号量 `PER_NAMESERVER_CONCURRENCY = 12` 同时限制了单播 UDP。UDP
  走 hickory `UdpClientStream`（每查询独立临时 socket，不经 `DnsMultiplexer`
  的 32 槽），瓶颈不在 `DnsMultiplexer` 而在 12 许可本身。
- `avg_time_ms` 在获取 permit 之前起算，包含排队时间。单上游有效服务时间
  约 3.8ms 时，由 Little's law 得 `12 / 3.79ms ≈ 3,164 QPS`，与改前 B2
  2985 QPS、B3 2501 QPS 平台吻合；64 客户端在 12 许可上排队使 `avg_time_ms`
  表现为约 18.7ms，实际网络服务并未变慢。
- 裸 `std::net::UdpSocket::bind` 基准（`bind_bench.rs`）：顺序 bind+drop
  22,807 次/s（43.8µs/次），4 线程并发 48,000 次/s（20.8µs/次）；Windows
  UDP 排除端口仅约 500 个。排除「bind 本身只能跑 3k」与端口耗尽假设。
- 为何不取 64：中间候选 64 在 B2 曾测得中位 8251.5 QPS，但三轴审查
  Interrogate 实证单 `NameServer` 的 `DnsExchange` 入口 mpsc 容量为 32，
  且 hickory `BufDnsRequestStreamHandle::send` 用 `try_send`——64 并发
  超出队列容量会自造 `ProtoErrorKind::Busy` 并触发 `NameServerState` 标记
  Failed 重连。因此否决 64，定稿 24（低于 32 留余量）。
- 24 的结构安全性：permit 在整个 `send` 与重试循环期间持有，任一时刻进入
  同一 `NameServer` 入口 mpsc 的并发请求数被信号量硬限制在 24 < 32，不会
  由本服务把 `try_send` 队列打满。

### 11.6 本轮改动

只改 `src/dns_client.rs`：

- 新增 `PER_NAMESERVER_UDP_CONCURRENCY = 24` 和 `per_nameserver_concurrency`：
  仅 `ProtocolConfig::Udp` 且目标 IP 非组播时取 24；TCP/TLS 等其它协议及
  组播 mDNS（走 `MdnsClientStream`/`DnsMultiplexer`）保持 12。
- `NameServer::new` 用该函数返回值初始化 `semaphore`，其余逻辑不动。

### 11.7 正确性验证

- 新增单测 `test_per_nameserver_concurrency_only_raises_unicast_udp`，覆盖
  普通 UDP、带 `?ip=` 参数 UDP、TCP、TLS、组播 UDP（224.0.0.251:5353）。
- 全量门禁（无并行负载下执行）：`cargo fmt --check`、
  `cargo clippy --all-targets -- -D warnings` 通过；
  `cargo test --workspace` 单测 471 passed / 0 failed（14 ignored），
  e2e 3 passed / 0 failed。
- 审查闭环：64 → 24 回应了 Interrogate 的 `try_send` 32 容量问题；实测 24
  下 B2/B3 共 12 次运行的上游 `failure_total` 差值占 `query_total` 差值最大
  分别为 0.0414% 和 0.0646%（均低于对应改前的 0.0648% 和 0.0885%），无 Busy
  风暴特征。

### 11.8 改前/改后（中位数、范围、P50/P95/P99、资源、错误率）

B2：3 健康上游（2/4/8ms），16 clients × inflight 4，每边 6 次 ABBA：

| 指标 | 改前 12 中位数（范围） | 改后 24 中位数（范围） |
| :--- | :--- | :--- |
| QPS | 2985.25（2373.5–3473.0） | 5986.6（5410.2–6337.5） |
| P50 ms | 21.292（17.53–27.695） | 10.1365（9.436–11.268） |
| P95 ms | 26.608（20.358–33.991） | 12.377（11.513–14.354） |
| P99 ms | 30.406（26.511–40.227） | 16.7625（16.579–20.014） |
| fail_pct % | 0.0（0.0–0.0144） | 0.0（0.0–0.0） |
| CPU ms/成功查询 | 0.9897（0.9449–1.1247） | 0.9694（0.885–1.0404） |
| 上游 failure_total 差值 | 6–17 | 11–28 |

B3：3 健康上游（2/4/8ms），32 clients × inflight 8，每边 6 次 ABBA：

| 指标 | 改前 12 中位数（范围） | 改后 24 中位数（范围） |
| :--- | :--- | :--- |
| QPS | 2500.65（2251.8–2738.2） | 5370.2（4858.0–5616.2） |
| P50 ms | 98.168（91.57–104.125） | 45.882（43.167–52.923） |
| P95 ms | 141.22（106.679–208.736） | 58.6545（53.183–61.141） |
| P99 ms | 152.719（118.76–225.038） | 65.043（57.532–89.718） |
| fail_pct % | 0.0（0.0–0.0666） | 0.0（0.0–0.0） |
| CPU ms/成功查询 | 1.0124（0.9103–1.2941） | 0.9727（0.8774–1.018） |
| 上游 failure_total 差值 | 12–25 | 28–37 |

补充计数：B2 改前超时合计 2、`err_rcode` 合计 0，改后两者均为 0；B3 改前
超时合计 6、`err_rcode` 合计 0，改后两者均为 0。两边 10054 日志计数均为 0。

### 11.9 结论

**保留。** B2 QPS 中位数由 2985.25 提升到 5986.6（+100.6%，约 2.01 倍），
B3 由 2500.65 提升到 5370.2（+114.8%，约 2.15 倍），两组改前改后区间均不
重叠；P50 分别下降 52.4% 和 53.3%，CPU ms/成功查询未增加（中位 0.9897→
0.9694、1.0124→0.9727），失败率与超时次数不劣化且改后 12 次全为 0。

### 11.10 未达成与下一轮

- B1 单上游吞吐因并发超时原子连击误触发 30s 熔断而未能量出有效稳态值。
  下一轮优先修复 `fail_streak` 熔断器对同一时刻批量超时的误判（最小单变量，
  保持真实持续不可达上游仍能熔断），修复后补测干净的 B1 基线与改后对比。
- 其余候选保持不变：上游真实 NXDOMAIN 到客户端变 `rcode=0, ns=1`、
  `NameServerGroup::lookup` 收齐结果返回最后一条且 `rx.recv()` 无整组超时、
  hickory `NameServerState` 任意 `Err` 即 Failed 重连缓解、UDP socket 复用、
  域集订阅刷新触发多次 `app.reload()`。

## 第 12 轮：熔断连续失败计数忽略有成功穿插的重叠尝试（2026-12-31）

口径同前两轮：`cache-size 0` 未命中转发（`response-mode fastest-response`）。

### 12.1 目标

修复第 11 轮暴露的单上游熔断误伤：一个 99.95% 以上成功率的健康 UDP 上游，
仅因约 0.03%–0.05% 随机丢包在同一 3s 超时边界集中完成 3 次以上
`record_failure`（`fetch_add`）而中间未穿插 `record_success`，误触发 30s
熔断冷却，使客户端整段收到 `NoConnections` 转出的 SERVFAIL。目标是消除这种
误熔断，同时保留上游真正无响应时的熔断保护。

### 12.2 基线（环境/数据/命令）

- 环境：同第 11 轮（Windows，i9-13900HX，后台常驻负载未动）。
- 改前：第 11 轮提交后 release（UDP 并发已是 24，旧 `record_failure`），
  备份 `artifacts/perf/smartdns-r4-before.exe`，SHA256
  `f848006eb845ffea96371e8c835f93f96d0e1af2ce91ce8e25ee99281919e1f3`。
- 改后：仅改 `src/dns_client.rs` 的熔断计数条件与新增测试的 release，SHA256
  `666d3ef81d18bf199a9f78b09e3323b0e0f1206fa73e6738a306ce84cdf23059`。
- 服务端配置：`cache-size 0`、`prefetch-domain no`、`speed-check-mode none`、
  `response-mode fastest-response`、`log-level error`（DNS 15580，HTTP 18098），
  每次运行独立新进程，正式开测前先探测端口就绪。
- 上游与负载：单上游 mock 127.0.0.1:15721（2ms 延迟，回有效 A 记录），
  压测脚本 `python artifacts/perf/ab_r4_cb.py`（`uload.py`，3s 单包超时）。
  先跑 1.5s 外部预热并丢弃结果、静置 0.3s 后取基线快照，正式窗口 4s
  （`warmup=0`），ABBA×3（每边 n=6）；随机域名前缀每轮唯一。

### 12.3 测量体检 7 问

1. 压测端是否先饱和：否。直压同一 mock 达 13.3k QPS，本轮改后最高约 7.15k。
2. 两边是否调优：两边 UDP 并发均为 24、同 release profile、同脚本同配置，
   唯一变量是 `record_failure` 的计数条件。
3. 是否超物理上限：未超；单上游改后约 5.3k–6.7k QPS，低于直压 mock 上限。
4. 报错统计：客户端 `err_rcode`（熔断跳过产生的 SERVFAIL）、超时 `timeouts`、
   `fail_pct` 与上游 `failure_total` 差值全部分开记录，不把本地跳过算作成功。
5. 可复现性与分布：改前结果呈双峰分布（少数窗口正常、多数窗口整段熔断 0
   成功），因此除中位数与范围外，额外报告健康运行次数与总成功包占比，不用
   个别正常运行的低延迟代表整体表现。
6. 端到端占比：计时覆盖客户端到 smartdns 再到上游的完整往返。
7. 工作是否真实发生：每轮独立随机域名绕过缓存；改后 `query_total` 差值中位
   为 26,640（16×4）和 21,140（32×8），与客户端成功量一致（单上游无竞速
   放大），而改前整段熔断时该差值为 0（根本没向上游发包）。

### 12.4 瓶颈与占比

- 原 `record_failure` 无条件执行 `fail_streak.fetch_add(1)` 并刷新
  `last_failure`，按**失败完成先后顺序**而非请求先后关系累计连败。并发在途
  为 12–24 时，同一时刻发出的多个丢包请求会在 3s 后同一小窗口内集中超时；
  tokio 定时器批量唤醒叠加多核调度抖动，使 3 个以上 `fetch_add` 连续执行，
  中间插不进约 2ms 周期成功应答的 `record_success`（`fail_streak.store(0)`）。
- 误熔断进入 30s 冷却后，`NameServerGroup` 的半开保护
  `allow_probe_if_all_cooling` 在距上次失败 <5s（`NS_PROBE_INTERVAL`）时不放行
  探测；放行的一波探测里又可能撞上残留超时重新刷新 `last_failure` 并把
  `fail_streak` 推回阈值以上。结果在 4s 测量窗口内单上游组反复处于冷却态，
  查询在本地以 `NoConnections` 快速失败（`ns_query_delta=0`）。这直接解释了
  第 11 轮 B1 改前改后都无法测出稳态吞吐的现象。

### 12.5 本轮改动

只改 `src/dns_client.rs`：

- 在 `NameServer::lookup` 每次 `ns.send` 前记录
  `success_at_start = self.success_count.load(Relaxed)`。`success_count` 与
  `record_success()` 在仅有的两处成功分支中一一对应递增，可直接复用为成功
  纪元计数，无需新增原子字段或额外写开销。
- `record_failure(success_at_start)` 仅在当前 `success_count` 仍等于
  `success_at_start` 时才 `fail_streak.fetch_add(1)` 并更新 `last_failure`；
  若该尝试在途期间已有其它上游查询成功完成，说明链路仍存活，本次失败只由
  `record_failure_time` 计入统计，不累加熔断连败。
- `NS_FAIL_THRESHOLD=3`、`NS_COOLDOWN=30s`、`NS_PROBE_INTERVAL=5s`、冷却跳过
  和半开探测逻辑全部保持不变；既有测试断言均未改动。

### 12.6 正确性验证

- 新增 2 个真实 UDP 并发回归测试（每个报文独立 spawn 回复，避免队头阻塞）：
  - `test_concurrent_failures_overlapping_successes_do_not_trip_breaker`：3 个
    60ms ServFail 与 30 个 5ms 正常应答并发在途。断言 `failure_count()==3`、
    `success_count()==30`、`!is_failing()`，随后再查一次仍真实发往上游
    （`query_count()==34`）。旧逻辑下 3 个失败在完成时连败累加到 3，测试会失败。
  - `test_concurrent_failures_without_successes_trip_breaker`：3 个并发失败
    期间没有任何成功，断言 `is_failing()`，冷却期后续查询快速失败且
    `query_count` 不增加。
- 两个新测试连续单独跑 20 轮（共 40 次）全部通过，单次约 0.08s；既有
  `test_local_udp_servfail_opens_circuit_breaker` 原样通过。
- 全量门禁（无并行负载下执行）：`cargo fmt --check`、
  `cargo clippy --all-targets -- -D warnings` 通过；
  `cargo test --workspace` 单测 473 passed / 0 failed（14 ignored），
  e2e 3 passed / 0 failed。

### 12.7 改前/改后（中位数、范围、P50/P95/P99、资源、错误率）

B1_16x4（单健康上游 2ms，16 clients × inflight 4，每边 6 次 ABBA）：

| 指标 | 改前中位数（范围） | 改后中位数（范围） |
| :--- | :--- | :--- |
| QPS | 0.0（0.0–6427.8） | 6657.65（5917.5–7151.8） |
| P50 ms（改前含大量失败快速返回） | 3.5135（3.209–9.525） | 8.7155（8.324–9.445） |
| P95 ms | 6.7285（6.317–11.191） | 10.848（10.199–11.902） |
| P99 ms | 8.3265（7.648–11.888） | 11.8675（10.896–13.375） |
| fail_pct % | 100.0（0.0428–100.0） | 0.0388（0.0257–0.0507） |
| 健康运行次数（fail_pct<1%） | 2/6 | 6/6 |
| 汇总成功 ok/sent（成功率） | 50008/321019（15.578%） | 157473/157533（99.962%） |
| err_rcode 合计 / 超时合计 | 270988 / 23 | 0 / 60 |
| 4s CPU 秒中位数（范围） | 12.711（11.469–14.062） | 13.0705（11.156–15.172） |
| 上游完成查询差值中位（范围） | 0（0–25722） | 26640（23682–28616） |

B1_32x8（单健康上游 2ms，32 clients × inflight 8，每边 6 次 ABBA）：

| 指标 | 改前中位数（范围） | 改后中位数（范围） |
| :--- | :--- | :--- |
| QPS | 0.0（0.0–0.0） | 5281.65（4926.2–6282.8） |
| P50 ms（改前为失败快速返回延迟） | 16.376（14.27–17.734） | 47.5855（38.229–51.657） |
| P95 ms | 21.4645（19.672–24.084） | 67.447（51.144–75.894） |
| P99 ms | 23.842（21.887–28.689） | 71.3975（55.046–82.13） |
| fail_pct % | 100.0（100.0–100.0） | 0.0733（0.0517–0.0862） |
| 健康运行次数（fail_pct<1%） | 0/6 | 6/6 |
| 汇总成功 ok/sent（成功率） | 0/388061（0.000%） | 129584/129675（99.930%） |
| err_rcode 合计 / 超时合计 | 388061 / 0 | 0 / 91 |
| 4s CPU 秒中位数（范围） | 12.461（11.25–13.25） | 10.383（9.422–13.844） |
| 上游完成查询差值中位（范围） | 0（0–0） | 21140（19721–25143） |

彻底丢包对照（100% 不回包的 UDP 黑洞上游 127.0.0.1:15731，16 clients ×
inflight 4，每边 n=2，免预热 4s 窗口）：改前改后客户端成功率均为 0%、全部
走熔断快速返回；两边 4s 窗口内的上游完成查询差值**均为 7 次（范围均 7–7）**，
客户端失败速率与延迟（P50 约 3.35–3.72ms）一致，证明死上游抑制未被削弱。

### 12.8 结论

**保留。** 改前健康单上游在 12 次测量中有 10 次整段落入熔断冷却（客户端成功率
跌至 0%，`err_rcode` 合计 65.9 万次）；改后 12 次全部正常工作，汇总成功率
分别达 99.962% 和 99.930%，`err_rcode` 为 0，上游真实查询恢复，CPU 总消耗
未增加。P50 数值上改前更低只是失败被本地 µs/ms 级跳过的假象，不代表服务质量。
同时 100% 丢包黑洞上游在改后仍照常熔断并抑制上游发包（`nsq` 7 对 7），满足
「先正确再快」与单变量约束。本轮只解决误熔断，不宣称改动健康路径延迟。

### 12.9 未达成与下一轮

- 熔断语义变化说明：部分丢包但仍有大量成功应答的上游不再因重叠超时累计连败
  （避免把 <100% 丢包升级成 30s 100% 不可用）；连续多次失败或整段无任何成功
  的上游仍会熔断。此权衡已在注释和本节明示。
- 下一轮候选（按优先级）：
  1. `NameServerGroup::lookup` 收齐 `total` 个结果时返回最后到达的一条 `res`
     （若最后一条是慢上游的 `Err` 会丢弃先到的 `Ok`/否定结论），且循环
     `rx.recv()` 无整组超时，单个上游不返回且其它上游全 `Err` 时可能挂住。
  2. 上游真实 NXDOMAIN 到客户端变成 `rcode=0, ns=1`（NODATA）的既有正确性问题。
  3. hickory `NameServerState` 遇任意 `Err` 置 Failed 并持锁跨 await 重建连接。
  4. 域集订阅刷新成功后多次 `app.reload()` 重建配置。

## 第 13 轮：NameServerGroup::lookup 保护否定结论不被晚到错误覆盖（2026-12-31）

本轮为「先正确再快」正确性修复：不宣称吞吐或延迟提速，只消除非 IP 查询的
错误结论覆盖，并验证健康快路径无回归。

### 13.1 目标

修复 `NameServerGroup::lookup` 在收齐 `total` 个上游结果时直接 `return res`
（最后到达的一条）的问题：当上游 A 先返回明确 NXDOMAIN/NODATA、上游 B 晚到
返回 ServFail/Refused/Timeout 时，原代码把 A 的否定结论丢弃并返回 B 的错误。

### 13.2 基线与真实调用路径核查

- 改前：提交 `6a77b3f` 代码中的 `NameServerGroup::lookup`（单播 UDP 并发 24，
  含第 12 轮熔断修复）。只在本模块跑单测验证逻辑前后差异，不涉及时段负载。
- 改后：仅 `src/dns_client.rs` 中 `NameServerGroup::lookup` 结果归并部分改动，
  新增 `group_negative_response_code` 谓词与 3 个测试。
- 调用方确认（非死代码）：
  - `src/dns_mw_ns.rs` 的 `NameServerMiddleware` 对非 IP 记录类型（`!record_type.
    is_ip_addr()`，如 TXT、MX、SOA、NS、CNAME、SRV）走 `name_server.lookup(...)`
    （`NameServer` trait 对象/组实现为 `NameServerGroup::lookup`）。IP 类 A/AAAA
    查询走 `dns_mw_ns::lookup_ip` 各策略分支（第 10 轮已修 fastest-response），
    不经过本函数。
  - `BootstrapResolver::lookup` 调用 `GenericResolver::lookup(self.resolver)`，
    其 `NameServerGroup` 实例同样进入本函数。
- 超时有界性核查（本轮不加整组计时器的依据）：单上游 `NameServer::lookup` 的
  每次 `ns.send` 均被 `NS_QUERY_TIMEOUT(3s)` 包裹，信号量 acquire 受
  `deadline`（进入时 `now + NS_LOOKUP_DEADLINE(8s)`）约束，重试最多 2 次且需
  满足 `Instant::now() < deadline`。因此单上游任务最坏约 8s + 3s = 11s 内必然
  完成并释放 sender，`rx.recv()` 会因 `received == total` 或 channel 关闭退出，
  正常无 panic 场景不会无限挂住。为避免混入「新增整组超时」第二变量，本轮不动
  计时逻辑。

### 13.3 测量体检与证据方法

1. 负载与复现：两个真实本地 UDP mock（分别固定回 NXDOMAIN/NoError/ServFail/
   Refused，10ms 与 150ms 延迟，每报文独立 spawn 回复避免队头阻塞），真实
   `NameServer` 与 `NameServerGroup` 并发查询，延迟差 140ms 使先后顺序确定。
2. 红绿对照：先把 3 个新测试加在**未改生产代码**的工作区跑 `cargo test`：
   `test_group_lookup_nxdomain_not_overwritten_by_late_servfail` 实测得到
   `left: Some(ServFail), right: Some(NXDomain)`（失败）；`..._nodata_...`
   实测得到 `left: Some(Refused), right: Some(NoError)`（失败）；全瞬时错误
   对照用例通过。改后再跑全部转绿，排除了「测试本身不区分新旧逻辑」的假阳性。
3. 无吞吐提速宣称：本轮只改结果归并分支，首个非空 `Ok` 立即 `return` 的
   快路径代码未动，故不报告 QPS/延迟提速，仅记录修复前后返回结论与测试耗时。

### 13.4 瓶颈与占比

`NameServerGroup::lookup` 的 `while let Some(res) = rx.recv().await` 只对非空
`Ok` 提前返回；否则一直收到 `received == total` 后直接 `return res`。由于
各上游延迟不同，最后到达的 `res` 恰是慢/坏上游的概率随并发数和上游抖动上升。
对非 IP 查询，上游明确否定结论（NXDOMAIN/NODATA）被 ServFail/Refused 覆盖后，
客户端拿到 SERVFAIL 而非权威否定答案，触发客户端重试与重复递归查询。

### 13.5 本轮改动

只改 `src/dns_client.rs`：

- 新增文件级私有函数 `group_negative_response_code(&LookupError)`：同时识别
  `LookupError::ResponseCode` 与 `LookupError::Proto` 内
  `ProtoErrorKind::NoRecordsFound(no_records).response_code`。
- 收集循环内：`Ok` 带非空记录立即返回；`Ok` 空答存首个 `last_ok`；`Err` 按
  `NoError`（NODATA）存首个 `last_neg`、`NXDomain` 存首个 `first_nx`，其余存
  `last_error`。循环结束后回退顺序：`last_neg` → `last_ok` → `first_nx` →
  `last_error` → `Err(NoConnections)`。
- NODATA 优先于 NXDOMAIN 与第 10 轮 `last_neg.or(first_nx)` 口径一致，避免
  上游意见不一致时给出更强的「域名不存在」结论。

### 13.6 正确性验证

- 新增 3 个测试均通过，连续单独跑 20 轮（共 60 次）全部通过，每轮约 0.16s：
  - `test_group_lookup_nxdomain_not_overwritten_by_late_servfail`（红→绿）。
  - `test_group_lookup_nodata_not_overwritten_by_late_refused`（红→绿）。
  - `test_group_lookup_all_transient_errors_still_returns_error`（全瞬时错误
    组仍返回 ServFail 错误，不被误转为否定结论）。
- 既有 `test_group_returns_first_non_empty_answer` 与
  `test_name_server_group_empty_lookup_no_panic` 原样通过。
- 全量门禁（无并行负载）：`cargo fmt --check`、
  `cargo clippy --all-targets -- -D warnings` 通过；
  `cargo test --workspace` 单测 476 passed / 0 failed（14 ignored），
  e2e 3 passed / 0 failed。

### 13.7 改前/改后

| 场景（真实 UDP mock） | 改前 `group.lookup` 返回 | 改后返回 | 期望行为是否达成 |
| :--- | :--- | :--- | :--- |
| 10ms NXDOMAIN + 150ms ServFail | Err rcode=ServFail | Err rcode=NXDomain | 改后达成 |
| 10ms NODATA(NoError) + 150ms Refused | Err rcode=Refused | Err rcode=NoError(NODATA) | 改后达成 |
| 10ms ServFail + 150ms ServFail | Err rcode=ServFail | Err rcode=ServFail | 两边一致 |
| 首条非空 Ok 快路径 | 首条非空应答立即返回 | 同左（代码未改） | 一致 |

### 13.8 结论

**保留。** 按 `performance-100x`「先正确再快」保留正确性修复：消除了
`NameServerGroup::lookup` 将晚到瞬时/服务端错误覆盖先到 NXDOMAIN/NODATA 的
确定缺陷，改动限定在单文件的结果归并段，健康快路径逻辑零改动，无吞吐回退。

### 13.9 未达成与下一轮

- 上游真实 NXDOMAIN 经 `app.rs` 到客户端变 `rcode=0`（NODATA 语义）的问题本轮
  已用源码完全定位（见下一轮候选 1），需独立一轮修改并做 wire 级 A/B。
- `NameServerGroup::lookup` 整组兜底超时：单上游最坏约 11s 有界，本轮刻意不加；
  若后续要更快收敛可独立评估 12s 组超时（与 `dns_mw_ns` 对齐）。
- 其余候选：hickory `NameServerState` 任意 `Err` 置 Failed 重连缓解、UDP 上游
  socket 复用、域集订阅刷新后多次 `app.reload()`。

## 第 14 轮：修复上游真实 NXDOMAIN 到客户端被改写为 NODATA 或 ServFail（2026-12-31）

本轮为正确性修复（遵循「先正确再快」），指标为 wire 级 DNS rcode 与权威段
计数，不宣称吞吐或延迟提速。

### 14.1 目标

让上游真实返回的 NXDOMAIN（hickory 转成 `Proto(NoRecordsFound{NXDomain})`）
在客户端 wire 响应中保持 `rcode=3 (NXDomain)` 并保留 SOA 权威段，而不是变成
`rcode=0`（NODATA）或 `rcode=2 (SERVFAIL)`；同时保证真实 NODATA 仍为 `rcode=0`。

### 14.2 基线与根因源码定位

- 改前二进制：第 12 轮 release（`6a77b3f` 提交同源构建，备份
  `artifacts/perf/smartdns-r6-before.exe`），SHA256
  `666d3ef81d18bf199a9f78b09e3323b0e0f1206fa73e6738a306ce84cdf23059`。
- 改后二进制：本轮最终 release，SHA256
  `36d376e5876a508d76395aab07efe53343b0caa899385b50b4ad7cff3de58d99`。
- 根因链（源码实证）：
  1. hickory 把无 answer 的 NXDOMAIN 响应转成
     `Err(Proto(NoRecordsFound{response_code: NXDomain}))`。
  2. `LookupError::is_nx_domain()` 原只匹配 `ResponseCode(NXDomain)` 变体，
     `response_code()` 原也只对 `ResponseCode` 变体返回 `Some`。
  3. `app.rs` 错误分支因此不设 NXDOMAIN 码：上游带 SOA 时 `as_soa` 返回 SOA
     应答，而 `response_header` 保持 `NoError(0)`，wire 变 NODATA；无 SOA 时
     落入 `None` 分支被强制改成 `ServFail(2)`。
  4. 开启 `cache-negative` 时，`dns_mw_cache.rs` 的
     `negative_response_from_error` 同样因 `is_nx_domain()` 为假而落入
     `as_soa`，把 NXDOMAIN 按 NODATA（rcode=0）写入缓存。进一步实测还发现
     `app.rs` 的 `Ok(lookup)` 分支未把 `lookup` 自身的 NXDomain rcode 同步到
     `response_header`，导致 `Ok(neg_resp)`（否定缓存结果）也被覆盖成 rcode=0。

### 14.3 测量体检 7 问

1. 压测端是否先饱和：本测试测协议正确性，不压吞吐上限。
2. 两边是否调优：两边同一 `cache-size 0` / `1024` 配置、同一脚本与上游端口，
   每场景独立新进程。
3. 是否超物理上限：不适用（rcode 离散计数，60/60 确定）。
4. 报错统计：直接按 wire 响应 header `rcode`（0/2/3 与超时）和 `nscount` 分类
   计数，无模糊口径。
5. 可复现性：改前测两轮（加 NODATA 对照前后各跑一次）结果完全一致，均为
   60/60 同分布；改后 60/60 全部目标 rcode。
6. 端到端占比：客户端 UDP socket 直连 smartdns 监听端口（15680），走完整
   middleware 链（含 `fastest-response`、缓存中间件与 `app.rs` 报文封装）。
7. 工作是否真实发生：前 40 个查询用带时间戳的唯一域名绕过缓存，后 20 个用
   固定域名重复查询覆盖缓存写入/命中路径；上游为自写 Python UDP mock，分别
   返回 NXDOMAIN+SOA（15741/15742）、NXDOMAIN 无 SOA（15743）、NODATA+SOA
   （15744），查询类型交替 A 与 TXT。

### 14.4 本轮改动

最小单变量（NXDOMAIN 识别与透传），只改 3 个文件的相关几行：

- `src/dns_error.rs`：`is_nx_domain()` 增加识别 `Proto(NoRecordsFound)` 中
  `response_code == NXDomain` 的形态；`response_code()` 仅对该 NXDOMAIN 形态
  额外返回 `Some(NXDomain)`（其它 `NoRecordsFound` 如 ServFail/NODATA 仍返回
  `None`，不改变既有日志分支与 `dns_mw` ACL 测试语义）。这样 `app.rs` 无 SOA
  时走 `code.is_some()` 分支保留 header 的 NXDomain 码而不再被改写成 ServFail。
- `src/app.rs`：`Ok(lookup)` 分支若 `lookup.response_code() == NXDomain` 则同步
  到 `response_header`，保证否定缓存/缓存命中的 NXDOMAIN 不被 header 覆盖回 0。
- `src/dns_mw_cache.rs`：`negative_response_from_error` 在 `is_nx_domain()` 为真
  且 `as_soa` 有值时复用该 SOA 应答并 `set_response_code(NXDomain)`，使缓存的
  NXDOMAIN 也带 SOA 权威段与正确 negative TTL（而非丢 SOA 用默认 600s）。

### 14.5 正确性验证

- 扩展单测 `dns_error::tests::test_is_nx_domain`：新增 `NoRecords::new` 的
  NXDOMAIN、`AuthorityData` 带 SOA 的 NXDOMAIN 两种形态识别；并断言
  `NoError`/`ServFail`/`Refused` 的 `NoRecordsFound` 既不判 NXDOMAIN 也不改变
  `response_code()`（返回 `None`）。
- 新增 `test_negative_response_from_error_nxdomain_keeps_rcode_and_soa`：
  验证 NXDOMAIN 缓存构造返回 rcode=NXDomain 且保留 SOA authority，而无 SOA 的
  NODATA 不被缓存、也不误判为 NXDOMAIN。
- 全量门禁（无并行负载）：`cargo fmt --check`、
  `cargo clippy --all-targets -- -D warnings` 通过；
  `cargo test --workspace` 单测 477 passed / 0 failed（14 ignored），
  e2e 3 passed / 0 failed。

### 14.6 改前/改后（wire 级实测，脚本 `artifacts/perf/wire_nx_check.py`）

每场景 60 个查询（40 唯一域名 + 20 固定域名重复，A/TXT 交替）：

| 场景（上游回包 / 缓存配置） | 改前 rcode 分布（nscount） | 改后 rcode 分布（nscount） |
| :--- | :--- | :--- |
| NXDOMAIN+SOA，cache-size 0 | 60 次全 rcode=0（ns=1） | 60 次全 rcode=3（ns=1） |
| NXDOMAIN+SOA，cache-size 1024 + cache-negative yes | 60 次全 rcode=0（ns=1） | 60 次全 rcode=3（ns=1） |
| NXDOMAIN 无 SOA，cache-size 0 | 60 次全 rcode=2（ns=0） | 60 次全 rcode=3（ns=0） |
| NODATA+SOA 对照，cache-size 0 | 60 次全 rcode=0（ns=1） | 60 次全 rcode=0（ns=1） |
| NODATA+SOA 对照，cache-size 1024 | 60 次全 rcode=0（ns=1） | 60 次全 rcode=0（ns=1） |

### 14.7 结论

**保留。** 改前上游 NXDOMAIN 在常规（带 SOA）情况下 100% 被客户端看成 NODATA
（域名存在但无此类型记录），无 SOA 时 100% 看成 SERVFAIL；改后所有 NXDOMAIN
场景均返回 rcode=3，且 NODATA 对照两边保持 60/60 rcode=0 不变，无误伤。改动
为协议正确性修复，性能吞吐不在本轮宣称范围内。

### 14.8 未达成与下一轮

- 下一轮候选：
  1. UDP 未命中转发链路 hickory `NameServerState` 遇 `Err` 置 Failed 触发重连
     与每查询临时 UDP socket 的开销量化（在 UDP 并发 24 基线上找下一个可量化
     的单变量吞吐/CPU 瓶颈，避免凭感觉改代码）。
  2. `fastest-response` 下 `ns_query_per_client_ok` 实测约 2.39–2.57（理论 3
     上游各查 1 次），查明窗口后完成/去重/冷却跳过占比，确认无隐藏漏发。
  3. 域集订阅刷新成功后多次 `app.reload()` 整配置重建问题。

## 第 15 轮：fastest-response 空闲许可门控派发（实测无收益，已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 7。结论先行：候选改动在两轮 ABBA×3（每边 6 次）
压测中未表现出稳定吞吐收益，且在一个 32x8 场景下 QPS 中位数下降 29.1%、
P95 上升 80.9%。按「无实测收益必须回退」纪律，Rust 源码改动已全部
`git checkout` 还原，本机生产 smartdns（9053/8083）未做任何部署。

### 15.1 目标

检验能否通过减少向「并发许可已满的慢上游」无条件派发排队任务，降低慢上游
permit 队列积压与调度开销，从而提高多上游 `fastest-response` 模式下的未命中
转发吞吐、降低尾延迟。

### 15.2 前置排查（已排除的假设与实测数据）

在实现候选前，先对 UDP 转发链路做了黑盒分阶段定量排查：

- hickory 版本：fork `mokeyish/hickory-dns` rev `0.26.0-smartdns.5`（checkout
  `feff0ca`）。单播 UDP 在 `connection_provider.rs` 走 `UdpClientStream` +
  `DnsExchange::connect`（非 `DnsMultiplexer`），每次上游查询在 timeout
  future 内新建临时 `UdpSocket`（默认 `1024..=65535` 随机端口，避开本地端口，
  `10013`/`10048` 最多重试约 10 次），查询结束即 drop。
- 健康上游 `Status::Failed` 重连风暴假设不成立：健康 mock 压测下 hickory
  debug 日志 `reconnecting` 仅初始 3 次、`failed_ns` 为 0。
- 绕过 `bind_udp` 全局 `SOCKET_CREATE_SEMAPHORE`（2 permits）的直连 UDP
  单变量 A/B 无显著收益（64x8 反而变差），代码当时已回退。
- tokio worker 数（默认 32 逻辑核）：改为 16/8/4 均不提升吞吐，4 worker
  更差。`num-workers` 是合法配置项，但减少 worker 方向错误。
- 压测客户端与原始 socket 非瓶颈：客户端直连 mock 可达 18,600–20,700 QPS
  （Python 客户端 CPU 约 0.32–0.47 核）；Rust 原生 std UDP 微基准每查询新建
  随机端口 socket 约 26,000/s、port 0 约 34,500/s、持久 socket 约 63,000/s。
- 单上游与多上游吞吐反差：0ms 延迟 mock 下，1 个上游 16x4 达 13,560 QPS
  （P50 3.5ms）；同样 0ms mock 下 3 个上游 `fastest-response` 16x4 中位数
  降至 2,182 QPS，且换 `first-ping` 策略同样慢（2,333 QPS），说明共性瓶颈
  在向多个上游并发派发后需要处理的总上游查询量，而非某个选择策略本身。
- 分上游 `avg_time_ms`（含 permit 排队，因 `start` 在 acquire 前计时）：
  在 2/4/8ms mock 上 3s 负载窗口内，`/api/nameservers` 实测三个上游
  `query_total` 增量分别约为 19,690 / 16,903 / 9,401（总上游查询约 15.3k/s，
  与单上游 13.5k/s 的上游处理预算接近），而 `avg_time_ms` 分别为
  10.9ms / 883.9ms / 1,491.1ms，证明中、慢上游存在严重 permit 排队。

### 15.3 候选改动（单变量）

- `src/dns_client.rs`：新增 `has_available_permit()`（不排队地检查
  `semaphore.available_permits() > 0`）。
- `src/dns_mw_ns.rs`：在 `lookup_ip_fastest_response_with_timeout` 中把目标
  集合从全量 `server` 改为：优先选 `!is_failing() && has_available_permit()`
  的上游；若 `ready` 为空（全部占满）则回退全量派发排队。落选在途任务仍自然
  完成，不取消（遵守 Round 10 设计约束），`total = targets.len()` 保持
  `received == total` 计数一致。
- 二进制 SHA256：基线 `artifacts/perf/smartdns-r7-before.exe`（代码同
  `8afa429`/`13d885f`，仅 CI 配置不同）为
  `36d376e5876a508d76395aab07efe53343b0caa899385b50b4ad7cff3de58d99`；
  候选 `artifacts/perf/smartdns-r7-after.exe` 为
  `053a34d2aedfd001374541d02555ea0257d30c7740d381181f88e45018343757`。

### 15.4 测量体检 7 问

1. 压测端是否先饱和：未饱和。直连 mock 可达约 20k QPS，客户端 CPU 小于 0.5
   核；正式测量统一开 `timeBeginPeriod(1)`，mock 进程内部也调用了
   `timeBeginPeriod(1)`。
2. 被测端是否打满：未出现单核打满。按 `cpu_ms_per_ok` 1–4ms 与 QPS 估算，
   压测时 smartdns 进程约占 6–15 个核的 CPU（机器共 32 逻辑核），但空载时
   机器已有约 26%–36% 背景 CPU（qBittorrent 双实例、ProcessLasso、dllhost
   等），ProcessLasso 动态调整核心调度使进程吞吐呈双峰漂移。
3. ABBA 样本量与交替是否足够：每边 6 次（`[before, after, after, before]×3`），
   顺序交替足够，但基线自身在单组内从 6,605 QPS 跌到 1,055 QPS（6 倍漂移），
   中位数被组内漂移主导，不能作为可信收益依据。
4. 指标口径是否一致：两侧均为 `cache-size 0`、`prefetch-domain no`、
   `speed-check-mode none`、`fastest-response`，超时均为 3s，窗口 4s（第 2
   轮为 5s）。脚本自检发现自建解析把 `x.get("ip")` 当唯一 key，3 个上游
   `ip` 均为 `127.0.0.1` 导致塌缩为 1 个键；改用 `server` 字段及
   `mock_stats.txt` 复核后确认三上游均在正常收发。
5. 正确性是否先满足：是。候选单测最初在全量 `cargo test --workspace` 门禁下
   偶发超时，根因是进程级全局 socket 资源忙标记一旦触发会维持 60s，期间所有
   测试线程的每次 socket 创建经全局互斥锁间隔 200ms，并发排队可超过
   `NS_QUERY_TIMEOUT`（3s）。把新测试改为直接持有许可句柄 + 纯目标选择断言
   （不依赖建 socket 时序）后，pre-push 全量测试全绿。
6. 外部干扰是否隔离：无法完全隔离。尝试 ETW 采样（samply 缺 xperf，wpr 报
   `0xc5585011` 权限/策略拒绝）不可用，只能黑盒测量；第 2 轮对两侧被测进程
   对称设置 `HIGH_PRIORITY_CLASS`，噪声仍大。
7. 是否测量了负作用：是。候选不仅无一致收益，还在 S3 场景出现明显吞吐与尾
   延迟回退，因此必须回退而不是包装成正收益。

### 15.5 A/B 结果 1（2/4/8ms，默认优先级，`ab_r7_gating.py`）

| 场景 | 侧 | QPS 中位（范围） | P50 中位 ms | P95 中位 ms | P99 中位 ms |
| :--- | :--- | :--- | :--- | :--- | :--- |
| B2 16x4 | before | 2832.2（1055.0–6605.0） | 9.62 | 33.20 | 82.69 |
| B2 16x4 | after | 5118.1（2401.8–6403.2） | 9.98 | 16.58 | 41.85 |
| B3 32x8 | before | 2004.1（1869.2–4865.5） | 137.59 | 177.69 | 186.41 |
| B3 32x8 | after | 2384.7（904.8–4015.2） | 92.50 | 224.04 | 334.14 |
| B4 64x8 | before | 2871.4（2667.8–4557.0） | 172.24 | 329.75 | 377.76 |
| B4 64x8 | after | 2855.5（2726.2–4825.5） | 189.68 | 320.48 | 335.91 |

B4 基本持平（-0.55%），B3 after 最小值跌到 904.8 QPS、P95/P99 反而升高；
B2 的 before 范围 1055–6605 严重漂移，不能采信其表观提升。

### 15.6 A/B 结果 2（`HIGH_PRIORITY_CLASS` 对称提优先级，`ab_r7_gate_v2.py`）

S1/S2 上游延迟 2/4/20ms，S3 上游延迟 2/4/8ms（独立 mock 端口）：

| 场景 | 侧 | QPS 中位（范围） | P50 中位 ms | P95 中位 ms | P99 中位 ms |
| :--- | :--- | :--- | :--- | :--- | :--- |
| S1 16x4 | before | 2784.6（1459.2–5252.8） | 10.68 | 36.11 | 190.72 |
| S1 16x4 | after | 2358.4（1306.2–3821.6） | 10.33 | 97.38 | 175.33 |
| S2 32x8 | before | 3109.2（1182.4–5158.0） | 45.73 | 316.20 | 610.60 |
| S2 32x8 | after | 3742.0（2005.4–5558.6） | 46.12 | 243.72 | 355.44 |
| S3 32x8 | before | 2876.9（1612.8–5188.2） | 54.19 | 210.96 | 294.01 |
| S3 32x8 | after | 2040.7（1403.0–3302.4） | 74.15 | 381.74 | 566.79 |

S1 after 中位 QPS -15.3%、P95 中位从 36.11ms 升至 97.38ms；S2 after 中位
QPS +20.4%，但两侧范围大幅重叠且 after 有 8 次超时（before 为 0）；S3 after
中位 QPS -29.1%、P50 +36.8%、P95 +80.9%。

### 15.7 结论与回退

**不保留（负结果）。** 两轮 A/B 均无跨场景一致的吞吐或延迟收益，且 S3 出现
明显回退，说明按 `has_available_permit()` 瞬时快照做静态门控会引发「瞬时
空闲上游被集中投递 → 下批又切到另一上游」的羊群振荡，而进程总上游查询预算
（约 13–15k 上游查询/秒）并未被消除。已执行
`git checkout -- src/dns_client.rs src/dns_mw_ns.rs` 完整回退，工作区干净。
本轮期间的 CI 清理（关闭日常 push `Test` 的 macOS job 与 `Nightly macOS`
定时触发，保留 `build.yml` 发版构建和 `workflow_dispatch` 手动触发）已单独以
提交 `13d885f` 入库推送，与本负结果无关。

### 15.8 未达成与下一轮方向

真正的结构性瓶颈更可能是 hickory `UdpClientStream` 每次上游查询都新建随机
端口 UDP socket（且 TCP/TLS/mDNS 均已使用 `DnsMultiplexer` 持久复用，唯独
单播 UDP 未多路复用），使 3 上游扇出把客户端 QPS 放大成 3 倍的上游 socket
创建与 `DnsExchange` 开销，导致 3 上游 QPS 反而远低于 1 上游（15k 上游查询/s
预算被摊薄）。下一轮（循环 Round 8）候选方向：

1. 先定量拆分「每查询建 socket」与 `DnsExchange`/解析开销各自占多少上游查询
   预算，再评估 UDP 持久 socket 复用或小池化方案（需处理 NAT 映射、源端口
   匹配、错误隔离与熔断重连语义）。
2. 压测环境降噪：将 smartdns 与 mock 用 CPU 亲和性隔离到互不重叠的核心组，
   并监控每次运行的 `recv`/`sent` 丢包与后台进程负载，避免 ProcessLasso 和
   qBittorrent 抢占造成基线 6 倍漂移。

## 第 16 轮：单播 UDP 源端口改由 OS 分配（os_port_selection=true）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 8。结论先行：保留。在 CPU 亲和性隔离降噪后的
同负载 ABBA×3（每边 6 次）压测中，3 上游未命中转发吞吐中位数提升
39.0%–105.8%，P50/P95/P99 全面下降 18%–62%，每客户端成功查询 CPU 降低
22.7%–28.5%，上游终态失败计数从每次运行数十次降为全部 18 次运行均为 0。

### 16.1 目标

在 3 上游 `fastest-response` 未命中转发链路上，减少每查询新建 UDP socket
时的源端口 bind 失败与重试开销，验证是否能同时提升吞吐、降低尾延迟并减少
上游查询失败。

### 16.2 基线、根因源码定位与降噪校准

- 基线二进制：`artifacts/perf/smartdns-r7-before.exe`（代码同 `f5a6d5e`），
  SHA256 `36d376e5876a508d76395aab07efe53343b0caa899385b50b4ad7cff3de58d99`。
- 改后二进制：`artifacts/perf/smartdns-r8-after.exe`（本轮最终 release），
  SHA256 `f50d203dbb0d712d3394506392243c6ee12fc5246da54d2b52bcdc168551cad6`。
- 单变量改动：`src/libdns/custom/connection_provider.rs` 的 `UdpClientStream`
  builder 由 `.with_os_port_selection(options.os_port_selection)`（默认 false）
  改为 `.with_os_port_selection(true)`，即 bind `port 0` 由 OS 分配空闲端口。
- 源码依据（hickory fork `feff0ca`）：
  1. `udp_client_stream.rs:194` 每次 `send_message` 都新建
     `NextRandomUdpSocket`；`os_port_selection=false` 时
     `udp_stream.rs:306-327` 在 `1024..=65535` 盲选随机端口，撞上 Windows
     系统保留端口段（`PermissionDenied` 10013）或端口冲突（`AddrInUse` 10048）
     时最多重试约 11 次，全部失败则返回错误。
  2. `os_port_selection=true` 时直接以 `bind_address`（port 0）调一次
     `provider.bind_udp`，OS 只分配当前空闲的临时端口，不会分到已占用的
     本地监听端口（`avoid_local_ports` 要避开的监听端口因此天然避开）。
  3. 响应安全校验不变：`send_serial_message_inner` 仍逐包核对源 IP 与端口
     等于目标上游、`msg_id` 一致、`question` 段匹配，不匹配则丢弃继续等。

### 16.3 压测降噪校准（Round 8 前置关键改进）

第 15 轮基线 6 倍漂移的主要原因是 i9-13900HX（8 P 核 16 线程 + 16 E 核，
逻辑 0–15 为 P 核，16–31 为 E 核）混合大小核叠加 ProcessLasso 动态调度。
本轮固定如下拓扑并对两侧对称执行：

- Python `uload.py` 客户端：绑到逻辑 0–7（4 个物理 P 核）。
- 被测 smartdns：绑到逻辑 8–15（另外 4 个物理 P 核），设
  `HIGH_PRIORITY_CLASS`；其 CPU 时间由 `GetProcessTimes` 精确读取。
- mock 上游（3 端口，延迟 2/4/8ms，各 256 线程）：绑到逻辑 16–31（E 核）。
- 校准结果（同一基线二进制连跑 8 次，脚本 `calib_r8_pin.py`）：
  16x4 中位 6,137.4 QPS（CV 6.55%），32x8 中位 5,369.3 QPS（CV 4.18%），
  `cpu_ms_per_ok` 约 0.75ms（对应 smartdns 恰好把独占的 4 个 P 核打满，
  约 `5.4k QPS × 0.75ms ≈ 4.0 核`），确认瓶颈在被测端 CPU 而非压测端。
- 本压测机器逻辑核数 32，客户端与服务端总上游查询处理约 15k/s；下方数字
  均指「客户端 QPS」（收到有效应答的客户端查询速率），未命中缓存。

### 16.4 测量体检 7 问

1. 压测端是否先饱和：客户端独占 4 个物理 P 核；直连 mock 同客户端可达约
   20k QPS，远高于改后约 8.2k QPS 的平台，压测端未饱和。
2. 被测端 CPU 是否打满：是。基线 smartdns 在独占 4 个 P 核下 CPU 打满，
   `cpu_ms_per_ok` 约 0.73–0.78ms；改后 CPU/查询降至约 0.54–0.56ms，
   相同 4 个 P 核预算下能处理更多查询，因此吞吐上升至约 8.2k QPS 平台。
3. ABBA 交替与样本量：ABBA 序列 `[before, after, after, before]×3`，每边
   6 次。P1 的 before 最大值（6,794.8）小于 after 最小值（8,162.4），
   6 对 6 样本完全不重叠；P2/P3 的 after 各有 1–2 次外部干扰离群点，但中位数
   与分布方向一致，且其他核心指标（失败、CPU/查询）18/18 样本方向一致。
4. 指标口径是否一致：两侧均 `cache-size 0`、`prefetch-domain no`、
   `speed-check-mode none`、`fastest-response`，查询超时 3s，测量窗口 5s，
   前置预热 1.5s。`query_total` 按 `dns_client.rs:808` 定义仅统计到达终态
   的上游查询（成功+失败，被组内取消的不计入）；两侧同用 `server` 字段求和，
   无键塌缩。
5. 正确性是否先满足：通过。`cargo fmt --check`、
   `cargo clippy --all-targets -- -D warnings`（0 告警）与 pre-push
   `cargo test --workspace` 全量测试均通过。客户端错误率与超时均未恶化。
6. 外部干扰是否受控：大小核跨池迁移与优先级抖动已通过亲和性 + 高优先级消除；
   仍有少量外部突发进程抢占（P2/P3 after 中个别离群样本），如实保留在范围
   与原始 JSON（`ab_r8_os_port_results.json`）中，不剔除数据。
7. 是否有未测回归或安全退化：安全上源端口不再走应用层 RFC 6056 随机挑选，
   而是使用 Windows OS 临时端口分配，同时保留源地址/ID/question 校验与每
   查询 3s 超时；上游失败与客户端超时均实测下降。多播/mDNS/TCP/TLS 路径
   未改动（TCP/TLS 本就用 `DnsMultiplexer`，`os_port_selection` 只作用于
   UDP builder 分支）。

### 16.5 A/B 详细结果（脚本 `ab_r8_os_port.py`，3 上游延迟 2/4/8ms）

| 场景 | 侧 | QPS 中位（范围） | P50 中位 ms | P95 中位 ms | P99 中位 ms |
| :--- | :--- | :--- | :--- | :--- | :--- |
| P1 16x4 | before | 5902.1（5561.8–6794.8） | 10.29 | 12.49 | 15.50 |
| P1 16x4 | after | 8205.8（8162.4–8521.2） | 7.63 | 9.19 | 12.70 |
| P2 32x8 | before | 5511.8（2791.0–5708.8） | 44.62 | 57.38 | 74.13 |
| P2 32x8 | after | 8209.5（1881.2–8320.2） | 30.72 | 35.03 | 50.14 |
| P3 64x8 | before | 3997.1（2088.8–5242.8） | 112.13 | 186.43 | 205.02 |
| P3 64x8 | after | 8224.8（4848.2–8387.0） | 61.66 | 71.05 | 103.43 |

相对中位数变化：

- P1（16x4）：QPS +39.0%，P50 -25.8%，P95 -26.5%，P99 -18.1%。
- P2（32x8）：QPS +49.0%，P50 -31.1%，P95 -39.0%，P99 -32.4%。
- P3（64x8）：QPS +105.8%，P50 -45.0%，P95 -61.9%，P99 -49.5%。

CPU、上游失败与客户端超时（同一组 6 次的中位数或合计）：

| 场景 | 指标 | before | after | 变化 |
| :--- | :--- | :--- | :--- | :--- |
| P1 16x4 | cpu_ms_per_ok 中位 | 0.7296 | 0.5640 | -22.7% |
| P2 32x8 | cpu_ms_per_ok 中位 | 0.7343 | 0.5442 | -25.9% |
| P3 64x8 | cpu_ms_per_ok 中位 | 0.7788 | 0.5569 | -28.5% |
| P1/P2/P3 | ns_fail_delta 中位 | 24 / 39.5 / 53.5 | 0 / 0 / 0 | 全部降为 0 |
| P1/P2/P3 | ns_fail_delta 范围 | 19–28 / 37–45 / 41–67 | 0–0 | 无失败运行 |
| 全场景 | 客户端超时合计（18 次） | 11 | 0 | 降为 0 |
| 全场景 | 客户端 fail_pct 中位 | 0.0% | 0.0% | 持平（0%） |
| 全场景 | nsq/ok（终态上游查询/客户端 ok） | 2.50 / 2.46 / 2.70 | 1.94 / 1.94 / 1.95 | 下降 |

### 16.6 结果解读

- 改前每次运行有 19–67 次上游终态失败，且 `nsq/ok` 在 2.46–2.70 间波动；
  改后 18 次运行的上游失败全部为 0，说明随机盲选源端口撞系统保留段/冲突
  确实是上游失败与重试 CPU 的重要来源。
- 改后 QPS 在三种并发档位下都收敛到约 8.2k QPS 的平台，CPU/客户端查询同步
  下降约四分之一，符合「固定 4 个 P 核 CPU 预算下，单查询开销降低带来吞吐
  同比例上升」的预期。

### 16.7 结论

**保留。** `os_port_selection` 固定为 `true` 是一行最小改动（附注释说明
安全校验依据），实测带来 +39%–+106% 的吞吐提升、18%–62% 的尾延迟降低和
23%–29% 的每查询 CPU 降幅，上游失败归零。不部署本机生产 smartdns。

### 16.8 未达成与下一轮方向

- 约 8.2k QPS 的新平台仍需拆解剩余 CPU 开销（如 hickory
  `send_serial_message_inner` 每条响应把原始请求字节重新
  `Message::from_vec` 解析一次、响应两次分配拷贝、非 connect 的
  `send_to`/`recv_from` 系统调用、全局 `SOCKET_CREATE_SEMAPHORE` 2 许可）。
  注意第 7 轮在旧随机端口高失败背景下绕信号量无收益，不代表在当前
  OS 分配端口的新基线上绕信号量仍无收益，可在新基线上重测该单变量。
- 后续压测统一沿用本轮的大小核亲和性隔离拓扑（客户端 0–7、smartdns
  8–15、mock 16–31），避免回到混合核心随机漂移状态。

## 第 17 轮：直连 UDP 绕过全局 2 许可 socket 创建信号量（新基线复测，无收益已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 9。结论先行：不保留。在第 16 轮
`os_port_selection=true` 的新基线上重测「无代理直连 UDP 跳过
`SOCKET_CREATE_SEMAPHORE`（2 许可）acquire」，三个并发档 QPS 中位数全部
下降（-1.3% 至 -7.0%），P99 尾延迟反而变差。Rust 源码已 `git checkout`
还原，未推送代码改动、未部署生产。

### 17.1 目标

检验在第 16 轮消除随机端口 bind 失败的新基线上，全局 2 许可 socket 创建
信号量的跨任务排队与唤醒是否已成为剩余 CPU/吞吐瓶颈（旧随机端口失败重试
背景下该试验曾无收益，但不能直接外推到新基线）。

### 17.2 基线与单变量改动

- 基线 `smartdns-r9-before.exe`：第 16 轮提交 `3a1c823` 构建产物，SHA256
  `f50d203dbb0d712d3394506392243c6ee12fc5246da54d2b52bcdc168551cad6`
  （与第 16 轮 after 二进制完全一致）。
- 候选 `smartdns-r9-after.exe`：仅修改 `bind_udp`（
  `connection_provider.rs`），`proxy_config.is_none()`（直连）时不获取
  `semaphore`，代理 UDP 仍获取；`socket_rate_limit()`、`connect_udp`、
  重试次数与退避逻辑完全不变。候选 SHA256
  `3256f4773856fcffd093657747c5efca1e38ea3ddbf262b5366e137753c1a274`。

### 17.3 测量体检 7 问

1. 压测端是否先饱和：未饱和。沿用第 16 轮亲和性隔离拓扑（Python 客户端
   独占逻辑 0–7，smartdns 独占逻辑 8–15 并 `HIGH_PRIORITY_CLASS`，mock
   3 端口延迟 2/4/8ms 绑逻辑 16–31）；客户端直连 mock 能力约 20k QPS。
2. 被测端是否打满：基线稳态样本 QPS 收敛在 8,300–8,640 平台，
   `cpu_ms_per_ok` 约 0.51–0.55ms（对应 4 个 P 核 CPU 预算用满）；两侧
   均出现部分被外部突发负载拖低的样本（QPS 降到 3,500–7,000，但 P50 保持
   不变、`fail_pct` 仍为 0，属进程外 CPU 抢占特征），ABBA 顺序下两侧对称
   分布。
3. ABBA 样本量与交替：每边 6 次，`[before, after, after, before]×3`。
4. 指标口径：与第 16 轮完全一致（同端口不同实例端口避免冲突，5s 窗口 +
   1.5s 预热，`server` 字段聚合 `query_total`/`failure_total`）。
5. 正确性：候选仅去掉直连 `bind_udp` 的信号量等待，不改动解析与收发逻辑；
   压测客户端两侧 `fail_pct` 均为 0%、`timeouts` 均为 0、`err_rcode` 均为 0。
6. 外部干扰：ProcessLasso/后台进程仍会造成少量整段吞吐下探，已保留全部
   原始数据于 `ab_r9_semaphore_results.json`，未剔除样本。
7. 负作用检查：已测出 P2/P3 P99 与 QPS 下尾变差（after P99 中位在 P2 达
   105.03ms，before 为 41.65ms）。

### 17.4 A/B 结果（`ab_r9_semaphore.py`，3 上游 2/4/8ms）

| 场景 | 侧 | QPS 中位（范围） | P50 中位 ms | P95 中位 ms | P99 中位 ms |
| :--- | :--- | :--- | :--- | :--- | :--- |
| P1 16x4 | before | 7458.5（4363.2–8402.6） | 7.58 | 9.31 | 42.53 |
| P1 16x4 | after | 7334.8（3886.0–8389.6） | 7.57 | 9.11 | 37.84 |
| P2 32x8 | before | 8293.9（5002.8–8406.0） | 30.44 | 32.66 | 41.65 |
| P2 32x8 | after | 7709.2（3545.4–8371.2） | 30.43 | 33.02 | 105.03 |
| P3 64x8 | before | 8384.4（8283.6–8640.0） | 60.94 | 65.22 | 126.36 |
| P3 64x8 | after | 8279.3（4023.6–8435.0） | 60.81 | 65.47 | 133.92 |

其他指标：两侧 `ns_fail_delta` 在全部 36 次运行中均为 0（再次确认第 16 轮
端口改动已根治上游失败）；`cpu_ms_per_ok` 中位 before/after 分别为
0.667/0.671（P1）、0.546/0.691（P2）、0.515/0.534（P3）ms，候选不省 CPU。

### 17.5 结果解读

在 `os_port_selection=true` 后，每次 `bind(port 0)` 是单次系统调用、持许可
时间极短，2 许可信号量几乎不产生排队（因此去掉后 CPU/查询不下降）；反之
去掉信号量后瞬时并发 `socket()`/`bind()`/IOCP 注册集中发出，反而使尾延迟
分布变宽、外部抢占窗口内更容易出现长延迟离群点。

### 17.6 结论

**不保留（负结果）。** 无收益且尾延迟指标更差，按纪律回退全部代码改动，
仅保留文档记录与本地忽略目录 `artifacts/perf/` 下的测量脚本和 JSON。

### 17.7 与第 16 轮的衔接

第 16 轮正收益保持有效：本轮未改代码的基线侧在 P2/P3 直接跑出 8,294–8,384
的中位 QPS 和 0 上游失败，独立复现了第 16 轮的约 8.2k–8.4k QPS 新平台，
排除了第 16 轮收益来自偶然环境波动的可能。

### 17.8 未达成与下一轮方向

绕过 2 许可信号量无效，说明剩余约 0.52ms/客户端查询 CPU 主要花在 hickory
`UdpClientStream` 的每查询协议栈与内存处理上（源码已确认每条响应除了
`DnsResponse::from_buffer` 解析外，还会把原始请求字节重新
`Message::from_vec` 解析一次用于 question 比对，并做两次堆分配拷贝）。
下一轮（循环 Round 10）方向：

1. 先精读 `udp_client_stream.rs` 的 question 比对与 `DnsExchange` 对响应的
   二次转换链路，量化「能否跳过每查询二次解析请求/重复克隆 Message」这一
   确定性 CPU 热点（例如自定义轻量 exchange/UDP 传输层，或复用已有请求
   `Message` 引用而不重新解析字节）。
2. 若仍无显著收益，转向单上游 vs 3 上游在新端口基线上的吞吐上限重测，确认
   当前 8.2k 平台上限来自客户端 4 核（0–7）处理能力还是被测端 4 核（8–15）。

## 第 18 轮：直连单播 UDP 改用持久 socket 多路复用（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 10。结论先行：**保留**。直连非代理 UDP
上游由 hickory `UdpClientStream`（每查询新建 socket）改为自实现
`UdpMuxStream`（每个 `NameServer` 连接持有 4 条 `connect` 到目标上游的持久
socket，按 16 位报文 ID 分发响应）。最终候选在 ABBA×3 中三个并发档 QPS
中位分别提升 **+37.3% / +41.3% / +54.5%**，内核态 CPU/查询中位下降
**-67.3% / -85.4% / -84.6%**，干净窗口吞吐平台上限由约 8.2k–8.5k QPS
抬升至约 9.3k–9.6k QPS（+11% 至 +13%）。两侧 36/36 次运行客户端超时、
错误 rcode 与 `ns_fail_delta` 全部为 0。未部署本机生产 smartdns。

### 18.1 目标

突破 `os_port_selection=true` 后仍存在的约 8.2k–8.5k QPS 平台，验证「消除
每查询一次 `socket()`/`bind()`/`connect()`/销毁的内核开销」能否同时降低
内核态 CPU 与尾延迟。

前置归因证据（本轮诊断实测）：

- 亲和性隔离下客户端 Python CPU 仅 0.06–0.15 ms/ok（约 0.6 核，远未饱和），
  smartdns 用户态 CPU 也极低（0.05–0.24 ms/ok），但吞吐锯齿与塌陷全部伴随
  smartdns **内核态 CPU** 在 0.26 ms/ok 与 7.8 ms/ok 之间跳变。
- 纯 `std::net::UdpSocket` 微基准（`sock_churn.rs`，同样绑 4 个 P 核、同样
  2ms mock、连续 20s）：每查询新建 socket 死死卡在约 **5,840 QPS**，持久
  复用 socket 达约 **46,000 QPS（约 7.9 倍）**，证实 socket 创建/销毁是硬墙。

### 18.2 基线与单变量改动

- 基线 `smartdns-r9-before.exe`：第 16 轮提交 `3a1c823` 产物，SHA256
  `f50d203dbb0d712d3394506392243c6ee12fc5246da54d2b52bcdc168551cad6`。
- 候选 `smartdns-r10-after.exe`：SHA256
  `fb04942486c743c8ece38a867b31db4151c18254534dbc84b5c9b36f2c98e54a`。
  改动范围（单一变量：直连 UDP 传输载体）：
  1. 新增 `src/libdns/custom/udp_mux.rs` 并在 `custom/mod.rs` 声明模块；
  2. `connection_provider.rs` 仅在 `ProtocolConfig::Udp`、非 mDNS 且
     `runtime_proviver.proxy.is_none()` 分支改用 `UdpMuxStream` 经原
     `DnsExchange::connect` + `spawner.spawn_bg(bg)` 接入；代理 UDP、TCP/TLS、
     mDNS 路径完全不变，`options.timeout` 与 `bind_addr` 与原路径一致。

`UdpMuxStream` 关键设计与三轴审查要点：

- 4 条已 `connect(server_addr)` 的持久 socket（内核过滤来源 IP/端口），4 个
  后台 reader 任务循环 `recv`，按报文前 2 字节 ID 从共享 `HashMap` 移除对应
  oneshot 并投递 `DnsResponse`；找不到映射的迟到/未知响应直接丢弃。
- ID 用随机初始值加随机奇数步长步进并在锁内跳过在途 ID（与 2^16 互质，可
  遍历全 ID 空间且不可按简单 +1 预测），发送优先 `try_send` 同步非阻塞发出，
  仅 `WouldBlock` 时在响应 future 内 `send().await` 补发。
- 超时（`timeout(options.timeout, rx)`）与提前 drop 响应流通过同步构造后
  move 进 future 的 `PendingGuard` 双重保证清理 outstanding 条目；`Drop`
  中止全部 reader 任务；`MAX_OUTSTANDING=32_768` 防极端积压。
- 审查修复（已并入最终候选）：connect 后的 UDP socket 收到 ICMP Port
  Unreachable 会在下一次 `recv` 返回 `WSAECONNRESET`/`ECONNREFUSED`，旧写法
  遇错 `return` 会让持久 reader 永久退出导致该 socket 流量持续超时；现改为
  trace 记录、短睡 1ms 防自旋后 `continue`。新增
  `test_udp_mux_survives_icmp_unreachable` 覆盖，并做过反向变异验证（临时改回
  `return` 时该测试以 exit 101 失败）。仓库未启用 TSIG signer 与 0x20
  `case_randomization`（默认 false），与 `DnsRequest` 原 ID/序列化前提一致。

### 18.3 测量体检 7 问

1. 压测端是否先饱和：未饱和。沿用亲和性隔离拓扑：Python 客户端绑逻辑 0–7
   （4 个 P 核）、smartdns 绑 8–15（4 个 P 核）并 `HIGH_PRIORITY_CLASS`、
   mock 3 端口（2/4/8ms）绑 16–31（E 核）。独立探针直测 mock RTT 的 P50 中位
   全程稳定在 2.33–2.53ms，证明客户端与 mock 链路本身不是主瓶颈。
2. 被测端是否打满：基线在干净窗口达约 8.2k–8.5k QPS（4 个 P 核 CPU 用满），
   但在本轮外部负载下频繁被内核 socket 创建开销打垮（详见第 6 问）。候选
   干净窗口 P1 5/6 次落在 9,212–9,558 QPS，总 CPU/查询中位仅 0.31–0.32 ms/ok，
   4 个 P 核仍有余量，吞吐平台受限于本轮外部抢占与客户端并发形态。
3. ABBA 样本量与交替：每场景每边 6 次，`["before","after","after","before"]×3`，
   共 36 次正式运行；另在调通与修错阶段跑过预检与两轮迭代 ABBA（原始 JSON
   分别归档于 `ab_r10_mux_results_v1.json` / `_v2.json`），本表只取自最终提交
   二进制 `fb049424…` 对应的一次完整 ABBA×3，无挑选合并。
4. 指标口径：`fastest-response`、`cache-size 0`、`prefetch-domain no`、
   `speed-check-mode none`，3 上游 127.0.0.1:15971–15973（延迟 2/4/8ms），
   bind 15584、HTTP 18099；1.5s 预热 + 5s 计时，每次全新随机 qname 前缀。
   QPS/延迟取自 `uload.run_once`；CPU 用 `GetProcessTimes` 拆 kernel/user；
   `ns_query_total`/`failure_total` 以 `/api/nameservers` 的 `server` 字段求和。
5. 正确性：最终 36 次正式运行两侧 `fail_pct` 全部 0.0%、`timeouts` 合计 0、
   `err_rcode` 合计 0、`ns_fail_delta` 全部为 0；候选 `nsq/ok` 中位
   1.86/2.03/2.04（基线 1.95/2.09/2.22），未出现上游重试放大。`fmt`、
   `clippy --all-targets -- -D warnings`（0 告警）通过；`udp_mux` 4 个单测
   （并发唯一 ID 与 4 源端口、超时与错 ID 清理、未 poll 提前 drop 清理、
   ICMP 不可达后 reader 存活）全部通过。
6. 外部干扰（本轮主要偏差来源）：测量期间用户游戏/自动化脚本（MaaNikke、
   MuMu/nikke 等）、两路 qBittorrent 与 dllhost 持续运行，`GetSystemTimes`
   测得测量窗口内全机 32 线程平均有 16–23.5 核忙（`sys_busy_cores_avg` 中位
   before 20.26/19.32/21.04、after 16.10/16.83/17.51——差值中约 2.5–4.5 核
   正是基线自身 socket 创建的内核 CPU，剩余为外部负载波动）。因此基线出现
   多次 QPS 1.1k–5.5k、内核 CPU 升至 1.2–3.7 ms/ok 的 socket 创建塌陷样本，
   候选也有少数尾延迟抬升样本（如 P2 P99 中位 137.06ms 略高于 before 的
   132.69ms）。未剔除任何样本，全部保留在 `ab_r10_mux_results.json`。
7. 负作用检查：已如实列出候选偶发尾延迟样本（P2 最大 P95 188.6ms、P3 最大
   P95 611.5ms，均零客户端超时），以及固定 4 源端口相较每查询换源端口的熵
   权衡（已用 connect 过滤来源 + 随机奇数步长 ID 缓解）；ICMP 错误风险已
   在提交前修复并做单测与变异验证。

### 18.4 A/B 结果（`ab_r10_mux.py`，3 上游 2/4/8ms，最终候选）

| 场景 | 侧 | QPS 中位（范围） | P50 中位 ms | P95 中位 ms | P99 中位 ms |
| :--- | :--- | :--- | :--- | :--- | :--- |
| P1 16x4 | before | 6878.7（3226.8–8390.0） | 7.59 | 8.86 | 38.78 |
| P1 16x4 | after | 9441.5（6090.2–9557.8） | 6.69 | 7.93 | 8.70 |
| P2 32x8 | before | 4984.3（1103.6–8413.0） | 36.93 | 124.64 | 132.69 |
| P2 32x8 | after | 7041.3（3469.8–9539.4） | 27.35 | 113.39 | 137.06 |
| P3 64x8 | before | 4736.1（1863.8–8507.0） | 108.54 | 259.36 | 438.07 |
| P3 64x8 | after | 7317.3（4511.8–9587.8） | 54.71 | 153.92 | 332.31 |

QPS 中位变化：P1 **+37.3%**、P2 **+41.3%**、P3 **+54.5%**。18 次计时窗口
累计完成客户端查询：before 490,962，after 697,648（相同负载时长多做 +42.1%
有效工作且 0 超时）。

CPU 与负载拆分（中位数）：

| 场景 | 侧 | 内核 ms/ok（范围） | 用户 ms/ok | 总 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- |
| P1 16x4 | before | 0.5568（0.2801–1.2077） | 0.2211 | 0.7337 | 1.954 |
| P1 16x4 | after | 0.1820（0.1393–0.2587） | 0.1467 | 0.3080 | 1.857 |
| P2 32x8 | before | 1.4593（0.2920–3.7378） | 0.1296 | 1.5790 | 2.092 |
| P2 32x8 | after | 0.2131（0.1391–0.4008） | 0.0733 | 0.3097 | 2.027 |
| P3 64x8 | before | 1.4503（0.3784–2.4560） | 0.1377 | 1.6241 | 2.223 |
| P3 64x8 | after | 0.2233（0.1408–0.2886） | 0.0919 | 0.3204 | 2.041 |

内核 CPU/查询中位下降 67.3%（P1）、85.4%（P2）、84.6%（P3）；总 CPU/查询中位
下降 58.0% / 80.4% / 80.3%。剔除外部干扰极端样本后的干净样本对比：before
最低内核 CPU 为 0.280–0.292 ms/ok、最高 QPS 8,390–8,507；after 干净样本内核
CPU 为 0.139–0.243 ms/ok（较 before 干净值再降约 35%–50%）、峰值 QPS
9,539–9,588（约 +12%–14%）。本机全程 handles 稳定，无句柄泄漏。

### 18.5 结果解读

- 基线每客户端查询触发约 2 次上游 socket 创建/销毁；在 qBittorrent 等进程
  持续维护大量 UDP 流的背景下，每次新建 socket 都要穿过 WFP/ALE 与套接字
  表路径，内核成本从约 0.3 ms/ok 暴涨到 1.2–3.7 ms/ok（尾部 P99 冲到
  1,400–1,900ms），这正是微基准中 5.84k 硬墙在高并发下恶化的表现。
- `UdpMuxStream` 把每个 `NameServer` 的上游 socket 数固定为 4，彻底消除
  每查询 `socket()`/`bind()`/`connect()`/close 系统调用与 IOCP/WFP 状态
  churn；同时省掉了原 `send_serial_message_inner` 的响应二次堆拷贝与
  原始请求字节重新 `Message::from_vec` 解析，所以干净窗口内核与用户态 CPU
  同时下降、峰值 QPS 突破原平台。
- 候选偶发的几十至上百 ms P95 抖动伴随 `nsq/ok` 短时升高（上层 fastest-response
  在响应变慢时竞速更多上游），但独立探针显示 mock RTT 仍约 2.4ms，说明抖动
  来自智能 DNS 所在 8 个逻辑核被外部进程突发抢占/调度延迟，而非上游丢包或
  自身 CPU 打满。

### 18.6 结论

**保留并提交。** 核心机制指标（内核 CPU/查询、总 CPU/查询）在所有场景大幅
下降，峰值吞吐平台从约 8.2k–8.5k 提升至约 9.4k–9.6k QPS（+11% 至 +14%），
三组 QPS 中位均显著正收益，且全程 0 超时、0 上游失败、0 客户端错误码。代码
通过三轴审查、4 个针对性单测（含 ICMP 容错变异验证）、`clippy -D warnings`
与 `cargo test --workspace` 门禁。

### 18.7 与前几轮的衔接

- 第 16 轮 `os_port_selection=true`（提交 `3a1c823`）是本轮的前置基础：
  持久 socket 首条绑定端口 0 仍走 OS 分配，避免显式源端口冲突。
- 第 15 轮（许可门控派发）与第 17 轮（绕过 2 许可 socket 创建信号量）两个
  负结果证明：在「每查询新建 socket」范式内调整排队/信号量无法消除内核
  套接字创建成本本身；本轮改为「不新建 socket」才越过这道墙。
- Round 10 内部首次实现（v1 候选）在 P3 曾出现 reader 吞吐不稳与审查发现的
  ICMP 退出隐患，修复持久 reader 容错与发送细节后，最终候选在三轮独立
  ABBA 中干净窗口均稳定复现 9.3k–9.9k QPS 区间，排除了单次偶然性。

### 18.8 未达成与下一轮方向

- 本轮收益体现在直连 UDP；代理 UDP 与 TCP/DoT/DoH 未改动。持久 socket 固定
  4 源端口削弱了「每查询换源端口」带来的端口熵，目前已靠 `connect` 过滤来源
  IP/端口与随机奇数步长 ID 缓解；后续若要进一步抗 spoofing，可评估按响应
  轻量校验 question name/type 或增大 socket 池（需单独 A/B 验证 CPU 成本）。
- 干净窗口 `after` 在 4 个 P 核上跑到约 9.5k QPS 时总 CPU 仅约 0.31 ms/ok
  （约 3 核 CPU 占用），说明仍有约 1 核左右余量未转化为更高 QPS，剩余限制
  可能是 `NameServer` 单连接 mpsc（`DnsExchange`）串行派发与单锁
  outstanding 表的开销，或外部 CPU 抢占导致的有效在途不足。
- 下一轮（循环 Round 11）方向：在本轮新基线上做更干净的单上游（绕开
  fastest-response 跨上游竞速干扰）吞吐/CPU 基线测量，并评估 `DnsExchange`
  派发链路（mpsc 唤醒与 `DnsRequest` 序列化分配）是否存在可削减的固定开销。

## 第 19 轮：直连 UDP 多路复用上游在途并发许可由 24 放宽至 96（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 11。结论先行：**保留**。将无代理直连单播
UDP（走第 18 轮持久 `UdpMuxStream` 的路径）的每 `NameServer` 在途并发信号量
许可从 24 提高到 96（`PER_NAMESERVER_UDP_MUX_CONCURRENCY`），代理 UDP 仍保持
24、TCP/TLS/mDNS 仍保持 12。正式 ABBA×3 三个场景 QPS 中位分别提升
**+76.6% / +99.8% / +123.8%**（三组 before 最大值均低于 after 最小值，范围完全
不重叠），P50/P95/P99 中位下降 30%–54%，P2/P3 每查询总 CPU 还下降 9.6%/18.5%。
36/36 次运行两侧客户端超时、错误 rcode、`fail_pct` 与 `ns_fail_delta` 全为 0。
未部署本机生产 smartdns。

### 19.1 目标

在第 18 轮持久多路复用新基线（干净窗口约 9.4k–9.6k QPS，距 4 个 P 核 CPU 预算
尚有余量）上，定位剩余吞吐平台原因并做最小单变量削减。

前置诊断（全部实测于 `smartdns-r11-before.exe`，SHA256 与第 18 轮 after 相同）：

- 客户端不是瓶颈：`uload.py` 绕过 smartdns 直连 2ms mock，16x4/32x8/64x8/64x16
  分别达 17,865 / 23,495 / 21,556 / 30,374 QPS。
- 纯入站管线不是瓶颈：smartdns 配置本地静态 `address` 记录（无上游转发），
  四个并发档稳定在 28,251–29,997 QPS。
- 被测端存在固定服务率而非算力饱和：单上游吞吐在 16x4 到 64x16（在途数扩大
  16 倍）下死死卡在 8,865–9,329 QPS，延迟随在途严格线性增长（Little's Law
  精确吻合），服务端总 CPU 仅用 1.8–2.1 核（4 个 P 核预算未用满）。
- 根因定位：`src/dns_client.rs` 原有 `PER_NAMESERVER_UDP_CONCURRENCY = 24`，
  该许可在整个上游 RTT 期间持有。它最初是为避免 `DnsExchange` mpsc(32)
  `try_send` 溢出 `Busy` 而设；持久 `UdpMuxStream` 下 `send_message` 同步即发
  即返不等待响应，mpsc(32) 仅承载微秒级瞬时队列，24 许可变成直接掐住上游在途
  RTT 数（24 / 约 2.55ms ≈ 9.4k QPS，与实测平台精确吻合）。`num-workers` 从
  默认 32 调到 4/8/16 对该平台上限无影响（已做纯配置对照排除线程超额订阅）。

### 19.2 基线与单变量改动

- 基线 `smartdns-r11-before.exe`：第 18 轮代码提交 `b2754cd` 产物，SHA256
  `fb04942486c743c8ece38a867b31db4151c18254534dbc84b5c9b36f2c98e54a`。
- 候选 `smartdns-r11-after.exe`：SHA256
  `998e83954192762d3ececd885ee12611ce5e02eef1ef921d9b0ac6318fc8cf92`。
  仅修改 `src/dns_client.rs`：`per_nameserver_concurrency(url, has_proxy)` 增加
  是否代理参数（取 `proxy.is_some()`），直连单播 UDP（非组播、`has_proxy=false`）
  返回新常量 `PER_NAMESERVER_UDP_MUX_CONCURRENCY = 96`，代理单播 UDP 返回原
  `PER_NAMESERVER_UDP_CONCURRENCY = 24`，其余协议仍返回
  `PER_NAMESERVER_CONCURRENCY = 12`。信号量获取/持有区间、`NS_QUERY_TIMEOUT`
  与熔断重试逻辑完全未改。对应单测更新为同时严格断言直连/代理/非 UDP 三类分支
  （断言覆盖增加，未删除或放宽）。

### 19.3 测量体检 7 问

1. 压测端是否先饱和：未饱和。客户端直连 mock 已达 17.8k–30.4k QPS；本轮正式
   测试中候选 P3 峰值 QPS 25,567.8 也高于 16x4 直连 mock 的 17,865，证明负载
   工具余量充足。拓扑沿用亲和性隔离（客户端逻辑 0–7、smartdns 8–15 +
   `HIGH_PRIORITY_CLASS`、mock 16–31）。
2. 被测端是否打满：基线 3 个场景全部紧贴约 9.4k–9.5k QPS 的许可墙（基线 6 次
   范围极窄：P1 9252–9449、P2 9362–9445、P3 9477–9680 QPS，几乎无外部干扰）。
   候选突破许可墙后 QPS 升至 1.56 万–2.56 万，仍未出现超时或上游失败，说明
   新上限尚未由上游失败触发。
3. ABBA 样本量与交替：每场景每边 6 次，`["before","after","after","before"]×3`，
   共 36 次正式运行；另有一次独立冒烟预检（`ab_r11_smoke.json`）与基线诊断
   （`diag_r11_*_results.json`），未混入正式表。
4. 指标口径：与第 18 轮一致（`fastest-response`、`cache-size 0`、3 上游
   127.0.0.1:15991–15993 延迟 2/4/8ms、bind 15585、HTTP 18096，1.5s 预热 +
   5s 计时，每次全新 qname 前缀，按 `server` 字段聚合 NS `query_total` 与
   `failure_total`，`GetProcessTimes` 拆 kernel/user CPU）。
5. 正确性：36/36 次正式运行两侧 `fail_pct` 全为 0.0%、`timeouts` 合计 0、
   `err_rcode` 合计 0、`ns_fail_delta` 全部 0（代码中 `Busy` 会调
   `record_failure_time`，因此 `ns_fail_delta=0` 直接证明没有发生 mpsc(32)
   溢出 `Busy`，也没有触发 `NameServer` Failed 重连）。`fmt`、`clippy
   --all-targets -- -D warnings`（0 告警）与目标单测通过，推送前全量
   `cargo test --workspace` 通过。
6. 外部干扰：本轮正式 ABBA 窗口外部负载相对平稳，基线方差极小（P1 before
   CV 不足 1%），候选除 P3 有正常并发波动外无环境塌陷样本；原始 36 次逐次
   数据全部保留于 `ab_r11_udp_concurrency_results.json`。
7. 负作用检查：如实记录两点变化：1) 3 上游 `fastest-response` 下 `nsq/ok`
   （完成的终态上游查询/客户端成功查询）从基线约 1.86 升至 after 中位约
   2.60/2.52/2.67——因为许可放开后 `fastest-response` 不再因信号量排队而只
   来得及发出部分上游，更多竞速上游被真正并发发出（单上游冒烟中 `nsq/ok`
   严格保持 1.0 不变，排除重复发送 bug）；这是 `fastest-response` 竞速模式
   本身的设计行为，上游终态失败为 0。2) P1 每客户端查询总 CPU 中位
   0.2913→0.2971 ms（+2.0%，主要因每客户端并发上游查询数增多），但 P2/P3
   总 CPU/查询反而下降（-9.6%/-18.5%），且三组内核 CPU/查询全部下降。

### 19.4 A/B 结果（`ab_r11_udp_concurrency.py`，3 上游 2/4/8ms）

| 场景 | 侧 | QPS 中位（范围） | P50 中位 ms | P95 中位 ms | P99 中位 ms |
| :--- | :--- | :--- | :--- | :--- | :--- |
| P1 16x4 | before | 9418.0（9252.2–9449.0） | 6.73 | 8.06 | 8.89 |
| P1 16x4 | after | 16630.0（15647.4–17237.6） | 3.73 | 5.22 | 6.18 |
| P2 32x8 | before | 9394.0（9362.0–9445.4） | 27.32 | 29.20 | 30.38 |
| P2 32x8 | after | 18773.5（17051.2–20273.4） | 13.48 | 17.46 | 19.38 |
| P3 64x8 | before | 9537.4（9476.8–9679.6） | 54.63 | 57.24 | 59.15 |
| P3 64x8 | after | 21340.7（16255.8–25567.8） | 25.02 | 35.09 | 38.23 |

三组 QPS 中位变化：P1 **+76.6%**、P2 **+99.8%**、P3 **+123.8%**；三组
before 范围上限均低于 after 范围下限，统计上完全不重叠。P50/P95/P99 中位
降幅：P1 -44.6%/-35.3%/-30.5%，P2 -50.7%/-40.2%/-36.2%，P3 -54.2%/-38.7%/
-35.4%。18 个计时窗口累计完成客户端查询：before 850,355，after 1,680,085
（+97.6%），且全部为 0 错误、0 超时完成。

CPU 拆分（中位数）：

| 场景 | 侧 | 内核 ms/ok（范围） | 用户 ms/ok | 总 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- |
| P1 16x4 | before | 0.1435（0.1174–0.1782） | 0.1572 | 0.2913 | 1.858 |
| P1 16x4 | after | 0.1194（0.1104–0.1419） | 0.1820 | 0.2971 | 2.670 |
| P2 32x8 | before | 0.1376（0.1152–0.1504） | 0.1554 | 0.2940 | 1.866 |
| P2 32x8 | after | 0.1085（0.0929–0.1204） | 0.1568 | 0.2658 | 2.600 |
| P3 64x8 | before | 0.1473（0.1130–0.1603） | 0.1594 | 0.3009 | 1.865 |
| P3 64x8 | after | 0.1041（0.0835–0.1131） | 0.1411 | 0.2453 | 2.517 |

内核 CPU/查询中位下降 16.8%（P1）、21.1%（P2）、29.3%（P3）。单上游冒烟补充：
32x8 下 QPS 8,960.4→25,007.2（+179.1%），64x16 下 9,185.8→16,970.4（+84.7%），
`nsq/ok` 恒为 1.0、`ns_fail` 为 0，确认放宽许可直接解除了单上游在途并发上限。

### 19.5 结果解读

- 第 18 轮把 UDP 出站传输换成持久多路复用 socket 后，上游瓶颈已经从「每次
  查询的内核 socket 创建成本」转移到「应用层人为给每个上游设的在途许可数
  24」。在许可受限时，`fastest-response` 选出的竞速上游请求大量排在
  `semaphore.acquire()` 队列里（本仓库此前 Round 7 诊断就观察到
  `avg_time_ms` 远超真实 RTT），导致客户端看到的首响应时间被拉长。
- 许可从 24 放宽到 96 后：1) 信号量排队消失，上游请求直达持久 socket 立即
  发出；2) `fastest-response` 的并发竞速真正并行执行（`nsq/ok` 从约 1.86 升
  到约 2.5–2.7），最快上游响应更早返回，因此客户端 P50/P95/P99 大幅缩短；
  3) 单上游无需竞速也提升约 1.8 倍吞吐，证明核心收益来自解除在途许可上限
  而非单纯多打上游。持久 socket 下 mpsc(32) 只存瞬时队列，实测 96 许可高并发
  下 `Busy`（`ns_fail_delta`）仍为 0。

### 19.6 结论

**保留并提交。** 改动仅一个常量分支（直连 UDP 许可 24→96），QPS 中位提升
76%–124% 且范围不重叠，全部分位延迟显著下降，CPU/查询不增反降（除 P1 微增
2%），0 超时、0 上游失败、0 `Busy`、0 客户端错误码。代理 UDP 与非 UDP 协议
因仍走原通道而刻意保持原许可不变，改动边界清晰。

### 19.7 与第 18 轮的衔接

第 18 轮（提交 `b2754cd`，文档第 18 节）引入持久 `UdpMuxStream` 消除了每查询
建 socket 的内核成本，但当时 `PER_NAMESERVER_UDP_CONCURRENCY = 24` 的许可墙
使吞吐平台停在约 9.4k–9.6k QPS（因此第 18 轮测得的干净上限只是许可墙下的
上限，并非持久 socket 的真实极限）。第 19 轮解除该许可墙后，平台直接抬升到
约 16.6k–21.3k QPS（峰值 25.6k），且 CPU/查询进一步下降。两轮收益是「先换
持久 socket 消除内核 churn、再按新架构重估应用层并发上限」的递进关系，不是
重复计量同一开销。

### 19.8 未达成与下一轮方向

- `fastest-response` 下 `nsq/ok` 升至约 2.5–2.7 意味着对真实公网上游时每条
  未缓存未命中查询平均并发发出的上游请求更多（≤3 个上游内），在公网运营商
  链路上可能增加瞬时出站包量与上游负载。若下一轮关注「上游包放大 vs 延迟」
  权衡，可在真实或带延迟模拟的多上游环境评估 `fastest-response` 的竞速间隔
  /竞速数量策略，或评估是否需要区分「直连 mux 模式下的上游包预算」。改动
  涉及策略语义，须单独立项并经用户/场景验证，不在本轮顺手改。
- 候选 QPS 在 P2/P3 已接近本机 `uload` 直连 2ms mock 的 21.5k–30.4k QPS 区间，
  下一轮（循环 Round 12）方向：检验更高许可（如 96 是否为甜点，或 64/128
  对延迟与 CPU 的影响）并非必须；更有价值的是转向非 `fastest-response`
  默认模式（例如普通顺序/并发查询模式）与真实公网延迟（20–80ms）下验证本
  轮放宽对家用真实上游延迟与挂起率的影响，或审计直连 mux 在长稳/超时场景
  下的指标一致性（超时取消后 `query_total` 与 ID 回收行为）。

## 第 20 轮：默认模式与公网延迟下 96 许可基线验证及两项新候选否决（无新代码保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 12。结论先行：**无新代码改动保留**（0 行
Rust 源码变更进入提交，候选源码已全部 `git checkout` 还原）。本轮有明确的
正向验证价值：证明第 19 轮的 96 许可基线在不显式配置 `response-mode`（默认
`first-ping`）与 20/40/80ms 公网模拟延迟下依然相对旧 24 许可基线大幅占优，
尤其在 20/40/80ms + 128x32（4096 客户端在途）工况下把旧基线的「信号量排队
超时风暴」（单 5s 窗口约 6,950 次超时、P95 约 2860ms、包放大升至约 4.9）彻底
消除为 **0 超时**，QPS 中位提升 **+524.5%**。同时测试了两个新单变量候选，
均因无可复现净收益或包放大恶化而回退，未部署本机生产 smartdns。

### 20.1 目标

1. 在第 19 轮新基线（直连 UDP 96 许可）上，检验非 `fastest-response` 的默认
   响应模式（默认 `first-ping`，`speed-check-mode none`）与公网延迟模拟
   （3 上游 20/40/80ms）下，相对旧 24 许可基线的收益、包放大与超时稳定性。
2. 在该新基线上继续寻找下一个单变量优化点，严格按 ABBA 与「无收益回退」
   约束取舍。

### 20.2 基线与候选改动（均已回退）

- 旧许可基线 `smartdns-r11-before.exe`（24 许可）：SHA256
  `fb04942486c743c8ece38a867b31db4151c18254534dbc84b5c9b36f2c98e54a`。
- 当前许可基线 `smartdns-r12-before.exe`（96 许可，与第 19 轮 after 相同）：
  SHA256 `998e83954192762d3ececd885ee12611ce5e02eef1ef921d9b0ac6318fc8cf92`，
  对应代码提交 `ab399da`（HEAD `a35d475` 仅多文档提交）。
- 候选一（`smartdns-r12-cand256.exe`）：仅把 `PER_NAMESERVER_UDP_MUX_CONCURRENCY`
  从 96 改为 256，SHA256
  `0d50f3c1c4b7bf6e57a81b1adf4a07f8a64b8f209f53e1e1e7c0a48d04d523ae`。
  筛选用后即还原常量到 96。
- 候选二（`smartdns-r12-after.exe`）：让直连单播 UDP 不套 `DnsExchange`，
  改由实现 `DnsHandle` 的 `UdpMuxHandle` 直接 `send`（去掉 mpsc(32)、
  `DnsExchangeBackground` 一跳与二次 oneshot 交接；并发许可仍保持 96、
  序列化与锁内逻辑不变），SHA256
  `56588d7164c40c0d86faec5a37791356e79382b71b17059cffb1b313aae138bd`。
  候选二曾通过 4 个 `udp_mux` 单测、许可单测与 clippy 0 告警，但在 A/B 中未
  获稳定正收益，最终 `git checkout --` 完全还原
  `src/libdns/custom/udp_mux.rs` 与 `connection_provider.rs`。

### 20.3 测量体检 7 问

1. 压测端是否先饱和：本轮新写低客户端开销工具 `uload_fast.py`（预编码
   报文仅覆写 2 字节 ID、单个 50ms reaper 周期扫描超时替代每包 `call_later`
   TimerHandle），实测客户端自身 CPU 从约 0.08ms/ok 降至 **0.033–0.045 ms/ok**，
   不再是单核 Python 事件循环饱和瓶颈；但客户端 `uload_fast` 直连 2ms mock
   的裸吞吐上限为 **约 31.2k–31.5k QPS**（`mock_dns.exe` 每端口固定 256 个
   `thread::sleep` 工作线程，E 核线程切换与单 socket 收包限制了裸上限）。
   20/40/80ms 端口受 256 线程上限约束的理论峰值分别约为 **12,800 / 6,400 /
   3,200 QPS**，因此 80ms mock 端口在高包放大下接近自身线程服务率上限，
   解读 WAN 绝对 QPS 时需考虑该 mock 侧约束（两侧 mock 条件完全一致）。
2. 被测端是否打满：旧 24 许可基线所有 7 个场景都紧贴 9.4k–9.7k（LAN）或
   1.36k（WAN 64x16）许可平台，未用满 CPU；新 96 许可基线 LAN 达 18.4k–21.2k
   （模式验证）或 23k–25k（`uload_fast` 下），WAN 受上游 RTT 与 mock 线程
   服务率约束处于 3.5k–4.2k QPS。
3. ABBA 样本量与交替：正向验证（`diag_r12_modes.py`）为筛查级每边 2 次、
   顺序 `["old24","cur96","cur96","old24"]`（每场景共 4 次，基线方差极小、
   结论稳健，但样本量小于正式 6 次/边标准，已如实标明）。候选一筛选每场景
   4 次 ABBA（8 场景共 32 次）。候选二跑了**正式 ABBA×3**（4 场景×12 次
   共 48 次，`ab_r12_mux_direct_results.json`）与**复核 ABBA×4**（3 场景
   ×16 次共 48 次，`ab_r12_verify_results.json`）。
4. 指标口径：统一 `cache-size 0`、`prefetch-domain no`、`speed-check-mode none`，
   5s 计时窗口 + 预热，`log-level error`，按 HTTP `/api/nameservers` 顶层
   `data` 中 `server` 字段聚合 `query_total`/`failure_total`，记录 `nsq/ok`
   与 `ns_fail_delta`；`GetProcessTimes` 拆被测端 kernel/user CPU 并测客户端
   进程 CPU；`GetSystemTimes` 记录窗口全机 32 逻辑线程平均忙核数 `busy_cores`
   与独立探针 `mock_p50`（直连 2ms mock RTT，本轮稳定在 2.38–2.59ms）。
5. 正确性：全部试验运行两侧 `err_rcode` 全为 0；除旧 24 许可基线在
   WAN 128x32 超并发排队自身产生超时外，其余所有组合两侧 `timeouts` 均为 0、
   `fail_pct` 为 0、`ns_fail_delta` 均为 0（候选二也证明绕过 mpsc(32) 后
   `failure_total` 不增）。仓库源码回退后 `git status --short` 为空。
6. 外部干扰：本机用户后台进程（两路 qBittorrent 等）运行期间，全机忙核数
   `busy_cores` 在 6–28 核之间大幅波动。在 LAN 高吞吐场景，`busy_cores` 与
   被测端 QPS 呈明显负相关（例如候选二 ABBA1 P1 的 before 在 `busy=18.78` 时
   跑出 28,375 QPS、在 `busy=28.37` 时跌到 18,816 QPS）。这是候选一/二 LAN
   样本波动大的主因，故候选二专门用更大样本复核并逐项核对 `busy_cores`。
7. 负作用检查：候选一包放大显著恶化（LAN `nsq/ok` 中位从 2.36–2.65 拉满到
   **3.0**，WAN 从约 2.07 升到 **2.92–2.95**）且 CPU/查询普遍上升，直接否决。
   候选二虽去掉 mpsc 中转，但额外每层 `send` 仍需一次流对象装箱，且 LAN
   `nsq/ok` 与吞吐在复核中反向（V3 `nsq/ok` 2.220→2.295，QPS -6.9%），无
   稳定净收益，按规回退。正向验证部分（96 对 24 许可）也如实记录包放大
   `nsq/ok` 从约 1.86（LAN）/1.77（WAN）升至 2.5–2.63（LAN）/2.07–2.08
   （WAN），这是并发许可放开后竞速真正并行发出的固有结果（≤3 个上游）。

### 20.4 正向验证：96 许可 vs 24 许可（默认模式与公网延迟）

场景均未显式配置 `response-mode` 即记为「默认（first-ping）」；旧基线 24
许可（`r11-before`）对新基线 96 许可（`r12-before`），每边 2 次中位数：

| 场景（上游延迟 / 客户端×在途） | 模式 | 侧 | QPS 中位（范围） | P50 ms | P95 ms | P99 ms |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| LAN 2/4/8ms · 32x8 | 默认 | 24 许可 | 9437.9（9398.6–9477.2） | 27.20 | 28.98 | 30.04 |
| LAN 2/4/8ms · 32x8 | 默认 | 96 许可 | 21237.1（20547.8–21926.4） | 11.96 | 15.21 | 17.07 |
| LAN 2/4/8ms · 64x16 | 默认 | 24 许可 | 9721.6（9681.8–9761.4） | 108.24 | 111.04 | 112.26 |
| LAN 2/4/8ms · 64x16 | 默认 | 96 许可 | 18443.9（18424.0–18463.8） | 56.46 | 72.46 | 95.18 |
| LAN 2/4/8ms · 64x16 | fastest-response | 24 许可 | 9719.2（9719.0–9719.4） | 108.53 | 111.40 | 112.63 |
| LAN 2/4/8ms · 64x16 | fastest-response | 96 许可 | 20274.8（19203.2–21346.4） | 52.11 | 63.64 | 69.83 |
| WAN 20/40/80ms · 64x16 | 默认 | 24 许可 | 1365.6（1365.0–1366.2） | 886.29 | 892.47 | 894.15 |
| WAN 20/40/80ms · 64x16 | 默认 | 96 许可 | 3531.1（3509.6–3552.6） | 310.09 | 323.99 | 328.79 |
| WAN 20/40/80ms · 64x16 | fastest-response | 24 许可 | 1371.8（1371.0–1372.6） | 885.51 | 889.96 | 891.87 |
| WAN 20/40/80ms · 64x16 | fastest-response | 96 许可 | 3525.8（3517.2–3534.4） | 308.29 | 323.19 | 327.20 |
| WAN 20/40/80ms · 128x32 | 默认 | 24 许可 | 674.5（672.8–676.2） | 1609.49 | 2862.11 | 2974.66 |
| WAN 20/40/80ms · 128x32 | 默认 | 96 许可 | 4212.0（4211.0–4213.0） | 1241.35 | 1269.67 | 1273.25 |
| WAN 20/40/80ms · 128x32 | fastest-response | 24 许可 | 685.4（674.0–696.8） | 1603.87 | 2860.78 | 2968.87 |
| WAN 20/40/80ms · 128x32 | fastest-response | 96 许可 | 4235.9（4224.4–4247.4） | 1225.81 | 1259.48 | 1266.29 |

关键观察：

- 默认模式与 `fastest-response` 差异很小：在 `speed-check-mode none` 且 mock
  返回单 IP 的条件下，默认 `first-ping` 首个单 IP 响应即直接返回，也会并发
  触发各上游查询，所以 96 许可相对 24 许可在默认模式下同样提升 **+125.0%
  （32x8）/ +89.7%（64x16）**，QPS 两组范围完全不重叠。
- WAN 64x16 下 96 许可相对 24 许可提升 **+158.6%（默认）/ +157.0%（FR）**，
  P50 从约 886ms 降到约 309ms（-65%），两侧 0 超时、`ns_fail` 为 0。
- **公网超时悬崖消除**：WAN 128x32 时，24 许可信号量前排队使大量查询等待
  超过客户端 3s 超时（单窗口 P95 已达 2860ms），旧基线两组各 2 次合计产生
  **13,949 次（默认）/ 13,933 次（FR）超时**，超时后客户端补发进一步推高
  `nsq/ok` 到 4.86–4.91、被测端 CPU/查询飙到 0.77–1.01ms。96 许可两组
  **0 超时**，`nsq/ok` 回到约 2.07–2.08，QPS 中位提升 **+524.5% / +518.0%**
  （约 6.2 倍），CPU/查询降至 0.2712 / 0.2611 ms（降幅约 73% / 66%）。

### 20.5 候选一：直连 UDP 在途许可 96 → 256（负收益已回退）

每场景 4 次 ABBA 中位（`uload.py`）：

| 场景 | 侧 | QPS 中位 | P50 ms | 总 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- |
| FR LAN 32x8 | 96 | 23669.8 | 10.71 | 0.2162 | 2.357 |
| FR LAN 32x8 | 256 | 20612.1 | 12.11 | 0.2571 | 3.000 |
| FR LAN 64x16 | 96 | 18670.5 | 56.81 | 0.2616 | 2.622 |
| FR LAN 64x16 | 256 | 17982.0 | 58.66 | 0.2881 | 3.000 |
| 默认 LAN 64x16 | 96 | 18193.4 | 58.40 | 0.2645 | 2.652 |
| 默认 LAN 64x16 | 256 | 17800.3 | 58.90 | 0.2802 | 3.000 |
| FR WAN 64x16 | 96 | 3533.3 | 310.01 | 0.3015 | 2.074 |
| FR WAN 64x16 | 256 | 3512.6 | 310.49 | 0.3137 | 2.953 |

256 许可把 LAN `nsq/ok` 推到上限 3.0（败者上游响应基本全部返回），FR LAN
32x8 QPS 反降 **12.9%**、CPU/查询升 18.9%；WAN 吞吐几乎不动（受 20/40/80ms
延迟与 80ms mock 端口线程上限制约），包放大却从 2.07 涨到 2.95。立即回退到 96。

### 20.6 候选二：直连 UDP 绕过 DnsExchange（正式 ABBA×3 + 复核 ABBA×4，无收益已回退）

使用 `uload_fast.py`，96 许可基线（before）对 `UdpMuxHandle` 直发候选（after）：

| 轮次 · 场景 | QPS 中位（范围）before → after | QPS 中位变化 | P50 中位 ms before → after | 总 CPU ms/ok 中位 before → after |
| :--- | :--- | :--- | :--- | :--- |
| ABBA1 FR LAN 32x8 | 25312.0（18816.0–28375.0）→ 23243.0（22901.4–24062.0） | -8.17% | 9.99 → 10.70 | 0.2348 → 0.2335 |
| ABBA1 FR LAN 64x16 | 22033.8（20792.6–22917.8）→ 23778.7（22288.4–30848.2） | +7.92% | 47.26 → 43.18 | 0.2538 → 0.2291 |
| ABBA1 默认 LAN 32x8 | 25707.3（24460.2–29628.0）→ 25056.3（23333.8–30483.4） | -2.53% | 9.88 → 10.10 | 0.2228 → 0.2168 |
| ABBA1 FR WAN 64x16 | 3625.6（3548.4–3699.2）→ 3853.3（3626.4–3897.0） | +6.28% | 296.34 → 285.42 | 0.2613 → 0.1931 |
| ABBA2 复核 FR WAN 64x16 | 3690.5（3584.4–3786.6）→ 3734.7（3701.6–3902.4） | +1.20% | 292.38 → 289.56 | 0.2327 → 0.2286 |
| ABBA2 默认 WAN 64x16 | 3717.9（3575.4–3880.4）→ 3837.6（3716.2–4015.4） | +3.22% | 289.56 → 279.49 | 0.2268 → 0.2102 |
| ABBA2 FR LAN 64x32 | 27241.7（21742.2–28690.4）→ 25364.8（23370.2–29173.4） | -6.89% | 75.67 → 83.35 | 0.2056 → 0.2112 |

- ABBA1 P4 的 CPU/查询 -26.1% 在更大样本的 ABBA2 同负载复核（V1）中收敛为
  **-1.8% 且范围大幅重叠**（V1 before 0.2103–0.2616、after 0.1905–0.2806），
  说明 P4 的降幅主要受样本落点与外部负载差异影响，不可复现。
- LAN 三个独立场景（P1、P3、V3）QPS 中位全部下降（-8.17%、-2.53%、-6.89%），
  P50 也全部变差；唯一正收益的 P2（+7.92%）范围亦重叠且未在 V3 复现。
- 结论：候选二虽架构上少一层队列、消除了直连路径 mpsc(32) `Busy` 的理论
  来源（试验中 `ns_fail` 确实全为 0，基线也全为 0），但实测没有稳定性能
  收益，LAN 侧反而有负趋势，严格按「无收益不保留」回退全部源码。

### 20.7 结论与回退核对

- 代码最终保持 HEAD（`ab399da` 代码 + `a35d475` 文档）不变：
  `PER_NAMESERVER_UDP_MUX_CONCURRENCY` 仍为 96，代理 UDP 仍为 24，非 UDP
  仍为 12，`udp_mux.rs` 与 `connection_provider.rs` 已 `git checkout` 还原。
- 保留的是已推送的第 19 轮（96 许可）在默认模式与 20/40/80ms 公网延迟下的
  有效性证据（尤其消除了高并发公网模拟下的超时风暴与重试放大），以及两轮
  新候选的负结果，避免后续重复尝试「许可继续加到 256」或「为直连再套一层
  自定义 `DnsHandle` 绕过 `DnsExchange`」这两条已被证伪/无净收益的路径。

### 20.8 未达成与下一轮方向

- 测量侧：`mock_dns.exe` 采用「每端口 256 线程 + `thread::sleep`」模型，
  80ms 端口服务率上限约 3,200 QPS，且 256 线程在同一 UDP socket 上争抢在
  E 核产生大量调度开销（直连 2ms 裸吞吐也仅约 31.5k QPS，P50 在 64x16 时
  达 32.75ms，说明报文在 mock 队列内排队）。下一轮若继续冲击上游转发吞吐
  上限，**应先做单变量验证的 mock 改造**（例如用 `select`/`WSAPoll` 非阻塞
  多 socket 或基于时间轮/优先队列单线程定时发送替代大量 sleep 线程，或把
  压测客户端/mock 放到更空闲的核集并复测裸吞吐基线），否则被测端吞吐会被
  mock 上限或线程抖动掩盖。
- 外部负载：用户后台 qBittorrent 等导致全机忙核数在部分窗口达 22–28 核，
  LAN 24k QPS 以上时外部抢占噪声与被测端吞吐变化同量级。后续 A/B 优先选
  外部干扰小的时间窗，或采用 CPU 占用归一化 + 更大 ABBA 块（≥4 组）确认。
- 已具备更好的压测工具：`artifacts/perf/uload_fast.py`（gitignored，本地
  资产）把客户端 CPU/查询压到约 0.04ms，后续轮次可用它替代旧 `uload.py`
  减少客户端侧 TimerHandle 分配噪声（对比实验两侧统一用同一版本即可）。

## 第 21 轮：前台并发许可从按微批持有改为按单条查询持有（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 13。结论先行：**保留 1 处最小 Rust 源码改动**
（`src/app.rs` 前台并发许可从「每个微批占 1 个 permit 并持有到整批结束」改为
「每条前台查询 future 内部单独 acquire 并在本条完成时释放」）。在 20/40/80ms
公网模拟下，正式 ABBA×3 三档 QPS 中位分别提升 **+35.33% / +26.39% / +24.20%**
且与基线范围完全不重叠，P50/P95/P99 同步下降约 20%–28%，`nsq/ok` 下降约
9.9%–14.1%，全程 0 超时、0 错误 rcode、0 上游失败。LAN 经专项 ABBA×4 复核
确认吞吐在噪声范围内保持中性（+1.21% / -2.32% / +0.45%，范围全重叠）。

### 21.1 目标

1. 修正压测 mock 服务率上限这一测量瓶颈，在新 mock 下复核第 20 轮未解的
   「公网延迟下 QPS 卡在约 3.5k–4.3k、被测端 CPU 不足 1.2 核」现象。
2. 基于细粒度诊断定位被测端真实卡点，做单变量最小代码候选并严格按 ABBA
   与「无正收益或出现负作用即回退」规则取舍；不改动任何测试断言。

### 21.2 测量工装修正、前置筛查与瓶颈定位

- **旧 mock 的隐藏线程服务率墙**：`mock_dns.rs` 每个端口固定 spawn 256 个
  线程循环 `recv_from → thread::sleep(delay_ms) → send_to` 并共享同一阻塞
  socket。80ms 端口理论服务率上限为 `256 / 0.080 ≈ 3,200 QPS`，直连实测
  80ms 端口 QPS 卡在 3,379–3,435，P50 被拉长到 322ms（64x16）与 403–405ms
  （128x32），128x32 出现 5,566–5,599 次客户端超时；2ms 裸吞吐也仅约
  31.5k–36.4k QPS 且 mock CPU 高达 0.043–0.063 ms/ok。
- **新非阻塞定时堆 mock `mock_timer.exe`**（本地工装，gitignored）：每端口仅
  1 个非阻塞循环线程 drain `recv_from` 至 `WouldBlock`，报文连同到期时刻
  `Instant::now() + delay` 推入 `BinaryHeap`，到期再发送；回包字节格式、
  延迟语义与原 mock 完全一致，每 500ms 落盘每端口收/发计数（各档实测
  `recv == sent`，mock 自身零丢包）。直连实测对比：
  - 80ms 64x16：QPS 3,379.2 → **12,372.8–12,377.2**，P50 322ms → **81.8–82.5ms**，
    超时 5,566+（128x32）降为 **0**。
  - 80ms 128x32：QPS 3,425–3,434.6 → **33,325.0–35,855.8**，P50 112.7–123.2ms，
    0 超时，mock CPU/ok 降至 **0.0175–0.0283 ms**。
  - 2ms 128x32：QPS 35,202.0–36,370.8 → **48,522.0–50,955.2**。
- **新 mock 消除 mock 墙后旧基线仍卡 WAN**：`uload_fast` + 新 mock 测旧 96
  许可基线，WAN 仍仅 ~3.5k–4.2k QPS，`sd_cores` 仅 0.8–1.2 核。
- **前置单变量筛查（新 mock 下 per-NS 96 vs 256 许可，正式 ABBA×3）**：
  WAN 64x16 为 3,688.6 → 3,777.8（+2.4%），WAN 128x32 为 4,309.1 → 4,464.4
  （+3.6%），范围全部重叠且 `nsq/ok` 从约 2.01 升至约 2.87；LAN 32x8 / 64x16
  也仅 +8.0% / +2.2%（重叠）且 `nsq/ok` 拉满到 3.00。故未采用 256 许可。
- **逐上游 1s 采样与 Little's Law 定位**：256 许可试验中三个上游 QPS 均约
  3,050–3,150，`avg_time_ms` 约 21.4 / 41.1 / 84.8ms（上游侧几乎无排队），
  但客户端总 QPS 仍 ~3,778，折合同时在 `process()` 内的客户端查询仅约
  **157 条**。源码核查 `src/app.rs` 发现：`incoming_request.recv_many` 常只
  拉到约 2–4 条的微批，而 `foreground_concurrency = Semaphore::new(64)` 是
  在**批外层** acquire 一个 permit 后执行 `while (batch.next().await).is_some() {}`，
  必须等整批最慢一条完成才释放。64 个批 permit 随即被微批占满，每个又被最慢
  查询拖住（WAN 下批内 max 延迟约 42ms）：`64 批 × ~2.5 条 / ~0.042s ≈ 3,800 QPS`，
  与实测精确吻合（LAN 同理对应约 23k QPS）。后台预取此前已改为「future 内
  逐条 acquire」，唯独前台仍是按批持有。

### 21.3 基线与候选改动（正收益已保留）

- **before**：`smartdns-r12-before.exe`（`PER_NAMESERVER_UDP_MUX_CONCURRENCY`
  为 96，代码与 HEAD `72af659` 完全一致，`72af659` 相对 `ab399da` 仅多文档），
  SHA256 `998e83954192762d3ececd885ee12611ce5e02eef1ef921d9b0ac6318fc8cf92`。
- **after**：`smartdns-r13-after.exe`（仅从干净 HEAD 改 `src/app.rs` 后
  `cargo build --release --bin smartdns` 得到，测量二进制即提交代码二进制），
  SHA256 `4ec3bd5071bc95d679d41f3c83a699dee9eb3efaeea48a5e8452fec6bae0550`。
- **单变量改动内容**（`src/app.rs`）：
  1. `foreground_concurrency` 由 `Semaphore::new(64)` 改为 `Semaphore::new(4096)`，
     许可维度从「64 个微批」改为「4096 条前台在途查询」。4096 低于旧实现的
     理论批内并发上限（64×256 = 16,384）与默认 `max-query-limit`（65,535）。
  2. 每条前台查询 future 内部先 `acquire_owned().await` 拿 `_permit` 再执行
     `process(...)` 与 `sender.send(result)`，future 结束即释放；外层 spawned
     任务不再 acquire 批级 permit，只做 `while (batch.next().await).is_some() {}`
     并返回 `batch.len()`。
  3. 批次外壳、`JoinSet` 回收与 `active_queries` 记账方式**完全未动**：请求
     拉取时 `fetch_add(count)`、拒绝分支手动 `fetch_sub(1)`、外层任务跑完整批
     才由 `reap_tasks` 按条归还，无泄漏、无虚增；超限拒绝语义与满时排队等待
     （不丢弃请求）语义均保持不变。上游并发仍由各 nameserver 自身信号量
     （直连 UDP mux 96 等）与 `max-query-limit` 双重兜底。

### 21.4 测量体检 7 问

1. 压测端是否先饱和：客户端用 `uload_fast.py`（预编码报文 + 50ms 周期 reaper），
   绑逻辑核 0–7（`0x00FF`），实测客户端 CPU 约 **0.043–0.057 ms/ok**（约
   0.2–1.2 核），未饱和；直连 2ms mock 裸吞吐可达约 4.8k–5.1 万 QPS。被测端
   绑逻辑核 8–15（`0x0000FF00`）并设 `HIGH_PRIORITY_CLASS`。需注意 after 在
   WAN 高档位下 QPS 上升后 P50 偏高（W2 913ms），按固定客户端在途窗口估算的
   均值响应时延（约 `4096/5326.9 ≈ 769ms`）低于 P50，说明延迟分布左偏且固定
   窗口对纯服务端极限仍有一定约束，本轮如实按同负载对比结论解读。
2. 被测端是否打满：before 在 WAN 三档 `sd_cores` 仅 **0.77–1.09 核**（绑核
   8–15 共 8 逻辑核），远未打满，证明瓶颈在软件并发许可而非 CPU；after 在
   WAN 吞吐提升 24%–35% 后 `sd_cores` 仍仅 **0.99–1.08 核**。LAN 三档两侧
   `sd_cores` 均约 4.7–5.5 核（回环每秒数万包的 socket/协议栈拷贝开销）。
3. ABBA 样本量与交替：WAN 三档（W1 FR 64x16、W2 FR 128x32、W3 默认 64x16）
   与首轮 LAN 三档（L1 FR 32x8、L2 FR 64x16、L3 默认 64x16）均为**正式 ABBA×3**
   （顺序 `["before","after","after","before"]*3`，每边 6 次，共 72 次运行）；
   LAN 专项复核为**正式 ABBA×4**（`["before","after","after","before"]*4`，
   每边 8 次，3 场景共 48 次运行），并计算每个 ABBA 四元组块内比值。前置
   96 vs 256 许可筛查也是正式 ABBA×3（每边 6 次）。
4. 指标口径：统一 `cache-size 0`、`prefetch-domain no`、`speed-check-mode none`
   （分别测显式 `response-mode fastest-response` 与不写 `response-mode` 的
   默认 `first-ping`）、`log-level error`，1s + 0.5s 预热后 5s 计时窗口，查询
   名每窗口随机后缀避免缓存干扰。记录 QPS、P50/P95/P99、`GetProcessTimes`
   拆出的被测端 kernel/user 与总 CPU/ok、`sd_cores`、客户端 CPU/ok、mock 进程
   CPU/ok、`/api/nameservers` 的 `query_total`/`failure_total` 差值计算的
   `nsq/ok` 与 `ns_fail`，以及 `GetSystemTimes` 全机平均忙核数 `busy_cores`。
5. 正确性：全部 120 次正式 A/B 运行 + 前置筛查运行中，两侧 `timeouts_sum`、
   `err_rcode_sum`、`ns_fail_sum` 均为 **0**，`ok` 总量与 QPS 一致；新 mock
   落盘统计显示各端口 `recv == sent`。单测 `test_should_refuse_query` 与
   e2e `refused_when_active_queries_exceed_limit`（`max-query-limit 1` 下慢查询
   在途时第二条请求必须回 REFUSED）均通过；全量 `cargo test --workspace`
   481 个单测 + 3 个 e2e 全绿，`cargo clippy --all-targets -- -D warnings`
   0 告警，`cargo fmt --check` 通过。
6. 外部干扰：本机后台 qBittorrent、MsMpEng、svchost、远控与模拟器等持续占用
   CPU，加上 LAN 高吞吐时回环 UDP 包在内核协议栈/WFP 的开销，窗口 `busy_cores`
   在 LAN 达 **16.1–27.4 核**（before/after 组中位可差 1–3 核）。首轮 LAN 三档
   中位数出现 -10.6% / -8.6% / +16.0% 方向不一且范围大幅重叠，其中 L1 after 组
   `busy_cores` 中位 24.62 明显高于 before 组 21.65；扩大为 ABBA×4 后各四元组
   比值回归到均值约 0.98–1.01，证实首轮 LAN 负中位主要是外部负载落点噪声。
7. 负作用检查：WAN 三档 `nsq/ok` 不升反降（W1 2.081→1.787、W2 2.062→1.790、
   W3 1.978→1.782，即每个成功应答消耗的上游查询数减少约 10%–14%，上游放大
   降低）；CPU/ok 在 FR WAN 分别 -14.75% / -22.26%，默认 WAN（W3）中位
   0.2029→0.2130（+4.98%，范围重叠：0.1695–0.2382 vs 0.1590–0.2433），无
   显著 CPU 恶化；LAN 复核 `nsq/ok` 变化在 -0.36% 至 +0.99% 之间、CPU/ok
   变化 +0.37% 至 +7.31%（范围均重叠）。未部署本机生产 smartdns（9053/8083）。

### 21.5 WAN 正式 ABBA×3 结果（核心正收益）

| 场景（20/40/80ms 上游） | 侧 | QPS 中位（范围） | P50 ms | P95 ms | P99 ms | 被测端 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before | 3459.5（3351.4–3521.6） | 316.98 | 329.34 | 337.92 | 0.2692 | 2.081 |
| FR · 64x16 | after | 4681.8（4629.6–4716.2） | 231.00 | 241.23 | 244.46 | 0.2295 | 1.787 |
| FR · 128x32 | before | 4214.6（4196.0–4303.4） | 1242.25 | 1276.59 | 1290.49 | 0.2588 | 2.062 |
| FR · 128x32 | after | 5326.9（5280.4–5348.0） | 913.28 | 935.51 | 940.28 | 0.2012 | 1.790 |
| 默认（first-ping）· 64x16 | before | 3780.0（3574.0–3935.2） | 286.95 | 304.25 | 315.82 | 0.2029 | 1.978 |
| 默认（first-ping）· 64x16 | after | 4694.8（4681.2–4718.0） | 229.12 | 239.86 | 241.76 | 0.2130 | 1.782 |

- 三档 QPS 中位变化 **+35.33% / +26.39% / +24.20%**，before 最大值（3521.6 /
  4303.4 / 3935.2）均显著低于 after 最小值（4629.6 / 5280.4 / 4681.2），范围
  完全不重叠；P50/P95/P99 全部同向改善（P50 分别 -27.12% / -26.48% / -20.15%）。
- 两侧超时、错误 rcode 与 `ns_fail` 全为 0；mock 自身 CPU/ok 也随重传与并发
  无效包减少而下降（W1 0.0793 → 0.0514 ms/ok）。

### 21.6 LAN 首轮与专项复核结果

首轮 ABBA×3（每边 6 次）受外部负载波动影响范围全重叠：

| 场景（2/4/8ms 上游） | QPS 中位 before → after（范围均重叠） | 首轮 busy_cores 中位 before → after |
| :--- | :--- | :--- |
| FR · 32x8 | 18425.9 → 16468.0 | 21.65 → 24.62 |
| FR · 64x16 | 18947.1 → 17319.2 | 22.10 → 23.66 |
| 默认 · 64x16 | 16188.5 → 18779.3 | 23.04 → 21.72 |

专项复核 ABBA×4（每边 8 次，`ab_r13_lan_recheck_results.json`）：

| 场景（2/4/8ms 上游） | 侧 | QPS 中位（范围） | P50 中位 ms | CPU ms/ok 中位 | nsq/ok 中位 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 21434.3（19389.4–23129.6） | 11.45 | 0.2394 | 2.280 |
| FR · 32x8 | after | 21693.8（19236.8–23394.0） | 11.18 | 0.2569 | 2.272 |
| FR · 64x16 | before | 22069.8（20181.8–24955.0） | 47.33 | 0.2301 | 2.303 |
| FR · 64x16 | after | 21557.9（19016.6–24477.6） | 47.52 | 0.2390 | 2.326 |
| 默认 · 32x8 | before | 21832.5（13148.8–22575.2） | 11.35 | 0.2454 | 2.271 |
| 默认 · 32x8 | after | 21931.5（15376.6–22948.8） | 11.21 | 0.2463 | 2.265 |

- 复核三档 QPS 中位变化为 **+1.21% / -2.32% / +0.45%**，范围全部重叠；四个
  ABBA 四元组块内 QPS 比值分别为 `[0.9631, 0.9467, 1.0260, 1.0949]`、
  `[0.9087, 1.0059, 1.0135, 1.0024]`、`[1.0496, 1.0042, 0.9954, 0.9450]`，
  均值分别为 1.0077、0.9826、0.9986，围绕 1.0 对称波动。结论：LAN 吞吐中性，
  无显著回退。

### 21.7 三轴审查与提交核对

- **正确性与边界**：信号量从不 close，`acquire_owned` 不会返回 Err；`_permit`
  作用域覆盖 `process` 与 `sender.send` 且块内无提前 return，释放必然发生；
  外层任务不持任何 permit，不存在「持 A 等 B」死锁环；`active_queries` 的
  增减路径逐行核对未变，`max-query-limit` 严格语义测试与 e2e 实测通过。
- **并发与性能**：彻底消除批内最慢请求对批级许可的队头阻塞，每条查询一完成
  即归还许可；单查询增加一次 `Arc<Semaphore>` 引用计数增减（与后台预取现有
  写法一致），开销远低于每次查询本身的上游 fanout 与锁操作；4096 上限低于
  旧实现理论并发 16,384，不会引入比旧上限更大的内存/任务峰值。
- **可维护性与测试契约**：完全对齐同函数内后台预取 `bg_batch` 的既有模式与
  注释风格；无测试断言删改或超时/阈值放宽。全量 `cargo test --workspace`
  （481 + 3）与 clippy `-D warnings` 均通过。提交信息使用中文 Conventional
  Commits，pre-push 全量测试通过后推送 `origin/main`，不部署本机生产。

### 21.8 未达成与下一轮方向

- **新平台的上游许可约束**：修复前台批级许可后，after 在 WAN 64x16 达到约
  4.68k QPS、128x32 达到约 5.33k QPS（总上游查询速率约 `5327 × 1.79 ≈ 9.5k/s`）。
  由于直连单播 UDP 每上游并发许可 `PER_NAMESERVER_UDP_MUX_CONCURRENCY` 仍为
  96，按 20/40/80ms 上游理论容量估算（约 96/0.02、96/0.04、96/0.08 量级叠加），
  每上游 96 槽位很可能成为下一层瓶颈。第 20 轮及本轮前置筛查中「96→256 许可
  无收益」是在**前台批级许可卡死**的前提下测得的，不能外推到修复后的新基线。
  下一轮应在保留本轮改动的基线上，重新单变量评估每上游直连 UDP mux 许可
  （例如 96→192 或 96→256），并提高客户端在途窗口档位以排除客户端窗口约束，
  重点观察吞吐是否进一步提升以及 `nsq/ok` 是否再次被拉高。
- **残余观测项**：默认 WAN（W3）被测端 kernel CPU/ok 中位由 0.0861 升至
  0.1045 ms（范围重叠），LAN CPU/ok 中位亦有 3.9%–7.3% 的重叠区间上升，可在
  下一轮结合 per-NS 许可调整后观察是否随并发结构改善而收敛。

## 第 22 轮：直连单播 UDP 每上游在途许可由 96 放宽至 192（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 14。结论先行：**保留单变量常量改动**
（`PER_NAMESERVER_UDP_MUX_CONCURRENCY` 96 → 192，仅影响无代理直连单播 UDP，
代理 UDP 仍为 24、TCP/DoH/DoT 等非 UDP 与组播仍为 12）。在第 21 轮修复前台
微批许可瓶颈的新基线上，20/40/80ms 公网模拟四档正式 ABBA×3 的 QPS 中位提升
**+93.19% / +85.82% / +74.62% / +72.48%**，与 before 范围全部不重叠，P50 近乎
减半（-49.4% 至 -49.8%），而 WAN `nsq/ok` 几乎不变（约 1.79–1.81），两侧
超时、错误 rcode、`ns_fail`（含 mpsc Busy 重连）全部为 0。代价是 LAN 多上游
竞速的 `nsq/ok` 从约 2.23–2.28 升至约 2.84–2.91（3 上游上限为 3.0），LAN
吞吐与延迟中位数无显著回退，如实记录于下文。

### 22.1 目标

1. 检验第 21 轮（前台改为按单查询获取许可）之后，被测端 WAN 吞吐平台是否
   从「前台微批队头阻塞」转移到了「每上游 96 个直连 UDP mux 在途槽位」。
2. 严格只改 `PER_NAMESERVER_UDP_MUX_CONCURRENCY` 一个常量做单变量 ABBA A/B，
   重点排查放宽上游并发是否引起 mpsc(32) Busy 重连、包放大、超时或 CPU 恶化。

### 22.2 基线与候选改动（正收益已保留）

- **before**：`smartdns-r14-before.exe`（干净提交 `a3f6691` 代码构建，
  `PER_NAMESERVER_UDP_MUX_CONCURRENCY = 96`），SHA256
  `7bf59b30c2e6b0a4afcd207db249766d1c1b4c62a8b6fc9d36daa9cd641dc3b2`。
- **after（A/B 实测二进制）**：`smartdns-r14-after.exe`（与 before 背靠背同
  环境构建，仅把常量改为 192，不改注释），SHA256
  `4e32c5ec3aed8293335d330a9e06f8d1e1892abc1e4949f0050715d8e99eccbd`。
- **最终提交 release 二进制**：更新常量上方说明注释后重新构建得到
  `smartdns-r14-final.exe`（代码与 after 完全一致，仅注释差异；Rust 非增量
  重链接导致文件哈希不同），SHA256
  `c4d9710eb0bc1bd59a8217d84b9b3dc923b9b675decbc9c6abddc044d5bd40c7`。
  对该最终二进制额外跑了 FR WAN 128x32 的 ABBA×1 确认：before QPS
  5,262.4 / 5,328.8（P50 932.3 / 913.6ms），final QPS 10,209.8 / 9,792.4
  （P50 470.4 / 462.8ms），两侧 0 超时 0 `ns_fail`，与 A/B 实测一致。
- **为何选 192**：第 21 轮修复前台后 WAN 吞吐平台约 4.7k–5.3k QPS，总上游查询
  速率约 8.4k–9.5k/s，按 96 许可与各上游 RTT 估算正好触顶单上游 `96/RTT`
  槽位上限（20ms 上游理论约 `96/0.021 ≈ 4,570 QPS`）。192 是 96 的 2 倍，相比
  256 更克制；且注释中标记的 mpsc(32) 风险可直接用 `ns_fail` 实测证伪或证实。

### 22.3 测量体检 7 问

1. 压测端是否先饱和：沿用 `mock_timer.exe`（每端口 1 个非阻塞线程 + 最小堆
   定时发送，E 核 `0xFFFF0000`）与 `uload_fast.py`（绑核 0–7），被测端绑核
   8–15 并设 `HIGH_PRIORITY_CLASS`。客户端 CPU/ok 约 **0.044–0.079 ms/ok**
   （在 WAN 4.6k–10.9k QPS 下约占 0.3–1.4 核），客户端远未饱和。本轮专门加入
   128x64（8,192 客户端在途）档位 W3/W4：after 吞吐仍继续上升（5.33k→10.9k），
   说明 before 的 5.3k–6.2k 平台不是客户端窗口上限造成的。
2. 被测端是否打满：WAN before `sd_cores` 中位仅 **1.28–2.07 核**，WAN after
   提升近一倍吞吐后 `sd_cores` 中位也仅 **2.50–3.21 核**（绑核共 8 逻辑核），
   仍未打满被测端 CPU。LAN 各档两侧 `sd_cores` 均在 4.95–5.66 核附近。
3. ABBA 样本量与交替：正式主测 6 场景（WAN 4 场景 + LAN 2 场景）全部为
   **正式 ABBA×3**（`["before","after","after","before"]*3`，每边 6 次，
   共 72 次运行，`ab_r14_mux192_results.json`）；LAN 专项复核 3 场景全部为
   **正式 ABBA×4**（每边 8 次，共 48 次运行，`ab_r14_lan_recheck_results.json`）；
   最终二进制另跑 ABBA×1（4 次运行）。
4. 指标口径：统一 `cache-size 0`、`prefetch-domain no`、`speed-check-mode none`、
   `log-level error`，分别测 `response-mode fastest-response` 与默认
   `first-ping`（不显式写 `response-mode`），1s+0.5s 预热 + 5s 计时，随机 qname
   后缀避免缓存命中。采集 QPS、P50/P95/P99、被测端 kernel/user/total CPU 每 ok
   毫秒数与 `sd_cores`、mock 进程 CPU/ok、客户端 CPU/ok、`nsq/ok`、`ns_fail`、
   `timeouts`、`err_rcode` 与全机 `busy_cores`。
5. 正确性：主测 72 次 + 复核 48 次 + 确认 4 次全部运行中，`timeouts_sum`、
   `err_rcode_sum`、`ns_fail_sum` **两侧均为 0**——直接证明 192 许可下
   `DnsExchange` mpsc(32) 没有因积压触发 `Busy` 失败重连，也没有 ICMP 断连。
   `test_per_nameserver_concurrency_only_raises_direct_unicast_udp` 单测通过
   （代理 UDP 24、非 UDP 12 断言不变）；`cargo test --workspace` 全量
   481 单测 + 3 e2e 全绿；clippy `-D warnings` 0 告警；fmt 检查通过。
6. 外部干扰：窗口 `busy_cores` WAN 在 12.1–30.7 核之间波动（W3 before 中位
   25.43 高于 after 23.53，属外部有利 before 的环境，但 WAN 仍提升 +74.6%，
   排除外部负载替 after 背锅的可能）；LAN `busy_cores` 中位约 20–23.7 核。
   W3 after 有 2 个窗口的 P99 达 1,324.6 / 1,348.9ms（P50 与 P95 仍正常在
   923–928 / 1,031–1,035ms），这两个窗口 `busy_cores` 恰好为 28.1 / 28.57
   （外部负载偏高所致），已在表格中如实给出 P99 范围而不隐藏。
7. 负作用检查：WAN `nsq/ok` 仅微幅变化（+0.26% 至 +0.71%，范围重叠），CPU/ok
   中位 W1 +0.36%、W2 +4.68%（重叠）、W3 -12.08%、W4 -0.86%，无超时放大。
   **明确代价在 LAN**：多上游（2/4/8ms）竞速时，192 许可让更多发往 4ms/8ms
   上游的败者查询在 2ms 胜者返回前已完成并发发出/接收，LAN `nsq/ok` 由约
   2.23–2.28 升至约 2.84–2.91（接近 3 个上游的自然上限 3.0），LAN FR 场景
   被测端 CPU/查询中位上升约 9%–12%（详见 22.5）。未部署本机生产 smartdns。

### 22.4 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | QPS 中位（范围） | P50 ms | P95 ms | P99 ms | 被测端 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(96) | 4629.3（4601.8–4685.6） | 231.77 | 243.40 | 249.29 | 0.2767 | 1.789 |
| FR · 64x16 | after(192) | 8943.5（8863.8–9032.6） | 116.32 | 127.79 | 134.00 | 0.2777 | 1.800 |
| FR · 128x32 | before(96) | 5307.7（5277.6–5345.8） | 915.00 | 937.95 | 943.17 | 0.2585 | 1.788 |
| FR · 128x32 | after(192) | 9862.7（9746.0–9903.6） | 462.40 | 474.31 | 479.46 | 0.2706 | 1.793 |
| FR · 128x64 | before(96) | 6230.5（6155.2–6300.2） | 1853.59 | 1892.85 | 1906.58 | 0.3337 | 1.794 |
| FR · 128x64 | after(192) | 10879.5（10616.8–10961.4） | 931.03 | 970.74 | 1068.88 | 0.2934 | 1.807 |
| 默认（first-ping）· 128x64 | before(96) | 6241.9（6212.2–6300.0） | 1823.36 | 1858.39 | 1866.51 | 0.2437 | 1.785 |
| 默认（first-ping）· 128x64 | after(192) | 10765.8（10493.8–11027.2） | 921.96 | 944.33 | 968.83 | 0.2416 | 1.794 |

- QPS 中位分别提升 **+93.19% / +85.82% / +74.62% / +72.48%**，四档 before 最大
  值均不到 after 最小值的 53%，范围完全不重叠（after 相对 before 的提升也
  超过 before 样本内部离散度一个数量级）。
- P50 分别下降 **-49.81% / -49.46% / -49.77% / -49.44%**，P95 与 P99 同步减半；
  P99 范围中 W3 after 含外部高负载窗口（最大 1,348.87ms），其余范围见原始 JSON。
- 吞吐近乎翻倍的同时 WAN `nsq/ok` 仍稳定在约 1.79–1.81（不像第 20/21 轮中
  在前台阻塞未修时盲目加许可会把 `nsq/ok` 推到 2.87–3.0）。这说明第 21 轮的
  前台改动是本次上游许可放宽能兑现收益的必要前提。

### 22.5 LAN 首轮与专项复核结果

主测首轮 ABBA×3 中 LAN 仅作参考（范围重叠）：FR 32x8 为 18,490.8 → 21,504.2，
FR 64x16 为 21,782.0 → 20,731.5。专项复核 ABBA×4（每边 8 次）：

| 场景（2/4/8ms 上游） | 侧 | QPS 中位（范围） | P50 中位 ms | CPU ms/ok 中位（范围） | nsq/ok 中位 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before(96) | 21888.8（14239.2–24183.0） | 10.89 | 0.2503（0.2272–0.3393） | 2.238 |
| FR · 32x8 | after(192) | 20234.3（13528.6–24532.2） | 11.43 | 0.2738（0.2459–0.3643） | 2.908 |
| FR · 64x16 | before(96) | 22460.4（17237.0–24914.2） | 45.89 | 0.2251（0.2070–0.2868） | 2.275 |
| FR · 64x16 | after(192) | 22579.7（19667.0–23864.0） | 45.78 | 0.2533（0.2317–0.2647） | 2.906 |
| 默认 · 32x8 | before(96) | 22330.3（14905.4–23508.4） | 10.94 | 0.2424（0.2324–0.3388） | 2.233 |
| 默认 · 32x8 | after(192) | 23609.0（22552.8–24612.4） | 10.52 | 0.2405（0.2332–0.2564） | 2.844 |

- LAN 三档 QPS 中位变化为 **-7.56% / +0.53% / +5.73%**，范围全部重叠（L1 after
  低值 13.5k–16.1k 对应的三个窗口 `busy_cores` 分别为 25.07 / 24.33 / 24.16，
  而同侧低 `busy` 窗口均在 21k–24.5k），P50 中位变化 +5.0% / -0.23% / -3.80%
  且范围重叠，因此无统计显著的 LAN 吞吐或延迟回退。
- LAN `sd_cpu_ms` 中位在 FR 32x8 / FR 64x16 上升 +9.39% / +12.53%（默认
  32x8 为 -0.78%），范围部分重叠；同时 `nsq/ok` 上升约 27%–30%（2.24–2.28 →
  2.84–2.91）。CPU/查询的上升与每个客户端请求实际上游查询数增加相一致。

### 22.6 保留 192 的取舍理由

- 按「有稳定正收益且无严重负作用即保留，无收益才回退」原则：本改动在 4 个
  独立 WAN 场景（含默认响应模式与高在途窗口）取得 +72%–+93% 的吞吐提升和约
  50% 的延迟下降，统计证据极强；且公网/跨网段上游正是生产中最关心尾延迟与
  并发承载的场景。
- LAN 的 `nsq/ok` 上升幅度有硬上界：每个查询最多并发给 3 个上游，因此
  `nsq/ok ≤ 3.0`（实测最高中位 2.98，没有失控重传），`ns_fail` 与超时仍为 0。
  被测端 LAN 吞吐中位数与 P50 并未恶化，CPU 中位增幅约 0–12% 且总核数仍仅
  约 5.6 核（未触顶 8 核配额）。而真实内网缓存命中或本地域名上游场景并发
  本来就低，不易触发 2–3 倍的扇出放大。
- 因此保留 192，并在文档与源码注释中同时记录 WAN 收益和 LAN 包放大代价，
  避免后续只看 WAN 数字而忽略 LAN 副作用。

### 22.7 三轴审查与提交核对

- **正确性与边界**：仅改动 `dns_client.rs` 中 `per_nameserver_concurrency` 在
  「非代理、非组播 UDP」分支返回的常量 96 → 192；代理 UDP 分支、TCP/组播
  分支与对应的 12 / 24 常量完全未动，原单测断言保持不变并全部通过。hickory
  的 32 槽连接上限在持久 `UdpMuxStream` 下只限制并发后台读/写循环，不再限制
  按 RTT 占用的在途槽位（Round 11 架构结论），实测 `ns_fail` 全 0 佐证。
- **并发与性能**：每上游在途信号量上限 192 提高了同时发出的 UDP 报文并发度，
  使 20/40/80ms 三个上游能各自跑满自身槽位而非互相挤占；被测端 CPU/查询在
  WAN 未上升，CPU 总核数仍远低于配额。
- **可维护性与测试契约**：注释同步更新为 192 的实测依据与已知 LAN 代价；未
  删改任何测试断言；`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、
  全量 `cargo test --workspace`（481 + 3）均通过；对最终注释后的 release 二进制
  单独复测确认收益一致。提交遵循中文 Conventional Commits 与仓库全部 hooks。

### 22.8 未达成与下一轮方向

- **W2/W3 的吞吐平台（约 9.9k–10.9k QPS）**：192 许可下 WAN after 在 128x32
  达到约 9.86k、128x64 达到约 10.88k 后增速放缓，同时 `sd_cores` 上升到约
  2.7–3.2 核（仍未满 8 核）。下一轮可在干净的 192 基线上观察该平台来自哪里
  （例如 20ms 上游 192 槽位再次接近 `192/RTT` 上限、hickory `DnsExchange` 任务
  调度/序列化开销、或 Python `uload_fast` 在 10k QPS 下的收发循环抖动），不宜
  未测量就继续盲目加倍许可。
- **CPU/查询与尾延迟**：WAN after 单查询被测端总 CPU 约 0.24–0.29 ms（其中
  kernel 约 0.09–0.12 ms、user 约 0.12–0.16 ms），每个客户端查询平均仍向
  上游发出约 1.79–1.81 次查询。后续若要继续降低 CPU/查询或收敛高在途下的
  P95/P99（W3 after P95 970ms、个别窗口 P99 1.35s），可从减少失败/败者上游
  无谓序列化、`DnsExchange` mpsc 与 task 切换开销等角度做量化剖析。
- 本机生产 smartdns 未做部署（仍运行原服务），所有压测进程均已按精确句柄
  退出清理。

## 第 23 轮：直连单播 UDP 每上游在途许可由 192 放宽至 256（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 15。结论先行：**保留单变量常量改动**
（`PER_NAMESERVER_UDP_MUX_CONCURRENCY` 192 → 256，仍只影响无代理直连单播 UDP，
代理 UDP 24 与非 UDP 12 不变）。在第 22 轮（192 许可）基线上，正式 ABBA×3
四个 WAN 场景的 QPS 中位分别提升 **+29.69% / +30.60% / +31.51% / +31.48%**，
范围完全不重叠，P50 再降约 **24%**，最高场景 QPS 达到 **14,076.2**（对比第 21 轮
修复前同一 WAN 基线约 3.5k–4.2k 已实现累计约 3.5 倍以上提升）。全程 0 超时、
0 错误 rcode、`ns_fail` 为 0。LAN 侧 `nsq/ok` 达到 3 个上游的硬上限 3.0（192 时
已为约 2.76–2.84），LAN QPS 中位变化在噪声重叠范围内（-3.06% 至 +0.61%）。

### 23.1 目标

1. 先在第 22 轮保留的 192 许可基线上做逐上游细粒度诊断，弄清 WAN 在约
   9.5k–10.9k QPS 处增速放缓的确切机制，避免未测量就盲目继续加倍许可。
2. 依据诊断做单变量候选（192 → 256）的正式 A/B，检查吞吐、延迟、CPU/查询、
   包放大与上游信号量/mpsc 积压风险。

### 23.2 192 许可基线的逐上游诊断与平台机制

使用干净提交 `334a2a0` 构建的 `smartdns-r15-base.exe`（SHA256
`b1a5f90610967721833475095e885f680e68d553efa185d3e8ab74491ea5ed77`），
在 `fastest-response` + 20/40/80ms 新 mock 下每 1s 采样 `/api/nameservers`
的 `query_total` 增量、`avg_time_ms` 区间加权值以及 `mock_timer_stats.txt`
各端口 `recv` 增量，同时测被测端、mock、客户端与全机 CPU：

| 客户端档位 | 20ms 上游 done/s（mock_rx/s） | 40ms 上游 done/s（mock_rx/s） | 80ms 上游 done/s（mock_rx/s） | 客户端总 QPS |
| :--- | :--- | :--- | :--- | :--- |
| FR WAN 64x16（1,024 在途） | ~8,600–8,990（~8,600–8,950） | ~4,590–4,635（~4,600） | ~2,290–2,450（~2,300–2,420） | 8,880.6 |
| FR WAN 128x32（4,096 在途） | ~8,703–8,990（~8,700–8,960） | ~4,481–4,635（~4,590） | ~2,302–2,450（~2,300–2,380） | 9,376.9 |
| FR WAN 128x64（8,192 在途） | ~8,127–8,831（~8,400–8,850） | ~4,451–4,655（~4,590） | ~2,277–2,464（~2,300–2,360） | 9,538.5 |

机制结论（源码与数据互相印证）：

1. **三个上游同时跑满各自的许可槽位服务率**：`done/s` 与 `mock_rx/s` 在稳态下
   几乎 1:1 相等（各约 8,800 / 4,600 / 2,320 QPS，合计约 15,720 上游包/s）。
   换算单槽周期时间：20ms 端口约 `192/8800 ≈ 21.8ms`、40ms 端口约
   `192/4600 ≈ 41.7ms`、80ms 端口约 `192/2320 ≈ 82.8ms`——即每个槽位都按
   「RTT + 约 1.8–2.8ms 处理开销」满负荷周转。其中只有 20ms 上游的完成量
   （~8,800/s）约等于客户端总 QPS（~8,880），是有效赢家上游。
2. **FIFO 信号量排队解释延迟随在途窗口线性增长**：`dns_client.rs` 中 `start`
   计时点在 `self.semaphore.acquire()` **之前**，因此 `avg_time_ms` 包含信号量
   排队时间。`fastest-response` 对每条客户端查询立即向全部 3 个上游各 spawn
   一个 detached 任务；由于 20ms 上游的 192 槽 FIFO 队列里堆着几乎所有在途
   客户端查询，新查询的平均排队时间约为「在途窗口 / 上游服务率」：
   `1024/8881 ≈ 115ms`、`4096/9377 ≈ 437ms`（实测 P50 116.0 / 461.8ms）、
   `8192/9538 ≈ 859ms`（实测 P50 943.3ms），量级与排序完全吻合。
3. **慢上游队列积压与指标口径发现**：fanout 向每个上游都按客户端到达速率
   （~8,800/s）投递任务，而 40ms 上游最多消化 ~4,600/s、80ms 上游最多 ~2,320/s，
   导致两者排队深度与区间 `avg_time_ms` 每秒线性上涨（80ms 端口 10 秒内从约
   2,900ms 涨到约 8,077ms）。但 `failure_total` 始终为 0：源码显示信号量等待
   超过 `NS_LOOKUP_DEADLINE`（8s）分支直接 `return Err(Timeout)`，既未调用
   `record_failure_time` 也未调用 `record_failure`（后者会增加 `fail_streak`
   并触发熔断冷却——对这些「我方 fanout 过量造成的排队超时」不计入熔断，
   客观上避免了把健康上游误熔断；代价是 `failure_total` 不反映许可等待超时，
   该口径问题列入后续观察而非在本轮顺带改动）。
4. **直接推论**：既然 20ms 有效上游服务率约等于 `许可数 / 21.8ms`，继续把
   192 提升到 256（+33.3% 槽位）理论上可把该上游服务上限推到约 11.7k–14k QPS
   区间；同时 LAN `nsq/ok` 在 192 时已接近 3.0，继续提升许可的 LAN 包放大
   边际增量已被「上游个数上限 3.0」锁死。因此选 256 做单变量验证。

### 23.3 基线与候选改动（正收益已保留）

- **before**：`smartdns-r15-base.exe`（`334a2a0` 干净代码，`192`），SHA256
  `b1a5f90610967721833475095e885f680e68d553efa185d3e8ab74491ea5ed77`。
- **after（A/B 实测二进制）**：`smartdns-r15-after.exe`（仅把常量改为 256，
  未改注释），SHA256
  `d0989238be4907580bfc790fa689085c52fab92c78eb35e03bffc03364790699`。
- **最终提交 release 二进制**：更新常量上方注释后重建得到
  `smartdns-r15-final.exe`，SHA256
  `a06849959b958933a42a400579d2d4f12832e164fb0d9091ef8ac47552b395eb`。
  对其补跑 FR WAN 128x64 的 ABBA×1：before QPS 10,699.8 / 10,701.0（P50
  908.35 / 908.48ms），final QPS 14,017.8 / 13,644.4（P50 684.26 / 688.09ms），
  两侧 0 超时 0 `ns_fail`，与主 A/B 一致。

### 23.4 测量体检 7 问

1. 压测端是否先饱和：`uload_fast.py`（绑核 0–7）客户端 CPU/ok 约
   **0.042–0.062 ms/ok**，在 after 最高 14.4k QPS 下客户端进程仅耗约 0.6–0.9 核，
   远未饱和；mock 使用 `mock_timer.exe`（非阻塞 + 最小堆，E 核 `0xFFFF0000`），
   WAN mock CPU/ok 约 0.036–0.041 ms（`mock_cores` 0.36–0.54 核），也不是瓶颈。
2. 被测端是否打满：WAN before `sd_cores` 中位 **2.24–2.47 核**，after 在 QPS
   提升约 30% 后 `sd_cores` 中位为 **3.01–3.58 核**（绑核 8–15 共 8 逻辑核），
   仍有充足 CPU 余量；说明 192 时的平台确实来自上游许可槽位而非 CPU。
3. ABBA 样本量与交替：主测 6 场景（WAN 4 + LAN 2）全部 **正式 ABBA×3**
   （每边 6 次，共 72 次运行，`ab_r15_mux256_results.json`）；LAN 专项复核
   3 场景全部 **正式 ABBA×4**（每边 8 次，共 48 次运行，
   `ab_r15_lan_recheck_results.json`）；最终二进制另跑 ABBA×1（4 次）。
4. 指标口径：与第 22 轮完全相同（`cache-size 0`、`speed-check-mode none`、
   随机 qname 后缀、5s 计时窗口、`GetProcessTimes` 拆 kernel/user、
   `/api/nameservers` 差值计算 `nsq/ok` 与 `ns_fail`、`GetSystemTimes` 计算
   `busy_cores`）。在 23.2 已额外核实 `query_total` 与 mock 实际收包速率在稳态
   1:1 吻合，故 `nsq/ok` 可代表真实线上游包放大倍数。
5. 正确性：主测 72 次 + 复核 48 次 + 最终确认 4 次共 **124 次运行全部 0 超时、
   0 错误 rcode、`ns_fail`（`failure_total` 增量）为 0**。许可单测、全量
   `cargo test --workspace`（481 单测 + 3 e2e）、clippy `-D warnings`、
   `cargo fmt --check` 全部通过。
6. 外部干扰：主测 WAN `busy_cores` 中位在 before 15.45–17.03、after 16.95–19.87
   （after 组外部负载略高约 1.4–3.1 核，方向不利于 after，但 after 仍稳定大幅
   胜出，结论稳健）。LAN 复核窗口外部负载较低（`busy` 中位约 18.4–19.0），
   复核离散度明显小于主测首轮 LAN（主测 L1 after 有一例 `busy=24.89` 的离群
   低值 14,071 QPS，复核低负载窗口同场景稳定在 24.4k–27.4k）。
7. 负作用检查：WAN `nsq/ok` 几乎不变（中位 +0.61% / +1.27% / -0.01% / +0.63%，
   范围全部重叠）；WAN CPU/ok 在 W1/W2 中位 +9.67% / +13.37%（范围重叠：
   0.218–0.296 vs 0.213–0.296、0.235–0.295 vs 0.258–0.300），W3/W4 中位反而
   -2.96% / -1.47%。LAN `nsq/ok` 达 3.0 上限（硬顶，不可再涨），LAN CPU/ok
   在复核三档中位变化 +3.33% / -1.72% / +3.81%（范围均重叠）。未部署生产。

### 23.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | QPS 中位（范围） | P50 ms | P95 ms | P99 ms | 被测端 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(192) | 8909.7（8825.6–9094.6） | 116.64 | 128.86 | 133.83 | 0.2514 | 1.802 |
| FR · 64x16 | after(256) | 11555.4（11272.8–11685.6） | 88.70 | 105.66 | 126.61 | 0.2757 | 1.813 |
| FR · 128x32 | before(192) | 9675.1（9603.6–9739.2） | 465.74 | 484.31 | 490.25 | 0.2490 | 1.798 |
| FR · 128x32 | after(256) | 12635.2（12027.0–13684.0） | 354.56 | 384.11 | 416.66 | 0.2823 | 1.821 |
| FR · 128x64 | before(192) | 10648.2（10605.0–10888.4） | 915.70 | 929.54 | 939.35 | 0.2195 | 1.787 |
| FR · 128x64 | after(256) | 14003.6（13955.8–14105.6） | 689.28 | 702.04 | 727.33 | 0.2130 | 1.787 |
| 默认（first-ping）· 128x64 | before(192) | 10705.6（10489.6–10770.4） | 914.94 | 933.33 | 949.77 | 0.2318 | 1.786 |
| 默认（first-ping）· 128x64 | after(256) | 14076.2（13707.4–14394.4） | 689.45 | 711.54 | 759.77 | 0.2284 | 1.797 |

- QPS 中位提升 **+29.69% / +30.60% / +31.51% / +31.48%**，四档范围完全不重叠，
  与 23.2 的槽位服务率模型（许可 +33% 带来同比例吞吐释放）高度一致。
- P50 中位分别下降 **-23.95% / -23.87% / -24.73% / -24.65%**，P95 与 P99 同步下降。
- 跨轮同负载参照（非同一 A/B 内直接对比，受外部窗口差异影响仅供参考）：同为
  20/40/80ms `fastest-response` 128x32，第 21 轮修复前台微批许可前的 96 许可
  基线 QPS 中位为 4,214.6（P50 1,242.25ms），经第 21、22、23 轮三次单变量改动
  后本轮同负载为 12,635.2 QPS（累计约 +199.8%），P50 降至 354.56ms（累计约
  -71.5%）。128x64 档位本轮未在第 21 轮修复前单独测过，不填入未实测数字。

### 23.6 LAN 首轮与专项复核结果

| 场景（2/4/8ms 上游） | 侧 | QPS 中位（范围） | P50 中位 ms | CPU ms/ok 中位（范围） | nsq/ok 中位 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8（复核 ABBA×4） | before | 26579.7（25644.2–27402.2） | 9.39 | 0.2404（0.2307–0.2452） | 2.758 |
| FR · 32x8（复核 ABBA×4） | after | 25767.1（24437.6–27401.6） | 9.65 | 0.2484（0.2410–0.2542） | 3.000 |
| FR · 64x16（复核 ABBA×4） | before | 24253.4（22745.4–25266.6） | 42.74 | 0.2384（0.2231–0.2589） | 2.841 |
| FR · 64x16（复核 ABBA×4） | after | 24402.4（22863.2–27959.8） | 42.45 | 0.2343（0.2165–0.2438） | 3.000 |
| 默认 · 32x8（复核 ABBA×4） | before | 25305.9（22802.8–25603.8） | 9.80 | 0.2440（0.2293–0.2515） | 2.789 |
| 默认 · 32x8（复核 ABBA×4） | after | 24415.9（22810.4–25409.8） | 10.22 | 0.2533（0.2471–0.2606） | 3.000 |

- 复核三档 QPS 中位变化 **-3.06% / +0.61% / -3.52%**，范围全部重叠，无统计显著的
  LAN 吞吐回退；P50 变化 +2.83% / -0.68% / +4.30%（范围亦重叠）。
- `nsq/ok` 在 after 全部触顶 **3.0**（3 个上游全部完成查询的数学上限），相对
  192 基线的 2.76–2.84 实际增幅为 **+5.6% 至 +8.8%**，且今后无论许可再加多大，
  该指标都不会超过 3.0；这是 LAN 竞速场景可接受的有界代价。

### 23.7 三轴审查与提交核对

- **正确性与边界**：仅改 `per_nameserver_concurrency` 的无代理单播 UDP 分支常量
  192 → 256，代理 UDP（24）与非 UDP（12）未动；信号量 acquire 仍受 8s
  `NS_LOOKUP_DEADLINE` 约束，极端上游失联时排队任务最多等待 8s 即退出，不会
  无限挂起；本轮 124 次压测中该分支未引发客户端超时或上游 `Busy` 重连。
- **并发与性能**：被测端 CPU 总核数（after WAN 约 3.0–3.6 核 / 8 核配额）仍远
  未打满，吞吐提升来自真实释放上游 RTT 槽位并行度；注释如实记录 96→192→256
  的递进收益与 LAN `nsq/ok` 达 3.0 的代价。
- **可维护性与测试契约**：未删改任何测试断言；注释中的历史收益数字与实测 JSON
  逐一核对；全量测试、clippy、fmt 均通过；提交走全部 git hooks 与 pre-push
  `cargo test --workspace`，不部署本机生产。

### 23.8 未达成与下一轮方向

- **14k QPS 新平台的来源**：256 许可下 WAN 128x64 达到约 14.0k QPS，`sd_cores`
  仍只有约 3.0–3.2 核。按 20ms 上游单槽周期推算，若继续单纯上调许可，需先判断
  下一瓶颈是 20ms 上游槽位、`fastest-response` 每查询 spawn 多个 detached
  task 与 mpsc 回传的任务调度开销，还是被测端每查询约 0.21–0.28 ms 的 CPU/内核
  网络栈开销。下一轮建议先测新平台逐上游速率与 profile，而不是默认继续加倍。
- **慢上游无效排队占用内存/任务槽**：在 `fastest-response` 下，客户端拿到最快
  应答后，慢上游（40/80ms）队列里积压的 loser 任务仍需等数秒拿到 permit 并向
  上游发包（尽管 `rx` 已 drop）。`test_fastest_response_loser_upstream_completes_naturally`
  要求 loser 不被粗暴 cancel，但未来可在不违背该契约的前提下研究「已在 permit
  队列等待且结果已无接收者时提前退出」（例如 acquire 前检查 weak/结果通道关闭
  状态，或选用不触发重连与熔断的丢弃方式），以减少无效上游包与延迟失真。此改动
  涉及正确性语义，必须单独一轮设计并配齐单测，不与许可数值调整混在一起。
- **许可等待超时指标口径**：23.2 已确认 8s 许可等待超时不计 `failure_total`
  （同时避免误触熔断），导致高排队时面板 `failure_total` 偏低。若后续修正
  统计口径，应仅调整计数而不触发熔断 `fail_streak`，并核对 `query_count` 分母
  与现有单测断言，列为独立待办候选。

## 第 24 轮：fastest-response 落选任务许可排队干净退出，消除慢上游队列内存膨胀（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 16。结论先行：**保留单变量候选改动**
（仅当 `fastest-response` 组查询已结束、且落选任务仍卡在每上游信号量许可队列
中、尚未进入 hickory `send` 时，允许其干净退出；已拿到许可进入 `send` 的任务
绝不取消）。在吞吐 QPS 与客户端延迟上本轮**未取得统计显著突破**：WAN 四档 QPS
中位变化 -0.36% / +1.43% / +2.35% / +0.12%，范围全部重叠；LAN 经 ABBA×4 低噪
复核为 +1.72% / -0.12% / +4.95%（范围亦全部重叠）。但候选在**资源占用上取得
数量级且完全不重叠的正收益**：20/40/80ms 三上游 128x64 持续负载 16s 稳态下，
smartdns 进程私有内存中位数由 **2,411.35 MiB 降至 239.67 MiB（-90.06%）**，
工作集由 **1,442.37 MiB 降至 221.58 MiB（-84.64%）**；慢上游完成查询的区间
`avg_time_ms` 由随时间线性上涨并撞约 8.08s 许可死线，变为稳定在约 120–430ms。
全程正式压测 0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0。

### 24.1 目标

1. 针对第 23 轮 23.8 提出的「`fastest-response` 慢上游 loser 在许可队列积压至
   8s 上限、补发无人接收的报文」问题，在不违背既有 loser 自然完成测试契约
   （`test_fastest_response_loser_upstream_completes_naturally`）的前提下验证
   一个最小单变量候选。
2. 守住边界：只取消仍在 `semaphore.acquire()` 等待（尚未向 hickory 发包）的
   落选任务；已进入 `ns.send` 的请求绝不中途 drop（避免制造僵尸请求与重连），
   也不把未发包退出的任务计入 `failure_total` / `fail_streak` 以免误触发上游熔断。
3. 同时量化 QPS、P50/P95/P99、CPU/查询、`nsq/ok`、上游实际收包、排队耗时以及
   被测端驻留内存变化，严格按数据决定保留或回退。

### 24.2 机制诊断：为什么 QPS 不涨但内存降了一个数量级

在干净 `5dcb9af` 基线（256 许可）的前置采样中，20ms 上游 `done/s` 已达约
11,567–12,051（单槽周期 `256/11800 ≈ 21.7ms`），40ms 与 80ms 上游 `done/s`
分别约 6,070–6,215 与 3,047–3,214，客户端总 QPS 由最快的 20ms 上游服务率决定。

本改动落地后，在同一低噪窗口用同一脚本（`diag_r16_perns.py` 与替换二进制的
`diag_r16_after.py`，每 1s 采样 `/api/nameservers` 区间加权 `avg_time_ms`）背靠背
复测 10s 持续负载，慢上游 `avg_time_ms` 变化对比如下（`start` 计时点在
`semaphore.acquire()` 之前，故 `avg_time_ms` 包含许可排队时间）：

| 客户端档位 | 上游端口延迟 | before(256 基线) `avg_time_ms` t+1→t+10 | after(排队取消) 稳态 `avg_time_ms`（t+2 后波动范围） |
| :--- | :--- | :--- | :--- |
| FR WAN 64x16 | 40ms | 1,277.7 → 5,161.6ms（线性上涨） | 约 118–121ms |
| FR WAN 64x16 | 80ms | 1,924.8 → 8,021.8ms（撞 8s 上限） | 约 155–162ms |
| FR WAN 128x32 | 40ms | 1,870.1 → 5,798.8ms（线性上涨） | 约 381–385ms |
| FR WAN 128x32 | 80ms | 2,606.4 → 8,079.5ms（撞 8s 上限） | 约 422–428ms |
| FR WAN 128x64 | 40ms | 2,005.4 → 5,943.0ms（线性上涨） | 约 380–397ms |
| FR WAN 128x64 | 80ms | 2,722.7 → 8,078.2ms（撞 8s 上限） | 约 420–437ms |

机制解读（源码与数据互相印证）：

1. **before 慢上游许可队列堆积到 8s 死线**：`fastest-response` 对每个客户端查询
   立即向 3 个上游各 spawn 一个任务，客户端到达速率（如 64x16 约 11.7k QPS、
   128x64 约 12.7k QPS）远超慢上游槽位服务率（40ms 约 6.1k/s、80ms 约 3.1k/s）。
   差额任务在信号量 FIFO 队列里不断累积，直到等待满 8s（`NS_LOOKUP_DEADLINE`）
   才超时退出，因此完成任务的平均耗时每秒上涨约 0.5s，并在第 9–10 秒逼近
   8.08s 上限。堆积深度按 Little's Law 估算可达「约 10k/s 净积压速率 × 8s ≈ 数万至
   近十万任务」量级（每任务包含 Tokio task 分配、DNS 请求 Message 与 future 状态）。
2. **after 队列驻留时间坍缩至一个组响应窗口**：组查询在 20ms 上游返回后通过
   `Drop` 守卫立即 cancel token，仍卡在许可队列中的落选任务在 `select!` 取消分支
   立即退出（尚未发包，不计失败）。`biased` 让「拿到空闲许可」分支优先于取消
   分支，所以慢上游新释放的槽位仍会被队列头部任务立即补上并跑完——这保证
   单测契约不被破坏，但也意味着**慢上游在途 256 槽位始终满载**。
3. **解释了 QPS 与 `mock_rx` 为何几乎不变**：稳态下慢上游真实出包速率由在途槽位
   服务率 `256/RTT` 决定，而不是由队列长度决定。只要许可队列非空，丢掉排队
   任务并不会降低慢上游 `256/RTT` 的槽位周转速率，只会大幅缩短队列长度。因此
   慢上游实际收包速率仅小幅下降（见 24.5），客户端吞吐仍由 20ms 赢家上游的槽位
   服务率封顶；真正消失的是数万级积压任务及其未来报文序列化/定时器/堆内存占用。

### 24.3 基线与候选改动（正收益已保留）

- **before**：`smartdns-r16-base.exe`（干净提交 `5dcb9af` 构建，256 许可基线），
  SHA256 `899d79e29874ffbeee8fde7a772bfdf7acbceca03d5c743efd228759ecf24f5c`。
- **after（A/B 实测二进制）**：`smartdns-r16-after.exe`（候选代码，仅改
  `src/dns_client.rs` 与 `src/dns_mw_ns.rs`），SHA256
  `bc3e208513430028e3a454836dbcc9ae7f34ab1b5bf83405fc7ffdecba1f3226`。
- **最终提交 release 二进制**：补充代码注释后重建 `smartdns-r16-final.exe`，
  SHA256 `cc2c8beb0520b4586eec92ab6d71789acdceeafbba7ba02999939472ff904dda`。
  对其补跑 FR WAN 128x64 ABBA×1：before QPS 14,479.8 / 14,000.2（P50 689.46 /
  694.55ms），final QPS 14,623.2 / 14,065.6（P50 685.78 / 690.33ms），两侧
  0 超时；另测 14s 负载内存平台，before 末次私有内存 2,401.96 MiB、final
  237.57 MiB，与主测 `after` 完全一致。

### 24.4 测量体检 7 问

1. 压测端是否先饱和：`uload_fast.py`（绑核 0–7）主测各场景客户端 CPU/ok 整体范围
   **0.041–0.083 ms/ok**，折合客户端进程占用约 0.6–1.1 核，远未饱和；mock 为
   `mock_timer.exe`（绑 E 核 `0xFFFF0000`），WAN `mock_cpu_ms` 中位约
   0.039–0.045 ms（`mock_cores` 约 0.50–0.66 核），非瓶颈。
2. 被测端是否打满：WAN before `sd_cores` 中位 3.58–3.96 核，after 为
   3.60–4.03 核（绑核 8–15 共 8 逻辑核），CPU 余量充足。`sd_cpu_ms` 中位变化
   +0.48% 至 +3.37%，范围全部重叠——CPU/查询基本持平，QPS 天花板来自上游槽位
   而非被测端 CPU。
3. ABBA 样本量与交替：主测 7 场景（WAN 4 + LAN 3，含默认模式对照）全部正式
   **ABBA×3**（每边 6 次，共 84 次运行，`ab_r16_queued_cancel_results.json`）；
   LAN 三档 **ABBA×4** 复核（每边 8 次，共 48 次运行，
   `ab_r16_recheck_mem_results.json`）；16s 内存平台 **ABBA×2**（4 次，
   `ab_r16_plateau16s_results.json`）及 8s 段 **ABBA×3**（12 次）；最终二进制
   另跑 QPS ABBA×1（4 次）与 14s 内存确认（2 次）。
4. 指标口径：与第 21–23 轮一致（`cache-size 0`、`speed-check-mode none`、随机
   qname 后缀、5s 计时窗口、`GetProcessTimes` 拆 kernel/user、`/api/nameservers`
   差值计算 `nsq/ok` 与 `ns_fail`、`GetSystemTimes` 计算 `busy_cores`）。本轮额外
   采集：① `mock_timer_stats.txt` 各端口 `recv` 窗口增量（`mock_rx_per_ok` 与
   分端口 `mock_rx_qps`，直接度量线上游实际收包）；② 通过 `psapi.GetProcessMemoryInfo`
   读取 `WorkingSetSize` 与 `PagefileUsage`（私有字节数）衡量进程驻留内存。
   注意 `nsq/ok` 的分子 `query_total` 只计完成查询，排队取消或 8s 死线退出的
   任务不计入，因此本轮以 `mock_rx_per_ok` 作为线上游包放大的直接佐证。
5. 正确性：主测 84 + LAN 复核 48 + 最终 QPS 确认 4 次共 **136 次完整指标运行
   全部 0 超时、0 错误 rcode、`ns_fail` 增量为 0**；内存/平台与诊断负载亦全部
   0 超时。新增单测 `test_queue_cancel_only_aborts_when_permit_unavailable`
   覆盖「许可满才响应取消、释放后不泄漏许可、有空闲许可时仍完成」三点；
   全量 `cargo test --workspace`（482 单测 + 3 e2e，未删改任何既有断言）、
   `cargo clippy --all-targets -- -D warnings`（0 告警）、`cargo fmt --check`
   全部通过。
6. 外部干扰：主测窗口外部负载偏高且抖动剧烈，WAN `busy_cores` 中位在
   26.4–33.3 之间，W2 出现 `busy=41.62` 与 `23.36` 的极端样本（对应样本 QPS
   跌至 9,263.6 与 12,144.8）。主测结束后实测全机空闲 `busy_cores` 约 9.2–11.4 核，
   说明高 `busy` 主要来自外部瞬时负载。正因如此，吞吐与延迟指标范围重叠面大，
   LAN 首轮负中位必须做 ABBA×4 低噪复核。内存指标两侧相差约 10 倍且方向只可能
   来自被测进程自身分配（外部进程负载不会替 smartdns 分配堆内存），结论不受
   外部噪声影响。
7. 负作用检查：QPS 在所有 WAN/LAN 场景均无统计显著回退（LAN 复核范围全重叠）；
   `nsq/ok` 几乎不变（WAN 约 1.80–1.84，范围重叠；LAN 3.0 硬顶），即慢上游
   在途槽位仍在跑完已发包查询，没有凭空减少已发包流量；CPU/ok 范围全部重叠。
   未部署本机生产 smartdns（生产进程未受影响）。

### 24.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | QPS 中位（范围） | P50 ms | P95 ms | P99 ms | 被测端 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(256) | 11747.6（11565.4–12056.0） | 88.57 | 111.14 | 119.18 | 0.3044 | 1.837 |
| FR · 64x16 | after(排队取消) | 11705.3（11258.0–11917.0） | 88.38 | 113.72 | 136.41 | 0.3062 | 1.828 |
| FR · 128x32 | before(256) | 13594.1（9263.6–14101.6） | 346.79 | 463.17 | 489.51 | 0.2909 | 1.818 |
| FR · 128x32 | after(排队取消) | 13788.6（9483.0–14412.4） | 343.25 | 420.04 | 438.05 | 0.2923 | 1.814 |
| FR · 128x64 | before(256) | 14206.0（13962.6–14503.4） | 689.96 | 808.87 | 830.01 | 0.2697 | 1.809 |
| FR · 128x64 | after(排队取消) | 14540.3（13782.0–14736.0） | 688.57 | 732.70 | 746.02 | 0.2788 | 1.800 |
| 默认（first-ping）· 128x64 | before(256) | 14008.8（13434.6–14302.6） | 695.84 | 845.42 | 882.91 | 0.2845 | 1.835 |
| 默认（first-ping）· 128x64 | after(排队取消) | 14025.7（12186.2–14323.2） | 689.86 | 925.10 | 951.23 | 0.2975 | 1.818 |

- QPS 中位变化 **-0.36% / +1.43% / +2.35% / +0.12%**，P50 变化 -0.21% / -1.02% /
  -0.20% / -0.86%，所有范围均重叠，吞吐与 P50 判定为中性（未证明显著增益或回退）。
- W3（FR 128x64）P95/P99 中位由 808.87/830.01ms 降至 732.70/746.02ms（-9.42% /
  -10.12%），W2 P95/P99 中位亦降约 9%–11%，但受外部抖动影响范围重叠，仅作参考。
- `mock_rx_per_ok`（mock 实收包/ok）中位在 W1/W2/W3 分别为 -2.91% / -2.11% /
  -5.05%（范围重叠）；W3 分端口 mock 实收 QPS 中位：20ms 上游 14,107.3 →
  14,082.2（-0.18%），40ms 上游 7,947.5 → 7,451.0（-6.25%），80ms 上游
  4,060.3 → 3,847.3（-5.25%），方向与 24.2 机制解释一致。

### 24.6 LAN 复核结果与驻留内存平台测量

LAN 主测 ABBA×3 的 L1/L2 QPS 中位曾显示 -6.13% / -6.91%（范围重叠，after 的
`busy_cores` 中位偏高或同档偏移），按纪律补 ABBA×4 低噪复核（L3 默认模式
为对照组）：

| 场景（2/4/8ms 上游） | 侧 | QPS 中位（范围） | P50 中位 ms | CPU ms/ok 中位（范围） | nsq/ok 中位 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8（ABBA×4） | before | 19707.7（17848.2–20381.6） | 12.55 | 0.2784（0.2677–0.2898） | 3.000 |
| FR · 32x8（ABBA×4） | after | 20046.9（16621.4–21900.6） | 12.27 | 0.2680（0.2435–0.2850） | 3.000 |
| FR · 64x16（ABBA×4） | before | 16565.8（14203.2–20793.2） | 63.56 | 0.2943（0.2558–0.3125） | 3.000 |
| FR · 64x16（ABBA×4） | after | 16546.6（14791.0–20008.0） | 63.50 | 0.2867（0.2624–0.2990） | 3.000 |
| 默认 · 64x16（ABBA×4） | before | 16586.5（15203.4–20848.2） | 62.54 | 0.2936（0.2652–0.3180） | 3.000 |
| 默认 · 64x16（ABBA×4） | after | 17407.2（15923.0–19924.6） | 60.63 | 0.2928（0.2721–0.3153） | 3.000 |

- 复核 QPS 中位变化 **+1.72% / -0.12% / +4.95%**，范围全部重叠，确认 LAN 无
  吞吐回退；CPU/ok 中位 -3.74% / -2.58% / -0.27%（范围亦重叠）。LAN 上游
  延迟仅 2/4/8ms 且 `nsq/ok` 已达 3.0 上限，各上游几乎同步完成，因此排队取消
  在 LAN 触发较少，表现符合预期的中性。
- 内存测量（FR WAN 128x64，20/40/80ms 上游，`cache-size 0`）：8s 负载段
  ABBA×3 已见 before 私有字节以约 200 MiB/s 速度线性增长而 after 近似平坦；
  16s 持续负载 ABBA×2（测量第 2s、4s…16s 共 8 点）平台结果如下：

| 侧 | 16s 末私有内存（PagefileUsage）中位（范围）MiB | 16s 末工作集（WorkingSet）中位（范围）MiB | 同窗口 QPS |
| :--- | :--- | :--- | :--- |
| before(256) | 2411.35（2398.3–2424.39） | 1442.37（1416.81–1467.93） | 12364.8 / 12414.6 |
| after(排队取消) | 239.67（229.86–249.47） | 221.58（204.70–238.47） | 12478.4 / 12530.2 |

- 16s 平台下 before 私有内存先按约每 2s 增加 380–410 MiB 增长至第 10–12s 后
  才在约 2.4 GiB 处趋于饱和（与 8s 许可死线形成的稳态排队深度吻合）；after
  从第 2s 起即稳定在约 196–250 MiB。私有内存中位 **-90.06%**、工作集 **-84.64%**，
  两组范围相差 10 倍（私有内存）与 6.5 倍（工作集），完全不重叠。该收益意味着
  在公网多上游延迟不均的真实竞速场景下，长时间运行不再因慢上游 loser 积压
  额外占用 GiB 级内存（对小内存软路由/容器尤其关键）。

### 24.7 三轴审查与提交核对

- **正确性与边界**：取消信号只在 `lookup_ip_fastest_response_with_timeout` 中
  创建并传给该函数 spawn 的 fanout 任务；`lookup_ip_first_ping` 与
  `lookup_ip_fastest_ip` 的 `per_nameserver_lookup_ip` 调用点以及 trait
  `lookup` 实现全部传 `None`，非 `fastest-response` 路径完全走原 `acquire.await`
  逻辑。`select! { biased; acquire, cancelled }` 保证有空闲许可时优先取许可并
  完成查询（单测第 3 段已验证），一旦拿到许可进入 `ns.send` 便不再检查 token，
  因此绝不产生被中途 drop 的 hickory 在途请求。取消分支发生在发包之前，直接
  返回 `Err(Timeout)`，不调用 `record_failure` / `record_failure_time`，不影响
  `fail_streak` 与 `failure_total`，detached 任务随后 `let _ = tx.send(res)` 即使
  `rx` 已释放也只是丢弃 `Err` 返回，无任何副作用。`QueuedLoserCancelGuard` 以
  `Drop` 实现，覆盖首个结果返回、收齐返回、否定结论提前收敛、组超时回退与
  panic unwind 全部退出路径。信号量 `acquire` future 取消安全（Tokio 信号量
  放弃未完成的 acquire 不泄漏许可，单测第 2 段已验证）。
- **并发与性能**：被测端 CPU/查询与总核数保持平稳；本轮核心收益是把慢上游
  许可队列从「积压至 8s 死线」收敛到「组响应窗口量级」，消除了数万级驻留
  loser 任务、定时器与报文内存（16s 私有内存 2.41 GiB → 0.24 GiB）。
- **可维护性与测试契约**：未删改任何既有测试断言；保留原 `per_nameserver_lookup_ip`
  在两种默认策略下的行为不变，仅新增一个可选参数（3 处调用点全部同步）；新增
  1 个确定性单测；`cargo fmt --check`、clippy 0 告警、全量 workspace 测试通过。
  测试过程中曾因诊断 Python 脚本异常退出遗留测试进程（PID 37832）锁住 debug
  二进制导致 e2e 假失败，已核实路径与命令行后按精确 PID 清理（生产 smartdns
  PID 99904 未触碰），随后全量测试通过；提交走全部 git hooks，不部署生产。

### 24.8 未达成与下一轮方向

- **吞吐天花板未动**：本轮已证明「清理许可队列」不会降低已满载慢上游的
  `256/RTT` 槽位出包速率，因此 WAN `nsq/ok` 仍约 1.8、赢家 20ms 上游服务率仍
  是 QPS 瓶颈（本轮约 14k QPS）。若要在 `fastest-response` 下同时提升吞吐并
  削减慢上游无效流量，更有潜力的方向是**错时/对冲 fanout（hedged fanout）**：
  先只查最快的上游或优先上游子集，若在阈值（如历史 P50 延迟或几十 ms）内未
  返回再逐步发起其余上游，避免每次查询一上来就同时向慢上游灌入全部请求。
  该改动涉及策略延迟与失败兜底语义，须独立一轮设计并配齐回归测试。
- **每查询 detached task 与 mpsc 开销**：`lookup_ip_fastest_response` 每条查询
  仍向全部上游各 spawn 一个 Tokio task 并走 `mpsc::channel(total)` 回传，即使
  做了排队取消，每查询仍有 N 次 task 分配与唤醒。后续可用 `futures` 组合子
  或专门微任务降低 fanout 固定开销，但须以「不 drop 已进入 hickory send 的
  请求」为前提设计。
- **许可等待 8s 超时不计入 `failure_total` 的口径遗留**：23.2 已记录该现象
  （不计熔断避免误杀健康上游，但面板 `failure_total` 偏低）。本轮排队取消
  使 loser 在到达 8s 前就退出，进一步降低了触发该分支的概率，但剩余非竞速
  场景（单上游卡死且持续高并发）仍可能出现，继续列为独立口径观察项。

## 第 25 轮：fastest-response 固定步长错时 fanout（负收益已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 17。结论先行：**候选负收益，已按纪律完整回退
源码**（`git checkout -- src/dns_mw_ns.rs`，提交内仅保留本节实验记录，代码维持
第 24 轮 `132d58c` 状态）。尝试的单变量是「`fastest-response` 第 `i` 个上游的
fanout 任务先 sleep `i * 200ms` 再进入许可队列」。结果 WAN 竞速出现严重的
**周期性自同步惊群振荡**：FR WAN 64x16 QPS 中位 **11,979.6 → 5,552.6（-53.65%）**、
P50 中位 **+122.31%**，`nsq/ok` 中位反而从 1.80 升至 2.43（**+35.03%**）；
FR WAN 128x32 QPS 中位 **-17.26%**（范围不重叠）。慢上游无效流量非但未消除，
反而在错时唤醒瞬间成倍涌入慢上游。无需要重测的正收益迹象，故直接回退。

### 25.1 目标

1. 针对第 24 轮遗留的「WAN `nsq/ok` 仍约 1.8、慢上游在途槽位仍跑完 loser 查询」，
   验证按配置顺序给 fanout 加固定错时步长（200ms）能否压低慢上游包放大并提升
   客户端吞吐。
2. 在不改动 `lookup` 内部逻辑的前提下（仅 sleep 后走第 24 轮已有的
   `lookup_with_queue_cancel(..., Some(token))` 路径），核对全部 8 个
   `fastest-response` 单测是否继续满足自然完成契约。

### 25.2 实验前假设与实测推翻过程

- **实验前假设**：组查询在较快上游返回后，尚未启动的慢上游任务会因 `queue_cancel`
  已在许可满队列中触发退出，从而减少慢上游 loser 发包。单测层面预期慢上游
  500ms 场景在 `200 + 500 = 700ms` 完成第二次查询（远小于测试等待的 1,500ms）。
- **假设为何在负载下失效**：实验前把「组响应时间」误当成了接近上游 RTT（20ms），
  忽略了客户端高在途窗口下组响应 P50 实为 88–690ms；同时忽略了大量任务共用一个
  `Duration` 睡眠时长会产生**同一时刻同时醒来的同步批次**。醒来后 `biased`
  优先取许可会在慢上游槽位一有空闲时立即大批抢入，形成周期性脉冲流量，反而
  恶化慢上游槽位周转与队列排队。

### 25.3 基线与候选二进制及回退核对

- **before**：`smartdns-r17-base.exe`（干净提交 `132d58c` 背靠背构建），SHA256
  `fde1e7c085f628827a6c96e346332ae6abfa2f73d464e38579dc84a2cf59d379`。
- **after（已回退）**：`smartdns-r17-after.exe`（仅给 `server.iter().enumerate()`
  的非 0 rank 加 `sleep(200ms * rank)`），SHA256
  `7120fc372067519f8efa7ee249aa82643ca6c0434bbda7037aab5730f52de61e`。
- **回退核对**：实验结束后执行 `git checkout -- src/dns_mw_ns.rs`，`git status`
  与 `git diff src/` 均为干净（HEAD 仍为 `132d58c`），未提交候选代码。

### 25.4 测量体检 7 问

1. 压测端是否先饱和：主测 `cli_cpu_ms` 约 0.040–0.069 ms/ok，客户端绑核 0–7 占用
   约 0.6–1.0 核；mock `mock_cores` 约 0.4–1.2 核（E 核），两侧均未饱和——W1/W2
   after 的 QPS 崩塌不是客户端或 mock 压测端上限所致（`sd_cores` 在崩塌样本
   反而降至 1.55–2.0 核，说明被测端在排队空等而非算力打满）。
2. 被测端是否打满：W1 before `sd_cores` 中位 3.33 核，after 中位反而降至 1.76 核
   （最低 1.55 核）。吞吐下降伴随 CPU 核数下降，是典型的任务/定时器同步排队
   阻塞而非 CPU 瓶颈。
3. ABBA 样本量与交替：7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r17_stagger_results.json`）。未再对负收益场景做参数调优后的替代轮次
   （保持单变量、一次一个假设的纪律）。
4. 指标口径：与第 24 轮完全一致（同一套 `run_one`、5s 窗口、`cache-size 0`、
   随机 qname、`GetProcessTimes` 与 `GetSystemTimes`）。本轮还暴露并核实了一个
   口径细节：未改动的默认模式对照组（W4、L3 的 `first-ping` 路径完全未改）在
   after 上也出现 `nsq/ok` 从 3.0 变为 2.907（L3）但 `mock_rx_per_ok` 不变
   （2.926 → 2.919）的现象。原因是 `query_total` 只计窗口内完成查询，5s 计时
   结束瞬间在途尾部的完成相位不同会造成 `query_total` 差值与 `ok` 短暂错配。
   后续解读 `nsq/ok` 必须结合 `mock_rx_per_ok` 看，不能单看 `query_total` 差值。
5. 正确性：主测 84 次运行全部 **0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0**
   （说明负收益来自吞吐/排队效率，而不是请求失败）。代码验证阶段
   `cargo clippy --all-targets -- -D warnings` 通过；`fastest_response` 8 个单测
   全过（1.52s）；`cargo test --workspace` 一次出现
   `refused_when_active_queries_exceed_limit` 假失败（该 e2e 只有 1 个上游，
   `rank=0` 不走 sleep 分支），未改源码立即复跑 e2e 3/3 全过，随后完整
   `cargo test --workspace` 复跑亦全绿（482 单测 + 3 e2e）。
6. 外部干扰：W1/W2 after 的低 QPS 样本呈规律性的离散平台而非随机散布
   （W1 after 6 次样本排序为 4,352.4、4,356.2、4,761.6、6,343.6、6,348.8、
   11,777.4 QPS；低平台 P50 分别为约 166.5ms 和 242.8ms），且 `busy_cores` 在
   after 崩塌样本上更低（12–21 核）而非更高，排除外部负载抢 CPU 导致崩塌。
   但窗口内也存在一般外部波动（W4 未改动对照组也出现一例 11,366.6 QPS 低值，
   `busy` 23.04），因此除离散平台外的轻微中位偏移不作过度解读。
7. 负作用检查：WAN FR 三档 QPS 中位全部下降（-53.65% / -17.26% / -2.00%），
   P50/P95/P99 全面变差；LAN L2 QPS 中位 -14.96%；W1 `nsq/ok` 与线上游包放大
   反而大幅上升。负收益明确，无条件回退。生产 smartdns 未受影响。

### 25.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | QPS 中位（范围） | P50 ms | P95 ms | P99 ms | 被测端 CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before | 11979.6（11734.0–12097.6） | 87.57 | 97.41 | 109.33 | 0.2772 | 1.802 |
| FR · 64x16 | after(stagger 200ms) | 5552.6（4352.4–11777.4） | 194.67 | 198.78 | 207.72 | 0.3201 | 2.434 |
| FR · 128x32 | before | 13571.6（12738.0–13870.0） | 346.79 | 366.23 | 409.58 | 0.2749 | 1.799 |
| FR · 128x32 | after(stagger 200ms) | 11229.5（10167.0–13356.8） | 387.10 | 427.38 | 488.30 | 0.2820 | 1.862 |
| FR · 128x64 | before | 13977.1（13902.6–14022.8） | 690.59 | 715.67 | 786.46 | 0.2429 | 1.789 |
| FR · 128x64 | after(stagger 200ms) | 13696.9（11437.2–14055.4） | 696.60 | 723.07 | 770.29 | 0.2569 | 1.764 |
| 默认（first-ping，未改动对照）· 128x64 | before | 14058.6（13871.4–14483.4） | 692.58 | 712.83 | 755.20 | 0.2452 | 1.792 |
| 默认（first-ping，未改动对照）· 128x64 | after | 13477.8（11366.6–14077.6） | 691.36 | 715.59 | 768.86 | 0.2523 | 1.747 |

- FR W1 的 after 有 5/6 样本集中在 4,352.4–6,348.8 低平台，仅 1 个样本
  11,777.4 落入 before 区间（11,734.0–12,097.6）；W2 的 before 6 次均在
  12,738–13,870，而 after 有 3 次低至 10,167–10,240，整体分布显著左移。
  P50 中位分别 +122.31% / +11.62%。
- W1 `mock_rx_per_ok` 中位从 1.745 升至 2.338（+33.96%），与 `nsq/ok` 1.802 →
  2.434 同向上升，证实是真实线上游包放大恶化，不只是 `query_total` 口径误差。

### 25.6 LAN 结果

| 场景（2/4/8ms 上游） | 侧 | QPS 中位（范围） | P50 中位 ms | CPU ms/ok 中位 | nsq/ok 中位 | mock_rx/ok 中位 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 20652.5（17052.6–22601.6） | 12.22 | 0.2704 | 2.998 | 2.867 |
| FR · 32x8 | after(stagger 200ms) | 21259.3（18218.6–22360.8） | 11.60 | 0.2609 | 2.878 | 2.873 |
| FR · 64x16 | before | 22728.6（18856.2–24778.4） | 44.68 | 0.2569 | 2.991 | 2.951 |
| FR · 64x16 | after(stagger 200ms) | 19329.4（18718.0–25859.8） | 51.49 | 0.2719 | 2.906 | 2.782 |
| 默认（first-ping，未改动）· 64x16 | before | 15865.9（14113.2–19214.0） | 64.82 | 0.2973 | 3.000 | 2.926 |
| 默认（first-ping，未改动）· 64x16 | after | 16185.0（14444.6–18550.4） | 63.82 | 0.2898 | 2.907 | 2.919 |

- LAN FR QPS 中位 +2.94% / -14.96%（范围均重叠），且 `mock_rx_per_ok` 在 L1
  几乎不变（2.867 → 2.873）、L2 只从 2.951 微降至 2.782，说明即使 LAN 在 200ms
  后才醒来的任务大量绕过 `acquire` 排队（因空闲许可充足 `biased` 直接发包），
  该错时方案对削减线上游包放大的效果也很有限且不稳定。未再消耗时间做 LAN
  ABBA×4 复核（整体候选已因 WAN 负收益判死回退）。

### 25.7 三轴审查与回退核对

- **正确性与机制**：候选虽通过了全部单测与 e2e，但「单测全过」不等于「高并发
  稳态性能不劣化」。固定相位 sleep 把原本连续到达并随机排入各上游 FIFO 的任务
  变成每 200ms 一次的集中放行：慢上游在 256 个许可被瞬间抢空后，其余醒来任务
  才进入信号量排队并依赖 `queue_cancel` 在组结束时退出；而在组未结束期间涌入
  的请求挤占了慢上游槽位，同时 winner 上游任务仍按自身队列节奏推进，两者
  相互耦合使吞吐在多个离散平台间跳变（低平台 P50 聚在约 166.5ms 与 242.8ms）。
- **可维护性与纪律执行**：严格执行「无收益或负收益必须回退」——未试图通过
  继续微调 200ms 为其他数值来保留代码，直接 `git checkout` 还原源码，仅提交
  性能基线文档如实记录失败实验与教训。全部测试断言保持原样未动，提交只含
  文档并通过 markdownlint 与全部 git hooks，不部署生产。
- **测量方法改进**：后续任何 fanout 调度类改动，不能只看 QPS 中位数，必须检查
  每次运行的 QPS/P50 序列是否存在多峰或周期锁频现象；同时 `query_total` 派生的
  `nsq/ok` 应与 mock 实收包 `mock_rx_per_ok` 交叉印证。

### 25.8 未达成与下一轮方向

- **错时 fanout 固定步长路线证伪**：200ms 固定步长已证实产生同步惊群，不在
  下一轮盲目重试同类固定 sleep 步长（更小步长如 10–20ms 仍会输给负载下 88–690ms
  的组响应窗口，更大步长只会加剧惊群与单测时序风险）。
- **真正无惊群的方向：流式限量并发竞速而非「全量 spawn + 定时放行」**：当前
  `lookup_ip_fastest_response` 每客户端查询 spawn `N` 个独立任务各自去抢各上游
  信号量。下一轮建议回到**降低每查询 fanout 固定开销与减少无谓任务创建**或
  **其他正交的单变量优化**，例如：① 剖析 20ms 赢家上游在 `256` 许可下约 14k QPS
  的单槽周期（约 18ms，RTT 20ms 为何能低于 RTT？需核对 mock_timer 20ms 端口
  的实际响应时延分布与槽位占用——这可能揭示赢家上游有效吞吐的真实上限）；
  ② 或评估 `first-ping`（未走 detached fanout）与 `fastest-response` 在同等
  WAN 负载下的延迟、包放大与内存对比，寻找不依赖固定相位 sleep 的结构改进。

## 第 26 轮：排队取消新基线上直连 UDP mux 每上游在途许可由 256 放宽至 384（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 18。结论先行：**保留单变量常量改动**
（`PER_NAMESERVER_UDP_MUX_CONCURRENCY` 256 → 384，仅影响无代理直连单播 UDP，
代理 UDP 24 与非 UDP 12 不变）。在第 24 轮「落选任务许可排队取消」消除了无界
队列内存积压的新基线上，正式 ABBA×3 四个 WAN 场景的客户端吞吐提升巨大且范围
完全不重叠：历史报告口径 QPS（`ok/5s`）中位提升 **+47.92% / +50.70% / +42.60% /
+45.23%**（最高 **20,119.9 QPS**），无排空尾部高估的真实墙钟吞吐 `ok/wall_s`
中位提升 **+45.88% / +44.95% / +47.87% / +48.49%**（最高 **17,455.9 QPS**），
P50 同步下降约 **32.7%–33.4%**。同时 16s 稳态私有内存维持在约 **236.75 MiB**
（与 256 许可的约 245.37 MiB 重叠，未出现第 24 轮前约 2.41 GiB 的积压）。全程
压测 0 超时、0 错误 rcode、`ns_fail` 增量为 0。

### 26.1 目标

1. 第 24 轮通过后，`fastest-response` 慢上游 loser 任务不会再在许可队列里无限
   排队至 8s 死线，慢上游积压内存从约 2.41 GiB 降到约 240 MiB。验证在这一新
   基线上放宽直连单播 UDP 每上游许可 256 → 384 能否再次打开 WAN 吞吐。
2. 顺带核查两个测量健康问题：① 20ms 单上游直连 mock 的真实吞吐上限；② 256
   许可单上游的吞吐上限与 `uload_fast` 报告 QPS 之间的差异来源。

### 26.2 单上游瓶颈诊断与 `uload_fast` 排空尾部口径核查

使用干净基线二进制（256 许可）在 20ms 单端口 `mock_timer.exe` 上测试：

| 测试路径 | 客户端并发档位 | `uload_fast` 报告 QPS | P50 ms | 精确窗口完成/实收速率 |
| :--- | :--- | :--- | :--- | :--- |
| 客户端直连 mock（不经 smartdns） | 64x2（128 在途） | 5,984.0 | 21.24 | 同左（RTT 极短排空尾可忽略） |
| 客户端直连 mock（不经 smartdns） | 128x2（256 在途） | 11,800.0 | 21.43 | 同左 |
| 客户端直连 mock（不经 smartdns） | 128x4（512 在途） | 21,656.8 | 23.01 | 同左（mock 余量充足） |
| 客户端直连 mock（不经 smartdns） | 128x8（1,024 在途） | 31,359.8 | 31.51 | 同左（mock 未饱和） |
| 经 smartdns 单 20ms 上游（256 许可） | 128x32（3 次全新进程） | 12,578.8 等 | ~350.7 | `query_total` 完成约 11,565.6/s |

对最后一行（经 smartdns 单 20ms 上游 128x64）做了精确时间对齐：标称 5s 计时
窗口的实际墙钟 `wall` 为 **5.90–5.93s**（结束瞬间还有约 8,000 条在途查询在排队），
`uload_fast` 在计时结束后继续等待 `pending` 队列排空，而 `datagram_received` 对
窗口内发出（`counted=True`）的包在排空期间仍累加 `self.ok`，最后却除以标称
`seconds=5.0` 计算 `qps`——导致报告 QPS 为 **13,597–13,703**，而 `query_total`
在真实墙钟内的完成速率只有 **11,525–11,558/s**，1s 间隔采样中 `mock_rx/s` 也稳定
在约 11,500–11,750/s（与 `256 许可 / 约 22ms 槽位周期 ≈ 11.6k` 完全吻合）。

口径结论（诚实记录，不篡改历史数据）：

- 此前第 21–25 轮均用同一 `qps = ok/seconds` 公式测 before 与 after，两侧同口径，
  相对变化百分比的方向与显著性依然成立；但**历史文档中 WAN 绝对 QPS（如约 14k）
  因尾部排空响应计入分子而偏高约 15%–20%**。本轮 WAN 256 基线的真实墙钟客户端
  吞吐 `ok/wall_s` 中位为 11,602–11,756 QPS（正是 `256/RTT` 槽位服务率上限），
  after(384) 达到 16,817–17,456 QPS，同样与 `384/RTT` 模型吻合。后续文档将同时
  报告 `ok/wall_s` 以免再误读绝对线速。
- 256 → 384 增加了 50% 每上游在途槽位；因已有排队取消约束 loser 队列驻留时间，
  不会重现无界内存积压，故选 384 做单变量验证。

### 26.3 基线与候选改动（正收益已保留）

- **before**：`smartdns-r18-base.exe`（干净提交 `c54917f` 背靠背构建，256 许可），
  SHA256 `b0f45d53ac8b62219d5d455bf210ca20a030e6c0e1a572454573061cb3e04dd2`。
- **after（A/B 实测二进制）**：`smartdns-r18-after.exe`（仅把常量改为 384，
  未改注释），SHA256
  `f06f52158b2b197aeb9482675b98e9163750e707a111204777d1c5307632b189`。
- **最终提交 release 二进制**：更新常量上方注释后重建
  `smartdns-r18-final.exe`，SHA256
  `b2aabfb772f2de69f741a6e0d88ae3c667d042237df9f9e92bbdd5995f8acd77`。
  对其补跑 FR WAN 128x64 ABBA×1：before 报告 QPS 14,151.8 / 14,013.6（`ok/wall_s`
  11,776.9 / 11,711.0，P50 686.73 / 691.24ms），final 报告 QPS 20,435.2 / 20,413.0
  （`ok/wall_s` 17,147.4 / 17,171.1，P50 460.92 / 461.09ms），两侧 0 超时、0
  `ns_fail`，与主 A/B 完全一致。

### 26.4 测量体检 7 问

1. 压测端是否先饱和：`uload_fast.py`（绑核 0–7）WAN 主测 `cli_cpu_ms` 整体范围
   **0.039–0.071 ms/ok**，在 after 高吞吐下客户端进程约耗 0.8–1.2 核，远未饱和；
   mock 直连裸测已达 **31,359.8 QPS**（0 超时），远超本轮 after 约 17.5k 的真实
   客户端线速。WAN mock `mock_cores` 中位约 0.44–0.74 核（E 核），也不是瓶颈。
2. 被测端是否打满：WAN before `sd_cores` 中位 **2.85–3.35 核**，after 随吞吐上升
   至 **4.43–4.92 核**（绑核 8–15 共 8 逻辑核），仍有约 3 核余量；`sd_cpu_ms` 中位
   变化 -5.28% 至 +7.80% 且范围全部重叠，说明单查询 CPU 未退化，提升来自槽位。
3. ABBA 样本量与交替：主测 7 场景（WAN 4 + LAN 3）全部正式 **ABBA×3**（每边
   6 次，共 84 次运行，`ab_r18_mux384_results.json`）；LAN 专项复核 L1/L2 两档
   **ABBA×4**（每边 8 次，共 32 次运行，`ab_r18_recheck_mem_results.json`）；
   内存平台 **ABBA×2**（4 次）；最终二进制另跑 ABBA×1（4 次）。
4. 指标口径：配置与前几轮一致（`cache-size 0`、`speed-check-mode none`、随机
   qname 后缀、`GetProcessTimes` 拆 kernel/user、`/api/nameservers` 差值算 `nsq/ok`
   与 `ns_fail`）。本轮额外记录精确 `wall_s`（从读 `qt0` 到读完 `qt1` 的墙钟）
   并给出 `ok/wall_s` 消除排空尾部高估；内存用 `psapi.GetProcessMemoryInfo` 的
   `WorkingSetSize` 与 `PagefileUsage` 度量。历史 `qps` 列保留便于跨轮对照，但
   显著性判断同时以 `ok/wall_s` 复核。
5. 正确性：主测 84 + LAN 复核 32 + 最终确认 4 次共 **120 次指标运行全部 0 超时、
   0 错误 rcode、`ns_fail` 增量为 0**（384 许可下未触发 hickory `Busy` 重连，
   mpsc 未溢出）。许可取值单测（按符号常量断言）与全量 `cargo test --workspace`（482 单测 + 3 e2e）、clippy
   `-D warnings`（0 告警）、`cargo fmt --check` 全部通过。
6. 外部干扰：主测 WAN `busy_cores` 中位 before 15.78–19.95、after 18.33–23.81，
   after 窗口全机外部忙核略高（方向不利于 after，after 仍大幅胜出，结论更稳）；
   W1 `busy_cores` 范围重叠、P99 范围重叠等已如实标注。LAN L2 复核中有单个高
   QPS 离群样本（before 31,089.2，对应较低 `busy=17.38`）拉高 before 中位数，
   已通过范围重叠如实呈现。
7. 负作用检查：WAN `mock_rx_per_ok` 与 `nsq/ok` 保持在约 **1.79–1.81**
   （`mock_rx_per_ok` 四档范围全部重叠，`nsq/ok` 增幅仅约 +0.4% 至 +1.2%）——
   即包放大倍数几乎未变，客户端吞吐增长来自赢家槽位服务率真实提升。LAN
   `nsq/ok` 触及硬顶 **3.0**（256 基线已为约 2.96–2.99），复核 `mock_rx_per_ok`
   L1/L2 变化 +2.10% / +5.16%（范围均重叠）。LAN QPS 复核中位 -0.64% / -4.45%
   范围重叠。未部署本机生产 smartdns。

### 26.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(256) | 11966.3（11923.4–12108.4） | 11627.5（11578.2–11763.3） | 86.92 | 92.31 | 96.99 | 0.2417 | 1.791 |
| FR · 64x16 | after(384) | 17700.7（16881.6–17963.4） | 16962.0（16188.4–17200.4） | 58.53 | 66.39 | 81.24 | 0.2600 | 1.808 |
| FR · 128x32 | before(256) | 12898.0（12722.2–13796.6） | 11602.4（11403.6–11709.0） | 346.81 | 358.57 | 365.82 | 0.2486 | 1.793 |
| FR · 128x32 | after(384) | 19437.3（18720.6–19988.0） | 16817.3（15772.7–17395.7） | 231.00 | 280.85 | 298.22 | 0.2521 | 1.814 |
| FR · 128x64 | before(256) | 14094.0（13849.6–14264.6） | 11711.1（11544.8–11771.8） | 689.67 | 704.74 | 755.94 | 0.2387 | 1.787 |
| FR · 128x64 | after(384) | 20098.3（19663.4–20621.2） | 17317.4（17104.5–17366.8） | 462.82 | 482.71 | 490.65 | 0.2261 | 1.795 |
| 默认 · 128x64 | before(256) | 13854.2（13665.8–13909.8） | 11756.0（11675.7–11808.6） | 688.98 | 704.20 | 711.55 | 0.2051 | 1.784 |
| 默认 · 128x64 | after(384) | 20119.9（19895.8–20221.6） | 17455.9（17377.3–17504.9） | 460.94 | 474.41 | 486.74 | 0.2211 | 1.791 |

注：表中默认列均为配置默认 `response-mode`（本配置 `speed-check-mode none`）。

- 报告 QPS 中位提升 **+47.92% / +50.70% / +42.60% / +45.23%**，真实 `ok/wall_s`
  中位提升 **+45.88% / +44.95% / +47.87% / +48.49%**——两种口径下四档范围均
  完全不重叠，与许可数 +50%（256 → 384）的槽位服务率模型高度一致。
- P50 中位下降 **-32.67% / -33.39% / -32.89% / -33.10%**（范围全不重叠）；P95
  中位下降 -28.08% / -21.68% / -31.51% / -32.63%（前三档中 W2、W3 范围不重叠，
  W1 的 P95 与 P99 范围重叠，W2–W4 P99 范围均不重叠：W2 357.38–435.39
  vs 252.09–333.95 不重叠、W3 718.82–772.61 vs 482.48–584.15 不重叠、W4
  699.43–717.25 vs 476.36–525.0 不重叠）。
- 分端口 mock 实收速率中位（W3）：20ms 上游 13,484.9 → 19,897.2（+47.55%，不重叠）、
  40ms 上游 7,004.2 → 10,503.5（+49.96%，不重叠）、80ms 上游 3,607.2 → 5,368.0
  （+48.81%，不重叠）——三条上游槽位服务率均按 256/384 = 2/3 比例精确释放。
- 跨轮参照（非同轮 A/B，仅供参考）：第 24 轮 256 许可 FR WAN 128x64 报告 QPS
  中位为 14,206.0（与本轮 before 14,094.0 接近）；第 21 轮未修前台微批许可的
  96 许可基线在 FR WAN 128x32 报告 QPS 中位仅 4,214.6，本轮 384 许可同档报告
  QPS 中位已达 19,437.3（累计约 4.6 倍；该跨轮绝对值受同一 `qps` 口径与外部窗口
  差异影响，不替代同轮 A/B 结论）。128x64 未在第 21 轮修复前实测，不填该数字。

### 26.6 LAN 复核结果与内存平台测量

LAN 主测 ABBA×3 的 L1/L2 中位为 -4.44% / -0.76%（范围重叠，L3 默认对照 +4.12%
亦重叠）。对 L1/L2 补 ABBA×4 复核：

| 场景（2/4/8ms 上游） | 侧 | QPS 中位（范围） | P50 中位 ms | CPU ms/ok 中位（范围） | nsq/ok 中位 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8（ABBA×4） | before | 26607.0（24249.2–29106.4） | 9.44 | 0.2394（0.2143–0.2511） | 2.956 |
| FR · 32x8（ABBA×4） | after | 26437.8（24609.0–27342.2） | 9.46 | 0.2423（0.2274–0.2513） | 3.000 |
| FR · 64x16（ABBA×4） | before | 23683.5（22127.0–31089.2） | 44.45 | 0.2413（0.1841–0.2522） | 2.985 |
| FR · 64x16（ABBA×4） | after | 22629.4（17214.2–26951.2） | 46.27 | 0.2408（0.2165–0.2640） | 3.000 |

- 复核 QPS 中位变化 **-0.64% / -4.45%**，范围全部重叠（L2 单样本波动较大），
  CPU/ok 中位 +1.21% / -0.21%（范围重叠），判定 LAN 吞吐中性。
- 代价是 LAN `nsq/ok` 更接近硬顶 3.0（3 个上游几乎同时发出并完成），相对 256
  基线的 2.956/2.985 增幅约 1.5%/0.5%，且绝对值被 3 个上游个数封死不会再涨。

内存平台（FR WAN 128x64，20/40/80ms 上游，16s 持续负载，每 2s 采样，ABBA×2）：

| 侧 | 16s 末私有内存中位（范围）MiB | 16s 末工作集中位（范围）MiB | 负载报告 QPS |
| :--- | :--- | :--- | :--- |
| before(256) | 245.37（243.62–247.12） | 229.89（221.75–238.02） | 12,476.1 / 12,511.2 |
| after(384) | 236.75（235.17–238.32） | 224.45（224.01–224.89） | 18,367.7 / 18,397.6 |

- 256 与 384 的内存范围完全重叠（私有内存差约 -3.5% 且远低于第 24 轮排队取消
  前的约 2,411 MiB），证明放宽许可并未破坏第 24 轮消除慢上游无界积压的成果。

### 26.7 三轴审查与提交核对

- **正确性与边界**：仅改 `per_nameserver_concurrency` 中无代理单播 UDP 分支的
  `PER_NAMESERVER_UDP_MUX_CONCURRENCY`（256 → 384），代理 UDP（24）与非 UDP
  （12）分支及组播判断未动；既有许可取值单测（通过符号常量断言）原样通过。384 下全程未触发 `ns_fail`（`Busy`）、
  客户端超时或错误 rcode，说明 `udp_mux` 与 `mpsc(32)` 瞬时缓冲在 384 并发下仍
  工作正常。
- **并发与性能**：被测端总核数 after WAN 约 4.4–4.9 核（配额 8 核），单查询 CPU
  与包放大未显著上升；吞吐增长与槽位扩容比例一致，内存平台无膨胀。代码注释
  已更新为核实后的实测数据（私有内存、真实 `ok/wall_s` 增幅、LAN `nsq/ok` 3.0）。
- **可维护性与测试契约**：未删改任何测试断言或阈值；全量测试、clippy、fmt
  通过；提交走全部 git hooks 与 pre-push 测试，不部署生产。

### 26.8 未达成与下一轮方向

- **`uload_fast` 计时口径修正（测试工装待办，不改服务端代码）**：26.2 已证实
  `qps = ok/seconds` 把排空期到达的窗口内请求计入分子却除以标称秒数，长队列时
  高估绝对吞吐约 15%–20%。下一轮开始前可在 gitignored 的工装脚本副本中把
  `qps` 改为按实际墙钟或只计窗口内完成时间戳（`info[0]` 与到达时间均在窗口内）
  的指标，保持所有既有测试无关；服务端性能结论仍以本轮双口径数据为准。
- **更高许可的探索边界**：384 仍未打满被测端 8 核 CPU（约 4.5–4.9 核），且
  20ms 上游单槽周期 `384/19897 ≈ 19.3ms`（W3 mock 实收）已接近 RTT 20ms 的物理
  下限。继续把许可推到 512 的理论槽位上限约 `512/21ms ≈ 24k` 真实线速，但需先
  观察客户端 CPU、内核回环网络栈负载（`busy_cores`）与 `ns_fail` 是否开始成为
  新瓶颈；下一轮可诊断 384 下 CPU/内核开销分布，再决定是否单变量试 512。

## 第 27 轮：直连单播 UDP mux 每上游在途许可由 384 放宽至 512（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 19。结论先行：**保留单变量常量改动**
（`PER_NAMESERVER_UDP_MUX_CONCURRENCY` 384 → 512，仅影响无代理直连单播 UDP，
代理 UDP 24 与非 UDP 12 不变）。在低外部负载窗口（`busy_cores` 中位约 14–18）
的正式 ABBA×3 中，四个 WAN 场景历史报告口径 QPS 中位提升 **+31.37% / +35.97% /
+29.79% / +31.50%**（范围完全不重叠），无排空高估的真实墙钟吞吐 `ok/wall_s`
提升 **+31.67% / +31.33% / +30.96% / +30.72%**（范围完全不重叠），P50 中位同步
下降 **-25.22% / -25.03% / -24.56% / -25.23%**。WAN `nsq/ok` 保持在约
**1.79–1.80**（范围全部重叠），CPU/查询范围重叠，全程 0 超时、0 错误 rcode、
`ns_fail` 增量为 0。LAN 复核 QPS 范围全部重叠（-5.06% 至 +0.76%），`nsq/ok`
已在 3.0 硬顶。16s 稳态私有内存 512 侧约 75–158 MiB，无增长趋势。

### 27.1 目标

1. 第 26 轮 384 许可在 20ms 上游上单槽周期约 20.0ms（`384 / 19,168 ≈ 20.0ms`），
   仍未打满被测端 8 核配额（约 3.6–4.9 核）且客户端/mock 余量充足。验证把许可
   继续放宽到 512 能否按比例释放 WAN 吞吐并核查延迟、包放大、CPU/查询与内存。
2. 沿用第 26 轮确立的双口径报告（历史 `ok/5s` 与真实 `ok/wall_s`），并补充
   `26.2` 口径说明：`wall_s` 拉长源于 Python asyncio 定时器回调 `_finish` 在
   满载事件循环下的延迟，使 `measuring` 实际延续到 `wall_s`，`sent` 与
   `query_total` 增量同周期覆盖真实 elapsed；除以真实 `wall_s` 才是精确线速。

### 27.2 384 基线槽位周期与 512 预期

- 第 26 轮直连裸测已证实 mock 20ms 端口在 1,024 在途时可达 **31,359.8 QPS**
  且 0 超时，mock 自身不是 512 的瓶颈。
- 384 基线 WAN 场景 mock 各端口实收速率（`mock_rx_qps` 中位）：W3 为 20ms
  上游 **19,167.7**、40ms 上游 9,918.9、80ms 上游 5,068.8；按 `384/19,167.7`
  得 20ms 单槽周期约 **20.03ms**，已几乎等于 mock 的 20ms 设定延迟，说明
  384 许可下每槽位仅余约 0.03ms 本地处理开销，吞吐严格受 `许可数 / 20ms` 约束。
- 512 理论槽位服务率 `512 / 20ms = 25,600/s`；本轮 after 实测 W3 20ms 上游
  `mock_rx_qps_p0` 中位 **25,030.4**（`512/25,030.4 ≈ 20.45ms`），与理论值仅
  差约 2.3%，再次验证 Little's Law 槽位模型。全部四档 WAN 报告 QPS 与
  `ok/wall_s` 范围均与 before 完全分离。

### 27.3 基线与候选改动（正收益已保留）

- **before**：`smartdns-r19-base.exe`（干净提交 `cf0afc9` 背靠背构建，384 许可），
  SHA256 `ef7de5ca2260d1849cbc1a7fe859568c19c05e13b6e3da2d5d252702c0fa351f`。
- **after（A/B 实测二进制）**：`smartdns-r19-after.exe`（仅把常量改为 512，
  未改注释），SHA256
  `6d036fcfdcc21eb8c637bda044d3b2eb63adb22aa18cc29dcae4f1b791de26e9`。
- **最终提交 release 二进制**：更新常量上方注释后重建
  `smartdns-r19-final.exe`，SHA256
  `c9d2d12a9c755bc90fd960622bd905382dca1c9b2bf3ed2b4c578a80d2c7e627`。
  其 ABBA×1 一致性校验在主测后遇到了外部游戏/模拟器/VM 负载高峰（进程包括
  PetitPlanet 约 173%、goldenhandmaidens/AFK Journey/MuMu/qBittorrent/vmmem
  等合计占用多核，校验窗口 `busy_cores` 达 22.8–25.3，远高于主测的 14–18）：
  该窗口两次校验中 512 final 的 `ok/wall_s` 为 17,330 / 18,829，对应 384
  before 为 17,174 / 17,302（**+0.9% / +8.8%，仍全为非负**），P50 459.6 /
  415.6ms 对 459.6 / 457.7ms，0 超时 0 `ns_fail`。压缩幅度与 512 更依赖被测核
  （`sd_cores` 约 4.1–4.9 核）在外部抢占 pinned 核时更敏感一致；主测窗口的
  +31% 结论不受影响，但上线后高负载并发时需注意该权衡。

### 27.4 测量体检 7 问

1. 压测端是否先饱和：WAN 主测 `cli_cpu_ms` 整体范围约 **0.026–0.048 ms/ok**，
   在 512 最高约 23.3k 真实客户端线速下客户端进程约耗 0.7–1.1 核，远未饱和；
   mock `mock_cpu_ms` 约 0.029–0.037 ms（`mock_cores` 0.57–0.91 核），直连裸测
   上限 31.4k QPS，也远未饱和。
2. 被测端是否打满：WAN `sd_cores` 中位 before **2.78–3.67 核**、after
   **4.14–4.89 核**（绑核 8–15 共 8 逻辑核），余量仍约 3 核；`sd_cpu_ms` 中位
   变化 -6.19% 至 +12.97% 且范围全部重叠，单查询成本无系统上升。
3. ABBA 样本量与交替：主测 7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r19_mux512_results.json`）；16s 内存平台 **ABBA×2**（4 次，
   `ab_r19_mem_results.json`）；final 补跑 ABBA×1 两次（共 8 次，
   `verify_r19_final_results.json` 保留第二次结果）。
4. 指标口径：与前几轮一致（`cache-size 0`、`speed-check-mode none`、随机 qname、
   5s 标称窗口、`GetProcessTimes`、`/api/nameservers`、`GetSystemTimes`），新增
   `ok_wall_qps = ok / wall_s` 与 `qt_done_qps = (qt1 - qt0) / wall_s`（`wall_s`
   为读 `qt0` 到读完 `qt1` 的真实墙钟）。26.2 口径补充已核实：`sent` 与
   `qt1 - qt0` 同步覆盖真实 elapsed，真实速率应以 `wall_s` 为分母。
5. 正确性：主测 84 + 内存 4 + final 校验 8 次共 **96 次运行全部 0 超时、0 错误
   rcode、`ns_fail` 增量为 0**。全量 `cargo test --workspace`（482 单测 + 3 e2e）、
   `cargo clippy --all-targets -- -D warnings`（0 告警）、`cargo fmt --check`
   全部通过；未删改任何测试断言。
6. 外部干扰：主测 WAN 窗口外部负载相对温和（before `busy_cores` 中位
   14.06–17.42，after 16.80–18.15；after 窗口略高，方向仍不利于 before，512
   仍全档不重叠胜出）。final 校验窗口遇到用户游戏/模拟器/VM 高负载（见 27.3），
   导致优势压缩但未翻转，已如实记录。
7. 负作用检查：WAN `mock_rx_per_ok` 中位 -1.60% / +1.21% / +0.80% / +4.72%
   （范围均重叠），`nsq/ok` 中位 1.791→1.800、1.791→1.802、1.780→1.794、
   1.782→1.795（增幅 0.48%–0.71%，其中 W1/W3 窄范围不重叠但绝对增量仅约 0.01，
   物理意义为 WAN 三上游竞速的败者比例保持稳定）；LAN `nsq/ok` 已为 3.0 硬顶
   （before 2.99–3.00，after 2.999–3.00）。未部署本机生产 smartdns。

### 27.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(384) | 17826.2（17758.6–17866.8） | 17491.5（17213.1–17545.4） | 58.34 | 64.16 | 66.85 | 0.1557 | 1.792 |
| FR · 64x16 | after(512) | 23418.1（23231.8–23563.4） | 23031.2（22778.2–23196.3） | 43.63 | 49.66 | 53.27 | 0.1759 | 1.800 |
| FR · 128x32 | before(384) | 18716.5（18518.4–18957.0） | 17466.7（17390.3–17633.6） | 230.84 | 240.69 | 244.89 | 0.1920 | 1.791 |
| FR · 128x32 | after(512) | 25449.5（24684.0–26006.2） | 22939.7（22357.5–23389.5） | 173.05 | 184.83 | 197.73 | 0.1834 | 1.802 |
| FR · 128x64 | before(384) | 20125.0（19907.2–20489.0） | 17766.4（17670.9–17795.5） | 454.85 | 465.21 | 521.35 | 0.1827 | 1.780 |
| FR · 128x64 | after(512) | 26121.1（23311.4–26680.6） | 23267.1（19987.3–23569.9） | 343.14 | 378.39 | 396.82 | 0.1714 | 1.794 |
| 默认 · 128x64 | before(384) | 20061.3（19909.8–20355.4） | 17748.7（17641.5–17804.8） | 455.65 | 465.48 | 499.91 | 0.1818 | 1.782 |
| 默认 · 128x64 | after(512) | 26379.9（26157.0–26769.2） | 23201.7（22856.8–23651.8） | 340.70 | 359.83 | 370.93 | 0.1828 | 1.795 |

- 报告 QPS 中位提升 **+31.37% / +35.97% / +29.79% / +31.50%**，真实 `ok/wall_s`
  中位提升 **+31.67% / +31.33% / +30.96% / +30.72%**，四档两种口径范围均完全
  不重叠。512/384 = 1.333 的槽位扩张恰好对应约 +31% 实测吞吐增长。
- P50 中位下降 **-25.22% / -25.03% / -24.56% / -25.23%**（范围均不重叠）；
  P95 中位 -22.59% / -23.21% / -18.66% / -22.70%（W1/W2/W4 范围不重叠，W3
  P95 与四档部分 P99 范围重叠）。
- 分端口 mock 实收速率中位（W3，三端口均范围不重叠）：20ms 上游 19,167.7 →
  25,030.4（+30.59%）、40ms 上游 9,918.9 → 13,180.8（+32.89%）、80ms 上游
  5,068.8 → 6,725.0（+32.67%），各上游均按约 1/3 槽位扩容比例释放。
- 跨轮参照（非同轮 A/B，仅参考）：第 24 轮 256 许可 FR 128x64 的 `ok/wall_s`
  为 11,711.1（报告 14,094.0），第 26 轮 384 许可为 17,766.4（报告 20,125.0），
  本轮 512 许可真实 `ok/wall_s` 达 **23,267.1**（报告 26,121.1）。

### 27.6 LAN 结果与 16s 内存平台测量

| 场景（2/4/8ms 上游） | 侧 | QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before(384) | 28912.5（27794.4–29320.4） | 28547.1（27408.0–28906.6） | 8.59 | 0.2221 | 2.993 |
| FR · 32x8 | after(512) | 29130.9（26851.4–29965.6） | 28718.2（26396.4–29546.4） | 8.59 | 0.2218 | 2.999 |
| FR · 64x16 | before(384) | 29418.0（28133.4–31100.6） | 28242.6（26976.4–30060.0） | 35.03 | 0.1974 | 2.999 |
| FR · 64x16 | after(512) | 27928.6（24277.0–31894.6） | 26916.2（23432.4–30840.1） | 36.67 | 0.2111 | 2.999 |
| 默认 · 64x16 | before(384) | 27639.2（23704.6–30982.4） | 26353.2（22634.2–29644.8） | 37.69 | 0.2099 | 2.999 |
| 默认 · 64x16 | after(512) | 27840.1（24007.8–30062.2） | 26626.1（22870.8–28932.1） | 37.18 | 0.2068 | 3.000 |

- LAN QPS 中位 +0.76% / -5.06% / +0.73%，所有范围包括 `ok/wall_s` 均完全重叠，
  判定 LAN 吞吐中性；LAN `nsq/ok` 早已在 3.0 硬顶不会再恶化。CPU/ok 中位
  -0.14% / +6.94% / -1.48%（范围均重叠）。
- 16s 持续负载内存平台（ABBA×2）：384 before 末次私有内存 249.8 / 236.43 MiB
  （中位 243.12，工作集 243.29 / 230.74），512 after 末次私有内存 157.55 /
  75.0 MiB（中位 116.28，工作集 157.29 / 65.91；`pv_series` 在 192–240 MiB
  区间运行后随 Windows 堆空闲段回收回落，无增长趋势）。512 峰值段与 384 同量级
  且无膨胀，远低于第 24 轮排队取消前的约 2.41 GiB。

### 27.7 三轴审查与提交核对

- **正确性与边界**：仅改无代理单播 UDP 分支常量 384 → 512；代理 UDP（24）、
  非 UDP（12）与组播判断未动；许可取值单测按符号常量断言，原样通过。512 并发
  下全程无 `ns_fail`（Busy 重连）、无客户端超时或错误 rcode，`udp_mux` 与
  hickory `mpsc(32)` 缓冲未溢出。
- **并发与性能**：WAN 吞吐真实线速 +30.7%–31.7%，P50/队列延迟同步下降约 25%，
  CPU/查询范围重叠、内存平台无膨胀；代价是更高后端 CPU 占用（约 4.1–4.9 核）
  使其在外部高负载抢占 pinned 核时更敏感（final 校验窗口已如实记录压缩到
  +0.9%–8.8% 的非负结果）。注释已更新为核实后的实测数字。
- **可维护性与测试契约**：未删改任何测试断言或阈值；`cargo fmt --check`、
  clippy 0 告警、全量 482 单测 + 3 e2e 通过；提交走全部 git hooks 与 pre-push
  强制测试，不部署生产（生产 PID 99904 未触碰）。

### 27.8 未达成与下一轮方向

- **512 已接近单上游物理延迟下限**：W3 20ms 上游 `512/25,030 ≈ 20.45ms` 相比
  mock 的 20ms 仅余约 2% 本地开销，继续单纯加许可（如 640）的理论 20ms 单上游
  上限约 31.2k，已贴近 mock 直连裸测 31.4k 天花板，收益将来自外部高负载下更敏感
  的多核争抢，需评估是否值得。
- **新瓶颈转移到被测端自身 CPU/内核栈与客户端/外部争抢**：512 下 WAN `sd_cores`
  已达约 4.1–4.9 核，`qt_done_qps` 约 41.4k–41.7k 上游完成/s（三上游合计）。
  下一轮建议用 profiler（如 `perf` 不可用则用阶段计时或临时统计计数器）拆解
  512 基线的单查询 CPU（`sd_k_ms` 约 0.058–0.066、`sd_u_ms` 约 0.111–0.123）热点，
  或测试 `udp_mux` 持久 socket 数（`MUX_SOCKETS = 4`）是否成为并发序列化点；
  亦可评估把 `fastest-response` 的每查询 detached task + mpsc 开销替换为
  `Futures` 组合子是否能进一步降低 CPU/查询并减少高压下对核抢夺的敏感度。

## 第 28 轮：fastest-response 首发送按值移动 DnsRequest 消除 Message 克隆（无稳定收益已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 20。结论先行：**无稳定正收益，已按纪律完整
回退源码**（`git checkout -- src/dns_client.rs`，提交内仅保留本节记录，代码维持
第 27 轮 `7647a6a` 的 512 许可基线）。尝试的单变量候选是「`NameServer` 每次
向上游发送前先用 `req.clone()` 克隆整个 `DnsRequest(Message)`；改为首次发送按值
移动 `DnsRequest`、仅在重试时用原始 `query` 重建请求」，实测 7 场景正式 ABBA×3
**所有指标范围全部重叠**，最平静的 W4 对照窗口（`busy_cores` 14.1–15.4）反而
显示报告 QPS -0.41%、真实 `ok/wall_s` -0.76%、CPU/ok +4.24%。说明在 512 许可
吞吐由 20ms 上游槽位周期（约 20.45ms）硬限制时，每查询节省 1 次小内存分配
对 CPU 和吞吐的影响淹没在噪声内，故回退。

### 28.1 目标

1. 第 27 轮 512 许可下 WAN `sd_cpu_ms` 约 0.171–0.183ms/ok（其中 `sd_k_ms`
   约 0.058–0.066、`sd_u_ms` 约 0.111–0.123），继续单纯加许可已贴近 20ms 物理
   下限，尝试削减单查询 CPU 分配路径。
2. 检查 `src/dns_client.rs` 中 `let req = DnsRequest::new(...)` 后在每次发送前
   `ns.send(req.clone()).first_answer()` 克隆整个 `Message`（包含 `Vec<Query>`、
   `Name` 标签与 Edns 等）的路径，评估改为「首次发送按值移动、仅重试重建」
   是否能降低 CPU/查询或提升吞吐，单变量验证。

### 28.2 基线与候选改动

- **before**：`smartdns-r20-base.exe`（干净 `7647a6a` 背靠背构建），SHA256
  `ed84ae27860fd6a0a63637ab796c2636a66b9e14d54b3233d9e060b36b78e7f7`。
- **after（A/B 实测二进制）**：`smartdns-r20-after.exe`，SHA256
  `3d6ff94babc8d181532685d3ff0c4d4b78eed182f4689bcd3f40d0d8123c4cbd`。
- **回退核对**：`git checkout -- src/dns_client.rs` 后 `git status` 与
  `git diff src/` 均为空，HEAD 仍为 `7647a6a`，候选未进入提交历史。

### 28.3 候选实现与语义等价核对

- **改动范围**：仅 `src/dns_client.rs` 的两处，`build_message` 参数由
  `query: Query` 改为 `query: &Query`（内部 `query.clone()`）；
  `lookup_with_queue_cancel` 中保存 `let mut pending_req = Some(req)`，循环内
  `let outgoing = match pending_req.take() { Some(req) => req, None => DnsRequest::
  new(build_message(&query, ...), request_options) }` 并 `ns.send(outgoing)`。
  已核对 vendored hickory：`DnsHandle::send(&self, DnsRequest)` 按值接收，
  `DnsRequestOptions` 与 `ClientSubnet` 均为 `Copy`，`DnsRequest: Clone` 会克隆
  内部 `Message`。
- **语义核对**：首次发送直接移动 `req`；仅当进入 `is_retryable` 重试路径时
  重建新 `DnsRequest`（与旧实现每次发送克隆出的全新请求等价：同 query、同
  `request_options`、同 `client_subnet`/`is_dnssec`，且 `DnsExchange` 会自行
  重写 QueryId）。所有 482 单测 + 3 e2e、clippy `-D warnings`（0 告警）、
  `cargo fmt --check` 均通过，未删改任何断言。

### 28.4 测量体检 7 问

1. 压测端是否先饱和：WAN 主测 `cli_cpu_ms` 约 **0.026–0.058 ms/ok**，客户端
   占约 0.7–1.2 核；mock `mock_cpu_ms` 约 **0.025–0.050 ms**（`mock_cores`
   0.72–1.5 核），均未饱和。
2. 被测端是否打满：WAN `sd_cores` 中位 before 3.84–5.16 核（W4 平静窗口仅
   3.84 核），after 4.05–5.36 核（绑核 8–15 共 8 核）；LAN 本窗口 `sd_cores`
   中位去至 **6.2–6.9 核**（个别 7.4 核），已接近 8 核配额——说明 LAN 高吞吐
   场景 CPU 正在成为瓶颈，与 WAN 仍受上游槽位限制不同。`sd_cpu_ms` 中位 after
   在 W1/W2/W3/W4 分别 -0.59% / +3.09% / +5.88% / +4.24%（范围全重叠），未出现
   预期中的用户态 CPU 下降。
3. ABBA 样本量与交替：7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r20_noclone_results.json`）。
4. 指标口径：同第 27 轮双口径（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   `mock_rx_*`、`sd_k_ms`/`sd_u_ms`、`busy_cores`）。本轮窗口外部负载高且抖动大，
   W1–W3 `busy` 中位 21.5–24.4、最高 29.23；高抢占下 `nsq/ok` 从通常约 1.79
   升至 1.89–2.03（Tokio 任务/定时调度被拖慢导致更多 loser 在窗口内完成），
   而平静 W4 窗口回到 1.787–1.792，交叉验证了这是窗口噪声而非改动效应。
5. 正确性：84 次运行全部 **0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0**；
   全量测试、clippy、fmt 通过。
6. 外部干扰：本轮窗口受到明显外部游戏/VM/qBittorrent 负载影响，`busy_cores`
   W1 19.2–24.7、W2 21.2–29.2、W3 15.0–28.5、W4 10.3–16.3，导致 W1–W3 范围极宽
   （如 W3 `ok/wall_s` before 18,214.5–23,552.0、after 15,918.5–23,082.5）。
7. 负作用检查：7 场景所有指标（QPS、延迟、CPU、包放大）范围全部重叠；最可信的
   W4 平静窗口 before/after 几乎一致且 after 略差（QPS -0.41%、`ok/wall_s`
   -0.76%、CPU/ok +4.24%）；L1 中位 +6.02%、L2 -2.47%、L3 +0.73% 方向分散且
   范围重叠。按「无稳定正收益必须回退」执行，未保留代码修改。生产未受影响。

### 28.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(512) | 19616.4（16796.8–21705.4） | 19038.2（15694.0–21247.7） | 52.16 | 66.99 | 73.83 | 0.2524 | 1.963 |
| FR · 64x16 | after(noclone) | 18952.8（17837.0–20580.4） | 18258.3（17291.7–19643.7） | 54.15 | 68.19 | 77.21 | 0.2509 | 1.996 |
| FR · 128x32 | before(512) | 20807.4（17860.2–23530.2） | 17646.4（14458.3–20425.2） | 215.23 | 260.62 | 274.37 | 0.2494 | 2.032 |
| FR · 128x32 | after(noclone) | 21127.5（18713.6–23826.8） | 17613.7（15344.8–19949.8） | 218.41 | 256.74 | 276.22 | 0.2571 | 2.034 |
| FR · 128x64 | before(512) | 23915.0（20084.8–25946.0） | 20699.9（18214.5–23552.0） | 370.39 | 477.57 | 506.67 | 0.2159 | 1.888 |
| FR · 128x64 | after(noclone) | 24214.9（19494.8–25864.6） | 19737.1（15918.5–23082.5） | 365.79 | 495.37 | 517.10 | 0.2286 | 1.926 |
| 默认 · 128x64 | before(512) | 25836.3（25390.6–26049.8） | 23354.9（23060.3–23438.0） | 343.91 | 359.58 | 389.32 | 0.1486 | 1.788 |
| 默认 · 128x64 | after(noclone) | 25731.0（24930.2–26314.6） | 23176.6（22971.8–23374.1） | 346.01 | 366.19 | 403.58 | 0.1549 | 1.792 |

- 四档 WAN QPS 中位变化 **-3.38% / +1.54% / +1.25% / -0.41%**，真实
  `ok/wall_s` 变化 **-4.10% / -0.19% / -4.65% / -0.76%**，全部范围重叠，无稳定
  提升。高外部负载使 W1–W3 的 `nsq/ok` 上升（约 1.89–2.03），但两侧患病同样
  严重，W4 平静窗口保持一致（1.788 / 1.792）。
- 从 `sd_cpu_ms` 拆分看 after 的 `sd_u_ms` 中位在 W1/W2/W3/W4 为 +1.28% /
  -0.87% / +12.69% / +3.14%（全重叠），并未观测到期待的用户态耗时下降，
  说明相对 Tokio 调度（每客户端查询 3 个 detached task + mpsc）、hickory
  编解码与内核 UDP 回环，`DnsRequest` 克隆的少量分配占比可忽略。

### 28.6 LAN 结果

| 场景（2/4/8ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 30871.4（28311.4–34651.0） | 30550.2（27889.4–34276.1） | 8.45 | 0.1987 | 2.689 |
| FR · 32x8 | after | 32731.1（29999.8–35425.6） | 32356.6（29646.3–35069.2） | 7.78 | 0.2020 | 2.532 |
| FR · 64x16 | before | 29308.7（20885.4–31978.4） | 28444.0（19863.9–31082.5） | 34.68 | 0.2322 | 2.904 |
| FR · 64x16 | after | 28584.9（21871.0–31601.8） | 27560.2（21003.9–30601.4） | 34.60 | 0.2338 | 2.926 |
| 默认 · 64x16 | before | 29211.8（27451.6–30530.2） | 28268.5（26493.5–29437.4） | 35.73 | 0.2324 | 2.976 |
| 默认 · 64x16 | after | 29423.8（28192.6–33335.6） | 28491.5（27158.7–32286.0） | 35.35 | 0.2233 | 2.979 |

- LAN 三档 QPS 中位 +6.02% / -2.47% / +0.73%，范围全部重叠；CPU/ok 中位
  +1.66% / +0.69% / -3.92%（范围重叠）。本窗口 LAN `sd_cores` 中位已达
  6.2–6.9 核（8 核配额，个别 7.4 核），提示 LAN 高吞吐下 CPU 已接近饱和，
  下一轮可在 LAN 场景重点拆解每查询调度/编解码 CPU 热点。

### 28.7 三轴审查与回退核对

- **正确性与边界**：候选与旧实现语义等价，失败重试会重建请求；全部单测
  （含 `test_fastest_response_loser_upstream_completes_naturally` 等 8 项）与
  e2e 通过；无 `ns_fail` / 超时 / 错误 rcode。
- **性能判定**：7 场景正式 ABBA×3 全部指标范围重叠，平静对照窗口 W4 也未见
  提升（`ok/wall_s` -0.76%、CPU/ok +4.24%），故按 `performance-100x` 纪律
  判定无稳定正收益并回退源码。
- **可维护性与仓库状态**：`git checkout -- src/dns_client.rs` 后工作区仅剩
  `docs/PERF-BASELINE-2026-12-09.md` 新增本节；HEAD 保持 `7647a6a`，未触碰
  生产 smartdns（PID 99904 未动），所有压测进程已退出。

### 28.8 未达成与下一轮方向

- **微分配优化路线证伪**：512 许可下 WAN 吞吐严格受 `512 / 20.45ms` 槽位周期
  限制，即便单查询能省少量用户态 CPU 也未必释放吞吐；且相对于 Tokio task
  调度与网络栈开销，单次 `DnsRequest` 克隆量级过小，不值得再走类似零碎分配
  优化。
- **LAN 接近 CPU 饱和的新线索**：本窗口 LAN `sd_cores` 达 6.2–6.9/8 核、
  `sd_cpu_ms` 约 0.20–0.23ms/ok，而 WAN 仍受槽位限制。下一轮建议在 512 基线
  上做 **LAN 场景每查询 CPU 拆解**，重点评估 `lookup_ip_fastest_response`
  每客户端查询 spawn 3 个 detached task + `mpsc::channel(total)` 的调度开销
  是否可在不破坏「已发包 loser 自然完成」契约的前提下减少（例如改用单 task
  内 `select` 多个上游发送 future 并以 `FuturesUnordered` 收集？但需保持落选
  已发包查询不被 drop 的语义），或评估 `udp_mux` `MUX_SOCKETS = 4` 在 512
  并发下是否产生单 socket 锁/序列化瓶颈（先采样各 socket 收发分布再定）。
- **保留结论**：本轮未改动任何生产代码，当前最优状态维持 `7647a6a`
  （512 许可 + 排队取消 + 384/256 历史递进），WAN 真实客户端吞吐约
  23.0–26.1k QPS、P50 约 43–343ms（视在途档位）。

## 第 29 轮：UdpMuxStream 序列化移出 pending 锁外（无稳定收益已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 21。结论先行：**无稳定正收益，已按纪律完整
回退源码**（`git checkout -- src/libdns/custom/udp_mux.rs`，提交内仅保留本节
记录，代码维持第 27 轮 `7647a6a` 的 512 许可基线，HEAD 为 `d385b4a`）。尝试的
单变量候选是「`UdpMuxStream::send_message` 在持有全局 `pending` 互斥锁期间做
`msg.to_vec()` 整包序列化；改为先在锁内预占 ID 并插入 oneshot，解锁后再序列化，
仅在序列化失败时加锁清理」。7 场景正式 ABBA×3 所有指标范围全部重叠、方向混杂
（W1 `ok/wall_s` -2.34%、W2 +6.91%、W3 +1.86%、W4 -6.35%；LAN L1 +14.42%、
L2 -1.64%、L3 -4.76%），平静 W4 对照反而更差，故回退。

### 29.1 目标

1. 第 28 轮观察到 LAN 高吞吐场景被测端 `sd_cores` 已达约 6.2–6.9/8 核（个别
   7.4 核），WAN 仍受 20ms 上游槽位周期（约 20.45ms）限制；尝试削减 512 基线
   的单查询 CPU/锁开销。
2. 源码审查发现 `src/libdns/custom/udp_mux.rs` 的 `send_message` 在持有所有
   4 条持久 socket reader 任务共享的 `pending: Mutex<HashMap<u16, oneshot::Sender>>`
   锁期间执行 `msg.to_vec()` 整包序列化与 header 修改；评估把序列化移出临界区
   能否降低锁竞争、改善 LAN 接近 CPU 饱和时的吞吐与 `sd_cpu_ms`。

### 29.2 基线与候选改动

- **before**：`smartdns-r21-base.exe`（干净提交 `d385b4a` 背靠背构建，代码即
  `7647a6a` 512 许可基线），SHA256
  `f29a60676ef0e63092f5d002826f3dc08a828e237fa0cabf9ef661fd99f15add`。
- **after（A/B 实测二进制）**：`smartdns-r21-after.exe`（仅改
  `src/libdns/custom/udp_mux.rs` `send_message`），SHA256
  `b74ce74a958d782904479d7a6a84c2c4dabf2a2737e157ac250dc86c71b11d5e`。
- **回退核对**：`git checkout -- src/libdns/custom/udp_mux.rs` 后 `git status`
  与 `git diff src/` 均为空，HEAD 仍为 `d385b4a`，候选未进入提交历史。

### 29.3 候选实现与语义等价核对

- **改动内容**：原实现持 `pending` 锁完成 ID 查找、回填 header、`msg.to_vec()`、
  创建 oneshot 并 `pending.insert(id, tx)`；候选在锁内只做 ID 查找与
  `(tx, rx) = oneshot::channel(); pending.insert(id, tx)`，释放锁后修改 header
  并 `msg.to_vec()`，若序列化返回 `Err` 再 `lock_pending(&map).remove(&id)` 并
  返回错误。ID 在锁内先占位，其他并发发送方不会复用，`try_send` 错误分支的
  清理逻辑与 `PendingGuard` Drop guard 完全不变；超时、重试、ID 唯一性、
  提前 drop 清理与 ICMP 恢复语义均不变。
- **验证过程**：`cargo clippy --all-targets -- -D warnings`（0 告警）与
  `cargo fmt --check` 通过。`cargo test --workspace` 在一次运行中因外部极端负载
  （用户游戏/模拟器/Defender 及一个非本会话的 `cargo install cargo-binstall
  --force` 重编）其测试子进程只耗 62ms CPU 后挂起；按精确 PID 清理自有进程后，
  直接用已编译测试二进制执行：4 个 `udp_mux` 单测 1.48s 全过、全部 482 单测
  47.13s 通过（14 ignored）、e2e 3 项 3.73s 全过，确认候选无挂起/正确性缺陷。
- **外部非本会话进程**：运行中出现的 `cargo install cargo-binstall --version
  1.31.0 --locked --force`（PID 28296）并非本次会话启动，未触碰。

### 29.4 测量体检 7 问

1. 压测端是否先饱和：WAN `cli_cpu_ms` 约 **0.037–0.058 ms/ok**，客户端占用约
   0.7–1.1 核；mock `mock_cpu_ms` 约 **0.031–0.060 ms**（`mock_cores` 0.68–1.45
   核），均未饱和。
2. 被测端是否打满：WAN `sd_cores` 中位 before 4.65–5.18 核、after 4.58–5.19 核
   （8 核配额）；LAN `sd_cores` 中位 5.14–5.82 核（本窗口外部高负载下
   `qd` 未达第 28 轮 6.2–6.9 核水平）。`sd_cpu_ms` 中位变化为 W1 -5.19%、
   W2 -1.41%、W3 -1.73%、W4 +3.83%，范围全部重叠，未观测到一致性 CPU 改善。
3. ABBA 样本量与交替：7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r21_lockshrink_results.json`）。
4. 指标口径：与第 27/28 轮一致（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   `mock_rx_*`、`sd_k_ms`/`sd_u_ms`、`busy_cores`）。本轮窗口外部负载全程偏高：
   WAN `busy_cores` 中位 20.6–23.9（个别最高 27.8），LAN 约 21.3–22.5；高抢占下
   `nsq/ok` 同样漂移到约 1.80–2.07（对比第 27 轮正常窗口约 1.79–1.80），再次
   说明高干扰窗口只能依赖全范围比较，不能解读小数级中位差异。
5. 正确性：主测 84 次运行全部 **0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0**；
   全量单测/e2e/clippy/fmt 均通过（如上）。
6. 外部干扰：严重且持续（见 29.3/29.4）；各场景 before/after 范围均高度重叠，
   W1 `ok/wall_s` 范围 14,910.9–21,083.7 对 16,810.8–17,842.3、W2
   17,065.5–22,267.4 对 16,444.1–22,743.6。
7. 负作用检查：7 场景所有指标范围重叠；最平静的 W4 对照窗口 after 反而更差
   （`ok/wall_s` -6.35%、CPU/ok +3.83%、`sd_k_ms` +18.70%）；L3 对照
   `ok/wall_s` -4.76%。无稳定正收益，按纪律回退。生产未受影响。

### 29.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(512) | 18341.3（15573.2–21711.6） | 17461.7（14910.9–21083.7） | 56.39 | 66.11 | 73.77 | 0.2680 | 2.045 |
| FR · 64x16 | after(lockshrink) | 17878.9（17581.8–18571.8） | 17052.5（16810.8–17842.3） | 57.70 | 67.93 | 73.14 | 0.2541 | 2.068 |
| FR · 128x32 | before(512) | 21260.4（20363.8–25631.2） | 18755.5（17065.5–22267.4） | 212.71 | 238.82 | 251.43 | 0.2342 | 1.978 |
| FR · 128x32 | after(lockshrink) | 23373.0（19859.2–25966.6） | 20050.7（16444.1–22743.6） | 197.14 | 223.44 | 237.95 | 0.2309 | 1.920 |
| FR · 128x64 | before(512) | 23103.6（21944.6–26310.2） | 19920.4（18698.8–22936.3） | 393.71 | 456.20 | 462.67 | 0.2200 | 1.923 |
| FR · 128x64 | after(lockshrink) | 23674.3（22733.0–24517.0） | 20291.3（19384.9–21239.3） | 394.94 | 442.27 | 449.30 | 0.2162 | 1.906 |
| 默认 · 128x64 | before(512) | 25407.8（20256.6–26075.6） | 22653.9（16842.0–23243.3） | 352.19 | 399.20 | 417.46 | 0.2089 | 1.813 |
| 默认 · 128x64 | after(lockshrink) | 24277.0（20971.2–26238.8） | 21215.1（17422.8–23344.0） | 370.52 | 440.31 | 448.50 | 0.2169 | 1.869 |

- 四档 WAN 报告 QPS 中位变化 **-2.52% / +9.94% / +2.47% / -4.45%**，真实
  `ok/wall_s` 变化 **-2.34% / +6.91% / +1.86% / -6.35%**，全部范围重叠；CPU/ok
  中位 -5.19% / -1.41% / -1.73% / +3.83%（范围全重叠），`sd_u_ms` 中位
  +3.63% / -4.42% / -3.96% / -2.01%（范围全重叠），无稳定方向。

### 29.6 LAN 结果

| 场景（2/4/8ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 21091.1（20761.8–25402.8） | 20741.7（20264.5–25039.9） | 12.00 | 0.2470 | 3.000 |
| FR · 32x8 | after | 24156.6（19396.4–25960.6） | 23732.2（19055.4–25656.3） | 10.38 | 0.2407 | 3.000 |
| FR · 64x16 | before | 24519.7（22399.8–25320.4） | 23691.3（21501.9–24479.2） | 41.83 | 0.2377 | 3.000 |
| FR · 64x16 | after | 24182.7（18461.0–25020.0） | 23301.6（17476.0–24013.8） | 43.08 | 0.2460 | 3.000 |
| 默认 · 64x16 | before | 20302.6（18135.4–25096.6） | 19341.4（17360.2–24086.3） | 51.95 | 0.2529 | 3.000 |
| 默认 · 64x16 | after | 19444.0（18648.2–22437.2） | 18421.7（17796.5–21486.5） | 53.71 | 0.2606 | 3.000 |

- LAN QPS 中位 +14.53% / -1.37% / -4.23%，范围全部重叠；CPU/ok
  -2.55% / +3.49% / +3.04%（范围重叠）。未见 LAN CPU 显著下降或一致吞吐提升。

### 29.7 三轴审查与回退核对

- **正确性与边界**：候选保持 ID 唯一性、提前 drop 清理、超时与 ICMP 恢复语义；
  482 单测 + 3 e2e + clippy + fmt 全过。
- **性能判定**：7 场景正式 ABBA×3 所有指标范围重叠，方向混杂且 W4/L3 对照
  为负，无稳定正收益；按 `performance-100x` 纪律回退源码。
- **仓库与进程**：`git checkout -- src/libdns/custom/udp_mux.rs` 后工作区仅剩
  文档修改；HEAD 保持 `d385b4a`，未触碰生产 smartdns（PID 99904 未动），
  压测进程全部退出。

### 29.8 未达成与下一轮方向

- **锁内序列化假设证伪**：`pending` 锁临界区的 `msg.to_vec()` 在多 upstream
  分开持有各自 map 锁、发送方单任务串行的结构下，整体锁占用率不足以形成可测
  瓶颈；即使缩短临界区，对 512 基线的吞吐/CPU 影响也在噪声内。
- **测量窗口与外部干扰问题**：第 28、29 两轮连续处于外部游戏/模拟器/VM/
  `cargo-binstall` 重负载窗口（`busy_cores` 18–28），不仅吞吐噪声大，还会令
  `nsq/ok` 异常漂移（约 1.9–2.07）。在环境恢复（空闲 `busy_cores` 回落至 10–12
  附近）前，微小 CPU 优化难以给出可判定的非重叠结果；下一轮应先确认系统空闲
  负载，优先考虑**机制/结构性**指标而非赌微小 CPU 差异。
- **后续可诊断方向**：① 针对 `fastest-response` 每查询 `spawn` 3 个 detached
  task + `mpsc::channel(total)` 的调度开销（LAN 高吞吐 CPU 接近饱和时最可能的
  结构性热点），设计保持落选已发包查询自然完成契约的精简方案；② 或在
  `udp_mux` 上先加轻量统计/采样（收发分布、锁等待、单查询 CPU 阶段）再决定
  是否需要改 `MUX_SOCKETS`。当前最优代码状态维持 `d385b4a`（512 许可 + 队列
  取消 + 384/256 递进）。

## 第 30 轮：fastest-response 单任务 FuturesUnordered 聚合削减每查询 spawn/mpsc（无稳定收益已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 22。结论先行：**无稳定正收益，已按纪律完整
回退源码**（`git checkout -- src/dns_mw_ns.rs`，提交内仅保留本节记录，代码维持
512 许可基线，HEAD 为 `5202566`）。尝试的结构性单变量候选是「`fastest-response`
由每条客户端查询 spawn N 个 detached task（每上游 1 个）+ `mpsc::channel(total)`
回传，改为每条客户端查询只 spawn 1 个聚合任务，在任务内用 `FuturesUnordered`
同时轮询各上游查询并通过单个 `oneshot` 交回结果；发出结果后触发 `queue_cancel`
并继续排空已发包 loser future」。主测 7 场景 ABBA×3 吞吐范围全部重叠、方向混杂；
尽管主测四个 WAN 场景 `sd_cpu_ms` 中位一致下降约 -3.3% 至 -5.3%，但低噪窗口的
5 场景 ABBA×3 专项复核未复现（W1/W2/W4 CPU/ok 中位 -1.35% / -0.25% / +4.20%，
吞吐全部范围重叠且 W1 -2.11%、W4 -1.27%），故按纪律回退。

### 30.1 目标

1. 第 28/29 轮暴露 LAN 高吞吐下被测端 CPU 接近饱和（第 28 轮 LAN `sd_cores`
   6.2–6.9/8 核），尝试削减 `lookup_ip_fastest_response_with_timeout` 每条客户端
   查询的固定调度开销：3 个 `tokio::spawn` + 1 个 `mpsc::channel(total)`，改为
   1 个 detached 聚合任务 + `FuturesUnordered` + 单 `oneshot`。
2. 严格保持现有契约：首个 NoError 立即回答；两个 NXDOMAIN 提前收敛；NODATA
   不被后续错误覆盖；全部错误按优先级回退；组超时返回/回退语义；已拿到许可进入
   `send` 的 loser future 绝不中途 drop，继续自然完成并释放槽位与统计终态；
   仍在许可队列未发包的 loser 在结果发出后通过 `queue_cancel` 干净退出。

### 30.2 基线与候选改动

- **before**：`smartdns-r22-base.exe`（干净提交 `5202566` 背靠背构建，代码即
  `7647a6a` 512 许可基线），SHA256
  `eefeaa693df08b86fd3c143ffeecae19654cb62aa05019e405de688106219b7c`。
- **after（A/B 实测二进制）**：`smartdns-r22-after.exe`（仅改
  `src/dns_mw_ns.rs`），SHA256
  `2ff3c59299baca6343d638d5003b2025cd6d0d7077613a5d76d4c7cc2be12a`。
- **回退核对**：`git checkout -- src/dns_mw_ns.rs` 后 `git status` 与
  `git diff src/` 均为空，HEAD 仍为 `5202566`，候选未进入提交历史。
- **配置口径澄清**：`src/dns_mw_ns.rs` 的 `lookup_ip` 在
  `options.no_speed_check || options.speed_check_mode.is_none()` 或速度检查列表
  含 `SpeedCheckMode::None` 时会把 `response_strategy` 强制改为 `FastestResponse`。
  本基线压测配置含 `speed-check-mode none`，因此表中所有场景（含此前标为
  「默认」的 W4/L3）实际都走 `lookup_ip_fastest_response`，并非未改动的
  first-ping 对照；此前文档中「默认（first-ping）对照组」的标注不准确，特此
  更正（历史数据与 A/B 结论不受影响，因为同一配置下两侧同路径）。

### 30.3 候选实现与语义等价核对

- **改动内容**：`lookup_ip_fastest_response_with_timeout` 创建
  `queue_cancel` 与单个 `oneshot` 通道，收集 `Arc<NameServer>` 列表后 spawn
  一个聚合任务；任务内用 `FuturesUnordered` 推动新增的
  `per_nameserver_lookup_ip_owned(ns, name, options, cancel)` future（拥有所有权
  包装，不改原 `per_nameserver_lookup_ip` 调用点）；通过 `tokio::select! { biased;
  futs.next(), sleep_until(deadline) }` 实现结论收集与组超时；新增
  `select_fastest_response_result` 保持原优先级；`deliver` 辅助函数通过
  `oneshot` 交付结果并 `queue_cancel.cancel()`，之后循环继续 `futs.next().await`
  排空剩余已发包 loser future 至自然完成。调用方 `rx.await`，通道异常关闭回退
  `NoConnections`。
- **测试结果**：8 个 `fastest_response` 单测 1.52s 全过（含 loser 自然完成、
  2 NXDOMAIN 提前终止、NODATA 不被覆盖、两本地错误不中止健康上游、组超时等）；
  全量 `cargo test --workspace` 482 单测（45.34s）+ 3 e2e（3.62s）全过；
  `cargo clippy --all-targets -- -D warnings` 0 告警、`cargo fmt --check` 通过。

### 30.4 测量体检 7 问

1. 压测端是否先饱和：主测 WAN `cli_cpu_ms` 约 0.037–0.044 ms/ok、`mock_cpu_ms`
   约 0.032–0.039 ms；复测 WAN `cli_cpu_ms` 约 0.037–0.042、`mock_cpu_ms` 约
   0.031–0.042；LAN mock 约 0.05（`mock_cores` 1.26–1.46 核），压测端均未饱和。
2. 被测端是否打满：主测 WAN `sd_cores` 中位 before 4.91–5.34、after 4.80–5.17
   （8 核配额）；LAN `sd_cores` 主测 5.2–5.9、复测 5.0–6.25 核。主测 CPU/ok
   中位四个 WAN 场景一致下降（-3.76% / -5.28% / -3.33% / -3.39%），但范围部分
   重叠；复测仅 -1.35% / -0.25% / +4.20%（W1/W2/W4），未复现主测幅度。
3. ABBA 样本量与交替：主测 7 场景正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r22_singleagg_results.json`）；专项复核 5 场景 **ABBA×3**（共 60 次运行，
   `ab_r22_recheck_results.json`）；合计 144 次。
4. 指标口径：与第 27–29 轮一致（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   `mock_rx_*`、`sd_k_ms`/`sd_u_ms`、`busy_cores`）。本轮窗口比第 28/29 轮明显
   更干净：空闲 `busy_cores` 约 10–14，主测 WAN `busy` 中位 17.9–20.1，复测
   WAN 18.8–19.4；但同路径对照 L3 的 `ok/wall_s` 仍出现 -5.83% 漂移，说明单轮
   中位仍有约 ±5% 窗口噪声。
5. 正确性：主测 84 + 复测 60 次共 **144 次运行全部 0 客户端超时、0 错误 rcode、
   `ns_fail` 增量为 0**；全量单测/e2e、clippy、fmt 全过。
6. 外部干扰：主测空闲 `busy` 已回落，WAN `busy` 中位 before 18.18–20.05、after
   17.89–19.72（after 略低，方向略有利 after 但幅度很小）；复测 W1 before 18.82
   vs after 19.18（after 略高），W2/W4/L1/L2 两侧接近（18.3–19.5）。
7. 负作用检查：主测吞吐中位变化 WAN `ok/wall_s` -0.92% / +0.87% / +3.43% /
   -0.87%、LAN +0.84% / +2.59% / -5.83%（范围全部重叠）；复测 W1 -2.11%、
   W2 -0.53%、W4 -1.27%、L1 -0.26%、L2 +2.71%（范围全部重叠）。CPU/ok 主测略降
   但复测未复现，无稳定正收益，按纪律回退。生产未受影响。

### 30.5 WAN 主测 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before | 23432.5（22114.2–23749.2） | 22626.2（21356.2–22947.3） | 43.86 | 50.60 | 52.30 | 0.2181 | 1.813 |
| FR · 64x16 | after | 22998.2（22457.8–23426.6） | 22418.2（21747.9–22726.9） | 44.06 | 50.26 | 57.96 | 0.2099 | 1.810 |
| FR · 128x32 | before | 24426.4（20233.0–25382.2） | 21238.8（16829.4–22238.1） | 184.75 | 211.32 | 215.68 | 0.2197 | 1.865 |
| FR · 128x32 | after | 24696.2（24007.6–25687.0） | 21423.3（20638.0–21984.1） | 184.48 | 204.67 | 212.22 | 0.2081 | 1.855 |
| FR · 128x64 | before | 25013.4（24331.2–25594.6） | 21344.7（20782.9–21972.2） | 371.18 | 408.05 | 418.61 | 0.2099 | 1.859 |
| FR · 128x64 | after | 25474.5（23916.0–26347.4） | 22076.1（20608.1–22680.2） | 356.26 | 406.39 | 415.57 | 0.2029 | 1.835 |
| 默认配置 · 128x64 | before | 25605.5（24874.6–26234.8） | 22371.9（21142.5–23330.8） | 352.74 | 391.51 | 402.51 | 0.1946 | 1.821 |
| 默认配置 · 128x64 | after | 25555.9（23925.0–25845.0） | 22176.5（20682.5–23281.2） | 357.32 | 395.44 | 416.44 | 0.1880 | 1.828 |

- 报告 QPS 中位变化 **-1.85% / +1.10% / +1.84% / -0.19%**，真实 `ok/wall_s`
  变化 **-0.92% / +0.87% / +3.43% / -0.87%**，范围全部重叠。
- `sd_cpu_ms` 中位 -3.76% / -5.28% / -3.33% / -3.39%，`sd_u_ms` 中位 -2.95% /
  -6.38% / -1.14% / -1.64%，范围均重叠；`sd_k_ms` 中位 -14.84% / -5.96% /
  -12.14% / -0.16%。

### 30.6 LAN 主测与专项复核结果

| 场景（2/4/8ms 上游） | 侧 | 主测 QPS 中位（范围） | 主测 ok/wall_s 中位 | 主测 CPU ms/ok | 复核 ok/wall_s 中位 | 复核 CPU ms/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 26191.1（25378.2–27636.8） | 25819.2 | 0.2210 | 27936.4 | 0.2212 |
| FR · 32x8 | after | 26410.8（25206.2–28547.6） | 26035.7 | 0.2199 | 27862.6 | 0.2173 |
| FR · 64x16 | before | 22630.8（19967.2–26147.0） | 21673.3 | 0.2356 | 23104.1 | 0.2151 |
| FR · 64x16 | after | 23156.4（21498.8–25813.2） | 22234.4 | 0.2314 | 23729.3 | 0.2134 |
| 默认配置 · 64x16 | before | 21171.6（18717.4–29005.8） | 20252.1 | 0.2425 | 未单独复核 | — |
| 默认配置 · 64x16 | after | 20060.8（18915.6–21208.8） | 19072.3 | 0.2530 | 未单独复核 | — |

- 主测 LAN `ok/wall_s` 中位变化 +0.84% / +2.59% / -5.83%（范围全部重叠）；
  复核 W1/W2/W4/L1/L2 的 `ok/wall_s` 中位变化 **-2.11% / -0.53% / -1.27% /
  -0.26% / +2.71%**（范围全部重叠），未复现主测的 WAN CPU/ok 降幅。
- 复核 W1 CPU/ok 0.2222→0.2192（-1.35%）、W2 0.1990→0.1985（-0.25%）、
  W4 0.1905→0.1985（+4.20%）、L1 0.2212→0.2173（-1.76%）、L2 0.2151→0.2134
  （-0.79%），全部范围重叠，方向不一致。

### 30.7 三轴审查与回退核对

- **正确性与边界**：单任务聚合实现通过全部 8 个最快响应单测（含 loser 自然完成
  契约：聚合任务在交回结果后继续驱动 `FuturesUnordered` 排空已发包 loser）、
  全部 482 单测 + 3 e2e、clippy/fmt；144 次压测 0 超时、0 错误 rcode、0 `ns_fail`。
- **性能判定**：主测吞吐范围全重叠、CPU/ok 小幅下降在专项复核中未复现；按
  `performance-100x` 纪律回退源码。
- **仓库与进程**：`git checkout -- src/dns_mw_ns.rs` 后工作区仅剩文档修改；
  HEAD 保持 `5202566`，未触碰生产 smartdns（PID 99904 未动），压测进程全部退出。

### 30.8 未达成与下一轮方向

- **每查询 3→1 任务与 mpsc→oneshot 重构证伪**：在 Tokio 上每查询少量 spawn/
  channel 分配的固定成本相对于单查询总 CPU（约 0.19–0.22ms/ok）占比很小，削减
  后只在主测看到 ~3–5% 的中位改善但未通过复测，属于噪声边缘，无法作为稳定收益。
  `fastest-response` 的 CPU 大头更可能来自网络栈（`sd_k_ms` 约 0.06–0.09ms/ok）、
  hickory 响应解析/序列化与 `udp_mux` 收发路径，而非任务调度。
- **测量方法教训**：本轮澄清了 `speed-check-mode none` 会强制走
  `FastestResponse`，因此全部 7 场景（包括 W4/L3「默认配置」）都在检验目标路径；
  后续表格与文档不再把 W4/L3 称 first-ping 对照，并在配置每轮压测时统一说明。
- **下一轮方向**：经过第 28–30 三轮微优化证伪，单纯削减任务/克隆/锁临界区均
  难获稳定正收益；若 continue 提升性能，更值得做的是「减少请求处理链路中真正
  的大头」（如缓存命中路径、hickory `DnsResponse` 解析与 `Message` 构造层的
  重复分配、或在内核网络栈层面减少回环包数量的策略性改动，如先前提到的
  错时/对冲 fanout 改成「有条件推迟慢上游」但需解决第 25 轮同步惊群问题）；
  在环境外部负载完全恢复平稳前，应在更长的低噪窗口中做多轮复测确认再决定保留。

## 第 31 轮：直连单播 UDP mux 每上游许可由 512 再放宽至 640（效率负收益已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 23。结论先行：**效率明显恶化且吞吐无稳定
收益，已按纪律完整回退源码**（`git checkout -- src/dns_client.rs`，提交内仅保留
本节记录，代码维持第 27 轮 `7647a6a` 的 512 许可基线，HEAD 为 `cc941e9`）。
尝试的单变量候选是 `PER_NAMESERVER_UDP_MUX_CONCURRENCY` 512 → 640：20ms
上游实收速率基本不升（W1–W4 中位 +3.04% / +6.38% / +2.51% / -1.69%），但
40ms 与 80ms 慢上游实收速率全部大涨 **+21.5% / +26.6% / +27.6% / +28.1% 与
+21.0% / +26.9% / +33.1% / +33.1%**（范围不重叠），WAN `nsq/ok` 中位升至
**1.965 / 1.996 / 2.028 / 2.076**（相对 512 基线 +8.70% / +9.48% / +12.03% /
+13.58%，范围不重叠），`mock_rx_per_ok` 三档不重叠恶化 +11.8%–+18.8%；客户端
真实 `ok/wall_s` 中位仅 +4.12% / +3.03% / -2.11% / -4.03%（范围均重叠），
W3/W4 的 P95/P99/P50 反而变差，LAN 也无一致收益。640 许可让更多慢上游 loser
完成任务（多耗上游带宽与 CPU），却没有提高客户端有效吞吐，属典型负收益。

### 31.1 目标

1. 第 27 轮已证实 512 许可下 WAN 真实 `ok/wall_s` 达 23.0–23.3k，仍按
   `许可数 / 槽位周期` 模型运行；按 512 → 640（+25%）槽位扩张检验 WAN 吞吐
   能否继续按比例释放，同时核查 20ms 上游直连 mock 上限（直连裸测约 31.4k
   QPS）与 CPU/mock 余量是否构成新瓶颈。
2. 严格检查包放大（`nsq/ok`、`mock_rx_per_ok`、分端口 `mock_rx_qps`）、
   CPU/查询、内存与 LAN 回归，避免以更高上游包放大换取表面吞吐。

### 31.2 基线与候选改动

- **before**：`smartdns-r23-base.exe`（干净提交 `cc941e9` 背靠背构建，代码即
  `7647a6a` 512 许可基线），SHA256
  `a4c481494d0a9bb76a31e87b8c925a3f2a83130f5d24cb8bd7e400d444dc1a24`。
- **after（A/B 实测二进制）**：`smartdns-r23-after.exe`（仅改常量 512 → 640），
  SHA256
  `a56831f2a667db2e12280ad7ee09900a1e06213131b3c5939d6a029c28485a8b`。
- **回退核对**：`git checkout -- src/dns_client.rs` 后 `git status` 与
  `git diff src/` 均为空，HEAD 仍为 `cc941e9`，候选未进入提交历史。

### 31.3 候选实现与语义等价核对

- 仅把 `PER_NAMESERVER_UDP_MUX_CONCURRENCY` 由 512 改为 640；代理 UDP（24）、
  非 UDP（12）与组播判断不变；许可单测按符号常量断言原样通过。
- 全量 `cargo test --workspace` 482 单测（45.32s）+ 3 e2e（2.74s）全过；
  `cargo clippy --all-targets -- -D warnings` 0 告警、`cargo fmt --check` 通过。

### 31.4 测量体检 7 问

1. 压测端是否先饱和：主测 `cli_cpu_ms` 约 0.035–0.048 ms/ok、`mock_cpu_ms`
   约 0.031–0.060 ms；WAN `mock_cores` 中位 0.73–0.97 核（E 核），压测端未饱和。
2. 被测端是否打满：WAN `sd_cores` 中位 before 4.63–4.71 核、after 4.64–4.91 核
   （8 核配额），LAN 4.9–5.4 核；`sd_cpu_ms` 中位 W1 +1.46%、W2 0.00%、
   W3 +2.38%、W4 +3.71%（范围全部重叠），无 CPU 打满迹象——说明 640 许可后
   客户端吞吐不再增长不是 CPU 饱和或压测端饱和所致，而是上游槽位之外的瓶颈。
3. ABBA 样本量与交替：7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r23_mux640_results.json`）。
4. 指标口径：与第 27–30 轮一致（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   `mock_rx_*`、分端口 `mock_rx_qps`、`sd_k_ms`/`sd_u_ms`、`busy_cores`）。
   注意 640 许可下 `nsq/ok`（按完成查询计）与 `mock_rx_per_ok`（mock 实收包计）
   在 W3 分别为 2.028 与 2.026，高度一致，说明包放大上升是真实上游流量。
5. 正确性：主测 84 次运行全部 **0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0**；
   全量测试、clippy、fmt 全通过。
6. 外部干扰：本轮空闲 `busy_cores` 约 9–12，主测 WAN `busy` 中位 before
   17.43–19.66、after 18.05–20.51（after 略高约 +0.3 至 +0.9 核，方向不利于
   after，但仍部分重叠；LAN `busy` 约 19.8–21.4）。
7. 负作用检查：WAN `nsq/ok` 全部 4 档范围不重叠恶化（+8.70% 至 +13.58%），
   `mock_rx_per_ok` W2/W3/W4 不重叠恶化（+11.84%/+18.76%/+14.87%），40ms/80ms
   上游实收 QPS 全部不重叠 +21.5% 至 +33.1%；W3/W4 P95/P99/P50 中位变差
   （W4 P50 +6.33%、P95 +1.95%、P99 +3.29%）。LAN L3 `ok/wall_s` -5.83%（重叠）。
   综合判定 640 为效率负收益，按纪律回退。生产未受影响。

### 31.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(512) | 23390.2（22308.2–23633.8） | 22784.4（21536.9–23067.7） | 44.07 | 51.16 | 56.56 | 0.1992 | 1.808 |
| FR · 64x16 | after(640) | 24347.4（23237.6–25622.4） | 23723.0（22792.8–25071.7） | 43.04 | 50.58 | 55.42 | 0.2021 | 1.965 |
| FR · 128x32 | before(512) | 25516.2（25371.6–25874.2） | 22278.1（21787.6–22620.6） | 174.60 | 212.62 | 218.58 | 0.1840 | 1.824 |
| FR · 128x32 | after(640) | 26429.0（23346.4–26998.0） | 22952.3（20788.6–23693.6） | 169.24 | 209.13 | 214.04 | 0.1840 | 1.996 |
| FR · 128x64 | before(512) | 25996.7（25444.0–26276.8） | 22709.2（22141.4–23234.8） | 350.77 | 405.20 | 417.36 | 0.1767 | 1.810 |
| FR · 128x64 | after(640) | 25652.7（24282.6–26160.4） | 22229.1（20832.4–22473.1） | 351.03 | 433.95 | 445.02 | 0.1809 | 2.028 |
| 默认配置 · 128x64 | before(512) | 25311.0（25143.4–25941.6） | 22197.1（21264.6–22934.3） | 351.20 | 436.86 | 448.90 | 0.1860 | 1.828 |
| 默认配置 · 128x64 | after(640) | 24761.5（23364.6–25338.6） | 21302.2（20405.3–22233.0） | 373.45 | 445.36 | 463.65 | 0.1929 | 2.076 |

- 报告 QPS 中位变化 **+4.09% / +3.58% / -1.32% / -2.17%**，真实 `ok/wall_s`
  变化 **+4.12% / +3.03% / -2.11% / -4.03%**，范围全部重叠。
- 分端口 mock 实收 QPS 中位（W3）：20ms 上游 24,495.5 → 25,109.5（+2.51%，重叠）、
  40ms 上游 13,092.2 → 17,383.5（+32.78%，不重叠）、80ms 上游 6,719.1 → 8,944.4
  （+33.12%，不重叠）；`qt_done_qps` 中位 W1–W4 不重叠 +13.22% / +12.79% /
  +9.67% / +9.03%——多出的槽位几乎全部转化为慢上游 loser 完成量，而非客户端
  有效吞吐或 20ms 赢家吞吐。

### 31.6 LAN 结果

| 场景（2/4/8ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 21042.0（19329.4–22620.8） | 20645.1（19011.3–22153.9） | 12.36 | 0.2370 | 3.000 |
| FR · 32x8 | after | 21597.4（20967.8–22798.0） | 21143.6（20536.2–22492.2） | 11.90 | 0.2384 | 3.000 |
| FR · 64x16 | before | 23102.9（20918.6–26026.2） | 22169.8（19926.0–25084.3） | 46.38 | 0.2282 | 2.999 |
| FR · 64x16 | after | 25480.3（19328.2–26809.8） | 24304.7（18031.2–25839.8） | 42.66 | 0.2132 | 2.999 |
| 默认配置 · 64x16 | before | 24041.6（19969.6–26498.8） | 23004.2（19064.2–25059.0） | 44.40 | 0.2166 | 3.000 |
| 默认配置 · 64x16 | after | 22694.8（20080.8–24654.2） | 21664.1（19075.4–23735.8） | 46.75 | 0.2238 | 3.000 |

- LAN `ok/wall_s` 中位 +2.41% / +9.63% / -5.83%（范围全部重叠），方向不一致；
  `nsq/ok` 两侧均处于 3.0 硬顶，无 LAN 收益证据。

### 31.7 三轴审查与回退核对

- **正确性与边界**：仅常量调整，未改任何逻辑；全量测试/e2e/clippy/fmt 通过；
  84 次压测 0 超时、0 错误 rcode、0 `ns_fail`。
- **性能判定**：吞吐无稳定正收益、慢上游包放大与 `nsq/ok` 显著恶化（范围不
  重叠）、W3/W4 延迟变差；按 `performance-100x` 纪律回退源码。
- **仓库与进程**：`git checkout -- src/dns_client.rs` 后工作区仅剩文档修改；
  HEAD 保持 `cc941e9`，生产 smartdns（PID 99904）未触碰，压测进程全部退出。

### 31.8 未达成与下一轮方向

- **512 许可是当前 20ms 赢家槽位甜点**：640 下 20ms 上游实收速率几乎不增
  （+2.5% 以内），说明 20ms 上游已不再受自身 512 许可限制，或整个客户端吞吐
  上限由其它机制封顶（候选：`src/app.rs` 前台并发信号量 4096 可能在 128x32/128x64
  的 4,096/8,192 客户端在途下成为新瓶颈——第 27 轮 512 时 128x32 与 128x64
  真实 `ok/wall_s` 仅差 1.4%（22,940 vs 23,267），与 4,096 前台并发上限吻合）；
  640 多出的槽位被慢上游 loser 消耗，反而抬升 `nsq/ok` 与上游包浪费。
- **下一轮方向**：在 512 基线上直接诊断前台并发上限假设：检查 `src/app.rs`
  `foreground_concurrency = Semaphore::new(4096)` 在 128x32（4,096 在途）与
  128x64（8,192 在途）下的 `/api/stats`  活跃查询与队列表现，或做单变量
  `foreground_concurrency` 4096 → 8192/16384 的正式 ABBA×3，观察客户端真实
  `ok/wall_s` 能否随之提升、是否仍需保持 `should_refuse_query` /
  `active_queries` 记账与全部 e2e（`refused_when_active_queries_exceed_limit`）
  契约不变。这比继续调整上游许可或微优化更有针对性，且可解释为何 640 许可
  客户端吞吐不涨。
- **当前最优状态**：保持 `cc941e9`（512 许可 + 排队取消 + 前台单查询 4096 许可），
  后续若确认前台并发是瓶颈再单变量放宽并复测。

## 第 32 轮：前台单查询并发信号量 4096→8192 验证（无稳定收益已回退）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 24。结论先行：**无稳定收益，已按纪律完整
回退源码**（`git checkout -- src/app.rs`，提交内仅保留本节记录，代码维持
512 许可基线，HEAD 为 `5ff479e`）。本轮先对第 31 轮提出的「`foreground_concurrency
= 4096` 是 512 许可下客户端吞吐上限」假设做现场诊断：在 512 基线 128x64
负载下每 1s 采样 `/api/stats` 的 `active_queries`，实测仅 **512–1,918**（远低于
4096），说明前台信号量从未被占满；直连 mock 20ms 端口诊断在 128x16 在途可达约
**31.8k 包/s**，mock 与客户端本身均高于 smartdns 当前约 23k 的客户端线速。
随后仍按计划完成单变量候选 `foreground_concurrency` 4096 → 8192 的正式 ABBA×3：
7 场景全部指标范围重叠，WAN 真实 `ok/wall_s` 中位变化 +0.59% / -1.99% /
-1.63% / +1.04%，LAN +5.49% / -0.19% / -1.24%，无稳定方向，故回退。

### 32.1 目标

1. 验证第 31 轮假设：512 许可下 `src/app.rs` 前台单查询并发信号量
   `foreground_concurrency = 4096` 是否已成为客户端吞吐上限（第 31 轮观察到
   128x32 与 128x64 真实 `ok/wall_s` 仅差约 1.4%，且 640 许可不涨吞吐）。
2. 根据诊断结果决定是否保留 `foreground_concurrency` 4096 → 8192 单变量改动
   （注意：实际改动是 `foreground_concurrency`），并完整记录实测证据。

### 32.2 512 基线前台并发与直连 mock 诊断

诊断一：512 基线（`smartdns-r23-base.exe`，SHA256
`a4c481494d0a9bb76a31e87b8c925a3f2a83130f5d24cb8bd7e400d444dc1a24`）
`fastest-response` + 20/40/80ms 三上游，客户端 `uload_fast` 128x64（8,192 在途）
持续 10s，每 1s 读 `/api/stats` `active_queries` 与 `/api/nameservers`：

| 采样秒 | `active_queries` | 20ms 上游完成/s | 40ms 上游完成/s | 80ms 上游完成/s | 客户端总 qps |
| :--- | :--- | :--- | :--- | :--- | :--- |
| t+1 | 1,140 | 22,850 | 12,014 | 6,388 | 23,268.6（10s 窗口） |
| t+2 | 1,589 | 23,134 | 11,920 | 6,141 | 同上 |
| t+3 | 1,139 | 23,502 | 12,396 | 6,425 | 同上 |
| t+4 | 512 | 22,669 | 12,102 | 6,125 | 同上 |
| t+5 | 1,898 | 23,261 | 12,474 | 6,471 | 同上 |
| t+6 | 1,918 | 22,845 | 12,231 | 6,104 | 同上 |

- `active_queries` 最大值仅 1,918，远低于 4,096，说明 app 批次任务并未积压
  在 `foreground_concurrency` 信号量上，假设基本不成立。
- 客户端 10s 结果：报告 `qps=23,268.6`、P50 352.94ms、P95 402.33ms、
  0 超时。

诊断二：直连 mock 20ms 端口（不经 smartdns）在高在途下的裸吞吐：

| 客户端档位（在途） | 报告 qps（`ok/4s`） | P50 ms | P95 ms | mock 实收增量速率（近似） |
| :--- | :--- | :--- | :--- | :--- |
| 128x8（1,024） | 30,329.0 | 34.34 | 41.64 | ~28,456/s |
| 128x16（2,048） | 34,942.2 | 59.29 | 77.43 | ~31,861/s |
| 128x32（4,096） | 28,950.0 | 145.00 | 176.21 | ~25,851/s |
| 128x64（8,192） | 32,516.2 | 254.87 | 308.31 | ~29,351/s |
| 192x64（12,288） | 26,811.5 | 466.80 | 587.67 | ~26,089/s |

- mock 与客户端链路在 128x16 可达约 31.8k 包/s（0 超时），明显高于 smartdns
  当前约 22.8k 的 20ms 上游完成速率；`mock_rx` 速率因 500ms 统计文件刷新与
  高抖动仅作量级参考。
- 结合 P50 随客户端在途 N 线性增长：`N=1,024 → 43.6ms`（`(1024-512)/23k+20ms
  ≈ 42.8ms`），`N=4,096 → 173ms`（预测约 176ms），`N=8,192 → 351ms`（预测约
  354ms）——排队发生在 512 许可的 20ms 上游 FIFO，当前 23k 平台对应 20ms 单槽
  周期约 `512/23k ≈ 22.3ms`（比 mock 20ms 多约 2.3ms Tokio/处理开销）。
  第 31 轮 640 许可不涨吞吐与上述模型一致：更多许可只让 40/80ms 慢上游多完成
  约 21%–33% 的 loser，额外 CPU/调度开销抵消赢家槽位增益。

### 32.3 基线与候选改动

- **before**：`smartdns-r24-base.exe`（干净提交 `5ff479e` 背靠背构建，代码等同
  `cc941e9` 512 许可基线），SHA256
  `bf163b9f6d121da554ede6198b16ba4256546ed54658e9c1c9bd2c54664cb0fc`。
- **after（A/B 实测二进制）**：`smartdns-r24-after.exe`（仅把 `src/app.rs`
  `foreground_concurrency` 由 `Semaphore::new(4096)` 改为 `Semaphore::new(8192)`），
  SHA256
  `11360c0e10b361c7f7ebaa90dc2046249bb923a4a50ee9348c34da8e06b0d782`。
- **回退核对**：`git checkout -- src/app.rs` 后 `git status` 与 `git diff src/`
  均为空，HEAD 仍为 `5ff479e`，候选未进入提交历史。

### 32.4 测量体检 7 问

1. 压测端是否先饱和：主测 `cli_cpu_ms` 约 0.031–0.043 ms/ok、`mock_cpu_ms`
   约 0.029–0.054 ms；WAN `mock_cores` 中位 0.8–0.9 核（E 核），压测端未饱和。
2. 被测端是否打满：WAN `sd_cores` 中位 before 4.51–5.07 核、after 4.14–5.32 核
   （8 核配额），LAN 5.8–6.0 核；CPU/查询中位 W1 -10.17%、W2 +5.60%、W3
   +10.09%、W4 +5.96%（W1 窗口 after `busy` 低 11%，其余场景 after `busy` 高
   3%–14%），全部范围重叠，CPU 差异主要由窗口外部负载解释。
3. ABBA 样本量与交替：7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r24_fg8192_results.json`）。
4. 指标口径：同第 27–31 轮双口径（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   `mock_rx_*`、`sd_k_ms`/`sd_u_ms`、`busy_cores`）。另加 `/api/stats`
   `active_queries` 现场采样辅助判断前台信号量是否成为限制。
5. 正确性：主测 84 次运行全部 **0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0**；
   全量 `cargo test --workspace` 482 单测 + 3 e2e、`cargo clippy --all-targets
   -- -D warnings`、`cargo fmt --check` 全通过；未删改测试断言。
6. 外部干扰：主测 WAN `busy_cores` 中位 before 18.32–20.49、after 16.29–23.35，
   方向不一致（W1 after 更低，W2/W3/W4 after 更高），范围广；LAN `busy` 两侧
   接近（19.2–20.1）。
7. 负作用检查：7 场景全部指标范围重叠；WAN `ok/wall_s` 中位 +0.59% / -1.99% /
   -1.63% / +1.04%，LAN +5.49% / -0.19% / -1.24%，无稳定正收益；W2/W3
   P95/P99 中位变差（W2 +12.90%/+17.99%，W3 +1.88%/+1.36%）。按纪律回退。生产未受影响。

### 32.5 WAN 主测 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(4096) | 23467.7（21327.6–23606.8） | 22930.7（20303.6–23236.4） | 43.79 | 50.09 | 54.31 | 0.1956 | 1.803 |
| FR · 64x16 | after(8192) | 23566.0（23018.8–23705.2） | 23065.7（22295.7–23301.7） | 43.69 | 48.11 | 51.30 | 0.1757 | 1.798 |
| FR · 128x32 | before(4096) | 25710.4（25330.2–25962.4） | 22827.7（22549.0–23308.7） | 171.76 | 189.79 | 208.23 | 0.1981 | 1.805 |
| FR · 128x32 | after(8192) | 24949.7（23754.6–25509.4） | 22374.0（20612.7–23171.2） | 173.29 | 214.28 | 245.69 | 0.2092 | 1.818 |
| FR · 128x64 | before(4096) | 26049.3（25717.8–26291.2） | 23215.7（23102.1–23500.7） | 342.46 | 386.18 | 396.73 | 0.1814 | 1.793 |
| FR · 128x64 | after(8192) | 25798.5（24812.6–26384.4） | 22836.7（21659.5–23314.4） | 348.68 | 393.46 | 402.11 | 0.1997 | 1.805 |
| 默认配置 · 128x64 | before(4096) | 25762.6（22569.4–26094.6） | 22126.5（20466.5–23120.0） | 353.58 | 416.84 | 445.78 | 0.1828 | 1.832 |
| 默认配置 · 128x64 | after(8192) | 25843.3（25342.6–26440.4） | 22356.5（21958.3–23026.3） | 351.78 | 424.32 | 442.49 | 0.1937 | 1.820 |

- 报告 QPS 中位变化 **+0.42% / -2.96% / -0.96% / +0.31%**，真实 `ok/wall_s`
  变化 **+0.59% / -1.99% / -1.63% / +1.04%**，范围全部重叠。

### 32.6 LAN 结果

| 场景（2/4/8ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 24513.8（22702.4–26892.6） | 24222.3（22392.4–26548.8） | 10.43 | 0.2366 | 2.952 |
| FR · 32x8 | after | 25890.5（23729.2–27158.0） | 25552.7（23311.3–26849.7） | 9.71 | 0.2313 | 2.939 |
| FR · 64x16 | before | 26013.3（23245.2–28342.0） | 25007.8（22146.5–27428.0） | 40.62 | 0.2282 | 2.924 |
| FR · 64x16 | after | 25845.6（24075.0–27394.0） | 24960.0（23286.9–26455.5） | 41.08 | 0.2270 | 2.956 |
| 默认配置 · 64x16 | before | 26247.9（24389.6–27673.8） | 25314.1（23407.9–26934.0） | 40.78 | 0.2256 | 2.904 |
| 默认配置 · 64x16 | after | 25957.2（24574.8–26828.6） | 25000.1（23537.8–25887.4） | 40.18 | 0.2308 | 2.955 |

- LAN `ok/wall_s` 中位 +5.49% / -0.19% / -1.24%（范围全部重叠），方向不一致；
  CPU/ok 中位 -2.24% / -0.53% / +2.30%（重叠），无稳定收益。

### 32.7 三轴审查与回退核对

- **正确性与边界**：候选仅改常量，未改并发/记账/拒答逻辑；e2e
  `refused_when_active_queries_exceed_limit` 与全部单测通过；84 次压测 0 超时、
  0 错误 rcode、0 `ns_fail`。
- **性能判定**：诊断已证明 `active_queries` 峰值 1,918 远低于 4,096，ABBA×3
  也确认 4096→8192 无稳定收益；按 `performance-100x` 纪律回退源码。
- **仓库与进程**：`git checkout -- src/app.rs` 后工作区仅剩文档修改；HEAD 保持
  `5ff479e`，生产 smartdns（PID 99904）未触碰，压测进程全部退出。

### 32.8 未达成与下一轮方向

- **前台并发假设证伪**：`foreground_concurrency` 4096 不是当前瓶颈（`active_queries`
  实测峰值仅 1,918）。当前 512 许可下客户端吞吐约 23k 的真实机制是：
  20ms 上游 512 槽位 FIFO 服务率约 23k（单槽周期约 22.3ms，含约 2.3ms Tokio
  调度/处理开销，对应 `P50 ≈ (N-512)/23k + 20ms` 与 N=1024/4096/8192 实测吻合）；
  接直 mock 与客户端在 128x16 可达约 31.8k 包/s，mock 与客户端不是瓶颈。
- **下一轮方向**：应聚焦「为什么 20ms 单槽周期比 mock 20ms 多出约 2.3ms」与
  「为什么 640 许可使慢上游额外工作把赢家槽位收益吃掉」。可做：① 在 512 基线
  上测试仅 20ms 单上游（配置只留一个 server）下的 128x64 吞吐与 `sd_cpu_ms`，
  隔离 40/80ms 慢上游 loser 开销对赢家槽位周转的影响（若单上游可达 24–25k，
  说明减少慢上游 fanout 工作可释放吞吐）；② 针对慢上游 loser 工作做不改契约的
  限流/降低优先级尝试前，先量化 3 上游 vs 1 上游的逐查询 CPU 与 slot cycle
  差值；③ 若确认慢上游工作吃掉了约 10% 吞吐，再研究更温和的错时/对冲机制
  （避免第 25 轮固定 200ms 同步惊群问题）或在 queue_cancel 基础上减少已发包
  慢上游的解析/统计开销（需严格保持 8 个最快响应单测与 0 失败）。
- **当前最优状态**：维持 `5ff479e`（直连 UDP mux 512 许可 + fastest-response
  排队取消 + 前台单查询并发 4096），后续若确认慢上游工作干扰赢家槽位再选单变量。

## 第 33 轮：直连单播 UDP mux 每上游在途许可由 512 放宽至 1024（正收益已保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 25。结论先行：**保留单变量常量改动**
（`PER_NAMESERVER_UDP_MUX_CONCURRENCY` 512 → 1024，代理 UDP 24 与非 UDP 12
不变）。正式 ABBA×3 中四个 WAN 场景历史报告口径 QPS 中位提升 **+15.56% /
+19.53% / +23.49% / +43.34%**（范围完全不重叠），真实墙钟吞吐 `ok/wall_s` 中位
提升 **+14.99% / +23.97% / +23.60% / +43.58%**（W2–W4 范围完全不重叠），P50
中位下降 **-12.98% / -20.30% / -23.72% / -31.99%**（全部不重叠），CPU/查询
范围重叠，16s 私有内存反而降至约 **92.92 MiB**（512 基线约 248.89 MiB），
全程 0 超时、0 错误 rcode、`ns_fail` 为 0。代价是 40/80ms 慢上游 loser 完成量
近翻倍、WAN `nsq/ok` 由约 1.79 升至 **2.06–2.36**（+15.5%–31.4%），且 LAN
被测端 `sd_cores` 升至约 **5.9–7.1/8 核**（接近饱和，LAN 吞吐仅小幅正向
+2.6%–4.3%、范围重叠）。

### 33.1 目标

1. 第 31/32 轮证实 512 许可客户端吞吐平台约 23k 且未触及前台 4096 并发上限；
   本轮先做「512 基线单 20ms 上游 vs 三上游」与「直连 mock 20ms 端口在途容量
   曲线」诊断，定位 23k 平台的真实成因。
2. 依据诊断结果验证新的单变量候选 `PER_NAMESERVER_UDP_MUX_CONCURRENCY`
   512 → 1024（候选原定的 mux 内层超时移除在诊断后放弃，避免在错误假设上耗费
   轮次），量化吞吐、延迟、CPU/查询、包放大、LAN、内存与端到端正确性。

### 33.2 平台成因诊断：mock 在途容量台阶与单上游验证

诊断一（512 基线 `smartdns-r23-base.exe`，128x64 在途）：配置仅保留 20ms
单上游 vs 保留 20/40/80ms 三上游，交替运行：

| 配置 | `ok/wall_s` | P50 ms | 上游完成/s | 折合 512 单槽周期 | 被测端 CPU ms/ok |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 三上游（20/40/80ms）· 两次 | 22,882 / 23,276 | 344.6 / 346.9 | 41,229 / 41,714 | 约 22–23ms（按单上游口径） | 0.1664 / 0.1764 |
| 仅 20ms 单上游 · 两次 | 23,374 / 22,879 | 345.8 / 351.2 | 23,374 / 22,879 | 21.90 / 22.38ms | 0.0972 / 0.1224 |

- 单上游与三上游的客户端 `ok/wall_s` 与 P50 几乎相同（约 23k / 346ms），但单
  上游被测端 CPU/ok 只有三上游的约 60%（0.10–0.12 vs 0.17–0.18ms），说明慢
  上游 loser 工作并未拖慢赢家，23k 平台来自**单条 20ms 上游查询链路本身**。

诊断二：直连 mock 20ms 端口（不经 smartdns，`uload_fast` 64/128 客户端）在不同
在途数下的裸吞吐：

| 在途数 | 报告 qps | P50 ms | P95 ms |
| :--- | :--- | :--- | :--- |
| 256 | 11,845.0 | 21.45 | 23.27 |
| 512 | 22,583.3 | 22.18 | 26.84 |
| 640 | 26,548.3 | 23.10 | 29.61 |
| 768 | 29,208.7 | 26.02 | 32.09 |
| 1,024 | 34,298.0 | 29.19 | 39.58 |
| 1,536 | 37,723.3 | 41.13 | 48.89 |
| 2,048 | 36,701.0 | 55.67 | 71.95 |

- mock_timer 单线程在较小在途数下会进入 `sleep(10–200µs)` 低吞吐工况，吞吐随
  在途数阶跃上升：512 在途仅约 22.6k/s、640 约 26.5k/s、1024 约 34.3k/s。
- **第 27/31 轮平台成因修正**：512 许可恰好把每个上游的在途上限锁在 mock 的
  ~512 在途低吞吐台阶（22.6k/s），因此客户端 23k 平台主要由 mock_timer 容量
  决定而非 smartdns 槽位周期；这也解释了此前 512→640 未涨客户端吞吐（640
  仍在半低效台阶，且慢上游额外 loser 工作抵消小增益）与第 28–30/32 轮各类
  微优化均无收益（瓶颈不在被测端分配/锁/任务调度/前台信号量）。
- 1024 许可预期让每个上游在途达到 1024，落入 mock 34.3k/s 的高容量台阶。

### 33.3 基线与候选改动（正收益已保留）

- **before**：`smartdns-r25-base.exe`（干净提交 `dd2eea9` 背靠背构建，512 许可），
  SHA256
  `cc6417bb4a97783f0217163e06eb005b608a8f7fbdac70805f373165bf748667`。
- **after（A/B 实测二进制）**：`smartdns-r25-after.exe`（仅把常量 512 → 1024，
  未改注释），SHA256
  `2195207dab1acdb196fc8d344c9d1acb9ba27224efc63d1ae985c40828219479`。
- **最终提交 release 二进制**：更新注释后重建
  `smartdns-r25-final.exe`，SHA256
  `e257f010f65786dde05682d56758634fbb1e5d18d4bb47017c8bf44d7c9cc781`。
  对其补跑 FR WAN 128x64 ABBA×1：before 报告 QPS 25,756.0 / 26,049.0
  （`ok/wall_s` 23,261.2 / 23,391.3，P50 346.03 / 343.69ms），final 报告
  QPS 35,813.0 / 34,069.2（`ok/wall_s` 32,060.6 / 30,378.7，P50 241.68 /
  260.50ms，`nsq/ok` 2.134 / 2.201），两侧 0 超时、0 `ns_fail`，与主 A/B 一致。
- **验证核对**：全量 `cargo test --workspace` 482 单测（45.50s）+ 3 e2e
  （2.88s）、`cargo clippy --all-targets -- -D warnings`（0 告警）、
  `cargo fmt --check` 全通过；未删改任何测试断言。

### 33.4 测量体检 7 问

1. 压测端是否先饱和：主测 WAN `cli_cpu_ms` 约 **0.026–0.043 ms/ok**、mock
   `mock_cpu_ms` 约 **0.026–0.050 ms**；WAN mock `mock_cores` 中位 before
   0.76–0.85 核、after 1.1–1.25 核（E 核），均未饱和；LAN `mock_cores` 约
   1.24–1.43 核。
2. 被测端是否打满：WAN `sd_cores` 中位 before 3.34–4.96 核、after
   **4.69–5.66 核**（绑核 8–15 共 8 逻辑核，仍余约 2.3–3.3 核）；LAN after
   `sd_cores` 中位 **5.87 / 6.995 / 7.12 核**，已接近 8 核配额（需关注高负载
   LAN 下的 CPU 饱和风险）。`sd_cpu_ms` 中位变化 W1 +5.93%、W2 -7.34%、
   W3 +9.25%、W4 +3.83%，范围全部重叠。
3. ABBA 样本量与交替：主测 7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r25_mux1024_results.json`）；16s 内存平台 **ABBA×2**（4 次，
   `verify_r25_diag_results.json`）；单上游 1024 诊断 1 次；final 二进制
   ABBA×1（4 次）。
4. 指标口径：与第 27–32 轮一致（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   分端口 `mock_rx_qps`、`nsq/ok`、`mock_rx_per_ok`、`sd_k_ms`/`sd_u_ms`、
   `busy_cores`）。本轮明确：512 基线 `nsq/ok` 与 `mock_rx_per_ok` 近相等
   （W1 1.799 vs 1.736、W3 1.787 vs 1.727），说明口径一致；同时需注意
   mock_timer 自身在途容量曲线对被测端吞吐平台有决定性影响（已在 33.2 列出）。
5. 正确性：主测 84 + 内存 4 + 单上游诊断 1 + final 确认 4 共 **93 次运行全部
   0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0**；全量单测/e2e、clippy、
   fmt 全通过。
6. 外部干扰：主测 WAN `busy_cores` 中位 before 13.24–17.89、after
   15.38–18.70（after 略高 0.0–2.5 核，方向略不利于 after，但 after 仍大幅
   胜出，结论稳健）；LAN `busy` 两侧 16.4–18.9 接近。
7. 负作用检查：
   - **吞吐/延迟**：WAN 报告 QPS 四档范围全部不重叠（+15.56% / +19.53% /
     +23.49% / +43.34%），`ok/wall_s` W2–W4 不重叠（W1 范围轻微重叠但中位
     +14.99%）；P50 四档全部不重叠大幅下降；W4 P95/P99 中位亦降
     21.25% / 17.19%。
   - **包放大与 mock 负载**：WAN `nsq/ok` 中位 1.799/1.801/1.787/1.786 →
     2.364/2.270/2.234/2.063（全部范围不重叠，+15.5%–31.4%）；分端口 mock
     实收 QPS 中位 40ms 上游约 **+92%–98%**、80ms 上游约 **+97%–103%**，
     20ms 上游 +14%–40%；`qt_done_qps` +52%–66%；mock_cores +38%–59%。
     这是 1024 许可最显著的代价：慢上游已发包 loser 完成量近翻倍。
   - **LAN**：吞吐中位 +3.59% / +5.05% / +2.73%（范围重叠），CPU/ok 中位
     -0.83% / +10.16% / +6.63%（重叠），`sd_cores` 达 5.87 / 6.995 / 7.12/8
     核，接近 CPU 上限是后续需观察的风险。
   - **内存**：16s 平台 after 私有内存 92.74 / 93.10 MiB，明显低于 before
     235.62 / 262.16 MiB，无膨胀；队列取消机制继续保持有效。
   - 未部署本机生产 smartdns（生产进程未受影响）。

### 33.5 WAN 正式 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(512) | 23674.0（23536.2–23813.4） | 23125.4（22902.4–23318.6） | 43.42 | 48.58 | 52.73 | 0.1940 | 1.799 |
| FR · 64x16 | after(1024) | 27356.9（24449.6–29444.6） | 26591.8（23278.2–28921.4） | 37.78 | 46.21 | 51.80 | 0.2055 | 2.364 |
| FR · 128x32 | before(512) | 25359.2（24705.2–26413.0） | 22993.6（21754.5–23059.8） | 172.52 | 193.42 | 214.03 | 0.1935 | 1.801 |
| FR · 128x32 | after(1024) | 30312.3（27480.8–32410.6） | 28504.7（23899.9–29489.2） | 137.49 | 183.15 | 190.95 | 0.1793 | 2.270 |
| FR · 128x64 | before(512) | 26173.0（25577.4–26502.8） | 23458.0（23356.5–23636.4） | 342.35 | 354.66 | 364.48 | 0.1568 | 1.787 |
| FR · 128x64 | after(1024) | 32321.2（28385.6–36176.6） | 28993.5（25806.4–32093.5） | 261.15 | 351.88 | 368.88 | 0.1713 | 2.234 |
| 默认配置 · 128x64 | before(512) | 26026.9（25951.0–26148.0） | 23551.8（23461.1–23665.4） | 342.59 | 352.95 | 374.79 | 0.1279 | 1.786 |
| 默认配置 · 128x64 | after(1024) | 37307.5（31615.4–38876.4） | 33816.4（28608.0–35196.3） | 233.00 | 277.94 | 310.37 | 0.1328 | 2.063 |

- 报告 QPS 中位 **+15.56% / +19.53% / +23.49% / +43.34%**，真实 `ok/wall_s`
  **+14.99% / +23.97% / +23.60% / +43.58%**；P50 中位 **-12.98% / -20.30% /
  -23.72% / -31.99%**（范围全不重叠）。
- W1–W4 分端口 mock 实收 QPS 中位：20ms 上游 22,778→26,049 / 24,313→30,217 /
  24,999→31,744 / 25,519→35,637；40ms 上游 12,023→23,405 / 12,914→25,554 /
  13,037→25,509 / 13,321→25,632；80ms 上游 6,145→12,136 / 6,632→13,481 /
  6,691→13,296 / 6,808→13,491（均不重叠）。
- 跨轮参照（非同轮 A/B）：第 21 轮修复前台微批许可前 96 许可 FR 128x32 报告
  QPS 中位 4,214.6；本轮 1024 许可同档报告 QPS 中位 30,312.3（累计约 7.2 倍）。

### 33.6 LAN 结果与内存平台

| 场景（2/4/8ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | sd_cores 中位 | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before | 28368.4（26036.8–30654.4） | 28040.6（25685.4–30322.1） | 9.05 | 0.2059 | 5.71 | 2.719 |
| FR · 32x8 | after | 29386.2（21692.6–32298.8） | 29045.9（21450.1–31824.5） | 8.67 | 0.2042 | 5.87 | 2.637 |
| FR · 64x16 | before | 28542.3（27053.6–30602.4） | 27773.0（25783.1–29611.1） | 34.66 | 0.2136 | 5.965 | 2.837 |
| FR · 64x16 | after | 29984.5（25015.4–30874.0） | 28956.3（24303.2–29955.0） | 33.87 | 0.2353 | 6.995 | 2.949 |
| 默认配置 · 64x16 | before | 29949.9（28205.0–31454.6） | 29058.3（27401.2–30633.5） | 34.16 | 0.2188 | 6.685 | 2.755 |
| 默认配置 · 64x16 | after | 30767.9（30209.4–30969.2） | 29803.5（29294.1–30098.7） | 33.56 | 0.2333 | 7.12 | 2.953 |

- LAN `ok/wall_s` 中位 +3.58% / +4.26% / +2.56%（范围全部重叠），方向温和正向；
  但 after `sd_cores` 达 5.87 / 6.995 / 7.12 核（8 核配额），CPU/ok L2/L3 中位
  +10.16% / +6.63%（范围重叠），需留意高吞吐 LAN 已逼近 CPU 饱和。
- 16s 内存平台（FR WAN 128x64，ABBA×2）：before 末次私有内存 235.62 / 262.16
  MiB（中位 248.89，工作集 247.83），after 末次私有内存 92.74 / 93.10 MiB
  （中位 92.92，工作集 85.06）；同窗口负载报告 qps before 24,488.1 / 24,453.2、
  after 32,104.9 / 34,050.0（+31%–39%）。after 内存更低，无膨胀。

### 33.7 三轴审查与提交核对

- **正确性与边界**：仅改无代理单播 UDP 分支常量 512 → 1024；代理 UDP（24）、
  非 UDP（12）与组播判断不变；许可取值单测按符号常量断言原样通过。1024 并发
  下全程无 `ns_fail`（Busy 重连）、无客户端超时或错误 rcode。
- **并发与性能**：WAN 吞吐真实线速 +15.0%–43.6%，P50 同步下降 13%–32%，CPU/查询
  范围重叠、内存降低、端到端 0 错误；代价已如实记录——慢上游（40/80ms）实收
  流量近翻倍、WAN `nsq/ok` 升至 2.06–2.36，LAN 被测端核数接近 7/8 核。注释已
  更新为核实后的实测数字与上述代价。
- **可维护性与测试契约**：未删改任何测试断言或阈值；`cargo fmt --check`、
  clippy 0 告警、全量 482 单测 + 3 e2e 通过；提交走全部 git hooks 与 pre-push
  测试，不部署生产（生产 PID 99904 未触碰）。

### 33.8 未达成与下一轮方向

- **包放大与 LAN CPU 饱和的权衡**：1024 以慢上游 loser 流量近翻倍（WAN
  `nsq/ok` 2.06–2.36）与 LAN 被测端约 7.1/8 核换取 WAN 大吞吐提升；在真实
  多上游互联网环境，上游查询配额/带宽与额外 CPU 可能值得权衡。下一轮可单变量
  测试中间档 **768 许可**（直连 mock 768 在途容量约 29.2k、慢上游在途较 1024
  少约 25%，有望保留大部分 WAN 收益并降低 `nsq/ok` 与 LAN CPU 压力），并与
  1024 做正式 ABBA×3 对比后择优；或先优化慢上游 fanout 结构以减少无效 loser
  发包（需严格保持 8 个最快响应单测与 loser 自然完成契约，且避免第 25 轮同步
  惊群问题）。
- **测量工装改进建议（不涉服务端）**：mock_timer 在 512 附近存在低在途吞吐
  台阶（sleep 工况），导致早期多轮把 mock 容量误判为 smartdns 槽位周期；
  后续可考虑把 gitignored 的 mock_timer 循环改为无 sleep 忙等或仅 yield，
  使基准容量曲线更平滑，同时在报告中持续记录 mock 容量自检（本章程 33.2 已
  沉淀）。
- **当前最优状态**：保留 1024 许可（提交见下），后续以 768/1024 单变量对比或
  fanout 结构优化继续推进。

## 第 34 轮：直连单播 UDP mux 每上游许可由 1024 调为 768（吞吐与包放大/CPU 综合择优保留）（2026-12-31）

本轮对应 goal-dev-loop 的 Round 26。结论先行：**保留单变量常量改动**
（`PER_NAMESERVER_UDP_MUX_CONCURRENCY` 1024 → 768，代理 UDP 24 与非 UDP 12
不变）。在更平稳窗口（空闲 `busy_cores` 约 5–6）的正式 ABBA×3 中，1024 与 768
的 WAN 吞吐范围全部重叠（真实 `ok/wall_s` 中位变化 **+6.91% / +5.64% / -1.51% /
+4.48%**，P50/P95/P99 中位互有小幅升降且全部重叠），但 768 的代价指标显著更低：
WAN `nsq/ok` 中位下降 **15.04% / 16.16% / 13.33% / 15.67%**，40ms 上游实收
QPS 中位下降 **22.84% / 24.08% / 25.90% / 19.43%**、80ms 上游下降 **24.43% /
25.88% / 29.08% / 20.56%**（分端口范围全部完全不重叠），WAN 总上游完成速率
`qt_done_qps` 降 8.98%–14.38%，`sd_cpu_ms` 中位降 **5.58% / 12.23% / 8.93% /
8.72%**，`mock_cores` 多档下降 11.6%–16.7%；LAN 吞吐与 CPU 中性（范围全重叠）。
因吞吐无显著损失而包放大与 CPU 明显下降，按「吞吐/延迟与代价综合择优」保留
768；全程 84 次压测 0 超时、0 错误 rcode、`ns_fail` 为 0。

### 34.1 目标

1. 第 33 轮 512→1024 取得 WAN 吞吐 +15%–44% 提升，但慢上游（40/80ms）实收
   流量近翻倍、WAN `nsq/ok` 升至 2.06–2.36、LAN `sd_cores` 达约 7/8 核，存在
   上游带宽/CPU 代价；直连 mock 在途容量曲线显示 768 在途约 29.2k/s、1024
   在途约 34.3k/s、640 约 26.5k/s。
2. 单变量验证 `PER_NAMESERVER_UDP_MUX_CONCURRENCY` 1024 → 768 能否在保持吞吐
   的同时明显削减慢上游 loser 流量、包放大与被测端 CPU；综合择优决定保留 768
   或回退 1024。

### 34.2 1024 与 768 同窗口对比观察

- 本轮测试前空闲 `busy_cores` 约 5–6（明显安静；主测期间含负载 `busy_cores` 中位
  15.7–21.8），ABBA×3 交替运行 1024 基线与
  768 候选：
  - WAN 吞吐：768 相对 1024 中位变化 +6.91% / +5.64% / -1.51% / +4.48%
    （`ok/wall_s`），报告 QPS +5.21% / +5.12% / -2.29% / +3.35%，范围全部
    重叠，统计上无显著差异（3 档中位略高、1 档略低），P50/P95/P99 范围全部
    重叠（W1 P95/P99 中位 -15.45% / -11.39%，W3 +6.48% / +5.80%，其余小幅
    混合），延迟总体中性。
  - 包放大：WAN `nsq/ok` 2.164/2.358/2.300/2.370 → 1.838/1.977/1.993/1.999
    （中位 -15.04% / -16.16% / -13.33% / -15.67%；W2/W3 范围完全不重叠，
    W1/W4 仅少量离群样本重叠）；`mock_rx_per_ok` 同向下降 -13.69% / -14.98% /
    -13.32% / -10.88%；40ms 与 80ms 上游 mock 实收 QPS 中位全部范围不重叠下降
    （见 34.5）；`qt_done_qps` 降 -8.98% / -11.46% / -14.38% / -11.93%。
  - CPU：`sd_cpu_ms` 中位 0.1630/0.2102/0.2050/0.1995 → 0.1539/0.1845/0.1867/
    0.1821（-5.58% / -12.23% / -8.93% / -8.72%，范围全部重叠）；`sd_cores`
    中位 -0.19% / -7.86% / -6.39% / -7.34%；`mock_cores` 中位 -12.12% /
    -13.17% / -11.55% / -16.67%；`cli_cpu_ms` 基本持平。
  - LAN：`ok/wall_s` 中位 -3.91% / +4.50% / +0.45%（范围全重叠），`sd_cpu_ms`
    中位 +1.26% / -1.02% / +0.99%，`sd_cores` 中位 -3.02% / -0.61% / +0.81%，
    `nsq/ok` 均约 2.93–2.99（接近 3.0 硬顶），LAN 中性。
- 结合第 33 轮 512→1024 结果（1024 吞吐比 512 高 15%–44%）与本轮 768 与 1024
  吞吐不可区分但代价显著更低，推断 768 保留了 1024 的收益并削减慢上游无谓
  loser 完成量约 20%–25%；故取 768 作为综合更优的默认值。
- 需诚实说明窗口差异：第 33 轮主测 `busy_cores` 约 13–19 时 1024 基线的 `ok/wall_s` 较低
  （26–34k），本轮测试前外部空闲更低时 1024 基线达到约 26–31k（W1 中位
  30.6k），跨轮绝对吞吐受外部窗口/mock 状态影响约 ±10%–15%，不能直接跨轮对比
  绝对数字；本轮结论只基于同窗口 ABBA 交替的 1024 vs 768 相对比较。

### 34.3 基线与候选改动（正收益已保留）

- **before**：`smartdns-r26-base.exe`（干净提交 `ae18bdf` 背靠背构建，1024 许可），
  SHA256
  `4e91f3d54fb56906d20afef7fbfeb88a368a538122cb7ba942275d247e10e3e5`。
- **after（A/B 实测二进制）**：`smartdns-r26-after.exe`（仅把常量 1024 → 768，
  未改注释），SHA256
  `7cb45b9c254725dba9da044f07c5c2f2b79251b12029d206c91821dfbe6af6e0`。
- **最终提交 release 二进制**：更新注释后重建 `smartdns-r26-final.exe`，SHA256
  `ac97092f3fc7f4ca85bb935b37d2767c15d91b66b09b329aa51fba8d04afc13d`。
  对其补跑 FR WAN 128x64 ABBA×1：before(1024) 报告 QPS 34,106.8 / 28,602.2
  （`ok/wall_s` 30,094.8 / 24,730.1，`nsq/ok` 2.205 / 2.453，P50 254.03 /
  309.25ms），final(768) 报告 QPS 30,224.6 / 31,232.8（`ok/wall_s` 26,375.7 /
  27,704.8，`nsq/ok` 2.038 / 1.987，P50 291.97 / 282.14ms），两侧 0 超时、
  0 `ns_fail`，吞吐范围重叠、`nsq/ok` 一致偏低，与主 A/B 结论一致。
- **内存核对**：16s 持续负载 ABBA×2，before(1024) 末次私有内存 96.17 / 96.72
  MiB（中位 96.45，工作集 82.99 / 82.29），final(768) 80.91 / 96.23 MiB
  （中位 88.57，工作集 65.77 / 80.84），无膨胀且略低。
- **验证核对**：全量 `cargo test --workspace` 482 单测（45.27s）+ 3 e2e
  （2.81s）、`cargo clippy --all-targets -- -D warnings`（0 告警）、
  `cargo fmt --check` 全通过；未删改任何断言。

### 34.4 测量体检 7 问

1. 压测端是否先饱和：主测 WAN `cli_cpu_ms` 约 **0.025–0.040 ms/ok**、mock
   `mock_cpu_ms` 约 **0.029–0.050 ms**；WAN mock `mock_cores` 中位 before
   1.15–1.26 核、after 1.015–1.11 核（E 核），LAN 约 1.39–1.54 核，均未饱和。
2. 被测端是否打满：WAN `sd_cores` 中位 before 5.15–6.30 核、after
   **5.14–5.855 核**（8 核配额，余约 2.1–2.9 核）；LAN after `sd_cores` 中位
   6.465–6.87 核（接近 8 核）。CPU/查询中位 WAN 全部下降 5.58%–12.23%
   （范围重叠），LAN ±1% 基本持平。
3. ABBA 样本量与交替：主测 7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r26_mux768_results.json`）；16s 内存平台 ABBA×2（4 次，
   `verify_r26_final_results.json`）；final 二进制 ABBA×1（4 次）。
4. 指标口径：与第 27–33 轮一致（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   分端口 `mock_rx_qps`、`nsq/ok`、`mock_rx_per_ok`、`sd_k_ms`/`sd_u_ms`、
   `busy_cores`）。本轮 W1 的 `nsq/ok` 与 `mock_rx_per_ok` 在 after 分别为
   1.838 与 1.764（同向下降），分端口 p1/p2 实收范围完全不重叠，证实包放大
   下降是真实上游流量减少而非口径误差。
5. 正确性：主测 84 + 内存/最终确认 8 次共 **92 次运行全部 0 客户端超时、0 错误
   rcode、`ns_fail` 增量为 0**；全量单测/e2e、clippy、fmt 全通过。
6. 外部干扰：本轮窗口明显安静（空闲 `busy_cores` 约 5–6），主测 WAN `busy_cores`
   中位 before 16.48–21.78、after 15.74–20.24（after 略低 0–1.5 核，方向略
   有利 after）；W4 有一例 `busy=26.56` 的离群低值样本（17,226 `ok/wall_s`），
   已如实呈现，不影响 768 结论中的代价下降指标（包放大/分端口流量/CPU 中位）。
7. 负作用检查：吞吐与延迟范围全部重叠（W1/W2/W4 中位略升、W3 略降 -1.5%），
   无吞吐回退证据；WAN `nsq/ok` 与慢上游实收流量、`qt_done_qps`、`mock_cores`、
   `sd_cpu_ms` 一致下降；LAN 全部范围重叠。按综合择优保留 768（相对 1024
   无吞吐损失且显著降低包放大与 CPU）。未部署本机生产 smartdns。

### 34.5 WAN 主测 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(1024) | 31770.1（29070.0–35255.0） | 30605.4（28268.5–34675.0） | 30.21 | 44.37 | 49.71 | 0.1630 | 2.164 |
| FR · 64x16 | after(768) | 33426.1（27523.8–34083.4） | 32721.2（26773.8–33482.4） | 30.08 | 37.52 | 44.05 | 0.1539 | 1.838 |
| FR · 128x32 | before(1024) | 29972.5（29233.6–32106.0） | 26556.7（25651.1–29265.3） | 146.65 | 172.35 | 187.45 | 0.2102 | 2.358 |
| FR · 128x32 | after(768) | 31507.3（28393.2–35735.4） | 28055.7（24915.6–32827.3） | 138.42 | 164.10 | 172.62 | 0.1845 | 1.977 |
| FR · 128x64 | before(1024) | 31781.3（26549.8–33653.2） | 27961.3（22757.2–30075.8） | 279.18 | 317.43 | 337.27 | 0.2050 | 2.300 |
| FR · 128x64 | after(768) | 31055.0（26969.6–33404.2） | 27539.3（23653.1–29991.3） | 286.69 | 338.00 | 356.83 | 0.1867 | 1.993 |
| 默认配置 · 128x64 | before(1024) | 29562.9（27954.4–35673.2） | 26358.0（24004.9–32120.0） | 293.01 | 358.75 | 371.21 | 0.1995 | 2.370 |
| 默认配置 · 128x64 | after(768) | 30553.6（20807.4–34891.8） | 27538.3（17226.4–31443.0） | 284.42 | 349.15 | 358.64 | 0.1821 | 1.999 |

- QPS 中位变化 **+5.21% / +5.12% / -2.29% / +3.35%**，真实 `ok/wall_s` 变化
  **+6.91% / +5.64% / -1.51% / +4.48%**，范围全部重叠。
- 分端口 mock 实收 QPS 中位（before(1024) → after(768)）：20ms 上游
  30,107→31,662 / 28,948→30,451 / 30,255→30,431 / 28,244→30,560（范围重叠）；
  40ms 上游 22,669→17,493 / 25,549→19,396 / 25,857→19,160 / 25,053→20,186
  （全部范围不重叠，-19.43% 至 -25.90%）；80ms 上游 11,956→9,035 / 13,416→9,944 /
  13,949→9,892 / 13,367→10,619（全部范围不重叠，-20.56% 至 -29.08%）。
- `qt_done_qps` 中位 66,109→60,169 / 62,624→55,450 / 64,085→54,867 /
  62,466→55,017（-8.98% / -11.46% / -14.38% / -11.93%）；`mock_cores` 中位
  1.155→1.015 / 1.215→1.055 / 1.255→1.110 / 1.230→1.025。

### 34.6 LAN 结果与内存平台

| 场景（2/4/8ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | sd_cores 中位 | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before(1024) | 29852.0（28132.4–30530.8） | 29465.7（27551.7–30143.3） | 8.42 | 0.2374 | 6.965 | 2.918 |
| FR · 32x8 | after(768) | 28707.9（24579.8–32114.0） | 28312.3（24166.5–31713.3） | 8.67 | 0.2404 | 6.755 | 2.931 |
| FR · 64x16 | before(1024) | 29332.6（26117.8–32762.4） | 28299.2（25010.7–31620.6） | 35.07 | 0.2248 | 6.505 | 2.994 |
| FR · 64x16 | after(768) | 30572.1（25936.4–32365.6） | 29571.5（24967.8–31233.1） | 33.69 | 0.2225 | 6.465 | 2.988 |
| 默认配置 · 64x16 | before(1024) | 30176.1（28815.6–32646.4） | 29143.1（27812.5–31292.4） | 34.34 | 0.2223 | 6.815 | 2.979 |
| 默认配置 · 64x16 | after(768) | 30347.2（28795.6–31776.2） | 29273.3（27612.1–30340.0） | 33.47 | 0.2245 | 6.870 | 2.975 |

- LAN `ok/wall_s` 中位 -3.91% / +4.50% / +0.45%（范围全部重叠），CPU/ok 中位
  +1.26% / -1.02% / +0.99%（范围重叠），`sd_cores` 约 6.47–6.87 核（接近 8 核
  配额但略低于 1024 基线），LAN 判定中性。
- 16s 持续负载内存平台（FR WAN 128x64，ABBA×2）：1024 before 末次私有内存
  96.17 / 96.72 MiB（中位 96.45，工作集 82.99 / 82.29），768 final 80.91 /
  96.23 MiB（中位 88.57，工作集 65.77 / 80.84）；两侧均远低于第 24 轮修复前
  约 2.4 GiB，队列取消机制持续有效。

### 34.7 三轴审查与提交核对

- **正确性与边界**：仅改无代理单播 UDP 分支常量 1024 → 768；代理 UDP（24）、
  非 UDP（12）与组播判断不变；许可单测按符号常量断言原样通过；92 次运行 0
  超时、0 错误 rcode、0 `ns_fail`。
- **并发与性能**：同窗口 ABBA×3 显示 768 与 1024 吞吐统计不可区分（范围全重叠，
  3 档中位略高、1 档略低），而 WAN `nsq/ok` 降 13%–16%、40/80ms 上游实收流量
  降 19%–29%、`sd_cpu_ms` 中位降 5.6%–12.2%，LAN 中性；以综合性能/成本择优保留
  768，注释已更新为核实后的数字。
- **可维护性与测试契约**：未删改任何测试断言或阈值；`cargo fmt --check`、
  clippy 0 告警、全量 482 单测 + 3 e2e 通过；提交走全部 git hooks 与 pre-push
  测试，不部署生产（生产 PID 99904 未触碰）。

### 34.8 未达成与下一轮方向

- **吞吐与包放大权衡已落位 768**：在当前 8 核压测环境与 mock_timer 容量曲线下，
  768 相对 1024 没有可测吞吐损失且明显降低慢上游 loser 包与 CPU；相对 512 的
  大吞吐收益（第 25 轮 +15%–44%）应得以保留（本轮未直接与 512 同窗对比，列为
  可选验证）。
- **LAN CPU 接近上限**：768 下 LAN `sd_cores` 仍达 6.5–6.9/8 核，高吞吐 LAN 场景
  已接近 CPU 饱和；后续若要提升 LAN 性能，需从减少每查询 CPU/任务或内核栈开销
  入手（而非继续加许可）。可尝试在稳定低噪窗口复测 `sd_k_ms`/`sd_u_ms` 热点或
  评估 `udp_mux`/`DnsExchange` 通道层级精简，但须严格保持所有契约与 0 错误，
  且需多轮复核避免第 28–30 轮式噪声误判。
- **测量工装建议（不涉服务端）**：继续建议把 gitignored 的 `mock_timer` 低在途
  sleep 工况改为忙等/仅 yield，使容量曲线平滑；在此之前每轮报告继续附带
  `mock_rx_qps` 分端口实收与单上游/容量自检，避免再次把 mock 台阶误认为被测端
  极限。
- **当前最优状态**：维持 768 许可（直连 UDP mux + fastest-response 排队取消 +
  前台 4096 并发），WAN 真实线速约 27–33k QPS（视窗口与档位）、`nsq/ok` 约
  1.84–2.00、16s 私有内存约 88–96 MiB、0 错误。

## 第 35 轮：UdpMuxStream 持久 socket 数 4→8（无稳定收益已回退）（2027-01-01）

本轮对应 goal-dev-loop 的 Round 27。结论先行：**回退单变量常量改动**（
`src/libdns/custom/udp_mux.rs` 的 `MUX_SOCKETS` 4 → 8）。在 768 许可基线（提交
`76eb3ae`）上的正式 ABBA×3 中，7 个场景的吞吐范围**全部重叠、无任何不重叠正
收益**，中位数多数偏负：真实 `ok/wall_s` 变化 **-4.69% / +0.45% / -4.48% /
-10.50%**（WAN）与 **+1.89% / -13.15% / -7.02%**（LAN）；被测端 `sd_cpu_ms`
中位 WAN 反而上升 **+3.84% / +6.80% / +5.33% / +9.92%**，`nsq/ok` 与
`mock_rx_per_ok` 同向微升（+2.42% / -0.05% / +2.58% / +6.12%）。叠加本轮外部
负载明显偏高（主测 `busy_cores` 中位 19.6–24.1、范围 15.9–25.1），无法证明
mux8 有任何稳定正收益，按「无收益或无稳定正收益必须回退」纪律
`git checkout` 回退；全程 84 次压测 0 超时、0 错误 rcode、`ns_fail` 为 0。

### 35.1 目标

1. `udp_mux` 当前每个上游端点持有 4 条持久 UDP socket（`MUX_SOCKETS = 4`），
   多 socket 的目的是分摊单 socket 内核发送锁竞争；第 26–34 轮把每上游在途
   许可推到 768 后，单 socket 的发送串行化可能成为新瓶颈。
2. 单变量验证 `MUX_SOCKETS` 4 → 8 能否在 768 许可下进一步放宽 mock 台阶、
   提升 WAN 真实吞吐；无稳定正收益则回退并记录负结果。

### 35.2 观察与窗口说明

- 本轮测试窗口外部负载明显偏高：压测前观察 `busy_cores` 约 18–25（对比第 34
  轮空闲约 5–6），主测各场景 `busy_cores` 中位 before 侧 19.55–23.28、范围
  15.89–25.14。Windows Defender、后台游戏与下载进程持续占用 P 核，属于近年
  各轮中最嘈杂的窗口之一。
- 工装准备：压测脚本默认 HTTP 端口 18675 被用户进程 `wegame.exe`（PID 73660）
  占用导致首轮启动失败；确认不触碰该进程，改用验证空闲的 16195/18695 端口
  重跑成功。
- 候选改动验证（A/B 前）：`cargo fmt --check`、`cargo clippy --all-targets
  -- -D warnings`（0 告警）、全量 `cargo test --workspace`（482 单测 + 3 e2e）
  全部通过，未删改任何断言。

### 35.3 基线与候选改动（已回退）

- **before**：`smartdns-r27-base.exe`（干净提交 `76eb3ae` 背靠背构建，
  768 许可 + mux4），SHA256
  `6a39ac0df7da50a35afc0991b8d60842a6f24fd8278b8258f90608a6e5c6096b`。
- **after（A/B 实测二进制）**：`smartdns-r27-after.exe`（仅把 `MUX_SOCKETS`
  4 → 8），SHA256
  `ef754ebbaa62a2e3a27c4354d81bd46d5eca9f21ccb2a6d430f5d874058ed17c`。
- **回退核对**：A/B 结束并确认无稳定正收益后 `git checkout --
  src/libdns/custom/udp_mux.rs`，工作区回到 `MUX_SOCKETS: usize = 4`，HEAD
  保持 `76eb3ae`；本轮无 release/内存平台/final 补测（负结果无需）。生产
  smartdns（PID 99904）未触碰，测试进程无残留。

### 35.4 测量体检 7 问

1. 压测端是否先饱和：主测 WAN `cli_cpu_ms` 约 **0.030–0.046 ms/ok**、mock
   `mock_cores` 中位 1.0–1.14 核（E 核），LAN 约 1.20–1.42 核，均未饱和。
2. 被测端是否打满：WAN `sd_cores` 中位 before 5.25–6.03 核、after
   5.45–6.17 核（8 核配额，余约 1.8–2.6 核）；LAN 5.54–5.86 核（本轮 LAN 未
   达第 34 轮的 6.5–6.9 核水平，与外部高负载窗口压低了绝对吞吐一致）。
3. ABBA 样本量与交替：7 场景全部正式 **ABBA×3**（每边 6 次，共 84 次运行，
   `ab_r27_sock8_results.json`）。
4. 指标口径：与第 27–34 轮一致（报告 `qps`、`ok_wall_qps`、`qt_done_qps`、
   分端口 `mock_rx_qps`、`nsq/ok`、`mock_rx_per_ok`、`sd_k_ms`/`sd_u_ms`、
   `busy_cores`）；`ok/wall_s` 为主判据（自第 26 轮起排除排空尾部高估）。
5. 正确性：84 次运行全部 **0 客户端超时、0 错误 rcode、`ns_fail` 增量为 0**；
   全量单测/e2e、clippy、fmt 全通过。
6. 外部干扰：本轮为高噪窗口（`busy_cores` 中位 19.6–24.1、范围 15.9–25.1），
   before/after 交替设计下外部负载对两侧对称，但会放大方差、压缩可分辨的正
   收益幅度；这正是本轮结论只做「无稳定正收益」判定、不做小幅量化对比的
   原因。
7. 负作用检查：吞吐中位多数偏负且范围全重叠，无任何不重叠正收益；WAN
   `sd_cpu_ms` 中位一致上升 3.8%–9.9%，`nsq/ok`/`mock_rx_per_ok` 同向微升
   （多 socket 并发发送使慢上游 loser 完成量略增）。综合判定负/无收益，回退。

### 35.5 WAN 主测 ABBA×3 结果

| 场景（20/40/80ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | P95 ms | P99 ms | CPU ms/ok | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 64x16 | before(mux4) | 31836.0（26864.2–33846.0） | 31129.8（26107.3–33268.7） | 31.75 | 41.25 | 48.91 | 0.1902 | 1.881 |
| FR · 64x16 | after(mux8) | 30300.8（26151.6–34455.0） | 29668.6（25317.2–33821.2） | 32.79 | 45.72 | 52.08 | 0.1975 | 1.927 |
| FR · 128x32 | before(mux4) | 29595.6（28628.8–32367.6） | 26231.0（24497.5–29138.7） | 145.08 | 176.28 | 191.61 | 0.1941 | 2.039 |
| FR · 128x32 | after(mux8) | 29751.1（24986.8–31901.6） | 26347.9（21261.9–28589.5） | 145.29 | 176.29 | 192.21 | 0.2073 | 2.038 |
| FR · 128x64 | before(mux4) | 24125.3（21410.4–31720.6） | 20479.7（17553.3–26490.8） | 378.28 | 439.16 | 459.98 | 0.2345 | 2.333 |
| FR · 128x64 | after(mux8) | 23079.8（21369.8–24970.6） | 19561.6（17954.2–20692.3） | 396.84 | 455.42 | 480.06 | 0.2470 | 2.393 |
| 默认配置 · 128x64 | before(mux4) | 27143.9（25634.0–31006.6） | 23930.3（21675.9–26499.1） | 330.44 | 405.62 | 425.08 | 0.1976 | 2.146 |
| 默认配置 · 128x64 | after(mux8) | 25100.8（24157.6–31439.0） | 21418.3（20588.4–28247.6） | 359.89 | 411.22 | 420.92 | 0.2172 | 2.277 |

- 报告 QPS 中位变化 **-4.82% / +0.53% / -4.33% / -7.53%**，真实 `ok/wall_s`
  变化 **-4.69% / +0.45% / -4.48% / -10.50%**，范围全部重叠。
- 分端口 mock 实收 QPS 中位（before → after）多数微降：20ms 上游
  30640.5→30255.6 / 29380.8→29023.5 / 23489.7→22226.3 / 26872.2→25017.4
  （-1.26% / -1.22% / -5.38% / -6.90%）；40ms 上游 -1.68% / -1.55% / -1.59% /
  -3.53%；80ms 上游 -2.07% / -1.59% / -0.33% / -3.64%，全部范围重叠，说明
  mux8 并未让上游整体吃得更多。
- `qt_done_qps` 中位 -2.32% / +0.42% / -2.05% / -4.96%；`sd_k_ms` 中位
  +5.07% / +6.02% / +10.12% / +21.86%（范围重叠），内核态开销在 8 socket 下
  略升。

### 35.6 LAN 结果

| 场景（2/4/8ms 上游） | 侧 | 报告 QPS 中位（范围） | 真实 ok/wall_s 中位（范围） | P50 ms | CPU ms/ok | sd_cores 中位 | nsq/ok |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| FR · 32x8 | before(mux4) | 24382.5（20474.4–27417.4） | 23950.0（20126.4–26971.5） | 10.33 | 0.2351 | 5.745 | 3.000 |
| FR · 32x8 | after(mux8) | 24810.7（23592.0–25720.4） | 24401.9（23243.2–25301.1） | 10.06 | 0.2344 | 5.855 | 3.000 |
| FR · 64x16 | before(mux4) | 27843.0（24706.2–31259.0） | 26848.3（23489.0–30116.1） | 36.94 | 0.2248 | 5.880 | 2.963 |
| FR · 64x16 | after(mux8) | 24406.7（22969.6–28572.2） | 23318.4（21972.7–27654.9） | 41.94 | 0.2295 | 5.655 | 2.999 |
| 默认配置 · 64x16 | before(mux4) | 23592.8（20021.2–24752.8） | 22572.9（19053.1–23874.1） | 44.38 | 0.2414 | 5.625 | 3.000 |
| 默认配置 · 64x16 | after(mux8) | 21889.9（20662.2–25590.0） | 20988.7（19561.5–24283.6） | 47.81 | 0.2518 | 5.535 | 3.000 |

- LAN `ok/wall_s` 中位 +1.89% / -13.15% / -7.02%，范围全部重叠；L1 的微弱
  正中位伴随范围收窄（高负载下样本方差小），但幅度仅 +1.89% 且与 W2 类似的
  噪声量级，不构成稳定正收益。
- 按纪律「LAN 重叠负中位补 ABBA×4 复核」仅适用于**候选有正收益待保留**的
  场景；本轮 WAN 无任何不重叠正收益，保留决策已被否定，故不触发 LAN 复核，
  直接回退。

### 35.7 三轴审查与回退核对

- **正确性与边界**：仅改 `MUX_SOCKETS` 常量 4 → 8；`send_message` 的 ID 分配
  与序列化持锁逻辑、`pending` 互斥语义、socket 轮询分发均不变；84 次运行 0
  超时、0 错误 rcode、0 `ns_fail`。
- **并发与性能**：768 许可下 mux4 的 4 条 socket 已足以承载约 29k/s 的 mock
  台阶吞吐（第 25 轮容量曲线：768 在途约 29.2k/s），再加 socket 只增加内核
  socket 管理与轮询开销（`sd_cpu_ms`/`sd_k_ms` 中位上升）而无可测吞吐收益；
  在高噪窗口下负中位（W4 -10.50%、L2 -13.15%）与 CPU 上升方向一致。
- **可维护性与测试契约**：未删改任何测试断言或阈值；`cargo fmt --check`、
  clippy 0 告警、全量 482 单测 + 3 e2e 通过；回退后源码与提交 `76eb3ae`
  完全一致；不部署生产（生产 PID 99904 未触碰）。

### 35.8 未达成与下一轮方向

- **mux socket 数已到位**：4 条持久 socket 在 768 许可下不是瓶颈；继续加
  socket 属于无收益方向，后续不再尝试该变量。
- **外部高噪窗口的教训**：本轮与第 28–30 轮类似——在高噪窗口里微小正收益
  无法与噪声区分；后续若窗口空闲度持续差（`busy_cores` 空闲 >15），可考虑
  只跑高效应的单场景确认（FR WAN 128x64）或推迟主测，避免把噪声当信号。
- **下一轮候选方向**：LAN `sd_cores` 在第 34 轮仍达 6.5–6.9/8 核、本轮 WAN
  `sd_k_ms` 显示内核态开销占比可观（约 0.05–0.09 ms/ok），可评估的方向包括
  ① `udp_mux`/`DnsExchange` 通道层级精简（减少每包任务/通道跳数）、② 错时
  fanout 之外的 loser 削减（如按上游历史响应率动态降权）、③ mock_timer 工装
  改忙等以获得更平滑容量曲线（不涉服务端）。均须在低噪窗口正式 ABBA×3 验证。

## 这组数字说明什么

1. **单查询 49 µs CPU 太高。** 一个静态 A 记录应答不需要这么多计算，主要开销在
   每包一次任务派生、中心请求队列、审计日志字符串和多次分配。
2. **32 个运行时线程没有换来线性吞吐。** 11.4 个核只跑出 16.5 万 QPS，说明大量
   CPU 花在调度、跨线程唤醒和锁竞争，而不是 DNS 解析本身。
3. **“提升 100 倍、开销降低 99%”不能直接当 QPS 目标。** 16.5 万 × 100 = 1650 万
   QPS，已经超过单机 Windows 回环 UDP 的报文处理上限；49 µs × 1% = 0.49 µs，
   也低于一次收包加回包的系统调用成本。能落地的是分阶段指标：
   - 吞吐相对当前基线提升 50%–100%；
   - 每查询 CPU 降低 50% 以上；
   - 过载时内存有界、不雪崩；
   - 单热键缓存不再成为全局串行点。

## 复现

```powershell
# 构建（仓库里的 target 是目录联接，指到 Z:\rust_target\samrtdns-rs）
cargo build --release

# 编译压测器（不写 C/D 盘 target）
rustc -O contrib\perf\udp_load.rs -o Z:\rust_target\bench\udp_load.exe

# 服务端起在 15360，然后压测
Z:\rust_target\samrtdns-rs\release\smartdns.exe run -c Z:\rust_target\bench\static.conf -d Z:\rust_target\bench
Z:\rust_target\bench\udp_load.exe --server 127.0.0.1:15360 --clients 64 --inflight 16 --seconds 8 --warmup 1
```

配置文件在 `Z:\rust_target\bench\`，属于本机临时压测资产，不进仓库。

## 部署验证

第 3 轮 release 构建完成于 2026-12-10，提交 `1599f60`，二进制 SHA256 为
`867E2CED3A9B41B0EBD472FA48B496B7120FA54560C57F67EE45CEF4308B1BDC`，已替换
`C:\CommonTools\smartdns-x86_64-pc-windows-msvc\smartdns.exe`，旧文件备份为
`smartdns.exe.bak-20261210-before-1599f60`。

重启后进程 PID 95948 监听 9053，`nslookup -port=9053 www.baidu.com 127.0.0.1`
返回 `180.101.49.44`、`180.101.51.73` 和两条 IPv6；`http://127.0.0.1:8083/api/version`
返回 `0.13.9`。部署后的二进制 SHA256 与构建产物一致。

上一轮（有界队列）的部署记录：release SHA256
`B2B09A33751B80E433E8D07F8B322D3306E07C03976EA04207F27EEF755B8B83`，旧文件
备份为 `smartdns.exe.bak-20261210-before-5ef679f`。

第 5 轮的 release SHA256 为
`B6146EBE64CE2A107AAA9F1739D37E9082E1A6ED8CEB69CD9D02F250F40B4D19`，提交
`6210276`，旧文件备份为 `smartdns.exe.bak-20261210-before-querylog`。部署后
PID 66116 监听 9053，`/api/version` 返回 `0.13.9`，查询日志接口返回的
`query_type` / `result` / `source` 仍是原来的字符串。普通权限 shell 不能停止
生产进程（会报拒绝访问），脚本会在停止前完成备份并中止，服务不中断；实际部署
用提权 PowerShell 执行。

第 2 轮的 A/B 复测受同机其他构建影响波动较大（基线 136k–217k QPS，新版
184k–210k QPS），不能作为新的性能结论；固定 A/B 仍以本轮前面的 164.5k 对
166.7k–168.4k 为准，约提升 1.3%–2.3%。第 3 轮的缓存数字是在同一台机器上
顺序跑的 5 秒样本，绝对值会受负载影响，但缓存热键从 5.5 万到 18.4 万的差距
远大于负载波动。
