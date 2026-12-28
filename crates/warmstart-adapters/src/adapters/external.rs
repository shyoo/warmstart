//! Declarative external adapters loaded from `<dataDir>/adapters/*.json`.
//!
//! Mirrors `src/daemon/adapters/external.ts`. Code is never loaded from the data directory;
//! external adapters are validated JSON declarations with conservative defaults on every axis.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::capabilities::*;
use crate::registry::Adapter;
use crate::spawn::{InlineImage, PlanContext, SpawnPlan, SpawnRequest};
use crate::spec::{AdapterInfo, AdapterLogin, AdapterPolicy, HeadlessAuthority, WrapUpProtocol};
use crate::stream::{DecodeOptions, StreamDecoder, StreamEvent};
use crate::AdapterError;

const ID_MAX_LEN: usize = 41; // ^[a-z][a-z0-9-]{1,40}$

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeclaredCapabilities {
    transports: Option<Vec<Transport>>,
    permission_modes: Option<Vec<String>>,
    read_only_permission_mode: Option<Option<String>>,
    classifier_backed_auto: Option<bool>,
    approval_channel: Option<ApprovalChannel>,
    manual_compact: Option<bool>,
    resume_session: Option<bool>,
    fork_session: Option<bool>,
    native_worktree: Option<bool>,
    image_input: Option<ImageInput>,
    max_accounts: Option<Option<u32>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeclaredPolicy {
    default_permission_mode: Option<String>,
    interrupt_sequence: Option<String>,
    wrap_up_protocol: Option<WrapUpProtocol>,
    needs_explicit_budget: Option<bool>,
}

/// Raw JSON schema for `<dataDir>/adapters/<id>.json`.
#[derive(Debug, Clone)]
pub struct ExternalAdapterFile {
    pub schema_version: u64,
    pub id: String,
    pub label: String,
    pub command: String,
    pub isolation_env_var: Option<String>,
    pub print_args: Option<Vec<String>>,
    pub login_args: Option<Vec<String>>,
    pub version_args: Option<Vec<String>>,
    pub cost_model_id: String,
    capabilities: DeclaredCapabilities,
    policy: DeclaredPolicy,
}

fn is_valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() < 2 || bytes.len() > ID_MAX_LEN {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn has_forbidden_command_chars(cmd: &str) -> bool {
    cmd.chars()
        .any(|c| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '"' | '\'' | '`' | '$'))
}

fn parse_optional_string_vec(obj: &Map<String, Value>, key: &str, source: &str) -> Result<Option<Vec<String>>, String> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array() else {
        return Err(format!("{source}: {key} must be a list of strings"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(format!("{source}: {key} must be a list of strings"));
        };
        out.push(s.to_string());
    }
    Ok(Some(out))
}

/// Validate a parsed JSON value as a declarative external adapter file.
pub fn parse_external_adapter(raw: &Value, source: &str) -> Result<ExternalAdapterFile, String> {
    let Some(obj) = raw.as_object() else {
        return Err(format!("{source}: not a JSON object"));
    };
    let schema_version = obj.get("schema_version").and_then(Value::as_u64);
    if schema_version != Some(1) {
        let shown = obj
            .get("schema_version")
            .map(std::string::ToString::to_string)
            .unwrap_or_else(|| "undefined".to_string());
        return Err(format!("{source}: unsupported schema_version {shown}"));
    }
    let Some(id) = obj.get("id").and_then(Value::as_str) else {
        return Err(format!("{source}: id must be lower-case letters, digits and dashes"));
    };
    if !is_valid_id(id) {
        return Err(format!("{source}: id must be lower-case letters, digits and dashes"));
    }
    let Some(label) = obj.get("label").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        return Err(format!("{source}: needs a label"));
    };
    let Some(command) = obj.get("command").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        return Err(format!("{source}: needs a command"));
    };
    if has_forbidden_command_chars(command) {
        return Err(format!(
            "{source}: command must be a bare executable name, with no arguments or shell characters"
        ));
    }
    let Some(cost_model_id) = obj
        .get("cost_model_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(format!(
            "{source}: needs a cost_model_id - a CLI that cannot be priced is one that cannot be gated"
        ));
    };

    let isolation_env_var = obj
        .get("isolation_env_var")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned);
    let print_args = parse_optional_string_vec(obj, "print_args", source)?;
    let login_args = parse_optional_string_vec(obj, "login_args", source)?;
    let version_args = parse_optional_string_vec(obj, "version_args", source)?;

    let capabilities: DeclaredCapabilities = match obj.get("capabilities") {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone())
            .map_err(|e| format!("{source}: invalid capabilities: {e}"))?,
        _ => DeclaredCapabilities::default(),
    };
    let policy: DeclaredPolicy = match obj.get("policy") {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone())
            .map_err(|e| format!("{source}: invalid policy: {e}"))?,
        _ => DeclaredPolicy::default(),
    };

    Ok(ExternalAdapterFile {
        schema_version: 1,
        id: id.to_string(),
        label: label.to_string(),
        command: command.to_string(),
        isolation_env_var,
        print_args,
        login_args,
        version_args,
        cost_model_id: cost_model_id.to_string(),
        capabilities,
        policy,
    })
}

