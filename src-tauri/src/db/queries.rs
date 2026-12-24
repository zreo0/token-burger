use std::collections::HashMap;

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};

use crate::adapters::{ExternalSqliteCursor, TokenLog};
use crate::types::{AppSettings, TokenSummary};

const BATCH_SIZE: usize = 1000;

/**
 * 根据文件路径返回 Claude 解析版本标记，用于一次性重算已有日志
 */
pub(crate) fn claude_parser_marker(path: &str) -> String {
    format!("claude-parser-v2:{path}")
}

/**
 * 原子写入重算后的 Claude 日志、文件位置和版本标记，失败时允许下次重试
 */
pub(crate) fn reindex_claude_file(
    conn: &Connection,
    logs: &[TokenLog],
    file_path: &str,
    offset: u64,
) -> Result<(), rusqlite::Error> {
    let tx = conn.unchecked_transaction()?;
    for chunk in logs.chunks(BATCH_SIZE) {
        insert_token_log_chunk(&tx, chunk, INSERT_TOKEN_LOG_SQL)?;
    }
    update_offset(&tx, file_path, offset)?;
    update_offset(&tx, &claude_parser_marker(file_path), 0)?;
    tx.commit()
}

// Codex 升级后重读时只识别旧键，不改写旧记录；新事件仍按会话身份独立去重
const INSERT_TOKEN_LOG_SQL: &str = "
    INSERT INTO token_logs
    (agent_name, provider, model_id, token_type, token_count,
     session_id, request_id, latency_ms, is_error, metadata, cost, timestamp)
    SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
    WHERE NOT (
        ?1 = 'codex' AND COALESCE(?7 LIKE 'codex:%', 0)
        AND EXISTS (
            SELECT 1 FROM token_logs
            WHERE agent_name = 'codex' AND token_type = ?4
                AND request_id = 'codex-' || ?12 || '-' || ?4
        )
    )
    ON CONFLICT(request_id, token_type) DO UPDATE SET
        agent_name = excluded.agent_name,
        provider = excluded.provider,
        model_id = excluded.model_id,
        token_count = excluded.token_count,
        session_id = excluded.session_id,
        latency_ms = excluded.latency_ms,
        is_error = excluded.is_error,
        metadata = excluded.metadata,
        cost = excluded.cost,
        timestamp = excluded.timestamp
    WHERE (token_logs.agent_name = 'codex' AND token_logs.model_id = 'codex')
       OR (token_logs.agent_name = 'claude-code' AND excluded.agent_name = 'claude-code'
           AND excluded.request_id LIKE 'claude:%'
           AND (COALESCE(json_extract(token_logs.metadata, '$.claude_incomplete'), 0) = 1
                OR (COALESCE(json_extract(excluded.metadata, '$.claude_incomplete'), 0) = 0
                    AND julianday(excluded.timestamp) >= julianday(token_logs.timestamp))))
";

const UPSERT_TOKEN_LOG_SQL: &str = "
    INSERT INTO token_logs
    (agent_name, provider, model_id, token_type, token_count,
     session_id, request_id, latency_ms, is_error, metadata, cost, timestamp)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
    ON CONFLICT(request_id, token_type) DO UPDATE SET
        agent_name = excluded.agent_name,
        provider = excluded.provider,
        model_id = excluded.model_id,
        token_count = excluded.token_count,
        session_id = excluded.session_id,
        latency_ms = excluded.latency_ms,
        is_error = excluded.is_error,
        metadata = excluded.metadata,
        cost = excluded.cost,
        timestamp = excluded.timestamp
";

pub fn get_enabled_agents(conn: &Connection) -> Vec<String> {
    let defaults = AppSettings::default();
    let enabled_str = get_setting(conn, "enabled_agents").unwrap_or(None);

    match enabled_str {
        Some(s) => serde_json::from_str(&s).unwrap_or(defaults.enabled_agents),
        None => defaults.enabled_agents,
    }
}

fn insert_token_log_chunk(
    conn: &Connection,
    logs: &[TokenLog],
    sql: &str,
) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare_cached(sql)?;

    for log in logs {
        let token_type_str = serde_json::to_value(&log.token_type)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "input".to_string());

        // 仅替换仍可从源日志确认的旧 uuid 记录，保留已无源文件的历史数据
        if log.agent_name == "claude-code" {
            if let Some(legacy) = log
                .metadata
                .as_deref()
                .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
                .and_then(|value| {
                    value
                        .get("claude_legacy_id")
                        .and_then(|id| id.as_str())
                        .map(str::to_owned)
                })
            {
                conn.execute(
                    "DELETE FROM token_logs WHERE agent_name = 'claude-code' AND request_id = ?1 AND token_type = ?2",
                    params![format!("{legacy}-{token_type_str}"), token_type_str],
                )?;
            }
        }

        stmt.execute(params![
            log.agent_name,
            log.provider,
            log.model_id,
            token_type_str,
            log.token_count,
            log.session_id,
            log.request_id,
            log.latency_ms,
            log.is_error as i32,
            log.metadata,
            log.cost,
            log.timestamp,
        ])?;
    }

    Ok(())
}

