use std::collections::BTreeMap;
use std::time::Instant;

use tauri::AppHandle;

use crate::db::{
    ClickhouseConfig, load_connection, AppState, DEFAULT_CLICKHOUSE_PORT,
};
use crate::error::VeloxError;
use crate::models::{
    ColumnInfo, ConnectionInput, ConnectionSslMode, DatabaseInfo, QueryEditorColumn,
    QueryEditorTable, QueryResult, TableInfo,
};
use crate::ssh_tunnel::SshTunnel;

use super::DatabaseEngineOps;

pub struct ClickhouseEngine;

async fn get_or_create_clickhouse_config(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
) -> Result<ClickhouseConfig, VeloxError> {
    if let Some(cfg) = state.clickhouse_clients.read().await.get(connection_id).cloned() {
        return Ok(cfg);
    }
    let stored = load_connection(app, connection_id)?
        .ok_or_else(|| VeloxError::Connection("Stored connection details were not found.".to_string()))?;
    let input = stored.to_input();

    let (host, port) = if let Some(ref ssh_config) = input.ssh_config {
        if ssh_config.is_active() {
            let tunnel = SshTunnel::connect(
                ssh_config,
                &input.host,
                if input.port == 0 { DEFAULT_CLICKHOUSE_PORT } else { input.port },
            )
            .await
            .map_err(|e| VeloxError::Connection(format!("SSH tunnel failed: {}", e)))?;
            let local_port = tunnel.local_port;
            state.ssh_tunnels.write().await.insert(connection_id.to_string(), tunnel);
            ("127.0.0.1".to_string(), local_port)
        } else {
            (input.host.clone(), if input.port == 0 { DEFAULT_CLICKHOUSE_PORT } else { input.port })
        }
    } else {
        (input.host.clone(), if input.port == 0 { DEFAULT_CLICKHOUSE_PORT } else { input.port })
    };

    let scheme = match input.ssl_mode {
        ConnectionSslMode::Require => "https",
        _ => "http",
    };
    let resolved_host = if host.is_empty() { "127.0.0.1" } else { &host };
    let base_url = format!("{}://{}:{}", scheme, resolved_host, port);
    let cfg = ClickhouseConfig {
        base_url,
        user: input.user,
        password: input.password,
        database: if input.database.is_empty() { "default".to_string() } else { input.database },
    };
    state.clickhouse_clients.write().await.insert(connection_id.to_string(), cfg.clone());
    Ok(cfg)
}

async fn execute_clickhouse_http(
    config: &ClickhouseConfig,
    sql: &str,
) -> Result<reqwest::Response, VeloxError> {
    execute_clickhouse_http_with(config, sql, &[], std::time::Duration::from_secs(60)).await
}

/// Sends `sql` with extra ClickHouse settings as URL parameters, which the
/// server applies to this query only.
async fn execute_clickhouse_http_with(
    config: &ClickhouseConfig,
    sql: &str,
    settings: &[(&str, String)],
    timeout: std::time::Duration,
) -> Result<reqwest::Response, VeloxError> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| VeloxError::Connection(e.to_string()))?;

    let mut url = format!(
        "{}/?database={}&default_format=JSON",
        config.base_url,
        urlencoding::encode(&config.database)
    );
    for (name, value) in settings {
        url.push('&');
        url.push_str(name);
        url.push('=');
        url.push_str(&urlencoding::encode(value));
    }

    let mut req = client.post(&url).body(sql.to_string());
    if !config.user.is_empty() {
        req = req.header("X-ClickHouse-User", &config.user);
    }
    if !config.password.is_empty() {
        req = req.header("X-ClickHouse-Key", &config.password);
    }

    req.send().await.map_err(|e| VeloxError::Query(format!("ClickHouse request error: {}", e)))
}

