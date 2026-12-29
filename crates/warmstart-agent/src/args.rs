//! Pure CLI argument parsing, validation, and help generation matching `src/agentcli/args.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Number, Value};

use crate::tools::{FieldSpec, FieldType, FlagKind, ToolSpec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagSpec {
    pub key: &'static str,
    pub flag: String,
    pub kind: FlagKind,
    pub required: bool,
    pub description: &'static str,
    pub choices: Option<&'static [&'static str]>,
    pub field_type: FieldType,
}

/// `pr_title` → `--pr-title`.
pub fn flag_name(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    out.push_str("--");
    for ch in key.chars() {
        if ch == '_' {
            out.push('-');
        } else if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn flags_of(fields: &'static [FieldSpec]) -> Vec<FlagSpec> {
    let mut specs = Vec::new();
    let mut seen = HashSet::new();
    for field in fields {
        let kind = field.kind();
        let base_key = if kind == FlagKind::List {
            field.key.strip_suffix('s').unwrap_or(field.key)
        } else {
            field.key
        };
        let flag = flag_name(base_key);
        if !seen.insert(flag.clone()) {
            continue;
        }
        specs.push(FlagSpec {
            key: field.key,
            flag,
            kind,
            required: field.required,
            description: field.description,
            choices: field.choices(),
            field_type: field.field_type,
        });
    }
    specs
}

/// `task-complete`, `task_complete` and `TASK_COMPLETE` all name one tool.
pub fn tool_named<'a>(tools: &'a [ToolSpec], name: &str) -> Option<&'a ToolSpec> {
    let wanted = name.trim().to_ascii_lowercase().replace('-', "_");
    tools.iter().find(|tool| tool.name == wanted)
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParseResult {
    Ok {
        args: Map<String, Value>,
        args_file: Option<String>,
    },
    Err(String),
}

fn is_bool_true(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "1")
}

fn is_bool_false(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "false" | "no" | "0")
}

fn parse_number_value(value: &str) -> Option<Value> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return Some(Value::Number(Number::from(i)));
    }
    let f = trimmed.parse::<f64>().ok()?;
    if !f.is_finite() {
        return None;
    }
    Number::from_f64(f).map(Value::Number)
}

fn coerce(spec: &FlagSpec, value: &str) -> Result<Value, String> {
    match spec.kind {
        FlagKind::Number => parse_number_value(value)
            .ok_or_else(|| format!("{} takes a number, not '{value}'", spec.flag)),
        FlagKind::Boolean => {
            if is_bool_true(value) {
                Ok(Value::Bool(true))
            } else if is_bool_false(value) {
                Ok(Value::Bool(false))
            } else {
                Err(format!("{} takes true or false, not '{value}'", spec.flag))
            }
        }
        FlagKind::Json => serde_json::from_str::<Value>(value).map_err(|_| {
            let preview: String = value.chars().take(60).collect();
            format!("{} takes JSON, and '{preview}' is not JSON", spec.flag)
        }),
        FlagKind::String | FlagKind::List => Ok(Value::String(value.to_string())),
    }
}

fn append_list_item(args: &mut Map<String, Value>, key: &str, item: Value) {
    match args.get_mut(key) {
        Some(Value::Array(arr)) => arr.push(item),
        _ => {
            args.insert(key.to_string(), Value::Array(vec![item]));
        }
    }
}

fn append_list_items(args: &mut Map<String, Value>, key: &str, items: Vec<Value>) {
    match args.get_mut(key) {
        Some(Value::Array(arr)) => arr.extend(items),
        _ => {
            args.insert(key.to_string(), Value::Array(items));
        }
    }
}

