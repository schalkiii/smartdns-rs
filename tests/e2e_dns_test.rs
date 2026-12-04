//! 真实二进制 + 假 UDP 上游的端到端回归。
//!
//! 覆盖三件在单元测试里看不到的事：
//! - `app::serve` 启动后真的能收发 DNS；
//! - 第二次相同查询命中缓存，不再向上游发；
//! - `address` 规则在 nameserver 之前生效，且超并发上限时回 REFUSED。
//!
//! 测试用子进程跑 `smartdns run`，不引入 `app.rs` 的测试专用分支。

use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use hickory_proto::{
    op::{Message, MessageType, OpCode, Query, ResponseCode},
    rr::{Name, RData, Record, RecordType},
};

const SERVER_START_TIMEOUT: Duration = Duration::from_secs(10);
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);

static NEXT_ID: AtomicU16 = AtomicU16::new(1);

struct FakeUpstream {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    slow_seen: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    counts: Arc<Mutex<HashMap<String, usize>>>,
}

impl FakeUpstream {
    fn start() -> io::Result<Self> {
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        socket.set_read_timeout(Some(Duration::from_millis(200)))?;
        let addr = socket.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let slow_seen = Arc::new(AtomicBool::new(false));
        let counts = Arc::new(Mutex::new(HashMap::new()));

        let handle = {
            let stop = stop.clone();
            let slow_seen = slow_seen.clone();
            let counts = counts.clone();
            thread::spawn(move || run_fake_upstream(socket, stop, slow_seen, counts))
        };

        Ok(Self {
            addr,
            stop,
            slow_seen,
            handle: Some(handle),
            counts,
        })
    }

    fn wait_for_slow(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.slow_seen.load(Ordering::Relaxed) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn count(&self, name: &str) -> usize {
        self.counts
            .lock()
            .expect("fake upstream counts poisoned")
            .get(name)
            .copied()
            .unwrap_or(0)
    }
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_fake_upstream(
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
    slow_seen: Arc<AtomicBool>,
    counts: Arc<Mutex<HashMap<String, usize>>>,
) {
    let mut buf = [0u8; 4096];
    while !stop.load(Ordering::Relaxed) {
        let Ok((len, src)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let Ok(request) = Message::from_vec(&buf[..len]) else {
            continue;
        };
        let Some(query) = request.queries().first() else {
            continue;
        };
        let qname = query.name().to_utf8();
        *counts
            .lock()
            .expect("fake upstream counts poisoned")
            .entry(qname.clone())
            .or_default() += 1;

        // slow 查询拖住第一条请求，让第二条请求撞上 max-query-limit。
        if qname.starts_with("slow.") {
            slow_seen.store(true, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(800));
        }

        let mut response = Message::new(request.id(), MessageType::Response, request.op_code());
        response.set_recursion_desired(request.recursion_desired());
        response.set_recursion_available(true);

        for query in request.queries() {
            response.add_query(query.clone());
            if query.query_type() == RecordType::A {
                let ip = if qname.starts_with("slow.") {
                    Ipv4Addr::new(192, 0, 2, 20)
                } else {
                    Ipv4Addr::new(192, 0, 2, 10)
                };
                response.add_answer(Record::from_rdata(
                    query.name().clone(),
                    60,
                    RData::A(ip.into()),
                ));
            }
        }

        if let Ok(bytes) = response.to_vec() {
            let _ = socket.send_to(&bytes, src);
        }
    }
}

struct ServerProcess {
    child: Child,
    dir: PathBuf,
}

impl ServerProcess {
    fn start(extra_conf: &str) -> io::Result<(Self, FakeUpstream, u16)> {
        let (server, fake, port, _) = Self::start_inner(extra_conf, false)?;
        Ok((server, fake, port))
    }

    fn start_with_http(extra_conf: &str) -> io::Result<(Self, FakeUpstream, u16, u16)> {
        let (server, fake, port, http_port) = Self::start_inner(extra_conf, true)?;
        Ok((server, fake, port, http_port.expect("http port enabled")))
    }

    fn start_inner(
        extra_conf: &str,
        with_http: bool,
    ) -> io::Result<(Self, FakeUpstream, u16, Option<u16>)> {
        let fake = FakeUpstream::start()?;
        let port = free_udp_port()?;
        let http_port = if with_http {
            Some(free_tcp_port()?)
        } else {
            None
        };
        let dir = temp_dir();
        fs::create_dir_all(&dir)?;

        let http_conf = http_port
            .map(|p| format!("bind-http 127.0.0.1:{p}\n"))
            .unwrap_or_default();
        let conf = format!(
            "bind 127.0.0.1:{port}\n\
             {http_conf}\
             server 127.0.0.1:{}\n\
             cache-size 4096\n\
             response-mode fastest-response\n\
             log-level error\n\
             {extra_conf}\n",
            fake.addr.port()
        );
        fs::write(dir.join("smartdns.conf"), conf)?;

        let child = Command::new(env!("CARGO_BIN_EXE_smartdns"))
            .arg("run")
            .arg("--conf")
            .arg(dir.join("smartdns.conf"))
            .current_dir(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;

        let mut server = Self { child, dir };
        server.wait_until_ready(port)?;
        Ok((server, fake, port, http_port))
    }

    fn wait_until_ready(&mut self, port: u16) -> io::Result<()> {
        let deadline = Instant::now() + SERVER_START_TIMEOUT;
        let mut attempt = 0u16;
        while Instant::now() < deadline {
            attempt = attempt.wrapping_add(1);
            let probe = format!("probe-{attempt}.example.");
            if query(port, &probe, Duration::from_millis(200)).is_ok() {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                let mut stderr = String::new();
                if let Some(mut pipe) = self.child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                return Err(io::Error::other(format!(
                    "smartdns exited during startup with {status}: {stderr}"
                )));
            }
            thread::sleep(Duration::from_millis(100));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "smartdns did not answer within 10s",
        ))
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!("smartdns-e2e-{}-{nanos}", std::process::id()))
}

fn free_udp_port() -> io::Result<u16> {
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    Ok(socket.local_addr()?.port())
}

fn free_tcp_port() -> io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn http_get(port: u16, path: &str) -> io::Result<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(QUERY_TIMEOUT))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )?;

    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP body"))?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status"))?;
    Ok((status, body.to_string()))
}

