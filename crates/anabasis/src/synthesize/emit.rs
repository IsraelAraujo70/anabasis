//! Trace-to-`ReproductionSpec` compilation, `http_concurrent` grouping,
//! `observe_defaults` compaction, YAML pruning/validation, and file emission.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::spec::{
    FormalSpec, HttpConcurrentExpect, HttpConcurrentStep, HttpStep, MAX_CONCURRENT_REQUESTS,
    MAX_FORMAL_HIDDEN, ObserveDefaults, ObserveSpec, ReproductionSpec, Role, StatusExpect,
    StatusOneOf, Step, deep_merge_state_value,
};

use super::SynthesizeOptions;
use super::action_map::{
    ActionMap, ActionTemplate, ConcurrencyConfig, interpolate_initial_observe, render_yaml_value,
};
use super::trace::{ExtractedTrace, TraceKind, TraceTransition};

#[derive(Debug, Clone)]
pub(super) struct CompiledSpec {
    pub(super) spec: ReproductionSpec,
    pub(super) yaml: String,
    pub(super) trace_len: usize,
    pub(super) concurrent_groups: usize,
    pub(super) actions: Vec<String>,
}

struct ExpandedTransition {
    step_index: usize,
    action: String,
    steps: Vec<Step>,
}

pub(super) fn compile_trace_to_spec(
    trace: &ExtractedTrace,
    action_map: &ActionMap,
    concurrency_enabled: bool,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
    used_ids: Option<&mut BTreeSet<String>>,
) -> Result<CompiledSpec> {
    let mut expanded: Vec<ExpandedTransition> = Vec::new();
    let mut trace_actions: Vec<String> = Vec::new();

    if trace.transitions.is_empty() {
        if let Some(init_tpl) = action_map.actions.get("Init") {
            let synthetic = TraceTransition {
                action: "Init".to_string(),
                action_label: Some("Init".to_string()),
                params: Vec::new(),
                named_params: BTreeMap::new(),
                prev_state: trace.initial_state.clone(),
                state: trace.initial_state.clone(),
            };
            let steps = expand_transition_steps(1, &synthetic, init_tpl)?;
            trace_actions.push("Init".to_string());
            expanded.push(ExpandedTransition {
                step_index: 1,
                action: "Init".to_string(),
                steps,
            });
        } else {
            bail!(
                "counterexample occurred in Init with 0 transitions and action_map has no 'Init' action template"
            );
        }
    } else {
        for (i, tr) in trace.transitions.iter().enumerate() {
            let step_index = i + 1;
            let tpl = action_map.actions.get(&tr.action).ok_or_else(|| {
                let mapped: Vec<&str> = action_map.actions.keys().map(String::as_str).collect();
                anyhow!(
                    "TLA+ trace step {step_index} executes action '{}', which has no entry in action_map.actions (mapped actions: [{}])",
                    tr.action,
                    mapped.join(", ")
                )
            })?;
            let steps = expand_transition_steps(step_index, tr, tpl)?;
            trace_actions.push(tr.action.clone());
            expanded.push(ExpandedTransition {
                step_index,
                action: tr.action.clone(),
                steps,
            });
        }
    }

    let (steps, concurrent_groups, max_group_len) =
        apply_concurrency_grouping(expanded, &action_map.concurrency, concurrency_enabled);

    if steps.is_empty() {
        bail!("synthesized trace produced 0 steps after mapping actions");
    }

    let base_id = build_spec_id(&action_map.id_prefix, &trace.kind);
    let id = deduplicate_id(base_id, used_ids);
    let title = build_spec_title(&trace.root_name, &trace.kind);
    let source = build_spec_source(action_map, trace);
    let mut formal =
        build_output_formal_spec(action_map, trace, out_hint, search_roots, max_group_len)?;

    // Allow `formal.initial` to reference `{{state.<var>}}` from the TLA+ Init state.
    if let Some(init_obs) = &formal.initial {
        formal.initial = Some(interpolate_initial_observe(init_obs, &trace.initial_state)?);
    }

    let mut spec = ReproductionSpec {
        id,
        title,
        source,
        tags: Vec::new(),
        requires: action_map.requires.clone(),
        formal: Some(formal),
        steps,
    };
    compact_spec_observations(&mut spec);

    let yaml = render_and_validate_spec(&spec)?;
    let validated = ReproductionSpec::parse_str(&yaml)
        .context("internal error: synthesized YAML failed spec::parse_str validation")?;

    Ok(CompiledSpec {
        spec: validated,
        yaml,
        trace_len: trace.transitions.len(),
        concurrent_groups,
        actions: trace_actions,
    })
}

