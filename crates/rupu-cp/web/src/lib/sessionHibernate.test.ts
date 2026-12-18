import { describe, expect, it } from 'vitest';
import { canHibernate, type HibernateCandidate } from './sessionHibernate';

const IDLE: HibernateCandidate = { status: 'idle', scope: 'active', active_run_id: null, permission_mode: 'bypass' };

describe('canHibernate', () => {
  it('offers it for a local, active, idle session', () => {
    expect(canHibernate(IDLE, false)).toBe(true);
    // An older server sends no permission mode: offer it, the server decides.
    expect(canHibernate({ ...IDLE, permission_mode: undefined }, false)).toBe(true);
  });

  it.each<[string, HibernateCandidate, boolean]>([
    ['remote', IDLE, true],
    ['archived', { ...IDLE, scope: 'archived' }, false],
    ['compacting', { ...IDLE, compacting: true }, false],
    ['running', { ...IDLE, status: 'running' }, false],
    ['a turn in flight', { ...IDLE, active_run_id: 'run_1' }, false],
    ['stopped', { ...IDLE, status: 'stopped' }, false],
    ['failed', { ...IDLE, status: 'failed' }, false],
    ['ask mode', { ...IDLE, permission_mode: 'ask' }, false],
    ['a non-string status', { ...IDLE, status: { idle: true } }, false],
  ])('hides it when %s', (_, session, remote) => {
    expect(canHibernate(session, remote)).toBe(false);
  });
});