fn wait_for_http(port: u16) -> io::Result<()> {
    let deadline = Instant::now() + SERVER_START_TIMEOUT;
    while Instant::now() < deadline {
        if http_get(port, "/api/version").is_ok_and(|(status, _)| status == 200) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "smartdns HTTP API did not answer within 10s",
    ))
}

fn make_query(name: &str) -> Message {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut query = Message::new(id, MessageType::Query, OpCode::Query);
    query.set_recursion_desired(true);
    query.add_query(Query::query(
        Name::from_utf8(name).expect("valid query name"),
        RecordType::A,
    ));
    query
}

fn query(port: u16, name: &str, timeout: Duration) -> io::Result<Message> {
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    socket.set_read_timeout(Some(timeout))?;
    let query = make_query(name);
    socket.send_to(
        &query.to_vec().map_err(io::Error::other)?,
        ("127.0.0.1", port),
    )?;

    let mut buf = [0u8; 4096];
    let (len, _) = socket.recv_from(&mut buf)?;
    Message::from_vec(&buf[..len]).map_err(io::Error::other)
}

fn first_a(message: &Message) -> Option<Ipv4Addr> {
    message
        .answers()
        .iter()
        .find_map(|record| match record.data() {
            RData::A(ip) => Some(ip.0),
            _ => None,
        })
}

#[test]
fn cache_hit_and_local_block_skip_upstream() -> io::Result<()> {
    let (server, fake, port) = ServerProcess::start("address /blocked.example/0.0.0.0\n")?;

    let first = query(port, "cache.example.", QUERY_TIMEOUT)?;
    assert_eq!(first.response_code(), ResponseCode::NoError);
    assert_eq!(first_a(&first), Some(Ipv4Addr::new(192, 0, 2, 10)));
    assert_eq!(fake.count("cache.example."), 1);

    let second = query(port, "cache.example.", QUERY_TIMEOUT)?;
    assert_eq!(second.response_code(), ResponseCode::NoError);
    assert_eq!(first_a(&second), Some(Ipv4Addr::new(192, 0, 2, 10)));
    assert_eq!(
        fake.count("cache.example."),
        1,
        "第二次相同查询应命中缓存，不再访问上游"
    );

    let blocked = query(port, "blocked.example.", QUERY_TIMEOUT)?;
    assert_eq!(blocked.response_code(), ResponseCode::NXDomain);
    assert!(blocked.answers().is_empty());
    assert_eq!(
        fake.count("blocked.example."),
        0,
        "address 规则应在 nameserver 之前生效"
    );

    drop(server);
    Ok(())
}