/// Reads a `FORMAT JSON` response body into a [`QueryResult`].
fn parse_clickhouse_json(text: &str, max_rows: usize, elapsed_ms: u128) -> QueryResult {
    if text.trim().is_empty() {
        return QueryResult {
            columns: vec![],
            rows: vec![],
            row_count: 0,
            execution_ms: elapsed_ms,
            truncated: false,
            command_tag: None,
        };
    }

    if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(text) {
        let mut columns = Vec::new();
        if let Some(meta) = json_val.get("meta").and_then(|m| m.as_array()) {
            for col in meta {
                let name = col.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                columns.push(name);
            }
        }

        let mut rows = Vec::new();
        let mut truncated = false;
        let total_rows = json_val.get("rows").and_then(|r| r.as_u64()).unwrap_or(0) as usize;

        if let Some(data) = json_val.get("data").and_then(|d| d.as_array()) {
            for item in data.iter().take(max_rows) {
                if let Some(obj) = item.as_object() {
                    let mut row = BTreeMap::new();
                    for (k, v) in obj {
                        let str_val = match v {
                            serde_json::Value::Null => None,
                            serde_json::Value::String(s) => Some(s.clone()),
                            _ => Some(v.to_string()),
                        };
                        row.insert(k.clone(), str_val);
                    }
                    rows.push(row);
                }
            }
            if data.len() > max_rows {
                truncated = true;
            }
        }

        let row_count = if total_rows > 0 { total_rows } else { rows.len() };
        return QueryResult {
            columns,
            rows,
            row_count,
            execution_ms: elapsed_ms,
            truncated,
            command_tag: Some(row_count as u64),
        };
    }

    QueryResult {
        columns: vec![],
        rows: vec![],
        row_count: 0,
        execution_ms: elapsed_ms,
        truncated: false,
        command_tag: None,
    }
}

impl DatabaseEngineOps for ClickhouseEngine {
    async fn connect(
        &self,
        _app: &AppHandle,
        state: &AppState,
        input: &ConnectionInput,
        connection_id: &str,
    ) -> Result<(), VeloxError> {
        let (host, port) = if let Some(ref ssh_config) = input.ssh_config {
            if ssh_config.is_active() {
                let tunnel = SshTunnel::connect(
                    ssh_config,
                    &input.host,
                    if input.port == 0 { DEFAULT_CLICKHOUSE_PORT } else { input.port },
                )
                .await
                .map_err(|e| VeloxError::Connection(format!("SSH tunnel failed: {}", e)))?;
                let local_port = tunnel.local_port;
                state.ssh_tunnels.write().await.insert(connection_id.to_string(), tunnel);
                ("127.0.0.1".to_string(), local_port)
            } else {
                (input.host.clone(), if input.port == 0 { DEFAULT_CLICKHOUSE_PORT } else { input.port })
            }
        } else {
            (input.host.clone(), if input.port == 0 { DEFAULT_CLICKHOUSE_PORT } else { input.port })
        };

        let scheme = match input.ssl_mode {
            ConnectionSslMode::Require => "https",
            _ => "http",
        };
        let resolved_host = if host.is_empty() { "127.0.0.1" } else { &host };
        let base_url = format!("{}://{}:{}", scheme, resolved_host, port);
        let config = ClickhouseConfig {
            base_url,
            user: input.user.clone(),
            password: input.password.clone(),
            database: if input.database.is_empty() { "default".to_string() } else { input.database.clone() },
        };

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
            .build()
            .map_err(|e| VeloxError::Connection(e.to_string()))?;

        let ping_url = format!("{}/ping", config.base_url);
        let resp = client.get(&ping_url).send().await
            .map_err(|e| VeloxError::Connection(format!("ClickHouse connection failed: {}", e)))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(VeloxError::Connection(format!("ClickHouse ping error: {}", body)));
        }

