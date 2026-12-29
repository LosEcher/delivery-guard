//! L3 — Mechanical gates. Every invariant that can be checked mechanically is
//! a gate; a failing gate rejects the run (exit 1) and refuses to apply.

use crate::engine::FormatResult;
use crate::types::Scope;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct GateResult {
    pub gate: String,
    pub pass: bool,
    pub file: Option<String>,
    pub metric: Option<f64>,
    pub limit: Option<f64>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct Budget {
    pub max_added_lines: usize,
    pub max_files: usize,
    pub max_ratio: f64,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            max_added_lines: 200,
            max_files: 5,
            max_ratio: 3.0,
        }
    }
}

fn gate_ok(gate: &str, detail: &str) -> GateResult {
    GateResult {
        gate: gate.to_string(),
        pass: true,
        file: None,
        metric: None,
        limit: None,
        detail: detail.to_string(),
    }
}

fn gate_fail(gate: &str, file: &str, metric: f64, limit: f64, detail: &str) -> GateResult {
    GateResult {
        gate: gate.to_string(),
        pass: false,
        file: Some(file.to_string()),
        metric: Some(metric),
        limit: Some(limit),
        detail: detail.to_string(),
    }
}

/// Why a budget gate fired, in the caller's terms. The common cause is not a
/// runaway formatter but hunk merging across the scope boundary: changes within
/// `2*context` lines become one hunk, so a neighbouring pre-existing formatting
/// fix rides along with the caller's edit.
fn merge_hint(r: &FormatResult) -> String {
    if let Some(gap) = r.min_cross_gap {
        if gap <= 2 * r.hunk_context {
            return format!(
                " (nearest out-of-scope formatting hunk is {gap} line(s) away; changes within {} \
                 lines merge into one hunk — separate the edit from that hunk or pass \
                 --hunk-context {} to isolate it)",
                2 * r.hunk_context,
                gap / 2
            );
        }
        return format!(" (nearest out-of-scope formatting hunk is {gap} line(s) away)");
    }
    if r.scope_lines > 0 && r.kept_lines > r.scope_lines * 2 + 3 {
        return format!(
            " (the kept hunk spans {} line(s) although the scope declares {}: changes within {} \
             lines of each other merge into one hunk — pass --hunk-context 0 to isolate your edit, \
             or separate it from the neighbouring formatting debt)",
            r.kept_lines,
            r.scope_lines,
            2 * r.hunk_context
        );
    }
    String::new()
}

