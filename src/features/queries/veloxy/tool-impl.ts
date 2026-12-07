import type {
	DatabaseEngine,
	ForeignKeyEdge,
	QueryEditorMetadata,
	QueryEditorTable,
} from "@/data/types";
import { VELOXY_MAX_CHART_ROWS, VELOXY_SAMPLE_ROWS } from "@/data/types";
import { veloxDbRepository } from "@/data/repositories";
import { buildExplainSql } from "@/features/queries/queries";
import {
	peekVeloxyForeignKeys,
	peekVeloxyMetadata,
	preloadVeloxyCatalog,
	withTimeout,
} from "@/features/queries/veloxy/metadata-cache";
import { buildProposeChartResult } from "@/features/queries/veloxy/propose-chart";
import { rankSchemaContext } from "@/features/queries/veloxy/schema-rank";
import {
	veloxyEngineCapabilities,
	veloxyUnavailableReason,
} from "@/features/queries/veloxy/sql-engines";
import {
	describeTableTool,
	explainSqlTool,
	lintSqlTool,
	proposeChartTool,
	runReadonlyTool,
	searchSchemaTool,
} from "@/features/queries/veloxy/tools";

export type VeloxyToolContext = {
	connectionId: string;
	engine: DatabaseEngine;
	targetTable?: { schema: string; name: string } | null;
};

function requireContext(context: { context: VeloxyToolContext }): VeloxyToolContext {
	const current = context.context;
	if (!current?.connectionId || !current.engine) {
		throw new Error("Select a database connection first.");
	}
	return current;
}

/**
 * The plan statement Veloxy sends. SQL Server and ClickHouse take a plain
 * `EXPLAIN <query>`, which the backend turns into SHOWPLAN or
 * `EXPLAIN indexes = 1`; the others use the editor's EXPLAIN form.
 */
export function buildAgentExplainSql(engine: DatabaseEngine, sql: string): string {
	const trimmed = sql.trim().replace(/;\s*$/, "");
	if (engine === "mssql" || engine === "azuresql" || engine === "clickhouse") {
		return /^explain\b/i.test(trimmed) ? trimmed : `EXPLAIN ${trimmed}`;
	}
	return buildExplainSql(engine, trimmed, { analyze: false });
}

export const searchSchema = searchSchemaTool.server<VeloxyToolContext>(async (input, context) => {
	const { connectionId, targetTable } = requireContext(context);
	const metadata = peekVeloxyMetadata(connectionId);
	const foreignKeys = peekVeloxyForeignKeys(connectionId) ?? [];
	if (!metadata) {
		preloadVeloxyCatalog(connectionId);
		return { tables: [], foreignKeys, truncated: true };
	}
	return rankSchemaContext({
		metadata,
		foreignKeys,
		query: input.query,
		targetTable,
	});
});

/** Enum labels for a column whose data type names an enum (e.g. `public.order_status`). */
function enumValuesForType(
	metadata: QueryEditorMetadata | null,
	dataType: string,
): string[] | undefined {
	const enums = metadata?.enums;
	if (!enums?.length) return undefined;
	const normalized = dataType.trim().toLowerCase().replace(/\[\]$/, "");
	const match = enums.find((item) => {
		const enumName = item.name.toLowerCase();
		return enumName === normalized || enumName.endsWith(`.${normalized}`);
	});
	return match?.values;
}

function findCatalogTable(
	metadata: QueryEditorMetadata | null,
	schema: string,
	name: string,
): QueryEditorTable | undefined {
	return metadata?.tables.find(
		(candidate) =>
			candidate.schema.toLowerCase() === schema.toLowerCase() &&
			candidate.name.toLowerCase() === name.toLowerCase(),
	);
}

function relatedForeignKeys(
	foreignKeys: ForeignKeyEdge[],
	schema: string,
	name: string,
) {
	return foreignKeys.filter(
		(edge) =>
			(edge.fromSchema.toLowerCase() === schema.toLowerCase() &&
				edge.fromTable.toLowerCase() === name.toLowerCase()) ||
			(edge.toSchema.toLowerCase() === schema.toLowerCase() &&
				edge.toTable.toLowerCase() === name.toLowerCase()),
	);
}

