import { useCallback, useEffect, useMemo, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { chat, maxIterations } from "@tanstack/ai";
import type { ChatFetcher } from "@tanstack/ai-client";
import type { StreamChunk } from "@tanstack/ai";
import { createOpenRouterText } from "@tanstack/ai-openrouter";
import { useChat } from "@tanstack/ai-react";

import { queryKeys } from "@/data/query-keys";
import type { DatabaseEngine } from "@/data/types";
import { HTTPClient } from "@openrouter/sdk";
import { aiChatFetch, getAiProvider, isLocalAiEndpoint } from "@/lib/ai-providers";
import { useSettings } from "@/lib/settings";
import { createVeloxySqlitePersistence } from "@/features/queries/veloxy/sqlite-persistence";
import {
	peekVeloxyForeignKeys,
	peekVeloxyMetadata,
	preloadVeloxyCatalog,
} from "@/features/queries/veloxy/metadata-cache";
import { buildSchemaBrief } from "@/features/queries/veloxy/schema-brief";
import { veloxySystemPrompt } from "@/features/queries/veloxy/system-prompt";
import { veloxyToolsForEngine } from "@/features/queries/veloxy/tool-impl";
import {
	startTurnDeadline,
	turnLimits,
	withTurnDeadline,
} from "@/features/queries/veloxy/turn-deadline";

const VELOXY_MAX_TOOL_ROUNDS = 6;

function loadSchemaBrief(connectionId: string): string | null {
	const metadata = peekVeloxyMetadata(connectionId);
	if (!metadata) {
		preloadVeloxyCatalog(connectionId);
		return null;
	}
	return buildSchemaBrief({
		metadata,
		foreignKeys: peekVeloxyForeignKeys(connectionId) ?? [],
	});
}

export type UseVeloxyChatOptions = {
	threadId: string;
	connectionId: string | null;
	engine: DatabaseEngine | null;
	databaseName?: string | null;
	targetTable?: { schema: string; name: string } | null;
	model: string;
	apiKey: string;
	baseUrl?: string | null;
};

export function useVeloxyChat({
	threadId,
	connectionId,
	engine,
	databaseName,
	targetTable,
	model,
	apiKey,
	baseUrl,
}: UseVeloxyChatOptions) {
	const queryClient = useQueryClient();
	const ctxRef = useRef({
		connectionId,
		engine,
		databaseName,
		targetTable,
		model,
		apiKey,
		baseUrl,
	});
	useEffect(() => {
		ctxRef.current = {
			connectionId,
			engine,
			databaseName,
			targetTable,
			model,
			apiKey,
			baseUrl,
		};
	}, [connectionId, engine, databaseName, targetTable, model, apiKey, baseUrl]);

	useEffect(() => {
		if (!connectionId) return;
		preloadVeloxyCatalog(connectionId);
	}, [connectionId]);

	const fetcher = useCallback<ChatFetcher>(async ({ messages }, { signal }) => {
		const current = ctxRef.current;
		if (!current.connectionId || !current.engine) {
			throw new Error("Select a database connection first.");
		}
		const isLocal = isLocalAiEndpoint(current.baseUrl);
		const provider = getAiProvider(useSettings.getState().veloxyProvider);
		if (!isLocal && provider.requiresKey && !current.apiKey.trim()) {
			throw new Error(`Add your ${provider.label} API key in Settings → Veloxy.`);
		}
		if (!current.model.trim()) {
			throw new Error("Choose a Veloxy model in Settings.");
		}

		const abortController = new AbortController();
		const onAbort = () => abortController.abort();
		if (signal.aborted) onAbort();
		else signal.addEventListener("abort", onAbort, { once: true });
		// Stops a stalled turn without cutting off one that is still making progress.
		let timedOut = false;
		const deadline = startTurnDeadline(turnLimits(isLocal), () => {
			timedOut = true;
			abortController.abort();
		});

		const effectiveApiKey = current.apiKey.trim() || (isLocal ? "ollama" : "");
		// The OpenRouter client speaks the OpenAI chat-completions protocol, so
		// it drives every provider; requests go through the native HTTP client.
		const openRouterConfig: Record<string, unknown> = {
			httpReferer: "https://github.com/veloxbase/veloxdb",
			appTitle: "VeloxDB",
			httpClient: new HTTPClient({ fetcher: aiChatFetch }),
		};
		if (current.baseUrl?.trim()) {
			openRouterConfig.serverURL = current.baseUrl.trim().replace(/\/+$/, "");
		}

		const adapter = createOpenRouterText(
			current.model as Parameters<typeof createOpenRouterText>[0],
			effectiveApiKey,
			openRouterConfig as Parameters<typeof createOpenRouterText>[2],
		);

		const schemaBrief = loadSchemaBrief(current.connectionId);

		const stream = chat({
			adapter,
			messages,
			systemPrompts: [
				veloxySystemPrompt({
					engine: current.engine,
					database: current.databaseName,
					targetTable: current.targetTable,
					schemaBrief,
				}),
			],
			tools: veloxyToolsForEngine(current.engine),
			context: {
				connectionId: current.connectionId,
				engine: current.engine,
				targetTable: current.targetTable,
			},
			abortController,
			agentLoopStrategy: maxIterations(VELOXY_MAX_TOOL_ROUNDS),
		}) as AsyncIterable<StreamChunk>;

		return (async function* () {
			try {
				yield* withTurnDeadline(stream, deadline);
			} catch (error) {
				if (timedOut) {
					throw new Error(
						isLocal
							? "Veloxy stopped: the local model stopped responding. Try a smaller model or a shorter question."
							: "Veloxy stopped: the model stopped responding. Try again.",
					);
				}
				throw error;
			} finally {
				deadline.clear();
				signal.removeEventListener("abort", onAbort);
			}
		})();
	}, []);

	const persistence = useMemo(
		() =>
			createVeloxySqlitePersistence({
				getConnectionId: () => ctxRef.current.connectionId,
				getDatabaseName: () => ctxRef.current.databaseName,
				onSaved: () => {
					const id = ctxRef.current.connectionId;
					if (!id) return;
					void queryClient.invalidateQueries({ queryKey: queryKeys.veloxyThreads(id) });
				},
			}),
		[queryClient],
	);

	return useChat({
		threadId,
		persistence,
		fetcher,
	});
}
