//! Legacy event selection grants read authority only after the ordinary anchored
//! owner/prologue verification. The expected child is never a filesystem path.
use super::*;

pub(super) fn child(
    capture: &Captured,
    root: &str,
    selector: &Selector,
    event: &Value,
    cancel: &tokio_util::sync::CancellationToken,
) -> ApiResult<String> {
    let child = selector
        .expected_child_run_id
        .as_deref()
        .ok_or_else(|| ApiError::bad_request("expected child required"))?;
    super::super::super::runs::validate_id(child)?;
    if selector.section != "events"
        || selector.parent.is_some()
        || selector.step_id.is_some()
        || event["run_id"] != root
        || child == root
        || !matches!(
            event["type"].as_str(),
            Some("unit_started" | "step_working")
        )
        || event
            .get("index")
            .is_some_and(|v| !v.is_null() && v.as_u64().is_none())
        || event
            .get("agent_run_id")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(child))
        || remote(event)
    {
        return Err(ApiError::conflict(
            "legacy member selector identity differs",
        ));
    }
    let step = string(event, "step_id", 1024)?;
    let path = string(event, "transcript_path", 4096)?;
    let unit = event["index"].as_u64();
    let sub = event["sub_id"].as_str().filter(|v| !v.is_empty());
    let mut units: std::collections::BTreeSet<u64> = unit.into_iter().collect();
    let mut branches: std::collections::BTreeSet<String> =
        sub.into_iter().map(str::to_owned).collect();
    // A truncated or malformed attribution log may hide a remote/conflicting
    // claim. Do not promote such a capture to this weaker legacy proof.
    let start = Instant::now();
    for (section, rows) in capture.sections.iter().filter(|(name, _)| {
        matches!(
            name.as_str(),
            "events" | "attempts" | "checkpoints" | "results"
        ) || name.starts_with("items/")
    }) {
        let items = section.strip_prefix("items/");
        let evidence = &capture.header["sections"][if items.is_some() {
            "results"
        } else {
            section.as_str()
        }];
        if evidence["state"] == "missing" {
            continue;
        }
        if evidence["complete"] != true
            || ["malformed_rows", "partial_rows", "oversized_rows"]
                .iter()
                .any(|key| evidence[*key].as_u64() != Some(0))
        {
            return Err(ApiError::not_available(
                "legacy transcript attribution capture incomplete",
            ));
        }
        let (parent_step, parent_remote) = if let Some(parent) = items {
            let position = capture
                .result_records
                .get(parent)
                .ok_or_else(|| ApiError::conflict("legacy aggregate parent unavailable"))?;
            let row: Value = serde_json::from_slice(&capture.sections["results"][*position])
                .expect("captured JSON");
            (
                Some(string(&row["value"], "step_id", 1024)?),
                remote(&row["value"]),
            )
        } else {
            (None, false)
        };
        for bytes in rows {
            check_cancel(cancel)?;
            if start.elapsed() > super::super::WORK_DEADLINE {
                return Err(ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "legacy member attribution deadline exceeded".into(),
                ));
            }
            let row: Value = serde_json::from_slice(bytes).expect("captured JSON");
            if row["state"] != "available" {
                return Err(ApiError::not_available(
                    "legacy transcript attribution row unavailable",
                ));
            }
            let value = &row["value"];
            let other_step = value["step_id"].as_str().or(parent_step.as_deref());
            let other_path = value["transcript_path"].as_str();
            let other_child = if section == "attempts" {
                value["agent_run_id"].as_str()
            } else if section == "checkpoints" || section == "results" || items.is_some() {
                value["run_id"].as_str()
            } else {
                value["agent_run_id"].as_str()
            };
            let recorded_unit = value.get(
                if section == "attempts" || value.get("unit_index").is_some() {
                    "unit_index"
                } else {
                    "index"
                },
            );
            let recorded_sub = value.get("sub_id");
            let same_source = other_child == Some(child) || other_path == Some(path.as_str());
            if same_source
                && (recorded_unit.is_some_and(|v| !v.is_null() && v.as_u64().is_none())
                    || unit
                        .zip(recorded_unit.and_then(Value::as_u64))
                        .is_some_and(|(a, b)| a != b)
                    || recorded_sub.is_some_and(|v| !v.is_null() && v.as_str().is_none())
                    || sub
                        .zip(
                            recorded_sub
                                .and_then(Value::as_str)
                                .filter(|v| !v.is_empty()),
                        )
                        .is_some_and(|(a, b)| a != b))
            {
                return Err(ApiError::conflict(
                    "legacy member unit or branch attribution conflicts",
                ));
            }
            if same_source {
                if let Some(unit) = recorded_unit.and_then(Value::as_u64) {
                    units.insert(unit);
                }
                if let Some(sub) = recorded_sub
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    branches.insert(sub.to_owned());
                }
                if units.len() > 1 || branches.len() > 1 {
                    return Err(ApiError::conflict(
                        "legacy member recorded identities disagree",
                    ));
                }
            }
            let step_placement = section == "events"
                && value["type"] == "step_started"
                && value["run_id"] == root
                && other_step == Some(step.as_str());
            let same_unit = other_step == Some(step.as_str())
                && unit
                    .zip(recorded_unit.and_then(Value::as_u64))
                    .is_some_and(|(a, b)| a == b)
                && other_child.is_none_or(str::is_empty)
                && other_path.is_none_or(str::is_empty);
            if (step_placement || same_source || same_unit) && (remote(value) || parent_remote) {
                return Err(ApiError::conflict("legacy member records remote execution"));
            }
            // Separate retry runs may use the same unit; they must not supply
            // the selected run's identity or redirect its exact recorded path.
            if other_child == Some(child)
                && (other_step != Some(step.as_str()) || other_path != Some(path.as_str()))
                || other_path == Some(path.as_str()) && other_child.is_some_and(|id| id != child)
                || other_path == Some(path.as_str()) && other_step != Some(step.as_str())
            {
                return Err(ApiError::conflict("legacy member attribution conflicts"));
            }
        }
    }
    Ok(child.to_owned())
}