/// Run all gates over the results. Returns (all_pass, gate_results).
pub fn check(scope: &Scope, results: &[FormatResult], budget: &Budget) -> (bool, Vec<GateResult>) {
    let mut gates = Vec::new();

    // G0 — scope containment: files with edits must be within the scope.
    {
        let scoped: std::collections::HashSet<&str> =
            scope.files.iter().map(|f| f.path.as_str()).collect();
        let out_of_scope: Vec<&str> = results
            .iter()
            .filter(|r| r.changed)
            .map(|r| r.path.as_str())
            .filter(|p| !scoped.contains(p))
            .collect();
        if out_of_scope.is_empty() {
            gates.push(gate_ok(
                "scope.containment",
                "all edited files are within scope",
            ));
        } else {
            gates.push(gate_fail(
                "scope.containment",
                &out_of_scope.join(","),
                out_of_scope.len() as f64,
                0.0,
                "formatter touched files outside the scope",
            ));
        }
    }

    // G0b — a rustfmt reorder of `mod`/`use`/`extern crate` declarations is one
    // logical edit split across several diff groups. If the scope keeps one
    // half, the clipped candidate is an invalid permutation (2026-11-22
    // downstream report: a `mod` declaration deleted, another duplicated,
    // exit 0). Refuse the whole run and name the declarations.
    for r in results {
        if r.cross_scope_moves.is_empty() {
            continue;
        }
        gates.push(gate_fail(
            "scope.reorder",
            &r.path,
            r.cross_scope_moves.len() as f64,
            0.0,
            &format!(
                "rustfmt moves declaration(s) across the scope boundary ({}); keeping only part \
                 of a reorder corrupts the module/import list. Include the whole declaration \
                 block in the scope, or format the whole file. Nothing was written.",
                r.cross_scope_moves.join(", ")
            ),
        ));
    }

    // G1a — per-file added lines cap.
    for r in results {
        if !r.changed {
            continue;
        }
        if r.added_lines <= budget.max_added_lines {
            gates.push(GateResult {
                gate: "budget.per_file_added".to_string(),
                pass: true,
                file: Some(r.path.clone()),
                metric: Some(r.added_lines as f64),
                limit: Some(budget.max_added_lines as f64),
                detail: format!(
                    "{} added lines (removed {}) after formatting",
                    r.added_lines, r.removed_lines
                ),
            });
        } else {
            gates.push(gate_fail(
                "budget.per_file_added",
                &r.path,
                r.added_lines as f64,
                budget.max_added_lines as f64,
                &format!("formatter added too many lines{}", merge_hint(r)),
            ));
        }
    }

    // G1b — diff ratio: formatter additions vs the caller's own additions.
    for f in &scope.files {
        if let Some(agent_added) = f.agent_added_lines {
            let result = results.iter().find(|r| r.path == f.path);
            let formatted_added = result.map(|r| r.added_lines).unwrap_or(0);
            if formatted_added == 0 {
                continue;
            }
            let ratio = formatted_added as f64 / agent_added.max(1) as f64;
            if ratio <= budget.max_ratio {
                gates.push(GateResult {
                    gate: "budget.diff_ratio".to_string(),
                    pass: true,
                    file: Some(f.path.clone()),
                    metric: Some(ratio),
                    limit: Some(budget.max_ratio),
                    detail: format!(
                        "formatter added {formatted_added} lines vs agent's {agent_added} lines"
                    ),
                });
            } else {
                let hint = result.map(merge_hint).unwrap_or_default();
                gates.push(gate_fail(
                    "budget.diff_ratio",
                    &f.path,
                    ratio,
                    budget.max_ratio,
                    &format!("formatter expanded the diff beyond the ratio budget{hint}"),
                ));
            }
        }
    }

    // G1c — number of changed files cap.
    {
        let changed = results.iter().filter(|r| r.changed).count();
        if changed <= budget.max_files {
            gates.push(GateResult {
                gate: "budget.max_files".to_string(),
                pass: true,
                file: None,
                metric: Some(changed as f64),
                limit: Some(budget.max_files as f64),
                detail: format!("{changed} file(s) changed by formatting"),
            });
        } else {
            gates.push(gate_fail(
                "budget.max_files",
                "(aggregate)",
                changed as f64,
                budget.max_files as f64,
                "too many files changed by formatting",
            ));
        }
    }

    // G3 — engine idempotency: formatting the formatted output must be a
    // no-op; a formatter that keeps moving would fight the next run.
    for r in results {
        if r.changed && !r.idempotent {
            gates.push(gate_fail(
                "engine.idempotent",
                &r.path,
                1.0,
                0.0,
                "formatter is not idempotent: formatting the formatted output changed it again",
            ));
        } else if r.changed {
            gates.push(gate_ok(
                "engine.idempotent",
                &format!("{}: formatter reached a stable point", r.path),
            ));
        }
    }

    // G2 — whitespace hygiene on added lines (mirrors `git diff --check` for
    // the formatter's own additions: trailing whitespace, whitespace-only).
    for r in results {
        if !r.changed {
            continue;
        }
        let patch = r.patch.as_deref().unwrap_or("");
        let mut bad: Vec<String> = Vec::new();
        for line in patch.lines() {
            if let Some(content) = line.strip_prefix('+') {
                if content.is_empty() {
                    continue; // a bare "+" marks an added empty line; fine
                }
                let trailing = content.ends_with(' ') || content.ends_with('\t');
                let whitespace_only = content.trim().is_empty();
                if trailing || whitespace_only {
                    bad.push(line.to_string());
                }
            }
        }
        if bad.is_empty() {
            gates.push(gate_ok(
                "whitespace.clean",
                &format!("{}: no trailing whitespace", r.path),
            ));
        } else {
            gates.push(gate_fail(
                "whitespace.clean",
                &r.path,
                bad.len() as f64,
                0.0,
                "formatter produced trailing/whitespace-only added lines",
            ));
        }
    }

    let all_pass = gates.iter().all(|g| g.pass);
    (all_pass, gates)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{LineRange, ScopedFile};

    /// A result for one file: unchanged, idempotent, no patch. Tests override
    /// only the fields the gate under test reads, so a failure names its cause.
    fn result(path: &str) -> FormatResult {
        FormatResult {
            path: path.to_string(),
            engine: "rustfmt".to_string(),
            changed: false,
            idempotent: true,
            added_lines: 0,
            removed_lines: 0,
            hunks_total: 0,
            hunks_kept: 0,
            rustfmt_duration_ms: 0,
            rustfmt_first_pass_ms: 0,
            rustfmt_idempotency_pass_ms: 0,
            clip_ms: 0,
            ranges: Vec::new(),
            min_cross_gap: None,
            kept_lines: 0,
            scope_lines: 0,
            cross_scope_moves: Vec::new(),
            hunk_context: 3,
            fmt_clean: None,
            in_scope_debt_hunks: None,
            patch: None,
            new_content: None,
        }
    }

    fn changed(path: &str, added: usize) -> FormatResult {
        FormatResult {
            changed: true,
            added_lines: added,
            ..result(path)
        }
    }

    fn scope(files: &[(&str, Option<usize>)]) -> Scope {
        Scope {
            vcs: None,
            base: "HEAD".to_string(),
            source: "test".to_string(),
            files: files
                .iter()
                .map(|(path, agent_added)| ScopedFile {
                    path: (*path).to_string(),
                    ranges: vec![LineRange::new(1, 10)],
                    agent_added_lines: *agent_added,
                    untracked: false,
                })
                .collect(),
            untracked: Vec::new(),
        }
    }

    fn find<'a>(gates: &'a [GateResult], name: &str) -> Vec<&'a GateResult> {
        gates.iter().filter(|g| g.gate == name).collect()
    }

    #[test]
    fn containment_fails_when_the_formatter_touched_an_out_of_scope_file() {
        // The scope names a.rs; b.rs changed anyway. That is the one gate that
        // must never be softened: an out-of-scope write is the failure mode the
        // whole tool exists to prevent.
        let s = scope(&[("a.rs", Some(1))]);
        let results = vec![changed("a.rs", 1), changed("b.rs", 1)];
        let (all_pass, gates) = check(&s, &results, &Budget::default());
        assert!(!all_pass, "an out-of-scope edit must reject the run");
        let g = find(&gates, "scope.containment");
        assert_eq!(g.len(), 1);
        assert!(!g[0].pass);
        assert_eq!(
            g[0].file.as_deref(),
            Some("b.rs"),
            "the gate must name the file"
        );
        assert_eq!(g[0].metric, Some(1.0));
    }

    #[test]
    fn containment_passes_when_every_changed_file_is_in_scope() {
        let s = scope(&[("a.rs", Some(1)), ("b.rs", Some(1))]);
        let results = vec![changed("a.rs", 1), changed("b.rs", 1)];
        let (all_pass, gates) = check(&s, &results, &Budget::default());
        assert!(all_pass, "gates: {gates:?}");
        assert!(find(&gates, "scope.containment")[0].pass);
    }

    #[test]
    fn per_file_added_lines_is_inclusive_of_the_budget_and_skips_unchanged_files() {
        // No agent line stats: this test is about G1a, and a known ratio would
        // fire G1b as well (200 formatter lines against 1 caller line).
        let s = scope(&[("a.rs", None), ("b.rs", None)]);
        let at_limit = vec![changed("a.rs", 200), result("b.rs")];
        let (all_pass, gates) = check(&s, &at_limit, &Budget::default());
        assert!(
            all_pass,
            "200 added lines is within the 200-line budget: {gates:?}"
        );
        // One gate per *changed* file: the untouched file must not produce a
        // second, vacuous "0 added lines" verdict that hides the real one.
        let g = find(&gates, "budget.per_file_added");
        assert_eq!(g.len(), 1, "only changed files are gated: {gates:?}");
        assert_eq!(g[0].file.as_deref(), Some("a.rs"));
        assert_eq!(g[0].metric, Some(200.0));
        assert_eq!(g[0].limit, Some(200.0));
    }

    #[test]
    fn per_file_added_lines_fails_one_line_past_the_budget() {
        let s = scope(&[("a.rs", Some(1))]);
        let (all_pass, gates) = check(&s, &[changed("a.rs", 201)], &Budget::default());
        assert!(!all_pass);
        let g = find(&gates, "budget.per_file_added");
        assert!(!g[0].pass);
        assert_eq!(g[0].metric, Some(201.0));
        assert_eq!(g[0].limit, Some(200.0));
    }

    #[test]
    fn diff_ratio_fails_past_the_budget_and_reports_both_sides() {
        // 1 caller line, 4 formatter lines, budget ratio 3.0 -> 4.0 > 3.0.
        let s = scope(&[("a.rs", Some(1))]);
        let (all_pass, gates) = check(&s, &[changed("a.rs", 4)], &Budget::default());
        assert!(!all_pass, "ratio 4.0 must exceed the 3.0 budget");
        let g = find(&gates, "budget.diff_ratio");
        assert_eq!(g.len(), 1);
        assert!(!g[0].pass);
        assert_eq!(g[0].metric, Some(4.0));
        assert_eq!(g[0].limit, Some(3.0));
        assert!(
            g[0].detail
                .contains("expanded the diff beyond the ratio budget"),
            "{}",
            g[0].detail
        );
    }

    #[test]
    fn diff_ratio_gate_is_skipped_when_there_is_nothing_to_compare() {
        // No agent_added_lines (explicit changeset without stats) and a file the
        // formatter did not touch: neither case may invent a ratio.
        let s = scope(&[("a.rs", None), ("b.rs", Some(3))]);
        let (_, gates) = check(
            &s,
            &[changed("a.rs", 99), result("b.rs")],
            &Budget::default(),
        );
        assert!(
            find(&gates, "budget.diff_ratio").is_empty(),
            "unknown agent line count must not be guessed: {gates:?}"
        );
    }

    #[test]
    fn diff_ratio_uses_one_as_the_denominator_for_a_range_only_scope() {
        // agent_added_lines = 0 means "the caller has ranges but added no lines";
        // dividing by zero would make every such run pass, so the divisor is
        // max(1). With 5 formatter lines the ratio is 5.0 and must be rejected.
        let s = scope(&[("a.rs", Some(0))]);
        let (all_pass, gates) = check(&s, &[changed("a.rs", 5)], &Budget::default());
        assert!(!all_pass, "0 caller lines must not disable the ratio gate");
        let g = find(&gates, "budget.diff_ratio");
        assert_eq!(g[0].metric, Some(5.0));
    }

    #[test]
    fn max_files_counts_only_changed_files() {
        let files: Vec<(String, Option<usize>)> =
            (0..6).map(|i| (format!("f{i}.rs"), Some(1))).collect();
        let scope_refs: Vec<(&str, Option<usize>)> =
            files.iter().map(|(p, a)| (p.as_str(), *a)).collect();
        let s = scope(&scope_refs);
        let results: Vec<FormatResult> = (0..6).map(|i| changed(&format!("f{i}.rs"), 1)).collect();
        let (all_pass, gates) = check(&s, &results, &Budget::default());
        assert!(!all_pass, "6 changed files exceeds the 5-file budget");
        let g = find(&gates, "budget.max_files");
        assert_eq!(g[0].metric, Some(6.0));
        assert_eq!(g[0].limit, Some(5.0));
        // An aggregate gate names no single file, but must still say it is an
        // aggregate instead of leaving `file` as a misleading empty string.
        assert_eq!(g[0].file.as_deref(), Some("(aggregate)"));
    }

    #[test]
    fn max_files_is_inclusive_of_the_budget() {
        let s = scope(&[("f0.rs", Some(1))]);
        let results: Vec<FormatResult> = (0..5).map(|i| changed(&format!("f{i}.rs"), 1)).collect();
        // Scope says f0; f1..f4 are outside it, so containment fails — but the
        // max_files gate itself must still pass at exactly five files.
        let (_, gates) = check(&s, &results, &Budget::default());
        let g = find(&gates, "budget.max_files");
        assert!(g[0].pass, "5 files is within the 5-file budget");
        assert_eq!(g[0].metric, Some(5.0));
    }

    #[test]
    fn non_idempotent_formatting_fails_the_run() {
        let s = scope(&[("a.rs", Some(1))]);
        let mut r = changed("a.rs", 1);
        r.idempotent = false;
        let (all_pass, gates) = check(&s, &[r], &Budget::default());
        assert!(!all_pass, "a formatter that keeps moving must be rejected");
        let g = find(&gates, "engine.idempotent");
        assert!(!g[0].pass);
        assert!(g[0].detail.contains("not idempotent"), "{}", g[0].detail);
    }

    #[test]
    fn idempotency_gate_is_silent_for_untouched_files() {
        let s = scope(&[("a.rs", Some(1))]);
        let (all_pass, gates) = check(&s, &[result("a.rs")], &Budget::default());
        assert!(all_pass);
        assert!(find(&gates, "engine.idempotent").is_empty());
    }

    #[test]
    fn whitespace_gate_flags_trailing_space_and_whitespace_only_additions() {
        let s = scope(&[("a.rs", Some(1))]);
        let mut r = changed("a.rs", 1);
        r.patch = Some("+    let x = 1; \n+\t\n+ok\n".to_string());
        let (all_pass, gates) = check(&s, &[r], &Budget::default());
        assert!(!all_pass);
        let g = find(&gates, "whitespace.clean");
        assert!(!g[0].pass);
        assert_eq!(g[0].metric, Some(2.0), "two offending added lines");
    }

    #[test]
    fn whitespace_gate_ignores_bare_added_empty_lines_and_removals() {
        let s = scope(&[("a.rs", Some(1))]);
        let mut r = changed("a.rs", 1);
        // A bare "+" is an added empty line. A line starting with "-" is a
        // *removal*, so its trailing space is the caller's pre-existing code, not
        // something the formatter just added. (Note "+-…": the leading "+" wins —
        // that line *is* an addition whose content happens to start with "-".)
        r.patch = Some("+\n+    let x = 1;\n-    let y = 2; \n".to_string());
        let (all_pass, gates) = check(&s, &[r], &Budget::default());
        assert!(all_pass, "gates: {gates:?}");
        assert!(find(&gates, "whitespace.clean")[0].pass);
    }

    #[test]
    fn merge_hint_names_the_neighbouring_hunk_when_it_is_inside_the_merge_window() {
        // gap 5 with hunk_context 3: 5 <= 2*3, so the hint must explain that the
        // hunks merged and suggest isolating the edit.
        let s = scope(&[("a.rs", Some(1))]);
        let mut r = changed("a.rs", 500);
        r.min_cross_gap = Some(5);
        r.hunk_context = 3;
        let (_, gates) = check(&s, &[r], &Budget::default());
        let g = find(&gates, "budget.per_file_added");
        assert!(g[0].detail.contains("5 line(s) away"), "{}", g[0].detail);
        // Isolating the edit means bringing the context down until 2*ctx < gap,
        // i.e. ctx <= gap/2 — which is the value the hint names.
        assert!(g[0].detail.contains("--hunk-context 2"), "{}", g[0].detail);
    }

    #[test]
    fn merge_hint_reports_a_far_hunk_without_prescribing_a_context_value() {
        let s = scope(&[("a.rs", Some(1))]);
        let mut r = changed("a.rs", 500);
        r.min_cross_gap = Some(40);
        r.hunk_context = 3;
        let (_, gates) = check(&s, &[r], &Budget::default());
        let g = find(&gates, "budget.per_file_added");
        assert!(g[0].detail.contains("40 line(s) away"), "{}", g[0].detail);
        assert!(
            !g[0].detail.contains("--hunk-context"),
            "a far hunk is not a merge problem; do not prescribe a smaller context: {}",
            g[0].detail
        );
    }

    #[test]
    fn merge_hint_explains_a_kept_hunk_that_outgrew_its_scope() {
        // No cross gap, but the kept hunk spans far more than the declared scope:
        // that is the "your edit merged with neighbouring debt" shape.
        let s = scope(&[("a.rs", Some(1))]);
        let mut r = changed("a.rs", 500);
        r.scope_lines = 4;
        r.kept_lines = 40;
        r.hunk_context = 3;
        let (_, gates) = check(&s, &[r], &Budget::default());
        let g = find(&gates, "budget.per_file_added");
        assert!(g[0].detail.contains("spans 40 line(s)"), "{}", g[0].detail);
        assert!(g[0].detail.contains("--hunk-context 0"), "{}", g[0].detail);
    }

    #[test]
    fn split_reorder_is_rejected_and_names_the_declaration() {
        let s = scope(&[("src/lib.rs", Some(1))]);
        let mut r = changed("src/lib.rs", 1);
        r.cross_scope_moves = vec!["pub(crate) mod managed_files;".to_string()];
        let (pass, gates) = check(&s, &[r], &Budget::default());
        assert!(!pass, "a split declaration move must reject the run");
        let g = find(&gates, "scope.reorder");
        assert_eq!(g.len(), 1);
        assert!(!g[0].pass);
        assert!(
            g[0].detail.contains("pub(crate) mod managed_files;"),
            "{}",
            g[0].detail
        );
        assert!(
            g[0].detail.contains("Nothing was written"),
            "{}",
            g[0].detail
        );
    }

    #[test]
    fn no_reorder_conflict_adds_no_scope_reorder_gate() {
        let s = scope(&[("src/lib.rs", Some(1))]);
        let r = changed("src/lib.rs", 1);
        let (pass, gates) = check(&s, &[r], &Budget::default());
        assert!(pass);
        assert!(find(&gates, "scope.reorder").is_empty());
    }

    #[test]
    fn every_gate_result_can_explain_itself() {
        // A gate the report cannot explain is a gate nobody can act on: failed
        // gates must carry a metric, a limit, the file and a non-empty detail.
        let s = scope(&[("a.rs", Some(1))]);
        let mut r = changed("a.rs", 999);
        r.idempotent = false;
        r.patch = Some("+x \n".to_string());
        let (_, gates) = check(&s, &[r], &Budget::default());
        assert!(!gates.is_empty());
        for g in &gates {
            assert!(!g.gate.is_empty());
            assert!(!g.detail.is_empty(), "{} has no detail", g.gate);
            if !g.pass {
                assert!(g.metric.is_some(), "{} failed without a metric", g.gate);
                assert!(g.limit.is_some(), "{} failed without a limit", g.gate);
                assert!(g.file.is_some(), "{} failed without a file", g.gate);
            }
        }
    }
}
