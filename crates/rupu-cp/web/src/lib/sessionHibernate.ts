// When the session detail offers Hibernate (`POST /api/sessions/:id/hibernate`).
//
// Hibernate releases an idle session's worker process and cancels nothing:
// the session stays idle and its next send starts a fresh worker. The server
// refuses it (409) while a turn runs or turns are queued, for an `ask`-mode
// session (its next worker would need a fresh approval handoff), while a
// compaction runs, and for an archived session; it is local-only (501 with
// `?host=`). The button shows only when none of those is known to hold —
// queued turns aren't on the DTO, so a 409 for them is still shown inline.

import type { SessionSummary } from './api';
import { isSessionActive } from './sessionPoll';

export type HibernateCandidate = Pick<
  SessionSummary,
  'status' | 'scope' | 'active_run_id' | 'permission_mode'
> & { compacting?: boolean };

/** True when Hibernate makes sense for `session`: a local, active (not
 *  archived), idle session with no turn in flight, not compacting, and not in
 *  `ask` mode. */
export function canHibernate(session: HibernateCandidate, remote: boolean): boolean {
  if (remote) return false;
  if (session.scope === 'archived') return false;
  if (session.compacting === true) return false;
  if (isSessionActive(session)) return false;
  if (typeof session.status !== 'string' || session.status.toLowerCase() !== 'idle') return false;
  return session.permission_mode !== 'ask';
}
