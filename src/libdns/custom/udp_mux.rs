//! 直连单播 UDP 的轻量多路复用传输流。
//!
//! hickory 自带的 `UdpClientStream` 每次 `send_message` 都新建随机源端口 socket 并在收到
//! 响应后重新解析原始请求字节做 question 比对，实测在 Windows 上每秒上万次新 socket
//! 创建/销毁会把内核 CPU 顶满并形成吞吐锯齿。本流用固定 4 条已 `connect` 到目标上游的
//! 持久 UDP socket 发送查询，由每条 socket 的后台任务按报文 ID 分发给对应 oneshot：
//! - ID 在 outstanding 表中唯一分配，响应只按 ID 精确配对；socket 已 connect 到指定上游，
//!   内核保证来源 IP/端口就是目标上游。
//! - 超时、调用方提前 drop 或出错时通过 `Drop` guard 移除映射，迟到响应找不到映射直接丢弃，
//!   不会串给后续复用同一 ID 的查询。
//! - 上层仍套 hickory `DnsExchange` 与 `NameServer`，原有超时、重试与熔断语义不变。
//! - 前提同本仓库现有配置：不启用 TSIG signer 与 0x20 case randomization（默认关闭）。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::Stream;
use tokio::sync::oneshot;

use crate::libdns::proto::xfer::{DnsRequest, DnsRequestSender, DnsResponse, DnsResponseStream};
use crate::libdns::proto::{ProtoError, ProtoErrorKind};
use crate::log;

/// 每个多路复用流持有的持久 UDP socket 数（分摊 Windows 单 socket 内部锁与 WFP 流哈希）。
const MUX_SOCKETS: usize = 4;
/// 同时在途未完成的查询上限，防止异常情况下 map 无限增长（满则回 Busy 让上层退避）。
const MAX_OUTSTANDING: usize = 32_768;
const RECV_BUF_SIZE: usize = 4096;

type PendingMap = HashMap<u16, oneshot::Sender<Result<DnsResponse, ProtoError>>>;

type SharedPendingMap = Arc<Mutex<PendingMap>>;

fn lock_pending(map: &SharedPendingMap) -> MutexGuard<'_, PendingMap> {
    map.lock().unwrap_or_else(|err| err.into_inner())
}

/// 确保 future 被 drop（提前取消/超时）时也清理 outstanding 映射。
struct PendingGuard {
    map: SharedPendingMap,
    id: u16,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock_pending(&self.map).remove(&self.id);
    }
}

pub struct UdpMuxStream {
    sockets: Vec<Arc<tokio::net::UdpSocket>>,
    next_sock: usize,
    outstanding: SharedPendingMap,
    next_id: u16,
    id_stride: u16,
    timeout: Duration,
    is_shutdown: bool,
    reader_tasks: Vec<tokio::task::JoinHandle<()>>,
    server_addr: SocketAddr,
}

