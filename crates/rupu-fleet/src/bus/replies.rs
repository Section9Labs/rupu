use crate::{
    address, Address, BusError, Delivery, DirectRoute, FleetError, LogLine, Member, MessageActor,
    MessageKind, Roster,
};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) fn invalid_reply() -> BusError {
    FleetError::Refused(
        "reply_to must reference a direct message this run has seen from the selected recipient"
            .into(),
    )
}

pub(super) fn run_actor(address: &str, member: &Member) -> Option<MessageActor> {
    (!member.run_id.is_empty()).then(|| MessageActor {
        address: address.into(),
        run_id: Some(member.run_id.clone()),
        execution_id: member.work_execution_id.clone(),
    })
}

fn actor(roster: &Roster, address: &str) -> Option<MessageActor> {
    if address == address::OPERATOR {
        return Some(MessageActor {
            address: address.into(),
            run_id: None,
            execution_id: None,
        });
    }
    let participant = roster.get(address).filter(|p| p.live)?;
    run_actor(address, &participant.member)
}

/// Capture the actual endpoints at enqueue. A legacy inbox, broadcast, missed
/// target or superseded producer cannot establish a direct run-to-run link.
pub(super) fn direct_route(
    kind: MessageKind,
    to: &Address,
    from: &str,
    member: Option<&Member>,
    roster: &Roster,
    delivery: &Delivery,
) -> Option<DirectRoute> {
    if !matches!(kind, MessageKind::Direct | MessageKind::Operator)
        || matches!(to, Address::Broadcast)
        || !delivery.undelivered.is_empty()
    {
        return None;
    }
    let [recipient] = delivery.resolved.as_slice() else {
        return None;
    };
    let sender = actor(roster, from)?;
    if from != address::OPERATOR
        && member.and_then(|m| run_actor(from, m)).as_ref() != Some(&sender)
    {
        return None;
    }
    Some(DirectRoute {
        sender,
        recipient: actor(roster, recipient)?,
    })
}

/// Read a fixed prefix of the append-only log before taking the send lock.
/// Only matching records are decoded. Most text is never allocated beyond
/// a reused line buffer, and a successful lookup stops at the Seen receipt.
pub(super) fn seen_route(path: &Path, id: &str, max_bytes: u64) -> Result<DirectRoute, BusError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|_| invalid_reply())?;
    let meta = file.metadata().map_err(|_| invalid_reply())?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > max_bytes {
        return Err(invalid_reply());
    }
    let size = meta.len();
    let mut reader = BufReader::new(file.take(size));
    let mut line = String::new();
    let mut route = None;
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|_| invalid_reply())? == 0 || !line.ends_with('\n') {
            break;
        }
        if !line.contains(id) {
            continue;
        }
        match serde_json::from_str::<LogLine>(&line) {
            Ok(LogLine::Msg(msg)) if msg.id == id => {
                route = msg.direct_route;
            }
            Ok(LogLine::Seen {
                id: seen,
                by,
                actor: Some(actor),
                ..
            }) if seen == id
                && by == actor.address
                && route.as_ref().is_some_and(|r| r.recipient == actor) =>
            {
                return route.ok_or_else(invalid_reply);
            }
            _ => {}
        }
    }
    Err(invalid_reply())
}
