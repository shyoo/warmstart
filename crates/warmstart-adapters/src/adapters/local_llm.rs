//! `local-llm` — OpenAI-compatible local inference adapter (e.g. llama.cpp).
//!
//! Mirrors `src/daemon/adapters/local-llm.ts`. There is no credential directory, quota, compaction,
//! resume, or MCP; `isolation_root` carries the server endpoint URL and quality review uses
//! `read-only` mode in stream transport.

use serde_json::{json, Map, Value};

use super::strings;
use crate::capabilities::*;
use crate::registry::Adapter;
use crate::spawn::{InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::{AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, WrapUpProtocol};
use crate::stream::{DecodeOptions, StreamDecoder, StreamEvent};
use crate::AdapterError;

const M: &str = "2026-09-04";
const NOTE: &str = "OpenAI-compatible local inference bridge (llama.cpp); stream mode, read-only for quality review.";

pub struct LocalLlm {
    info: AdapterInfo,
}

impl LocalLlm {
    pub fn new() -> Self {
        let capabilities = AdapterCapabilities {
            transports: Verified::measured(vec![Transport::Stream], M, NOTE),
            permission_modes: Verified::measured(strings(&["default", "read-only"]), M, NOTE),
            read_only_permission_mode: Verified::measured(Some("read-only".into()), M, NOTE),
            classifier_backed_auto: Verified::measured(false, M, "local inference has no write tools"),
            approval_channel: Verified::measured(ApprovalChannel::None, M, NOTE),
            manual_compact: Verified::measured(false, M, "no session state to compact"),
            compact_transport: Verified::unverified(CompactTransport::Stream, "no manual compaction"),
            autocompact_ceiling: Verified::unverified(false, "no session state to compact"),
            resume_session: Verified::measured(false, M, "each dispatch is a fresh conversation"),
            fork_session: Verified::measured(false, M, "no session state to fork"),
            native_worktree: Verified::measured(false, M, "no shell or filesystem tools"),
            image_input: Verified::measured(ImageInput::None, M, "text only"),
            mcp: Verified::measured(false, M, "tools handled by bridge function calls, not MCP"),
            agent_cli: Verified::measured(false, M, "no shell tool"),
            selectable_effort: Verified::measured(false, M, "no effort flag"),
            custom_orchestrator: Verified::unverified(false, "no such feature"),
            quota_probe: Verified::measured(QuotaProbe::None, M, "local server has no quota"),
            spend_probe: Verified::measured(SpendProbe::None, M, "runs locally; cost is unpriced"),
            stream_prompts: Verified::measured(StreamPrompts::Conversation, M, "bridge keeps stdin open for NDJSON"),
            prompt_during_turn: Verified::unverified(PromptDuringTurn::Unmeasured, "not measured"),
            output_framing: Verified::measured(OutputFraming::Delta, M, "bridge flushes chunked SSE output"),
            streams_partial_output: Verified::measured(false, M, "already chunked"),
            mints_session_id: Verified::measured(false, M, "stateless bridge"),
            metering: Verified::measured(Metering::Stream, M, "usage from OpenAI SSE final chunk"),
            max_accounts: Verified::measured(None, M, "no credential directory; endpoint URL per worker"),
        };
        let policy = AdapterPolicy {
            default_permission_mode: "default".into(),
            headless_permission_mode: None,
            bypass_permission_mode: None,
            headless_authority: HeadlessAuthority::FullUser,
            interrupt_sequence: "\x1b".into(),
            cost_model_id: "local.llm.2026-09".into(),
            wrap_up_protocol: WrapUpProtocol::Handoff,
            needs_explicit_budget: true,
            default_model: None,
            default_effort: None,
        };
        Self {
            info: AdapterInfo {
                id: "local-llm".into(),
                label: "Local LLM".into(),
                command: "local-llm-bridge".into(),
                isolation_env_var: None,
                capabilities,
                policy,
                verification: Verification::measured(M, NOTE),
                login: AdapterLogin::External {
                    reason: "Local LLM has no login. Start your llama.cpp server (or any OpenAI-compatible server) and commission it here with the endpoint URL.".into(),
                },
                usage_refresh: None,
                trust_prompt_markers: Vec::new(),
                headless_markers: Vec::new(),
            },
        }
    }
}

impl Default for LocalLlm {
    fn default() -> Self {
        Self::new()
    }
}

struct NoopDecoder;

impl StreamDecoder for NoopDecoder {
    fn decode(&mut self, _record: &Map<String, Value>) -> Vec<StreamEvent> {
        Vec::new()
    }
}

impl Adapter for LocalLlm {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }

    fn build_plan(&self, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        let launch = ctx.launchable(&self.info.command)?;
        let mut args = launch.prefix_args;
        if let Some(ref explicit) = req.argv {
            args.extend(explicit.iter().cloned());
        }
        Ok(SpawnPlan {
            command: launch.command,
            args,
            env: ctx.scrubbed_env(),
            transport: req.transport,
            stdin_file: None,
            prepare_dirs: Vec::new(),
        })
    }

    fn stream_decoder(&self, _opts: DecodeOptions) -> Box<dyn StreamDecoder> {
        Box::new(NoopDecoder)
    }

    fn encode_stream_prompt(&self, text: &str, _images: &[InlineImage]) -> String {
        format!("{}\n", json!({ "text": text }))
    }
}
