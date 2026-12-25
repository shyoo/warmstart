//! What an account's parallelism limit says, in the one wording every side of it uses.
//!
//! Ported from `src/shared/capacity.ts`.

/// What running more at once costs.
pub const PARALLEL_TRADEOFF: &str =
    "running more at once spends quota faster, makes the quota reading less reliable, and reuses warm sessions less often";

/// `1 of 1 parallel instances` — the count, with the noun agreeing with the limit.
pub fn parallel_use(in_use: usize, max_concurrent: usize) -> String {
    let noun = if max_concurrent == 1 {
        "instance"
    } else {
        "instances"
    };
    format!("{in_use} of {max_concurrent} parallel {noun}")
}

/// The hold an operator reads when an account has no slot left for a task.
pub fn capacity_hold_reason(label: &str, in_use: usize, max_concurrent: usize) -> String {
    format!(
        "{label} at capacity — {} in use. Raise Max parallel instances for {label} in Workers and this starts on the next tick; {PARALLEL_TRADEOFF}.",
        parallel_use(in_use, max_concurrent)
    )
}

/// The same limit refusing a spawn that was asked for directly, where there is no tick to wait for.
pub fn capacity_spawn_error(label: &str, in_use: usize, max_concurrent: usize) -> String {
    format!(
        "worker '{label}' is at its concurrency limit ({} in use). Raise Max parallel instances for {label} in Workers to run another alongside; {PARALLEL_TRADEOFF}.",
        parallel_use(in_use, max_concurrent)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_capacity_opening_and_copy() {
        let reason = capacity_hold_reason("ClaudeFirst", 1, 1);
        assert!(reason.starts_with("ClaudeFirst at capacity"));
        assert!(reason.contains("1 of 1 parallel instance in use"));
        assert!(reason.contains("Raise Max parallel instances for ClaudeFirst in Workers"));
        assert!(reason.contains("starts on the next tick"));
        assert!(reason.contains(PARALLEL_TRADEOFF));

        assert_eq!(parallel_use(1, 1), "1 of 1 parallel instance");
        assert_eq!(parallel_use(2, 3), "2 of 3 parallel instances");

        let spawn = capacity_spawn_error("CodexOne", 1, 1);
        assert!(spawn.contains("worker 'CodexOne' is at its concurrency limit (1 of 1 parallel instance in use)"));
        assert!(spawn.contains(PARALLEL_TRADEOFF));
    }
}
