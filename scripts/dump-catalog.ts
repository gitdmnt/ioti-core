// Dumps the omp bundled model catalog (pi-catalog) into router/catalog.json.
// Usage: bun scripts/dump-catalog.ts [path to a pi-catalog package]
// Without an argument it reads the pi-catalog omp installed into the per-user global bun dir. To dump a newer
// release without upgrading omp: `bun add @oh-my-pi/pi-catalog@<version>` in an empty directory, then pass
// `<that directory>/node_modules/@oh-my-pi/pi-catalog`.
import { homedir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

// Imported by file URL: a Windows path (`C:\...`) is not a module specifier everywhere.
const piCatalog = join(
	process.argv[2] ?? join(homedir(), ".bun", "install", "global", "node_modules", "@oh-my-pi", "pi-catalog"),
	"src",
);
const { getBundledModels, getBundledProviders } = await import(pathToFileURL(join(piCatalog, "index.ts")).href);
const { buildModel } = await import(pathToFileURL(join(piCatalog, "build.ts")).href);

/**
 * Kimi Code rows are Chat Completions models in pi-catalog, but omp (pi-ai `streamKimi`) sends the ones
 * whose `kimiApiFormat` is "anthropic" to Kimi's Anthropic-compatible endpoint, as the Anthropic Messages
 * model its OpenAI/Anthropic shim builds: K3 (`thinkingFormat` "kimi") with adaptive thinking.
 */
function asSentByOmp(m: any): any {
	if (m.provider !== "kimi-code" || m.compat?.kimiApiFormat !== "anthropic") return m;
	return buildModel({
		id: m.id,
		name: m.name,
		api: "anthropic-messages",
		provider: m.provider,
		baseUrl: m.baseUrl.replace(/\/v1\/?$/, ""),
		headers: m.headers,
		contextWindow: m.contextWindow,
		maxTokens: m.maxTokens,
		reasoning: m.reasoning,
		...(m.compat.thinkingFormat === "kimi" && m.thinking ? { thinking: { ...m.thinking, mode: "anthropic-adaptive" } } : {}),
		input: m.input,
		cost: m.cost,
	});
}

// Wire APIs the router can send (genai adapters + the Antigravity CLI host, `antigravity-acp`).
const APIS: Record<string, true> = {
	"openai-completions": true,
	openrouter: true,
	"anthropic-messages": true,
	"openai-responses": true,
	"azure-openai-responses": true,
	"openai-codex-responses": true,
	"bedrock-converse-stream": true,
	"google-generative-ai": true,
	"google-vertex": true,
	"ollama-chat": true,
	"antigravity-acp": true,
};

// Image models (`kind: "image"`) the router's `generate_image` can call, by catalog api. OpenAI's own
// gpt-image rows come as hosted Responses tools; with an API key the router calls the Images API instead.
const IMAGE_APIS: Record<string, true> = {
	"openai-images": true,
	"openrouter-images": true,
	"google-generative-ai": true,
	"openai-responses": true,
	"openai-codex-responses": true,
	"antigravity-acp": true,
};

// OpenAI Images API models pi-catalog does not list yet (developers.openai.com/api/docs/models, 2026-11).
// Rates are the text input and image output token prices; image input ($8/M) is billed as text input.
const EXTRA_OPENAI_IMAGES = ["gpt-image-2.5-flare", "gpt-image-2.5-sunburst", "gpt-image-2.6-flare", "gpt-image-2.6-sunburst"];
// Shut down by OpenAI on 2026-10-23.
const RETIRED = new Set(["openai/gpt-image-1"]);

// Thinking levels the router has (ioti-core router/src/types.rs `Effort`). Levels beyond them (Codex's opt-in
// `persistent`) are left out of the ladder and its maps.
const EFFORTS = new Set(["off", "minimal", "low", "medium", "high", "xhigh", "max"]);
function knownLevels(map: Record<string, unknown> | undefined): Record<string, unknown> | undefined {
	const kept = Object.entries(map ?? {}).filter(([level]) => EFFORTS.has(level));
	return kept.length ? Object.fromEntries(kept) : undefined;
}

// Fallbacks for rows whose limits pi-catalog leaves unknown (null).
const DEFAULT_CONTEXT_WINDOW = 128_000;
const DEFAULT_MAX_TOKENS = 16_384;

const rows: Record<string, unknown>[] = [];
for (const provider of getBundledProviders()) {
	for (const bundled of getBundledModels(provider)) {
		const m = asSentByOmp(bundled);
		const image = m.kind === "image";
		if (image ? !IMAGE_APIS[m.api] : m.kind || !APIS[m.api]) continue;
		if (RETIRED.has(`${m.provider}/${m.id}`)) continue;
		const api = image && m.provider === "openai" && m.api === "openai-responses" ? "openai-images" : m.api;
		const compat: Record<string, unknown> = {};
		if (m.requestModelId && m.requestModelId !== m.id) compat.request_model_id = m.requestModelId;
		// How omp rewrites the id on the wire (pi-catalog `compat.wireModelIdMode`): ClinePass adds
		// `cline-pass/`, Fireworks and Fire Pass take the `accounts/fireworks/...` path. OpenRouter's mode only
		// appends a routing variant the router does not send.
		const idMode = m.compat?.wireModelIdMode;
		if (idMode && idMode !== "raw" && idMode !== "openrouter") compat.wire_model_id_mode = idMode;
		if (m.omitMaxOutputTokens) compat.omit_max_tokens = true;
		// omp drops sampling parameters for such rows on every wire (pi-ai `withSupportedSamplingParams`):
		// Opus 4.7+, Fable/Mythos 5, GPT-5 class.
		if (m.compat?.supportsSamplingParams === false) compat.no_sampling = true;
		// GPT-5.6 Pro: the base model with `reasoning.mode` "pro" (pi-ai openai-responses).
		if (m.reasoningMode) compat.reasoning_mode = m.reasoningMode;
		if (m.api.endsWith("responses")) {
			// xAI rejects `reasoning.summary` (pi-catalog `compat.supportsReasoningSummary`).
			if (m.compat?.supportsReasoningSummary === false) compat.no_reasoning_summary = true;
			// Hosts that do not return encrypted reasoning (Abliteration, Sakana, OpenCode Zen's Muse Spark):
			// no `include` (pi-catalog `compat.includeEncryptedReasoning`).
			if (m.compat?.includeEncryptedReasoning === false) compat.no_encrypted_reasoning = true;
			// GPT-6.2 never prompt-caches top-level `instructions`: the system prompt goes as a leading
			// developer message (pi-catalog `compat.uncachedInstructions`).
			if (m.compat?.uncachedInstructions) compat.uncached_instructions = true;
		}
		// Claude 5 lines whose signed thinking is bound to the conversation prefix, on routes that take the
		// binding controls: omp sends `thinking.block_binding` with drop_block (pi-ai anthropic-messages and
		// bedrock-converse-stream).
		if (m.thinking?.prefixBinding && m.compat?.supportsThinkingBindingControls) compat.prefix_binding = true;
		// GPT-6.2+ on the Responses APIs: a reasoning item is dropped by the API when content before it
		// changed (`input_transformations` `prefix_mismatch`; pi-catalog `thinking-prefix-binding` on-api
		// responses). The router replays such items' summaries as text instead (wire/responses.rs).
		if (m.thinking?.prefixBinding && m.api.endsWith("responses")) compat.prefix_binding = true;
		if (m.api === "openai-completions" || m.api === "openrouter") {
			const c = m.compat ?? {};
			if (c.maxTokensField) compat.max_tokens_field = c.maxTokensField;
			if (c.supportsUsageInStreaming === false) compat.no_stream_usage = true;
			// "openrouter" on a Completions host means the `reasoning: {effort}` object, as on OpenRouter itself.
			if (c.thinkingFormat && c.thinkingFormat !== "openai" && !(m.api === "openrouter" && c.thinkingFormat === "openrouter")) {
				compat.thinking_format = c.thinkingFormat;
			}
			// Flags whose absence makes the host reject the request.
			if (c.supportsMultipleSystemMessages) compat.multi_system = true;
			if (c.requiresToolResultName) compat.tool_result_name = true;
			if (c.requiresMistralToolIds) compat.mistral_tool_ids = true;
			if (c.requiresAssistantAfterToolResult) compat.assistant_after_tool_result = true;
			if (c.requiresReasoningContentForToolCalls) {
				compat.reasoning_for_tool_calls = true;
				// Hosts accepting a placeholder get ".", strict ones (DeepSeek) an empty string.
				if (c.allowsSyntheticReasoningContentForToolCalls && ["openai", "openrouter", "zai"].includes(c.thinkingFormat)) {
					compat.synthetic_reasoning = true;
				}
			}
			if (c.requiresReasoningContentForAllAssistantTurns) compat.reasoning_all_turns = true;
			if (c.reasoningContentField && c.reasoningContentField !== "reasoning_content") {
				compat.reasoning_field = c.reasoningContentField;
			}
			if (c.supportsReasoningEffort === false) compat.no_reasoning_effort = true;
			// Host takes no reasoning parameter at all, on or off (GitHub Copilot's Chat Completions models).
			if (c.supportsReasoningParams === false) compat.no_reasoning_params = true;
			// Moonshot Kimi K2.6 keeps earlier turns' thinking: `thinking.keep` "all" next to the switch.
			if (c.thinkingKeep) compat.thinking_keep = c.thinkingKeep;
			if (c.supportsStrictMode) compat.strict_tools = true;
			// Qwen 3.8+ templates read the level as `reasoning_effort` next to the thinking switch.
			if (c.qwenTemplateReasoningEffort) compat.qwen_template_effort = true;
			// Compat overlay omp applies while thinking is on (pi-ai `resolveOpenAICompatPolicy`): another
			// switch and fields merged into the body (Alibaba Qwen 3.8, DeepSeek, Modular).
			const w = c.whenThinking as Record<string, unknown> | undefined;
			if (w) {
				const when: Record<string, unknown> = {};
				if (w.thinkingFormat !== c.thinkingFormat) when.thinking_format = w.thinkingFormat;
				if (w.reasoningDisableMode !== c.reasoningDisableMode) when.reasoning_disable_mode = w.reasoningDisableMode;
				if (w.extraBody && JSON.stringify(w.extraBody) !== JSON.stringify(c.extraBody)) when.extra_body = w.extraBody;
				if (Object.keys(when).length) compat.when_thinking = when;
			}
		}
		// Reasoning effort ladder (ioti-core router/src/thinking.rs). A reasoning model without one has no
		// effort dial: an empty ladder, so no effort is sent.
		if (m.reasoning && !image) {
			const t = m.thinking;
			const thinking: Record<string, unknown> = {
				mode: t?.mode ?? "effort",
				efforts: (t?.efforts ?? []).filter((e: string) => EFFORTS.has(e)),
			};
			if (t?.defaultLevel && EFFORTS.has(t.defaultLevel)) thinking.default_level = t.defaultLevel;
			const effortMap = knownLevels(t?.effortMap);
			if (effortMap) thinking.effort_map = effortMap;
			const budgets = knownLevels(t?.effortBudgets);
			if (budgets) thinking.effort_budgets = budgets;
			// Keyed by level; "off" is the id a thinking-off request goes to.
			const routing = knownLevels(t?.effortRouting);
			if (routing) thinking.effort_routing = routing;
			if (t?.supportsDisplay !== undefined) thinking.supports_display = t.supportsDisplay;
			// Thinking-off: mandatory-reasoning models run at their default level instead, unless the wire
			// has an explicit off for them.
			if (t?.requiresEffort) thinking.requires_effort = true;
			if (t?.suppressWhenOff) thinking.suppress_when_off = true;
			compat.thinking = thinking;
			const c = (m.compat ?? {}) as Record<string, unknown>;
			const wire = knownLevels(c.reasoningEffortMap as Record<string, unknown> | undefined);
			if (wire) compat.reasoning_effort_map = wire;
			// How the host turns thinking off. Hosts without reasoning params take none; "omit" sends nothing.
			const disable = c.reasoningDisableMode as string | undefined;
			if (disable && disable !== "omit" && c.supportsReasoningParams !== false) compat.reasoning_disable_mode = disable;
			if (c.disabledThinking) compat.disabled_thinking = c.disabledThinking;
			if (c.supportsBetweenToolsThinking) compat.between_tools = true;
			if (c.betweenToolsEffort) compat.between_tools_effort = c.betweenToolsEffort;
		}
		// Hosted web search backend (`web_search` tool grounding) and its cheaper same-provider swap.
		if (m.webSearch) compat.web_search = m.webSearch;
		if (m.webSearchModel) compat.web_search_model = m.webSearchModel;
		// Chat model that can carry a Responses `image_generation` call (hosted image models).
		if (m.hostedImage && !image) compat.hosted_image = true;
		rows.push({
			provider: m.provider,
			id: m.id,
			name: m.name,
			api,
			...(image ? { kind: "image" } : {}),
			base_url: m.baseUrl ?? "",
			reasoning: Boolean(m.reasoning),
			input: m.input,
			// pi-catalog rates are already USD per million tokens.
			cost: {
				input: m.cost?.input ?? 0,
				output: m.cost?.output ?? 0,
				cache_read: m.cost?.cacheRead ?? 0,
				cache_write: m.cost?.cacheWrite ?? 0,
			},
			context_window: m.contextWindow ?? DEFAULT_CONTEXT_WINDOW,
			max_tokens: m.maxTokens ?? DEFAULT_MAX_TOKENS,
			headers: m.headers ?? {},
			...(Object.keys(compat).length ? { compat } : {}),
		});
	}
}

const gptImage2 = rows.find(r => r.provider === "openai" && r.id === "gpt-image-2");
for (const id of EXTRA_OPENAI_IMAGES) {
	if (!gptImage2 || rows.some(r => r.provider === "openai" && r.id === id)) continue;
	rows.push({ ...gptImage2, id, name: id.replace(/^gpt-image/, "GPT Image").replace(/-(\w)/g, (_, c) => ` ${c.toUpperCase()}`) });
}

// Prices checked against the providers' own price pages that pi-catalog lacks: rates for rows it prices
// at 0 and the long-context tier (`long_context`: the rates for prompts above `above` tokens). A cost
// applies only while pi-catalog still has no price for the row; a tier always applies.
const CORRECTIONS: Record<string, { cost?: Record<string, number>; long_context?: unknown }> = {
	"aimlapi/gemini-2.5-flash": {cost: {input: 0.3, output: 2.5, cache_read: 0, cache_write: 0}},
	"aimlapi/gemini-2.5-flash-lite": {cost: {input: 0.075, output: 0.3, cache_read: 0, cache_write: 0}},
	"aimlapi/gemini-3-flash-preview": {cost: {input: 0.5, output: 3, cache_read: 0, cache_write: 0}},
	"aimlapi/gemini-3.1-pro-preview": {cost: {input: 2, output: 12, cache_read: 0, cache_write: 0}},
	"cloudflare-ai-gateway/google/gemini-3.1-pro": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0}}},
	"commandcode/google/gemini-4-neon": {cost: {input: 3, output: 15, cache_read: 0.15, cache_write: 0}},
	"google-vertex/gemini-3.1-pro-preview": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0}}},
	"google/gemini-2.5-pro": {long_context: {above: 200000, cost: {input: 2.5, output: 15, cache_read: 0.25, cache_write: 0}}},
	"google/gemini-3.1-pro-preview": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0}}},
	"google/gemini-3.1-pro-preview-customtools": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0}}},
	"openrouter/google/gemini-2.5-flash-image": {cost: {input: 0.3, output: 0, cache_read: 0, cache_write: 0}},
	"openrouter/google/gemini-2.5-pro": {long_context: {above: 200000, cost: {input: 2.5, output: 15, cache_read: 0.25, cache_write: 0.375}}},
	"openrouter/google/gemini-2.5-pro-preview": {long_context: {above: 200000, cost: {input: 2.5, output: 15, cache_read: 0.25, cache_write: 0.375}}},
	"openrouter/google/gemini-3-pro-image-preview": {cost: {input: 2, output: 0, cache_read: 0, cache_write: 0}},
	"openrouter/google/gemini-3.1-flash-image": {cost: {input: 0.5, output: 0, cache_read: 0, cache_write: 0}},
	"openrouter/google/gemini-3.1-flash-image-preview": {cost: {input: 0.5, output: 0, cache_read: 0, cache_write: 0}},
	"openrouter/google/gemini-3.1-flash-lite-image": {cost: {input: 0.25, output: 0, cache_read: 0, cache_write: 0}},
	"openrouter/google/gemini-3.1-pro-preview": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0.375}}},
	"openrouter/google/gemini-3.1-pro-preview-customtools": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0.375}}},
	"openrouter/google/gemini-3.1-pro-preview:batch": {long_context: {above: 200000, cost: {input: 2, output: 9, cache_read: 0, cache_write: 0}}},
	"openrouter/google/gemini-nano-banana-2.1": {cost: {input: 1.5, output: 0, cache_read: 0, cache_write: 0}},
	"venice/gemini-3-1-pro-preview": {long_context: {above: 200000, cost: {input: 5, output: 22.5, cache_read: 0.5, cache_write: 0.5}}},
	"vercel-ai-gateway/google/gemini-2.5-pro": {long_context: {above: 200000, cost: {input: 2.5, output: 15, cache_read: 0.25, cache_write: 0}}},
	"vercel-ai-gateway/google/gemini-2.5-pro-batch": {long_context: {above: 200000, cost: {input: 1.25, output: 7.5, cache_read: 0.25, cache_write: 0}}},
	"vercel-ai-gateway/google/gemini-3.1-pro-preview": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0}}},
	"vercel-ai-gateway/google/gemini-3.1-pro-preview-batch": {long_context: {above: 200000, cost: {input: 2, output: 9, cache_read: 0.4, cache_write: 0}}},
	"zenmux/google/gemini-3.1-pro-preview": {long_context: {above: 200000, cost: {input: 4, output: 18, cache_read: 0.4, cache_write: 0}}},
};
for (const row of rows) {
	const fix = CORRECTIONS[`${row.provider}/${row.id}`];
	if (!fix) continue;
	const cost = row.cost as Record<string, number>;
	if (fix.cost && cost.input === 0 && cost.output === 0) row.cost = fix.cost;
	if (fix.long_context) row.long_context = fix.long_context;
}

// Gemini chat models take audio input (https://ai.google.dev/gemini-api/docs/audio); pi-catalog lists
// text and image only. Image, Live, robotics and computer-use rows are left as they are.
const AUDIO_PROVIDERS = new Set(["google", "google-vertex", "antigravity-cli"]);
for (const row of rows) {
	const id = row.id as string;
	const input = row.input as string[];
	if (!AUDIO_PROVIDERS.has(row.provider as string) || row.kind || !id.startsWith("gemini-")) continue;
	if (/image|live|robotics|computer-use/.test(id) || input.includes("audio")) continue;
	row.input = [...input, "audio"];
}

rows.sort((a, b) => `${a.provider}/${a.id}`.localeCompare(`${b.provider}/${b.id}`));
const out = join(import.meta.dir, "../router/catalog.json");
await Bun.write(out, `[\n${rows.map(r => JSON.stringify(r)).join(",\n")}\n]\n`);
console.log(`wrote ${rows.length} models to ${out}`);
