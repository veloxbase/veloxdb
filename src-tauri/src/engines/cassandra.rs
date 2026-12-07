use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use scylla::client::session::Session as ScyllaSession;
use scylla::client::session_builder::SessionBuilder;
use tauri::AppHandle;

use crate::db::{load_connection, AppState, DEFAULT_CASSANDRA_PORT};
use crate::error::VeloxError;
use crate::models::{
    ColumnInfo, ConnectionInput, DatabaseInfo, QueryEditorColumn, QueryEditorTable, QueryResult,
    TableInfo,
};
use crate::ssh_tunnel::SshTunnel;

use super::DatabaseEngineOps;

pub struct CassandraEngine;

fn cql_value_to_string(val: &scylla::value::CqlValue) -> String {
    match val {
        scylla::value::CqlValue::Ascii(s) | scylla::value::CqlValue::Text(s) => s.clone(),
        scylla::value::CqlValue::Boolean(b) => b.to_string(),
        scylla::value::CqlValue::Int(i) => i.to_string(),
        scylla::value::CqlValue::BigInt(i) => i.to_string(),
        scylla::value::CqlValue::SmallInt(i) => i.to_string(),
        scylla::value::CqlValue::TinyInt(i) => i.to_string(),
        scylla::value::CqlValue::Float(f) => f.to_string(),
        scylla::value::CqlValue::Double(d) => d.to_string(),
        scylla::value::CqlValue::Uuid(u) => u.to_string(),
        scylla::value::CqlValue::Timeuuid(u) => u.to_string(),
        scylla::value::CqlValue::Timestamp(t) => format!("{:?}", t),
        scylla::value::CqlValue::Date(d) => format!("{:?}", d),
        scylla::value::CqlValue::Time(t) => format!("{:?}", t),
        scylla::value::CqlValue::Inet(ip) => ip.to_string(),
        _ => format!("{:?}", val),
    }
}

async fn get_or_create_session(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
) -> Result<Arc<ScyllaSession>, VeloxError> {
    if let Some(s) = state.scylla_sessions.read().await.get(connection_id).cloned() {
        return Ok(s);
    }
    let stored = load_connection(app, connection_id)?
        .ok_or_else(|| VeloxError::Connection("Stored connection details were not found.".to_string()))?;
    let input = stored.to_input();

    let (host, port) = if let Some(ref ssh_config) = input.ssh_config {
        if ssh_config.is_active() {
            let tunnel = SshTunnel::connect(
                ssh_config,
                &input.host,
                if input.port == 0 { DEFAULT_CASSANDRA_PORT } else { input.port },
            )
            .await
            .map_err(|e| VeloxError::Connection(format!("SSH tunnel failed: {}", e)))?;
            let local_port = tunnel.local_port;
            state.ssh_tunnels.write().await.insert(connection_id.to_string(), tunnel);
            ("127.0.0.1".to_string(), local_port)
        } else {
            (input.host.clone(), if input.port == 0 { DEFAULT_CASSANDRA_PORT } else { input.port })
        }
    } else {
        (input.host.clone(), if input.port == 0 { DEFAULT_CASSANDRA_PORT } else { input.port })
    };

    let resolved_host = if host.is_empty() { "127.0.0.1".to_string() } else { host };
    let mut builder = SessionBuilder::new()
        .known_node(format!("{}:{}", resolved_host, port));

    if !input.user.is_empty() {
        builder = builder.user(&input.user, &input.password);
    }

    let session = builder.build().await
        .map_err(|e| VeloxError::Connection(format!("Cassandra / ScyllaDB connection failed: {}", e)))?;

    if !input.database.is_empty() {
        let _ = session.use_keyspace(&input.database, false).await;
    }

    let session_arc = Arc::new(session);
    state.scylla_sessions.write().await.insert(connection_id.to_string(), session_arc.clone());
    Ok(session_arc)
}