/// Read `--flag value`, `--flag=value`, a bare boolean `--flag`, repeated list flags,
/// `--json '{…}'`, and `--args-file <path>`. One leading positional fills the tool's first
/// required text argument.
pub fn parse_args(tool: &ToolSpec, argv: &[String]) -> ParseResult {
    let specs = flags_of(tool.fields);
    let mut by_flag: HashMap<String, &FlagSpec> = HashMap::new();
    for spec in &specs {
        by_flag.insert(spec.flag.clone(), spec);
        by_flag.insert(format!("--{}", spec.key), spec);
        by_flag.insert(flag_name(spec.key), spec);
    }

    let mut args = Map::new();
    let mut args_file: Option<String> = None;
    let mut positionals: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < argv.len() {
        let token = argv[i].as_str();
        if !token.starts_with("--") {
            positionals.push(token);
            i += 1;
            continue;
        }
        let (name, inline) = match token.find('=') {
            Some(eq) => (&token[..eq], Some(&token[eq + 1..])),
            None => (token, None),
        };
        let mut take_value = || -> Option<&str> {
            if let Some(val) = inline {
                Some(val)
            } else if i + 1 < argv.len() {
                i += 1;
                Some(argv[i].as_str())
            } else {
                None
            }
        };

        if name == "--json" {
            let Some(value) = take_value() else {
                return ParseResult::Err("--json needs a JSON object".to_string());
            };
            let Ok(parsed) = serde_json::from_str::<Value>(value) else {
                return ParseResult::Err(
                    "--json takes a JSON object, and that is not JSON".to_string(),
                );
            };
            let Value::Object(obj) = parsed else {
                return ParseResult::Err(
                    "--json takes a JSON object, like {\"summary\": \"…\"}".to_string(),
                );
            };
            for (k, v) in obj {
                args.insert(k, v);
            }
            i += 1;
            continue;
        }

        if name == "--args-file" {
            let Some(value) = take_value().filter(|s| !s.is_empty()) else {
                return ParseResult::Err(
                    "--args-file needs a path, or - for standard input".to_string(),
                );
            };
            args_file = Some(value.to_string());
            i += 1;
            continue;
        }

        let name_lower = name.to_ascii_lowercase();
        let normalized_name = flag_name(&name[2..]);
        let Some(spec) = by_flag
            .get(&name_lower)
            .or_else(|| by_flag.get(&normalized_name))
            .copied()
        else {
            return ParseResult::Err(format!(
                "{} has no {name}. Run `warmstart-agent help {}`.",
                tool.name, tool.name
            ));
        };

        if spec.kind == FlagKind::Boolean && inline.is_none() {
            if i + 1 < argv.len() {
                let next = argv[i + 1].as_str();
                if is_bool_true(next) {
                    args.insert(spec.key.to_string(), Value::Bool(true));
                    i += 2;
                    continue;
                } else if is_bool_false(next) {
                    args.insert(spec.key.to_string(), Value::Bool(false));
                    i += 2;
                    continue;
                }
            }
            args.insert(spec.key.to_string(), Value::Bool(true));
            i += 1;
            continue;
        }

        let Some(value) = take_value() else {
            return ParseResult::Err(format!("{} needs a value", spec.flag));
        };

        if spec.kind == FlagKind::List {
            if value.trim_start().starts_with('[') {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(value) {
                    append_list_items(&mut args, spec.key, arr);
                    i += 1;
                    continue;
                }
            }
            let item = if spec.field_type == FieldType::IntList {
                match value.trim().parse::<i64>() {
                    Ok(n) => Value::Number(Number::from(n)),
                    Err(_) => Value::String(value.to_string()),
                }
            } else {
                Value::String(value.to_string())
            };
            append_list_item(&mut args, spec.key, item);
            i += 1;
            continue;
        }

        match coerce(spec, value) {
            Ok(coerced) => {
                args.insert(spec.key.to_string(), coerced);
            }
            Err(err) => return ParseResult::Err(err),
        }
        i += 1;
    }

    if !positionals.is_empty() {
        let first = specs
            .iter()
            .find(|s| s.required && s.kind == FlagKind::String && !args.contains_key(s.key));
        if first.is_none() || positionals.len() > 1 {
            let formatted = positionals
                .iter()
                .map(|p| format!("'{p}'"))
                .collect::<Vec<_>>()
                .join(" ");
            let plural = if positionals.len() > 1 { "s" } else { "" };
            return ParseResult::Err(format!(
                "unexpected argument{plural} {formatted}. Quote text that has spaces, and name every other value with its flag."
            ));
        }
        if let Some(spec) = first {
            args.insert(spec.key.to_string(), Value::String(positionals[0].to_string()));
        }
    }

    ParseResult::Ok { args, args_file }
}

