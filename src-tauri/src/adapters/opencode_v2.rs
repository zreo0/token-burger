use chrono::{DateTime, SecondsFormat};
use rusqlite::{params, Connection, Result};
use serde::Deserialize;

use super::{AgentDataBatch, SqliteMessageRow, TokenExtraction, TokenLog, TokenType};
use crate::behavior::{AgentBehaviorEvent, AgentBehaviorKind};

/** OpenCode V2 投影中允许交给解析器的字段 */
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ProjectedMessage {
    Assistant {
        /** 模型取自步骤本身，而不是当前会话的模型设置 */
        model: Option<ModelRef>,
        /** 只有结算完成且有完整用量的步骤才参与计费 */
        completed: Option<i64>,
        cost: Option<f64>,
        tokens: Option<Usage>,
        is_error: u8,
    },
    Idle {
        outcome: Outcome,
    },
    Busy,
}

/** OpenCode 的 Model.Ref 只保留统计需要的字段 */
#[derive(Deserialize)]
struct ModelRef {
    id: Option<String>,
    #[serde(rename = "providerID")]
    provider_id: Option<String>,
}

/** OpenCode 的用量已拆分可见输出、推理和缓存 */
#[derive(Deserialize)]
struct Usage {
    input: f64,
    output: f64,
    reasoning: f64,
    cache: CacheUsage,
}

/** 缓存用量单独计入对应的 TokenType */
#[derive(Deserialize)]
struct CacheUsage {
    read: f64,
    write: f64,
}

/** idle 记录的真实回合结局 */
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Succeeded,
    Failed,
    Interrupted,
}

/**
 * 按会话及独占 seq 游标读取已结算步骤和真实回合终态，首次读取传 -1
 * 流式助手不推进游标；不返回正文、工具数据或错误详情
 */
pub(crate) fn read_messages(
    conn: &Connection,
    session: &str,
    after: i64,
    limit: usize,
) -> Result<Vec<SqliteMessageRow>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let has_legacy_messages: bool = conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type = 'table' AND name = 'message')")?
        .query_row([], |row| row.get(0))?;
    // V1 迁移保留原 message ID；用主键查重而非排除整个会话，迁移后的新步骤仍可计费
    // 已核对版本的 V1 迁移只额外合成 synthetic/system 消息，不合成 idle
    let legacy_filter = if has_legacy_messages {
        "AND NOT EXISTS (SELECT 1 FROM main.message AS legacy WHERE legacy.id = m.id)"
    } else {
        ""
    };
    // Fork 复制行的 ID 为 msg_<26 位事件 ID 主体>_<原 seq>，且沿用原 seq
    let sql = format!(
        "SELECT m.id, m.session_id, m.time_created, m.seq,
                CASE
                    WHEN m.type = 'assistant' THEN json_object(
                        'type', m.type,
                        'model', json_object(
                            'id', json_extract(m.data, '$.model.id'),
                            'providerID', json_extract(m.data, '$.model.providerID')
                        ),
                        'completed', json_extract(m.data, '$.time.completed'),
                        'cost', json_extract(m.data, '$.cost'),
                        'tokens', json_object(
                            'input', json_extract(m.data, '$.tokens.input'),
                            'output', json_extract(m.data, '$.tokens.output'),
                            'reasoning', json_extract(m.data, '$.tokens.reasoning'),
                            'cache', json_object(
                                'read', json_extract(m.data, '$.tokens.cache.read'),
                                'write', json_extract(m.data, '$.tokens.cache.write')
                            )
                        ),
                        'is_error', CASE json_type(m.data, '$.error') WHEN 'object' THEN 1 ELSE 0 END
                    )
                    ELSE json_object('type', m.type, 'outcome', json_extract(m.data, '$.outcome'))
                END
         FROM main.session_message AS m
         WHERE m.session_id = ?1 AND m.seq > ?2
           AND CASE m.type
               WHEN 'assistant' THEN CASE WHEN json_valid(m.data) THEN
                   json_type(m.data, '$.time.completed') = 'integer'
                   ELSE 0
               END
               WHEN 'idle' THEN CASE WHEN json_valid(m.data) THEN
                   json_extract(m.data, '$.outcome') IN ('succeeded', 'failed', 'interrupted')
                   ELSE 0
               END
               ELSE 0
           END
           AND NOT (
               substr(m.id, 1, 4) = 'msg_'
               AND substr(m.id, 5, 26) NOT GLOB '*[^0-9A-Za-z]*'
               AND substr(m.id, 31) = '_' || m.seq
           )
           {legacy_filter}
         ORDER BY m.seq LIMIT ?3"
    );
    let mut statement = conn.prepare_cached(&sql)?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = statement.query_map(params![session, after, limit], |row| {
        Ok(SqliteMessageRow {
            id: row.get(0)?,
            session_id: row.get(1)?,
            time_created: row.get(2)?,
            watermark: row.get(3)?,
            data: row.get(4)?,
        })
    })?;
    rows.collect()
}