impl UdpMuxStream {
    pub async fn new(
        server_addr: SocketAddr,
        bind_addr: Option<SocketAddr>,
        timeout: Duration,
    ) -> io::Result<Self> {
        let bind_ip = match bind_addr {
            Some(addr) => addr.ip(),
            None if server_addr.is_ipv4() => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            None => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let bind_port = bind_addr.map_or(0, |addr| addr.port());

        let outstanding: SharedPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let mut sockets = Vec::with_capacity(MUX_SOCKETS);
        let mut reader_tasks = Vec::with_capacity(MUX_SOCKETS);

        for idx in 0..MUX_SOCKETS {
            // 仅首条 socket 尊重显式指定端口，其余端口 0 避免冲突。
            let port = if idx == 0 { bind_port } else { 0 };
            let socket = tokio::net::UdpSocket::bind(SocketAddr::new(bind_ip, port)).await?;
            socket.connect(server_addr).await?;
            let socket = Arc::new(socket);

            let reader_sock = socket.clone();
            let reader_map = outstanding.clone();
            reader_tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; RECV_BUF_SIZE];
                loop {
                    let n = match reader_sock.recv(&mut buf).await {
                        Ok(n) => n,
                        Err(err) => {
                            // connect 后的 UDP socket 收到 ICMP Port Unreachable 时，下一次
                            // recv 会返回 WSAECONNRESET（Windows）或 ECONNREFUSED（Linux）。
                            // 这类错误只对应一次 ICMP 事件，不能让持久 reader 永久退出，
                            // 否则该 socket 的后续查询会因无人收包而持续超时；短睡防自旋。
                            log::trace!("udp mux recv error from {server_addr}: {err}");
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            continue;
                        }
                    };
                    if n < 2 {
                        continue;
                    }
                    let id = u16::from_be_bytes([buf[0], buf[1]]);
                    let sender = lock_pending(&reader_map).remove(&id);
                    let Some(sender) = sender else {
                        // 已超时或已取消的迟到响应、未知 ID 响应直接丢弃。
                        continue;
                    };
                    let parsed = DnsResponse::from_buffer(buf[..n].to_vec());
                    match parsed {
                        Ok(resp) if resp.id() == id => {
                            let _ = sender.send(Ok(resp));
                        }
                        _ => {
                            let _ = sender.send(Err(ProtoError::from("malformed dns response")));
                        }
                    }
                }
            }));

            sockets.push(socket);
        }

        Ok(Self {
            sockets,
            next_sock: 0,
            outstanding,
            next_id: rand::random_range(0..=u16::MAX),
            // 奇数步长与 2^16 互质，既保证可遍历全部 ID 又避免简单 +1 顺序可预测。
            id_stride: rand::random_range(1..=u16::MAX / 2) * 2 - 1,
            timeout,
            is_shutdown: false,
            reader_tasks,
            server_addr,
        })
    }

    #[cfg(test)]
    fn outstanding_len(&self) -> usize {
        lock_pending(&self.outstanding).len()
    }
}

impl Drop for UdpMuxStream {
    fn drop(&mut self) {
        for handle in &self.reader_tasks {
            handle.abort();
        }
    }
}

impl std::fmt::Display for UdpMuxStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UdpMux({})", self.server_addr)
    }
}

impl DnsRequestSender for UdpMuxStream {
    fn send_message(&mut self, request: DnsRequest) -> DnsResponseStream {
        if self.is_shutdown {
            return ProtoError::from(ProtoErrorKind::NoConnections).into();
        }

        let (mut msg, _opts) = request.into_parts();
        let timeout = self.timeout;
        let map = self.outstanding.clone();

        let (id, bytes, rx) = {
            let mut pending = lock_pending(&map);
            if pending.len() >= MAX_OUTSTANDING {
                return ProtoError::from(ProtoErrorKind::Busy).into();
            }
            let mut chosen = None;
            for _ in 0..=u16::MAX {
                let candidate = self.next_id;
                self.next_id = self.next_id.wrapping_add(self.id_stride);
                if !pending.contains_key(&candidate) {
                    chosen = Some(candidate);
                    break;
                }
            }
            let Some(id) = chosen else {
                return ProtoError::from(ProtoErrorKind::Busy).into();
            };
            let mut header = *msg.header();
            header.set_id(id);
            msg.set_header(header);
            let bytes = match msg.to_vec() {
                Ok(bytes) => bytes,
                Err(err) => return err.into(),
            };
            let (tx, rx) = oneshot::channel();
            pending.insert(id, tx);
            (id, bytes, rx)
        };

        let sock = self.sockets[self.next_sock % self.sockets.len()].clone();
        self.next_sock = self.next_sock.wrapping_add(1);

        // 优先立即非阻塞发出，省去一次任务唤醒；仅发送缓冲满时才在 future 内异步补发。
        let need_async_send = match sock.try_send(&bytes) {
            // UDP 数据报发送是原子的，成功即完整发出。
            Ok(_) => false,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => true,
            Err(err) => {
                lock_pending(&map).remove(&id);
                return ProtoError::from(err).into();
            }
        };

        // guard 在 future 外先构造好再 move 进去：即使响应流从未被 poll 就被 drop，
        // 也会作为 future 的捕获字段触发 Drop，避免 outstanding 条目永久残留。
        let guard = PendingGuard { map, id };
        let fut = async move {
            let _guard = guard;
            if need_async_send && let Err(err) = sock.send(&bytes).await {
                return Err(ProtoError::from(err));
            }
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(res)) => res,
                Ok(Err(_canceled)) => Err(ProtoErrorKind::Timeout.into()),
                Err(_elapsed) => Err(ProtoErrorKind::Timeout.into()),
            }
        };

        DnsResponseStream::from(Box::pin(fut))
    }

    fn shutdown(&mut self) {
        self.is_shutdown = true;
    }

    fn is_shutdown(&self) -> bool {
        self.is_shutdown
    }
}

