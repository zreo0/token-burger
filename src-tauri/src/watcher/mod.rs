pub mod notify_strategy;
pub mod offset;
mod opencode_pending;
mod opencode_sessions;
pub mod polling_strategy;
pub mod sqlite_strategy;
mod startup;

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::Duration;

use tauri::{AppHandle, Emitter};

use crate::adapters::{AgentDataBatch, AgentPipeline, DataSource};
use crate::behavior::dispatcher::BehaviorDispatcher;
use crate::db::WriteRequest;
use crate::types::ColdStartProgress;

fn sqlite_offset_key(db_path: &std::path::Path) -> String {
    format!("sqlite:{}", db_path.to_string_lossy())
}

fn mark_cold_start_complete(cold_start_complete: &Arc<AtomicBool>) {
    cold_start_complete.store(true, Ordering::Release);
}

/**
 * 更新共享进度并发布事件，参数为状态变更函数，无返回值
 */
fn update_cold_start_progress(
    app: &AppHandle,
    progress: &Mutex<ColdStartProgress>,
    update: impl FnOnce(&mut ColdStartProgress),
) {
    let snapshot = {
        let mut state = progress.lock().unwrap();
        update(&mut state);
        state.revision += 1;
        state.clone()
    };
    let _ = app.emit("cold-start-progress", snapshot);
}

/**
 * 等待写通道中已有请求处理完毕，返回持久化结果
 */
fn flush_writes(write_tx: &Sender<WriteRequest>) -> Result<(), String> {
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    write_tx
        .send(WriteRequest::Flush(result_tx))
        .map_err(|error| error.to_string())?;
    result_rx.recv().map_err(|error| error.to_string())?
}

/// Watcher 配置
pub struct WatcherConfig {
    pub watch_mode: String,
    pub polling_interval_secs: u32,
    pub keep_days: u32,
}

/// 行为解析运行时，只在正常监听阶段使用
#[derive(Clone)]
pub struct BehaviorRuntime {
    pub enabled: Arc<AtomicI64>,
    pub dispatcher: Arc<BehaviorDispatcher>,
}

impl BehaviorRuntime {
    /// 判断当前是否允许执行行为解析 fan-out
    pub fn is_enabled(&self) -> bool {
        self.enabled_since().is_some()
    }

    /** 返回本次打开提醒的时间，防止轮询补弹关闭期间的事件 */
    pub fn enabled_since(&self) -> Option<i64> {
        let since = self.enabled.load(Ordering::Acquire);
        (since > 0).then_some(since)
    }
}

/// Watcher 引擎：管理所有监听策略
pub struct WatcherEngine {
    stop_flag: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl WatcherEngine {
    /// 启动 Watcher 引擎（冷启动 + 正常监听）
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        agents: Vec<Box<dyn AgentPipeline>>,
        write_tx: Sender<WriteRequest>,
        app_handle: AppHandle,
        config: WatcherConfig,
        db_path: PathBuf,
        cold_start_complete: Arc<AtomicBool>,
        progress: Arc<Mutex<ColdStartProgress>>,
        behavior: Option<BehaviorRuntime>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let flag = stop_flag.clone();

        let handle = thread::spawn(move || {
            // 阶段一：冷启动——解析历史数据
            cold_start_complete.store(false, Ordering::Release);
            update_cold_start_progress(&app_handle, &progress, |state| {
                let revision = state.revision;
                *state = ColdStartProgress {
                    revision,
                    phase: "recent".to_string(),
                    ..Default::default()
                };
            });
            let known_offsets = offset::load_offsets_from_db(&db_path);
            let mut scheduler = startup::StartupScheduler::new(
                &agents,
                &write_tx,
                &db_path,
                &config,
                known_offsets,
            );
            log::info!(target: "token_burger::watcher", "启动后台同步: {} 项历史任务", scheduler.progress.total);
            let mut last_report = std::time::Instant::now() - Duration::from_secs(1);
            loop {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                let pending = scheduler.step();
                if !pending || last_report.elapsed() >= Duration::from_millis(250) {
                    update_cold_start_progress(&app_handle, &progress, |state| {
                        let revision = state.revision;
                        *state = scheduler.progress.clone();
                        state.revision = revision;
                    });
                    last_report = std::time::Instant::now();
                }
                if !pending {
                    break;
                }
            }
            let known_offsets = scheduler.finish();
            mark_cold_start_complete(&cold_start_complete);
            update_cold_start_progress(&app_handle, &progress, |state| {
                state.phase = "complete".to_string();
                state.done = true;
                state.errors = scheduler.progress.errors;
            });
            if let Ok(conn) = crate::db::open_readonly(&db_path) {
                crate::db::query_and_emit_today_summary(&app_handle, &conn);
            }
            log::info!(target: "token_burger::watcher", "冷启动完成，转入持续监听");

            // 阶段二：正常监听模式
            start_watchers(
                &agents,
                &write_tx,
                &flag,
                &config,
                &db_path,
                &known_offsets,
                behavior.as_ref(),
                scheduler.opencode_v2.take(),
            );
        });

        WatcherEngine {
            stop_flag,
            handle: Some(handle),
        }
    }

