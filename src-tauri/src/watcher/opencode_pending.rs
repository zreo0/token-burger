use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::Url;
use serde::{de::DeserializeOwned, Deserialize};

use super::BehaviorRuntime;
use crate::behavior::{AgentBehaviorEvent, AgentBehaviorKind};

const REGISTRATION_LIMIT: u64 = 16 * 1024;
const RESPONSE_LIMIT: u64 = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(750);

/// 上游注册文件的服务实例标识，不含密码
#[derive(Deserialize, PartialEq, Eq)]
struct ServiceIdentity {
    id: Option<String>,
    version: Option<String>,
    url: String,
    pid: u32,
}

/// 本地服务注册文件，不实现 Debug 避免误输出密码
#[derive(Deserialize, PartialEq, Eq)]
struct Registration {
    #[serde(flatten)]
    identity: ServiceIdentity,
    password: Option<String>,
}

/// 健康检查回包中用于识别服务实例的字段
#[derive(Deserialize)]
struct ServerInfo {
    version: String,
    pid: u32,
}

/// 只从 API 回包读取 data，忽略路径以外的上下文和正文
#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

/// 活跃会话所在工作目录
#[derive(Deserialize)]
struct SessionInfo {
    location: Location,
}

/// 待处理列表同时返回实际查询的位置
#[derive(Deserialize)]
struct LocationRequests {
    location: Location,
    data: Vec<Request>,
}

#[derive(Deserialize)]
struct Location {
    directory: String,
}

/// 仅保留提醒生命周期所需的请求标识
#[derive(Clone, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Request {
    #[serde(rename = "sessionID")]
    session_id: String,
    id: String,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RequestKind {
    Permission,
    Form,
}

/// 按实际目录和类型保存最后成功的非空列表
#[derive(Clone, Default)]
struct Snapshot {
    lists: BTreeMap<(String, RequestKind), BTreeSet<Request>>,
}

impl Snapshot {
    /**
     * 对同一请求去重，避免目录别名或独立列表造成重复事件
     */
    fn requests(&self) -> BTreeSet<(RequestKind, &Request)> {
        self.lists
            .iter()
            .flat_map(|((_, kind), requests)| requests.iter().map(move |request| (*kind, request)))
            .collect()
    }

    /**
     * 用成功响应替换该位置和类型的快照，成功的空列表移除旧结果
     */
    fn record(&mut self, key: (String, RequestKind), requests: Vec<Request>) {
        if requests.is_empty() {
            self.lists.remove(&key);
        } else {
            self.lists.insert(key, requests.into_iter().collect());
        }
    }
}

/// 上次已交给分发器的服务实例和快照
#[derive(Default)]
struct Pending {
    identity: Option<ServiceIdentity>,
    snapshot: Snapshot,
}

impl Pending {
    /**
     * 比较新旧快照，先撤销消失的请求，再发布新增请求
     * 实例变更时不复用旧实例的请求 ID
     */
    fn replace(
        &mut self,
        identity: Option<ServiceIdentity>,
        snapshot: Snapshot,
    ) -> Vec<AgentBehaviorEvent> {
        let replaced = self.identity != identity;
        let mut events = Vec::new();
        let previous = self.snapshot.requests();
        let current = snapshot.requests();
        for item in &previous {
            if replaced || !current.contains(item) {
                events.push(item.0.event(item.1, true));
            }
        }
        for item in &current {
            if replaced || !previous.contains(item) {
                events.push(item.0.event(item.1, false));
            }
        }
        self.identity = identity;
        self.snapshot = snapshot;
        events
    }