type VeloxyIndex = {
	name: string;
	definition: string;
	isPrimary: boolean;
	isUnique: boolean;
};

/** Engines whose `get_table_indexes` reads real index definitions. */
const INDEX_LOOKUP_TIMEOUT_MS = 5_000;
const indexCache = new Map<string, VeloxyIndex[]>();

/**
 * The table's indexes, so index advice does not repeat what already exists.
 * One cheap catalog query per table, cached for the session. `null` means
 * they could not be read (unsupported engine, timeout, error).
 */
async function loadTableIndexes(
	connectionId: string,
	engine: DatabaseEngine,
	schema: string,
	name: string,
): Promise<VeloxyIndex[] | null> {
	if (!veloxyEngineCapabilities(engine).indexes) return null;
	const key = `${connectionId}::${schema.toLowerCase()}.${name.toLowerCase()}`;
	const cached = indexCache.get(key);
	if (cached) return cached;
	try {
		const result = await withTimeout(
			veloxDbRepository.getTableIndexes(connectionId, { schema, name, previewQuery: "" }),
			INDEX_LOOKUP_TIMEOUT_MS,
			"Index lookup",
		);
		const indexes = result.indexes.map((index) => ({
			name: index.indexName,
			definition: index.definition,
			isPrimary: index.isPrimary,
			isUnique: index.isUnique,
		}));
		indexCache.set(key, indexes);
		return indexes;
	} catch {
		return null;
	}
}

const INDEXES_UNKNOWN_NOTE =
	"Indexes could not be read for this table; say so instead of assuming none exist.";

function describeFromCatalog(
	schema: string,
	name: string,
	catalogTable: QueryEditorTable,
	metadata: QueryEditorMetadata | null,
	foreignKeys: ForeignKeyEdge[],
	indexes: VeloxyIndex[] | null,
) {
	// A primary key column is unique on its own only when the key has one column.
	const primaryKeyColumns = catalogTable.columns.filter((column) => column.isPrimaryKey).length;
	return {
		schema,
		name,
		estimatedRows: catalogTable.estimatedRows ?? null,
		comment: indexes
			? (catalogTable.comment ?? null)
			: [catalogTable.comment, INDEXES_UNKNOWN_NOTE].filter(Boolean).join(" "),
		columns: catalogTable.columns.map((column) => {
			const enumValues = enumValuesForType(metadata, column.dataType);
			return {
				columnName: column.name,
				dataType: column.dataType,
				isNullable: column.isNullable ?? true,
				isPrimaryKey: column.isPrimaryKey ?? false,
				isUnique: Boolean(column.isPrimaryKey) && primaryKeyColumns === 1,
				columnDefault: null,
				comment: column.comment ?? null,
				...(enumValues ? { enumValues } : {}),
			};
		}),
		indexes: indexes ?? [],
		foreignKeys: relatedForeignKeys(foreignKeys, schema, name),
	};
}

export const describeTable = describeTableTool.server<VeloxyToolContext>(async (input, context) => {
	const { connectionId, engine } = requireContext(context);
	const schema = input.schema;
	const name = (input.name ?? input.table ?? "").trim();
	if (!name) {
		throw new Error("Table name is required.");
	}

	const peekedKeys = peekVeloxyForeignKeys(connectionId);
	const peekedMeta = peekVeloxyMetadata(connectionId);
	if (!peekedMeta) {
		preloadVeloxyCatalog(connectionId);
	}
	const foreignKeys = peekedKeys ?? [];
	const metadata = peekedMeta;
	const catalogTable = findCatalogTable(metadata, schema, name);
	if (catalogTable && catalogTable.columns.length > 0) {
		const indexes = await loadTableIndexes(
			connectionId,
			engine,
			catalogTable.schema,
			catalogTable.name,
		);
		return describeFromCatalog(schema, name, catalogTable, metadata, foreignKeys, indexes);
	}

	return {
		schema,
		name,
		estimatedRows: catalogTable?.estimatedRows ?? null,
		comment:
			catalogTable?.comment ??
			"This table is not in the cached catalog. Use the database overview or search_schema instead of waiting on another describe.",
		columns: (catalogTable?.columns ?? []).map((column) => ({
			columnName: column.name,
			dataType: column.dataType,
			isNullable: column.isNullable ?? true,
			isPrimaryKey: column.isPrimaryKey ?? false,
			isUnique: column.isPrimaryKey ?? false,
			columnDefault: null,
			comment: column.comment ?? null,
		})),
		indexes: [],
		foreignKeys: relatedForeignKeys(foreignKeys, schema, name),
	};
});