/// 批量插入 TokenLog（1000 条分批事务）
pub fn batch_insert_token_logs(
    conn: &Connection,
    logs: &[TokenLog],
) -> Result<(), rusqlite::Error> {
    for chunk in logs.chunks(BATCH_SIZE) {
        let tx = conn.unchecked_transaction()?;
        insert_token_log_chunk(&tx, chunk, INSERT_TOKEN_LOG_SQL)?;
        tx.commit()?;
    }
    Ok(())
}

/// 批量插入 TokenLog 并在同一事务内推进 offset。
#[allow(dead_code)]
pub fn batch_insert_token_logs_and_update_offset(
    conn: &Connection,
    logs: &[TokenLog],
    file_path: &str,
    offset: u64,
) -> Result<(), rusqlite::Error> {
    let tx = conn.unchecked_transaction()?;

    for chunk in logs.chunks(BATCH_SIZE) {
        insert_token_log_chunk(&tx, chunk, INSERT_TOKEN_LOG_SQL)?;
    }
    update_offset(&tx, file_path, offset)?;

    tx.commit()?;
    Ok(())
}

/// 批量插入 TokenLog 并在同一事务内推进外部 SQLite cursor。
pub fn batch_insert_token_logs_and_update_sqlite_cursors(
    conn: &Connection,
    logs: &[TokenLog],
    cursors: &[ExternalSqliteCursor],
) -> Result<(), rusqlite::Error> {
    let tx = conn.unchecked_transaction()?;

    for chunk in logs.chunks(BATCH_SIZE) {
        insert_token_log_chunk(&tx, chunk, UPSERT_TOKEN_LOG_SQL)?;
    }
    upsert_external_sqlite_cursors(&tx, cursors)?;

    tx.commit()?;
    Ok(())
}

/// 获取指定时间范围的 token 汇总
#[cfg(test)]
pub fn get_token_summary(conn: &Connection, range: &str) -> Result<TokenSummary, rusqlite::Error> {
    get_token_summary_filtered(conn, range, None)
}

pub fn get_token_summary_for_agents(
    conn: &Connection,
    range: &str,
    enabled_agents: &[String],
) -> Result<TokenSummary, rusqlite::Error> {
    get_token_summary_filtered(conn, range, Some(enabled_agents))
}