pub(crate) fn expand_transition_steps(
    step_index: usize,
    tr: &TraceTransition,
    tpl: &ActionTemplate,
) -> Result<Vec<Step>> {
    let mut steps = Vec::with_capacity(tpl.steps.len());
    for (sub_idx, raw_step) in tpl.steps.iter().enumerate() {
        let mut rendered = render_yaml_value(raw_step, step_index, tr, None)
            .with_context(|| {
                format!(
                    "failed to render step template for action '{}' (trace step {step_index}, template index {sub_idx})",
                    tr.action
                )
            })?;

        if let serde_yaml::Value::Mapping(map) = &mut rendered {
            let name_key = serde_yaml::Value::String("name".to_string());
            let missing_name = map
                .get(&name_key)
                .and_then(serde_yaml::Value::as_str)
                .is_none_or(|s| s.trim().is_empty());
            if missing_name {
                let auto_name = if tpl.steps.len() == 1 {
                    format!("step-{step_index}-{}", slugify(&tr.action))
                } else {
                    format!("step-{step_index}-{}-{}", sub_idx + 1, slugify(&tr.action))
                };
                map.insert(name_key, serde_yaml::Value::String(auto_name));
            }
        }

        let step: Step = serde_yaml::from_value(rendered).with_context(|| {
            format!(
                "rendered step for action '{}' (trace step {step_index}, template index {sub_idx}) is not a valid Anabasis step",
                tr.action
            )
        })?;
        steps.push(step);
    }
    Ok(steps)
}

fn apply_concurrency_grouping(
    expanded: Vec<ExpandedTransition>,
    cfg: &ConcurrencyConfig,
    enabled: bool,
) -> (Vec<Step>, usize, usize) {
    if !enabled {
        let steps = expanded.into_iter().flat_map(|e| e.steps).collect();
        return (steps, 0, 1);
    }

    let mut out_steps: Vec<Step> = Vec::new();
    let mut concurrent_groups = 0usize;
    let mut max_group_len = 1usize;

    let mut idx = 0usize;
    while idx < expanded.len() {
        if is_concurrent_groupable(&expanded[idx], cfg) {
            let group_action = &expanded[idx].action;
            let mut end = idx + 1;
            while end < expanded.len()
                && expanded[end].action == *group_action
                && is_concurrent_groupable(&expanded[end], cfg)
            {
                end += 1;
            }

            let run_len = end - idx;
            if run_len >= 2 {
                let mut pos = idx;
                while pos < end {
                    let remaining = end - pos;
                    if remaining >= 2 {
                        let chunk_len = remaining.min(MAX_CONCURRENT_REQUESTS);
                        let chunk = &expanded[pos..pos + chunk_len];
                        let merged = merge_http_steps_into_concurrent(group_action, chunk);
                        out_steps.push(Step::HttpConcurrent(merged));
                        concurrent_groups += 1;
                        max_group_len = max_group_len.max(chunk_len);
                        pos += chunk_len;
                    } else {
                        out_steps.extend(expanded[pos].steps.iter().cloned());
                        pos += 1;
                    }
                }
                idx = end;
                continue;
            }
        }

        out_steps.extend(expanded[idx].steps.iter().cloned());
        idx += 1;
    }

    (out_steps, concurrent_groups, max_group_len)
}

fn is_concurrent_groupable(item: &ExpandedTransition, cfg: &ConcurrencyConfig) -> bool {
    let action_allowed = cfg.same_action_groups.is_empty()
        || cfg.same_action_groups.iter().any(|a| a == &item.action);
    if !action_allowed || item.steps.len() != 1 {
        return false;
    }
    matches!(
        &item.steps[0],
        Step::Http(h)
            if h.save.is_empty() && h.expect.headers.is_empty() && h.expect.raw.is_none()
    )
}

