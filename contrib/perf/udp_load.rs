//! Small dependency-free UDP DNS load generator.
//!
//! The Python suite is useful for functional regression, but its single-process
//! client tops out around 23k QPS and cannot expose server-side scheduling
//! changes. This helper keeps a configurable number of in-flight queries per
//! client thread so it can saturate the server instead of measuring itself.
//!
//! Build and run:
//! `rustc -O contrib/perf/udp_load.rs -o udp_load.exe`
//! `udp_load.exe --server 127.0.0.1:15360 --clients 128 --seconds 8`

use std::{
    env,
    net::{SocketAddr, UdpSocket},
    process::ExitCode,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

const DNS_HEADER_LEN: usize = 12;
const DNS_TYPE_A: u16 = 1;
const DNS_CLASS_IN: u16 = 1;

/// A response only counts as success when it is a positive answer for our
/// query, not merely an NXDOMAIN/REFUSED packet that happens to echo the ID.
fn is_positive_answer(response: &[u8], query: &[u8]) -> bool {
    if response.len() < DNS_HEADER_LEN || response[..2] != query[..2] {
        return false;
    }
    let flags = u16::from_be_bytes([response[2], response[3]]);
    let is_response = flags & 0x8000 != 0;
    let rcode = flags & 0x000f;
    let answer_count = u16::from_be_bytes([response[6], response[7]]);
    is_response && rcode == 0 && answer_count > 0
}

struct Config {
    server: SocketAddr,
    clients: usize,
    inflight: usize,
    seconds: u64,
    warmup_secs: u64,
    timeout: Duration,
    name: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: "127.0.0.1:15360".parse().expect("valid default server"),
            clients: 64,
            inflight: 1,
            seconds: 8,
            warmup_secs: 1,
            timeout: Duration::from_secs(2),
            name: "perf.test".to_string(),
        }
    }
}

fn usage() -> &'static str {
    "usage: udp_load [--server IP:PORT] [--clients N] [--inflight N] [--seconds N] [--warmup N] [--timeout-ms N] [--name DOMAIN]"
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "--server" => {
                cfg.server = value()?
                    .parse()
                    .map_err(|err| format!("invalid --server: {err}"))?
            }
            "--clients" => {
                cfg.clients = value()?
                    .parse()
                    .map_err(|err| format!("invalid --clients: {err}"))?
            }
            "--inflight" => {
                cfg.inflight = value()?
                    .parse()
                    .map_err(|err| format!("invalid --inflight: {err}"))?
            }
            "--seconds" => {
                cfg.seconds = value()?
                    .parse()
                    .map_err(|err| format!("invalid --seconds: {err}"))?
            }
            "--warmup" => {
                cfg.warmup_secs = value()?
                    .parse()
                    .map_err(|err| format!("invalid --warmup: {err}"))?
            }
            "--timeout-ms" => {
                let ms: u64 = value()?
                    .parse()
                    .map_err(|err| format!("invalid --timeout-ms: {err}"))?;
                cfg.timeout = Duration::from_millis(ms.max(1));
            }
            "--name" => cfg.name = value()?,
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if cfg.clients == 0 {
        return Err("--clients must be greater than zero".to_string());
    }
    if cfg.inflight == 0 {
        return Err("--inflight must be greater than zero".to_string());
    }
    if cfg.seconds == 0 {
        return Err("--seconds must be greater than zero".to_string());
    }

    Ok(cfg)
}

fn build_query(name: &str, id: u16) -> Result<Vec<u8>, String> {
    let name = name.trim_end_matches('.');
    if name.is_empty() {
        return Err("query name must not be empty".to_string());
    }

    let mut packet = Vec::with_capacity(32 + name.len());
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    packet.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    packet.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT

    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("invalid DNS label in {name:?}"));
        }
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.push(0);
    packet.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    packet.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

    Ok(packet)
}