pub struct DeclarativeAdapter {
    info: AdapterInfo,
    print_args: Vec<String>,
    login_args: Vec<String>,
}

impl DeclarativeAdapter {
    pub fn from_file(file: ExternalAdapterFile) -> Self {
        let note = "declarative adapter loaded from adapters/*.json";
        let declared = file.capabilities;
        let max_accounts = declared
            .max_accounts
            .unwrap_or_else(|| if file.isolation_env_var.is_some() { None } else { Some(1) });

        let capabilities = AdapterCapabilities {
            transports: Verified::unverified(declared.transports.unwrap_or_else(|| vec![Transport::Pty]), note),
            permission_modes: Verified::unverified(declared.permission_modes.unwrap_or_default(), note),
            read_only_permission_mode: Verified::unverified(declared.read_only_permission_mode.flatten(), note),
            classifier_backed_auto: Verified::unverified(declared.classifier_backed_auto.unwrap_or(false), note),
            approval_channel: Verified::unverified(declared.approval_channel.unwrap_or(ApprovalChannel::None), note),
            manual_compact: Verified::unverified(declared.manual_compact.unwrap_or(false), note),
            compact_transport: Verified::unverified(CompactTransport::Stream, note),
            resume_session: Verified::unverified(declared.resume_session.unwrap_or(false), note),
            fork_session: Verified::unverified(declared.fork_session.unwrap_or(false), note),
            native_worktree: Verified::unverified(declared.native_worktree.unwrap_or(false), note),
            image_input: Verified::unverified(declared.image_input.unwrap_or(ImageInput::None), note),
            // Non-negotiable conservative flags matching src/daemon/adapters/external.ts.
            autocompact_ceiling: Verified::unverified(false, note),
            mcp: Verified::unverified(false, note),
            agent_cli: Verified::unverified(false, note),
            selectable_effort: Verified::unverified(false, note),
            custom_orchestrator: Verified::unverified(false, note),
            quota_probe: Verified::unverified(QuotaProbe::None, note),
            spend_probe: Verified::unverified(SpendProbe::None, note),
            stream_prompts: Verified::unverified(StreamPrompts::Conversation, note),
            prompt_during_turn: Verified::unverified(PromptDuringTurn::Unmeasured, note),
            output_framing: Verified::unverified(OutputFraming::Message, note),
            streams_partial_output: Verified::unverified(false, note),
            mints_session_id: Verified::unverified(false, note),
            metering: Verified::unverified(Metering::None, note),
            max_accounts: Verified::unverified(max_accounts, note),
        };

        let policy = AdapterPolicy {
            default_permission_mode: file.policy.default_permission_mode.unwrap_or_default(),
            headless_permission_mode: None,
            bypass_permission_mode: None,
            // Never declarable from JSON.
            headless_authority: HeadlessAuthority::FullUser,
            interrupt_sequence: file.policy.interrupt_sequence.unwrap_or_else(|| "\x1b".into()),
            cost_model_id: file.cost_model_id,
            wrap_up_protocol: file.policy.wrap_up_protocol.unwrap_or(WrapUpProtocol::Handoff),
            needs_explicit_budget: file.policy.needs_explicit_budget.unwrap_or(true),
            default_model: None,
            default_effort: None,
        };

        let login_args = file.login_args.unwrap_or_default();
        let print_args = file.print_args.unwrap_or_default();

        Self {
            info: AdapterInfo {
                id: file.id,
                label: file.label,
                command: file.command,
                isolation_env_var: file.isolation_env_var,
                capabilities,
                policy,
                verification: Verification::unverified(note),
                login: AdapterLogin::Cli {
                    argv: login_args.clone(),
                },
                usage_refresh: None,
                trust_prompt_markers: Vec::new(),
                headless_markers: Vec::new(),
            },
            print_args,
            login_args,
        }
    }
}