fn is_int_value(v: &Value) -> bool {
    if v.is_i64() || v.is_u64() {
        return true;
    }
    match v.as_f64() {
        Some(f) => f.is_finite() && f.fract() == 0.0,
        None => false,
    }
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn push_issue(issues: &mut Vec<String>, path: &[&str], msg: impl Into<String>) {
    let where_str = if path.is_empty() {
        "arguments".to_string()
    } else {
        let flag = flag_name(path[0]);
        if path.len() > 1 {
            format!("{flag} ({})", path[1..].join("."))
        } else {
            flag
        }
    };
    issues.push(format!("{where_str}: {}", msg.into()));
}

fn validate_field(field: &FieldSpec, value: &Value, issues: &mut Vec<String>) {
    if value.is_null() {
        if !field.nullable {
            push_issue(issues, &[field.key], "Expected non-null value, received null");
        }
        return;
    }

    match field.field_type {
        FieldType::String => {
            if !value.is_string() {
                push_issue(
                    issues,
                    &[field.key],
                    format!("Expected string, received {}", json_type_name(value)),
                );
            }
        }
        FieldType::Number => {
            if !value.is_number() {
                push_issue(
                    issues,
                    &[field.key],
                    format!("Expected number, received {}", json_type_name(value)),
                );
            }
        }
        FieldType::Int => {
            if !value.is_number() {
                push_issue(
                    issues,
                    &[field.key],
                    format!("Expected number, received {}", json_type_name(value)),
                );
            } else if !is_int_value(value) {
                push_issue(issues, &[field.key], "Expected integer, received float");
            }
        }
        FieldType::Boolean => {
            if !value.is_boolean() {
                push_issue(
                    issues,
                    &[field.key],
                    format!("Expected boolean, received {}", json_type_name(value)),
                );
            }
        }
        FieldType::Enum(choices) => match value.as_str() {
            Some(s) if choices.contains(&s) => {}
            Some(s) => {
                let expected = choices
                    .iter()
                    .map(|c| format!("'{c}'"))
                    .collect::<Vec<_>>()
                    .join(" | ");
                push_issue(
                    issues,
                    &[field.key],
                    format!("Invalid enum value. Expected {expected}, received '{s}'"),
                );
            }
            None => push_issue(
                issues,
                &[field.key],
                format!("Expected string, received {}", json_type_name(value)),
            ),
        },
        FieldType::StringList => match value.as_array() {
            Some(arr) => {
                for (idx, item) in arr.iter().enumerate() {
                    if !item.is_string() {
                        let idx_s = idx.to_string();
                        push_issue(
                            issues,
                            &[field.key, &idx_s],
                            format!("Expected string, received {}", json_type_name(item)),
                        );
                    }
                }
            }
            None => push_issue(
                issues,
                &[field.key],
                format!("Expected array, received {}", json_type_name(value)),
            ),
        },
        FieldType::IntList => match value.as_array() {
            Some(arr) => {
                for (idx, item) in arr.iter().enumerate() {
                    let idx_s = idx.to_string();
                    if !item.is_number() {
                        push_issue(
                            issues,
                            &[field.key, &idx_s],
                            format!("Expected number, received {}", json_type_name(item)),
                        );
                    } else if !is_int_value(item) {
                        push_issue(
                            issues,
                            &[field.key, &idx_s],
                            "Expected integer, received float",
                        );
                    }
                }
            }
            None => push_issue(
                issues,
                &[field.key],
                format!("Expected array, received {}", json_type_name(value)),
            ),
        },
        FieldType::StringOrNumber => {
            if !(value.is_string() || value.is_number()) {
                push_issue(
                    issues,
                    &[field.key],
                    format!("Expected string or number, received {}", json_type_name(value)),
                );
            }
        }
        FieldType::StringOrJson => {
            if !(value.is_string() || value.is_object()) {
                push_issue(
                    issues,
                    &[field.key],
                    format!(
                        "Expected schedule string or object, received {}",
                        json_type_name(value)
                    ),
                );
            }
        }
        FieldType::AskOptions => match value {
            Value::String(_) => {}
            Value::Array(arr) => {
                for (idx, item) in arr.iter().enumerate() {
                    let idx_s = idx.to_string();
                    match item {
                        Value::String(_) => {}
                        Value::Object(obj) => {
                            match obj.get("label") {
                                Some(Value::String(_)) => {}
                                _ => push_issue(
                                    issues,
                                    &[field.key, &idx_s, "label"],
                                    "Required string",
                                ),
                            }
                            if let Some(d) = obj.get("detail") {
                                if !d.is_string() {
                                    push_issue(
                                        issues,
                                        &[field.key, &idx_s, "detail"],
                                        format!("Expected string, received {}", json_type_name(d)),
                                    );
                                }
                            }
                        }
                        _ => push_issue(
                            issues,
                            &[field.key, &idx_s],
                            "Expected string or {label, detail?}",
                        ),
                    }
                }
            }
            _ => push_issue(
                issues,
                &[field.key],
                format!("Expected array or string, received {}", json_type_name(value)),
            ),
        },
        FieldType::SplitPieces => match value.as_array() {
            Some(arr) => {
                for (idx, item) in arr.iter().enumerate() {
                    let idx_s = idx.to_string();
                    let Some(obj) = item.as_object() else {
                        push_issue(
                            issues,
                            &[field.key, &idx_s],
                            format!("Expected object, received {}", json_type_name(item)),
                        );
                        continue;
                    };
                    match obj.get("instruction") {
                        Some(Value::String(_)) => {}
                        _ => push_issue(
                            issues,
                            &[field.key, &idx_s, "instruction"],
                            "Required string",
                        ),
                    }
                    for opt_str in ["summary", "adapter", "worker", "model", "effort"] {
                        if let Some(v) = obj.get(opt_str) {
                            if !v.is_string() {
                                push_issue(
                                    issues,
                                    &[field.key, &idx_s, opt_str],
                                    format!("Expected string, received {}", json_type_name(v)),
                                );
                            }
                        }
                    }
                    if let Some(v) = obj.get("class") {
                        match v.as_str() {
                            Some("low" | "med" | "high") => {}
                            Some(s) => push_issue(
                                issues,
                                &[field.key, &idx_s, "class"],
                                format!("Invalid enum value. Expected 'low' | 'med' | 'high', received '{s}'"),
                            ),
                            None => push_issue(
                                issues,
                                &[field.key, &idx_s, "class"],
                                format!("Expected string, received {}", json_type_name(v)),
                            ),
                        }
                    }
                    if let Some(v) = obj.get("tags") {
                        match v.as_array() {
                            Some(tags) => {
                                for (ti, tv) in tags.iter().enumerate() {
                                    if !tv.is_string() {
                                        let ti_s = ti.to_string();
                                        push_issue(
                                            issues,
                                            &[field.key, &idx_s, "tags", &ti_s],
                                            format!("Expected string, received {}", json_type_name(tv)),
                                        );
                                    }
                                }
                            }
                            None => push_issue(
                                issues,
                                &[field.key, &idx_s, "tags"],
                                format!("Expected array, received {}", json_type_name(v)),
                            ),
                        }
                    }
                    if let Some(v) = obj.get("depends_on") {
                        match v.as_array() {
                            Some(deps) => {
                                for (di, dv) in deps.iter().enumerate() {
                                    if !is_int_value(dv) {
                                        let di_s = di.to_string();
                                        push_issue(
                                            issues,
                                            &[field.key, &idx_s, "depends_on", &di_s],
                                            "Expected integer",
                                        );
                                    }
                                }
                            }
                            None => push_issue(
                                issues,
                                &[field.key, &idx_s, "depends_on"],
                                format!("Expected array, received {}", json_type_name(v)),
                            ),
                        }
                    }
                }
            }
            None => push_issue(
                issues,
                &[field.key],
                format!("Expected array, received {}", json_type_name(value)),
            ),
        },
        FieldType::DebateBriefs => match value.as_array() {
            Some(arr) => {
                for (idx, item) in arr.iter().enumerate() {
                    let idx_s = idx.to_string();
                    let Some(obj) = item.as_object() else {
                        push_issue(
                            issues,
                            &[field.key, &idx_s],
                            format!("Expected object, received {}", json_type_name(item)),
                        );
                        continue;
                    };
                    match obj.get("seat") {
                        Some(v) if v.is_number() && is_int_value(v) => {}
                        _ => push_issue(
                            issues,
                            &[field.key, &idx_s, "seat"],
                            "Required integer",
                        ),
                    }
                    match obj.get("text") {
                        Some(Value::String(_)) => {}
                        _ => push_issue(
                            issues,
                            &[field.key, &idx_s, "text"],
                            "Required string",
                        ),
                    }
                }
            }
            None => push_issue(
                issues,
                &[field.key],
                format!("Expected array, received {}", json_type_name(value)),
            ),
        },
        FieldType::Unknown => {}
    }
}

/// Check parsed arguments against the tool's own schema, and say what is wrong in flag terms.
pub fn validate_args(tool: &ToolSpec, args: &Map<String, Value>) -> Option<String> {
    let mut issues = Vec::new();
    for field in tool.fields {
        match args.get(field.key) {
            Some(value) => validate_field(field, value, &mut issues),
            None if field.required => push_issue(&mut issues, &[field.key], "Required"),
            None => {}
        }
    }
    if issues.is_empty() {
        None
    } else {
        Some(issues.join("\n"))
    }
}

fn wrap(text: &str, indent: &str, width: usize) -> String {
    let mut lines = Vec::new();
    let mut line = String::new();
    let indent_len = indent.chars().count();
    let max_len = width.saturating_sub(indent_len);
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        let line_len = line.chars().count();
        if !line.is_empty() && line_len + 1 + word_len > max_len {
            lines.push(format!("{indent}{line}"));
            line.clear();
            line.push_str(word);
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        lines.push(format!("{indent}{line}"));
    }
    lines.join("\n")
}

const USAGE_NOTES: &[&str] = &[
    "Usage: warmstart-agent <tool> [--flag value]... [--json '{...}'] [--args-file <path>|-]",
    "",
    "Warmstart's worker tools, for an agent whose CLI has no MCP. Every call acts for the session",
    "Warmstart started you in, and only while your run is open.",
    "",
    "A call that needs a person (ask_human, checkpoint, request_directory, a task_split approval, a",
    "converged debate_round) files a card for the operator and ENDS this run: stop when it says so,",
    "and you are started again with the answer. task_complete and land_work may take minutes while",
    "the project's checks run; let them finish.",
];

pub fn usage(tools: &[ToolSpec]) -> String {
    let width = tools.iter().map(|t| t.name.len()).max().unwrap_or(0);
    let mut lines: Vec<String> = USAGE_NOTES.iter().map(|s| (*s).to_string()).collect();
    lines.push(String::new());
    lines.push("Tools:".to_string());
    for tool in tools {
        lines.push(format!("  {:width$}  {}", tool.name, tool.title));
    }
    lines.push(String::new());
    lines.push("Run `warmstart-agent help <tool>` for its flags.".to_string());
    lines.join("\n")
}

pub fn tool_help(tool: &ToolSpec) -> String {
    let specs = flags_of(tool.fields);
    let mut lines = vec![
        format!("warmstart-agent {} — {}", tool.name, tool.title),
        String::new(),
        wrap(tool.description, "", 96),
        String::new(),
    ];
    if specs.is_empty() {
        lines.push("Takes no arguments.".to_string());
    } else {
        lines.push("Flags:".to_string());
        for spec in &specs {
            let value = if spec.kind == FlagKind::Boolean {
                String::new()
            } else if spec.kind == FlagKind::List {
                " <text> (repeatable)".to_string()
            } else if spec.kind == FlagKind::Json {
                " <JSON>".to_string()
            } else if let Some(choices) = spec.choices {
                format!(" <{}>", choices.join("|"))
            } else if spec.kind == FlagKind::Number {
                " <number>".to_string()
            } else {
                " <text>".to_string()
            };
            let req = if spec.required { "  (required)" } else { "" };
            lines.push(format!("  {}{}{}", spec.flag, value, req));
            if !spec.description.is_empty() {
                lines.push(wrap(spec.description, "      ", 96));
            }
        }
        lines.push(String::new());
        lines.push(
            "For multi-line or large payloads (over 30 KB or from cmd.exe), pass --args-file <path> (or - for stdin) with a JSON object.".to_string()
        );
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::WORKER_TOOLS;
    use serde_json::json;

    fn tool(name: &str) -> &'static ToolSpec {
        tool_named(WORKER_TOOLS, name).unwrap()
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn exposes_worker_tools_without_approve() {
        let mut names: Vec<&str> = WORKER_TOOLS.iter().map(|t| t.name).collect();
        names.sort();
        let mut expected = vec![
            "ask_human",
            "await_human",
            "checkpoint",
            "debate_round",
            "delegation_status",
            "directory_add",
            "handoff",
            "land_work",
            "project_add",
            "project_list",
            "project_settings",
            "project_settings_update",
            "recurring_create",
            "recurring_list",
            "recurring_update",
            "request_directory",
            "subtask_brief",
            "subtask_brief_alarm",
            "task_complete",
            "task_create",
            "task_depend",
            "task_list",
            "task_modify",
            "task_read",
            "task_resume",
            "task_split",
            "turn_complete",
            "wait_workers",
        ];
        expected.sort();
        assert_eq!(names, expected);
        assert!(tool_named(WORKER_TOOLS, "approve").is_none());
        assert!(tool_named(WORKER_TOOLS, "delete_task").is_none());
    }

    #[test]
    fn tool_lookup_accepts_hyphen_and_uppercase() {
        assert_eq!(tool_named(WORKER_TOOLS, "task-complete").unwrap().name, "task_complete");
        assert_eq!(tool_named(WORKER_TOOLS, "TASK_COMPLETE").unwrap().name, "task_complete");
    }

    #[test]
    fn parses_positional_inline_snake_and_aliases() {
        let parsed = parse_args(tool("task_complete"), &s(&["Fixed the parser", "--pr-title", "Fix parser"]));
        assert_eq!(
            parsed,
            ParseResult::Ok {
                args: serde_json::from_value(json!({"summary": "Fixed the parser", "pr_title": "Fix parser"})).unwrap(),
                args_file: None,
            }
        );

        let parsed2 = parse_args(tool("task_complete"), &s(&["--summary=done", "--pr_body", "body"]));
        assert_eq!(
            parsed2,
            ParseResult::Ok {
                args: serde_json::from_value(json!({"summary": "done", "pr_body": "body"})).unwrap(),
                args_file: None,
            }
        );
    }

    #[test]
    fn parses_repeatable_list_and_json_array_flags() {
        let parsed = parse_args(
            tool("ask_human"),
            &s(&["Which parser?", "--option", "Hand-written", "--option", "Generated", "--multi-select"]),
        );
        assert_eq!(
            parsed,
            ParseResult::Ok {
                args: serde_json::from_value(json!({
                    "question": "Which parser?",
                    "options": ["Hand-written", "Generated"],
                    "multi_select": true
                }))
                .unwrap(),
                args_file: None,
            }
        );

        let parsed_int_list = parse_args(
            tool("land_work"),
            &s(&["--set-aside", "12", "--set-aside", "[13, 14]"]),
        );
        assert_eq!(
            parsed_int_list,
            ParseResult::Ok {
                args: serde_json::from_value(json!({"set_aside": [12, 13, 14]})).unwrap(),
                args_file: None,
            }
        );
        if let ParseResult::Ok { args, .. } = parsed_int_list {
            assert_eq!(validate_args(tool("land_work"), &args), None);
        }
    }

    #[test]
    fn parses_numbers_json_args_file_and_not_before() {
        let dep = parse_args(tool("task_depend"), &s(&["--task", "12", "--depends-on", "11"]));
        assert_eq!(
            dep,
            ParseResult::Ok {
                args: serde_json::from_value(json!({"task": 12, "depends_on": 11})).unwrap(),
                args_file: None,
            }
        );
        assert!(matches!(
            parse_args(tool("task_depend"), &s(&["--task", "twelve"])),
            ParseResult::Err(_)
        ));

        for value in ["2026-12-27T10:00:00-08:00", "+2h", "1798394400000"] {
            let p = parse_args(tool("task_create"), &s(&["Remind me", "--not-before", value]));
            match p {
                ParseResult::Ok { args, args_file } => {
                    assert_eq!(args_file, None);
                    assert_eq!(args.get("not_before").and_then(Value::as_str), Some(value));
                    assert_eq!(validate_args(tool("task_create"), &args), None);
                }
                ParseResult::Err(e) => panic!("unexpected err: {e}"),
            }
        }

        let pieces = json!([{"instruction": "Write the parser", "depends_on": []}]);
        let split = parse_args(tool("task_split"), &s(&["--pieces", &pieces.to_string()]));
        assert_eq!(
            split,
            ParseResult::Ok {
                args: serde_json::from_value(json!({"pieces": pieces})).unwrap(),
                args_file: None,
            }
        );
        assert!(matches!(
            parse_args(tool("task_split"), &s(&["--pieces", "write the parser"])),
            ParseResult::Err(_)
        ));

        let with_file = parse_args(tool("task_split"), &s(&["--args-file", "-"]));
        assert_eq!(
            with_file,
            ParseResult::Ok {
                args: Map::new(),
                args_file: Some("-".to_string()),
            }
        );
    }

    #[test]
    fn preserves_multiline_unicode_and_rejects_bad_flags() {
        let prompt = "Upgrade `gemini_asset_generator`:\n- **Gemini Image (`이미지`):** \"quotes\" | %TEMP%";
        let p = parse_args(
            tool("task_create"),
            &s(&["Upgrade Gemini", "--project", "gemini_asset_generator", "--prompt", prompt]),
        );
        match p {
            ParseResult::Ok { args, .. } => {
                assert_eq!(args.get("prompt").and_then(Value::as_str), Some(prompt));
            }
            ParseResult::Err(e) => panic!("unexpected err: {e}"),
        }

        match parse_args(tool("handoff"), &s(&["--force"])) {
            ParseResult::Err(e) => assert!(e.contains("warmstart-agent help handoff")),
            ParseResult::Ok { .. } => panic!("expected error"),
        }

        match parse_args(tool("handoff"), &s(&["one", "two"])) {
            ParseResult::Err(e) => assert!(e.contains("unexpected arguments")),
            ParseResult::Ok { .. } => panic!("expected error"),
        }
    }

    #[test]
    fn renders_usage_and_tool_help_matching_contract() {
        let u = usage(WORKER_TOOLS);
        for t in WORKER_TOOLS {
            assert!(u.contains(t.name));
        }
        assert!(u.contains("ENDS this run"));

        let specs = flags_of(tool("task_complete").fields);
        let flags: Vec<&str> = specs.iter().map(|f| f.flag.as_str()).collect();
        assert_eq!(flags, vec!["--summary", "--pr-title", "--pr-body"]);

        assert!(tool_help(tool("land_work")).contains("<commit-and-merge|commit-and-push|pull-request>"));
        assert_eq!(flag_name("dependsOn"), "--depends-on");
        let create_help = tool_help(tool("task_create"));
        assert!(create_help.contains("--args-file"));
        assert!(create_help.contains("--not-before <text>"));
        assert!(tool_help(tool("project_list")).contains("Takes no arguments."));
        assert!(matches!(
            parse_args(tool("task_resume"), &s(&["t1685", "--action", "resolve_retry", "--worker", "CodexFirst"])),
            ParseResult::Ok { .. }
        ));
        assert!(matches!(
            parse_args(tool("task_modify"), &s(&["t1686", "--priority", "P0", "--not-before", "clear", "--add-depends-on", "t1684"])),
            ParseResult::Ok { .. }
        ));
    }
}