fn get_token_summary_filtered(
    conn: &Connection,
    range: &str,
    enabled_agents: Option<&[String]>,
) -> Result<TokenSummary, rusqlite::Error> {
    let time_filter = match range {
        "today" => "date(timestamp, 'localtime') = date('now', 'localtime')",
        "7d" => "datetime(timestamp, 'localtime') >= datetime('now', 'localtime', 'start of day', '-6 days') AND unixepoch(timestamp) <= unixepoch('now')",
        "30d" => "datetime(timestamp, 'localtime') >= datetime('now', 'localtime', 'start of day', '-29 days') AND unixepoch(timestamp) <= unixepoch('now')",
        _ => "date(timestamp, 'localtime') = date('now', 'localtime')",
    };
    let agent_filter = build_agent_filter(enabled_agents);

    let sql = format!(
        "SELECT token_type, COALESCE(SUM(token_count), 0)
         FROM token_logs WHERE {}{} GROUP BY token_type",
        time_filter, agent_filter
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(agent_params(enabled_agents)), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;

    let mut input = 0i64;
    let mut cache_create = 0i64;
    let mut cache_read = 0i64;
    let mut output = 0i64;

    for row in rows {
        let (token_type, count) = row?;
        match token_type.as_str() {
            "input" => input = count,
            "cache_create" => cache_create = count,
            "cache_read" => cache_read = count,
            "output" => output = count,
            _ => {}
        }
    }

    // 按 agent 分组
    let by_agent = get_grouped_summary(conn, time_filter, "agent_name", enabled_agents)?;
    // 按 model 分组
    let by_model = get_grouped_summary(conn, time_filter, "model_id", enabled_agents)?;
    let agent_cost = get_agent_cost_summary_filtered(conn, range, enabled_agents)?;

    Ok(TokenSummary {
        input,
        cache_create,
        cache_read,
        output,
        total: input + cache_create + cache_read + output,
        agent_cost,
        by_agent,
        by_model,
    })
}

/**
 * 从统计库按小时或本地自然日聚合，参数为范围、启用 Agent 和查询时刻
 * 返回补零后的趋势与上一周期同期统计；今天只统计到查询时刻
 */
pub fn get_token_trend_for_agents(
    conn: &Connection,
    range: &str,
    enabled_agents: &[String],
    now: &str,
) -> Result<crate::types::TokenTrend, rusqlite::Error> {
    use crate::types::{TokenBreakdown, TokenTrend, TokenTrendBucket};

    let end: i64 = conn.query_row("SELECT unixepoch(?1)", [now], |row| row.get(0))?;
    let days = match range {
        "7d" => 7,
        "30d" => 30,
        _ => 0,
    };
    let (start, previous_start, previous_end, step) = match range {
        "7d" | "30d" => {
            let (start, previous_start, previous_end) = conn.query_row(
                "SELECT unixepoch(?1, 'localtime', 'start of day', ?2, 'utc'),
                        unixepoch(?1, 'localtime', 'start of day', ?3, 'utc'),
                        unixepoch(?1, 'localtime', ?4, 'utc')",
                params![
                    now,
                    format!("-{} days", days - 1),
                    format!("-{} days", days * 2 - 1),
                    format!("-{days} days")
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?;
            (start, previous_start, previous_end, 86400)
        }
        _ => {
            let (start, previous_start, previous_end) = conn.query_row(
                "SELECT unixepoch(?1, 'localtime', 'start of day', 'utc'),
                        unixepoch(?1, 'localtime', 'start of day', '-1 day', 'utc'),
                        unixepoch(?1, 'localtime', '-1 day', 'utc')",
                [now],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?;
            (start, previous_start, previous_end, 3600)
        }
    };
    // 每个日桶独立换算本地午夜，夏令时切换日可以是 23 或 25 小时
    let buckets = if days > 0 {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE days(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM days WHERE n + 1 < ?2)
             SELECT unixepoch(?1, 'unixepoch', 'localtime', '+' || n || ' days', 'utc'),
                    unixepoch(?1, 'unixepoch', 'localtime', '+' || (n + 1) || ' days', 'utc')
             FROM days ORDER BY n",
        )?;
        let rows = stmt.query_map(params![start, days], |row| {
            Ok(TokenTrendBucket {
                start: row.get(0)?,
                end: row.get(1)?,
                by_model: HashMap::new(),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    } else {
        (start..end.max(start + 1))
            .step_by(step as usize)
            .map(|time| TokenTrendBucket {
                start: time,
                end: (time + step).min(end),
                by_model: HashMap::new(),
            })
            .collect()
    };
    let mut result = TokenTrend {
        buckets,
        previous_by_model: HashMap::new(),
        comparison_available: false,
    };
    let bucket_index = if days > 0 {
        format!("CAST(julianday(date(timestamp, 'localtime')) - julianday(date({start}, 'unixepoch', 'localtime')) AS INTEGER)")
    } else {
        format!("CAST((unixepoch(timestamp) - {start}) / {step} AS INTEGER)")
    };
    let agent_filter = build_agent_filter(Some(enabled_agents));
    // Unix 时间比较能正确处理日志中不同的 RFC3339 时区偏移
    let sql = format!(
        "SELECT CASE WHEN unixepoch(timestamp) >= {start}
                     THEN {bucket_index}
                     ELSE -1 END AS bucket,
                model_id, token_type, SUM(token_count), COALESCE(SUM(cost), 0.0)
         FROM token_logs
         WHERE ((unixepoch(timestamp) >= {start} AND unixepoch(timestamp) <= {end})
             OR (unixepoch(timestamp) >= {previous_start} AND unixepoch(timestamp) < {previous_end}))
             {agent_filter}
         GROUP BY bucket, model_id, token_type"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params_from_iter(agent_params(Some(enabled_agents))),
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, f64>(4)?,
            ))
        },
    )?;
    for row in rows {
        let (bucket, model, token_type, count, cost) = row?;
        let models = if bucket < 0 {
            &mut result.previous_by_model
        } else {
            // 最后一个边界时刻归入末桶，避免多出一个零宽度时间桶
            let index = (bucket as usize).min(result.buckets.len() - 1);
            &mut result.buckets[index].by_model
        };
        let entry: &mut TokenBreakdown = models.entry(model).or_default();
        entry.agent_cost += cost;
        match token_type.as_str() {
            "input" => entry.input += count,
            "cache_create" => entry.cache_create += count,
            "cache_read" => entry.cache_read += count,
            "output" => entry.output += count,
            _ => {}
        }
    }
    result.comparison_available = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM token_logs WHERE unixepoch(timestamp) <= {previous_start}{agent_filter})"),
        params_from_iter(agent_params(Some(enabled_agents))),
        |row| row.get(0),
    )?;
    Ok(result)
}

/// 获取指定时间范围内 agent 自带 cost 的汇总
#[cfg(test)]
pub fn get_agent_cost_summary(conn: &Connection, range: &str) -> Result<f64, rusqlite::Error> {
    get_agent_cost_summary_filtered(conn, range, None)
}

fn get_agent_cost_summary_filtered(
    conn: &Connection,
    range: &str,
    enabled_agents: Option<&[String]>,
) -> Result<f64, rusqlite::Error> {
    let time_filter = match range {
        "today" => "date(timestamp, 'localtime') = date('now', 'localtime')",
        "7d" => "datetime(timestamp, 'localtime') >= datetime('now', 'localtime', 'start of day', '-6 days') AND unixepoch(timestamp) <= unixepoch('now')",
        "30d" => "datetime(timestamp, 'localtime') >= datetime('now', 'localtime', 'start of day', '-29 days') AND unixepoch(timestamp) <= unixepoch('now')",
        _ => "date(timestamp, 'localtime') = date('now', 'localtime')",
    };
    let agent_filter = build_agent_filter(enabled_agents);

    let sql = format!(
        "SELECT COALESCE(SUM(cost), 0.0) FROM token_logs WHERE {}{} AND cost IS NOT NULL",
        time_filter, agent_filter
    );

    conn.query_row(
        &sql,
        params_from_iter(agent_params(enabled_agents)),
        |row| row.get(0),
    )
}

/// 按指定字段分组查询 token 汇总
fn get_grouped_summary(
    conn: &Connection,
    time_filter: &str,
    group_field: &str,
    enabled_agents: Option<&[String]>,
) -> Result<HashMap<String, crate::types::TokenBreakdown>, rusqlite::Error> {
    let agent_filter = build_agent_filter(enabled_agents);
    let sql = format!(
        "SELECT {}, token_type, COALESCE(SUM(token_count), 0), COALESCE(SUM(cost), 0.0)
         FROM token_logs WHERE {}{} GROUP BY {}, token_type",
        group_field, time_filter, agent_filter, group_field
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(agent_params(enabled_agents)), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, f64>(3)?,
        ))
    })?;

    let mut result: HashMap<String, crate::types::TokenBreakdown> = HashMap::new();
    for row in rows {
        let (key, token_type, count, cost) = row?;
        let entry = result.entry(key).or_default();
        entry.agent_cost += cost;
        match token_type.as_str() {
            "input" => entry.input = count,
            "cache_create" => entry.cache_create = count,
            "cache_read" => entry.cache_read = count,
            "output" => entry.output = count,
            _ => {}
        }
    }
    Ok(result)
}

