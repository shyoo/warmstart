//! The `Adapter` trait and the registry that holds them.
//!
//! Mirrors `AgentAdapter` (`src/daemon/adapters/types.ts`) and the registry in
//! `src/daemon/adapters/index.ts` (v0.3.18).
//!
//! ⛔ The scheduler asks `info().capabilities` and `info().policy`. It never asks which adapter it
//! holds; every difference between CLIs is expressed inside a concrete adapter or as a capability.

use std::path::Path;
use std::sync::Arc;

use crate::capabilities::Transport;
use crate::spawn::{InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::AdapterInfo;
use crate::stream::{DecodeOptions, StreamDecoder, StreamParser};
use crate::AdapterError;

/// Single-request context token reading recovered from an adapter's own on-disk session log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionContextReading {
    /// Prompt/context tokens for the latest single model request (never turn-cumulative).
    pub context_tokens: u64,
    /// Vendor-reported model context window beside the usage record, when present.
    pub model_context_window: Option<u64>,
}

/// One agent CLI.
pub trait Adapter: Send + Sync {
    fn info(&self) -> &AdapterInfo;

    /// Build the argv and environment for a session. Pure apart from binary resolution through `ctx`.
    fn build_plan(&self, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError>;

    /// A fresh decoder for one stream's records.
    fn stream_decoder(&self, opts: DecodeOptions) -> Box<dyn StreamDecoder>;

    /// One user prompt in the wire shape this CLI's stream transport reads.
    ///
    /// ⛔ `images` is offered only where `imageInput == inline`; an adapter declaring anything else
    /// ignores them (Antigravity fails the whole turn on an image block).
    fn encode_stream_prompt(&self, text: &str, images: &[InlineImage]) -> String;

    /// A vendor control frame that interrupts the active stream turn, where one exists.
    fn encode_stream_interrupt(&self, _request_id: &str) -> Option<String> {
        None
    }

    /// Does this terminal reason acknowledge an interrupt just sent?
    fn is_stream_interrupt_result(&self, _terminal_reason: Option<&str>) -> bool {
        false
    }

    /// Parse quota windows from a screen-answered interactive usage panel (`usageRefresh.answer = screen`).
    fn parse_usage_screen(&self, _screen: &str, _now_ms: i64) -> Option<Vec<warmstart_protocol::QuotaWindow>> {
        None
    }

    /// Return the CLI's own reason when its usage screen explicitly reports no reading is available.
    fn usage_unavailable(&self, _screen: &str) -> Option<String> {
        None
    }

    /// Refuse a screen probe before spawning when local evidence says it would need sign-in.
    fn usage_probe_refusal(&self, _isolation_root: &Path) -> Option<&'static str> {
        None
    }

    /// Read the latest single-request context token count from an adapter-managed session log when
    /// stream `final` usage only carries cumulative turn totals.
    fn read_session_context_tokens(
        &self,
        _isolation_root: &Path,
        _vendor_session_id: &str,
    ) -> Option<SessionContextReading> {
        None
    }

    /// Pre-answer a folder-trust prompt for the daemon's own scratch directory only.
    fn trust_directory(&self, _isolation_root: &Path, _dir: &Path) {}

    /// Known fallback executable paths when the adapter's CLI is installed outside `PATH`.
    fn fallback_command_paths(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    /// Human-readable install command/hint shown when the CLI binary is not found on this machine.
    fn install_hint(&self) -> Option<&'static str> {
        None
    }

    /// Declarative first-run setup terminal flow when the CLI has interactive onboarding screens.
    fn first_run(&self) -> Option<crate::spec::AdapterFirstRun> {
        None
    }

    /// Resolve the adapter's executable: `PATH` first, then `fallback_command_paths()`.
    /// Returns `(path, on_path)` so callers can distinguish PATH hits from fallback install dirs.
    fn resolve_command(&self) -> Option<(std::path::PathBuf, bool)> {
        if let Some(p) = warmstart_os::which(&self.info().command) {
            return Some((p, true));
        }
        self.fallback_command_paths()
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| (p, false))
    }
}