        state.clickhouse_clients.write().await.insert(connection_id.to_string(), config);
        Ok(())
    }

    async fn ping(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
    ) -> Result<(), VeloxError> {
        let config = get_or_create_clickhouse_config(app, state, connection_id).await?;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .build()
            .map_err(|e| VeloxError::Connection(e.to_string()))?;

        let ping_url = format!("{}/ping", config.base_url);
        let resp = client.get(&ping_url).send().await
            .map_err(|e| VeloxError::Connection(format!("ClickHouse ping failed: {}", e)))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(VeloxError::Connection(format!("ClickHouse ping error: {}", body)));
        }
        Ok(())
    }

    async fn run_query(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
        sql: &str,
        max_rows: usize,
    ) -> Result<QueryResult, VeloxError> {
        let config = get_or_create_clickhouse_config(app, state, connection_id).await?;
        let trimmed = sql.trim();
        let upper = trimmed.to_ascii_uppercase();
        let is_query = upper.starts_with("SELECT")
            || upper.starts_with("SHOW")
            || upper.starts_with("DESCRIBE")
            || upper.starts_with("DESC")
            || upper.starts_with("EXPLAIN")
            || upper.starts_with("WITH");

        let formatted_sql = if is_query && !upper.contains("FORMAT ") {
            format!("{}\nFORMAT JSON", trimmed.trim_end_matches(';'))
        } else {
            trimmed.to_string()
        };

        let start = Instant::now();
        let resp = execute_clickhouse_http(&config, &formatted_sql).await?;
        let elapsed_ms = start.elapsed().as_millis();

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(VeloxError::Query(text.trim().to_string()));
        }

        Ok(parse_clickhouse_json(&text, max_rows, elapsed_ms))
    }

    async fn get_tables(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
    ) -> Result<Vec<TableInfo>, VeloxError> {
        let config = get_or_create_clickhouse_config(app, state, connection_id).await?;
        let query = format!(
            "SELECT name, engine FROM system.tables WHERE database = '{}' AND is_temporary = 0 ORDER BY name FORMAT JSON",
            config.database
        );
        let resp = execute_clickhouse_http(&config, &query).await?;
        let text = resp.text().await.unwrap_or_default();
        let val: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| VeloxError::Query(format!("Failed to parse ClickHouse tables: {}", e)))?;

        let mut tables = Vec::new();
        if let Some(data) = val.get("data").and_then(|d| d.as_array()) {
            for row in data {
                let name = row.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let engine = row.get("engine").and_then(|e| e.as_str()).unwrap_or("table").to_string();
                let kind = if engine.to_lowercase().contains("view") { "view" } else { "table" };
                tables.push(TableInfo {
                    preview_query: format!("SELECT * FROM \"{}\".\"{}\" LIMIT 100;", config.database, name),
                    schema: config.database.clone(),
                    name,
                    kind: Some(kind.to_string()),
                });
            }
        }
        Ok(tables)
    }

    async fn get_schema(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
        table_schema: &str,
        table_name: &str,
    ) -> Result<Vec<ColumnInfo>, VeloxError> {
        let config = get_or_create_clickhouse_config(app, state, connection_id).await?;
        let target_db = if table_schema.is_empty() { &config.database } else { table_schema };
        let query = format!(
            "SELECT name, type FROM system.columns WHERE database = '{}' AND table = '{}' ORDER BY position FORMAT JSON",
            target_db.replace('\'', "''"),
            table_name.replace('\'', "''")
        );
        let resp = execute_clickhouse_http(&config, &query).await?;
        let text = resp.text().await.unwrap_or_default();
        let val: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| VeloxError::Query(format!("Failed to parse ClickHouse schema: {}", e)))?;

        let mut columns = Vec::new();
        if let Some(data) = val.get("data").and_then(|d| d.as_array()) {
            for row in data {
                let col_name = row.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                let typ = row.get("type").and_then(|t| t.as_str()).unwrap_or("String").to_string();
                let is_nullable = typ.starts_with("Nullable(");
                columns.push(ColumnInfo {
                    table_schema: target_db.to_string(),
                    table_name: table_name.to_string(),
                    column_name: col_name,
                    data_type: typ,
                    is_nullable,
                });
            }
        }
        Ok(columns)
    }

    async fn list_databases(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
    ) -> Result<Vec<DatabaseInfo>, VeloxError> {
        let config = get_or_create_clickhouse_config(app, state, connection_id).await?;
        let query = "SELECT name FROM system.databases ORDER BY name FORMAT JSON";
        let resp = execute_clickhouse_http(&config, query).await?;
        let text = resp.text().await.unwrap_or_default();
        let val: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| VeloxError::Query(format!("Failed to parse ClickHouse databases: {}", e)))?;

        let mut databases = Vec::new();
        if let Some(data) = val.get("data").and_then(|d| d.as_array()) {
            for row in data {
                if let Some(name) = row.get("name").and_then(|n| n.as_str()) {
                    databases.push(DatabaseInfo {
                        name: name.to_string(),
                    });
                }
            }
        }
        Ok(databases)
    }
}