    /**
     * 刷新同一服务的快照，仅在明确撤销注册或实例已替换时清理旧状态
     */
    fn poll(
        &mut self,
        path: &Path,
        client: &Client,
        allowed: &impl Fn() -> bool,
    ) -> Vec<AgentBehaviorEvent> {
        let registration = match read_registration(path) {
            Ok(registration) => registration,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.replace(None, Snapshot::default());
            }
            Err(_) => return Vec::new(),
        };
        let same_instance = self.identity.as_ref() == Some(&registration.identity);
        let empty = Snapshot::default();
        let previous = if same_instance {
            &self.snapshot
        } else {
            &empty
        };
        let result = match loopback_origin(&registration.identity.url) {
            Some(origin) => Service {
                client,
                origin,
                registration: &registration,
            }
            .snapshot(previous, allowed),
            None => Scan::Unavailable,
        };
        if !allowed() {
            return Vec::new();
        }

        // 注册可能在轮询中换代；读失败不证明原实例已经退出
        match read_registration(path) {
            Ok(latest) if latest == registration => {}
            Ok(latest) if self.identity.as_ref() != Some(&latest.identity) => {
                return self.replace(None, Snapshot::default());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.replace(None, Snapshot::default());
            }
            _ => return Vec::new(),
        }
        match result {
            Scan::Current(snapshot) => self.replace(Some(registration.identity), snapshot),
            Scan::Replaced => self.replace(None, Snapshot::default()),
            Scan::Unavailable if !same_instance => self.replace(None, Snapshot::default()),
            Scan::Unavailable => Vec::new(),
        }
    }
}

/// 已发布的 V2 API 有两套路由，注册和回包身份字段一致
#[derive(Clone, Copy)]
enum Protocol {
    V20,
    Current,
}

impl Protocol {
    /**
     * 返回验证服务实例的只读路由
     */
    fn identity_route(self) -> &'static [&'static str] {
        match self {
            Self::V20 => &["api", "health"],
            Self::Current => &["api", "info"],
        }
    }
}

impl RequestKind {
    /**
     * 返回对应的待处理列表路由
     */
    fn route(self, protocol: Protocol) -> &'static [&'static str] {
        match (self, protocol) {
            (Self::Permission, _) => &["api", "permission", "request"],
            (Self::Form, Protocol::V20) => &["api", "form", "request"],
            (Self::Form, Protocol::Current) => &["api", "form"],
        }
    }

    /**
     * 根据请求标识生成提示或撤销事件，不传递请求正文
     */
    fn event(self, request: &Request, resolved: bool) -> AgentBehaviorEvent {
        use AgentBehaviorKind::*;
        let (kind, summary) = match (self, resolved) {
            (Self::Permission, false) => {
                (PermissionRequested, "OpenCode is waiting for permission")
            }
            (Self::Form, false) => (QuestionRequested, "OpenCode is waiting for an answer"),
            (Self::Permission, true) => (
                PermissionResolved,
                "OpenCode permission is no longer pending",
            ),
            (Self::Form, true) => (QuestionResolved, "OpenCode form is no longer pending"),
        };
        AgentBehaviorEvent::new(
            "opencode",
            &request.session_id,
            kind,
            chrono::Utc::now().to_rfc3339(),
            None,
            Some(request.id.clone()),
            summary,
        )
    }
}

/**
 * 返回主通道的 OpenCode V2 服务注册路径
 */
fn registration_path() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| dirs::home_dir().map(|home| home.join(".local").join("state")))?;
    Some(state.join("opencode").join("service.json"))
}

/**
 * 读取有大小上限的 JSON，读失败或格式异常都不产生日志
 */
fn read_json<T: DeserializeOwned>(reader: impl Read, limit: u64) -> Option<T> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/**
 * 只读打开注册文件，拒绝非普通文件与无效 PID
 */
fn read_registration(path: &Path) -> io::Result<Registration> {
    let invalid = io::ErrorKind::InvalidData;
    if !fs::metadata(path)?.is_file() {
        return Err(invalid.into());
    }
    let registration: Registration =
        read_json(File::open(path)?, REGISTRATION_LIMIT).ok_or(invalid)?;
    if registration.identity.pid == 0 {
        return Err(invalid.into());
    }
    Ok(registration)
}

