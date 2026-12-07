import { describe, expect, it } from "vitest";

import type { DatabaseEngine } from "@/data/types";
import { veloxyEngineCapabilities } from "./sql-engines";
import { veloxySystemPrompt } from "./system-prompt";
import { buildAgentExplainSql, veloxyToolsForEngine } from "./tool-impl";

const toolNames = (engine: DatabaseEngine) =>
	veloxyToolsForEngine(engine).map((tool) => tool.name);

describe("Veloxy engine support", () => {
	it("offers only the tools that work on each engine", () => {
		expect(toolNames("postgres")).toEqual([
			"search_schema", "describe_table", "run_readonly", "explain_sql", "lint_sql", "propose_chart",
		]);
		expect(toolNames("mssql")).toContain("explain_sql");
		expect(toolNames("mssql")).not.toContain("lint_sql");
		expect(toolNames("clickhouse")).toContain("explain_sql");
		expect(toolNames("cassandra")).toEqual(["search_schema", "describe_table", "run_readonly", "propose_chart"]);
		expect(toolNames("mongo")).toEqual(["search_schema", "describe_table", "run_readonly", "propose_chart"]);
		expect(toolNames("redis")).toEqual(["search_schema", "describe_table", "run_readonly"]);
	});

	it("reads indexes only where the backend can", () => {
		expect(veloxyEngineCapabilities("mssql").indexes).toBe(true);
		expect(veloxyEngineCapabilities("clickhouse").indexes).toBe(false);
		expect(veloxyEngineCapabilities("clickhouse").databaseEnforcedReadOnly).toBe(true);
	});

	it("sends a plain EXPLAIN to SQL Server and ClickHouse", () => {
		expect(buildAgentExplainSql("mssql", "SELECT TOP 5 * FROM [dbo].[t];")).toBe("EXPLAIN SELECT TOP 5 * FROM [dbo].[t]");
		expect(buildAgentExplainSql("clickhouse", "SELECT count() FROM e")).toBe("EXPLAIN SELECT count() FROM e");
		expect(buildAgentExplainSql("postgres", "SELECT 1")).toBe("EXPLAIN (FORMAT TEXT)\nSELECT 1");
	});

	it("gives each query language its own instructions", () => {
		const mongo = veloxySystemPrompt({ engine: "mongo" });
		expect(mongo).toContain('"pipeline"');
		expect(mongo).toContain("```mongodb");
		expect(mongo).not.toContain("lint_sql, then");
		expect(mongo).not.toContain("CREATE INDEX");

		const redis = veloxySystemPrompt({ engine: "redis" });
		expect(redis).toContain("Never use KEYS");
		expect(redis).toContain("Charts are not available");

		const cql = veloxySystemPrompt({ engine: "cassandra" });
		expect(cql).toContain("partition key");
		expect(cql).toContain("There is no explain_sql");

		const pg = veloxySystemPrompt({ engine: "postgres" });
		expect(pg).toContain("call lint_sql, then run_readonly");
		expect(pg).toContain("CREATE INDEX");
	});
});
