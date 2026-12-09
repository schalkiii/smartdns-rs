use super::{DnsHandle, sanitize_src_address};
use crate::{dns::SerialMessage, libdns::Protocol, log};
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::sync::Arc;
use tokio::net;
use tokio_util::sync::CancellationToken;

/// 并发接收循环上限。
///
/// 收包是同步 syscall，单个循环只能用一个核；多开几个循环让内核把数据包
/// 分发给不同任务，才能吃满多核（与 C 版多线程事件循环的意图一致）。
/// 实测 16 个循环已接近本机回环 UDP 的吞吐平台，继续增加只提高 CPU 占用，
/// 默认按可用并行度取值并封顶 16；可用 SMARTDNS_UDP_RECV_LOOPS 覆盖。
const MAX_RECV_LOOPS: usize = 16;

/// 单个接收循环最多保留的在途请求数，防止上游变慢时无限堆积。
const MAX_INFLIGHT: usize = 1024;

/// UDP 应答缓冲上限（DNS over UDP 最大 65535 字节）。
const MAX_UDP_PACKET: usize = 65_535;

pub fn serve(socket: net::UdpSocket, handler: DnsHandle) -> CancellationToken {
    let stop_handle = CancellationToken::new();
    let socket = Arc::new(socket);

    let loops = std::env::var("SMARTDNS_UDP_RECV_LOOPS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        })
        .clamp(1, MAX_RECV_LOOPS);

    for _ in 0..loops {
        let socket = socket.clone();
        let handler = handler.clone();
        let cancel_signal = stop_handle.clone();

        tokio::spawn(async move {
            if let Err(err) = recv_loop(socket, handler, cancel_signal).await {
                log::error!("udp receive loop exited: {}", err);
            }
        });
    }

    stop_handle
}

/// 单个接收循环：收包 → 交给处理链 → 直接在同一个 socket 上回包。
///
/// 旧实现经 `UdpStream` 的 mpsc 通道统一收/发，所有数据包都要排进同一个
/// 任务串行处理，成为吞吐天花板；现在每个接收循环自己维护在途请求集合，
/// 既不经过单点通道，也不为每个包派生一个 Tokio 任务。
async fn recv_loop(
    socket: Arc<net::UdpSocket>,
    handler: DnsHandle,
    cancel_signal: CancellationToken,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; MAX_UDP_PACKET];
    let mut pending = FuturesUnordered::new();

    loop {
        tokio::select! {
            received = socket.recv_from(&mut buf) => {
                let (len, src_addr) = match received {
                    Ok(received) => received,
                    Err(err) => {
                        log::warn!("error receiving message on udp_socket: {}", err);
                        continue;
                    }
                };

                // verify that the src address is safe for responses
                if let Err(err) = sanitize_src_address(src_addr) {
                    log::warn!("address can not be responded to {src_addr}: {err}");
                    continue;
                }

                let bytes = buf[..len].to_vec();
                let socket = socket.clone();
                let handler = handler.clone();

                pending.push(async move {
                    let req_message = SerialMessage::binary(bytes, src_addr, Protocol::Udp);
                    let res_message = handler.send(req_message).await;

                    match Vec::<u8>::try_from(res_message) {
                        Ok(buffer) => {
                            if let Err(err) = socket.send_to(&buffer, src_addr).await {
                                log::error!("UDP stream processing failed from{:?}", err);
                            }
                        }
                        Err(err) => log::error!("UDP stream processing failed from{:?}", err),
                    }
                });

                if pending.len() >= MAX_INFLIGHT {
                    tokio::select! {
                        _ = pending.next() => {}
                        _ = cancel_signal.cancelled() => return Ok(()),
                    }
                }
            }
            Some(_) = pending.next(), if !pending.is_empty() => {}
            _ = cancel_signal.cancelled() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::time::Duration;

    use tokio::net::UdpSocket;

    use super::*;
    use crate::dns::DnsRequest;
    use crate::libdns::proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
    use crate::libdns::proto::rr::{Name, RecordType};

    /// 起真实的 UDP 服务，确认请求能被接收循环收到、应答从同一个 socket 发回。
    #[tokio::test]
    async fn test_udp_serve_replies_on_same_socket() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = socket.local_addr().unwrap();

        let (mut incoming, handle) = DnsHandle::new();

        // 假处理链：把请求转成空应答（保留 id 与问题段）。
        tokio::spawn(async move {
            while let Some((message, _opts, sender)) = incoming.recv().await {
                let addr = message.addr();
                let response = DnsRequest::try_from(message)
                    .map(|req| req.to_response())
                    .unwrap_or_else(|_| Message::query().to_response());
                let _ = sender.send(SerialMessage::raw(response, addr, Protocol::Udp));
            }
        });

        let token = serve(socket, handle);

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut query = Message::new(0x1234, MessageType::Query, OpCode::Query);
        query.set_recursion_desired(true);
        query.add_query(Query::query(
            Name::from_str("example.com.").unwrap(),
            RecordType::A,
        ));

        client
            .send_to(&query.to_vec().unwrap(), server_addr)
            .await
            .unwrap();

        let mut buf = [0u8; 512];
        let (len, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .expect("UDP 应答超时")
            .unwrap();

        let response = Message::from_vec(&buf[..len]).unwrap();
        assert_eq!(response.id(), 0x1234);
        assert_eq!(response.response_code(), ResponseCode::NoError);

        token.cancel();
    }
}