fn build_agent_filter(enabled_agents: Option<&[String]>) -> String {
    match enabled_agents {
        Some([]) => " AND 1 = 0".to_string(),
        Some(agents) => {
            let placeholders = std::iter::repeat_n("?", agents.len())
                .collect::<Vec<_>>()
                .join(", ");
            format!(" AND agent_name IN ({})", placeholders)
        }
        None => String::new(),
    }
}

fn agent_params(enabled_agents: Option<&[String]>) -> Vec<&str> {
    enabled_agents
        .map(|agents| agents.iter().map(String::as_str).collect())
        .unwrap_or_default()
}

/// 清理数据
pub fn clear_data(conn: &Connection, keep_days: Option<u32>) -> Result<(), rusqlite::Error> {
    match keep_days {
        Some(days) => {
            conn.execute(
                &format!(
                    "DELETE FROM token_logs WHERE datetime(timestamp, 'localtime') < datetime('now', '-{} days', 'localtime')",
                    days
                ),
                [],
            )?;
        }
        None => {
            conn.execute("DELETE FROM token_logs", [])?;
            conn.execute("DELETE FROM file_offsets", [])?;
            conn.execute("DELETE FROM external_sqlite_cursors", [])?;
        }
    }
    Ok(())
}

/// 判断指定外部 SQLite source 是否已经建立 per-session cursor。
#[allow(dead_code)]
pub fn has_external_sqlite_cursors(
    conn: &Connection,
    source_key: &str,
) -> Result<bool, rusqlite::Error> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM external_sqlite_cursors WHERE source_key = ?1",
        params![source_key],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// 读取指定外部 SQLite source 的全部 session cursor。
pub fn get_external_sqlite_cursors(
    conn: &Connection,
    source_key: &str,
) -> Result<Vec<ExternalSqliteCursor>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT source_key, session_id, created_time, created_id, updated_time
         FROM external_sqlite_cursors
         WHERE source_key = ?1
         ORDER BY session_id ASC",
    )?;
    let rows = stmt.query_map(params![source_key], |row| {
        Ok(ExternalSqliteCursor {
            source_key: row.get(0)?,
            session_id: row.get(1)?,
            created_time: row.get(2)?,
            created_id: row.get(3)?,
            updated_time: row.get(4)?,
        })
    })?;

    rows.collect()
}

/// 读取指定外部 SQLite source/session 的 cursor。
#[allow(dead_code)]
pub fn get_external_sqlite_cursor(
    conn: &Connection,
    source_key: &str,
    session_id: &str,
) -> Result<Option<ExternalSqliteCursor>, rusqlite::Error> {
    conn.query_row(
        "SELECT source_key, session_id, created_time, created_id, updated_time
         FROM external_sqlite_cursors
         WHERE source_key = ?1 AND session_id = ?2",
        params![source_key, session_id],
        |row| {
            Ok(ExternalSqliteCursor {
                source_key: row.get(0)?,
                session_id: row.get(1)?,
                created_time: row.get(2)?,
                created_id: row.get(3)?,
                updated_time: row.get(4)?,
            })
        },
    )
    .optional()
}

/// 批量 upsert 外部 SQLite source 的 per-session cursor。
pub fn upsert_external_sqlite_cursors(
    conn: &Connection,
    cursors: &[ExternalSqliteCursor],
) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO external_sqlite_cursors
         (source_key, session_id, created_time, created_id, updated_time, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP)
         ON CONFLICT(source_key, session_id) DO UPDATE SET
             created_time = excluded.created_time,
             created_id = excluded.created_id,
             updated_time = excluded.updated_time,
             updated_at = CURRENT_TIMESTAMP",
    )?;

    for cursor in cursors {
        stmt.execute(params![
            cursor.source_key,
            cursor.session_id,
            cursor.created_time,
            cursor.created_id,
            cursor.updated_time,
        ])?;
    }

    Ok(())
}

/// 获取文件偏移量
#[allow(dead_code)]
pub fn get_offset(conn: &Connection, file_path: &str) -> Result<Option<u64>, rusqlite::Error> {
    let mut stmt = conn.prepare("SELECT last_offset FROM file_offsets WHERE file_path = ?1")?;
    let result = stmt
        .query_row(params![file_path], |row| row.get::<_, i64>(0))
        .ok()
        .map(|v| v as u64);
    Ok(result)
}