#[test]
fn refused_when_active_queries_exceed_limit() -> io::Result<()> {
    let (server, fake, port) = ServerProcess::start("max-query-limit 1\n")?;
    // 启动探针的 active_queries 在回包后才归还；等它落下去再制造并发。
    thread::sleep(Duration::from_millis(500));

    let slow = thread::spawn(move || query(port, "slow.example.", QUERY_TIMEOUT));
    assert!(
        fake.wait_for_slow(Duration::from_secs(5)),
        "slow 查询没有到达假上游"
    );

    let refused = query(port, "second.example.", QUERY_TIMEOUT)?;
    assert_eq!(refused.response_code(), ResponseCode::Refused);

    let slow = slow.join().expect("slow query thread panicked")?;
    assert_eq!(slow.response_code(), ResponseCode::NoError);
    assert_eq!(first_a(&slow), Some(Ipv4Addr::new(192, 0, 2, 20)));
    assert_eq!(fake.count("slow.example."), 1);
    assert_eq!(fake.count("second.example."), 0);

    drop(server);
    Ok(())
}

/// HTTP API 的真实装配回归：路由、状态注入和查询日志/统计联动。
///
/// 单元测试能覆盖 handler 的纯逻辑，但 `routes()` 的 merge、`bind-http`
/// 监听器启动和 `ServeState` 注入只有跑真实进程才会暴露。
#[test]
fn http_api_exposes_live_state() -> io::Result<()> {
    let (server, _fake, dns_port, http_port) =
        ServerProcess::start_with_http("address /blocked.example/#\n")?;
    wait_for_http(http_port)?;

    let answer = query(dns_port, "cache.example.", QUERY_TIMEOUT)?;
    assert_eq!(answer.response_code(), ResponseCode::NoError);
    assert_eq!(first_a(&answer), Some(Ipv4Addr::new(192, 0, 2, 10)));

    for path in [
        "/api/system/status",
        "/api/stats",
        "/api/stats/top-domains",
        "/api/stats/clients",
        "/api/stats/query-types",
        "/api/nameservers",
        "/api/caches",
        "/api/caches/config",
        "/api/addresses",
        "/api/forwards",
        "/api/domain-sets",
        "/api/adblock/stats",
        "/api/audits/config",
        "/api/logs/config",
        "/api/listeners",
        "/api/config",
        "/api/config/options",
        "/api/config/lines?family=server",
        "/api/query-log",
    ] {
        let (status, body) = http_get(http_port, path)?;
        assert_eq!(status, 200, "GET {path} returned body: {body}");
        assert!(
            body.trim_start().starts_with('{') || body.trim_start().starts_with('['),
            "GET {path} did not return JSON: {body}"
        );
    }

    let (status, body) = http_get(http_port, "/api/version")?;
    assert_eq!(status, 200);
    assert!(
        body.contains("0.13."),
        "version endpoint should expose the build version, got {body}"
    );

    let (_, body) = http_get(http_port, "/api/stats")?;
    let stats: serde_json::Value = serde_json::from_str(&body).map_err(io::Error::other)?;
    assert!(
        stats["total_queries"].as_u64().unwrap_or_default() >= 1,
        "stats should count the DNS query, got {body}"
    );

    let (_, body) = http_get(http_port, "/api/query-log?domain=cache.example")?;
    let log: serde_json::Value = serde_json::from_str(&body).map_err(io::Error::other)?;
    let entries = log["data"].as_array().expect("query-log data array");
    assert!(
        entries.iter().any(|entry| {
            entry["domain"]
                .as_str()
                .is_some_and(|domain| domain == "cache.example.")
        }),
        "query-log should contain the resolved domain, got {body}"
    );

    let (_, body) = http_get(http_port, "/api/stats/top-domains")?;
    let top: serde_json::Value = serde_json::from_str(&body).map_err(io::Error::other)?;
    assert!(
        top.as_array()
            .is_some_and(|items| items.iter().any(|item| item["name"] == "cache.example")),
        "top-domains should rank the resolved domain without the DNS trailing dot, got {body}"
    );

    drop(server);
    Ok(())
}