    /// 设置停止标志并等待主调度线程退出
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 测试入口：扫描单个 Adapter 的历史文件
#[cfg(test)]
fn cold_start_adapter(
    agent: &dyn AgentPipeline,
    write_tx: &Sender<WriteRequest>,
    keep_days: u32,
    known_offsets: &std::collections::HashMap<String, u64>,
    local_db_path: &std::path::Path,
    report: &mut dyn FnMut(bool),
) -> Vec<(String, u64)> {
    let agent_name = agent.agent_name();

    match agent.data_source() {
        DataSource::Jsonl { .. } => cold_start_file_source(
            agent,
            write_tx,
            keep_days,
            known_offsets,
            startup::discover_files(agent),
            true,
            report,
        ),
        DataSource::Json { .. } => cold_start_file_source(
            agent,
            write_tx,
            keep_days,
            known_offsets,
            startup::discover_files(agent),
            false,
            report,
        ),
        DataSource::Sqlite { db_path } => {
            if db_path.exists() {
                let offset_key = sqlite_offset_key(&db_path);
                let since = known_offsets.get(&offset_key).copied();
                log::info!(
                    "[冷启动] {}: 处理外部 SQLite {} old_watermark={:?}",
                    agent_name,
                    db_path.display(),
                    since
                );
                match sqlite_strategy::cold_start_sqlite_source(
                    agent,
                    &db_path,
                    local_db_path,
                    write_tx,
                    since,
                    keep_days,
                ) {
                    Ok(count) => {
                        log::info!("[冷启动] {} 完成: {} 条 SQLite row", agent_name, count);
                    }
                    Err(e) => {
                        report(true);
                        log::warn!("[冷启动] {}: SQLite 查询失败: {}", agent_name, e);
                    }
                }
            } else {
                log::info!("[冷启动] {}: 数据库不存在, 跳过", agent_name);
            }
            Vec::new()
        }
    }
}

/// 冷启动文件类 source，并按 source 类型构建对应 batch
fn cold_start_file_source(
    agent: &dyn AgentPipeline,
    write_tx: &Sender<WriteRequest>,
    keep_days: u32,
    known_offsets: &std::collections::HashMap<String, u64>,
    paths: Vec<PathBuf>,
    is_jsonl: bool,
    report: &mut dyn FnMut(bool),
) -> Vec<(String, u64)> {
    let mut updated_offsets = Vec::new();
    let cutoff = chrono::Local::now() - chrono::Duration::days(keep_days as i64);
    let cutoff_ts = cutoff.timestamp();
    let agent_name = agent.agent_name();
    for entry in paths {
        report(false);
        let path_str = entry.to_string_lossy().to_string();
        let reindex_claude = agent_name == "claude-code"
            && !known_offsets.contains_key(&crate::db::queries::claude_parser_marker(&path_str));
        let repair_existing_claude = reindex_claude && known_offsets.contains_key(&path_str);
        // mtime 过滤
        if let Ok(meta) = std::fs::metadata(&entry) {
            if let Ok(mtime) = meta.modified() {
                let mtime_ts = mtime
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                if !repair_existing_claude && mtime_ts < cutoff_ts {
                    // 过期历史不参与导入，也不能在监听启动时回放为新的运行提醒
                    updated_offsets.push((path_str.clone(), meta.len()));
                    if known_offsets.get(&path_str).copied() != Some(meta.len()) {
                        let _ = write_tx.send(WriteRequest::UpdateOffset {
                            file_path: path_str.clone(),
                            offset: meta.len(),
                        });
                    }
                    continue;
                }
            }
            // offset 过滤：文件大小未变则跳过
            let path_str = entry.to_string_lossy().to_string();
            if let Some(&prev_offset) = known_offsets.get(&path_str) {
                if !reindex_claude && meta.len() == prev_offset {
                    continue;
                }
            }
        }
        let content = match if is_jsonl {
            notify_strategy::read_complete_jsonl(&entry, 0)
        } else {
            std::fs::read_to_string(&entry)
        } {
            Ok(content) => content,
            Err(error) => {
                report(true);
                log::warn!(
                    "[冷启动] {}: 读取 {} 失败: {}",
                    agent_name,
                    entry.display(),
                    error
                );
                continue;
            }
        };
        {
            let next_offset = content.len() as u64;
            let path_str = entry.to_string_lossy().to_string();
            let mtime = std::fs::metadata(&entry)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|mtime| {
                    mtime
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|duration| duration.as_secs())
                })
                .unwrap_or_default();
            let batch = if is_jsonl {
                AgentDataBatch::JsonlIncrement {
                    agent_name: agent_name.to_string(),
                    source_key: path_str.clone(),
                    path: entry.clone(),
                    content,
                    behavior_context: None,
                    token_context: None,
                    initial_model: None,
                    previous_offset: 0,
                    next_offset,
                }
            } else {
                AgentDataBatch::JsonDocument {
                    agent_name: agent_name.to_string(),
                    source_key: path_str.clone(),
                    path: entry.clone(),
                    content,
                    mtime,
                }
            };
            let logs = agent.extract_tokens(&batch).logs;
            if reindex_claude {
                // 使用已读取内容的长度，避免读完后文件追加导致 offset 越过未解析内容
                let next_offset = batch.token_content().map(str::len).unwrap_or_default() as u64;
                let (result_tx, result_rx) = std::sync::mpsc::channel();
                if write_tx
                    .send(WriteRequest::ReindexClaudeFile {
                        logs,
                        file_path: path_str.clone(),
                        offset: next_offset,
                        result_tx,
                    })
                    .is_ok()
                {
                    match result_rx.recv() {
                        Ok(Ok(())) => {
                            updated_offsets
                                .push((crate::db::queries::claude_parser_marker(&path_str), 0));
                            updated_offsets.push((path_str, next_offset));
                        }
                        result => log::warn!("Claude 日志重算未完成: {:?}", result),
                    }
                }
                continue;
            }
            // 统计与实际读取的字节数一同提交，失败时下次启动仍可重读
            let _ = write_tx.send(WriteRequest::InsertFileLogs {
                logs,
                file_path: path_str.clone(),
                offset: next_offset,
            });
            updated_offsets.push((path_str, next_offset));
        }
    }
    updated_offsets
}

