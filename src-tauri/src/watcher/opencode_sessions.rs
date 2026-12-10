use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::{sqlite_strategy::insert_logs_and_update_sqlite_cursors, BehaviorRuntime};
use crate::adapters::opencode::{OpenCodeAdapter, V2_SOURCE_PREFIX};
use crate::adapters::{
    opencode_v2, AgentDataBatch, BehaviorExtractor, ExternalSqliteCursor, SqliteMessageRow,
    TokenExtractor, TokenLog, TokenType,
};
use crate::behavior::AgentBehaviorEvent;
use crate::db::{self, queries, WriteRequest};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/** 按项目的四种 Token 类型比较累计值；上游的独立推理量并入输出 */
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Usage {
    counts: [i64; 4],
    cost: f64,
}

/** 消息明细不含标题、压缩等所有调用，必须同时记录已对账的会话快照 */
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Snapshot {
    usage: Usage,
    busy: Option<i64>,
    idle: Option<i64>,
    outcome: Option<String>,
}

/** 早期 2.x 没有 time_busy；这不应阻断用量或终态读取 */
fn select_sessions(conn: &Connection) -> rusqlite::Result<String> {
    let busy = if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_v2') WHERE name='time_busy')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        "time_busy"
    } else {
        "NULL"
    };
    Ok(format!("SELECT id, time_updated, {busy} AS busy, time_idle, tokens_input,
        tokens_output + tokens_reasoning, tokens_cache_read, tokens_cache_write, cost, idle_outcome FROM session_v2"))
}

/** 转换会话摘要行，返回标识、最后变动时间和可用于增量检测的快照 */
fn snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, i64, Snapshot)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        Snapshot {
            busy: row.get(2)?,
            idle: row.get(3)?,
            outcome: row.get(9)?,
            usage: Usage {
                counts: [row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?],
                cost: row.get(8)?,
            },
        },
    ))
}

/** 首次接入时扣除迁移自 V1 的 assistant 用量；旧 session 的累计列并非迁移基线 */
fn legacy_usage(conn: &Connection, id: &str) -> rusqlite::Result<Usage> {
    if !table_exists(conn, "message")? {
        return Ok(Usage::default());
    }
    conn.query_row(
        "SELECT total(data->>'$.tokens.input'),
                total(data->>'$.tokens.output') + total(data->>'$.tokens.reasoning'),
                total(data->>'$.tokens.cache.read'), total(data->>'$.tokens.cache.write'),
                total(data->>'$.cost') FROM message
         WHERE session_id=?1 AND json_valid(data) AND data->>'$.role'='assistant'",
        [id],
        |row| {
            Ok(Usage {
                counts: [
                    row.get::<_, f64>(0)? as i64,
                    row.get::<_, f64>(1)? as i64,
                    row.get::<_, f64>(2)? as i64,
                    row.get::<_, f64>(3)? as i64,
                ],
                cost: row.get(4)?,
            })
        },
    )
}

/** 检查指定表是否已由 OpenCode 建立；不能在外部数据库建表 */
fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )
}