/// 更新文件偏移量
#[allow(dead_code)]
pub fn update_offset(
    conn: &Connection,
    file_path: &str,
    offset: u64,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT OR REPLACE INTO file_offsets (file_path, last_offset, updated_at)
         VALUES (?1, ?2, CURRENT_TIMESTAMP)",
        params![file_path, offset as i64],
    )?;
    Ok(())
}

/// 获取单个设置
pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>, rusqlite::Error> {
    let mut stmt = conn.prepare("SELECT value FROM app_settings WHERE key = ?1")?;
    let result = stmt
        .query_row(params![key], |row| row.get::<_, String>(0))
        .ok();
    Ok(result)
}

/// 设置单个设置值
pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT OR REPLACE INTO app_settings (key, value, updated_at)
         VALUES (?1, ?2, CURRENT_TIMESTAMP)",
        params![key, value],
    )?;
    Ok(())
}

/// 获取所有设置
#[allow(dead_code)]
pub fn get_all_settings(conn: &Connection) -> Result<HashMap<String, String>, rusqlite::Error> {
    let mut stmt = conn.prepare("SELECT key, value FROM app_settings")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;

    let mut settings = HashMap::new();
    for row in rows {
        let (key, value) = row?;
        settings.insert(key, value);
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{TokenLog, TokenType};
    use chrono::{Datelike, Duration, Local, LocalResult, TimeZone, Utc};

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::db::SCHEMA_SQL).unwrap();
        conn
    }

    /**
     * 验证今日趋势的时区归桶、同期截止、补零及启用 Agent 过滤
     */
    #[test]
    fn token_trend_today_matches_elapsed_previous_day() {
        let conn = setup_db();
        let now = Local.with_ymd_and_hms(2026, 10, 5, 12, 30, 0).unwrap();
        let start = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .unwrap();
        let previous_start = start - Duration::days(1);
        let logs = [
            make_log_at(
                "codex",
                "model",
                TokenType::Input,
                10,
                "prior-start",
                previous_start.to_rfc3339(),
            ),
            make_log_at(
                "codex",
                "model",
                TokenType::Output,
                20,
                "prior-before",
                (now - Duration::days(1) - Duration::seconds(1)).to_rfc3339(),
            ),
            make_log_at(
                "codex",
                "model",
                TokenType::Input,
                999,
                "prior-after",
                (now - Duration::days(1) + Duration::seconds(1)).to_rfc3339(),
            ),
            make_log_at(
                "codex",
                "model",
                TokenType::CacheRead,
                100,
                "current",
                (start + Duration::hours(2))
                    .with_timezone(&Utc)
                    .to_rfc3339(),
            ),
            make_log_at(
                "codex",
                "model",
                TokenType::Output,
                50,
                "now",
                now.to_rfc3339(),
            ),
            make_log_at(
                "codex",
                "model",
                TokenType::Output,
                999,
                "future",
                (now + Duration::seconds(1)).to_rfc3339(),
            ),
            make_log_at(
                "disabled",
                "model",
                TokenType::Input,
                999,
                "disabled",
                start.to_rfc3339(),
            ),
        ];
        batch_insert_token_logs(&conn, &logs).unwrap();
        let result =
            get_token_trend_for_agents(&conn, "today", &["codex".into()], &now.to_rfc3339())
                .unwrap();
        assert_eq!(result.buckets.len(), 13);
        assert!(result.buckets[0].by_model.is_empty());
        assert_eq!(result.buckets[2].by_model["model"].cache_read, 100);
        assert_eq!(result.buckets[12].by_model["model"].output, 50);
        assert_eq!(result.previous_by_model["model"].input, 10);
        assert_eq!(result.previous_by_model["model"].output, 20);
        assert!(result.comparison_available);
        let empty = get_token_trend_for_agents(&conn, "today", &[], &now.to_rfc3339()).unwrap();
        assert!(empty
            .buckets
            .iter()
            .all(|bucket| bucket.by_model.is_empty()));
        assert!(!empty.comparison_available);
    }

    /**
     * 验证自然日边界、跨时区归桶、同期截止与费用保留，可在不同时区运行
     */
    #[test]
    fn token_trend_calendar_days_keep_midnight_boundaries() {
        for (month, day, hour) in [(10, 5, 12), (3, 10, 12), (11, 3, 0)] {
            let now = Local
                .with_ymd_and_hms(2026, month, day, hour, 0, 0)
                .unwrap();
            for (range, days) in [("7d", 7), ("30d", 30)] {
                let conn = setup_db();
                let start_date = now.date_naive() - chrono::Days::new(days - 1);
                let midnight = |date: chrono::NaiveDate| {
                    date.and_hms_opt(0, 0, 0)
                        .unwrap()
                        .and_local_timezone(Local)
                        .unwrap()
                };
                let start = midnight(start_date);
                let next = midnight(start_date.succ_opt().unwrap());
                let previous_start = midnight(start_date - chrono::Days::new(days));
                let previous_end = (now.naive_local() - chrono::Days::new(days))
                    .and_local_timezone(Local)
                    .unwrap();
                let cases = [
                    ("before", start - Duration::seconds(1), 999),
                    ("first", start, 100),
                    ("last-second", next - Duration::seconds(1), 1),
                    ("next-midnight", next, 20),
                    ("now", now, 30),
                    ("future", now + Duration::seconds(1), 999),
                    ("previous-start", previous_start, 40),
                    ("previous-last", previous_end - Duration::seconds(1), 50),
                    ("previous-cutoff", previous_end, 999),
                ];
                let mut logs = cases
                    .into_iter()
                    .map(|(id, time, count)| {
                        make_log_at(
                            "codex",
                            "model",
                            TokenType::Input,
                            count,
                            id,
                            time.with_timezone(&Utc).to_rfc3339(),
                        )
                    })
                    .collect::<Vec<_>>();
                logs[1].cost = Some(0.25);
                batch_insert_token_logs(&conn, &logs).unwrap();
                let trend =
                    get_token_trend_for_agents(&conn, range, &["codex".into()], &now.to_rfc3339())
                        .unwrap();
                assert_eq!(trend.buckets.len(), days as usize);
                for (index, bucket) in trend.buckets.iter().enumerate() {
                    let date = start_date + chrono::Days::new(index as u64);
                    assert_eq!(bucket.start, midnight(date).timestamp());
                    assert_eq!(bucket.end, midnight(date.succ_opt().unwrap()).timestamp());
                }
                assert_eq!(trend.buckets[0].by_model["model"].input, 101);
                assert_eq!(trend.buckets[0].by_model["model"].agent_cost, 0.25);
                assert_eq!(trend.buckets[1].by_model["model"].input, 20);
                assert_eq!(trend.buckets.last().unwrap().by_model["model"].input, 30);
                assert_eq!(trend.previous_by_model["model"].input, 90);
                assert!(trend.comparison_available);
            }
        }
    }

    fn make_log(agent: &str, model: &str, tt: TokenType, count: i64, req_id: &str) -> TokenLog {
        make_log_at(
            agent,
            model,
            tt,
            count,
            req_id,
            chrono::Local::now()
                .format("%Y-%m-%dT%H:%M:%S%:z")
                .to_string(),
        )
    }

    fn make_log_at(
        agent: &str,
        model: &str,
        tt: TokenType,
        count: i64,
        req_id: &str,
        timestamp: String,
    ) -> TokenLog {
        TokenLog {
            id: None,
            agent_name: agent.into(),
            provider: "TestProvider".into(),
            model_id: model.into(),
            token_type: tt,
            token_count: count,
            session_id: Some("sess-1".into()),
            request_id: Some(req_id.into()),
            latency_ms: None,
            is_error: false,
            metadata: None,
            cost: None,
            timestamp,
        }
    }

    fn local_time_for_today(hour: u32, min: u32, sec: u32) -> chrono::DateTime<Local> {
        let today = Local::now().date_naive();
        match Local.with_ymd_and_hms(today.year(), today.month(), today.day(), hour, min, sec) {
            LocalResult::Single(time) => time,
            LocalResult::Ambiguous(earliest, _) => earliest,
            LocalResult::None => panic!("本地时间不存在"),
        }
    }

    #[test]
    fn test_batch_insert_and_dedup() {
        let conn = setup_db();
        let logs = vec![
            make_log(
                "claude-code",
                "claude-3-7-sonnet",
                TokenType::Input,
                100,
                "req-1",
            ),
            make_log(
                "claude-code",
                "claude-3-7-sonnet",
                TokenType::Output,
                50,
                "req-1",
            ),
            make_log(
                "claude-code",
                "claude-3-7-haiku",
                TokenType::Input,
                120,
                "req-1",
            ),
        ];

        batch_insert_token_logs(&conn, &logs).unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM token_logs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);

        let updated: (String, i64) = conn
            .query_row(
                "SELECT model_id, token_count FROM token_logs WHERE request_id = 'req-1' AND token_type = 'input'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(updated, ("claude-3-7-sonnet".into(), 100));
    }

    #[test]
    fn test_codex_fallback_model_can_be_corrected() {
        let conn = setup_db();
        let logs = vec![
            make_log("codex", "codex", TokenType::Input, 100, "req-1"),
            make_log("codex", "gpt-5.5", TokenType::Input, 120, "req-1"),
        ];

        batch_insert_token_logs(&conn, &logs).unwrap();

        let updated: (String, i64) = conn
            .query_row(
                "SELECT model_id, token_count FROM token_logs WHERE request_id = 'req-1' AND token_type = 'input'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(updated, ("gpt-5.5".into(), 120));
    }

    #[test]
    fn test_token_summary() {
        let conn = setup_db();
        let logs = vec![
            make_log(
                "claude-code",
                "claude-3-7-sonnet",
                TokenType::Input,
                1000,
                "req-1",
            ),
            make_log(
                "claude-code",
                "claude-3-7-sonnet",
                TokenType::Output,
                200,
                "req-1",
            ),
            make_log("codex", "gpt-4o", TokenType::Input, 500, "req-2"),
        ];
        batch_insert_token_logs(&conn, &logs).unwrap();

        let summary = get_token_summary(&conn, "today").unwrap();
        assert_eq!(summary.input, 1500);
        assert_eq!(summary.output, 200);
        assert_eq!(summary.total, 1700);
        assert_eq!(summary.agent_cost, 0.0);
        assert!(summary.by_agent.contains_key("claude-code"));
        assert!(summary.by_model.contains_key("gpt-4o"));
    }

    #[test]
    fn test_token_summary_filters_enabled_agents() {
        let conn = setup_db();
        let logs = vec![
            make_log(
                "claude-code",
                "claude-3-7-sonnet",
                TokenType::Input,
                1000,
                "req-1",
            ),
            make_log("codex", "gpt-5.5", TokenType::Input, 500, "req-2"),
            make_log("codex", "gpt-5.5", TokenType::Output, 200, "req-2"),
        ];
        batch_insert_token_logs(&conn, &logs).unwrap();

        let enabled = vec!["codex".to_string()];
        let summary = get_token_summary_for_agents(&conn, "today", &enabled).unwrap();

        assert_eq!(summary.input, 500);
        assert_eq!(summary.output, 200);
        assert_eq!(summary.total, 700);
        assert!(!summary.by_agent.contains_key("claude-code"));
        assert!(summary.by_agent.contains_key("codex"));
        assert!(summary.by_model.contains_key("gpt-5.5"));

        let disabled_all = get_token_summary_for_agents(&conn, "today", &[]).unwrap();
        assert_eq!(disabled_all.total, 0);
        assert!(disabled_all.by_agent.is_empty());
        assert!(disabled_all.by_model.is_empty());
    }

    #[test]
    fn test_today_summary_uses_local_day_for_utc_timestamps() {
        let conn = setup_db();
        let local_start = local_time_for_today(0, 30, 0);
        let previous_day = local_start - Duration::hours(1);

        let logs = vec![
            make_log_at(
                "codex",
                "codex",
                TokenType::Input,
                100,
                "req-today",
                local_start.with_timezone(&Utc).to_rfc3339(),
            ),
            make_log_at(
                "codex",
                "codex",
                TokenType::Input,
                900,
                "req-yesterday",
                previous_day.with_timezone(&Utc).to_rfc3339(),
            ),
        ];
        batch_insert_token_logs(&conn, &logs).unwrap();

        let summary = get_token_summary(&conn, "today").unwrap();
        assert_eq!(summary.input, 100);
        assert_eq!(summary.total, 100);
    }

    #[test]
    fn test_calendar_ranges_match_summary_and_trend() {
        let conn = setup_db();
        let now = Local::now();
        let start = (now.date_naive() - chrono::Days::new(6))
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .unwrap();
        let mut first = make_log_at(
            "codex",
            "model",
            TokenType::Input,
            100,
            "first",
            start.to_rfc3339(),
        );
        first.cost = Some(0.25);
        let logs = vec![
            first,
            make_log_at(
                "codex",
                "model",
                TokenType::Input,
                900,
                "before",
                (start - Duration::seconds(1)).to_rfc3339(),
            ),
            make_log_at(
                "codex",
                "model",
                TokenType::Input,
                999,
                "future",
                (now + Duration::days(1)).to_rfc3339(),
            ),
        ];
        batch_insert_token_logs(&conn, &logs).unwrap();
        for (range, expected) in [("7d", 100), ("30d", 1000)] {
            let summary = get_token_summary(&conn, range).unwrap();
            let trend =
                get_token_trend_for_agents(&conn, range, &["codex".into()], &now.to_rfc3339())
                    .unwrap();
            let trend_total: i64 = trend
                .buckets
                .iter()
                .flat_map(|bucket| bucket.by_model.values())
                .map(|entry| entry.input)
                .sum();
            assert_eq!(summary.total, expected);
            assert_eq!(summary.by_model["model"].input, expected);
            assert_eq!(summary.by_agent["codex"].input, expected);
            assert_eq!(summary.agent_cost, 0.25);
            assert_eq!(trend_total, summary.total);
        }
    }

    #[test]
    fn test_agent_cost_summary() {
        let conn = setup_db();
        let mut input_log = make_log("opencode", "gpt-4.1", TokenType::Input, 100, "req-1");
        input_log.cost = Some(0.25);
        let output_log = make_log("opencode", "gpt-4.1", TokenType::Output, 50, "req-1");

        batch_insert_token_logs(&conn, &[input_log, output_log]).unwrap();

        let summary = get_token_summary(&conn, "today").unwrap();
        assert_eq!(summary.agent_cost, 0.25);
        assert_eq!(summary.by_agent.get("opencode").unwrap().agent_cost, 0.25);
        assert_eq!(summary.by_model.get("gpt-4.1").unwrap().agent_cost, 0.25);
        assert_eq!(get_agent_cost_summary(&conn, "today").unwrap(), 0.25);
    }

    #[test]
    fn test_settings_crud() {
        let conn = setup_db();

        // 初始为空
        assert!(get_setting(&conn, "keep_days").unwrap().is_none());

        // 写入
        set_setting(&conn, "keep_days", "30").unwrap();
        assert_eq!(get_setting(&conn, "keep_days").unwrap().unwrap(), "30");

        // 覆盖
        set_setting(&conn, "keep_days", "7").unwrap();
        assert_eq!(get_setting(&conn, "keep_days").unwrap().unwrap(), "7");

        // 获取全部
        set_setting(&conn, "language", "en").unwrap();
        let all = get_all_settings(&conn).unwrap();
        assert_eq!(all.len(), 2);

        // 菜单栏额度显示模式可持久化，缺省由读取方回退到 used
        assert!(get_setting(&conn, "menu_bar_quota_mode").unwrap().is_none());
        set_setting(&conn, "menu_bar_quota_mode", "remaining").unwrap();
        assert_eq!(
            get_setting(&conn, "menu_bar_quota_mode").unwrap().unwrap(),
            "remaining"
        );
    }

    #[test]
    fn test_offset_crud() {
        let conn = setup_db();

        assert!(get_offset(&conn, "/tmp/test.jsonl").unwrap().is_none());

        update_offset(&conn, "/tmp/test.jsonl", 1024).unwrap();
        assert_eq!(get_offset(&conn, "/tmp/test.jsonl").unwrap().unwrap(), 1024);

        update_offset(&conn, "/tmp/test.jsonl", 2048).unwrap();
        assert_eq!(get_offset(&conn, "/tmp/test.jsonl").unwrap().unwrap(), 2048);
    }

    #[test]
    fn test_external_sqlite_cursor_crud() {
        let conn = setup_db();
        let source_key = "sqlite:/tmp/opencode.db";
        let cursor = ExternalSqliteCursor {
            source_key: source_key.to_string(),
            session_id: "session-1".to_string(),
            created_time: 1000,
            created_id: "msg-1".to_string(),
            updated_time: 1200,
        };

        assert!(!has_external_sqlite_cursors(&conn, source_key).unwrap());
        upsert_external_sqlite_cursors(&conn, &[cursor.clone()]).unwrap();
        assert!(has_external_sqlite_cursors(&conn, source_key).unwrap());
        assert_eq!(
            get_external_sqlite_cursor(&conn, source_key, "session-1")
                .unwrap()
                .unwrap(),
            cursor
        );

        let updated = ExternalSqliteCursor {
            created_time: 2000,
            created_id: "msg-2".to_string(),
            updated_time: 2400,
            ..cursor
        };
        upsert_external_sqlite_cursors(&conn, &[updated.clone()]).unwrap();

        let cursors = get_external_sqlite_cursors(&conn, source_key).unwrap();
        assert_eq!(cursors, vec![updated]);
    }

    #[test]
    fn test_batch_insert_and_update_sqlite_cursors_updates_existing_logs() {
        let conn = setup_db();
        let mut first = make_log("mimocode", "mimo-v1", TokenType::Input, 100, "msg-1-input");
        first.metadata = Some(r#"{"stage":"draft"}"#.to_string());
        first.cost = Some(0.1);
        let mut second = make_log("mimocode", "mimo-v1", TokenType::Input, 180, "msg-1-input");
        second.metadata = Some(r#"{"stage":"final"}"#.to_string());
        second.cost = Some(0.2);
        let cursor = ExternalSqliteCursor {
            source_key: "sqlite:/tmp/mimocode.db".to_string(),
            session_id: "session-1".to_string(),
            created_time: 2500,
            created_id: "msg-1".to_string(),
            updated_time: 3000,
        };

        batch_insert_token_logs(&conn, &[first]).unwrap();
        batch_insert_token_logs_and_update_sqlite_cursors(&conn, &[second], &[cursor.clone()])
            .unwrap();

        let row: (i64, String, f64) = conn
            .query_row(
                "SELECT token_count, metadata, cost
                 FROM token_logs
                 WHERE request_id = 'msg-1-input' AND token_type = 'input'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (180, r#"{"stage":"final"}"#.to_string(), 0.2));
        assert_eq!(
            get_external_sqlite_cursor(&conn, "sqlite:/tmp/mimocode.db", "session-1")
                .unwrap()
                .unwrap(),
            cursor
        );
    }

    #[test]
    fn test_batch_insert_and_update_offset_atomic_success() {
        let conn = setup_db();
        let logs = vec![make_log(
            "opencode",
            "gpt-4.1",
            TokenType::Input,
            100,
            "req-atomic",
        )];

        batch_insert_token_logs_and_update_offset(&conn, &logs, "sqlite:/tmp/opencode.db", 2500)
            .unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM token_logs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            get_offset(&conn, "sqlite:/tmp/opencode.db")
                .unwrap()
                .unwrap(),
            2500
        );
    }

    /**
     * 验证文件断点写入失败时整批 token 回滚，不产生半完成状态
     */
    #[test]
    fn file_import_rolls_back_when_offset_write_fails() {
        let conn = setup_db();
        update_offset(&conn, "session.jsonl", 3).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_offset BEFORE INSERT ON file_offsets BEGIN SELECT RAISE(ABORT, 'disk full'); END;").unwrap();
        let logs = vec![make_log(
            "codex",
            "gpt-5",
            TokenType::Input,
            100,
            "atomic-failure",
        )];
        assert!(
            batch_insert_token_logs_and_update_offset(&conn, &logs, "session.jsonl", 10).is_err()
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM token_logs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(get_offset(&conn, "session.jsonl").unwrap(), Some(3));
    }

    #[test]
    fn test_clear_data() {
        let conn = setup_db();
        let logs = vec![make_log(
            "claude-code",
            "claude-3-7-sonnet",
            TokenType::Input,
            100,
            "req-1",
        )];
        batch_insert_token_logs(&conn, &logs).unwrap();
        update_offset(&conn, "/tmp/test.jsonl", 1024).unwrap();

        // 清空全部
        clear_data(&conn, None).unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM token_logs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM file_offsets", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM external_sqlite_cursors", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
}