/// 启动持续监听（各策略，根据 watch_mode 决定）
#[allow(clippy::too_many_arguments)]
fn start_watchers(
    agents: &[Box<dyn AgentPipeline>],
    write_tx: &Sender<WriteRequest>,
    stop_flag: &Arc<AtomicBool>,
    config: &WatcherConfig,
    local_db_path: &std::path::Path,
    known_offsets: &std::collections::HashMap<String, u64>,
    behavior: Option<&BehaviorRuntime>,
    opencode_v2: Option<opencode_sessions::Sessions>,
) {
    let mut workers = Vec::new();
    // 分组
    let mut jsonl_agents: Vec<&dyn AgentPipeline> = Vec::new();
    let mut json_agents: Vec<&dyn AgentPipeline> = Vec::new();
    let mut sqlite_agents: Vec<(&dyn AgentPipeline, std::path::PathBuf)> = Vec::new();

    for agent in agents {
        match agent.data_source() {
            DataSource::Jsonl { .. } => jsonl_agents.push(agent.as_ref()),
            DataSource::Json { .. } => json_agents.push(agent.as_ref()),
            DataSource::Sqlite { db_path } => {
                sqlite_agents.push((agent.as_ref(), db_path));
            }
        }
    }

    let is_realtime = config.watch_mode == "realtime";
    let poll_secs = config.polling_interval_secs;
    let keep_days = config.keep_days;
    let live_since = chrono::Utc::now().timestamp_millis();
    let interval = if is_realtime {
        1
    } else {
        u64::from(poll_secs.max(1))
    };
    if let Some(source) = opencode_v2 {
        let tx = write_tx.clone();
        let flag = stop_flag.clone();
        let runtime = behavior.cloned();
        workers.push(thread::spawn(move || {
            source.run(tx, flag, runtime, Duration::from_secs(interval), live_since);
        }));
    }
    if agents.iter().any(|agent| agent.agent_name() == "opencode") {
        if let Some(runtime) = behavior.cloned() {
            let flag = stop_flag.clone();
            workers.push(thread::spawn(move || {
                opencode_pending::run(flag, runtime, interval)
            }));
        }
    }

    // JSONL 文件：realtime 用 notify，polling 用定时轮询
    if !jsonl_agents.is_empty() {
        let tx = write_tx.clone();
        let flag = stop_flag.clone();
        let agent_names: Vec<String> = jsonl_agents
            .iter()
            .map(|a| a.agent_name().to_string())
            .collect();
        let log_patterns: Vec<Vec<String>> = jsonl_agents.iter().map(|a| a.log_paths()).collect();

        if is_realtime {
            let initial_offsets = known_offsets.clone();
            let behavior_runtime = behavior.cloned();
            workers.push(thread::spawn(move || {
                notify_strategy::run_notify_polling(
                    agent_names,
                    log_patterns,
                    tx,
                    flag,
                    initial_offsets,
                    behavior_runtime,
                );
            }));
        } else {
            let behavior_runtime = behavior.cloned();
            workers.push(thread::spawn(move || {
                polling_strategy::run_polling(
                    agent_names,
                    log_patterns,
                    tx,
                    flag,
                    poll_secs,
                    behavior_runtime,
                );
            }));
        }
    }

    // JSON 文件：始终用 polling
    if !json_agents.is_empty() {
        let tx = write_tx.clone();
        let flag = stop_flag.clone();
        let agent_names: Vec<String> = json_agents
            .iter()
            .map(|a| a.agent_name().to_string())
            .collect();
        let log_patterns: Vec<Vec<String>> = json_agents.iter().map(|a| a.log_paths()).collect();

        let behavior_runtime = behavior.cloned();
        workers.push(thread::spawn(move || {
            polling_strategy::run_polling(
                agent_names,
                log_patterns,
                tx,
                flag,
                poll_secs,
                behavior_runtime,
            );
        }));
    }

    // SQLite 策略
    for (agent, adapter_db_path) in &sqlite_agents {
        if adapter_db_path.exists() {
            let tx = write_tx.clone();
            let flag = stop_flag.clone();
            let dp = adapter_db_path.clone();
            let local_dp = local_db_path.to_path_buf();
            let name = agent.agent_name().to_string();
            let initial_offset = known_offsets
                .get(&sqlite_offset_key(adapter_db_path))
                .copied();
            let behavior_runtime = behavior.cloned();

            workers.push(thread::spawn(move || {
                sqlite_strategy::run_sqlite_polling(sqlite_strategy::SqlitePollingConfig {
                    agent_name: name,
                    db_path: dp,
                    local_db_path: local_dp,
                    write_tx: tx,
                    stop_flag: flag,
                    poll_interval_secs: poll_secs,
                    initial_offset,
                    keep_days,
                    behavior_runtime,
                });
            }));
        }
    }

    // 主线程等待停止信号
    while !stop_flag.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_secs(1));
    }
    for worker in workers {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{AgentSource, BehaviorExtractor, TokenExtraction, TokenExtractor};
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    struct ColdStartCountingAgent {
        name: &'static str,
        pattern: String,
        token_calls: Arc<AtomicUsize>,
        behavior_calls: Arc<AtomicUsize>,
        append_during_parse: bool,
    }

    impl AgentSource for ColdStartCountingAgent {
        fn agent_name(&self) -> &str {
            self.name
        }

        fn data_source(&self) -> DataSource {
            DataSource::Jsonl {
                paths: vec![PathBuf::from(".")],
            }
        }

        fn log_paths(&self) -> Vec<String> {
            vec![self.pattern.clone()]
        }
    }

    impl TokenExtractor for ColdStartCountingAgent {
        fn extract_tokens(&self, batch: &AgentDataBatch) -> TokenExtraction {
            if self.append_during_parse {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(batch.source_key())
                    .unwrap();
                file.write_all("新增\n".as_bytes()).unwrap();
            }
            self.token_calls.fetch_add(1, Ordering::Relaxed);
            TokenExtraction::default()
        }
    }

    impl BehaviorExtractor for ColdStartCountingAgent {
        fn extract_behavior(
            &self,
            _batch: &AgentDataBatch,
        ) -> Vec<crate::behavior::AgentBehaviorEvent> {
            self.behavior_calls.fetch_add(1, Ordering::Relaxed);
            Vec::new()
        }
    }

    #[test]
    fn test_stop_flag_basic() {
        let flag = Arc::new(AtomicBool::new(false));
        assert!(!flag.load(Ordering::Relaxed));
        flag.store(true, Ordering::Relaxed);
        assert!(flag.load(Ordering::Relaxed));
    }

    #[test]
    fn test_mark_cold_start_complete() {
        let complete = Arc::new(AtomicBool::new(false));

        assert!(!complete.load(Ordering::Acquire));
        mark_cold_start_complete(&complete);
        assert!(complete.load(Ordering::Acquire));
    }

    #[test]
    fn cold_start_adapter_extracts_tokens_without_behavior_fan_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();

        let token_calls = Arc::new(AtomicUsize::new(0));
        let behavior_calls = Arc::new(AtomicUsize::new(0));
        let agent = ColdStartCountingAgent {
            name: "counting",
            pattern: path.to_string_lossy().to_string(),
            token_calls: token_calls.clone(),
            behavior_calls: behavior_calls.clone(),
            append_during_parse: false,
        };
        let (write_tx, _write_rx) = std::sync::mpsc::channel();

        let local_db_path = dir.path().join("local.db");
        let updated_offsets = cold_start_adapter(
            &agent,
            &write_tx,
            365,
            &std::collections::HashMap::new(),
            &local_db_path,
            &mut |_| {},
        );

        assert_eq!(updated_offsets.len(), 1);
        assert_eq!(token_calls.load(Ordering::Relaxed), 1);
        assert_eq!(behavior_calls.load(Ordering::Relaxed), 0);
    }

    /**
     * 验证 Claude 升级会重读已有 offset，成功标记后恢复正常跳过且不触发行为解析
     */
    #[test]
    fn claude_reindex_ignores_old_offsets_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        let token_calls = Arc::new(AtomicUsize::new(0));
        let behavior_calls = Arc::new(AtomicUsize::new(0));
        let agent = ColdStartCountingAgent {
            name: "claude-code",
            pattern: path.to_string_lossy().to_string(),
            token_calls: token_calls.clone(),
            behavior_calls: behavior_calls.clone(),
            append_during_parse: false,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let writer =
            std::thread::spawn(
                move || match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
                    WriteRequest::ReindexClaudeFile { result_tx, .. } => {
                        result_tx.send(Ok(())).unwrap()
                    }
                    _ => panic!("expected atomic reindex"),
                },
            );
        let mut offsets =
            std::collections::HashMap::from([(path.to_string_lossy().to_string(), 3)]);
        let updated = cold_start_adapter(
            &agent,
            &tx,
            365,
            &offsets,
            &dir.path().join("local.db"),
            &mut |_| {},
        );
        writer.join().unwrap();
        offsets.extend(updated);
        cold_start_adapter(
            &agent,
            &tx,
            365,
            &offsets,
            &dir.path().join("local.db"),
            &mut |_| {},
        );
        // 没有旧 offset 的过期文件仍遵守保留天数，不因解析器升级而重新导入
        cold_start_adapter(
            &agent,
            &tx,
            365,
            &std::collections::HashMap::new(),
            &dir.path().join("local.db"),
            &mut |_| {},
        );
        assert_eq!(token_calls.load(Ordering::Relaxed), 1);
        assert_eq!(behavior_calls.load(Ordering::Relaxed), 0);
    }

    /**
     * 验证解析期间追加内容不会被冷启动断点越过，且缩小的文件会重新解析
     */
    #[test]
    fn cold_start_preserves_unread_append_and_reloads_truncated_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let path_string = path.to_string_lossy().to_string();
        let agent = ColdStartCountingAgent {
            name: "counting",
            pattern: path_string.clone(),
            token_calls: Arc::new(AtomicUsize::new(0)),
            behavior_calls: Arc::new(AtomicUsize::new(0)),
            append_during_parse: true,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let offsets = std::collections::HashMap::from([(path_string.clone(), 100)]);
        let mut checked = 0;
        let updated = cold_start_adapter(
            &agent,
            &tx,
            365,
            &offsets,
            &dir.path().join("db"),
            &mut |failed| {
                assert!(!failed);
                checked += 1;
            },
        );
        assert_eq!(checked, 1);
        assert_eq!(updated, vec![(path_string, 3)]);
        assert!(std::fs::metadata(path).unwrap().len() > 3);
        assert!(matches!(
            rx.recv().unwrap(),
            WriteRequest::InsertFileLogs { offset: 3, .. }
        ));
        assert_eq!(agent.behavior_calls.load(Ordering::Relaxed), 0);
    }

    /**
     * 验证过期且已被重写的历史文件只推进断点，不回放 token 或行为
     */
    #[test]
    fn expired_history_advances_offset_without_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let path_string = path.to_string_lossy().to_string();
        let agent = ColdStartCountingAgent {
            name: "counting",
            pattern: path_string.clone(),
            token_calls: Arc::new(AtomicUsize::new(0)),
            behavior_calls: Arc::new(AtomicUsize::new(0)),
            append_during_parse: false,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let offsets = std::collections::HashMap::from([(path_string.clone(), 100)]);
        let updated = cold_start_adapter(
            &agent,
            &tx,
            1,
            &offsets,
            &dir.path().join("db"),
            &mut |_| {},
        );
        assert_eq!(updated, vec![(path_string, 3)]);
        assert!(matches!(
            rx.recv().unwrap(),
            WriteRequest::UpdateOffset { offset: 3, .. }
        ));
        assert_eq!(agent.token_calls.load(Ordering::Relaxed), 0);
        assert_eq!(agent.behavior_calls.load(Ordering::Relaxed), 0);
    }

    /**
     * 验证完成屏障会等待写线程确认，并传递持久化失败
     */
    #[test]
    fn flush_waits_for_writer_and_propagates_failure() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            done_tx.send(flush_writes(&tx)).unwrap();
        });
        let WriteRequest::Flush(ack) = rx.recv().unwrap() else {
            panic!("expected flush");
        };
        assert!(matches!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        ack.send(Err("disk full".to_string())).unwrap();
        assert_eq!(done_rx.recv().unwrap(), Err("disk full".to_string()));
        worker.join().unwrap();
    }

    // --- offset 断点续传 ---

    #[test]
    fn test_read_from_offset_full_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        std::fs::write(&path, "line1\nline2\nline3\n").unwrap();

        let content = notify_strategy::read_from_offset(&path, 0).unwrap();
        assert_eq!(content, "line1\nline2\nline3\n");
    }

    #[test]
    fn test_read_from_offset_incremental() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        std::fs::write(&path, "line1\nline2\n").unwrap();

        // 模拟首次读到 offset 6（"line1\n" 长度）
        let content = notify_strategy::read_from_offset(&path, 6).unwrap();
        assert_eq!(content, "line2\n");
    }

    #[test]
    fn test_read_from_offset_at_eof() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");
        let data = "line1\n";
        std::fs::write(&path, data).unwrap();

        let content = notify_strategy::read_from_offset(&path, data.len() as u64).unwrap();
        assert_eq!(content, "");
    }

    // --- 文件轮转检测 ---

    #[test]
    fn test_truncation_detection_logic() {
        // 模拟轮转：文件先大后小，offset 应重置
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");

        // 写入 20 字节
        std::fs::write(&path, "12345678901234567890").unwrap();
        let prev_offset: u64 = 20;

        // 文件被截断为 5 字节
        std::fs::write(&path, "ABCDE").unwrap();
        let new_size = std::fs::metadata(&path).unwrap().len();

        assert!(new_size < prev_offset, "截断后文件应小于旧 offset");

        // 从 0 重新读取
        let content = notify_strategy::read_from_offset(&path, 0).unwrap();
        assert_eq!(content, "ABCDE");
    }

    #[test]
    fn test_normal_growth_incremental_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.jsonl");

        // 初始写入
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"line1\n").unwrap();
        file.flush().unwrap();
        let offset_after_first = 6u64;

        // 追加写入
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"line2\n").unwrap();
        file.flush().unwrap();

        let new_size = std::fs::metadata(&path).unwrap().len();
        assert!(new_size > offset_after_first);

        let content = notify_strategy::read_from_offset(&path, offset_after_first).unwrap();
        assert_eq!(content, "line2\n");
    }

    // --- DB offset 加载 ---

    #[test]
    fn test_load_offsets_from_db_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(crate::db::SCHEMA_SQL).unwrap();

        let offsets = offset::load_offsets_from_db(&db_path);
        assert!(offsets.is_empty());
    }

    #[test]
    fn test_load_offsets_from_db_with_data() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(crate::db::SCHEMA_SQL).unwrap();

        crate::db::queries::update_offset(&conn, "/tmp/a.jsonl", 1024).unwrap();
        crate::db::queries::update_offset(&conn, "/tmp/b.jsonl", 2048).unwrap();
        drop(conn);

        let offsets = offset::load_offsets_from_db(&db_path);
        assert_eq!(offsets.get("/tmp/a.jsonl"), Some(&1024u64));
        assert_eq!(offsets.get("/tmp/b.jsonl"), Some(&2048u64));
    }

    #[test]
    fn test_load_offsets_from_nonexistent_db() {
        let offsets = offset::load_offsets_from_db(std::path::Path::new("/nonexistent/path.db"));
        assert!(offsets.is_empty());
    }

    // --- mtime 过滤 ---

    #[test]
    fn test_mtime_filter_recent_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recent.jsonl");
        std::fs::write(&path, "test").unwrap();

        let cutoff = chrono::Local::now() - chrono::Duration::days(365);
        let cutoff_ts = cutoff.timestamp();

        let mtime = std::fs::metadata(&path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // 刚创建的文件 mtime 应大于 365 天前
        assert!(mtime >= cutoff_ts, "新文件应通过 mtime 过滤");
    }
}