// ── Agent (Veloxy) support ──────────────────────────────────────

/// Server error when the user's profile already pins `readonly`, so the
/// setting cannot be passed again. Such a user can only read anyway.
fn is_readonly_setting_refused(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("readonly mode") || lower.contains("setting readonly")
}

/// Runs agent SQL (already checked by the parser) with `readonly = 2`, so the
/// server itself refuses inserts, DDL and other writes, plus a server-side
/// execution limit and a row cap that stops reading early.
pub(crate) async fn clickhouse_agent_readonly(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
    sql: &str,
    max_rows: usize,
    timeout_ms: u64,
) -> Result<QueryResult, VeloxError> {
    let config = get_or_create_clickhouse_config(app, state, connection_id).await?;
    let body = format!("{}\nFORMAT JSON", sql.trim().trim_end_matches(';'));
    let seconds = timeout_ms.div_ceil(1000).max(1);
    let settings = [
        ("readonly", "2".to_string()),
        ("max_execution_time", seconds.to_string()),
        ("max_result_rows", (max_rows + 1).to_string()),
        ("result_overflow_mode", "break".to_string()),
    ];
    let http_timeout = std::time::Duration::from_millis(timeout_ms) + std::time::Duration::from_secs(5);

    let start = Instant::now();
    let mut resp = execute_clickhouse_http_with(&config, &body, &settings, http_timeout).await?;
    if !resp.status().is_success() {
        let text = resp.text().await.unwrap_or_default();
        if !is_readonly_setting_refused(&text) {
            return Err(VeloxError::Query(text.trim().to_string()));
        }
        // The profile is read-only already; the server still enforces it.
        resp = execute_clickhouse_http_with(&config, &body, &[], http_timeout).await?;
    }
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(VeloxError::Query(text.trim().to_string()));
    }
    Ok(parse_clickhouse_json(&text, max_rows, start.elapsed().as_millis()))
}

fn json_str<'a>(row: &'a serde_json::Value, key: &str) -> &'a str {
    row.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn json_flag(row: &serde_json::Value, key: &str) -> bool {
    match row.get(key) {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0) != 0,
        Some(serde_json::Value::String(s)) => s != "0" && !s.is_empty(),
        Some(serde_json::Value::Bool(b)) => *b,
        _ => false,
    }
}

async fn clickhouse_json_rows(
    config: &ClickhouseConfig,
    sql: &str,
) -> Result<Vec<serde_json::Value>, VeloxError> {
    let resp = execute_clickhouse_http(config, sql).await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(VeloxError::Query(text.trim().to_string()));
    }
    let val: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| VeloxError::Query(format!("Failed to parse ClickHouse catalog: {}", e)))?;
    Ok(val.get("data").and_then(|d| d.as_array()).cloned().unwrap_or_default())
}