/** 为不能归属到具体模型的增量生成独立记录，不把累计值重复写入当天 */
fn reconcile_usage(
    id: &str,
    previous: &Usage,
    current: &Usage,
    detail: &Usage,
    timestamp_ms: i64,
) -> Vec<TokenLog> {
    let Some(timestamp) = chrono::DateTime::from_timestamp_millis(timestamp_ms) else {
        return Vec::new();
    };
    let remainder = (current.cost - previous.cost - detail.cost).max(0.0);
    let mut cost = Some(remainder);
    let stamp = timestamp
        .with_timezone(&chrono::Local)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let key = format!(
        "opencode:v2:unattributed:{id}:{:?}:{:x}",
        current.counts,
        current.cost.to_bits()
    );
    let counts: [i64; 4] = std::array::from_fn(|i| {
        current.counts[i]
            .saturating_sub(previous.counts[i])
            .saturating_sub(detail.counts[i])
            .max(0)
    });
    let cost_only = counts == [0; 4] && remainder > 1e-9;
    [
        TokenType::Input,
        TokenType::Output,
        TokenType::CacheRead,
        TokenType::CacheCreate,
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(i, token_type)| {
        let count = counts[i];
        (count > 0 || (cost_only && i == 0)).then(|| TokenLog {
            id: None,
            agent_name: "opencode".into(),
            provider: "unknown".into(),
            model_id: "unknown".into(),
            token_type,
            token_count: count,
            session_id: Some(id.to_owned()),
            request_id: Some(key.clone()),
            latency_ms: None,
            is_error: false,
            metadata: Some(r#"{"source":"session_total_difference"}"#.into()),
            cost: cost.take(),
            timestamp: stamp.clone(),
        })
    })
    .collect()
}

/** Watcher 独占 V2 会话断点；冷启动与持续监听移交同一读取状态 */
pub(super) struct Sessions {
    path: PathBuf,
    source_key: String,
    keep_days: u32,
    checkpoints: HashMap<String, (i64, Snapshot)>,
}

impl Sessions {
    /** 加载上次成功写入的消息序号和累计快照，V1 断点不受影响 */
    pub(super) fn new(path: PathBuf, local: &Path, keep_days: u32) -> Result<Self> {
        let source_key = format!("{V2_SOURCE_PREFIX}{}", path.display());
        let conn = db::open_readonly(&local.to_path_buf())?;
        let mut checkpoints = HashMap::new();
        for cursor in queries::get_external_sqlite_cursors(&conn, &source_key)? {
            checkpoints.insert(
                cursor.session_id,
                (
                    cursor.created_time,
                    serde_json::from_str(&cursor.created_id)?,
                ),
            );
        }
        Ok(Self {
            path,
            source_key,
            keep_days,
            checkpoints,
        })
    }

    /** 返回保留期内用量或执行状态有变化的会话，从最新开始补录 */
    pub(super) fn changes(&self) -> Result<Vec<String>> {
        if !self.path.is_file() {
            return Ok(Vec::new());
        }
        let conn = db::open_readonly(&self.path)?;
        if !table_exists(&conn, "session_v2")? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(&format!(
            "{}
            WHERE time_updated >= ?1 OR busy >= ?1 OR time_idle >= ?1 ORDER BY time_updated DESC",
            select_sessions(&conn)?
        ))?;
        let rows = stmt.query_map([self.cutoff()], snapshot)?;
        let mut changed = Vec::new();
        for row in rows {
            let (id, _, now) = row?;
            if !self
                .checkpoints
                .get(&id)
                .is_some_and(|(_, prev)| prev == &now)
            {
                changed.push(id);
            }
        }
        Ok(changed)
    }

    /** 取得滚动数据保留期的开始时间 */
    fn cutoff(&self) -> i64 {
        (chrono::Utc::now() - chrono::Duration::days(i64::from(self.keep_days))).timestamp_millis()
    }

    /** 同一读事务内核对会话明细与累计值；统计、断点原子落库后才发新提醒 */
    pub(super) fn sync(
        &mut self,
        id: &str,
        tx: &Sender<WriteRequest>,
        enabled_since: Option<i64>,
        live_since: i64,
    ) -> Result<Vec<AgentBehaviorEvent>> {
        let mut conn = db::open_readonly(&self.path)?;
        let read = conn.transaction()?;
        let Some((_, updated, now)) = read
            .query_row(
                &format!("{} WHERE id=?1", select_sessions(&read)?),
                [id],
                snapshot,
            )
            .optional()?
        else {
            return Ok(Vec::new());
        };
        let before = self.checkpoints.get(id);
        let mut seq = before.map_or(-1, |(seq, _)| *seq);
        let previous = match before {
            Some((_, state)) => state.usage.clone(),
            None => legacy_usage(&read, id)?,
        };
        let since = enabled_since.map(|t| t.max(live_since));
        let mut tips = Vec::new();
        let mut logs = Vec::new();
        let mut detail = Usage::default();
        let cutoff = self.cutoff();
        loop {
            let rows = opencode_v2::read_messages(&read, id, seq, 500)?;
            let Some(last) = rows.last() else { break };
            seq = last.watermark;
            let full = rows.len() == 500;
            let batch = self.batch(rows);
            for log in OpenCodeAdapter.extract_tokens(&batch).logs {
                let i = match log.token_type {
                    TokenType::Input => 0,
                    TokenType::Output => 1,
                    TokenType::CacheRead => 2,
                    TokenType::CacheCreate => 3,
                };
                detail.counts[i] += log.token_count;
                detail.cost += log.cost.unwrap_or(0.0);
                if chrono::DateTime::parse_from_rfc3339(&log.timestamp)
                    .is_ok_and(|t| t.timestamp_millis() >= cutoff)
                {
                    logs.push(log);
                }
            }
            if let Some(since) = since {
                if let AgentDataBatch::SqliteRows { mut rows, .. } = batch {
                    rows.retain(|row| row.time_created >= since);
                    tips.extend(OpenCodeAdapter.extract_behavior(&self.batch(rows)));
                }
            }
            if !full {
                break;
            }
        }
        if let (Some(since), Some(busy)) = (since, now.busy) {
            if busy >= since && before.and_then(|(_, state)| state.busy) != Some(busy) {
                tips.extend(OpenCodeAdapter.extract_behavior(&self.batch(vec![
                    SqliteMessageRow {
                        id: format!("busy:{busy}"),
                        session_id: Some(id.to_owned()),
                        time_created: busy,
                        watermark: seq,
                        data: r#"{"type":"busy"}"#.into(),
                    },
                ])));
            }
        }
        // 2.0.x 仅保留最近一次终态；有真实 idle 消息的版本不重复合成
        if let (Some(since), Some(idle), Some(outcome)) = (since, now.idle, now.outcome.as_ref()) {
            if idle >= since && before.and_then(|(_, state)| state.idle).is_none_or(|old| idle > old)
                && tips.iter().all(|tip| tip.kind == crate::behavior::AgentBehaviorKind::TurnStarted)
                && !read.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_v2') WHERE name='time_busy')", [], |row| row.get::<_, bool>(0))?
            {
                tips.extend(OpenCodeAdapter.extract_behavior(&self.batch(vec![SqliteMessageRow {
                    id: format!("idle:{idle}"), session_id: Some(id.to_owned()), time_created: idle,
                    watermark: seq, data: serde_json::json!({"type":"idle", "outcome":outcome}).to_string(),
                }])));
            }
        }
        read.commit()?;
        // 辅助调用没有独立时间；历史首次按最后活动时间，持续采集按观察时间归档
        let at = if before.is_some() && live_since > 0 {
            chrono::Utc::now().timestamp_millis()
        } else {
            updated
        };
        if at >= cutoff {
            logs.extend(reconcile_usage(id, &previous, &now.usage, &detail, at));
        }
        let cursor = ExternalSqliteCursor {
            source_key: self.source_key.clone(),
            session_id: id.to_owned(),
            created_time: seq,
            created_id: serde_json::to_string(&now)?,
            updated_time: updated,
        };
        if !insert_logs_and_update_sqlite_cursors(tx, logs, vec![cursor]) {
            return Err("OpenCode V2 用量与断点未写入".into());
        }
        self.checkpoints.insert(id.to_owned(), (seq, now));
        // 同一毫秒内开始又结束时，不能让开始信号撤销刚产生的完成提示
        tips.sort_by(|a, b| {
            a.timestamp.cmp(&b.timestamp).then_with(|| {
                let started = |tip: &AgentBehaviorEvent| {
                    tip.kind == crate::behavior::AgentBehaviorKind::TurnStarted
                };
                started(b).cmp(&started(a))
            })
        });
        Ok(tips)
    }

    /** 包装同一次读取的行，供 OpenCode 的统计与行为解析器共用 */
    fn batch(&self, rows: Vec<SqliteMessageRow>) -> AgentDataBatch {
        AgentDataBatch::SqliteRows {
            agent_name: "opencode".into(),
            source_key: self.source_key.clone(),
            db_path: self.path.clone(),
            rows,
            previous_watermark: None,
            next_watermark: None,
        }
    }

    /** 按间隔发现新库和变动会话，停止时可及时退出 */
    pub(super) fn run(
        mut self,
        tx: Sender<WriteRequest>,
        stop: Arc<AtomicBool>,
        behavior: Option<BehaviorRuntime>,
        interval: Duration,
        since: i64,
    ) {
        while !stop.load(Ordering::Acquire) {
            match self.changes() {
                Ok(changes) => {
                    for id in changes {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        let enabled = behavior.as_ref().and_then(BehaviorRuntime::enabled_since);
                        match self.sync(&id, &tx, enabled, since) {
                            Ok(tips) => {
                                if let Some(runtime) = &behavior {
                                    for tip in tips {
                                        if runtime.enabled_since() != enabled {
                                            break;
                                        }
                                        runtime.dispatcher.handle_event(tip);
                                    }
                                }
                            }
                            Err(error) => log::warn!("OpenCode V2 会话同步失败: {error}"),
                        }
                    }
                }
                Err(error) => log::warn!("OpenCode V2 会话发现失败: {error}"),
            }
            let deadline = Instant::now() + interval;
            while Instant::now() < deadline && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(150));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::behavior::AgentBehaviorKind;
    use rusqlite::params;

    /** 使用真实事务模拟写线程；失败不确认日志和断点 */
    fn writer(path: PathBuf) -> (Sender<WriteRequest>, std::thread::JoinHandle<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let db = db::init_db(&path).unwrap();
            while let Ok(WriteRequest::InsertTokenLogsAndUpdateSqliteCursors {
                logs,
                cursors,
                result_tx,
            }) = rx.recv()
            {
                let result = queries::batch_insert_token_logs_and_update_sqlite_cursors(
                    &db, &logs, &cursors,
                );
                result_tx.send(result.map_err(|e| e.to_string())).unwrap();
            }
        });
        (tx, thread)
    }

    /** 验证 V1 迁移、V2 明细、辅助用量和早期 2.x 最近终态能独立接续 */
    #[test]
    fn migrated_and_native_usage_survive_restart_without_replaying_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let external_path = dir.path().join("opencode.db");
        let local_path = dir.path().join("local.db");
        let local = db::init_db(&local_path).unwrap();
        let external = Connection::open(&external_path).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        external.execute_batch("CREATE TABLE session_v2(id TEXT PRIMARY KEY, time_updated INTEGER, time_idle INTEGER, idle_outcome TEXT,
            tokens_input INTEGER, tokens_output INTEGER, tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER, cost REAL);
            CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);").unwrap();
        external
            .execute(
                "INSERT INTO session_v2 VALUES ('s',?1,?1,'succeeded',27,2,3,0,0,0.6)",
                [now],
            )
            .unwrap();
        external
            .execute(
                "INSERT INTO message VALUES ('old','s',?1,?2)",
                params![
                    now,
                    r#"{"role":"assistant","tokens":{"input":10},"cost":0.1}"#
                ],
            )
            .unwrap();
        let assistant = r#"{"time":{"completed":123},"model":{"id":"m","providerID":"p"},"tokens":{"input":12,"output":2,"reasoning":3,"cache":{"read":0,"write":0}},"cost":0.3}"#;
        external.execute("INSERT INTO session_message VALUES ('old','s',0,'assistant',?1,?2),('native','s',1,'assistant',?1,?2)", params![now,assistant]).unwrap();
        let v1 = crate::adapters::opencode::query_message_rows(&external_path, None).unwrap();
        let v1_batch = AgentDataBatch::SqliteRows {
            agent_name: "opencode".into(),
            source_key: "sqlite:v1".into(),
            db_path: external_path.clone(),
            rows: v1.rows,
            previous_watermark: None,
            next_watermark: None,
        };
        queries::batch_insert_token_logs(&local, &OpenCodeAdapter.extract_tokens(&v1_batch).logs)
            .unwrap();
        let (tx, worker) = writer(local_path.clone());
        let mut source = Sessions::new(external_path.clone(), &local_path, 30).unwrap();
        assert_eq!(source.changes().unwrap(), ["s"]);
        assert!(source.sync("s", &tx, None, 0).unwrap().is_empty());
        let sum = || {
            local
                .query_row(
                    "SELECT sum(token_count),sum(cost) FROM token_logs",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
                )
                .unwrap()
        };
        assert_eq!(sum().0, 32);
        assert!((sum().1 - 0.6).abs() < 1e-9);
        assert_eq!(
            local
                .query_row(
                    "SELECT sum(token_count) FROM token_logs WHERE model_id='m'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            17
        );
        let mut restart = Sessions::new(external_path, &local_path, 30).unwrap();
        assert!(restart.changes().unwrap().is_empty());
        // 辅助调用可以不更新 time_updated，仍必须发现并只记新增的 4 个 token
        external.execute("UPDATE session_v2 SET tokens_input=tokens_input+4,time_idle=?1,idle_outcome='failed'",[now+1]).unwrap();
        assert_eq!(restart.changes().unwrap(), ["s"]);
        let tips = restart.sync("s", &tx, Some(now), now).unwrap();
        assert_eq!(tips.len(), 1);
        assert_eq!(tips[0].kind, AgentBehaviorKind::RunFailed);
        assert_eq!(sum().0, 36);
        assert!(restart.sync("s", &tx, Some(now), now).unwrap().is_empty());
        assert_eq!(sum().0, 36);
        // 晚于该终态才打开提醒，不回放关闭期间的中断
        external
            .execute(
                "UPDATE session_v2 SET time_idle=?1,idle_outcome='interrupted'",
                [now + 2],
            )
            .unwrap();
        assert!(restart
            .sync("s", &tx, Some(now + 3), now)
            .unwrap()
            .is_empty());
        drop(tx);
        worker.join().unwrap();
    }
}
