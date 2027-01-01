use std::collections::HashSet;

use serde_json::Value;

use crate::runtime::stable_agent_stringify;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepeatGuardAction {
    Allow,
    /// Gentle reminder injected into observation / `<system-reminder>`.
    GentleReminder(String),
    /// Detailed warning including truncated canonical args.
    DetailedWarning(String),
    /// Hard abort threshold reached: stop repeating and wrap up.
    HardAbort(String),
}

/// Zero-cost loop guard tracking consecutive identical `(tool_name, canonical_args)` calls.
/// Exempts polling/observation tools such as `shell_session(action="read")` or `job_output`.
#[derive(Debug, Clone)]
pub struct RepeatToolReminder {
    warn_threshold: usize,
    detailed_threshold: usize,
    abort_threshold: usize,
    last_signature: Option<String>,
    consecutive_count: usize,
    exempt_tools: HashSet<String>,
}

impl Default for RepeatToolReminder {
    fn default() -> Self {
        Self::new(2, 5)
    }
}

impl RepeatToolReminder {
    pub fn new(warn_threshold: usize, abort_threshold: usize) -> Self {
        let warn = warn_threshold.clamp(1, 10);
        let abort = abort_threshold.max(warn + 1).clamp(2, 20);
        let detailed = (warn + 1).min(abort.saturating_sub(1)).max(warn);
        let mut exempt = HashSet::new();
        exempt.insert("job_output".to_string());
        exempt.insert("job_list".to_string());
        Self {
            warn_threshold: warn,
            detailed_threshold: detailed,
            abort_threshold: abort,
            last_signature: None,
            consecutive_count: 0,
            exempt_tools: exempt,
        }
    }

    pub fn is_exempt(&self, tool_name: &str, args: &Value) -> bool {
        if self.exempt_tools.contains(tool_name) {
            return true;
        }
        if tool_name == "shell_session" {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if matches!(action.as_str(), "read" | "status" | "capture") {
                return true;
            }
        }
        false
    }

    /// Record a tool call (including rejected/failed calls) and return the guard action.
    pub fn record(&mut self, tool_name: &str, args: &Value) -> RepeatGuardAction {
        if self.is_exempt(tool_name, args) {
            return RepeatGuardAction::Allow;
        }
        let canonical = stable_agent_stringify(args);
        let sig = format!("{tool_name}:{canonical}");
        if self.last_signature.as_deref() == Some(sig.as_str()) {
            self.consecutive_count += 1;
        } else {
            self.last_signature = Some(sig);
            self.consecutive_count = 1;
        }

        if self.consecutive_count >= self.abort_threshold {
            let preview: String = canonical.chars().take(500).collect();
            return RepeatGuardAction::HardAbort(format!(
                "<system-reminder>已连续 {} 次以完全相同参数调用 `{tool_name}`（参数：{}），已触发防循环硬熔断，请立即停止重复调用并基于已有结果直接收口回复。</system-reminder>",
                self.consecutive_count, preview
            ));
        }
        if self.consecutive_count >= self.detailed_threshold && self.detailed_threshold > self.warn_threshold {
            let preview: String = canonical.chars().take(500).collect();
            return RepeatGuardAction::DetailedWarning(format!(
                "<system-reminder>警告：你已连续 {} 次重复调用 `{tool_name}`（参数：{}）。请勿继续重复相同调用，应换用其他参数/工具，或直接汇总当前已获取的信息回答用户。</system-reminder>",
                self.consecutive_count, preview
            ));
        }
        if self.consecutive_count >= self.warn_threshold {
            return RepeatGuardAction::GentleReminder(format!(
                "<system-reminder>提示：`{tool_name}` 已连续 {} 次使用相同参数调用；若已有足够信息请直接回复，或调整参数/排查方向。</system-reminder>",
                self.consecutive_count
            ));
        }
        RepeatGuardAction::Allow
    }

    pub fn consecutive_count(&self) -> usize {
        self.consecutive_count
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn repeat_guard_escalates_through_warn_detailed_and_abort() {
        let mut guard = RepeatToolReminder::new(2, 5);
        // Key order in JSON must canonicalize to the same signature
        let a1 = json!({"b": 2, "a": 1});
        let a2 = json!({"a": 1, "b": 2});

        assert_eq!(guard.record("workspace_search", &a1), RepeatGuardAction::Allow);
        assert!(matches!(
            guard.record("workspace_search", &a2),
            RepeatGuardAction::GentleReminder(_)
        ));
        assert!(matches!(
            guard.record("workspace_search", &a1),
            RepeatGuardAction::DetailedWarning(_)
        ));
        assert!(matches!(
            guard.record("workspace_search", &a2),
            RepeatGuardAction::DetailedWarning(_)
        ));
        assert!(matches!(
            guard.record("workspace_search", &a1),
            RepeatGuardAction::HardAbort(_)
        ));

        // Different args reset counter
        assert_eq!(
            guard.record("workspace_search", &json!({"a": 9})),
            RepeatGuardAction::Allow
        );
    }

    #[test]
    fn repeat_guard_exempts_shell_session_read_and_job_output() {
        let mut guard = RepeatToolReminder::new(2, 3);
        let read_args = json!({"action": "read"});
        for _ in 0..5 {
            assert_eq!(guard.record("shell_session", &read_args), RepeatGuardAction::Allow);
            assert_eq!(guard.record("job_output", &json!({"id": "j1"})), RepeatGuardAction::Allow);
        }
    }
}