/**
 * 从 V2 SQLite 批次提取已结算的助手步骤；辅助调用的残量由 Watcher 校准
 */
pub(crate) fn extract_tokens(batch: &AgentDataBatch) -> TokenExtraction {
    let AgentDataBatch::SqliteRows { rows, .. } = batch else {
        return TokenExtraction::default();
    };

    let mut logs = Vec::new();
    for row in rows {
        let Ok(ProjectedMessage::Assistant {
            model,
            completed: Some(_),
            cost: Some(cost),
            tokens: Some(tokens),
            is_error,
        }) = serde_json::from_str(&row.data)
        else {
            continue;
        };
        let Some(timestamp) = timestamp(row.time_created) else {
            continue;
        };
        let model_id = model
            .as_ref()
            .and_then(|value| value.id.as_deref())
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let provider = model
            .as_ref()
            .and_then(|value| value.provider_id.as_deref())
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let counts = [
            (TokenType::Input, tokens.input),
            (TokenType::Output, tokens.output + tokens.reasoning),
            (TokenType::CacheRead, tokens.cache.read),
            (TokenType::CacheCreate, tokens.cache.write),
        ];

        let make_log = |token_type, token_count, cost| TokenLog {
            id: None,
            agent_name: "opencode".into(),
            provider: provider.into(),
            model_id: model_id.into(),
            token_type,
            token_count,
            session_id: row.session_id.clone(),
            request_id: Some(format!("opencode-v2:{}", row.id)),
            latency_ms: None,
            is_error: is_error != 0,
            metadata: None,
            cost,
            timestamp: timestamp.clone(),
        };

        // Money.USD 的序列化值已经是美元；每个步骤只在一条日志上记成本
        let mut remaining_cost = Some(cost);
        for (token_type, count) in counts {
            let count = count.round() as i64;
            if count > 0 {
                logs.push(make_log(token_type, count, remaining_cost.take()));
            }
        }
        if let Some(cost) = remaining_cost.filter(|cost| *cost != 0.0) {
            // 计费端可能只提供金额，不能因为没有 token 而丢掉这笔成本
            logs.push(make_log(TokenType::Input, 0, Some(cost)));
        }
    }
    TokenExtraction::from_logs(logs)
}

/**
 * 只从真实 idle 投影提取终态；Watcher 把新观测的 time_busy 包装成 busy 行
 */
pub(crate) fn extract_behavior(batch: &AgentDataBatch) -> Vec<AgentBehaviorEvent> {
    let AgentDataBatch::SqliteRows { rows, .. } = batch else {
        return Vec::new();
    };

    rows.iter()
        .filter_map(|row| {
            let (kind, summary) = match serde_json::from_str(&row.data).ok()? {
                ProjectedMessage::Busy => (AgentBehaviorKind::TurnStarted, ""),
                ProjectedMessage::Idle {
                    outcome: Outcome::Succeeded,
                } => (
                    AgentBehaviorKind::RunCompleted,
                    "OpenCode finished the current turn",
                ),
                ProjectedMessage::Idle {
                    outcome: Outcome::Failed,
                } => (
                    AgentBehaviorKind::RunFailed,
                    "OpenCode failed the current turn",
                ),
                ProjectedMessage::Idle {
                    outcome: Outcome::Interrupted,
                } => (
                    AgentBehaviorKind::RunAborted,
                    "OpenCode stopped the current turn",
                ),
                ProjectedMessage::Assistant { .. } => return None,
            };
            Some(AgentBehaviorEvent::new(
                "opencode",
                row.session_id.as_deref()?,
                kind,
                timestamp(row.time_created)?,
                Some(format!("opencode-v2:{}", row.id)),
                None,
                summary,
            ))
        })
        .collect()
}

/**
 * 把投影的毫秒时间转换成保留毫秒的 RFC3339，无效值不使用当前时间替代
 */
