//! Read-only proof for one original group, while its unreaped leader is owned.
use std::time::{Duration, Instant};

/// Stronger than direct-child reap: the anchored original group was observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupObservation {
    /// Two complete stable snapshots contained only nonexecuting zombies.
    /// An empty group is terminal too. This does not cover escaped groups.
    Terminal { pgid: u32, members: usize },
    /// No whole-group terminal claim is justified.
    Unknown(GroupObservationFailure),
}

/// Stable reason codes for an unresolved group observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupObservationFailure {
    Unsupported,
    PermissionDenied,
    Unavailable,
    Malformed,
    DeadlineExceeded,
    AnchorLost,
    Incomplete,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Member {
    pid: u32,
    started: u64,
    terminal: bool,
}

/// Caller has observed this exact retained Child exit via waitid(WNOWAIT).
/// It must retain the unreaped anchor until this observation returns.
pub(super) async fn observe_exited_anchor(pgid: u32, deadline: Instant) -> GroupObservation {
    observe_with(pgid, deadline, snapshot).await
}

async fn observe_with(
    pgid: u32,
    deadline: Instant,
    mut read: impl FnMut(u32, Instant) -> Result<Vec<Member>, GroupObservationFailure>,
) -> GroupObservation {
    let mut previous = None;
    let mut unavailable = false;
    loop {
        if Instant::now() >= deadline {
            return GroupObservation::Unknown(if unavailable {
                GroupObservationFailure::Unavailable
            } else {
                GroupObservationFailure::DeadlineExceeded
            });
        }
        let mut members = match read(pgid, deadline) {
            Ok(value) => {
                unavailable = false;
                value
            }
            Err(GroupObservationFailure::Unavailable) => {
                // A killed member can disappear between list and pidinfo.
                // Retry a fresh complete snapshot within the same budget;
                // inability to observe remains Unknown if it persists.
                unavailable = true;
                previous = None;
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            Err(error) => return GroupObservation::Unknown(error),
        };
        if Instant::now() >= deadline {
            return GroupObservation::Unknown(GroupObservationFailure::DeadlineExceeded);
        }
        members.sort();
        if members.windows(2).any(|pair| pair[0].pid == pair[1].pid) {
            return GroupObservation::Unknown(GroupObservationFailure::Malformed);
        }
        if members.iter().all(|member| member.terminal) {
            if previous.as_ref() == Some(&members) {
                return GroupObservation::Terminal {
                    pgid,
                    members: members.len(),
                };
            }
            // A member could have forked after enumeration but before it was
            // observed as a zombie. A second identical terminal snapshot
            // rules out that omitted child; zombies cannot create new work.
            previous = Some(members);
        } else {
            previous = None;
        }
        tokio::time::sleep_until(
            (Instant::now() + Duration::from_millis(10))
                .min(deadline)
                .into(),
        )
        .await;
    }
}

#[cfg(target_os = "macos")]
fn snapshot(pgid: u32, deadline: Instant) -> Result<Vec<Member>, GroupObservationFailure> {
    use libproc::bsd_info::BSDInfo;
    use libproc::processes::{pids_by_type, ProcFilter};
    let pids = pids_by_type(ProcFilter::ByProgramGroup { pgrpid: pgid }).map_err(classify_error)?;
    // libproc's safe wrapper sizes its buffer then fills it. A full buffer
    // could have truncated a concurrently growing group; never call it proof.
    if pids.len() == pids.capacity() || pids.len() > 256 {
        return Err(GroupObservationFailure::Incomplete);
    }
    let mut members = Vec::with_capacity(pids.len());
    for pid in pids {
        if Instant::now() >= deadline {
            return Err(GroupObservationFailure::DeadlineExceeded);
        }
        let raw_pid = i32::try_from(pid).map_err(|_| GroupObservationFailure::Malformed)?;
        if raw_pid <= 1 {
            return Err(GroupObservationFailure::Malformed);
        }
        members.push(member_with_anchor(pid, pgid, || {
            let info = libproc::proc_pid::pidinfo::<BSDInfo>(raw_pid, 0)
                .map_err(|_| GroupObservationFailure::Unavailable)?;
            if info.pbi_pid != pid || info.pbi_pgid != pgid || !(1..=5).contains(&info.pbi_status) {
                return Err(GroupObservationFailure::Malformed);
            }
            let started = info
                .pbi_start_tvsec
                .checked_mul(1_000_000)
                .and_then(|seconds| seconds.checked_add(info.pbi_start_tvusec))
                .filter(|value| *value != 0)
                .ok_or(GroupObservationFailure::Malformed)?;
            Ok(Member {
                pid,
                started,
                // Darwin SZOMB = 5. Sleeping/stopped processes can resume.
                terminal: info.pbi_status == 5,
            })
        })?);
    }
    Ok(members)
}

#[cfg(any(target_os = "macos", test))]
fn member_with_anchor(
    pid: u32,
    anchor: u32,
    read: impl FnOnce() -> Result<Member, GroupObservationFailure>,
) -> Result<Member, GroupObservationFailure> {
    if pid == anchor {
        // Darwin lists the retained zombie anchor but BSDInfo returns ESRCH.
        // The actual Child and preceding waitid(EXITED|WNOWAIT) already prove
        // identity and exit. This exception applies to no other member.
        Ok(Member {
            pid,
            started: 0,
            terminal: true,
        })
    } else {
        read()
    }
}

#[cfg(target_os = "macos")]
fn classify_error(error: std::io::Error) -> GroupObservationFailure {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        GroupObservationFailure::PermissionDenied
    } else {
        GroupObservationFailure::Unavailable
    }
}