impl Stream for UdpMuxStream {
    type Item = Result<(), ProtoError>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.is_shutdown {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libdns::proto::op::{Message, MessageType, Query};
    use crate::libdns::proto::rr::{RData, Record};
    use futures::StreamExt;
    use std::collections::HashSet;

    fn build_query(name: &str) -> DnsRequest {
        let qname = name.parse().unwrap();
        let query = Query::query(qname, crate::libdns::proto::rr::RecordType::A);
        let mut msg = Message::new(
            0,
            MessageType::Query,
            crate::libdns::proto::op::OpCode::Query,
        );
        msg.add_query(query);
        crate::libdns::proto::xfer::DnsRequest::new(
            msg,
            crate::libdns::proto::xfer::DnsRequestOptions::default(),
        )
    }

    fn reply_packet(req_bytes: &[u8], ip: Ipv4Addr, id_override: Option<u16>) -> Vec<u8> {
        let req = Message::from_vec(req_bytes).unwrap();
        let mut msg = Message::new(
            id_override.unwrap_or_else(|| req.id()),
            MessageType::Response,
            req.op_code(),
        );
        for q in req.queries() {
            msg.add_query(q.clone());
            msg.add_answer(Record::from_rdata(
                q.name().clone(),
                60,
                RData::A(ip.into()),
            ));
        }
        msg.to_vec().unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_udp_mux_concurrent_unique_ids_and_persistent_ports() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();
        let seen_peers = Arc::new(Mutex::new(HashSet::new()));
        let seen_ids = Arc::new(Mutex::new(Vec::new()));
        let srv_peers = seen_peers.clone();
        let srv_ids = seen_ids.clone();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            // 前 10 条响应留到最后回，其余即收即回：既确定性制造乱序，又避免突发打满内核队列。
            let mut held = Vec::new();
            for idx in 0..200 {
                let (n, peer) =
                    tokio::time::timeout(Duration::from_secs(5), server.recv_from(&mut buf))
                        .await
                        .expect("mock 应在 5s 内收满 200 个请求")
                        .unwrap();
                srv_peers.lock().unwrap().insert(peer);
                let bytes = buf[..n].to_vec();
                srv_ids
                    .lock()
                    .unwrap()
                    .push(u16::from_be_bytes([bytes[0], bytes[1]]));
                if idx < 10 {
                    held.push((bytes, peer));
                } else {
                    let out = reply_packet(&bytes, Ipv4Addr::new(192, 0, 2, 77), None);
                    server.send_to(&out, peer).await.unwrap();
                }
            }
            for (bytes, peer) in held.into_iter().rev() {
                let out = reply_packet(&bytes, Ipv4Addr::new(192, 0, 2, 77), None);
                server.send_to(&out, peer).await.unwrap();
            }
        });

        let mut stream = UdpMuxStream::new(server_addr, None, Duration::from_secs(3))
            .await
            .unwrap();
        let mut responses = Vec::new();
        for chunk in 0..8 {
            for _ in 0..25 {
                responses.push(stream.send_message(build_query("mux-test.example.")));
            }
            let _ = chunk;
            tokio::task::yield_now().await;
        }
        let results = futures::future::join_all(
            responses
                .into_iter()
                .map(|mut s| async move { s.next().await }),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(8), srv)
            .await
            .expect("mock 任务不应挂起")
            .unwrap();

