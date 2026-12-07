use std::collections::BTreeMap;
use std::time::Instant;

use tauri::AppHandle;
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::db::{
    MssqlConfig, load_connection, AppState, DEFAULT_MSSQL_PORT,
};
use crate::error::VeloxError;
use crate::models::{
    ColumnInfo, ConnectionInput, ConnectionSslMode, DatabaseEngine, DatabaseInfo, ForeignKeyEdge,
    IndexInfo, QueryEditorColumn, QueryEditorTable, QueryResult, TableInfo,
};
use crate::ssh_tunnel::SshTunnel;

use super::DatabaseEngineOps;

pub struct MssqlEngine;

/// Map the UI TLS mode onto tiberius' wire-level encryption levels.
///
/// `EncryptionLevel::Off` is *not* "no TLS": tiberius uses it for TDS
/// ENCRYPT_OFF, which still performs a TLS handshake for the login packet.
/// Servers without TLS (the common `forceencryption = 0` setup) reject that
/// handshake, so `disable` must request ENCRYPT_NOT_SUP (`NotSupported`).
fn encryption_level(cfg: &MssqlConfig) -> EncryptionLevel {
    if cfg.is_azure {
        return EncryptionLevel::Required;
    }
    match cfg.ssl_mode {
        ConnectionSslMode::Disable => EncryptionLevel::NotSupported,
        ConnectionSslMode::Prefer => EncryptionLevel::Off,
        ConnectionSslMode::Require => EncryptionLevel::Required,
    }
}

fn build_tiberius_config(
    cfg: &MssqlConfig,
    level: EncryptionLevel,
) -> Result<Config, VeloxError> {
    let mut config = Config::new();
    config.host(&cfg.host);
    config.port(cfg.port);
    config.authentication(AuthMethod::sql_server(&cfg.user, &cfg.password));
    if !cfg.database.is_empty() {
        config.database(&cfg.database);
    }
    config.encryption(level);
    if level != EncryptionLevel::NotSupported {
        // There is no certificate UI yet, and SQL Server commonly ships with a
        // self-signed certificate. Without this every encrypted connection
        // fails during the TLS handshake.
        config.trust_cert();
    }
    Ok(config)
}

async fn try_connect(
    cfg: &MssqlConfig,
    level: EncryptionLevel,
) -> Result<Client<Compat<TcpStream>>, VeloxError> {
    let t_cfg = build_tiberius_config(cfg, level)?;
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tcp = TcpStream::connect(&addr).await
        .map_err(|e| VeloxError::Connection(format!("MSSQL connection to {} failed: {}", addr, e)))?;
    tcp.set_nodelay(true).ok();
    let client = Client::connect(t_cfg, tcp.compat_write()).await
        .map_err(|e| VeloxError::Connection(format!("MSSQL TDS handshake failed: {}", e)))?;
    Ok(client)
}