fn merge_http_steps_into_concurrent(
    action: &str,
    chunk: &[ExpandedTransition],
) -> HttpConcurrentStep {
    let http_steps: Vec<&HttpStep> = chunk
        .iter()
        .map(|item| match &item.steps[0] {
            Step::Http(h) => h,
            _ => unreachable!("is_concurrent_groupable guarantees a single HttpStep"),
        })
        .collect();

    let first_idx = chunk.first().map(|c| c.step_index).unwrap_or(1);
    let last_idx = chunk.last().map(|c| c.step_index).unwrap_or(first_idx);
    let name = format!("concurrent-{}-{first_idx}-to-{last_idx}", slugify(action));

    let role = if http_steps.iter().any(|h| h.role == Role::Proof) {
        Role::Proof
    } else {
        Role::Setup
    };

    let requests = http_steps.iter().map(|h| h.as_request()).collect();

    let mut all_statuses: BTreeSet<u16> = BTreeSet::new();
    let mut all_single = true;
    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();
    for h in &http_steps {
        match &h.expect.status {
            StatusExpect::Single(code) => {
                all_statuses.insert(*code);
                *counts.entry(*code).or_insert(0) += 1;
            }
            StatusExpect::OneOf(list) => {
                all_single = false;
                for &code in &list.one_of {
                    all_statuses.insert(code);
                }
            }
        }
    }

    let status = if all_statuses.len() == 1 {
        StatusExpect::Single(*all_statuses.iter().next().expect("non-empty statuses"))
    } else {
        StatusExpect::OneOf(StatusOneOf {
            one_of: all_statuses.into_iter().collect(),
        })
    };

    if !all_single {
        counts.clear();
    }

    let body = match http_steps.first() {
        Some(first)
            if !first.expect.body.is_empty()
                && http_steps
                    .iter()
                    .all(|h| h.expect.body == first.expect.body) =>
        {
            first.expect.body.clone()
        }
        _ => Vec::new(),
    };

    let observe = merge_observations(http_steps.iter().filter_map(|h| h.observe.as_ref()));

    HttpConcurrentStep {
        name,
        role,
        requests,
        expect: HttpConcurrentExpect {
            status,
            counts,
            body,
            responses: Vec::new(),
        },
        observe,
    }
}

