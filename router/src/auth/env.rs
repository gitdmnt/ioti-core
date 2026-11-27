//! Provider -> environment variable fallbacks, ported from omp `env-api-key.ts` and the catalog `env` entries.
//! The first set variable wins.

const ENV_KEYS: &[(&str, &[&str])] = &[
    ("abliteration", &["ABLITERATION_API_KEY", "ABLIT_KEY"]),
    ("aiand", &["AIAND_API_KEY"]),
    ("aimlapi", &["AIMLAPI_API_KEY"]),
    ("alibaba-coding-plan", &["ALIBABA_CODING_PLAN_API_KEY"]),
    (
        "alibaba-token-plan",
        &["ALIBABA_TOKEN_PLAN_API_KEY", "BAILIAN_TOKEN_PLAN_API_KEY"],
    ),
    ("amazon-bedrock", &["AWS_BEARER_TOKEN_BEDROCK"]),
    ("anthropic", &["ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY"]),
    ("azure", &["AZURE_OPENAI_API_KEY"]),
    ("azure-openai-responses", &["AZURE_OPENAI_API_KEY"]),
    ("baseten", &["BASETEN_API_KEY"]),
    ("bedrock-mantle", &["AWS_BEARER_TOKEN_BEDROCK"]),
    ("brave", &["BRAVE_API_KEY"]),
    ("cerebras", &["CEREBRAS_API_KEY"]),
    ("charm-hyper", &["CHARM_HYPER_API_KEY", "HYPER_API_KEY"]),
    ("chutes", &["CHUTES_API_KEY"]),
    ("cline-pass", &["CLINE_API_KEY"]),
    ("cloudflare-ai-gateway", &["CLOUDFLARE_AI_GATEWAY_API_KEY"]),
    (
        "cloudflare-workers-ai",
        &["CLOUDFLARE_API_TOKEN", "CLOUDFLARE_AUTH_TOKEN"],
    ),
    (
        "commandcode",
        &["COMMAND_CODE_API_KEY", "COMMANDCODE_API_KEY"],
    ),
    ("coralbricks", &["CORAL_API_KEY", "CORALBRICKS_API_KEY"]),
    ("coreweave", &["COREWEAVE_API_KEY", "WANDB_API_KEY"]),
    ("cursor", &["CURSOR_ACCESS_TOKEN"]),
    ("deepinfra", &["DEEPINFRA_API_KEY"]),
    ("deepseek", &["DEEPSEEK_API_KEY"]),
    ("devin", &["DEVIN_API_KEY"]),
    ("exa", &["EXA_API_KEY"]),
    ("firecrawl", &["FIRECRAWL_API_KEY"]),
    ("firepass", &["FIREPASS_API_KEY"]),
    ("fireworks", &["FIREWORKS_API_KEY"]),
    ("github-copilot", &["COPILOT_GITHUB_TOKEN"]),
    ("gitlab-duo", &["GITLAB_TOKEN"]),
    ("gitlab-duo-agent", &["GITLAB_TOKEN"]),
    ("gmi-cloud", &["GMI_API_KEY"]),
    ("google", &["GEMINI_API_KEY"]),
    ("google-vertex", &["GOOGLE_CLOUD_API_KEY"]),
    ("groq", &["GROQ_API_KEY"]),
    ("helmcode", &["HELMCODE_API_KEY"]),
    ("huggingface", &["HUGGINGFACE_HUB_TOKEN", "HF_TOKEN"]),
    ("inception", &["INCEPTION_API_KEY"]),
    ("jina", &["JINA_API_KEY"]),
    ("kagi", &["KAGI_API_KEY"]),
    ("keenable", &["KEENABLE_API_KEY"]),
    ("kilo", &["KILO_API_KEY"]),
    ("kimi-code", &["KIMI_API_KEY"]),
    ("liquid", &["LIQUID_API_KEY"]),
    ("litellm", &["LITELLM_API_KEY"]),
    ("llama.cpp", &["LLAMA_CPP_API_KEY"]),
    ("lm-studio", &["LM_STUDIO_API_KEY"]),
    ("meta", &["MODEL_API_KEY", "META_API_KEY"]),
    ("minimax", &["MINIMAX_API_KEY"]),
    ("minimax-code", &["MINIMAX_CODE_API_KEY"]),
    ("minimax-code-cn", &["MINIMAX_CODE_CN_API_KEY"]),
    ("mistral", &["MISTRAL_API_KEY"]),
    ("modal", &["MODAL_PROXY_TOKEN"]),
    ("modular", &["MODULAR_API_KEY"]),
    ("moonshot", &["MOONSHOT_API_KEY", "KIMI_API_KEY"]),
    ("nace", &["NACE_API_KEY"]),
    ("nanogpt", &["NANO_GPT_API_KEY"]),
    ("novita", &["NOVITA_API_KEY"]),
    ("nvidia", &["NVIDIA_API_KEY"]),
    ("ollama", &["OLLAMA_API_KEY"]),
    ("ollama-cloud", &["OLLAMA_CLOUD_API_KEY"]),
    ("openai", &["OPENAI_API_KEY"]),
    ("openai-codex", &["OPENAI_CODEX_OAUTH_TOKEN"]),
    ("opencode-go", &["OPENCODE_API_KEY"]),
    ("opencode-zen", &["OPENCODE_API_KEY"]),
    ("openrouter", &["OPENROUTER_API_KEY"]),
    ("otari", &["OTARI_API_KEY"]),
    ("parallel", &["PARALLEL_API_KEY"]),
    ("perplexity", &["PERPLEXITY_API_KEY"]),
    ("qianfan", &["QIANFAN_API_KEY"]),
    ("qwen-portal", &["QWEN_OAUTH_TOKEN", "QWEN_PORTAL_API_KEY"]),
    ("sakana", &["SAKANA_API_KEY", "FUGU_API_KEY"]),
    ("sambanova", &["SAMBANOVA_API_KEY"]),
    ("scaleway", &["SCW_SECRET_KEY", "SCW_API_KEY"]),
    ("siliconflow", &["SILICONFLOW_API_KEY"]),
    ("siliconflow-cn", &["SILICONFLOW_CN_API_KEY"]),
    ("singularityapi-dev", &["SINGULARITYAPI_DEV_API_KEY"]),
    ("singularityapi-tech", &["SINGULARITYAPI_TECH_API_KEY"]),
    ("snowflake", &["SNOWFLAKE_PAT"]),
    ("sofya", &["SOFYA_API_KEY"]),
    ("stencil", &["STENCIL_API_KEY"]),
    ("stepfun", &["STEPFUN_API_KEY"]),
    ("synthetic", &["SYNTHETIC_API_KEY"]),
    ("tavily", &["TAVILY_API_KEY"]),
    ("tinyfish", &["TINYFISH_API_KEY"]),
    ("together", &["TOGETHER_API_KEY"]),
    ("typesafe", &["TYPESAFE_API_KEY"]),
    ("umans", &["UMANS_AI_CODING_PLAN_API_KEY"]),
    ("venice", &["VENICE_API_KEY"]),
    ("vercel-ai-gateway", &["AI_GATEWAY_API_KEY"]),
    ("vllm", &["VLLM_API_KEY"]),
    ("wafer-serverless", &["WAFER_SERVERLESS_API_KEY"]),
    ("xai", &["XAI_API_KEY"]),
    ("xai-oauth", &["XAI_OAUTH_TOKEN", "XAI_API_KEY"]),
    ("xiaomi", &["XIAOMI_API_KEY"]),
    ("xiaomi-token-plan-ams", &["XIAOMI_TOKEN_PLAN_AMS_API_KEY"]),
    ("xiaomi-token-plan-cn", &["XIAOMI_TOKEN_PLAN_CN_API_KEY"]),
    ("xiaomi-token-plan-sgp", &["XIAOMI_TOKEN_PLAN_SGP_API_KEY"]),
    ("yolo-auto", &["YOLO_AUTO_API_KEY"]),
    ("zai", &["ZAI_API_KEY"]),
    ("zenmux", &["ZENMUX_API_KEY"]),
    ("zhipu-coding-plan", &["ZHIPU_API_KEY"]),
];

/// Environment variable names that back `provider`, in lookup order.
pub fn vars(provider: &str) -> &'static [&'static str] {
    ENV_KEYS
        .iter()
        .find(|(p, _)| *p == provider)
        .map_or(&[], |(_, vars)| vars)
}

/// First non-empty variable for `provider`: `(name, value)`.
pub fn lookup(
    provider: &str,
    get: &dyn Fn(&str) -> Option<String>,
) -> Option<(&'static str, String)> {
    vars(provider).iter().find_map(|name| {
        get(name)
            .filter(|v| !v.trim().is_empty())
            .map(|v| (*name, v.trim().to_string()))
    })
}

/// Every provider with an env fallback.
pub fn providers() -> impl Iterator<Item = &'static str> {
    ENV_KEYS.iter().map(|(p, _)| *p)
}
