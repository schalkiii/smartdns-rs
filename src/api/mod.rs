use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use cfg_if::cfg_if;
use http::{HeaderValue, header};
use openapi::Router;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tower::ServiceBuilder;
use tower_http::set_header::SetResponseHeaderLayer;

mod address;
mod audit;
mod cache;
mod config;
mod domain_set;
mod forward;
mod listener;
mod log;
mod nameserver;
mod openapi;
mod query_log;
mod serve_dns;
mod stats;
mod system;
mod web_ui;

use crate::{app::App, server::DnsHandle};

type StatefulRouter = Router<Arc<ServeState>>;
pub use openapi::ToSchema;

/// 串行化托管配置（address.conf / domain-set.conf）的读-改-写：
/// 订阅 API 与 address API 同写 address.conf，无锁并发会丢更新。
pub(crate) static MANAGED_CONF_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 托管配置原子写回：临时文件 + rename，避免崩溃截断配置。
pub(crate) fn write_managed_conf(file: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = file.with_extension("conf.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, file)
}

pub struct ServeState {
    pub app: App,
    pub dns_handle: DnsHandle,
}

pub fn routes() -> axum::Router<Arc<ServeState>> {
    use utoipa::openapi::InfoBuilder;
    let (router, mut openapi) = Router::new()
        .merge(serve_dns::routes())
        .nest("/api", api_routes())
        .split_for_parts();
    openapi.info = InfoBuilder::new()
        .title(crate::NAME)
        .version(crate::BUILD_VERSION)
        .build();

    let router = router
        .nest("/dashboard", web_ui::routes())
        // axum 0.8 的 nest 不匹配尾斜杠路径，显式把 /dashboard/ 重定向到 /dashboard
        .route(
            "/dashboard/",
            get(|| async { axum::response::Redirect::temporary("/dashboard") }),
        );

    let router = {
        cfg_if! {
            if #[cfg(feature = "swagger-ui-cdn")]
            {
                router.merge(openapi::swagger_cdn("/api/docs", "/api/openapi.json", openapi, None))
            }
            else if #[cfg(feature = "swagger-ui-embed")]
            {
                use utoipa_swagger_ui::{Config, SwaggerUi};
                router.merge(
                    SwaggerUi::new("/api/docs")
                        .config(
                            Config::default()
                                .show_extensions(true)
                                .show_common_extensions(true)
                                .use_base_layout(),
                        )
                        .url("/api/openapi.json", openapi),
                )
            } else {
                router
            }
        }
    };

    router.layer(
        ServiceBuilder::new().layer(SetResponseHeaderLayer::overriding(
            header::SERVER,
            HeaderValue::from_static(crate::NAME),
        )),
    )
}

fn api_routes() -> StatefulRouter {
    Router::new()
        .route("/version", get(version))
        .merge(cache::routes())
        .merge(config::routes())
        .merge(nameserver::routes())
        .merge(address::routes())
        .merge(forward::routes())
        .merge(domain_set::routes())
        .merge(audit::routes())
        .merge(listener::routes())
        .merge(log::routes())
        .merge(system::routes())
        .merge(stats::routes())
        .merge(query_log::routes())
}

async fn version() -> Json<&'static str> {
    Json(crate::BUILD_VERSION)
}

#[derive(Debug)]
enum ApiError {
    Internal(anyhow::Error),
    NotFound(String),
    /// 请求参数非法（400）：校验失败、输入与配置语义冲突等客户端可修正错误
    BadRequest(String),
}

// Tell axum how to convert `AppError` into a response.
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::Internal(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Something went wrong: {error}"),
            )
                .into_response(),
            ApiError::NotFound(err) => (StatusCode::NOT_FOUND, err).into_response(),
            ApiError::BadRequest(err) => (StatusCode::BAD_REQUEST, err).into_response(),
        }
    }
}