/**
 * 只接受服务注册中的字面 loopback HTTP origin，不解析主机名
 */
fn loopback_origin(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let ip = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .parse::<IpAddr>()
        .ok()?;
    (ip.is_loopback()
        && url.scheme() == "http"
        && url.port() != Some(0)
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

/// 持有已验证的本地 origin 和当前请求所需的短生命周期凭据
struct Service<'a> {
    client: &'a Client,
    origin: Url,
    registration: &'a Registration,
}

/// 区分不可确认的断连和已验证的实例变更
enum Scan {
    Unavailable,
    Replaced,
    Current(Snapshot),
}

impl Service<'_> {
    /**
     * 从已验证的 origin 发起只读 GET，每个请求前检查提醒开关和停止标志
     */
    fn get<T: DeserializeOwned>(
        &self,
        route: &[&str],
        directory: Option<&str>,
        allowed: &impl Fn() -> bool,
    ) -> Option<T> {
        let mut url = self.origin.clone();
        url.path_segments_mut()
            .ok()?
            .clear()
            .extend(route.iter().copied());
        if let Some(directory) = directory {
            url.query_pairs_mut()
                .append_pair("location[directory]", directory);
        }
        let mut request = self.client.get(url).timeout(REQUEST_TIMEOUT);
        if let Some(password) = &self.registration.password {
            request = request.basic_auth("opencode", Some(password));
        }
        if !allowed() {
            return None;
        }
        let response = request.send().ok()?;
        if !response.status().is_success() {
            return None;
        }
        read_json(response, RESPONSE_LIMIT)
    }

    /**
     * 核对已注册服务，聚合默认位置、活跃会话目录和仍有待处理请求的目录
     */
    fn snapshot(&self, previous: &Snapshot, allowed: &impl Fn() -> bool) -> Scan {
        let identity = &self.registration.identity;
        let probe = |protocol: Protocol| {
            self.get::<ServerInfo>(protocol.identity_route(), None, allowed)
                .map(|info| (protocol, info))
        };
        let probed = match identity.version.as_deref() {
            Some(version) if version.starts_with("2.0.") => probe(Protocol::V20),
            Some(_) => probe(Protocol::Current),
            None => probe(Protocol::Current).or_else(|| probe(Protocol::V20)),
        };
        let Some((protocol, info)) = probed else {
            return Scan::Unavailable;
        };
        if info.pid != identity.pid
            || identity
                .version
                .as_deref()
                .is_some_and(|version| version != info.version.as_str())
        {
            return Scan::Replaced;
        }

        // active 仅用于发现新目录，失败时仍对账所有已知待处理目录
        let mut directories: BTreeSet<_> = previous
            .lists
            .keys()
            .map(|(directory, _)| directory.clone())
            .collect();
        if let Some(active) = self.get::<Data<HashMap<String, serde::de::IgnoredAny>>>(
            &["api", "session", "active"],
            None,
            allowed,
        ) {
            for id in active.data.keys() {
                if !allowed() {
                    return Scan::Unavailable;
                }
                let session = self.get::<Data<SessionInfo>>(&["api", "session", id], None, allowed);
                if let Some(session) = session {
                    let directory = session.data.location.directory;
                    if Path::new(&directory).is_absolute() {
                        directories.insert(directory);
                    }
                }
            }
        }

        let mut result = previous.clone();
        let mut checked = BTreeSet::new();
        for directory in
            std::iter::once(None).chain(directories.iter().map(|dir| Some(dir.as_str())))
        {
            if !allowed() {
                return Scan::Unavailable;
            }
            for kind in [RequestKind::Permission, RequestKind::Form] {
                if directory.is_some_and(|dir| checked.contains(&(dir.to_owned(), kind))) {
                    continue;
                }
                // 每个位置和类型独立确认；失败不能被当作成功的空列表
                let Some(response) =
                    self.get::<LocationRequests>(kind.route(protocol), directory, allowed)
                else {
                    continue;
                };
                if !Path::new(&response.location.directory).is_absolute()
                    || response
                        .data
                        .iter()
                        .any(|request| request.id.is_empty() || request.session_id.is_empty())
                {
                    continue;
                }
                let key = (response.location.directory, kind);
                checked.insert(key.clone());
                result.record(key, response.data);
            }
        }
        Scan::Current(result)
    }
}