pub(crate) fn merge_observations<'a>(
    obs_iter: impl Iterator<Item = &'a ObserveSpec>,
) -> Option<ObserveSpec> {
    let list: Vec<&ObserveSpec> = obs_iter.collect();
    if list.is_empty() {
        return None;
    }

    let mut probes: Vec<String> = Vec::new();
    let mut state: BTreeMap<String, Value> = BTreeMap::new();

    for obs in &list {
        for p in &obs.probes {
            if !probes.iter().any(|existing| existing == p) {
                probes.push(p.clone());
            }
        }
        for (k, v) in &obs.state {
            match state.get_mut(k) {
                Some(existing) => deep_merge_state_value(existing, v),
                None => {
                    state.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let first_action = list[0].action.as_ref();
    let action = if list.iter().all(|o| o.action.as_ref() == first_action) {
        first_action.cloned()
    } else {
        None
    };

    let first_params = list[0].params.as_ref();
    let params = if action.is_some() && list.iter().all(|o| o.params.as_ref() == first_params) {
        first_params.cloned()
    } else {
        None
    };

    Some(ObserveSpec {
        action,
        params,
        probes,
        state,
    })
}

/// Strips redundant `probes` and `state` entries from `formal.initial` and every
/// step's `observe:` whenever `formal.observe_defaults` is declared, keeping
/// synthesized and explored YAML specs DRY without changing resolved semantics.
pub(crate) fn compact_spec_observations(spec: &mut ReproductionSpec) {
    let Some(defaults) = spec
        .formal
        .as_ref()
        .and_then(|f| f.observe_defaults.clone())
    else {
        return;
    };

    if let Some(formal) = &mut spec.formal
        && let Some(init_obs) = &mut formal.initial
    {
        *init_obs = init_obs.compact_against_defaults(&defaults);
    }

    for step in &mut spec.steps {
        compact_step_observations(step, &defaults);
    }
}

fn compact_step_observations(step: &mut Step, defaults: &ObserveDefaults) {
    if let Some(obs) = step.observe_mut() {
        *obs = obs.compact_against_defaults(defaults);
    }
    if let Step::WaitUntil(w) = step {
        compact_step_observations(&mut w.step, defaults);
    }
}

// -----------------------------------------------------------------------------
// Clean YAML rendering + guaranteed validation
// -----------------------------------------------------------------------------

/// Serializes `spec` to clean, idiomatic YAML (pruning `null` optional fields
/// and empty default structural collections while preserving user payloads)
/// and validates the result with [`ReproductionSpec::parse_str`].
pub(crate) fn render_and_validate_spec(spec: &ReproductionSpec) -> Result<String> {
    let mut root = serde_yaml::to_value(spec).context("failed to serialize ReproductionSpec")?;
    prune_spec_defaults(&mut root);
    let yaml = serde_yaml::to_string(&root).context("failed to render ReproductionSpec YAML")?;
    ReproductionSpec::parse_str(&yaml)
        .context("synthesized YAML failed ReproductionSpec::parse_str validation")?;
    Ok(yaml)
}

fn prune_spec_defaults(root: &mut serde_yaml::Value) {
    let Some(map) = root.as_mapping_mut() else {
        return;
    };

    if map
        .get(yaml_key("tags"))
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(Vec::is_empty)
    {
        map.remove(yaml_key("tags"));
    }

    if let Some(req) = map.get_mut(yaml_key("requires")) {
        prune_mapping_nulls_and_empties(
            req,
            &["services", "flags", "env", "providers", "redis", "fixtures"],
            &["forge_origin_ip"],
        );
        if req.as_mapping().is_some_and(serde_yaml::Mapping::is_empty) {
            map.remove(yaml_key("requires"));
        }
    }

    if let Some(formal) = map.get_mut(yaml_key("formal")) {
        prune_mapping_nulls_and_empties(formal, &["constants", "invariants", "probes"], &[]);
        if let Some(fmap) = formal.as_mapping_mut() {
            if fmap
                .get(yaml_key("mode"))
                .and_then(serde_yaml::Value::as_str)
                == Some("strict")
            {
                fmap.remove(yaml_key("mode"));
            }
            if let Some(probes) = fmap
                .get_mut(yaml_key("probes"))
                .and_then(serde_yaml::Value::as_mapping_mut)
            {
                for (_, probe) in probes.iter_mut() {
                    prune_mapping_nulls_and_empties(probe, &["headers"], &[]);
                }
            }
            if let Some(defaults) = fmap.get_mut(yaml_key("observe_defaults")) {
                prune_mapping_nulls_and_empties(defaults, &["probes", "state"], &[]);
            }
            if let Some(init) = fmap.get_mut(yaml_key("initial")) {
                prune_observe(init);
            }
        }
    }

    if let Some(steps) = map
        .get_mut(yaml_key("steps"))
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        for step in steps {
            prune_step(step);
        }
    }
}

fn prune_step(step: &mut serde_yaml::Value) {
    prune_mapping_nulls_and_empties(step, &["headers", "save", "filter", "expect"], &[]);
    let Some(smap) = step.as_mapping_mut() else {
        return;
    };
    if smap
        .get(yaml_key("role"))
        .and_then(serde_yaml::Value::as_str)
        == Some("proof")
    {
        smap.remove(yaml_key("role"));
    }
    if let Some(expect) = smap.get_mut(yaml_key("expect")) {
        prune_mapping_nulls_and_empties(expect, &["headers", "body", "counts", "responses"], &[]);
        if let Some(resps) = expect
            .as_mapping_mut()
            .and_then(|m| m.get_mut(yaml_key("responses")))
            .and_then(serde_yaml::Value::as_sequence_mut)
        {
            for r in resps {
                prune_mapping_nulls_and_empties(r, &["save"], &[]);
            }
        }
    }
    if let Some(reqs) = smap
        .get_mut(yaml_key("requests"))
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        for req in reqs {
            prune_mapping_nulls_and_empties(req, &["headers"], &[]);
        }
    }
    if let Some(obs) = smap.get_mut(yaml_key("observe")) {
        prune_observe(obs);
    }
    if let Some(inner) = smap.get_mut(yaml_key("step")) {
        prune_step(inner);
    }
}

fn prune_observe(obs: &mut serde_yaml::Value) {
    prune_mapping_nulls_and_empties(obs, &["probes", "state"], &[]);
}

fn prune_mapping_nulls_and_empties(
    val: &mut serde_yaml::Value,
    empty_keys: &[&str],
    false_bool_keys: &[&str],
) {
    let Some(map) = val.as_mapping_mut() else {
        return;
    };
    let to_remove: Vec<serde_yaml::Value> = map
        .iter()
        .filter_map(|(k, v)| {
            if v.is_null() {
                return Some(k.clone());
            }
            let ks = k.as_str()?;
            if empty_keys.contains(&ks) {
                let is_empty = match v {
                    serde_yaml::Value::Mapping(m) => m.is_empty(),
                    serde_yaml::Value::Sequence(s) => s.is_empty(),
                    _ => false,
                };
                if is_empty {
                    return Some(k.clone());
                }
            }
            if false_bool_keys.contains(&ks) && v.as_bool() == Some(false) {
                return Some(k.clone());
            }
            None
        })
        .collect();
    for k in to_remove {
        map.remove(&k);
    }
}

fn yaml_key(s: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(s.to_string())
}

// -----------------------------------------------------------------------------
// FormalSpec / metadata / file output helpers
// -----------------------------------------------------------------------------

pub(crate) fn build_probe_formal_spec(
    spec_path: &Path,
    cfg_path: Option<&Path>,
    action_map: &ActionMap,
) -> Result<FormalSpec> {
    let tpl = action_map.formal.clone().unwrap_or_default();
    let cfg = cfg_path.map(display_path).or(tpl.cfg);
    Ok(FormalSpec {
        spec: display_path(spec_path),
        cfg,
        specification: tpl.specification,
        init: tpl.init,
        next: tpl.next,
        constants: tpl.constants,
        invariants: tpl.invariants,
        hidden: tpl.hidden,
        stutter: tpl.stutter,
        limit: tpl.limit,
        constraints: tpl.constraints,
        mode: tpl.mode,
        probes: tpl.probes,
        observe_defaults: tpl.observe_defaults,
        initial: tpl.initial,
    })
}

fn build_output_formal_spec(
    action_map: &ActionMap,
    trace: &ExtractedTrace,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
    max_group_len: usize,
) -> Result<FormalSpec> {
    let tpl = action_map.formal.clone().unwrap_or_default();

    let spec = match tpl.spec {
        Some(explicit) if !explicit.trim().is_empty() => normalize_formal_ref(&explicit),
        _ => {
            let path = trace.spec_path.as_deref().ok_or_else(|| {
                anyhow!(
                    "cannot populate formal.spec: neither --spec nor action_map.formal.spec was provided"
                )
            })?;
            format_output_formal_path(path, out_hint, search_roots)
        }
    };

    let cfg = match tpl.cfg {
        Some(explicit) if !explicit.trim().is_empty() => Some(normalize_formal_ref(&explicit)),
        _ => trace
            .cfg_path
            .as_deref()
            .map(|p| format_output_formal_path(p, out_hint, search_roots)),
    };

    // Concurrent groups collapse `max_group_len` transitions into 1 observation,
    // which requires at least `max_group_len - 1` hidden steps in `everystate::conform`.
    let needed_hidden = max_group_len.saturating_sub(1) as u32;
    let hidden = match tpl.hidden {
        Some(h) if needed_hidden > h => Some(needed_hidden.min(MAX_FORMAL_HIDDEN)),
        Some(h) => Some(h),
        None if needed_hidden > 4 => Some(needed_hidden.min(MAX_FORMAL_HIDDEN)),
        None => None,
    };

    Ok(FormalSpec {
        spec,
        cfg,
        specification: tpl.specification,
        init: tpl.init,
        next: tpl.next,
        constants: tpl.constants,
        invariants: tpl.invariants,
        hidden,
        stutter: tpl.stutter,
        limit: tpl.limit,
        constraints: tpl.constraints,
        mode: tpl.mode,
        probes: tpl.probes,
        observe_defaults: tpl.observe_defaults,
        initial: tpl.initial,
    })
}

fn normalize_formal_ref(raw: &str) -> String {
    if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.to_string()
    }
}

/// Formats a `.tla`/`.cfg` path for the generated spec's `formal:` block without
/// `..` segments. Prefers a relative path under a known search root or output
/// directory, falling back to a canonical absolute path so `anabasis run` from
/// any directory always locates the model.
pub(crate) fn format_output_formal_path(
    path: &Path,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
) -> String {
    let canonical = canonicalize_clean(path);

    let out_dir = out_hint.map(|p| {
        if p.is_dir() || p.extension().is_none() {
            p.to_path_buf()
        } else {
            p.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        }
    });

    for root in search_roots.iter().chain(out_dir.iter()) {
        let root_canon = canonicalize_clean(root);
        if let Ok(rel) = canonical.strip_prefix(&root_canon)
            && !rel.as_os_str().is_empty()
        {
            return display_path(rel);
        }
    }

    display_path(&canonical)
}

fn canonicalize_clean(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| normalize_path(path));
    strip_windows_verbatim_prefix(resolved)
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

pub(super) fn build_search_roots(opts: &SynthesizeOptions<'_>, spec_path: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &p) {
            roots.push(p);
        }
    };
    for root in opts.search_roots {
        push_unique(root.clone());
    }
    if let Some(parent) = spec_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(parent.to_path_buf());
    }
    if let Some(map_dir) = opts.map.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(map_dir.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_unique(cwd);
    }
    roots
}