/// One-line summary of a table's layout for the agent: what the data is
/// sorted and partitioned by, which decides whether a filter is fast.
fn clickhouse_table_note(row: &serde_json::Value) -> Option<String> {
    let mut parts = Vec::new();
    let engine = json_str(row, "engine");
    if !engine.is_empty() {
        parts.push(format!("ENGINE {}", engine));
    }
    let sorting = json_str(row, "sorting_key");
    if !sorting.is_empty() {
        parts.push(format!("ORDER BY ({})", sorting));
    }
    let primary = json_str(row, "primary_key");
    if !primary.is_empty() && primary != sorting {
        parts.push(format!("PRIMARY KEY ({})", primary));
    }
    let partition = json_str(row, "partition_key");
    if !partition.is_empty() {
        parts.push(format!("PARTITION BY {}", partition));
    }
    let comment = json_str(row, "comment");
    if !comment.is_empty() {
        parts.push(comment.to_string());
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// The whole catalog in two queries (tables, then columns) instead of one
/// query per table, with sorting, primary and partition keys.
pub(crate) async fn clickhouse_catalog(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
    max_tables: usize,
    max_columns: usize,
) -> Result<(Vec<QueryEditorTable>, bool, bool), VeloxError> {
    let config = get_or_create_clickhouse_config(app, state, connection_id).await?;
    let db = config.database.replace('\\', "\\\\").replace('\'', "\\'");
    let table_rows = clickhouse_json_rows(
        &config,
        &format!(
            "SELECT name, engine, total_rows, sorting_key, primary_key, partition_key, comment \
             FROM system.tables WHERE database = '{db}' AND is_temporary = 0 \
             ORDER BY name LIMIT {} FORMAT JSON",
            max_tables + 1
        ),
    )
    .await?;
    let truncated_tables = table_rows.len() > max_tables;
    let column_rows = clickhouse_json_rows(
        &config,
        &format!(
            "SELECT table, name, type, comment, is_in_primary_key, is_in_sorting_key, is_in_partition_key \
             FROM system.columns WHERE database = '{db}' ORDER BY table, position FORMAT JSON"
        ),
    )
    .await?;

    let mut columns_by_table: std::collections::HashMap<String, Vec<QueryEditorColumn>> =
        std::collections::HashMap::new();
    for row in &column_rows {
        let mut notes = Vec::new();
        if json_flag(row, "is_in_sorting_key") {
            notes.push("sorting key");
        }
        if json_flag(row, "is_in_partition_key") {
            notes.push("partition key");
        }
        let comment = json_str(row, "comment");
        let comment = match (notes.is_empty(), comment.is_empty()) {
            (true, true) => None,
            (true, false) => Some(comment.to_string()),
            (false, true) => Some(notes.join(", ")),
            (false, false) => Some(format!("{}; {}", notes.join(", "), comment)),
        };
        columns_by_table
            .entry(json_str(row, "table").to_string())
            .or_default()
            .push(QueryEditorColumn {
                name: json_str(row, "name").to_string(),
                data_type: json_str(row, "type").to_string(),
                comment,
                is_nullable: Some(json_str(row, "type").starts_with("Nullable(")),
                is_primary_key: Some(json_flag(row, "is_in_primary_key")),
            });
    }

    let mut truncated_columns = false;
    let tables = table_rows
        .iter()
        .take(max_tables)
        .map(|row| {
            let name = json_str(row, "name").to_string();
            let mut columns = columns_by_table.remove(&name).unwrap_or_default();
            if columns.len() > max_columns {
                truncated_columns = true;
                columns.truncate(max_columns);
            }
            let estimated_rows = match row.get("total_rows") {
                Some(serde_json::Value::Number(n)) => n.as_i64(),
                Some(serde_json::Value::String(s)) => s.parse().ok(),
                _ => None,
            };
            QueryEditorTable {
                schema: config.database.clone(),
                name,
                columns,
                estimated_rows,
                comment: clickhouse_table_note(row),
            }
        })
        .collect();
    Ok((tables, truncated_tables, truncated_columns))
}

#[cfg(test)]
mod agent_tests {
    use super::{clickhouse_table_note, is_readonly_setting_refused, parse_clickhouse_json};

    #[test]
    fn table_note_names_sorting_and_partition_keys() {
        let row = serde_json::json!({
            "engine": "MergeTree", "sorting_key": "user_id, ts",
            "primary_key": "user_id, ts", "partition_key": "toYYYYMM(ts)", "comment": ""
        });
        assert_eq!(
            clickhouse_table_note(&row).as_deref(),
            Some("ENGINE MergeTree; ORDER BY (user_id, ts); PARTITION BY toYYYYMM(ts)")
        );
    }

    #[test]
    fn detects_profiles_that_pin_readonly() {
        assert!(is_readonly_setting_refused(
            "Code: 164. DB::Exception: Cannot modify 'readonly' setting in readonly mode."
        ));
        assert!(!is_readonly_setting_refused("Code: 62. Syntax error"));
    }

    #[test]
    fn parses_json_and_caps_rows() {
        let body = r#"{"meta":[{"name":"n"}],"data":[{"n":1},{"n":2},{"n":3}],"rows":3}"#;
        let result = parse_clickhouse_json(body, 2, 5);
        assert_eq!(result.columns, vec!["n"]);
        assert_eq!(result.rows.len(), 2);
        assert!(result.truncated);
    }
}