fn timestamp(created_ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(created_ms)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATED: i64 = 1_780_000_000_123;
    const SESSION: &str = "ses_native";

    /**
     * 建立包含实际查询列及索引的内存投影表，可选 V1 共存
     */
    fn fixture(v1: bool) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message (session_id, seq);",
        )
        .unwrap();
        if v1 {
            conn.execute_batch("CREATE TABLE message (id TEXT PRIMARY KEY);")
                .unwrap();
        }
        conn
    }

    /**
     * 写入使用上游列拆分方式存储的单条投影消息
     */
    fn insert(conn: &Connection, id: &str, kind: &str, seq: i64, data: &str) {
        conn.execute(
            "INSERT INTO session_message VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![id, SESSION, kind, seq, CREATED + seq, data],
        )
        .unwrap();
    }

    /**
     * 将投影行包装成与 Watcher 相同的批次
     */
    fn batch(rows: Vec<SqliteMessageRow>) -> AgentDataBatch {
        AgentDataBatch::SqliteRows {
            agent_name: "opencode".into(),
            source_key: "opencode-v2:test".into(),
            db_path: "opencode.db".into(),
            rows,
            previous_watermark: None,
            next_watermark: None,
        }
    }

    #[test]
    fn reads_bounded_metadata_and_skips_legacy_and_fork_projections() {
        let conn = fixture(true);
        conn.execute("INSERT INTO message VALUES ('msg_legacy')", [])
            .unwrap();
        insert(
            &conn,
            "msg_legacy",
            "assistant",
            0,
            r#"{"time":{"created":1780000000123,"completed":1780000000200}}"#,
        );
        insert(
            &conn,
            "msg_abcdef123456ABCDEFGHIJKLMN_1",
            "assistant",
            1,
            r#"{"time":{"created":1780000000124,"completed":1780000000200}}"#,
        );
        insert(
            &conn,
            "msg_abcdef123456ABCDEFGHIJKLMN_2",
            "idle",
            2,
            r#"{"outcome":"succeeded"}"#,
        );
        insert(&conn, "msg_user", "user", 3, r#"{"text":"private"}"#);
        insert(
            &conn,
            "msg_synthetic",
            "synthetic",
            4,
            r#"{"text":"private","outcome":"succeeded"}"#,
        );
        insert(
            &conn,
            "msg_assistant",
            "assistant",
            5,
            r#"{"content":[{"type":"text","text":"private"}],"model":{"id":"m","providerID":"p"},"time":{"created":1780000000128,"completed":1780000000200}}"#,
        );
        insert(
            &conn,
            "msg_idle",
            "idle",
            10,
            r#"{"outcome":"failed","error":{"type":"unknown","message":"private"}}"#,
        );

        let first = read_messages(&conn, SESSION, -1, 1).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, "msg_assistant");
        assert_eq!(first[0].watermark, 5);
        assert_eq!(first[0].time_created, CREATED + 5);
        assert!(!first[0].data.contains("private"));

        let second = read_messages(&conn, SESSION, first[0].watermark, 1).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, "msg_idle");
        assert_eq!(second[0].watermark, 10);
        assert!(!second[0].data.contains("private"));
        assert!(read_messages(&conn, SESSION, 10, 1).unwrap().is_empty());
    }

    #[test]
    fn parses_each_completed_step_and_rereads_the_updated_tail() {
        let conn = fixture(false);
        insert(
            &conn,
            "msg_tool_step",
            "assistant",
            1,
            r#"{"model":{"id":"step-model","providerID":"step-provider","variant":"high"},"finish":"tool-calls","cost":0.031,"tokens":{"input":11,"output":7,"reasoning":3,"cache":{"read":5,"write":2}},"time":{"created":1780000000124,"completed":1780000000250}}"#,
        );
        insert(
            &conn,
            "msg_tail",
            "assistant",
            4,
            r#"{"model":{"id":"alternate-model","providerID":"alternate-provider"},"time":{"created":1780000000127}}"#,
        );
        let first_page = read_messages(&conn, SESSION, -1, 2).unwrap();
        assert_eq!(first_page.len(), 1);
        let after = first_page[0].watermark;
        assert_eq!(after, 1);
        assert!(read_messages(&conn, SESSION, after, 2).unwrap().is_empty());
        let first = extract_tokens(&batch(first_page));
        assert_eq!(first.logs.len(), 4);
        assert_eq!(first.logs[0].model_id, "step-model");
        assert_eq!(first.logs[0].provider, "step-provider");
        assert_eq!(first.logs[0].cost, Some(0.031));
        assert_eq!(first.logs[0].token_count, 11);
        assert_eq!(first.logs[1].token_count, 10);
        assert_eq!(first.logs[2].token_count, 5);
        assert_eq!(first.logs[3].token_count, 2);
        assert!(first.logs[1..].iter().all(|log| log.cost.is_none()));

        conn.execute(
            "UPDATE session_message SET data = ?1 WHERE id = 'msg_tail'",
            [r#"{"model":{"id":"alternate-model","providerID":"alternate-provider"},"error":{"type":"unknown","message":"private"},"finish":"error","cost":0,"tokens":{"input":0,"output":0,"reasoning":6,"cache":{"read":0,"write":0}},"time":{"created":1780000000127,"completed":1780000000290}}"#],
        )
        .unwrap();
        let tail = batch(read_messages(&conn, SESSION, after, 2).unwrap());
        let second = extract_tokens(&tail);
        assert_eq!(second.logs.len(), 1);
        assert_eq!(second.logs[0].token_type, TokenType::Output);
        assert_eq!(second.logs[0].token_count, 6);
        assert_eq!(second.logs[0].cost, Some(0.0));
        assert_eq!(second.logs[0].model_id, "alternate-model");
        assert_eq!(second.logs[0].provider, "alternate-provider");
        assert!(second.logs[0].is_error);
        assert_eq!(
            second.logs[0].request_id,
            extract_tokens(&tail).logs[0].request_id
        );
    }

    #[test]
    fn parses_real_idle_outcomes_and_busy_without_step_completion() {
        let conn = fixture(false);
        insert(
            &conn,
            "msg_step",
            "assistant",
            1,
            r#"{"finish":"stop","time":{"created":1780000000124,"completed":1780000000200}}"#,
        );
        insert(&conn, "msg_s", "idle", 4, r#"{"outcome":"succeeded"}"#);
        insert(&conn, "msg_f", "idle", 7, r#"{"outcome":"failed"}"#);
        insert(&conn, "msg_i", "idle", 9, r#"{"outcome":"interrupted"}"#);
        let mut rows = vec![SqliteMessageRow {
            id: format!("busy:{CREATED}"),
            session_id: Some(SESSION.into()),
            data: r#"{"type":"busy"}"#.into(),
            time_created: CREATED,
            watermark: -1,
        }];
        rows.extend(read_messages(&conn, SESSION, -1, 10).unwrap());
        let batch = batch(rows);
        let events = extract_behavior(&batch);
        assert_eq!(
            events.iter().map(|event| &event.kind).collect::<Vec<_>>(),
            [
                &AgentBehaviorKind::TurnStarted,
                &AgentBehaviorKind::RunCompleted,
                &AgentBehaviorKind::RunFailed,
                &AgentBehaviorKind::RunAborted,
            ]
        );
        assert_eq!(events[1].summary, "OpenCode finished the current turn");
        assert_eq!(events[2].summary, "OpenCode failed the current turn");
        assert_eq!(events[3].summary, "OpenCode stopped the current turn");
        let started_id = format!("opencode-v2:busy:{CREATED}");
        assert_eq!(
            events
                .iter()
                .map(|event| event.turn_id.as_deref())
                .collect::<Vec<_>>(),
            [
                Some(started_id.as_str()),
                Some("opencode-v2:msg_s"),
                Some("opencode-v2:msg_f"),
                Some("opencode-v2:msg_i"),
            ]
        );
        assert_eq!(events, extract_behavior(&batch));
        assert!(extract_tokens(&batch).logs.is_empty());
    }

    #[test]
    fn accepts_an_early_v2_terminal_from_the_session_summary() {
        // v2.0.0 尚未记录 idle 消息，由 Watcher 为 time_idle 提供兼容行
        let batch = batch(vec![SqliteMessageRow {
            id: format!("idle:{CREATED}"),
            session_id: Some(SESSION.into()),
            data: r#"{"type":"idle","outcome":"failed"}"#.into(),
            time_created: CREATED,
            watermark: -1,
        }]);
        let events = extract_behavior(&batch);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentBehaviorKind::RunFailed);
        let turn_id = format!("opencode-v2:idle:{CREATED}");
        assert_eq!(events[0].turn_id.as_deref(), Some(turn_id.as_str()));
        assert_eq!(events[0].timestamp, "2026-05-28T20:26:40.123Z");
    }
}