export const runReadonly = runReadonlyTool.server<VeloxyToolContext>(async (input, context) => {
	const { connectionId } = requireContext(context);
	const result = await withTimeout(
		veloxDbRepository.veloxyRunReadonly({
			connectionId,
			sql: input.sql,
		}),
		20_000,
		"Query",
	);
	return {
		columns: result.columns,
		rowCount: result.rowCount,
		truncated: result.truncated || result.rows.length > VELOXY_SAMPLE_ROWS,
		executionMs: result.executionMs,
		sampleRows: result.rows.slice(0, VELOXY_SAMPLE_ROWS),
	};
});

export const explainSql = explainSqlTool.server<VeloxyToolContext>(async (input, context) => {
	const { connectionId, engine } = requireContext(context);
	if (!veloxyEngineCapabilities(engine).explain) {
		throw new Error(veloxyUnavailableReason(engine, "explain"));
	}
	const planSql = buildAgentExplainSql(engine, input.sql);
	const result = await withTimeout(
		veloxDbRepository.veloxyRunReadonly({
			connectionId,
			sql: planSql,
		}),
		20_000,
		"Query plan",
	);
	return {
		planSql,
		columns: result.columns,
		rows: result.rows.slice(0, VELOXY_SAMPLE_ROWS),
		executionMs: result.executionMs,
	};
});

export const lintSql = lintSqlTool.server<VeloxyToolContext>(async (input, context) => {
	const { connectionId, engine } = requireContext(context);
	if (!veloxyEngineCapabilities(engine).lint) {
		throw new Error(veloxyUnavailableReason(engine, "lint"));
	}
	const result = await withTimeout(
		veloxDbRepository.lintSql({
			connectionId,
			sql: input.sql,
		}),
		12_000,
		"SQL lint",
	);
	return {
		diagnostics: result.diagnostics.map((diagnostic) => ({
			message: diagnostic.message,
			severity: diagnostic.severity,
			line: diagnostic.line ?? null,
			column: diagnostic.column ?? null,
		})),
	};
});

export const proposeChart = proposeChartTool.server<VeloxyToolContext>(async (input, context) => {
	const { connectionId, engine } = requireContext(context);
	if (!veloxyEngineCapabilities(engine).chart) {
		throw new Error(veloxyUnavailableReason(engine, "chart"));
	}
	const result = await withTimeout(
		veloxDbRepository.veloxyRunReadonly({
			connectionId,
			sql: input.sql,
			maxRows: VELOXY_MAX_CHART_ROWS,
		}),
		20_000,
		"Chart query",
	);
	return buildProposeChartResult({
		sql: input.sql,
		title: input.title,
		chartType: input.chartType,
		encodings: input.encodings,
		result,
	});
});

export const veloxyServerTools = [
	searchSchema,
	describeTable,
	runReadonly,
	explainSql,
	lintSql,
	proposeChart,
];

/**
 * Only the tools that work on `engine`, so the model is never offered one
 * that can only fail. Each tool still refuses with a clear reason if called.
 */
export function veloxyToolsForEngine(engine: DatabaseEngine) {
	const caps = veloxyEngineCapabilities(engine);
	return veloxyServerTools.filter((tool) => {
		if (tool === explainSql) return caps.explain;
		if (tool === lintSql) return caps.lint;
		if (tool === proposeChart) return caps.chart;
		return true;
	});
}