        assert_eq!(results.len(), 200);
        for r in results {
            let resp = r.expect("流应产出应答").expect("应答应成功解析");
            assert_eq!(resp.queries()[0].name().to_ascii(), "mux-test.example.");
        }
        let mut ids = seen_ids.lock().unwrap().clone();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            200,
            "200 个并发在途查询必须使用互不相同的报文 ID"
        );
        assert_eq!(
            seen_peers.lock().unwrap().len(),
            MUX_SOCKETS,
            "全部查询应只来自 MUX_SOCKETS 条持久源端口"
        );
    }

    #[tokio::test]
    async fn test_udp_mux_timeout_and_wrong_id_clean_outstanding_map() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            // 第一个请求：先回错 ID 的干扰包（不应匹配），不真正能答，让查询超时。
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let first = buf[..n].to_vec();
            let bad = reply_packet(&first, Ipv4Addr::new(192, 0, 2, 1), Some(9999));
            server.send_to(&bad, peer).await.unwrap();

            // 后续请求正常回包，验证超时后 ID 映射已清理、流仍可正常复用。
            for _ in 0..5 {
                let (n, peer) = server.recv_from(&mut buf).await.unwrap();
                let out = reply_packet(&buf[..n], Ipv4Addr::new(192, 0, 2, 88), None);
                server.send_to(&out, peer).await.unwrap();
            }
        });

        let mut stream = UdpMuxStream::new(server_addr, None, Duration::from_millis(200))
            .await
            .unwrap();

        let mut wrong_only = stream.send_message(build_query("timeout-one.example."));
        assert!(
            wrong_only.next().await.is_none(),
            "错 ID 包应被忽略并走超时结束流"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            stream.outstanding_len(),
            0,
            "超时后 outstanding 映射必须清空"
        );

        for _ in 0..5 {
            let mut s = stream.send_message(build_query("reuse-ok.example."));
            let resp = s.next().await.expect("后续查询应有响应").expect("解析成功");
            assert_eq!(
                resp.answers()[0].data().ip_addr(),
                Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 88)))
            );
        }
        assert_eq!(stream.outstanding_len(), 0);
        tokio::time::timeout(Duration::from_secs(5), srv)
            .await
            .expect("mock 任务不应挂起")
            .unwrap();
    }

    #[tokio::test]
    async fn test_udp_mux_drop_guard_cleans_on_early_cancel() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            // 本测试故意未 poll 就 drop 响应流：若 try_send 走了 WouldBlock 分支则补发不会发生，
            // 因此 mock 收包本身也设超时上界，不依赖一定能收到包。
            let _ = tokio::time::timeout(Duration::from_secs(1), server.recv_from(&mut buf)).await;
        });

        let mut stream = UdpMuxStream::new(server_addr, None, Duration::from_secs(3))
            .await
            .unwrap();
        let s = stream.send_message(build_query("cancel-early.example."));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(stream.outstanding_len(), 1);
        drop(s);
        assert_eq!(
            stream.outstanding_len(),
            0,
            "提前 drop 响应流应立即释放 ID 映射"
        );

        stream.shutdown();
        assert!(stream.is_shutdown());
        let waker = futures::task::noop_waker_ref();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Ready(None)
        ));
        tokio::time::timeout(Duration::from_secs(5), srv)
            .await
            .expect("mock 任务不应挂起")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_udp_mux_survives_icmp_unreachable() {
        let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let server_addr = closed.local_addr().unwrap();
        drop(closed);

        let mut stream = UdpMuxStream::new(server_addr, None, Duration::from_millis(200))
            .await
            .unwrap();
        // 未监听端口会产生 ICMP Port Unreachable，轮询使 4 条 socket 各触发两次。
        for i in 0..8 {
            let mut s = stream.send_message(build_query(&format!("icmp-{i}.example.")));
            let _ = tokio::time::timeout(Duration::from_millis(100), s.next()).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;

        let mut rebound = None;
        for _ in 0..50 {
            match tokio::net::UdpSocket::bind(server_addr).await {
                Ok(sock) => {
                    rebound = Some(sock);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        let server = rebound.expect("关闭后的本地端口应可重新绑定");
        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok(Ok((n, peer))) =
                tokio::time::timeout(Duration::from_millis(500), server.recv_from(&mut buf)).await
            {
                let out = reply_packet(&buf[..n], Ipv4Addr::new(192, 0, 2, 99), None);
                let _ = server.send_to(&out, peer).await;
            }
        });

        for i in 0..24 {
            let mut s = stream.send_message(build_query(&format!("after-icmp-{i}.example.")));
            let res = tokio::time::timeout(Duration::from_millis(400), s.next()).await;
            let resp = res
                .expect("ICMP 后查询不应超时（reader 必须仍存活）")
                .expect("ICMP 后响应流不应提前结束")
                .expect("DNS 响应解析成功");
            assert_eq!(
                resp.answers()[0].data().ip_addr(),
                Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99)))
            );
        }
        tokio::time::timeout(Duration::from_secs(6), srv)
            .await
            .expect("mock 任务不应挂起")
            .unwrap();
    }
}