#[cfg(not(target_os = "macos"))]
fn snapshot(_: u32, _: Instant) -> Result<Vec<Member>, GroupObservationFailure> {
    // Linux has no equivalent exact-group enumeration API here. Do not scan
    // all /proc entries or infer a group's state from one child's exit.
    Err(GroupObservationFailure::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(pid: u32, terminal: bool) -> Member {
        Member {
            pid,
            started: 123,
            terminal,
        }
    }

    #[test]
    fn unavailable_bsd_info_is_bypassed_only_for_the_retained_exited_anchor() {
        let mut queried = false;
        let anchor = member_with_anchor(42, 42, || {
            queried = true;
            Err(GroupObservationFailure::Unavailable)
        })
        .unwrap();
        assert!(!queried, "known zombie BSDInfo must not be required");
        assert_eq!(
            anchor,
            Member {
                pid: 42,
                started: 0,
                terminal: true
            }
        );
        assert_eq!(
            member_with_anchor(43, 42, || Err(GroupObservationFailure::Unavailable)),
            Err(GroupObservationFailure::Unavailable)
        );
    }

    #[tokio::test]
    async fn stable_terminal_members_are_confirmed() {
        let result = observe_with(42, Instant::now() + Duration::from_secs(1), |_, _| {
            Ok(vec![member(42, true), member(43, true)])
        })
        .await;
        assert_eq!(
            result,
            GroupObservation::Terminal {
                pgid: 42,
                members: 2
            }
        );
    }

    #[tokio::test]
    async fn late_child_prevents_premature_terminal_receipt() {
        let mut reads = 0;
        let result = observe_with(42, Instant::now() + Duration::from_millis(40), |_, _| {
            reads += 1;
            Ok(if reads == 1 {
                vec![member(42, true)]
            } else {
                vec![member(42, true), member(43, false)]
            })
        })
        .await;
        assert_eq!(
            result,
            GroupObservation::Unknown(GroupObservationFailure::DeadlineExceeded)
        );
        assert!(reads >= 2);
    }

    #[tokio::test]
    async fn observation_failure_is_not_an_empty_group() {
        for reason in [
            GroupObservationFailure::PermissionDenied,
            GroupObservationFailure::Unavailable,
            GroupObservationFailure::Malformed,
            GroupObservationFailure::Unsupported,
            GroupObservationFailure::Incomplete,
        ] {
            let result = observe_with(42, Instant::now() + Duration::from_millis(40), |_, _| {
                Err(reason)
            })
            .await;
            assert_eq!(result, GroupObservation::Unknown(reason));
        }
    }
}