/// Validate and build a plan, enforcing the invariants every adapter shares.
///
/// ⛔ Refuses a transport the adapter does not declare, and refuses any PTY plan carrying a headless
/// marker — `--print` will not start under a PTY (measured on Claude Code 2.1.223), so such a plan is
/// a guaranteed dead session.
pub fn plan(adapter: &dyn Adapter, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
    let info = adapter.info();
    if req.argv.is_none() && !info.capabilities.supports(req.transport) {
        return Err(AdapterError::UnsupportedTransport {
            adapter: info.id.clone(),
            transport: req.transport,
        });
    }
    let built = adapter.build_plan(req, ctx)?;
    if req.argv.is_none() && built.transport == Transport::Pty {
        if let Some(token) = built.args.iter().find(|a| info.is_headless_token(a)) {
            return Err(AdapterError::HeadlessFlagUnderPty {
                adapter: info.id.clone(),
                flag: token.clone(),
            });
        }
    }
    Ok(built)
}

/// A line parser wired to `adapter`'s decoder.
pub fn stream_parser(adapter: &dyn Adapter, opts: DecodeOptions) -> StreamParser {
    StreamParser::new(adapter.stream_decoder(opts))
}

/// Every adapter this build knows about.
pub struct AdapterRegistry {
    adapters: Vec<Arc<dyn Adapter>>,
    builtin_count: usize,
}

impl AdapterRegistry {
    /// The five built-in adapters: `claude-code`, `antigravity-cli`, `openai-compatible`,
    /// `local-llm`, and `muse-code`.
    pub fn builtin() -> Self {
        let adapters: Vec<Arc<dyn Adapter>> = vec![
            Arc::new(crate::adapters::claude::ClaudeCode::new()),
            Arc::new(crate::adapters::antigravity::AntigravityCli::new()),
            Arc::new(crate::adapters::codex::OpenAiCompatible::new()),
            Arc::new(crate::adapters::local_llm::LocalLlm::new()),
            Arc::new(crate::adapters::muse::MuseCode::new()),
        ];
        let builtin_count = adapters.len();
        Self { adapters, builtin_count }
    }

    /// Load declarative external adapters from `<dataDir>/adapters/*.json`.
    ///
    /// Returns human-readable problem strings for any skipped file; built-ins can never be shadowed.
    pub fn load_external_dir(&mut self, dir: &Path) -> Vec<String> {
        let (loaded, mut problems) = crate::adapters::external::load_external_adapters_from_dir(dir);
        for adapter in loaded {
            let id = adapter.info().id.clone();
            if let Err(AdapterError::Duplicate(_)) = self.register(adapter) {
                problems.push(format!(
                    "declared adapter '{id}' ignored: a built-in or earlier adapter of the same id already exists"
                ));
            }
        }
        problems
    }

    /// Add an extra adapter.
    ///
    /// ⛔ A built-in always wins: shadowing one would replace a measured capability table with an
    /// unverified declaration.
    pub fn register(&mut self, adapter: Arc<dyn Adapter>) -> Result<(), AdapterError> {
        let id = adapter.info().id.clone();
        if self.adapters.iter().any(|a| a.info().id == id) {
            return Err(AdapterError::Duplicate(id));
        }
        self.adapters.push(adapter);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<&dyn Adapter, AdapterError> {
        self.adapters
            .iter()
            .find(|a| a.info().id == id)
            .map(|a| a.as_ref())
            .ok_or_else(|| AdapterError::Unknown(id.to_string()))
    }

    pub fn contains(&self, id: &str) -> bool {
        self.adapters.iter().any(|a| a.info().id == id)
    }

    pub fn ids(&self) -> Vec<&str> {
        self.adapters.iter().map(|a| a.info().id.as_str()).collect()
    }

    pub fn builtin_ids(&self) -> Vec<&str> {
        self.adapters[..self.builtin_count].iter().map(|a| a.info().id.as_str()).collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &dyn Adapter> {
        self.adapters.iter().map(|a| a.as_ref())
    }

    /// Build a plan for adapter `id` with the shared invariants enforced.
    pub fn plan(&self, id: &str, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        plan(self.get(id)?, req, ctx)
    }
}