struct NoopDecoder;

impl StreamDecoder for NoopDecoder {
    fn decode(&mut self, _record: &Map<String, Value>) -> Vec<StreamEvent> {
        Vec::new()
    }
}

fn expand_arg(arg: &str, req: &SpawnRequest) -> String {
    let model = req.model.as_deref().unwrap_or("");
    let cwd = req.cwd.to_string_lossy();
    arg.replace("{{cwd}}", &cwd).replace("{{model}}", model)
}

impl Adapter for DeclarativeAdapter {
    fn info(&self) -> &AdapterInfo {
        &self.info
    }

    fn build_plan(&self, req: &SpawnRequest, ctx: &PlanContext) -> Result<SpawnPlan, AdapterError> {
        let launch = ctx.launchable(&self.info.command)?;
        let mut args = launch.prefix_args;
        if let Some(ref explicit) = req.argv {
            args.extend(explicit.iter().cloned());
        } else if req.transport == Transport::Pty {
            args.extend(self.login_args.iter().cloned());
        } else {
            args.extend(self.print_args.iter().map(|a| expand_arg(a, req)));
        }

        let mut env = ctx.scrubbed_env();
        if let Some(ref iso_var) = self.info.isolation_env_var {
            env.insert(iso_var.clone(), req.isolation_root.to_string_lossy().into_owned());
        }

        Ok(SpawnPlan {
            command: launch.command,
            args,
            env,
            transport: req.transport,
            stdin_file: None,
            prepare_dirs: Vec::new(),
        })
    }

    fn stream_decoder(&self, _opts: DecodeOptions) -> Box<dyn StreamDecoder> {
        Box::new(NoopDecoder)
    }

    fn encode_stream_prompt(&self, text: &str, _images: &[InlineImage]) -> String {
        format!("{text}\n")
    }
}

/// Load validated declarative external adapters from `<dir>/*.json`.
///
/// Missing directories yield empty results. Malformed files append a descriptive problem string
/// and never prevent valid adapters (or the daemon) from loading.
pub fn load_external_adapters_from_dir(dir: &Path) -> (Vec<Arc<dyn Adapter>>, Vec<String>) {
    let mut adapters: Vec<Arc<dyn Adapter>> = Vec::new();
    let mut problems: Vec<String> = Vec::new();

    if !dir.is_dir() {
        return (adapters, problems);
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            problems.push(format!("{}: {err}", dir.display()));
            return (adapters, problems);
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();

    for path in files {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(err) => {
                problems.push(format!("{name}: {err}"));
                continue;
            }
        };
        let raw: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(err) => {
                problems.push(format!("{name}: invalid JSON: {err}"));
                continue;
            }
        };
        match parse_external_adapter(&raw, &name) {
            Ok(parsed) => adapters.push(Arc::new(DeclarativeAdapter::from_file(parsed))),
            Err(err) => problems.push(err),
        }
    }

    (adapters, problems)
}
