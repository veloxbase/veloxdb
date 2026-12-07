import type { DatabaseEngine } from "@/data/types";

export const VELOXY_SQL_ENGINES = [
	"postgres",
	"mysql",
	"sqlite",
	"duckdb",
	"clickhouse",
	"libsql",
	"turso",
	"mssql",
	"azuresql",
	"cassandra",
	"scylladb",
] as const satisfies ReadonlyArray<DatabaseEngine>;

export type VeloxySqlEngine = (typeof VELOXY_SQL_ENGINES)[number];

export const VELOXY_SQL_ENGINE_ERROR =
	"Veloxy tools require a SQL/CQL database (Postgres, MySQL, SQLite, DuckDB, ClickHouse, LibSQL, Turso, MSSQL, Azure SQL, Cassandra, or ScyllaDB).";

export function isVeloxySqlEngine(
	engine: DatabaseEngine | null | undefined,
): engine is VeloxySqlEngine {
	if (!engine) return false;
	return VELOXY_SQL_ENGINES.includes(engine as VeloxySqlEngine);
}

export function assertVeloxySqlEngine(
	engine: DatabaseEngine | null | undefined,
): asserts engine is VeloxySqlEngine {
	if (!isVeloxySqlEngine(engine)) {
		throw new Error(VELOXY_SQL_ENGINE_ERROR);
	}
}

/** The query language Veloxy writes for an engine. */
export type VeloxyQueryLanguage = "sql" | "cql" | "mongo" | "redis";

/** What Veloxy's tools can do on an engine; tools that would fail are not offered. */
export type VeloxyEngineCapabilities = {
	language: VeloxyQueryLanguage;
	/** run_readonly works (every engine). */
	query: true;
	/** explain_sql returns a real plan. */
	explain: boolean;
	/** lint_sql actually checks the statement instead of returning nothing. */
	lint: boolean;
	/** describe_table can read the table's indexes. */
	indexes: boolean;
	/** propose_chart makes sense (tabular results that can be aggregated). */
	chart: boolean;
	/** The database itself refuses writes, not only Veloxy's checks. */
	databaseEnforcedReadOnly: boolean;
};

const SQL_FULL = { language: "sql", query: true, explain: true, lint: true, chart: true } as const;

export function veloxyEngineCapabilities(engine: DatabaseEngine): VeloxyEngineCapabilities {
	switch (engine) {
		case "postgres":
		case "mysql":
		case "sqlite":
			return { ...SQL_FULL, indexes: true, databaseEnforcedReadOnly: true };
		case "duckdb":
			return { ...SQL_FULL, indexes: false, databaseEnforcedReadOnly: false };
		case "clickhouse":
			return { ...SQL_FULL, lint: false, indexes: false, databaseEnforcedReadOnly: true };
		case "mssql":
		case "azuresql":
			return { ...SQL_FULL, lint: false, indexes: true, databaseEnforcedReadOnly: false };
		case "libsql":
		case "turso":
			return { ...SQL_FULL, lint: false, indexes: false, databaseEnforcedReadOnly: false };
		case "cassandra":
		case "scylladb":
			return { language: "cql", query: true, explain: false, lint: false, indexes: false, chart: true, databaseEnforcedReadOnly: false };
		case "mongo":
			return { language: "mongo", query: true, explain: false, lint: false, indexes: false, chart: true, databaseEnforcedReadOnly: false };
		case "redis":
			return { language: "redis", query: true, explain: false, lint: false, indexes: false, chart: false, databaseEnforcedReadOnly: false };
		default:
			return { language: "sql", query: true, explain: false, lint: false, indexes: false, chart: false, databaseEnforcedReadOnly: false };
	}
}

/** Why a tool is missing on an engine, phrased for the model. */
export function veloxyUnavailableReason(
	engine: DatabaseEngine,
	tool: "explain" | "lint" | "chart",
): string {
	const caps = veloxyEngineCapabilities(engine);
	const name = engine;
	if (tool === "explain") {
		return caps.language === "sql"
			? `Query plans are not available for ${name} in VeloxDB. Run the query with a small LIMIT instead.`
			: `${name} has no query plans. Run the query with a small limit instead.`;
	}
	if (tool === "lint") {
		return `There is no linter for ${name}. Run the query with run_readonly to check it.`;
	}
	return `Charts are not available for ${name}: its results are not tabular rows to aggregate.`;
}