// This enables using `?` on functions that return `Result<_, anyhow::Error>` to turn them into
// `Result<_, AppError>`. That way you don't need to do that manually.
impl<E> From<E> for ApiError
where
    E: Into<anyhow::Error>,
{
    fn from(err: E) -> Self {
        Self::Internal(err.into())
    }
}

impl IntoResponse for crate::dns::DnsError {
    fn into_response(self) -> Response {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(r#"{{ "error": "{self}" }}"#),
        )
            .into_response()
    }
}

#[derive(Deserialize, Serialize)]
struct DataPayload<T> {
    data: T,
}

#[derive(Deserialize, Serialize)]
struct DataListPayload<T> {
    count: usize,
    total: usize,
    data: Vec<T>,
}

impl<T> DataListPayload<T> {
    fn new(data: Vec<T>) -> Self {
        let total = data.len();
        Self {
            count: total,
            total,
            data,
        }
    }
}

impl<T> From<Vec<T>> for DataListPayload<T> {
    fn from(data: Vec<T>) -> Self {
        Self::new(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::App,
        dns_conf::RuntimeConfig,
        server::{DnsHandle, refused_response},
    };
    use axum::{
        body::{Body, Bytes, to_bytes},
        extract::ConnectInfo,
        http::{HeaderMap, Method, Request, StatusCode, header},
    };
    use std::{net::SocketAddr, path::PathBuf};
    use tower::ServiceExt;

    /// 并行测试各自建临时目录；只靠时间戳在 Windows 的 100ns 粒度下可能撞名，
    /// 撞名后一个用例的 Drop 会把另一个用例的配置目录删掉。
    static TEST_DIR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct TestApi {
        dir: PathBuf,
        app: App,
        router: axum::Router<()>,
    }

    impl TestApi {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let seq = TEST_DIR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "smartdns-api-test-{}-{nanos}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let conf = dir.join("smartdns.conf");
            std::fs::write(&conf, "server 127.0.0.1:9\ncache-size 16\n").unwrap();

            let cfg = RuntimeConfig::load(None, Some(&conf));
            let (mut incoming, dns_handle) = DnsHandle::new();
            // DoH 路由需要一个真实应答者，否则请求会一直等在 oneshot 上。
            tokio::spawn(async move {
                while let Some((message, _opts, tx)) = incoming.recv().await {
                    let _ = tx.send(refused_response(message));
                }
            });
            let (_rx, app) = App::new_for_test(cfg);
            let state = Arc::new(ServeState {
                app: app.clone(),
                dns_handle,
            });
            Self {
                dir,
                app,
                router: routes().with_state(state),
            }
        }

        async fn send(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Bytes) {
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            (status, headers, bytes)
        }

        async fn request(
            &self,
            method: Method,
            path: &str,
            body: Option<serde_json::Value>,
        ) -> (StatusCode, String) {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))))
                .body(body.map_or_else(Body::empty, |body| {
                    Body::from(serde_json::to_vec(&body).unwrap())
                }))
                .unwrap();
            let (status, _headers, bytes) = self.send(request).await;
            (status, String::from_utf8(bytes.to_vec()).unwrap())
        }

        async fn get(&self, path: &str) -> (StatusCode, String) {
            self.request(Method::GET, path, None).await
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }
    }

    impl Drop for TestApi {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn test_api_get_routes_and_mutations() {
        let api = TestApi::new();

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
            let (status, body) = api.get(path).await;
            assert_eq!(status, StatusCode::OK, "GET {path} returned {body}");
            assert!(
                body.trim_start().starts_with('{') || body.trim_start().starts_with('['),
                "GET {path} did not return JSON: {body}"
            );
        }

        let (status, body) = api.get("/api/version").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("0.13."), "unexpected version body: {body}");

        let (status, _) = api.request(Method::POST, "/api/caches/flush", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // 地址规则：新增、重复 400、删除。
        let address = serde_json::json!({
            "rule": {"domain": "dup.example.com", "address": "192.0.2.55"}
        });
        let (status, body) = api
            .request(Method::POST, "/api/addresses", Some(address.clone()))
            .await;
        assert_eq!(status, StatusCode::CREATED, "create address: {body}");
        let (status, body) = api
            .request(Method::POST, "/api/addresses", Some(address))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "duplicate: {body}");
        let (status, body) = api
            .request(
                Method::DELETE,
                "/api/addresses",
                Some(serde_json::json!({"domain": "dup.example.com"})),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "delete address: {body}");

        // 订阅：file provider 新增 → rename → 删除，并验证 address 联动。
        let list = api.path("list.txt");
        std::fs::write(&list, "ads.example.com\n").unwrap();
        let create = serde_json::json!({
            "name": "ads",
            "file": list.to_string_lossy(),
            "content_type": "list"
        });
        let (status, body) = api
            .request(Method::POST, "/api/domain-sets", Some(create))
            .await;
        assert_eq!(status, StatusCode::CREATED, "create domain-set: {body}");

        let (status, body) = api.get("/api/domain-sets").await;
        assert_eq!(status, StatusCode::OK);
        let list_body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            list_body["data"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["name"] == "ads"
                        && item["rule_count"].as_u64() == Some(1)
                        && item["source"] == "file"
                })
            }),
            "created provider should be listed with its rule count: {body}"
        );

        let (status, body) = api
            .request(
                Method::PUT,
                "/api/domain-sets",
                Some(serde_json::json!({"name": "ads", "new_name": "ads2"})),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "rename domain-set: {body}");

        let (_, body) = api.get("/api/domain-sets").await;
        let list_body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            list_body["data"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["name"] == "ads2")),
            "renamed provider should be listed: {body}"
        );

        let (status, body) = api
            .request(
                Method::DELETE,
                "/api/domain-sets",
                Some(serde_json::json!({"name": "ads2"})),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "delete domain-set: {body}");

        let (_, body) = api.get("/api/domain-sets").await;
        let list_body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(list_body["data"].as_array().map(Vec::len), Some(0));

        let (status, _) = api.request(Method::POST, "/api/config/reload", None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_config_options_update_and_validation() {
        let api = TestApi::new();

        let (status, body) = api.get("/api/config/options").await;
        assert_eq!(status, StatusCode::OK, "read options: {body}");
        let options: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(options["values"]["cache-size"], "16");

        let (status, body) = api
            .request(
                Method::PUT,
                "/api/config/options",
                Some(serde_json::json!({"options": {"cache-size": "64"}})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "update cache-size: {body}");
        let options: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(options["values"]["cache-size"], "64");
        assert!(
            std::fs::read_to_string(api.path("smartdns.conf"))
                .unwrap()
                .contains("cache-size 64")
        );

        // 别名写回规范键；响应里不应同时出现别名。
        let (status, body) = api
            .request(
                Method::PUT,
                "/api/config/options",
                Some(serde_json::json!({"options": {"response": "fastest-response"}})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "alias update: {body}");
        let options: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(options["values"]["response-mode"], "fastest-response");
        assert!(options["values"].get("response").is_none());

        for (payload, expected) in [
            (
                serde_json::json!({"options": {"cache-size": "not-a-number"}}),
                "invalid configuration line",
            ),
            (
                serde_json::json!({"options": {"cache-size": "64 # 注释"}}),
                "must not contain '#'",
            ),
            (
                serde_json::json!({"options": {"cache-size": ""}}),
                "empty value",
            ),
            (
                serde_json::json!({"options": {"not-an-option": "1"}}),
                "unknown or non-scalar option",
            ),
        ] {
            let (status, body) = api
                .request(Method::PUT, "/api/config/options", Some(payload))
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "invalid update: {body}");
            assert!(
                body.contains(expected),
                "expected {expected:?} in error body: {body}"
            );
        }
        assert!(
            std::fs::read_to_string(api.path("smartdns.conf"))
                .unwrap()
                .contains("cache-size 64"),
            "a rejected update must not touch the config file"
        );

        let (status, body) = api
            .request(
                Method::PUT,
                "/api/config/options",
                Some(serde_json::json!({"options": {"cache-size": null}})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "reset cache-size: {body}");
        let options: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(options["values"].get("cache-size").is_none());
        assert!(
            !std::fs::read_to_string(api.path("smartdns.conf"))
                .unwrap()
                .lines()
                .any(|line| line.trim_start().starts_with("cache-size"))
        );
    }

    #[tokio::test]
    async fn test_config_lines_add_update_delete_and_validation() {
        let api = TestApi::new();

        let (status, body) = api.get("/api/config/lines?family=server").await;
        assert_eq!(status, StatusCode::OK, "read server lines: {body}");
        let lines: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(lines["lines"].as_array().map(Vec::len), Some(1));
        assert_eq!(lines["lines"][0]["index"], 0);
        assert_eq!(lines["lines"][0]["value"], "127.0.0.1:9");

        let (status, body) = api
            .request(
                Method::POST,
                "/api/config/lines",
                Some(serde_json::json!({
                    "family": "server",
                    "action": "add",
                    "key": "server-udp",
                    "value": "127.0.0.1:10",
                    "comment": "secondary"
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "add server line: {body}");
        let lines: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(lines["lines"].as_array().map(Vec::len), Some(2));
        assert_eq!(lines["lines"][1]["key"], "server-udp");
        assert_eq!(lines["lines"][1]["comment"], "secondary");
        let added_index = lines["lines"][1]["index"].as_u64().unwrap();

        let (status, body) = api
            .request(
                Method::POST,
                "/api/config/lines",
                Some(serde_json::json!({
                    "family": "server",
                    "action": "update",
                    "key": "server",
                    "value": "127.0.0.1:11",
                    "index": 0,
                    "comment": "primary"
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "update server line: {body}");
        let lines: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(lines["lines"][0]["value"], "127.0.0.1:11");
        assert_eq!(lines["lines"][0]["comment"], "primary");

        let (status, body) = api
            .request(
                Method::POST,
                "/api/config/lines",
                Some(serde_json::json!({
                    "family": "server",
                    "action": "delete",
                    "key": "server-udp",
                    "index": added_index
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "delete server line: {body}");
        let lines: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(lines["lines"].as_array().map(Vec::len), Some(1));

        for (payload, expected_status, expected_body) in [
            (
                serde_json::json!({
                    "family": "nope", "action": "add", "key": "server", "value": "127.0.0.1:12"
                }),
                StatusCode::BAD_REQUEST,
                "unknown config line family",
            ),
            (
                serde_json::json!({
                    "family": "server", "action": "add", "key": "bind", "value": ":53"
                }),
                StatusCode::BAD_REQUEST,
                "does not belong to family",
            ),
            (
                serde_json::json!({
                    "family": "server", "action": "add", "key": "server",
                    "value": "127.0.0.1:12 # inline"
                }),
                StatusCode::BAD_REQUEST,
                "invalid configuration line",
            ),
            (
                serde_json::json!({
                    "family": "server", "action": "update", "key": "server", "value": "127.0.0.1:12"
                }),
                StatusCode::BAD_REQUEST,
                "index is required",
            ),
            (
                serde_json::json!({
                    "family": "server", "action": "delete", "key": "server", "index": 99
                }),
                StatusCode::NOT_FOUND,
                "out of range",
            ),
        ] {
            let (status, body) = api
                .request(Method::POST, "/api/config/lines", Some(payload))
                .await;
            assert_eq!(status, expected_status, "invalid line edit: {body}");
            assert!(
                body.contains(expected_body),
                "expected {expected_body:?} in error body: {body}"
            );
        }
    }

    #[tokio::test]
    async fn test_doh_json_wire_and_invalid_name() {
        use crate::libdns::proto::{
            op::{Message, Query},
            rr::RecordType,
        };

        let api = TestApi::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 40000));

        // JSON 查询：Cloudflare 风格参数，应答者返回 REFUSED，但问题段应保留。
        let request = Request::builder()
            .method(Method::GET)
            .uri("/dns-query?name=example.com&type=A")
            .extension(ConnectInfo(addr))
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = api.send(request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], 5, "REFUSED should be reported: {json}");
        assert_eq!(json["AD"], false, "AD must map to authentic_data: {json}");
        assert_eq!(json["CD"], false, "CD must reflect the request: {json}");
        assert!(
            json["Question"][0]["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("example.com")),
            "question section lost: {json}"
        );

        // wire 格式：Accept 与 body 都是 application/dns-message。
        let mut query = Message::query();
        query.add_query(Query::query("example.com.".parse().unwrap(), RecordType::A));
        let wire = query.to_vec().unwrap();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/dns-query")
            .header(header::ACCEPT, "application/dns-message")
            .header(header::CONTENT_TYPE, "application/dns-message")
            .extension(ConnectInfo(addr))
            .body(Body::from(wire))
            .unwrap();
        let (status, headers, body) = api.send(request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/dns-message");
        assert!(!body.is_empty(), "wire response should not be empty");

        // 非法域名要落到 500，而不是 panic 或空应答。
        let request = Request::builder()
            .method(Method::GET)
            .uri("/dns-query?name=bad..name")
            .extension(ConnectInfo(addr))
            .body(Body::empty())
            .unwrap();
        let (status, _headers, body) = api.send(request).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            String::from_utf8_lossy(&body).contains("error"),
            "error body missing: {}",
            String::from_utf8_lossy(&body)
        );
    }

    #[tokio::test]
    async fn test_query_log_filters_and_paginates() {
        let api = TestApi::new();
        let entry = |domain: &str, client: &str, qtype: &str| crate::dns_mw_audit::QueryLogEntry {
            time: chrono::Local::now(),
            client: client.to_string(),
            domain: domain.to_string(),
            query_type: qtype.parse().unwrap(),
            elapsed_ms: 1.0,
            result: true,
            speed_ms: None,
            source: std::borrow::Cow::Borrowed("Cache"),
            blocked: false,
        };
        {
            let ring = api.app.query_log();
            let mut ring = ring.lock();
            ring.push_back(entry("ads.example.com", "192.0.2.1", "A"));
            ring.push_back(entry("news.example.com", "192.0.2.2", "AAAA"));
            ring.push_back(entry("ads.other.com", "198.51.100.1", "A"));
        }

        let (status, body) = api
            .get("/api/query-log?domain=ADS&client=192.0.2&qtype=a&limit=1&offset=0")
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["total"], 1, "filters should match one entry: {json}");
        assert_eq!(json["data"].as_array().map(Vec::len), Some(1));
        assert_eq!(json["data"][0]["domain"], "ads.example.com");
        assert_eq!(json["data"][0]["query_type"], "A");
        assert_eq!(json["data"][0]["result"], "success");
        assert_eq!(json["data"][0]["source"], "Cache");

        let (status, body) = api.get("/api/query-log?limit=0&offset=99").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["total"], 3);
        assert_eq!(json["data"].as_array().map(Vec::len), Some(0));
    }

    #[tokio::test]
    async fn test_dashboard_serves_embedded_assets_and_fallback() {
        let api = TestApi::new();
        let addr = SocketAddr::from(([127, 0, 0, 1], 40000));

        let (status, headers, body) = api
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri("/dashboard")
                    .extension(ConnectInfo(addr))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html");
        assert!(!body.is_empty(), "dashboard page should not be empty");

        // 未知静态路径回退到 dashboard.html，交给前端路由处理。
        let (status, headers, _) = api
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri("/dashboard/does-not-exist.js")
                    .extension(ConnectInfo(addr))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html");

        let (status, headers, _) = api
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri("/dashboard/")
                    .extension(ConnectInfo(addr))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(headers[header::LOCATION], "/dashboard");
    }
}