fn build_spec_id(prefix: &str, kind: &TraceKind) -> String {
    let clean_prefix = slugify(prefix);
    let suffix = match kind {
        TraceKind::Counterexample {
            violation,
            invariant,
        } => {
            let label = invariant.as_deref().unwrap_or(violation.as_str());
            format!("ce-{}", slugify(label))
        }
        TraceKind::ActionWitness { target_action } => slugify(target_action),
    };
    format!("{clean_prefix}-{suffix}")
}

fn deduplicate_id(base: String, used_ids: Option<&mut BTreeSet<String>>) -> String {
    let Some(used) = used_ids else {
        return base;
    };
    if used.insert(base.clone()) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn build_spec_title(root_name: &str, kind: &TraceKind) -> String {
    match kind {
        TraceKind::Counterexample {
            violation,
            invariant,
        } => match invariant {
            Some(inv) => format!("Synthesized counterexample for {inv} ({root_name})"),
            None => format!("Synthesized {violation} counterexample ({root_name})"),
        },
        TraceKind::ActionWitness { target_action } => {
            format!("Synthesized witness for action {target_action} ({root_name})")
        }
    }
}

fn build_spec_source(action_map: &ActionMap, trace: &ExtractedTrace) -> String {
    if let Some(src) = action_map
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return src.to_string();
    }
    let model_name = trace
        .spec_path
        .as_deref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}.tla", trace.root_name));
    match &trace.kind {
        TraceKind::Counterexample {
            violation,
            invariant,
        } => format!(
            "{model_name} / counterexample:{}",
            invariant.as_deref().unwrap_or(violation.as_str())
        ),
        TraceKind::ActionWitness { target_action } => {
            format!("{model_name} / action:{target_action}")
        }
    }
}

pub(super) fn write_single_output(
    out: Option<&Path>,
    compiled: &CompiledSpec,
) -> Result<Option<PathBuf>> {
    let Some(out_path) = out else {
        return Ok(None);
    };
    let target = if out_path.is_dir() {
        out_path.join(format!("{}.yaml", compiled.spec.id))
    } else {
        out_path.to_path_buf()
    };
    write_yaml_file(&target, &compiled.yaml)?;
    Ok(Some(target))
}

pub(super) fn write_yaml_file(path: &Path, yaml: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent directory for {}", path.display()))?;
    }
    std::fs::write(path, yaml)
        .with_context(|| format!("failed to write synthesized spec {}", path.display()))?;
    Ok(())
}

pub(crate) fn slugify(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "spec".to_string()
    } else {
        out
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

pub(crate) fn display_path(path: &Path) -> String {
    let rendered = path.to_string_lossy();
    if cfg!(windows) {
        rendered.replace('\\', "/")
    } else {
        rendered.into_owned()
    }
}
