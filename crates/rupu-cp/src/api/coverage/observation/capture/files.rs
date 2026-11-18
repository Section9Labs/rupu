//! Fold the potentially large file ledger while reading one bounded row.
//! Retained ranges are unique; duplicate reads do not multiply response size.
use super::{scan_lines, Evidence, Stamp};
use crate::error::ApiResult;
use rupu_coverage::{Attribution, FileTouchEvent, FileView};
use std::collections::{BTreeMap, BTreeSet};
struct Row {
    view: FileView,
    ranges: BTreeSet<[u32; 2]>,
}
struct Run {
    attr: Attribution,
    first: chrono::DateTime<chrono::Utc>,
    last: chrono::DateTime<chrono::Utc>,
    paths: BTreeSet<String>,
}
pub(super) fn read(
    stamp: &Stamp,
    evidence: &mut Evidence,
    query: &str,
) -> ApiResult<(Vec<FileView>, Vec<FileTouchEvent>)> {
    let query = query.to_lowercase();
    let mut views: BTreeMap<String, Row> = BTreeMap::new();
    let mut runs: BTreeMap<String, Run> = BTreeMap::new();
    let mut memberships = 0;
    scan_lines(
        stamp,
        evidence,
        1_000_000,
        128 * 1024 * 1024,
        |event: FileTouchEvent, evidence| {
            let attribution = event.attribution();
            if !query.is_empty()
                && ![
                    event.path(),
                    Some(attribution.run_id.as_str()),
                    Some(attribution.model.as_str()),
                    attribution.agent.as_deref(),
                    attribution.provider.as_deref(),
                    attribution.codename.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|text| text.to_lowercase().contains(&query))
            {
                return true;
            }
            let attr = event.attribution();
            let at = event.at();
            if !runs.contains_key(&attr.run_id) && runs.len() >= 5000 {
                evidence.partial("file_run_limit");
                return false;
            }
            let run = runs.entry(attr.run_id.clone()).or_insert_with(|| Run {
                attr: attr.clone(),
                first: at,
                last: at,
                paths: BTreeSet::new(),
            });
            run.first = run.first.min(at);
            run.last = run.last.max(at);
            if let Some(path) = event.path() {
                if !run.paths.contains(path) {
                    if memberships >= 100_000 {
                        evidence.partial("file_run_membership_limit");
                        return false;
                    }
                    run.paths.insert(path.into());
                    memberships += 1;
                }
            }
            let (Some(path), Some(strength)) = (event.path(), event.strength()) else {
                return true;
            };
            if !views.contains_key(path) && views.len() >= 20_000 {
                evidence.partial("file_projection_limit");
                return false;
            }
            let row = views.entry(path.into()).or_insert_with(|| Row {
                view: FileView {
                    path: path.into(),
                    touch_modes: Vec::new(),
                    strongest: strength,
                    read_lines: Vec::new(),
                    grep_matches: 0,
                    edits: 0,
                    first_at: at,
                    last_at: at,
                    touched_by: Vec::new(),
                },
                ranges: BTreeSet::new(),
            });
            if !row.view.touch_modes.contains(&strength) {
                row.view.touch_modes.push(strength);
            }
            row.view.strongest = row.view.strongest.max(strength);
            row.view.first_at = row.view.first_at.min(at);
            row.view.last_at = row.view.last_at.max(at);
            if !row.view.touched_by.contains(attr) {
                if row.view.touched_by.len() < 128 {
                    row.view.touched_by.push(attr.clone());
                } else {
                    evidence.partial("file_attribution_limit");
                }
            }
            match &event {
                FileTouchEvent::Read { line_range, .. } => {
                    if row.ranges.len() < 1024 || row.ranges.contains(line_range) {
                        row.ranges.insert(*line_range);
                    } else {
                        evidence.partial("file_range_limit");
                    }
                }
                FileTouchEvent::Edit { .. } => row.view.edits = row.view.edits.saturating_add(1),
                FileTouchEvent::Grep { match_count, .. } => {
                    row.view.grep_matches = row.view.grep_matches.saturating_add(*match_count)
                }
                _ => {}
            }
            true
        },
    )?;
    let views = views
        .into_values()
        .map(|mut row| {
            row.view.read_lines = row.ranges.into_iter().collect();
            row.view
        })
        .collect();
    // Contribution reduction uses only path membership and attribution/time. These
    // private representatives are never serialized as recorded tool events.
    let mut events = Vec::new();
    for run in runs.into_values() {
        events.push(FileTouchEvent::Unknown {
            tool: String::new(),
            arg_hash: String::new(),
            attribution: run.attr.clone(),
            at: run.first,
        });
        events.push(FileTouchEvent::Unknown {
            tool: String::new(),
            arg_hash: String::new(),
            attribution: run.attr.clone(),
            at: run.last,
        });
        for path in run.paths {
            events.push(FileTouchEvent::Glob {
                path,
                pattern: String::new(),
                tool: String::new(),
                attribution: run.attr.clone(),
                at: run.first,
            });
        }
    }
    Ok((views, events))
}
