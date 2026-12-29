//! Shared types: scope model, verify result, sandbox info, run report.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vcs {
    Git,
    Jj,
}

impl Vcs {
    pub fn as_str(&self) -> &'static str {
        match self {
            Vcs::Git => "git",
            Vcs::Jj => "jj",
        }
    }
}

/// G2 result classification. `Interrupted` is only produced by the ledger
/// repair path (a dangling run.start with no report.emit), never by a live run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Pass,
    Fail,
    Timeout,
    Polluted,
    Rejected,
    Interrupted,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
            Verdict::Timeout => "timeout",
            Verdict::Polluted => "polluted",
            Verdict::Rejected => "rejected",
            Verdict::Interrupted => "interrupted",
        }
    }
}

/// The verification scope: which VCS, which base, which changed files.
/// `files` is the sync manifest — the exact set of paths overlaid into the
/// sandbox (copied when present in the main tree, deleted otherwise).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scope {
    pub vcs: Option<Vcs>,
    pub base: String,
    /// "git-diff" | "jj-diff" | "changeset"
    pub source: String,
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
}

/// Explicit ChangeSet input (`--changeset file.json`): the caller decides the
/// scope instead of VCS detection.
///
/// **未知键 fail-closed**（ADR 0047 R-A，2026-10-30）：这份文件决定"哪些文件进沙箱"，
/// 拼错的键（`filez` / `base` / `baseRef`）若被静默忽略，沙箱会静默退化成"更小的
/// 作用域"——verify 仍然 exit 0，但它验证的根本不是调用方以为的那组文件。
/// 与「空即通过」同族：绿了，但绿得没有内容。错误信息由 serde 给，会**点名**那个键。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeSet {
    #[serde(default = "default_base")]
    pub base_ref: String,
    #[serde(default)]
    pub files: Vec<String>,
}

fn default_base() -> String {
    "HEAD".to_string()
}

/// Outcome of the verify command execution (L2).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyResult {
    /// The verify argv (filled in by the orchestrator for the report).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cmd: Vec<String>,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// Merged stdout+stderr, tail-kept (default 64 KiB).
    pub output_tail: String,
    pub truncated: bool,
    /// True when the whole process tree was killed by our timeout.
    pub killed: bool,
}

impl VerifyResult {
    pub fn empty() -> Self {
        VerifyResult {
            cmd: Vec::new(),
            exit_code: None,
            duration_ms: 0,
            output_tail: String::new(),
            truncated: false,
            killed: false,
        }
    }
}

/// Sandbox description for the report (L2).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxInfo {
    /// "worktree" | "workspace" | "docker" | "none"
    pub backend: String,
    pub base: String,
    pub overlaid_files: usize,
    pub cleaned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GateResult {
    pub gate: String,
    pub pass: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<f64>,
    pub detail: String,
}

/// The machine-readable RunReport emitted on stdout (`--emit json`, default).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunReport {
    pub run_id: String,
    pub verdict: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcs: Option<String>,
    pub base_ref: String,
    pub scope: Scope,
    pub sandbox: SandboxInfo,
    pub verify: VerifyResult,
    pub gates: Vec<GateResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_roundtrip() {
        assert_eq!(Verdict::Pass.as_str(), "pass");
        assert_eq!(Verdict::Interrupted.as_str(), "interrupted");
        let v: Verdict = serde_json::from_str("\"polluted\"").unwrap();
        assert_eq!(v, Verdict::Polluted);
    }

    #[test]
    fn changeset_default_base() {
        let cs: ChangeSet = serde_json::from_str("{\"files\":[\"a.rs\"]}").unwrap();
        assert_eq!(cs.base_ref, "HEAD");
        assert_eq!(cs.files, vec!["a.rs".to_string()]);
    }

    /// 未知键必须 fail-closed 并**点名**（ADR 0047 R-A）。
    /// 静默忽略的后果不是报错，而是**沙箱默默变小**：verify 照样 exit 0，
    /// 但验证的不是调用方以为的那组文件。
    #[test]
    fn changeset_unknown_key_is_rejected_and_named() {
        let err = serde_json::from_str::<ChangeSet>("{\"filez\":[\"a.rs\"]}")
            .expect_err("unknown field must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("filez"),
            "error must name the offending key: {msg}"
        );

        // 负向控制①：合法形状（含空 files / 显式 base_ref）必须仍然通过
        let ok: ChangeSet = serde_json::from_str("{\"base_ref\":\"main\",\"files\":[]}").unwrap();
        assert_eq!(ok.base_ref, "main");
        assert!(ok.files.is_empty());

        // 负向控制②：拼错的大小写/连字符变体同样要点名（不是只挡某一个词）
        for bad in ["{\"baseRef\":\"main\"}", "{\"base-ref\":\"main\"}"] {
            let e = serde_json::from_str::<ChangeSet>(bad).expect_err("variant must be rejected");
            assert!(
                e.to_string().to_lowercase().contains("unknown field"),
                "{e}"
            );
        }
    }

    #[test]
    fn report_serializes_camelcase() {
        let report = RunReport {
            run_id: "run-1".into(),
            verdict: "pass".into(),
            vcs: Some("git".into()),
            base_ref: "HEAD".into(),
            scope: Scope {
                vcs: Some(Vcs::Git),
                base: "HEAD".into(),
                source: "git-diff".into(),
                files: vec!["a.rs".into()],
                excluded: vec![],
            },
            sandbox: SandboxInfo {
                backend: "worktree".into(),
                base: "HEAD".into(),
                overlaid_files: 1,
                cleaned: true,
                detail: None,
            },
            verify: VerifyResult {
                cmd: vec!["cargo".into()],
                exit_code: Some(0),
                duration_ms: 5,
                output_tail: String::new(),
                truncated: false,
                killed: false,
            },
            gates: vec![],
            log_path: Some(".sandbox-run/runs.jsonl".into()),
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"runId\""));
        assert!(json.contains("\"baseRef\""));
        assert!(json.contains("\"overlaidFiles\""));
        assert!(json.contains("\"logPath\""));
        assert!(!json.contains("\"run_id\""));
    }
}
