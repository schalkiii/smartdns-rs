# SmartDNS-rs

![Test](https://github.com/schalkiii/smartdns-rs/actions/workflows/test.yml/badge.svg?branch=main)
[![Release][badge]][releases]

[badge]: https://img.shields.io/github/v/release/schalkiii/smartdns-rs
[releases]: https://github.com/schalkiii/smartdns-rs/releases
![OS](https://img.shields.io/badge/os-Windows%20%7C%20MacOS%20%7C%20Linux-blue)

[Docs](https://pymumu.github.io/smartdns/en/) •

English |
[中文](https://github.com/schalkiii/smartdns-rs/blob/main/README_zh-CN.md)

SmartDNS-rs 🐋 is a local DNS server imspired by
[C SmartDNS](https://github.com/pymumu/smartdns) to accepts DNS query requests
from local clients, obtains DNS query results from multiple upstream DNS
servers, and returns the fastest access results to clients. Avoiding DNS
pollution and improving network access speed, supports high-performance ad
filtering.

---

## Why SmartDNS-rs?

This project is a **Rust reimplementation** of
[SmartDNS](https://github.com/pymumu/smartdns) with several architectural and
performance improvements:

- **Platform support**: C SmartDNS runs on Linux (Docker/WSL for other
  systems); SmartDNS-rs runs natively on Windows, macOS, Linux and Android.
- **HTTP service**: C SmartDNS needs a separate process; SmartDNS-rs includes
  an asynchronous HTTP server.
- **Concurrency model**: C SmartDNS is thread-based; SmartDNS-rs uses Tokio.
- **Memory safety**: C SmartDNS relies on manual memory management;
  SmartDNS-rs provides compile-time safety guarantees.
- **Configuration**: C SmartDNS is file-based; SmartDNS-rs also supports REST
  API hot-reload.
- **Web UI**: not included in C SmartDNS; built into SmartDNS-rs.
- **Background tasks**: basic in C SmartDNS; queue-based with rate limiting in
  SmartDNS-rs.
- **Cache prefetch**: fixed interval in C SmartDNS; configurable batches with
  exponential backoff in SmartDNS-rs.
- **Statistics**: limited in C SmartDNS; separate foreground/background metrics
  in SmartDNS-rs.

## Enhancements over the upstream project

This repository is a production-hardened fork of
[mokeyish/smartdns-rs](https://github.com/mokeyish/smartdns-rs) . Beyond the
upstream codebase it adds a fully featured Web UI, a series of performance
optimizations and robustness fixes — most of them driven by **real long-running
deployment issues** (weeks of continuous operation in a home LAN with mixed
UDP/DoT/DoH upstreams). Highlights:

### Web UI (major expansion)

- **Settings page** (new): every single-value conf option (77 keys in 11 groups)
  editable in the browser, each with a hover tooltip explaining the option, its
  values and caveats; dirty tracking, batch save with automatic hot-reload, and
  restore-to-default. Structural options are embedded where they belong —
  upstream/bind/proxy line editors on the Upstream page, and
  address/forward/static-record/IP-filter sub-tabs on the Rules page — backed by
  the new `/api/config/options` and `/api/config/lines` endpoints (line-level
  edits that preserve comments, validated by the real config parser before
  writing).
- **Query Log page** (new): the most recent 1000 queries from an in-memory ring
  buffer, with domain / client / record-type filters, auto-refresh toggle and
  manual refresh — backed by the new `/api/query-log` endpoint.
- **Upstream server statistics** (new): per-server IP, port, protocol
  (UDP/TCP/DoT/DoH/DoQ/DoH3), security (encrypted/plaintext), runtime status
  (healthy/error), query/success/failure totals, average response time and
  success rate, plus aggregate totals — via `/api/nameservers` and
  `/api/stats/top-domains|clients|query-types` .
- **Overview page** (new): top domains & active clients ranking.
- **Accurate cache hit rate**: replaced the ambiguous "sum of per-entry hit
  counts" (which required cloning the entire cache on every `/stats` poll) with
  an O(1) per-query hit counter.
- The `web-ui` feature is **enabled by default** — every build ships with the
  dashboard.

### Performance

- **Busy fast-fail**: upstream `Busy` errors are no longer retried (which
  occupied semaphore slots and triggered forced reconnections), cutting the
  "busy → reconnect → slower → busier" death spiral that used to push p95
  upstream latency to ~440ms after weeks of uptime.
- **Zombie request elimination**: `NameServerGroup` uses detached tasks instead
  of `FuturesUnordered` with early cancel, so race-losing queries finish
  naturally and release their `DnsMultiplexer` slots instead of accumulating as
  "zombies" that exhaust the 32-slot buffer.
- **Per-NameServer concurrency limiting**: a dedicated semaphore per upstream
  server, plus an application-level deadline/timeout wrapper covering the whole
  upstream lookup (including TCP/TLS/QUIC handshake).
- **Prefetch pipeline fixes**: heap-based ready queue (no full scans), prefetch
  timer leak fix that degraded long-running performance, cache-shard locking,
  and negative caching (NXDOMAIN/NODATA, including dual-stack AAAA misses)
  restored — measurably improving cache hit rate in home networks.
- **Middleware hot path**: reduced redundant allocations in the DNS middleware
  chain.
- **UDP receive path**: multiple receive loops with direct replies on the same
  socket, instead of one shared `UdpStream` channel — 272k–309k QPS vs the C
  original's 139k–141k on the same machine (dnsperf, static-rule scenario).
  See `docs/PARITY-AND-PERF-2026-12-02.md` for the full comparison.

### Robustness

- **Circuit breaker per upstream**: consecutive-failure tracking with cooldown
  skipping; `SERVFAIL` / `REFUSED` responses now also trip the breaker.
- **Panic elimination sweep**: ~20 `panic!` / `todo!()` / `expect()` hot paths
  hardened — empty upstream groups, UDP upstreams misconfigured with an HTTP
  proxy, partial listener bind failures, poisoned mutexes, non-UTF-8 CLI args,
  unknown config directives, audit write-thread failures, prefetch `clear()`
  missing the ready heap, and more.
- **No blocking on the response path**: audit writes go through a bounded
  channel and never block DNS responses; DoT handshakes are time-bounded
  (slowloris protection); background (prefetch) queries are no longer silently
  dropped, fixing `active_queries` counter leaks.

### Operations & CI

- Docker images published to `ghcr.io` on every release; reproducible release
  pipeline ( `workflow_dispatch` → GitHub Release with per-platform assets +
  sha256sums, 13 targets).
- Long-running operational tuning captured in the docs: recommended config for
  `speed-check-mode none` , cache sizing, and upstream health triage (see
  Troubleshooting below).

---

## Features

- **Multiple upstream DNS servers**

Supports configuring multiple upstream DNS servers and query at the same
time.the query will not be affected, Even if there is a DNS server exception.

- **Return the fastest IP address**

Supports finding the fastest access IP address from the IP address list of the
domain name and returning it to the client to avoid DNS pollution and improve
network access speed.

- **Support for multiple query protocols**

Supports UDP, TCP, DoT, DoQ, DoH, DoH3 queries and service, and non-53 port
queries, effectively avoiding DNS pollution and protect privacy, and support
query DNS over socks5, http proxy.

- **Domain IP address specification**

Supports configuring IP address of specific domain to achieve the effect of
advertising filtering, and avoid malicious websites.

- **DNS domain forwarding**

Supports DNS forwarding, ipset and nftables. Support setting the domain result
to ipset and nftset set when speed check fails.

- **Windows / MacOS / Linux multi-platform support**

  Supports installing as a service and running it at startup.

- **Support IPV4, IPV6 dual stack**

Supports IPV4, IPV6 network, support query A, AAAA record, dual-stack IP
selection, and filter IPV6 AAAA record.

- **DNS64**

  Supports DNS64 translation.

- **High performance, low resource consumption**

Tokio-based multi-threaded asynchronous I/O model; caches query results;
supports most-used domain name expired prefetching, query **'0'** milliseconds,
without eliminating the impact of DoH and DoT encryption.

- **Advanced Statistics & Monitoring**

Separately tracks foreground and background query metrics including query counts
and average response times. The Web UI displays four real-time metrics — overall
average query time, cache-hit query time, upstream query time, and background
prefetch time — making it easy to pinpoint performance bottlenecks.

- **Cache Prefetch Optimization**

Intelligent cache prefetching with exponential backoff for failed requests to
prevent resource exhaustion. The batch limit ( `PREFETCH_MAX_BATCH` , default 5
domains) and the minimum interval ( `PREFETCH_MIN_INTERVAL` , default 500 ms)
are **environment variables**, not config-file options — the scanner also caps
each pass at 16 candidates.

- **Background Task Queue**

Bounded channel-based rate limiting for background tasks ensures smooth traffic
control and prevents worker thread saturation.

- **Web UI Dashboard**

Built-in web dashboard with a single-page tabbed interface for real-time
monitoring and management. Supports system overview (with top domains/clients
ranking), upstream server inspection (per-server
IP/port/protocol/security/status/query counts/success rate/average time), query
log browsing with filters, cache management with search/flush, rule management
with address/forward/static-record/IP-filter CRUD, and a full settings page
covering every conf option with hover tooltips and hot-reload on save.

- **Configuration parity with the C version**

Every C SmartDNS directive that maps onto this architecture is implemented and
tested (audited in v0.13.5): `txt-record` , multi-value `srv-record` ,
`cache-mem-size` , `max-query-limit` , `socket-buff-size` , `force-no-CNAME` ,
`local-domain` , `local-ptr-enable` , `odhcpd-lease-file` , `data-dir` ,
`log-color` , `log-syslog` , `audit-SOA` / `audit-console` / `audit-syslog` ,
`ipset*` , `nftset-*` , `ip-rules` , `acl-enable` , `group-match` ,
`server-http3` , the `bind-cert-*` self-signed family, and
`debug-save-fail-packet*` . The full audit, per-batch notes and recommended
values live in [docs/port-gap-analysis.md](docs/port-gap-analysis.md) .

Note: The C version of smartdns is very functional, but because it only supports
**Linux**, while **MacOS and Windows** can only be supported through Docker or
WSL. Therefore, I want to develop a rust version of SmartDNS that supports
compiling to Windows, MacOS, Linux and Android Termux environment to run, and is
compatible with its configuration.

---

**It is still under development, please do not use it in production environment,
welcome to try and provide feedback.**

Please refer to
[docs/port-gap-analysis.md](docs/port-gap-analysis.md) for directive coverage,
and [TODO.md](https://github.com/schalkiii/smartdns-rs/blob/main/TODO.md) for
open gaps.

## Installing

_Nightly builds are available from the
[nightly workflow](https://github.com/schalkiii/smartdns-rs/actions/workflows/nightly.yml).
macOS artifacts come from the separate
[nightly macOS workflow](https://github.com/schalkiii/smartdns-rs/actions/workflows/nightly-macos.yml);
its runner pool is isolated so an unavailable macOS runner cannot fail the
main nightly._

Release assets cover the targets below. Every package is published together with
its own
`<file>-sha256sum.txt` , and each release also carries an aggregate
`SHA256SUMS-<version>.txt` :

```shell
sha256sum -c SHA256SUMS-<version>.txt
```

Every package also contains a ready-to-use `smartdns.conf` plus `example.conf` ,
the fully
commented reference for all options.

- Windows x64: `x86_64-pc-windows-msvc` (`.msi`, `.zip`)
- Windows x86 (32-bit): `i686-pc-windows-msvc` (`.msi`, `.zip`)
- Windows ARM64: `aarch64-pc-windows-msvc` (`.msi`, `.zip`)
- macOS Intel: `x86_64-apple-darwin` (`.zip`)
- macOS Apple Silicon: `aarch64-apple-darwin` (`.zip`)
- Linux (glibc): `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`
  (`.tar.gz`)
- Linux (musl, static — OpenWrt/routers):
  `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`,
  `i686-unknown-linux-musl`, `arm-unknown-linux-musleabi`,
  `arm-unknown-linux-musleabihf`, `armv7-unknown-linux-musleabihf` (`.tar.gz`)
- Android: `aarch64-linux-android`, `armv7-linux-androideabi` (`.tar.gz`)

- MacOS

If you have installed [brew](https://brew.sh/) , you can directly use the
following command to install.

  ```shell
  brew update
  brew install smartdns
  ```

  Note: Listening on port 53 requires root permission, so `sudo` is required.

The command `sudo smartdns service start` for `brew` installed `smartdns` is the
same as `sudo brew services start smartdns` .

If you don't have `brew` installed, just download the compiled program
compression package and install it as below.

- Windows / Linux

Download the package from the
[GitHub Releases page](https://github.com/schalkiii/smartdns-rs/releases) and
decompress it.
The package ships a ready-to-use `smartdns.conf` — common upstream servers are
already configured, so it works without editing — together with `example.conf` ,
the fully commented reference for every option.

  1. Get help

     ```shell
     ./smartdns --help
     ```

  2. Run as foreground, easy to check the running status

     ```shell
     ./smartdns run -c ./smartdns.conf -v
     ```

     - `-v` is enabled to print debug logs.

  3. Run as background service, run automatically at startup

     Get help of service management commands.

     ```shell
     ./smartdns service --help
     ```

_Note: Installed as a system service, administrator / root permissions are
required._

_Service management is compatible with all systems, call
[sc](<<https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-server-2012-r2-and-2012/cc754599(v=ws.11)>
>) on Windows; call `launchctl` or `brew` on MacOS; call `Systemd`, `OpenRC`
or sysvinit on Linux._

## Configuration

The following is the simplest example configuration

```conf
# Listen on local port 53
bind 127.0.0.1:53

# Configure bootstrap-dns, if not configured, call the system_conf,
# it is recommended to configure, so that it will be encrypted.
server https://1.1.1.1/dns-query  -bootstrap-dns -exclude-default-group
server https://8.8.8.8/dns-query  -bootstrap-dns -exclude-default-group

# Configure default upstream server
server https://cloudflare-dns.com/dns-query
server https://dns.quad9.net/dns-query
server https://dns.google/dns-query

# Configure the Office(Home) upstream server
server 192.168.1.1 -exclude-default-group -group office

# Domain names ending with ofc are forwarded to the office group for resolution
nameserver /ofc/office

# Set static IP for domain name
address /test.example.com/1.2.3.5

# Block Domains (Ad Blocking)
address /ads.example.com/#

# Rust-only features below are not yet supported by C SmartDNS.
# Configure DoH3
server-h3 1.1.1.1

# Configure DoQ
server-quic unfiltered.adguard-dns.com
```

`#` now returns NXDOMAIN (the SOA is no longer placed in the answer section and
encoded as 0.0.0.0/::); `-` means ignore the rule and continue upstream.
`address /domain/0.0.0.0` is also treated as a block and returns NXDOMAIN.

To subscribe to an adblock list:

```ini
domain-set -type adblock -name ads -url https://example.org/easylist.txt -interval 3600
address /domain-set:ads/#
```

HTTP subscriptions only read the local cache during startup, so they never block
startup. The cache lives under `<data-dir>/domain-sets/` (or
`<conf-dir>/data/domain-sets/` when `data-dir` is unset), not relative to the
process working directory. After the listeners are up, each subscription
refreshes on its own `-interval` (default 86400 seconds, minimum 300) and
hot-reloads; a failed refresh keeps the previous cache and retries within five
minutes.

For more advanced configurations, see the
[C SmartDNS configuration guide](https://github.com/pymumu/smartdns/blob/doc/en/docs/configuration.md).
Directive coverage is tracked in
[docs/port-gap-analysis.md](docs/port-gap-analysis.md); open gaps are in
[TODO.md](https://github.com/schalkiii/smartdns-rs/blob/main/TODO.md).

## Built-in diagnostics via `dig`

SmartDNS-rs supports built-in `CHAOS TXT` queries for server/client diagnostics.

```shell
# most common: full identity info (server + client, multi TXT records)
dig @127.0.0.1 CH TXT whoami +short

# server identity info only (multi TXT records)
dig @127.0.0.1 CH TXT smartdns +short

# server name
dig @127.0.0.1 CH TXT server-name +short

# server version
dig @127.0.0.1 CH TXT version +short

# client source IP seen by smartdns-rs
dig @127.0.0.1 CH TXT client_ip +short
dig @127.0.0.1 CH TXT client-ip +short

# client MAC from ARP table (LAN, ARP available)
dig @127.0.0.1 CH TXT client_mac +short
dig @127.0.0.1 CH TXT client-mac +short

# JSON output with suffix style
dig @127.0.0.1 CH TXT whoami.json +short
dig @127.0.0.1 CH TXT smartdns.json +short

# Compatibility examples
dig @127.0.0.1 CH TXT hostname.bind +short
dig @127.0.0.1 CH TXT version.bind +short
dig @127.0.0.1 CH TXT id.server +short
```

## Web UI Dashboard

SmartDNS-rs includes an embedded web dashboard accessible over HTTP. It provides
real-time monitoring of DNS query statistics, cache inspection, upstream server
status, rule management, and a settings page for every conf option (with hover
tooltips and hot-reload on save) — all in a single-page tabbed interface.

### Screenshots

System overview — uptime, cache hit rate, and the four timing metrics (combined,
cache hit, upstream, background prefetch):

![System overview](docs/images/webui-overview.png)

Upstream servers — protocol, status, query counts, success rate and average
latency per server:

![Upstream servers](docs/images/webui-upstreams.png)

Cache management — cache capacity, entry search and flush:

![Cache management](docs/images/webui-cache.png)

### Enabling the Dashboard

1. **Enable the `web-ui` feature at build time** (already enabled by default):

   ```shell
   cargo build --release --features web-ui
   ```

   Pre-built releases and default builds include this feature.

2. **Configure the HTTP listener** in your `smartdns.conf`:

The shipped default already enables it on loopback only (
`bind-http 127.0.0.1:8080` ).
Use the form below to listen on every interface — the dashboard has no
authentication, so
   only do this on a network you control.

   The same listener also exposes mutating endpoints: `POST /api/caches/flush`,
`POST /api/config/reload` , and `POST` / `PUT` / `DELETE /api/addresses` . If
you need it beyond
   loopback, put it behind a reverse proxy that adds authentication.

   ```conf
   bind-http :8080
   ```

1. **Start SmartDNS-rs** and open `http://localhost:8080/dashboard` in your
   browser.

### Dashboard Sections

- **系统概览 (Overview)**: uptime, cache hit rate, average query time,
  total/active queries, cache entry count, query trend, top cache entries,
  top domains and active clients.
- **上游服务器 (Upstream)**: upstream DNS IP, port, protocol, security,
  runtime status, query/success/failure counts, average response time,
  success rate, aggregate totals and listener ports.
- **缓存管理 (Cache)**: cache limit, current entry count, searchable entries
  with hit counts and last access time, and one-click cache flush.
- **规则管理 (Rules)**: address rules (domain → IP) and forward rules, with
  dialog-based creation and deletion.
- **查询日志 (Query Log)**: the latest 1000 in-memory queries, cleared on
  restart, with domain/client/record-type filters, auto-refresh and manual
  refresh.

### Key Metrics

- **Cache hit rate**: calculated as `query_hits / total_queries` using a
  per-query counter in the DNS middleware, providing accurate real-time hit rate
  tracking.
- **Query trend**: area chart for cumulative total queries, cumulative cache
  hits, per-interval query volume, overall average latency, and upstream average
  latency. Both visible Y axes use integer ticks; interval query volume has its
  own scale. The overview page samples every 10 seconds while open and keeps up
  to 120 points (about 20 minutes).
- **Query statistics**: total queries, active queries, average query time, and
  cache entry count.

## Building

Assuming you have installed [Rust](https://www.rust-lang.org/learn/get-started)
, then you can open the terminal and execute these commands:

```shell
git clone https://github.com/schalkiii/smartdns-rs.git
cd smartdns-rs

# install https://github.com/casey/just
cargo install just

# build (web-ui dashboard included by default)
just build --release

# build (without web-ui, minimal binary)
just build --release --no-default-features

# print help
./target/release/smartdns --help

# run
sudo ./target/release/smartdns run -c ./etc/smartdns/smartdns.conf
```

For cross-compilation, it is recommended to use
[cross](https://github.com/cross-rs/cross) (requires Docker).

## Troubleshooting

### Long-running network anomalies (resource too busy)

**Symptom**: After running for a long time, DNS queries become slow or fail, and
logs show frequent `resource too busy` errors.

**Root cause**: When `NameServerGroup` queries multiple upstream servers in
parallel, the first successful response cancels the remaining queries. These
cancelled queries leave "zombie" request entries in the `DnsMultiplexer` until
the upstream server responds or times out. Slow upstream servers (5s timeout)
allow zombies to accumulate and exhaust the 32-slot buffer, causing new queries
to fail with `Busy` errors.

**Fix (already applied)**: NameServerGroup now uses detached tasks instead of
`FuturesUnordered` with early return. Queries that lose the race complete
naturally in the background, releasing their slots without creating zombies.

**Recommended config tuning**:

- Remove unreliable upstream servers (expired certs, frequent timeouts) from
  your config — they are the primary source of both zombie accumulation and real
  query failures.
- Use `speed-check-mode none` if you don't need ping-based IP selection, to
  reduce per-query overhead.
- Keep `cache-size` large (e.g., 65536) to maximize cache hit rate and reduce
  upstream load.

### Upstream DNS server health

If you see `Failed to connect to any nameserver` errors in logs, check the
health of your configured upstream servers:

- **Certificate expired**: Remove or update the server URL.
- **TLS handshake timeout**: The server may be unreachable or overloaded.
  Consider removing it.
- **Request timeout**: Network path issues. Try a different server or protocol
  (e.g., switch from DoH to plain UDP).

Use `log-level debug` to see detailed retry and error information.

### Instant SERVFAIL with `no connections available`

**Symptom**: some uncached names fail after tens of microseconds (e.g.
`elapsed: 79.8µs` ) with `proto error: no connections available` , so the client
gets SERVFAIL while other names resolve normally. The window right after a
restart is worse because the cache is cold.

**What it is not**: it is not an empty server group — that path logs
`no available nameserver found for <name>` at ERROR level, which is absent when
this happens. It is also not a version regression: the same random name failed
with `rcode=2` on both v0.13.2 and v0.13.5 running side by side on this machine,
and over 16 uncached real domains v0.13.5 resolved 13 while v0.13.2 resolved 10.

**Root cause — fixed in v0.13.8**: the upstream circuit breaker was counting
_legitimate negative answers_ as failures. hickory returns NXDOMAIN and NODATA
as `ProtoErrorKind::NoRecordsFound` , which is a typed `Err` , so every "this
name does not exist" answer incremented the failure streak. Three in a row put a
perfectly healthy server into a 30-second cooldown. Because
`response-mode fastest-response` fans the same name out to every server in the
group, one burst of non-existent names (AAAA queries for IPv4-only hosts, dead
tracker domains) parks all of them at once, and the whole chain then fails in
microseconds instead of resolving.

**The fix**: `dns_client::is_negative_answer` treats `NoRecordsFound` carrying
`NXDomain` or `NoError` as a normal answer — it clears the streak and counts as
a success, while `ServFail` , `Refused` and timeouts still trip the breaker.
Additionally, if every server in a group is cooling down, the group now clears
the counters and lets one real probe through (half-open), so a network that has
already recovered is not locked out for the rest of the cooldown window.

**Measured**: on a debug instance with three upstreams, a run of 24 unique
non-existent names reached an upstream only 6 times before the fix, all 6 were
recorded as failures, 42 lookups were skipped as `in cooldown, skipping` , and
the second batch of 12 failed instantly with SERVFAIL. The same load after the
fix issued 72 upstream queries with 0 failures and 0 cooldown skips.

## Acknowledgments

This software wouldn't have been possible without:

- [Hickory DNS](https://github.com/hickory-dns/hickory-dns)
- [SmartDNS](https://github.com/pymumu/smartdns)

## License

This software contains codes from
[https://github.com/hickory-dns/hickory-dns](https://github.com/hickory-dns/hickory-dns)
, which is licensed under either of

- Apache License, Version 2.0, (LICENSE-APACHE or
  [http://www.apache.org/licenses/LICENSE-2.0](http://www.apache.org/licenses/LICENSE-2.0)
  )
- MIT license (LICENSE-MIT or
  [http://opensource.org/licenses/MIT](http://opensource.org/licenses/MIT) )

And other codes is licensed under

- GPL-3.0 license (LICENSE-GPL-3.0 or
  [https://opensource.org/licenses/GPL-3.0](https://opensource.org/licenses/GPL-3.0)
  )

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the GPL-3.0 license, shall be
licensed as above, without any additional terms or conditions.