async fn connect_client(cfg: &MssqlConfig) -> Result<Client<Compat<TcpStream>>, VeloxError> {
    let level = encryption_level(cfg);
    match try_connect(cfg, level).await {
        Ok(client) => Ok(client),
        // `prefer` means "TLS when the server supports it". tiberius cannot
        // negotiate that fallback itself, so retry without encryption when the
        // TLS handshake fails (common on private servers with forceencryption=0).
        Err(error) if cfg.ssl_mode == ConnectionSslMode::Prefer && !cfg.is_azure => {
            match try_connect(cfg, EncryptionLevel::NotSupported).await {
                Ok(client) => Ok(client),
                Err(_) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

async fn get_or_create_mssql_config(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
) -> Result<MssqlConfig, VeloxError> {
    if let Some(cfg) = state.mssql_configs.read().await.get(connection_id).cloned() {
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
                if input.port == 0 { DEFAULT_MSSQL_PORT } else { input.port },
            )
            .await
            .map_err(|e| VeloxError::Connection(format!("SSH tunnel failed: {}", e)))?;
            let local_port = tunnel.local_port;
            state.ssh_tunnels.write().await.insert(connection_id.to_string(), tunnel);
            ("127.0.0.1".to_string(), local_port)
        } else {
            (input.host.clone(), if input.port == 0 { DEFAULT_MSSQL_PORT } else { input.port })
        }
    } else {
        (input.host.clone(), if input.port == 0 { DEFAULT_MSSQL_PORT } else { input.port })
    };

    let cfg = MssqlConfig {
        host: if host.is_empty() { "127.0.0.1".to_string() } else { host },
        port,
        user: input.user,
        password: input.password,
        database: if input.database.is_empty() { "master".to_string() } else { input.database },
        is_azure: input.engine == DatabaseEngine::Azuresql,
        ssl_mode: input.ssl_mode,
    };
    state.mssql_configs.write().await.insert(connection_id.to_string(), cfg.clone());
    Ok(cfg)
}

fn column_data_to_string(data: &ColumnData) -> Option<String> {
    match data {
        ColumnData::U8(v) => v.map(|n| n.to_string()),
        ColumnData::I16(v) => v.map(|n| n.to_string()),
        ColumnData::I32(v) => v.map(|n| n.to_string()),
        ColumnData::I64(v) => v.map(|n| n.to_string()),
        ColumnData::F32(v) => v.map(|n| n.to_string()),
        ColumnData::F64(v) => v.map(|n| n.to_string()),
        ColumnData::Bit(v) => v.map(|b| if b { "true".to_string() } else { "false".to_string() }),
        ColumnData::String(v) => v.as_ref().map(|s| s.to_string()),
        ColumnData::Guid(v) => v.map(|g| g.to_string()),
        ColumnData::Binary(v) => v.as_ref().map(|b| format!("0x{}", hex::encode(b))),
        ColumnData::Numeric(v) => v.map(|n| n.to_string()),
        ColumnData::DateTime(v) => v.map(|d| format!("{:?}", d)),
        ColumnData::SmallDateTime(v) => v.map(|d| format!("{:?}", d)),
        ColumnData::Time(v) => v.map(|t| format!("{:?}", t)),
        ColumnData::Date(v) => v.map(|d| format!("{:?}", d)),
        ColumnData::DateTime2(v) => v.map(|d| format!("{:?}", d)),
        ColumnData::DateTimeOffset(v) => v.map(|d| format!("{:?}", d)),
        ColumnData::Xml(v) => v.as_ref().map(|x| format!("{:?}", x)),
    }
}

impl DatabaseEngineOps for MssqlEngine {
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
                    if input.port == 0 { DEFAULT_MSSQL_PORT } else { input.port },
                )
                .await
                .map_err(|e| VeloxError::Connection(format!("SSH tunnel failed: {}", e)))?;
                let local_port = tunnel.local_port;
                state.ssh_tunnels.write().await.insert(connection_id.to_string(), tunnel);
                ("127.0.0.1".to_string(), local_port)
            } else {
                (input.host.clone(), if input.port == 0 { DEFAULT_MSSQL_PORT } else { input.port })
            }
        } else {
            (input.host.clone(), if input.port == 0 { DEFAULT_MSSQL_PORT } else { input.port })
        };

        let cfg = MssqlConfig {
            host: if host.is_empty() { "127.0.0.1".to_string() } else { host },
            port,
            user: input.user.clone(),
            password: input.password.clone(),
            database: if input.database.is_empty() { "master".to_string() } else { input.database.clone() },
            is_azure: input.engine == DatabaseEngine::Azuresql,
            ssl_mode: input.ssl_mode,
        };

        // Validate connectivity
        let mut client = connect_client(&cfg).await?;
        client.simple_query("SELECT 1").await
            .map_err(|e| VeloxError::Connection(format!("MSSQL ping query failed: {}", e)))?;

        state.mssql_configs.write().await.insert(connection_id.to_string(), cfg);
        Ok(())
    }

    async fn ping(
        &self,
        app: &AppHandle,
        state: &AppState,
        connection_id: &str,
    ) -> Result<(), VeloxError> {
        let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
        let mut client = connect_client(&cfg).await?;
        client.simple_query("SELECT 1").await
            .map_err(|e| VeloxError::Connection(format!("MSSQL ping failed: {}", e)))?;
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
        let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
        let mut client = connect_client(&cfg).await?;

        let start = Instant::now();
        let stream = client.simple_query(sql).await
            .map_err(|e| VeloxError::Query(format!("MSSQL query error: {}", e)))?;
        let results = stream.into_results().await
            .map_err(|e| VeloxError::Query(format!("MSSQL error reading results: {}", e)))?;
        let elapsed_ms = start.elapsed().as_millis();

        let mut columns = Vec::new();
        let mut rows = Vec::new();
        let mut truncated = false;
        let mut row_count = 0;

        if let Some(first_set) = results.first() {
            if let Some(first_row) = first_set.first() {
                for col in first_row.columns() {
                    columns.push(col.name().to_string());
                }
            }

            row_count = first_set.len();
            for r in first_set.iter().take(max_rows) {
                let mut row = BTreeMap::new();
                for (col, data) in r.cells() {
                    let val_str = column_data_to_string(data);
                    row.insert(col.name().to_string(), val_str);
                }
                rows.push(row);
            }
            if first_set.len() > max_rows {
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
        let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
        let mut client = connect_client(&cfg).await?;

        let sql = "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE \
                   FROM INFORMATION_SCHEMA.TABLES \
                   ORDER BY TABLE_SCHEMA, TABLE_NAME";
        let stream = client.simple_query(sql).await
            .map_err(|e| VeloxError::Query(format!("MSSQL error querying tables: {}", e)))?;
        let results = stream.into_results().await
            .map_err(|e| VeloxError::Query(format!("MSSQL error reading table results: {}", e)))?;

        let mut tables = Vec::new();
        if let Some(first_set) = results.first() {
            for r in first_set {
                let schema = r.get::<&str, _>(0).unwrap_or("dbo").to_string();
                let name = r.get::<&str, _>(1).unwrap_or("").to_string();
                let table_type = r.get::<&str, _>(2).unwrap_or("BASE TABLE").to_string();
                let kind = if table_type == "VIEW" { "view" } else { "table" };
                tables.push(TableInfo {
                    preview_query: format!("SELECT TOP 100 * FROM [{schema}].[{name}];"),
                    schema,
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
        let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
        let mut client = connect_client(&cfg).await?;

        let sql = format!(
            "SELECT COLUMN_NAME, DATA_TYPE, IS_NULLABLE \
             FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' \
             ORDER BY ORDINAL_POSITION",
            table_schema.replace('\'', "''"),
            table_name.replace('\'', "''")
        );
        let stream = client.simple_query(sql).await
            .map_err(|e| VeloxError::Query(format!("MSSQL error querying schema: {}", e)))?;
        let results = stream.into_results().await
            .map_err(|e| VeloxError::Query(format!("MSSQL error reading schema results: {}", e)))?;

        let mut columns = Vec::new();
        if let Some(first_set) = results.first() {
            for r in first_set {
                let col_name = r.get::<&str, _>(0).unwrap_or("").to_string();
                let data_type = r.get::<&str, _>(1).unwrap_or("nvarchar").to_string();
                let is_nullable = r.get::<&str, _>(2).map(|s| s.eq_ignore_ascii_case("YES")).unwrap_or(true);
                columns.push(ColumnInfo {
                    table_schema: table_schema.to_string(),
                    table_name: table_name.to_string(),
                    column_name: col_name,
                    data_type,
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
        let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
        let mut client = connect_client(&cfg).await?;

        let sql = "SELECT name FROM sys.databases WHERE state_desc = 'ONLINE' ORDER BY name";
        let stream = client.simple_query(sql).await
            .map_err(|e| VeloxError::Query(format!("MSSQL error listing databases: {}", e)))?;
        let results = stream.into_results().await
            .map_err(|e| VeloxError::Query(format!("MSSQL error reading databases: {}", e)))?;

        let mut databases = Vec::new();
        if let Some(first_set) = results.first() {
            for r in first_set {
                if let Some(name) = r.get::<&str, _>(0) {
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

/// Reads the first result set of `stream`, keeping at most `max_rows` rows and
/// stopping as soon as one more arrives, so a large result is not pulled into
/// memory. Returns the result and whether the stream was read to the end.
async fn read_first_result(
    stream: tiberius::QueryStream<'_>,
    max_rows: usize,
    elapsed_from: Instant,
) -> Result<(QueryResult, bool), VeloxError> {
    use futures_util::TryStreamExt;
    let mut rows_stream = stream.into_row_stream();
    let mut columns: Vec<String> = Vec::new();
    let mut rows = Vec::new();
    let mut truncated = false;
    let mut drained = true;
    while let Some(row) = rows_stream
        .try_next()
        .await
        .map_err(|e| VeloxError::Query(format!("MSSQL query error: {}", e)))?
    {
        if row.result_index() > 0 {
            drained = false;
            break;
        }
        if columns.is_empty() {
            columns = row.columns().iter().map(|c| c.name().to_string()).collect();
        }
        if rows.len() == max_rows {
            truncated = true;
            drained = false;
            break;
        }
        let mut out = BTreeMap::new();
        for (col, data) in row.cells() {
            out.insert(col.name().to_string(), column_data_to_string(data));
        }
        rows.push(out);
    }
    let row_count = rows.len();
    Ok((
        QueryResult {
            command_tag: (!columns.is_empty()).then_some(row_count as u64),
            columns,
            rows,
            row_count,
            execution_ms: elapsed_from.elapsed().as_millis(),
            truncated,
        },
        drained,
    ))
}

async fn run_batch(client: &mut Client<Compat<TcpStream>>, sql: &str) -> Result<(), VeloxError> {
    client
        .simple_query(sql)
        .await
        .map_err(|e| VeloxError::Query(format!("MSSQL query error: {}", e)))?
        .into_results()
        .await
        .map_err(|e| VeloxError::Query(format!("MSSQL query error: {}", e)))?;
    Ok(())
}

/// Runs agent SQL (already checked by the parser) on a fresh session inside a
/// transaction that is always rolled back, so anything the parser missed is
/// undone. When the result is cut short the session is closed instead, which
/// rolls the transaction back on the server just the same. `explain` returns
/// the estimated plan (SHOWPLAN_ALL) without running the query.
pub(crate) async fn mssql_agent_readonly(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
    sql: &str,
    explain: bool,
    max_rows: usize,
    timeout_ms: u64,
) -> Result<QueryResult, VeloxError> {
    let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
    let run = async {
        let mut client = connect_client(&cfg).await?;
        if explain {
            // SET SHOWPLAN_ALL must be alone in its batch; while it is on,
            // statements are compiled and described, never executed.
            run_batch(&mut client, "SET SHOWPLAN_ALL ON").await?;
            let start = Instant::now();
            let stream = client
                .simple_query(sql)
                .await
                .map_err(|e| VeloxError::Query(format!("MSSQL plan error: {}", e)))?;
            let (result, _) = read_first_result(stream, max_rows, start).await?;
            return Ok(result);
        }
        run_batch(
            &mut client,
            "SET XACT_ABORT ON; SET LOCK_TIMEOUT 5000; \
             SET TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN TRANSACTION;",
        )
        .await?;
        let start = Instant::now();
        let stream = client
            .simple_query(sql)
            .await
            .map_err(|e| VeloxError::Query(format!("MSSQL query error: {}", e)))?;
        let (result, drained) = read_first_result(stream, max_rows, start).await?;
        if drained {
            run_batch(&mut client, "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION").await?;
        }
        // Otherwise dropping the client closes the session, which rolls back.
        Ok(result)
    };
    let limit = std::time::Duration::from_millis(timeout_ms);
    tokio::time::timeout(limit, run)
        .await
        .unwrap_or_else(|_| Err(VeloxError::Query(super::readonly::timeout_message(timeout_ms))))
}

async fn mssql_rows(cfg: &MssqlConfig, sql: &str) -> Result<Vec<tiberius::Row>, VeloxError> {
    let mut client = connect_client(cfg).await?;
    let stream = client
        .simple_query(sql)
        .await
        .map_err(|e| VeloxError::Query(format!("MSSQL catalog error: {}", e)))?;
    stream
        .into_first_result()
        .await
        .map_err(|e| VeloxError::Query(format!("MSSQL catalog error: {}", e)))
}

fn row_str(row: &tiberius::Row, idx: usize) -> String {
    row.get::<&str, _>(idx).unwrap_or("").to_string()
}

/// Tables and columns in one query, with primary keys and row counts.
pub(crate) async fn mssql_catalog(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
    max_tables: usize,
    max_columns: usize,
) -> Result<(Vec<QueryEditorTable>, bool, bool), VeloxError> {
    let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
    let rows = mssql_rows(
        &cfg,
        "SELECT s.name, t.name, c.name, ty.name, c.is_nullable, \
                CAST(CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END AS bit), \
                CAST(ISNULL(p.rows, 0) AS bigint) \
         FROM sys.tables t \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         JOIN sys.columns c ON c.object_id = t.object_id \
         JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
         LEFT JOIN (SELECT ic.object_id, ic.column_id FROM sys.indexes i \
                    JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                    WHERE i.is_primary_key = 1) pk \
           ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
         LEFT JOIN (SELECT object_id, SUM(rows) AS rows FROM sys.partitions \
                    WHERE index_id IN (0, 1) GROUP BY object_id) p ON p.object_id = t.object_id \
         WHERE t.is_ms_shipped = 0 \
         ORDER BY s.name, t.name, c.column_id",
    )
    .await?;

    let mut tables: Vec<QueryEditorTable> = Vec::new();
    let mut truncated_tables = false;
    let mut truncated_columns = false;
    for row in &rows {
        let schema = row_str(row, 0);
        let name = row_str(row, 1);
        let is_new = tables
            .last()
            .map(|t| t.schema != schema || t.name != name)
            .unwrap_or(true);
        if is_new {
            if tables.len() == max_tables {
                truncated_tables = true;
                break;
            }
            tables.push(QueryEditorTable {
                schema,
                name,
                columns: Vec::new(),
                estimated_rows: row.get::<i64, _>(6),
                comment: None,
            });
        }
        let table = tables.last_mut().expect("table pushed above");
        if table.columns.len() == max_columns {
            truncated_columns = true;
            continue;
        }
        table.columns.push(QueryEditorColumn {
            name: row_str(row, 2),
            data_type: row_str(row, 3),
            comment: None,
            is_nullable: row.get::<bool, _>(4),
            is_primary_key: row.get::<bool, _>(5),
        });
    }
    Ok((tables, truncated_tables, truncated_columns))
}

/// Foreign keys, one row per column pair.
pub(crate) async fn mssql_foreign_keys(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
) -> Result<Vec<ForeignKeyEdge>, VeloxError> {
    let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
    let rows = mssql_rows(
        &cfg,
        "SELECT fs.name, ft.name, fc.name, ts.name, tt.name, tc.name, fk.name \
         FROM sys.foreign_key_columns k \
         JOIN sys.foreign_keys fk ON fk.object_id = k.constraint_object_id \
         JOIN sys.tables ft ON ft.object_id = k.parent_object_id \
         JOIN sys.schemas fs ON fs.schema_id = ft.schema_id \
         JOIN sys.columns fc ON fc.object_id = k.parent_object_id AND fc.column_id = k.parent_column_id \
         JOIN sys.tables tt ON tt.object_id = k.referenced_object_id \
         JOIN sys.schemas ts ON ts.schema_id = tt.schema_id \
         JOIN sys.columns tc ON tc.object_id = k.referenced_object_id AND tc.column_id = k.referenced_column_id \
         ORDER BY fs.name, ft.name, fk.name, k.constraint_column_id",
    )
    .await?;
    Ok(rows
        .iter()
        .map(|row| ForeignKeyEdge {
            from_schema: row_str(row, 0),
            from_table: row_str(row, 1),
            from_column: row_str(row, 2),
            to_schema: row_str(row, 3),
            to_table: row_str(row, 4),
            to_column: row_str(row, 5),
        })
        .collect())
}

/// Indexes of one table, with key and included columns in order.
pub(crate) async fn mssql_table_indexes(
    app: &AppHandle,
    state: &AppState,
    connection_id: &str,
    table_schema: &str,
    table_name: &str,
    max_indexes: usize,
) -> Result<(Vec<IndexInfo>, bool), VeloxError> {
    let cfg = get_or_create_mssql_config(app, state, connection_id).await?;
    let sql = format!(
        "SELECT i.name, i.is_unique, i.is_primary_key, i.has_filter, c.name, ic.is_included_column, \
                i.type_desc \
         FROM sys.indexes i \
         JOIN sys.tables t ON t.object_id = i.object_id \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
         JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE s.name = N'{}' AND t.name = N'{}' AND i.name IS NOT NULL \
         ORDER BY i.name, ic.is_included_column, ic.key_ordinal, ic.index_column_id",
        table_schema.replace('\'', "''"),
        table_name.replace('\'', "''"),
    );
    let rows = mssql_rows(&cfg, &sql).await?;

    struct Pending { name: String, unique: bool, primary: bool, partial: bool, kind: String, keys: Vec<String>, include: Vec<String> }
    let mut pending: Vec<Pending> = Vec::new();
    for row in &rows {
        let name = row_str(row, 0);
        if pending.last().map(|p| p.name != name).unwrap_or(true) {
            pending.push(Pending {
                name,
                unique: row.get::<bool, _>(1).unwrap_or(false),
                primary: row.get::<bool, _>(2).unwrap_or(false),
                partial: row.get::<bool, _>(3).unwrap_or(false),
                kind: row_str(row, 6),
                keys: Vec::new(),
                include: Vec::new(),
            });
        }
        let current = pending.last_mut().expect("index pushed above");
        if row.get::<bool, _>(5).unwrap_or(false) {
            current.include.push(row_str(row, 4));
        } else {
            current.keys.push(row_str(row, 4));
        }
    }
    let truncated = pending.len() > max_indexes;
    let indexes = pending
        .into_iter()
        .take(max_indexes)
        .map(|p| {
            let mut definition = format!("{} {} ({})", p.kind, p.name, p.keys.join(", "));
            if !p.include.is_empty() {
                definition.push_str(&format!(" INCLUDE ({})", p.include.join(", ")));
            }
            IndexInfo {
                index_schema: table_schema.to_string(),
                index_name: p.name,
                table_schema: table_schema.to_string(),
                table_name: table_name.to_string(),
                is_unique: p.unique,
                is_primary: p.primary,
                is_valid: true,
                is_partial: p.partial,
                definition,
                index_bytes: 0,
                idx_scan: 0,
                idx_tup_read: 0,
                idx_tup_fetch: 0,
            }
        })
        .collect();
    Ok((indexes, truncated))
}

#[cfg(test)]
mod tests {
    use super::encryption_level;
    use crate::db::MssqlConfig;
    use crate::models::ConnectionSslMode;
    use tiberius::EncryptionLevel;

    fn config(ssl_mode: ConnectionSslMode) -> MssqlConfig {
        MssqlConfig {
            host: "127.0.0.1".to_string(),
            port: 1433,
            user: "sa".to_string(),
            password: "secret".to_string(),
            database: "master".to_string(),
            is_azure: false,
            ssl_mode,
        }
    }

    #[test]
    fn disable_turns_tls_off_entirely() {
        // ENCRYPT_NOT_SUP: no TLS handshake at all. ENCRYPT_OFF would still
        // handshake for the login packet and fail on servers without TLS.
        assert_eq!(
            encryption_level(&config(ConnectionSslMode::Disable)) as u8,
            EncryptionLevel::NotSupported as u8
        );
    }

    #[test]
    fn prefer_encrypts_the_login_only() {
        assert_eq!(
            encryption_level(&config(ConnectionSslMode::Prefer)) as u8,
            EncryptionLevel::Off as u8
        );
    }

    #[test]
    fn require_encrypts_everything() {
        assert_eq!(
            encryption_level(&config(ConnectionSslMode::Require)) as u8,
            EncryptionLevel::Required as u8
        );
    }

    #[test]
    fn azure_always_requires_tls() {
        let mut cfg = config(ConnectionSslMode::Disable);
        cfg.is_azure = true;
        assert_eq!(
            encryption_level(&cfg) as u8,
            EncryptionLevel::Required as u8
        );
    }
}
