mod files;
use super::{stale, Evidence, Owner, Snapshot};
use crate::error::{ApiError, ApiResult};
use rupu_coverage::{ConcernAssertion, CoveragePaths, FindingRecord, FlatCatalog, TagEvent};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};
const SOURCE_BYTES: u64 = 32 * 1024 * 1024;
const ROW_BYTES: u64 = 64 * 1024;
const SOURCE_ROWS: usize = 100_000;
const SECTION_BYTES: usize = 4 * 1024 * 1024;
const CAPTURE_ROWS: usize = 20_000;
const AUDIT_WORK: usize = 10_000_000;
const AUDIT_BYTES: usize = 32 * 1024 * 1024;
#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}
impl Fingerprint {
    fn of(m: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: m.len(),
            modified: m.modified().ok(),
            created: m.created().ok(),
            #[cfg(unix)]
            dev: m.dev(),
            #[cfg(unix)]
            ino: m.ino(),
        }
    }
}
pub(super) struct Stamp {
    path: PathBuf,
    root: PathBuf,
    fingerprint: Option<Fingerprint>,
}
impl Stamp {
    fn read(path: &Path, root: &Path) -> ApiResult<Self> {
        let fingerprint = match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => {
                crate::api::fs_safety::validate_within(path, root)?;
                Some(Fingerprint::of(&m))
            }
            Ok(_) => {
                return Err(ApiError::bad_request(
                    "coverage source must be a regular non-symlink file",
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(ApiError::internal(format!(
                    "cannot inspect coverage source: {e}"
                )))
            }
        };
        Ok(Self {
            path: path.into(),
            root: root.into(),
            fingerprint,
        })
    }
    pub(super) fn validate(&self) -> ApiResult<()> {
        if Self::read(&self.path, &self.root)?.fingerprint != self.fingerprint {
            return Err(stale());
        }
        Ok(())
    }
    fn open(&self) -> ApiResult<Option<std::fs::File>> {
        let Some(expected) = &self.fingerprint else {
            return Ok(None);
        };
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            );
        }
        let file = options.open(&self.path).map_err(|_| stale())?;
        let metadata = file.metadata().map_err(|_| stale())?;
        if !metadata.is_file() || Fingerprint::of(&metadata) != *expected {
            return Err(stale());
        }
        Ok(Some(file))
    }
}
fn read_lines<T: DeserializeOwned>(stamp: &Stamp, evidence: &mut Evidence) -> ApiResult<Vec<T>> {
    let mut rows = Vec::new();
    scan_lines(stamp, evidence, SOURCE_ROWS, SOURCE_BYTES, |row, _| {
        rows.push(row);
        true
    })?;
    Ok(rows)
}
fn scan_lines<T: DeserializeOwned>(
    stamp: &Stamp,
    evidence: &mut Evidence,
    max_rows: usize,
    max_bytes: u64,
    mut accept: impl FnMut(T, &mut Evidence) -> bool,
) -> ApiResult<()> {
    let Some(file) = stamp.open()? else {
        return Ok(());
    };
    let mut reader = BufReader::new(file);
    let mut count = 0;
    let mut source_bytes = 0;
    loop {
        if source_bytes >= max_bytes {
            evidence.partial("source_byte_limit");
            break;
        }
        if count >= max_rows {
            if !reader.fill_buf().map_err(|_| stale())?.is_empty() {
                evidence.partial("source_row_limit");
            }
            break;
        }
        let available = (max_bytes - source_bytes).min(ROW_BYTES + 1);
        let mut bytes = Vec::new();
        let read = Read::by_ref(&mut reader)
            .take(available)
            .read_until(b'\n', &mut bytes)
            .map_err(|_| stale())?;
        if read == 0 {
            break;
        }
        count += 1;
        evidence.scanned_bytes += read as u64;
        source_bytes += read as u64;
        if bytes.len() as u64 > ROW_BYTES {
            evidence.partial("oversized_source_row");
            break;
        }
        if !bytes.ends_with(b"\n") {
            evidence.partial("incomplete_source_tail");
            break;
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(&bytes) {
            Ok(row) => {
                if !accept(row, evidence) {
                    break;
                }
            }
            Err(_) => evidence.partial("malformed_source_row"),
        }
    }
    stamp.validate()?;
    Ok(())
}
fn catalog(stamp: &Stamp, evidence: &mut Evidence) -> ApiResult<FlatCatalog> {
    let empty = || FlatCatalog {
        concerns: Vec::new(),
        sources: BTreeMap::new(),
        render_modes: BTreeMap::new(),
    };
    let Some(file) = stamp.open()? else {
        evidence.partial("catalog_absent");
        return Ok(empty());
    };
    let mut bytes = Vec::new();
    file.take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| stale())?;
    evidence.scanned_bytes += bytes.len() as u64;
    if bytes.len() > 4 * 1024 * 1024 {
        evidence.partial("catalog_byte_limit");
        return Ok(empty());
    }
    let mut value: FlatCatalog = match serde_yaml::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            evidence.partial("catalog_unreadable");
            return Ok(empty());
        }
    };
    if value.concerns.len() > 2000 {
        value.concerns.truncate(2000);
        evidence.partial("catalog_concern_limit");
    }
    stamp.validate()?;
    Ok(value)
}
fn insert<T: Serialize>(
    sections: &mut BTreeMap<String, Vec<Value>>,
    key: &str,
    rows: impl IntoIterator<Item = T>,
    used: &mut usize,
    evidence: &mut Evidence,
    query: &str,
) -> ApiResult<()> {
    let query = query.to_lowercase();
    let mut section_bytes = 0;
    let mut result = Vec::new();
    for row in rows {
        if result.len() >= CAPTURE_ROWS {
            evidence.partial("projection_row_limit");
            break;
        }
        let value = serde_json::to_value(row).map_err(|e| ApiError::internal(e.to_string()))?;
        if key != "overview" && !query.is_empty() && !super::searchable(&value, &query) {
            continue;
        }
        let size = serde_json::to_vec(&value)
            .map_err(|e| ApiError::internal(e.to_string()))?
            .len();
        if size > ROW_BYTES as usize {
            evidence.partial("oversized_projection_row");
            continue;
        }
        if section_bytes + size > SECTION_BYTES {
            evidence.partial("projection_byte_limit");
            break;
        }
        *used += size;
        section_bytes += size;
        result.push(value);
    }
    sections.insert(key.into(), result);
    Ok(())
}
pub(super) fn capture(owner: Owner, query: &str) -> ApiResult<Snapshot> {
    let paths = CoveragePaths::new(&owner.workspace, &owner.target);
    if !paths.root.is_dir() {
        return Err(ApiError::not_found(
            "coverage target not found in registered workspace",
        ));
    }
    crate::api::fs_safety::validate_within(&paths.root, &owner.workspace)?;
    let stamps = [
        paths.files.clone(),
        paths.concerns.clone(),
        paths.findings.clone(),
        paths.catalog.clone(),
        paths.tag_log().path,
    ]
    .iter()
    .map(|p| Stamp::read(p, &owner.workspace))
    .collect::<ApiResult<Vec<_>>>()?;
    let mut evidence = Evidence {
        source_complete: true,
        reasons: Vec::new(),
        scanned_bytes: 0,
        scope: "captured_local_coverage",
    };
    if !query.is_empty() {
        evidence.partial("query_scoped");
    }
    // A concern query needs its in-scope file population to compute gaps; a
    // path-only prefilter would turn every concern into a false empty audit.
    let catalog = catalog(&stamps[3], &mut evidence)?;
    let concern_query = !query.is_empty()
        && catalog.concerns.iter().any(|c| {
            serde_json::to_value(c)
                .is_ok_and(|value| super::searchable(&value, &query.to_lowercase()))
        });
    let file_query = if concern_query { "" } else { query };
    let (views, files) = files::read(&stamps[0], &mut evidence, file_query)?;
    let assertions: Vec<ConcernAssertion> = read_lines(&stamps[1], &mut evidence)?;
    let mut findings: Vec<FindingRecord> = read_lines(&stamps[2], &mut evidence)?;
    let tags: Vec<TagEvent> = read_lines(&stamps[4], &mut evidence)?;
    rupu_coverage::fold_tags(&mut findings, &tags);
    let assertion_lines = assertions.len();
    let mut by_cell = HashMap::new();
    let mut current = Vec::new();
    for assertion in &assertions {
        let key = (
            &assertion.concern_id,
            &assertion.file_path,
            &assertion.declared_by.run_id,
        );
        if let Some(index) = by_cell.get(&key) {
            current[*index] = assertion.clone();
        } else {
            by_cell.insert(key, current.len());
            current.push(assertion.clone());
        }
    }
    let run_count = files
        .iter()
        .map(|f| f.attribution().run_id.as_str())
        .chain(assertions.iter().map(|a| a.declared_by.run_id.as_str()))
        .chain(findings.iter().map(|f| f.declared_by.run_id.as_str()))
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let runs = if run_count.saturating_mul(files.len() + assertions.len() + findings.len())
        <= AUDIT_WORK
    {
        rupu_coverage::diff::generate::list_runs_records(&files, &assertions, &findings)
    } else {
        evidence.partial("run_projection_work_limit");
        Vec::new()
    };
    let agreement = rupu_coverage::audit::generate::agreement_records(&assertions);
    let mut audit_catalog = catalog.clone();
    let mut audit_assertions = assertions.clone();
    if concern_query {
        audit_catalog.concerns.retain(|c| {
            serde_json::to_value(c)
                .is_ok_and(|value| super::searchable(&value, &query.to_lowercase()))
        });
        let ids: std::collections::BTreeSet<_> = audit_catalog
            .concerns
            .iter()
            .map(|c| c.id.as_str())
            .collect();
        audit_assertions.retain(|a| ids.contains(a.concern_id.as_str()));
    }
    let audit_work = audit_catalog
        .concerns
        .len()
        .saturating_mul(views.len() + audit_assertions.len())
        + views.len().saturating_mul(audit_assertions.len());
    // The legacy reducer duplicates paths per concern. Work-count bounds alone
    // would still permit a large Cartesian allocation when path strings are long.
    let path_bytes = views.iter().map(|v| v.path.len() + 32).sum::<usize>();
    let concern_bytes = audit_catalog
        .concerns
        .iter()
        .map(|c| c.id.len() + 32)
        .sum::<usize>();
    let assertion_bytes = audit_assertions
        .iter()
        .map(|a| a.file_path.len() + a.concern_id.len() + a.declared_by.model.len() + 96)
        .sum::<usize>();
    let finding_bytes = findings
        .iter()
        .map(|f| f.summary.len() + f.id.len() + 64)
        .sum::<usize>();
    let audit_bytes = path_bytes
        .saturating_mul(audit_catalog.concerns.len())
        .saturating_mul(2)
        .saturating_add(concern_bytes.saturating_mul(views.len()))
        .saturating_add(path_bytes)
        .saturating_add(assertion_bytes.saturating_mul(4))
        .saturating_add(finding_bytes);
    let audit = if audit_work > AUDIT_WORK {
        evidence.partial("audit_projection_work_limit");
        None
    } else if audit_bytes > AUDIT_BYTES {
        evidence.partial("audit_projection_byte_limit");
        None
    } else {
        Some(rupu_coverage::audit::generate::audit_records(
            &owner.target,
            &audit_catalog,
            &views,
            &audit_assertions,
            &findings,
        ))
    };
    let overview = json!({"ws_id":owner.ws_id,"project":super::super::project_name(&owner.workspace.to_string_lossy()),"target_id":owner.target,"assertion_lines":assertion_lines,"has_catalog":stamps[3].fingerprint.is_some(),"assertions":current.len(),"files":views.len(),"findings":findings.len(),"runs":run_count,"concerns":catalog.concerns.len()});
    let mut sections = BTreeMap::new();
    let mut used = 0;
    insert(
        &mut sections,
        "overview",
        [overview],
        &mut used,
        &mut evidence,
        query,
    )?;
    insert(
        &mut sections,
        "assertions",
        current,
        &mut used,
        &mut evidence,
        query,
    )?;
    insert(
        &mut sections,
        "files",
        views,
        &mut used,
        &mut evidence,
        query,
    )?;
    insert(
        &mut sections,
        "findings",
        findings.into_iter().map(|row| {
            let (record, report_summary) = crate::api::findings::slim(row);
            super::super::CoverageFindingOut {
                record,
                report_summary,
            }
        }),
        &mut used,
        &mut evidence,
        query,
    )?;
    insert(
        &mut sections,
        "concerns",
        catalog.concerns,
        &mut used,
        &mut evidence,
        query,
    )?;
    insert(&mut sections, "runs", runs, &mut used, &mut evidence, query)?;
    insert(
        &mut sections,
        "agreement",
        agreement,
        &mut used,
        &mut evidence,
        query,
    )?;
    if let Some(audit) = audit {
        insert(
            &mut sections,
            "gaps",
            audit.gaps().rows,
            &mut used,
            &mut evidence,
            query,
        )?;
        insert(
            &mut sections,
            "audit",
            audit.concerns,
            &mut used,
            &mut evidence,
            query,
        )?;
    } else {
        for key in ["gaps", "audit"] {
            sections.insert(key.into(), Vec::new());
        }
    }
    for stamp in &stamps {
        stamp.validate()?;
    }
    Ok(Snapshot {
        id: ulid::Ulid::new().to_string(),
        owner,
        created: Instant::now(),
        query: query.to_string(),
        stamps,
        sections,
        evidence,
        bytes: used,
    })
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[test]
    fn independent_section_budgets_do_not_starve_findings_or_runs() {
        let mut sections = BTreeMap::new();
        let mut used = 0;
        let mut evidence = Evidence {
            source_complete: true,
            reasons: vec![],
            scanned_bytes: 0,
            scope: "captured_local_coverage",
        };
        insert(
            &mut sections,
            "assertions",
            (0..700).map(|i| json!({"id":i,"text":"x".repeat(8192)})),
            &mut used,
            &mut evidence,
            "",
        )
        .unwrap();
        insert(
            &mut sections,
            "findings",
            [json!({"id":"finding_late"})],
            &mut used,
            &mut evidence,
            "",
        )
        .unwrap();
        insert(
            &mut sections,
            "runs",
            [json!({"run_id":"run_late"})],
            &mut used,
            &mut evidence,
            "",
        )
        .unwrap();
        assert!(!evidence.source_complete);
        assert_eq!(sections["findings"].len(), 1);
        assert_eq!(sections["runs"].len(), 1);
        assert!(used < 3 * SECTION_BYTES);
    }
    #[test]
    fn query_is_applied_before_projection_budget_and_oversized_rows_are_omitted() {
        let mut sections = BTreeMap::new();
        let mut used = 0;
        let mut evidence = Evidence {
            source_complete: true,
            reasons: vec![],
            scanned_bytes: 0,
            scope: "captured_local_coverage",
        };
        insert(
            &mut sections,
            "findings",
            (0..700).map(|i| json!({"id":format!("finding_{i}"),"text":"x".repeat(8192)})),
            &mut used,
            &mut evidence,
            "finding_699",
        )
        .unwrap();
        assert_eq!(sections["findings"].len(), 1);
        insert(
            &mut sections,
            "files",
            [json!({"value":"x".repeat(70*1024)})],
            &mut used,
            &mut evidence,
            "",
        )
        .unwrap();
        assert!(sections["files"].is_empty());
        assert!(!evidence.source_complete);
    }
}
