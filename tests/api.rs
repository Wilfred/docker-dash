#![cfg(unix)]
use axum::{
    Router,
    body::Body,
    http::{Request, Response, StatusCode},
};
use docker_dash::{AppState, Endpoint, app};
use http_body_util::{BodyExt, Full};
use hyper::{body::Bytes, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::net::UnixListener;
use tower::ServiceExt;

type Reply = (StatusCode, Vec<u8>);
struct Mock {
    containers: Vec<Value>,
    images: Vec<Value>,
    host: Value,
    stats: Value,
    version: Value,
    logs: Vec<u8>,
    requests: Vec<String>,
    log_reads: usize,
    overrides: HashMap<String, Reply>,
}
fn frame(stream: u8, bytes: &[u8]) -> Vec<u8> {
    let mut output = vec![stream, 0, 0, 0];
    output.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    output.extend_from_slice(bytes);
    output
}
impl Mock {
    fn new() -> Self {
        let mut logs = Vec::new();
        for i in 0..251 {
            logs.extend(frame(
                if i % 2 == 0 { 1 } else { 2 },
                format!(
                    "2026-01-01T00:00:{:02}.000000000Z line {i} ENV_SECRET\n",
                    i / 5
                )
                .as_bytes(),
            ));
        }
        Self {
            containers: diagnostic_records().as_array().unwrap().clone(),
            images: vec![json!({"Id":"sha256:abc123", "Created":"2025-12-01T13:30:00+01:00"})],
            host: json!({"Name":"test-host", "OperatingSystem":"Debian", "KernelVersion":"6.1", "Architecture":"x86_64", "NCPU":4, "MemTotal":8589934592u64, "Private":"HOST_SECRET"}),
            stats: json!({"cpu_stats":{"cpu_usage":{"total_usage":20},"system_cpu_usage":2000,"online_cpus":4},"precpu_stats":{"cpu_usage":{"total_usage":10},"system_cpu_usage":1000},"memory_stats":{"usage":41943040,"limit":1073741824,"stats":{"inactive_file":8388608}},"pids_stats":{"current":3},"networks":{"eth0":{"rx_bytes":1024,"tx_bytes":2048}},"blkio_stats":{"io_service_bytes_recursive":[{"op":"Read","value":4096},{"op":"Write","value":8192}]},"Private":"STATS_SECRET"}),
            version: json!({"Version":"29.0.0","ApiVersion":"1.56","MinAPIVersion":"1.40"}),
            logs,
            requests: Vec::new(),
            log_reads: 0,
            overrides: HashMap::new(),
        }
    }
    fn reply(&mut self, uri: &str) -> Reply {
        self.requests.push(uri.into());
        if let Some(reply) = self.overrides.get(uri) {
            return reply.clone();
        }
        if uri == "/version" {
            return (StatusCode::OK, self.version.to_string().into_bytes());
        }
        let Some((_, route)) = uri
            .strip_prefix("/v1.")
            .and_then(|tail| tail.split_once('/'))
        else {
            return (StatusCode::BAD_REQUEST, b"bad API version".to_vec());
        };
        let path = format!("/{route}");
        if let Some(reply) = self.overrides.get(&path) {
            return reply.clone();
        }
        let value = if path == "/info" {
            Some(self.host.clone())
        } else if path.starts_with("/containers/json") {
            let all = path.ends_with("?all=1");
            Some(Value::Array(
                self.containers
                    .iter()
                    .filter(|c| all || c["State"]["Status"] == "running")
                    .map(|c| json!({"Id":c["Id"], "Names":[c["Name"]]}))
                    .collect(),
            ))
        } else if let Some(path) = path.strip_prefix("/containers/") {
            let (id, action) = path.split_once('/').unwrap();
            if let Some(c) = self.containers.iter().find(|c| c["Id"] == id) {
                if action == "json" {
                    Some(c.clone())
                } else if action == "stats?stream=false" {
                    Some(self.stats.clone())
                } else if action.starts_with("logs?") {
                    self.log_reads += 1;
                    return (StatusCode::OK, self.logs.clone());
                } else {
                    None
                }
            } else {
                None
            }
        } else if let Some(id) = path
            .strip_prefix("/images/")
            .and_then(|p| p.strip_suffix("/json"))
        {
            self.images.iter().find(|i| i["Id"] == id).cloned()
        } else {
            None
        };
        value
            .map(|v| (StatusCode::OK, v.to_string().into_bytes()))
            .unwrap_or((
                StatusCode::NOT_FOUND,
                b"{\"message\":\"DAEMON_SECRET\"}".to_vec(),
            ))
    }
}
struct Fixture {
    dir: std::path::PathBuf,
    mock: Arc<Mutex<Mock>>,
    server: tokio::task::JoinHandle<()>,
}
impl Fixture {
    async fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dash-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("uptime"), "90061.5 1234\n").unwrap();
        std::fs::write(
            dir.join("meminfo"),
            "MemTotal: 8388608 kB\nMemFree: 1048576 kB\nMemAvailable: 6291456 kB\nBuffers: 0 kB\nCached: 0 kB\nSwapCached: 0 kB\nActive: 0 kB\nInactive: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\nDirty: 0 kB\nWriteback: 0 kB\nMapped: 0 kB\nShmem: 0 kB\nSlab: 0 kB\nCommitLimit: 0 kB\nCommitted_AS: 0 kB\nVmallocTotal: 0 kB\nVmallocUsed: 0 kB\nVmallocChunk: 0 kB\n",
        )
        .unwrap();
        std::fs::write(dir.join("loadavg"), "1.20 0.80 0.40 2/300 1234\n").unwrap();
        let listener = UnixListener::bind(dir.join("docker.sock")).unwrap();
        let mock = Arc::new(Mutex::new(Mock::new()));
        let state = mock.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                        assert_eq!(request.method(), "GET");
                        let (status, body) =
                            state.lock().unwrap().reply(&request.uri().to_string());
                        async move {
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { dir, mock, server }
    }
    fn state(&self) -> AppState {
        let mut state = AppState::default();
        state.docker = Endpoint::Unix(self.dir.join("docker.sock"));
        state.proc_path = self.dir.clone();
        state.disk_path = self.dir.clone();
        state
    }
    fn app(&self) -> Router {
        app(self.state())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
async fn html(app: Router, uri: &str) -> (StatusCode, String) {
    html_for_host(app, uri, "localhost:8080").await
}
async fn html_for_host(app: Router, uri: &str, host: &str) -> (StatusCode, String) {
    let response = app
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", host)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}
async fn get(app: Router, uri: &str) -> (StatusCode, Value) {
    let (status, body) = html(app, uri).await;
    (status, serde_json::from_str(&body).unwrap())
}
fn link(body: &str, label: &str) -> String {
    body.split("href=\"")
        .find_map(|part| {
            let (url, rest) = part.split_once('"')?;
            rest.starts_with(&format!(">{label}</a>"))
                .then(|| url.replace("&#38;", "&"))
        })
        .unwrap()
}
fn diagnostic_records() -> Value {
    serde_json::json!([{
        "Id":"aaaaaaaaaaaa", "Name":"/web", "Image":"sha256:abc123", "Created":"2026-01-01T00:00:00Z", "RestartCount":7,
        "Config":{"Image":"web:latest", "Env":["API_KEY=ENV_SECRET", "DATABASE_URL=postgres://user:DB_PASSWORD@db/app", "PUBLIC_VALUE=UNEXPOSED_ENV"], "Cmd":["COMMAND_SECRET"], "Labels":{"key":"LABEL_SECRET"}, "Healthcheck":{"Test":["HEALTH_COMMAND_SECRET"]}, "ExposedPorts":{"80/tcp":{},"53/udp":{}}},
        "State":{"Status":"running","StartedAt":"2026-01-01T00:00:00Z","OOMKilled":true,"Error":"startup failed ENV_SECRET", "Health":{"Status":"unhealthy", "FailingStreak":3, "Log":[{"Output":"HEALTH_OUTPUT_SECRET"}]}},
        "HostConfig":{"NetworkMode":"bridge", "PortBindings":{"80/tcp":[{"HostIp":"127.0.0.1","HostPort":"8080"}],"443/tcp":[{"HostIp":"::","HostPort":"8443"}]}, "RestartPolicy":{"Name":"on-failure","MaximumRetryCount":5}, "Memory":536870912, "NanoCpus":1500000000, "CpuQuota":0,"CpuPeriod":0,"PidsLimit":100,"LogConfig":{"Type":"json-file","Config":{"private":"LOG_OPTIONS_SECRET"}}, "Binds":["MOUNT_PATH_SECRET"]},
        "NetworkSettings":{"Ports":{"80/tcp":[{"HostIp":"127.0.0.1","HostPort":"8080","Unexpected":"PORT_SECRET"}], "53/udp":null}, "Networks":{"frontend":{"IPAddress":"172.18.0.2","GlobalIPv6Address":"fd00::2","Unexpected":"NETWORK_SECRET"}}},
        "Mounts":[{"Source":"MOUNT_PATH_SECRET"}]
    }])
}

#[tokio::test]
async fn overview_includes_all_states_and_missing_images() {
    let f = Fixture::new().await;
    {
        let mut mock = f.mock.lock().unwrap();
        let mut created = mock.containers[0].clone();
        created["Id"] = json!("bbbbbbbbbbbb");
        created["Name"] = json!("/created");
        created["Image"] = json!("sha256:deadbeef");
        created["State"] = json!({"Status":"created","StartedAt":"0001-01-01T00:00:00Z","FinishedAt":"0001-01-01T00:00:00Z","ExitCode":0});
        let mut exited = created.clone();
        exited["Id"] = json!("cccccccccccc");
        exited["Name"] = json!("/exited");
        exited["State"] = json!({"Status":"exited","StartedAt":"2025-01-01T00:00:00Z","FinishedAt":"2025-01-01T00:00:05Z","ExitCode":2});
        mock.containers.extend([created, exited]);
    }
    let (status, data) = get(f.app(), "/api/overview").await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["docker_version"], "29.0.0");
    assert_eq!(data["host_uptime_seconds"], 90061.5);
    let containers = data["containers"].as_array().unwrap();
    assert_eq!(containers.len(), 3);
    let created = &containers[0];
    assert_eq!(created["status"], "created");
    for field in [
        "started_at",
        "finished_at",
        "exit_code",
        "uptime_seconds",
        "image_created_at",
    ] {
        assert!(created[field].is_null(), "{field}");
    }
    let exited = &containers[1];
    assert_eq!(exited["exit_code"], 2);
    assert!(exited["uptime_seconds"].is_null());
    assert_eq!(exited["finished_at"], "2025-01-01T00:00:05Z");
    assert_eq!(containers[2]["image_created_at"], "2025-12-01T12:30:00Z");
    let (status, body) = html(f.app(), "/").await;
    assert_eq!(status, StatusCode::OK);
    for text in [
        "Containers (3)",
        "Not running",
        "exit 2",
        "2025-12-01T12:30:00Z",
        "href=\"/containers/bbbbbbbbbbbb\"",
    ] {
        assert!(body.contains(text), "{text}");
    }
    assert!(!body.contains("Health failures"));
    assert!(!body.contains("Memory limit"));
    assert!(!body.contains("Kernel"));
    let (_, created) = html(f.app(), "/containers/bbbbbbbbbbbb").await;
    assert!(created.contains("Never started"));
    let (_, exited) = html(f.app(), "/containers/cccccccccccc").await;
    assert!(exited.contains("Exit code</dt><dd>2"));
    assert!(exited.contains("2025-01-01T00:00:05Z"));
    assert!(!body.contains("0001-01-01"));
    assert!(!body.contains("<script"));
    assert!(!body.contains("<input"));
    f.mock.lock().unwrap().containers.clear();
    assert!(html(f.app(), "/").await.1.contains("No containers."));
}
#[tokio::test]
async fn diagnostic_allowlist_excludes_sensitive_fields() {
    let f = Fixture::new().await;
    let (status, data) = get(f.app(), "/api/overview").await;
    assert_eq!(status, StatusCode::OK, "{data}");
    let c = &data["containers"][0];
    assert_eq!(c["restart_count"], 7);
    assert_eq!(c["health_status"], "unhealthy");
    assert_eq!(c["oom_killed"], true);
    assert_eq!(c["health_failing_streak"], 3);
    assert_eq!(c["memory_limit_bytes"], 536870912);
    assert_eq!(c["nano_cpus"], 1500000000u64);
    assert_eq!(c["state_error"], "startup failed [REDACTED]");
    assert_eq!(data["host"]["cpus"], 4);
    assert_eq!(data["host"]["memory_used_bytes"], 2147483648u64);
    assert_eq!(data["host"]["load_average"], json!([1.2, 0.8, 0.4]));
    let disk_total = data["host"]["disk_total_bytes"].as_u64().unwrap();
    assert!(disk_total > 0);
    assert!(data["host"]["disk_used_bytes"].as_u64().unwrap() <= disk_total);
    assert!(data["host"]["disk_available_bytes"].as_u64().unwrap() <= disk_total);
    assert_eq!(c["ports"][0]["container_port"], "443/tcp");
    assert_eq!(c["ports"][0]["published"], json!([]));
    assert_eq!(c["ports"][2]["published"][0]["host_ip"], "127.0.0.1");
    assert_eq!(c["networks"][0]["ipv4_address"], "172.18.0.2");
    let (_, detail) = get(f.app(), "/api/containers/aaaaaaaaaaaa").await;
    for key in [
        "id",
        "ports",
        "state_error",
        "restart_count",
        "image_created_at",
    ] {
        assert_eq!(detail[key], c[key]);
    }
    let (_, body) = html(f.app(), "/containers/aaaaaaaaaaaa").await;
    for expected in [
        "unhealthy",
        "127.0.0.1",
        "8080",
        "8443",
        "not currently published",
        "exposed only",
        "172.18.0.2",
        "512.0 MiB",
        "1.5 CPUs",
        "[REDACTED]",
    ] {
        assert!(body.contains(expected), "{expected}");
    }
    for secret in [
        "ENV_SECRET",
        "DB_PASSWORD",
        "UNEXPOSED_ENV",
        "COMMAND_SECRET",
        "LABEL_SECRET",
        "HEALTH_COMMAND_SECRET",
        "HEALTH_OUTPUT_SECRET",
        "LOG_OPTIONS_SECRET",
        "MOUNT_PATH_SECRET",
        "PORT_SECRET",
        "NETWORK_SECRET",
        "HOST_SECRET",
    ] {
        assert!(!data.to_string().contains(secret), "JSON exposed {secret}");
        assert!(
            !detail.to_string().contains(secret),
            "Detail JSON exposed {secret}"
        );
        assert!(!body.contains(secret), "HTML exposed {secret}");
    }
}
#[tokio::test]
async fn multiplexed_logs_are_redacted_before_snapshot_pagination() {
    let f = Fixture::new().await;
    let app = f.app();
    let (status, first) = get(app.clone(), "/api/containers/aaaaaaaaaaaa/logs").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["name"], "web");
    assert_eq!(first["lines"].as_array().unwrap().len(), 100);
    assert_eq!(first["has_older"], true);
    assert!(!first.to_string().contains("ENV_SECRET"));
    assert!(first.to_string().contains("[REDACTED]"));
    let until = first["until"].as_str().unwrap();
    let (_, second) = get(
        app.clone(),
        &format!("/api/containers/aaaaaaaaaaaa/logs?page=1&until={until}"),
    )
    .await;
    let (_, third) = get(
        app.clone(),
        &format!("/api/containers/aaaaaaaaaaaa/logs?page=2&until={until}"),
    )
    .await;
    assert_eq!(second["lines"].as_array().unwrap().len(), 100);
    assert_eq!(third["lines"].as_array().unwrap().len(), 51);
    assert_eq!(third["has_older"], false);
    let mut all = third["lines"].as_array().unwrap().clone();
    all.extend(second["lines"].as_array().unwrap().clone());
    all.extend(first["lines"].as_array().unwrap().clone());
    let unique: std::collections::HashSet<_> = all.iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(unique.len(), 251);
    f.mock.lock().unwrap().containers.clear(); // Cached pages don't re-inspect or re-read logs.
    let (status, body) = html(
        app.clone(),
        &format!("/containers/aaaaaaaaaaaa/logs?page=1&until={until}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("[REDACTED]"));
    assert!(!body.contains("ENV_SECRET"));
    assert!(body.contains("<h2>Logs: web</h2>"));
    assert_eq!(link(&body, "web"), "/containers/aaaaaaaaaaaa");
    assert_eq!(
        get(app.clone(), &link(&body, "This page as JSON")).await.1["page"],
        1
    );
    assert!(link(&body, "Older").contains("page=2"));
    assert!(link(&body, "Newer").contains("page=0"));
    assert_eq!(f.mock.lock().unwrap().log_reads, 1);
    let (status, body) = html(app, "/containers/aaaaaaaaaaaa/logs?until=expired").await;
    assert_eq!(status, StatusCode::GONE);
    assert!(body.contains("Log snapshot expired"));
    assert!(body.contains(">Latest</a>"));
}
#[tokio::test]
async fn tty_and_split_utf8_logs_are_supported_and_html_is_escaped() {
    let f = Fixture::new().await;
    {
        let mut mock = f.mock.lock().unwrap();
        mock.containers[0]["Config"]["Tty"] = json!(true);
        mock.logs = b"2026-01-01T00:00:00Z <script>alert(1)</script> ENV_SECRET\n".to_vec();
    }
    let (status, body) = html(f.app(), "/containers/aaaaaaaaaaaa/logs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("&#60;script&#62;"));
    assert!(!body.contains("<script>"));
    assert!(!body.contains("ENV_SECRET"));
    {
        let mut mock = f.mock.lock().unwrap();
        mock.containers[0]["Config"]["Tty"] = json!(false);
        mock.logs = frame(1, &[0xe2]);
        mock.logs.extend(frame(1, &[0x82, 0xac, b'\n']));
    }
    assert_eq!(
        get(f.app(), "/api/containers/aaaaaaaaaaaa/logs").await.1["lines"][0],
        "€"
    );
    f.mock.lock().unwrap().logs = vec![1, 0, 0, 0, 0, 0, 0, 9, b'x'];
    assert_eq!(
        get(f.app(), "/api/containers/aaaaaaaaaaaa/logs").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
#[tokio::test]
async fn minimal_home_links_to_focused_details_and_logs() {
    let f = Fixture::new().await;
    let app = f.app();
    let (_, home) = html(app.clone(), "/").await;
    assert!(home.contains("<title>docker-dash - test-host</title>"));
    assert!(home.contains("<dd>1.20, 0.80, 0.40 (per CPU: 0.30, 0.20, 0.10)</dd>"));
    assert!(home.contains("<dd>2.0 GiB / 8.0 GiB (25.0%)</dd>"));
    assert!(home.contains("<dt>Disk used</dt><dd>"));
    let uri = link(&home, "web");
    assert_eq!(uri, "/containers/aaaaaaaaaaaa");
    assert!(!home.contains("<h3>Diagnostics"));
    assert!(!home.contains("state_error"));
    f.mock.lock().unwrap().requests.clear();
    let (status, details) = html(app.clone(), &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert!(details.contains("<h3>Diagnostics"));
    let (status, data) = get(app.clone(), &link(&details, "Container JSON")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["restart_count"], 7);
    assert!(
        !f.mock
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|path| path.contains("/containers/json"))
    );
    assert_eq!(
        html(app.clone(), &link(&details, "Logs")).await.0,
        StatusCode::OK
    );
    assert_eq!(
        get(app.clone(), "/api/containers/--help").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        html(app, "/containers/bbbbbbbbbbbb").await.0,
        StatusCode::NOT_FOUND
    );
}
#[tokio::test]
async fn usage_calculations_are_bounded_and_allowlisted() {
    let f = Fixture::new().await;
    let (status, data) = get(f.app(), "/api/usage").await;
    assert_eq!(status, StatusCode::OK, "{data}");
    let c = &data["containers"][0];
    assert_eq!(c["cpu_percent"], 4.0);
    assert_eq!(c["memory_usage_bytes"], 33554432);
    assert_eq!(c["memory_percent"], 3.125);
    assert_eq!(c["pids"], 3);
    assert_eq!(c["network_rx_bytes"], 1024);
    assert_eq!(c["block_write_bytes"], 8192);
    assert!(!data.to_string().contains("STATS_SECRET"));
    let (_, body) = html(f.app(), "/usage").await;
    for expected in [
        "32.0 MiB / 1.0 GiB",
        "3.12%",
        "1.0 KiB / 2.0 KiB",
        "4.0 KiB / 8.0 KiB",
    ] {
        assert!(body.contains(expected), "{expected}");
    }
    assert!(link(&body, "web").starts_with("/containers/aaaaaaaaaaaa"));
    f.mock.lock().unwrap().stats = json!({"cpu_stats":{"cpu_usage":{"total_usage":0},"system_cpu_usage":0,"online_cpus":0},"precpu_stats":{"cpu_usage":{"total_usage":1},"system_cpu_usage":1},"memory_stats":{"usage":1,"limit":0,"stats":{"inactive_file":10}}});
    let (_, data) = get(f.app(), "/api/usage").await;
    assert!(data["containers"][0]["cpu_percent"].is_null());
    assert!(data["containers"][0]["memory_percent"].is_null());
    f.mock.lock().unwrap().containers.clear();
    assert_eq!(get(f.app(), "/api/usage").await.1["containers"], json!([]));
}
#[tokio::test]
async fn api_errors_limits_and_invalid_queries_do_not_leak_daemon_bodies() {
    let f = Fixture::new().await;
    for uri in [
        "/api/containers/--help/logs",
        "/api/containers/aaaaaaaaaaaa/logs?page=100",
        "/api/containers/aaaaaaaaaaaa/logs?page=1",
    ] {
        assert_eq!(get(f.app(), uri).await.0, StatusCode::BAD_REQUEST);
    }
    f.mock.lock().unwrap().overrides.insert(
        "/info".into(),
        (StatusCode::INTERNAL_SERVER_ERROR, b"DAEMON_SECRET".to_vec()),
    );
    let (status, data) = get(f.app(), "/api/overview").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!data.to_string().contains("DAEMON_SECRET"));
    f.mock.lock().unwrap().overrides.remove("/info");
    let mut state = f.state();
    state.docker = Endpoint::Unix(f.dir.join("missing.sock"));
    assert_eq!(
        get(app(state), "/api/overview").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
#[tokio::test]
async fn version_negotiation_and_html_headers_work() {
    let f = Fixture::new().await;
    f.mock.lock().unwrap().version["ApiVersion"] = json!("1.43");
    let app = f.app();
    for path in ["/", "/style.css"] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("default-src 'none'")
        );
    }
    {
        let mock = f.mock.lock().unwrap();
        assert!(mock.requests.iter().any(|p| p.starts_with("/v1.43/")));
        assert_eq!(
            mock.requests
                .iter()
                .filter(|p| p.as_str() == "/version")
                .count(),
            1
        );
    }
    f.mock.lock().unwrap().version = json!({"ApiVersion":"1.70","MinAPIVersion":"1.60"});
    assert_eq!(
        get(f.app(), "/api/overview").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
#[tokio::test]
async fn large_logs_keep_the_newest_lines_within_limits() {
    let f = Fixture::new().await;
    let padding = "x".repeat(1000);
    {
        let mut mock = f.mock.lock().unwrap();
        mock.logs.clear();
        for i in 0..12_000 {
            mock.logs.extend(frame(
                1,
                format!("2026-01-01T00:00:00.{i:09}Z line {i} {padding}\n").as_bytes(),
            ));
        }
        mock.logs.extend(frame(
            2,
            format!(
                "2026-01-01T00:00:01.000000000Z long {}\n",
                "y".repeat(40_000)
            )
            .as_bytes(),
        ));
    }
    let app = f.app();
    let (status, first) = get(app.clone(), "/api/containers/aaaaaaaaaaaa/logs").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let lines = first["lines"].as_array().unwrap();
    let last = lines.last().unwrap().as_str().unwrap();
    assert!(last.starts_with("2026-01-01T00:00:01.000000000Z long yyy"));
    assert!(last.ends_with("[line truncated]"));
    assert!(last.len() < 17 * 1024);
    assert!(lines[98].as_str().unwrap().contains("line 11999 "));
    let until = first["until"].as_str().unwrap();
    let mut page = 0;
    let oldest = loop {
        let uri = format!("/api/containers/aaaaaaaaaaaa/logs?page={page}&until={until}");
        let (status, data) = get(app.clone(), &uri).await;
        assert_eq!(status, StatusCode::OK, "{data}");
        if data["has_older"] == false {
            break data;
        }
        page += 1;
    };
    // About 8 MiB of 1 KiB lines are kept, fewer than the 10,000 line limit.
    assert!((75..=80).contains(&page), "{page}");
    assert_eq!(oldest["history_limit_reached"], true);
    let (_, body) = html(
        app,
        &format!("/containers/aaaaaaaaaaaa/logs?page={page}&until={until}"),
    )
    .await;
    assert!(body.contains("Older output was left out"));
}
#[tokio::test]
async fn logs_since_is_passed_to_docker_and_kept_in_links() {
    let f = Fixture::new().await;
    let (status, data) = get(
        f.app(),
        "/api/containers/aaaaaaaaaaaa/logs?since=2026-01-01T01:00:00%2B01:00",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    assert_eq!(data["since"], "2026-01-01T00:00:00.000000000Z");
    assert!(
        f.mock
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|path| path.contains("/logs?") && path.ends_with("&since=1767225600.000000000"))
    );
    let (status, body) = html(f.app(), "/containers/aaaaaaaaaaaa/logs?since=15m").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("value=\"15m\""));
    assert!(link(&body, "Latest").ends_with("/logs?since=15m"));
    assert!(link(&body, "Older").ends_with("&since=15m"));
    assert_eq!(
        html(f.app(), "/containers/aaaaaaaaaaaa/logs?since=")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        get(f.app(), "/api/containers/aaaaaaaaaaaa/logs?since=soon")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}
#[tokio::test]
async fn unexpected_host_headers_are_rejected() {
    let f = Fixture::new().await;
    let (status, body) = html_for_host(f.app(), "/", "attacker.example").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!body.contains("test-host"));
    assert_eq!(
        html_for_host(f.app(), "/", "server.tail1234.ts.net")
            .await
            .0,
        StatusCode::OK
    );
    let mut state = f.state();
    state.allowed_hosts = vec!["dash.example.com".into()];
    assert_eq!(
        html_for_host(app(state), "/api/overview", "dash.example.com:443")
            .await
            .0,
        StatusCode::OK
    );
}