/**
 * 创建仅供本地轮询使用的客户端，禁止代理和重定向
 */
fn local_client() -> reqwest::Result<Client> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(250))
        .build()
}

/**
 * 运行独立的 OpenCode V2 待处理请求轮询，不启动服务或接触统计数据库
 */
pub(super) fn run(stop: Arc<AtomicBool>, runtime: BehaviorRuntime, poll_secs: u64) {
    let Some(path) = registration_path() else {
        return;
    };
    let Ok(client) = local_client() else {
        return;
    };
    let interval = Duration::from_secs(poll_secs.max(1));
    let mut generation = None;
    let mut pending = Pending::default();

    while !stop.load(Ordering::Relaxed) {
        let enabled_since = runtime.enabled_since();
        if generation != enabled_since {
            // 关提醒时分发器已清空，不跨开关保留旧快照
            pending = Pending::default();
            generation = enabled_since;
        }
        if enabled_since.is_some() {
            let allowed =
                || !stop.load(Ordering::Relaxed) && runtime.enabled_since() == enabled_since;
            for event in pending.poll(&path, &client, &allowed) {
                if runtime.enabled_since() != enabled_since {
                    break;
                }
                // 快照已更新，停止时仍需分发旧提示的撤销
                if stop.load(Ordering::Relaxed)
                    && matches!(
                        event.kind,
                        AgentBehaviorKind::PermissionRequested
                            | AgentBehaviorKind::QuestionRequested
                    )
                {
                    continue;
                }
                runtime.dispatcher.handle_event(event);
            }
        }

        let started = Instant::now();
        while !stop.load(Ordering::Relaxed) && runtime.enabled_since() == enabled_since {
            let remaining = interval.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(200)));
        }
    }

    // Watcher 重启或移除 Agent 时只撤销本轮询发布的提示
    if generation.is_some() && runtime.enabled_since() == generation {
        for event in pending.replace(None, Snapshot::default()) {
            runtime.dispatcher.handle_event(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /**
     * 验证认证只面向无嵌入凭据、无额外路径的字面 loopback HTTP origin
     */
    #[test]
    fn accepts_only_literal_loopback_origin() {
        for url in ["http://127.0.0.1:49374", "http://[::1]:49374"] {
            assert!(loopback_origin(url).is_some(), "{url}");
        }
        for url in [
            "http://localhost:49374",
            "http://127.0.0.1.example:49374",
            "http://0.0.0.0:49374",
            "http://[::]:49374",
            "http://127.0.0.1:0",
            "http://127.0.0.1:49374@outside.example",
            "http://user:password@127.0.0.1:49374",
            "http://127.0.0.1:49374/other",
            "http://127.0.0.1:49374/?query=1",
            "http://127.0.0.1:49374/#fragment",
        ] {
            assert!(loopback_origin(url).is_none(), "{url}");
        }
    }

    /**
     * 验证主通道注册字段、列表包装及请求正文忽略规则
     */
    #[test]
    fn parses_registration_and_wrapped_requests() {
        let registration: Registration = read_json(
            br#"{"id":"server-1","version":"2.5.1","url":"http://127.0.0.1:49374","pid":42,"password":"fixture"}"#
                .as_slice(),
            REGISTRATION_LIMIT,
        )
        .unwrap();
        assert_eq!(registration.identity.pid, 42);
        assert_eq!(registration.password.as_deref(), Some("fixture"));

        let body = br#"{"location":{"directory":"/workspace"},"data":[{"id":"req-1","sessionID":"ses_1","fields":[{"content":"do not show"}]}]}"#;
        let parsed: LocationRequests = read_json(body.as_slice(), RESPONSE_LIMIT).unwrap();
        assert_eq!(parsed.location.directory, "/workspace");
        assert_eq!(parsed.data[0].id, "req-1");
        assert_eq!(parsed.data[0].session_id, "ses_1");
        assert!(read_json::<LocationRequests>(b"[]".as_slice(), RESPONSE_LIMIT).is_none());
        assert!(read_json::<LocationRequests>(body.as_slice(), 8).is_none());
    }

    /**
     * 构造测试服务实例标识
     */
    fn identity(pid: u32) -> Option<ServiceIdentity> {
        Some(ServiceIdentity {
            id: Some(format!("server-{pid}")),
            version: Some("2.3.2".into()),
            url: "http://127.0.0.1:49374".into(),
            pid,
        })
    }

    /**
     * 构造单个会话的快照，让两类请求共享 ID 以检验分离
     */
    fn snapshot(kinds: &[RequestKind]) -> Snapshot {
        Snapshot {
            lists: kinds
                .iter()
                .map(|&kind| {
                    (
                        ("/workspace".into(), kind),
                        BTreeSet::from([Request {
                            session_id: "ses_1".into(),
                            id: "req-1".into(),
                        }]),
                    )
                })
                .collect(),
        }
    }

    /**
     * 相同快照不重发，两种请求分别撤销，断线后只发布最新活跃快照
     */
    #[test]
    fn only_emits_changes_and_resynchronizes_after_disconnect() {
        use AgentBehaviorKind::*;
        use RequestKind::{Form, Permission};

        let mut pending = Pending::default();
        let requested = pending.replace(identity(10), snapshot(&[Permission, Form]));
        assert_eq!(requested.len(), 2);
        assert_eq!(requested[0].kind, PermissionRequested);
        assert_eq!(requested[0].summary, "OpenCode is waiting for permission");
        assert_eq!(requested[1].kind, QuestionRequested);
        assert_eq!(requested[1].summary, "OpenCode is waiting for an answer");
        for event in requested {
            assert_eq!(event.session_id, "ses_1");
            assert_eq!(event.call_id.as_deref(), Some("req-1"));
            assert_eq!(event.turn_id, None);
        }
        assert!(pending
            .replace(identity(10), snapshot(&[Permission, Form]))
            .is_empty());

        let resolved = pending.replace(identity(10), snapshot(&[Form]));
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].kind, PermissionResolved);

        let disconnected = pending.replace(None, Snapshot::default());
        assert_eq!(disconnected.len(), 1);
        assert_eq!(disconnected[0].kind, QuestionResolved);
        assert!(pending.replace(None, Snapshot::default()).is_empty());

        let reconnected = pending.replace(identity(10), snapshot(&[Form]));
        assert_eq!(reconnected.len(), 1);
        assert_eq!(reconnected[0].kind, QuestionRequested);
    }

    /**
     * 同地址的新进程即使复用请求 ID，也要先清理旧提醒再发布
     */
    #[test]
    fn replacing_service_does_not_reuse_pending_identity() {
        let mut pending = Pending::default();
        pending.replace(identity(10), snapshot(&[RequestKind::Form]));
        let events = pending.replace(identity(11), snapshot(&[RequestKind::Form]));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, AgentBehaviorKind::QuestionResolved);
        assert_eq!(events[1].kind, AgentBehaviorKind::QuestionRequested);
    }

    /**
     * 在随机 loopback 端口验证每个只读请求的路径和模拟凭据
     */
    fn mock_gets(listener: TcpListener, exchanges: Vec<(String, u16, String)>) {
        listener.set_nonblocking(true).unwrap();
        for (path, status, body) in exchanges {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(3) =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock expected GET {path}: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            assert_eq!(
                lines.next().unwrap().unwrap(),
                format!("GET {path} HTTP/1.1")
            );
            let mut authorized = false;
            for line in lines {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                authorized |=
                    line.eq_ignore_ascii_case("authorization: Basic b3BlbmNvZGU6Zml4dHVyZQ==");
            }
            assert!(authorized, "missing mock authorization for {path}");
            write!(
                stream,
                "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    }

    /**
     * 覆盖旧版/新版只读路由、目录编码、局部失败保留和成功后的撤销
     */
    #[test]
    fn local_pending_api_reconciles_partial_failures_for_both_v2_protocols() {
        use serde_json::json;
        use AgentBehaviorKind::*;

        let directory = if cfg!(windows) {
            r"C:\work space+&"
        } else {
            "/work space+&"
        };
        let encoded_directory = if cfg!(windows) {
            "C%3A%5Cwork+space%2B%26"
        } else {
            "%2Fwork+space%2B%26"
        };
        let scoped = |path: &str| format!("{path}?location%5Bdirectory%5D={encoded_directory}");
        let list =
            |data| json!({ "location": { "directory": directory }, "data": data }).to_string();
        let permission = "/api/permission/request";
        let active = "/api/session/active";
        for (version, probe, form) in [
            ("2.0.0", "/api/health", "/api/form/request"),
            ("2.5.1", "/api/info", "/api/form"),
        ] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("service.json");
            fs::write(
                &path,
                json!({ "id": "fixture", "version": version, "url": origin, "pid": 42, "password": "fixture" })
                    .to_string(),
            )
            .unwrap();

            let probe_body = if version == "2.0.0" {
                json!({ "healthy": true, "version": version, "pid": 42 })
            } else {
                json!({ "version": version, "pid": 42, "urls": [], "paths": {} })
            };
            let perm = list(
                json!([{ "id": "per_1", "sessionID": "ses_1", "action": "test", "resources": [] }]),
            );
            let form_body = list(
                json!([{ "id": "form_1", "sessionID": "ses_1", "title": "test", "fields": [] }]),
            );
            let empty = list(json!([]));
            let mut exchanges = Vec::new();
            for round in 0..4 {
                exchanges.push((probe.into(), 200, probe_body.to_string()));
                match round {
                    0 => {
                        exchanges.push((
                            active.into(),
                            200,
                            r#"{"data":{"ses_1":{"type":"running"}}}"#.into(),
                        ));
                        exchanges.push((
                            "/api/session/ses_1".into(),
                            200,
                            json!({ "data": { "location": { "directory": directory } } })
                                .to_string(),
                        ));
                    }
                    1 | 2 => exchanges.push((active.into(), 503, "{}".into())),
                    _ => exchanges.push((active.into(), 200, r#"{"data":{}}"#.into())),
                }
                exchanges.extend([
                    (permission.into(), 400, "{}".into()),
                    (form.into(), 400, "{}".into()),
                ]);
                let (status, body) = match round {
                    1 => (503, "{}".into()),
                    3 => (200, empty.clone()),
                    _ => (200, perm.clone()),
                };
                exchanges.push((scoped(permission), status, body));
                exchanges.push((
                    scoped(form),
                    200,
                    if round == 0 {
                        form_body.clone()
                    } else {
                        empty.clone()
                    },
                ));
            }
            // 探测服务暂时失败时整轮保留，无需向未知实例继续请求正文
            exchanges.insert(7, (probe.into(), 503, "{}".into()));
            let server = std::thread::spawn(move || mock_gets(listener, exchanges));
            let client = local_client().unwrap();
            let mut pending = Pending::default();
            let mut poll = || {
                pending
                    .poll(&path, &client, &|| true)
                    .into_iter()
                    .map(|event| event.kind)
                    .collect::<Vec<_>>()
            };
            assert_eq!(poll(), [PermissionRequested, QuestionRequested]);
            assert!(poll().is_empty());
            assert_eq!(poll(), [QuestionResolved]);
            assert!(poll().is_empty());
            assert_eq!(poll(), [PermissionResolved]);
            server.join().unwrap();
        }
    }
}