impl DatabaseEngineOps for CassandraEngine {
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
                    if input.port == 0 { DEFAULT_CASSANDRA_PORT } else { input.port },
                )
                .await
                .map_err(|e| VeloxError::Connection(format!("SSH tunnel failed: {}", e)))?;
                let local_port = tunnel.local_port;
                state.ssh_tunnels.write().await.insert(connection_id.to_string(), tunnel);
                ("127.0.0.1".to_string(), local_port)
            } else {
                (input.host.clone(), if input.port == 0 { DEFAULT_CASSANDRA_PORT } else { input.port })
            }
        } else {
            (input.host.clone(), if input.port == 0 { DEFAULT_CASSANDRA_PORT } else { input.port })
        };

        let resolved_host = if host.is_empty() { "127.0.0.1".to_string() } else { host };
        let mut builder = SessionBuilder::new()
            .known_node(format!("{}:{}", resolved_host, port));

        if !input.user.is_empty() {
            builder = builder.user(&input.user, &input.password);
        }

        let session = builder.build().await
            .map_err(|e| VeloxError::Connection(format!("Cassandra / ScyllaDB connection failed: {}", e)))?;

        if !input.database.is_empty() {
            let _ = session.use_keyspace(&input.database, false).await;
        }

        // Test ping
        session.query_unpaged("SELECT release_version FROM system.local", ()).await
            .map_err(|e| VeloxError::Connection(format!("Cassandra / ScyllaDB ping failed: {}", e)))?;

        state.scylla_sessions.write().await.insert(connection_id.to_string(), Arc::new(session));
        Ok(())
    }

    async fn ping(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
    ) -> Result<(), VeloxError> {
        let session = get_or_create_session(app, state, connection_id).await?;
        session.query_unpaged("SELECT release_version FROM system.local", ()).await
            .map_err(|e| VeloxError::Connection(format!("Cassandra / ScyllaDB ping failed: {}", e)))?;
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
        let session = get_or_create_session(app, state, connection_id).await?;
        let start = Instant::now();
        let query_res = session.query_unpaged(sql, ()).await
            .map_err(|e| VeloxError::Query(format!("Cassandra / ScyllaDB query error: {}", e)))?;
        let elapsed_ms = start.elapsed().as_millis();

        let mut columns = Vec::new();
        let mut rows = Vec::new();
        let mut row_count = 0;
        let mut truncated = false;

        if let Ok(rows_res) = query_res.into_rows_result() {
            for spec in rows_res.column_specs().iter() {
                columns.push(spec.name().to_string());
            }

            row_count = rows_res.rows_num();
            if let Ok(rows_iter) = rows_res.rows::<scylla::value::Row>() {
                for r in rows_iter.take(max_rows) {
                    if let Ok(row_val) = r {
                        let mut row_map = BTreeMap::new();
                        for (idx, col_name) in columns.iter().enumerate() {
                            let str_val = row_val.columns.get(idx).and_then(|v| v.as_ref().map(cql_value_to_string));
                            row_map.insert(col_name.clone(), str_val);
                        }
                        rows.push(row_map);
                    }
                }
            }
            if row_count > max_rows {
                truncated = true;
            }
        }

        let cmd_tag = if !columns.is_empty() {
            Some(row_count as u64)
        } else {
            None
        };

        Ok(QueryResult {
            columns,
            rows,
            row_count,
            execution_ms: elapsed_ms,
            truncated,
            command_tag: cmd_tag,
        })
    }

    async fn get_tables(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
    ) -> Result<Vec<TableInfo>, VeloxError> {
        let session = get_or_create_session(app, state, connection_id).await?;
        let query_res = session.query_unpaged(
            "SELECT keyspace_name, table_name FROM system_schema.tables",
            (),
        ).await.map_err(|e| VeloxError::Query(format!("Cassandra error getting tables: {}", e)))?;

        let mut tables = Vec::new();
        if let Ok(rows_res) = query_res.into_rows_result() {
            if let Ok(rows_iter) = rows_res.rows::<(String, String)>() {
                for r in rows_iter.flatten() {
                    let (ks, tbl) = r;
                    if !ks.starts_with("system") {
                        tables.push(TableInfo {
                            preview_query: format!("SELECT * FROM \"{}\".\"{}\" LIMIT 100;", ks, tbl),
                            schema: ks,
                            name: tbl,
                            kind: Some("table".to_string()),
                        });
                    }
                }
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
        let session = get_or_create_session(app, state, connection_id).await?;
        let query = format!(
            "SELECT column_name, type FROM system_schema.columns WHERE keyspace_name = '{}' AND table_name = '{}'",
            table_schema.replace('\'', "''"),
            table_name.replace('\'', "''")
        );
        let query_res = session.query_unpaged(query, ()).await
            .map_err(|e| VeloxError::Query(format!("Cassandra error getting schema: {}", e)))?;

        let mut columns = Vec::new();
        if let Ok(rows_res) = query_res.into_rows_result() {
            if let Ok(rows_iter) = rows_res.rows::<(String, String)>() {
                for (col_name, col_type) in rows_iter.flatten() {
                    columns.push(ColumnInfo {
                        table_schema: table_schema.to_string(),
                        table_name: table_name.to_string(),
                        column_name: col_name,
                        data_type: col_type,
                        is_nullable: true,
                    });
                }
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
        let session = get_or_create_session(app, state, connection_id).await?;
        let query_res = session.query_unpaged(
            "SELECT keyspace_name FROM system_schema.keyspaces",
            (),
        ).await.map_err(|e| VeloxError::Query(format!("Cassandra error listing keyspaces: {}", e)))?;

        let mut dbs = Vec::new();
        if let Ok(rows_res) = query_res.into_rows_result() {
            if let Ok(rows_iter) = rows_res.rows::<(String,)>() {
                for (name,) in rows_iter.flatten() {
                    dbs.push(DatabaseInfo { name });
                }
            }
        }
        Ok(dbs)
    }
}

// ── Agent (Veloxy) support ──────────────────────────────────────

/// Splits CQL into top-level tokens, keeping quoted strings and identifiers
/// whole. Returns `None` for an unterminated quote or a comment, which an
/// agent query has no reason to contain.
fn cql_tokens(cql: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = cql.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '\'' || c == '"' {
            let start = i;
            i += 1;
            loop {
                if i >= chars.len() {
                    return None;
                }
                if chars[i] == c {
                    // A doubled quote is an escaped quote inside the literal.
                    if chars.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        } else if (c == '-' && chars.get(i + 1) == Some(&'-'))
            || (c == '/' && matches!(chars.get(i + 1), Some('/') | Some('*')))
        {
            return None;
        } else if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push(chars[start..i].iter().collect());
        } else {
            tokens.push(c.to_string());
            i += 1;
        }
    }
    Some(tokens)
}

/// Checks agent CQL and returns it ready to run: one SELECT (CQL SELECT never
/// writes), with `LIMIT` added when missing so a full-table read cannot pull
/// every row. `max_rows + 1` rows are requested so truncation is detectable.
pub(crate) fn prepare_agent_cql(cql: &str, max_rows: usize) -> Result<String, String> {
    let trimmed = cql.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Err("The CQL query is empty.".to_string());
    }
    let tokens = cql_tokens(trimmed).ok_or_else(|| {
        "Could not read the CQL: remove comments and close every quote.".to_string()
    })?;
    let first = tokens.first().map(|t| t.to_ascii_uppercase()).unwrap_or_default();
    if first == "EXPLAIN" || first == "TRACING" {
        return Err("CQL has no query plans. Run the SELECT with a LIMIT instead.".to_string());
    }
    if first != "SELECT" {
        return Err(format!(
            "Only read-only SELECT statements are allowed. Found {}.",
            if first.is_empty() { "nothing".to_string() } else { first }
        ));
    }
    if tokens.iter().any(|t| t == ";") {
        return Err("Send one CQL statement at a time.".to_string());
    }
    let upper: Vec<String> = tokens.iter().map(|t| t.to_ascii_uppercase()).collect();
    let has_limit = upper
        .iter()
        .enumerate()
        .any(|(i, t)| t == "LIMIT" && (i == 0 || upper[i - 1] != "PARTITION"));
    if has_limit {
        return Ok(trimmed.to_string());
    }
    // LIMIT goes before a trailing ALLOW FILTERING.
    let len = upper.len();
    if len >= 2 && upper[len - 2] == "ALLOW" && upper[len - 1] == "FILTERING" {
        let cut = trimmed.to_ascii_uppercase().rfind("ALLOW").unwrap_or(trimmed.len());
        return Ok(format!(
            "{} LIMIT {} {}",
            trimmed[..cut].trim_end(),
            max_rows + 1,
            &trimmed[cut..]
        ));
    }
    Ok(format!("{} LIMIT {}", trimmed, max_rows + 1))
}

/// Runs a query from [`prepare_agent_cql`] with a client-side time limit.
pub(crate) async fn cassandra_agent_readonly(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
    cql: &str,
    max_rows: usize,
    timeout_ms: u64,
) -> Result<QueryResult, VeloxError> {
    let limit = std::time::Duration::from_millis(timeout_ms);
    tokio::time::timeout(
        limit,
        CassandraEngine.run_query(app, state, connection_id, cql, max_rows),
    )
    .await
    .unwrap_or_else(|_| Err(VeloxError::Query(super::readonly::timeout_message(timeout_ms))))
}

/// Tables of the connection's keyspace (or every user keyspace) in one query,
/// with partition and clustering keys, which decide what a WHERE can filter.
pub(crate) async fn cassandra_catalog(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
    max_tables: usize,
    max_columns: usize,
) -> Result<(Vec<QueryEditorTable>, bool, bool), VeloxError> {
    let session = get_or_create_session(app, state, connection_id).await?;
    let keyspace = load_connection(app, connection_id)?
        .map(|c| c.database.trim().to_string())
        .unwrap_or_default();
    let query_res = session
        .query_unpaged(
            "SELECT keyspace_name, table_name, column_name, type, kind, position, clustering_order \
             FROM system_schema.columns",
            (),
        )
        .await
        .map_err(|e| VeloxError::Query(format!("Cassandra error reading the catalog: {}", e)))?;

    type ColumnRow = (String, String, String, String, String, i32, String);
    let mut rows: Vec<ColumnRow> = Vec::new();
    if let Ok(rows_res) = query_res.into_rows_result() {
        if let Ok(iter) = rows_res.rows::<ColumnRow>() {
            rows.extend(iter.flatten().filter(|r| {
                if keyspace.is_empty() { !r.0.starts_with("system") } else { r.0 == keyspace }
            }));
        }
    }
    // Partition keys, then clustering keys (each by position), then the rest.
    let kind_rank = |kind: &str| match kind {
        "partition_key" => 0,
        "clustering" => 1,
        _ => 2,
    };
    rows.sort_by(|a, b| {
        (a.0.as_str(), a.1.as_str(), kind_rank(&a.4), a.5, a.2.as_str())
            .cmp(&(b.0.as_str(), b.1.as_str(), kind_rank(&b.4), b.5, b.2.as_str()))
    });

    let mut tables: Vec<QueryEditorTable> = Vec::new();
    let mut keys: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    let mut truncated_tables = false;
    let mut truncated_columns = false;
    for (ks, table, column, data_type, kind, _position, order) in rows {
        let is_new = tables.last().map(|t| t.schema != ks || t.name != table).unwrap_or(true);
        if is_new {
            if tables.len() == max_tables {
                truncated_tables = true;
                break;
            }
            tables.push(QueryEditorTable {
                schema: ks,
                name: table,
                columns: Vec::new(),
                estimated_rows: None,
                comment: None,
            });
            keys.push((Vec::new(), Vec::new()));
        }
        let (partition, clustering) = keys.last_mut().expect("pushed with the table");
        let comment = match kind.as_str() {
            "partition_key" => {
                partition.push(column.clone());
                Some("partition key".to_string())
            }
            "clustering" => {
                clustering.push(column.clone());
                Some(format!("clustering key {}", order.to_ascii_uppercase()))
            }
            "static" => Some("static".to_string()),
            _ => None,
        };
        let table = tables.last_mut().expect("table pushed above");
        if table.columns.len() == max_columns {
            truncated_columns = true;
            continue;
        }
        table.columns.push(QueryEditorColumn {
            is_primary_key: Some(kind == "partition_key" || kind == "clustering"),
            is_nullable: Some(kind != "partition_key" && kind != "clustering"),
            name: column,
            data_type,
            comment,
        });
    }
    for (table, (partition, clustering)) in tables.iter_mut().zip(keys) {
        if partition.is_empty() {
            continue;
        }
        let mut primary = format!("PRIMARY KEY (({})", partition.join(", "));
        for column in &clustering {
            primary.push_str(", ");
            primary.push_str(column);
        }
        primary.push(')');
        table.comment = Some(primary);
    }
    Ok((tables, truncated_tables, truncated_columns))
}

#[cfg(test)]
mod agent_tests {
    use super::prepare_agent_cql;

    #[test]
    fn adds_a_limit_when_missing() {
        assert_eq!(
            prepare_agent_cql("SELECT * FROM ks.users WHERE id = 1;", 50).unwrap(),
            "SELECT * FROM ks.users WHERE id = 1 LIMIT 51"
        );
        assert_eq!(
            prepare_agent_cql("select * from t where a > 1 allow filtering", 9).unwrap(),
            "select * from t where a > 1 LIMIT 10 allow filtering"
        );
        assert_eq!(
            prepare_agent_cql("SELECT * FROM t LIMIT 5", 50).unwrap(),
            "SELECT * FROM t LIMIT 5"
        );
        assert_eq!(
            prepare_agent_cql("SELECT * FROM t PER PARTITION LIMIT 1", 50).unwrap(),
            "SELECT * FROM t PER PARTITION LIMIT 1 LIMIT 51"
        );
    }

    #[test]
    fn rejects_everything_but_one_select() {
        for cql in [
            "INSERT INTO t (a) VALUES (1)",
            "UPDATE t SET a = 1 WHERE k = 1",
            "DELETE FROM t WHERE k = 1",
            "TRUNCATE t",
            "DROP TABLE t",
            "BEGIN BATCH INSERT INTO t (a) VALUES (1); APPLY BATCH",
            "SELECT * FROM t; DROP TABLE t",
            "SELECT * FROM t -- comment",
            "SELECT * FROM t WHERE a = 'unclosed",
            "EXPLAIN SELECT * FROM t",
        ] {
            assert!(prepare_agent_cql(cql, 50).is_err(), "should reject {cql}");
        }
    }

    #[test]
    fn keeps_semicolons_and_keywords_inside_strings() {
        assert!(prepare_agent_cql("SELECT * FROM t WHERE note = 'a; DROP TABLE t'", 50).is_ok());
        assert!(prepare_agent_cql("SELECT * FROM t WHERE note = 'it''s -- fine'", 50).is_ok());
    }
}