#[derive(Default)]
struct WorkerResult {
    sent: u64,
    ok: u64,
    failed: u64,
    total_latency_ns: u128,
    max_latency_ns: u64,
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err}\n{}", usage());
            return ExitCode::from(2);
        }
    };

    let packet = match build_query(&cfg.name, 0x534d) {
        Ok(packet) => Arc::new(packet),
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };

    let barrier = Arc::new(Barrier::new(cfg.clients + 1));
    let mut handles = Vec::with_capacity(cfg.clients);

    for _ in 0..cfg.clients {
        let barrier = barrier.clone();
        let packet = packet.clone();
        let server = cfg.server;
        let timeout = cfg.timeout;
        let seconds = cfg.seconds;
        let warmup_secs = cfg.warmup_secs;
        let inflight = cfg.inflight;

        handles.push(thread::spawn(move || {
            let socket = match UdpSocket::bind("0.0.0.0:0") {
                Ok(socket) => socket,
                Err(err) => {
                    eprintln!("bind failed: {err}");
                    return WorkerResult::default();
                }
            };
            if let Err(err) = socket.connect(server) {
                eprintln!("connect {server} failed: {err}");
                return WorkerResult::default();
            }
            let _ = socket.set_read_timeout(Some(timeout));

            let mut response = [0u8; 2048];
            barrier.wait();

            // Warm caches and let the server reach steady state before counting.
            let warmup_end = Instant::now() + Duration::from_secs(warmup_secs);
            while Instant::now() < warmup_end {
                for _ in 0..inflight {
                    let _ = socket.send(&packet);
                }
                for _ in 0..inflight {
                    let _ = socket.recv(&mut response);
                }
            }

            let mut result = WorkerResult::default();
            let measure_end = Instant::now() + Duration::from_secs(seconds);
            while Instant::now() < measure_end {
                let started = Instant::now();
                let mut batch_sent = 0;
                for _ in 0..inflight {
                    result.sent += 1;
                    if socket.send(&packet).is_err() {
                        result.failed += 1;
                    } else {
                        batch_sent += 1;
                    }
                }

                let mut batch_ok = 0;
                for _ in 0..batch_sent {
                    match socket.recv(&mut response) {
                        Ok(len) if is_positive_answer(&response[..len], &packet) => {
                            batch_ok += 1;
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }

                result.ok += batch_ok;
                result.failed += batch_sent - batch_ok;
                if batch_ok > 0 {
                    let elapsed = started.elapsed().as_nanos() / batch_ok as u128;
                    result.total_latency_ns += elapsed * batch_ok as u128;
                    result.max_latency_ns = result.max_latency_ns.max(elapsed as u64);
                }
            }

            result
        }));
    }

    barrier.wait();
    let started = Instant::now();
    let mut total = WorkerResult::default();

    for handle in handles {
        match handle.join() {
            Ok(result) => {
                total.sent += result.sent;
                total.ok += result.ok;
                total.failed += result.failed;
                total.total_latency_ns += result.total_latency_ns;
                total.max_latency_ns = total.max_latency_ns.max(result.max_latency_ns);
            }
            Err(_) => {
                eprintln!("worker thread panicked");
                return ExitCode::FAILURE;
            }
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let qps = total.ok as f64 / elapsed;
    let avg_us = if total.ok == 0 {
        0.0
    } else {
        total.total_latency_ns as f64 / total.ok as f64 / 1_000.0
    };
    let loss_pct = if total.sent == 0 {
        0.0
    } else {
        total.failed as f64 * 100.0 / total.sent as f64
    };

    println!(
        "clients={} inflight={} seconds={} sent={} ok={} failed={} qps={:.0} avg_us={:.1} max_us={:.1} loss_pct={:.4}",
        cfg.clients,
        cfg.inflight,
        cfg.seconds,
        total.sent,
        total.ok,
        total.failed,
        qps,
        avg_us,
        total.max_latency_ns as f64 / 1_000.0,
        loss_pct
    );

    if total.ok == 0 || loss_pct > 0.1 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
