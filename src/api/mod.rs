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
    use crate::{app::App, dns_conf::RuntimeConfig, server::DnsHandle};
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode},
    };
    use std::path::PathBuf;
    use tower::ServiceExt;

    struct TestApi {
        dir: PathBuf,
        router: axum::Router<()>,
    }

    impl TestApi {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let dir = std::env::temp_dir()
                .join(format!("smartdns-api-test-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let conf = dir.join("smartdns.conf");
            std::fs::write(&conf, "server 127.0.0.1:9\ncache-size 16\n").unwrap();

            let cfg = RuntimeConfig::load(None, Some(&conf));
            let (_incoming, dns_handle) = DnsHandle::new();
            let (_rx, app) = App::new_for_test(cfg);
            let state = Arc::new(ServeState { app, dns_handle });
            Self {
                dir,
                router: routes().with_state(state),
            }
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
                .body(body.map_or_else(Body::empty, |body| {
                    Body::from(serde_json::to_vec(&body).unwrap())
                }))
                .unwrap();
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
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
}
