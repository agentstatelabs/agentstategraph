// Scoped handles (DESIGN.md Plan F t-012).
'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');

const { AgentStateGraph, ScopedRepository, PolicyStore } = require('..');

function team(asg, name) {
  const handle = asg.scoped({ agent_id: `agent/${name}`, principal: `human/${name}`, namespace: name });
  handle.call('init');
  return handle;
}

test('a handle writes in its namespace as its caller', () => {
  const asg = new AgentStateGraph();
  const a = team(asg, 'team-a');
  const commit = a.set('/x', { error: 'a value, not a failure' }, 'write');
  assert.ok(commit.length > 0);
  assert.deepEqual(a.get('/x'), { error: 'a value, not a failure' });
  const [latest] = a.call('log', { limit: 1 });
  assert.equal(latest.agent_id, 'agent/team-a');
  assert.equal(latest.principal, 'human/team-a');

  const b = team(asg, 'team-b');
  assert.throws(() => b.get('/x'));
  a.delete('/x', 'remove');
});

test('failures carry their code', () => {
  const asg = new AgentStateGraph();
  const handle = asg.scoped({ agent_id: 'agent/x' });
  assert.throws(() => handle.call('no.such'), /^Error: invalid_operation: /);
  assert.throws(() => asg.scoped({ agent_id: 'a', namespace: 'not valid!' }));
  assert.ok(ScopedRepository.operations().includes('spec.create'));
});

test('the context comes back', () => {
  const asg = new AgentStateGraph();
  const handle = asg.scoped({ agent_id: 'agent/x', groups: ['team-a'], attributes: { clearanceLevel: 3 } });
  const context = handle.call('context');
  assert.deepEqual(context.groups, ['team-a']);
  assert.deepEqual(context.attributes, { clearanceLevel: 3 });
  assert.equal(context.namespace, 'default');
});

// Guarded repositories: checked handles.

const TEAM_A_CEDAR =
  'permit(principal in Group::"team-a", action in [Action::"read", Action::"write"], resource) ' +
  'when { context.situation.namespace == "team-a" };';

function cedarPolicy() {
  return {
    path: 'scoped/team-a', version: 1, situation: 'scoped calls',
    situation_selector: { kind: 'always' },
    allow: [], deny: [], require_approval: [], triggers: [], required_fields: [],
    severity: 'low', proposed_by: 'nodetest',
    proposed_at: '2026-01-01T00:00:00Z', active_from: '2026-01-01T00:00:00Z',
    external_evaluator: { kind: 'cedar', source: { kind: 'inline', body: TEAM_A_CEDAR } },
  };
}

test('an own-namespace handle cannot read across', () => {
  const asg = new AgentStateGraph();
  const a = team(asg, 'team-a');
  const commit = a.set('/x', 1, 'write');
  // A plain handle may read another namespace's commit by id.
  assert.equal(team(asg, 'team-b').get('/x', commit), 1);

  const guarded = asg.guarded({ authorizer: 'own_namespace' });
  assert.equal(guarded.authorizer, 'own_namespace');
  const b = guarded.scoped({ agent_id: 'agent/team-b', namespace: 'team-b' });
  b.set('/y', 2, 'write');
  assert.throws(() => b.get('/x', commit), /^Error: commit_not_found: /);
  assert.equal(b.call('commit.get', { id: commit }), null);
  assert.throws(() => guarded.auditDrain(), /^Error: invalid_operation: /);
});

test('a policy handle follows stored Cedar policies and is audited', () => {
  const asg = new AgentStateGraph();
  team(asg, 'team-a');
  const store = new PolicyStore(asg, '/policies', 'host');
  store.propose('main', cedarPolicy());
  store.ratify('main', 'scoped/team-a', 'human/root', 'for the test');

  const guarded = asg.guarded({ authorizer: 'policy', audit: true });
  const member = guarded.scoped({ agent_id: 'agent/alice', namespace: 'team-a', groups: ['team-a'] });
  const outsider = guarded.scoped({ agent_id: 'agent/mallory', namespace: 'team-a', groups: ['team-b'] });
  assert.ok(member.set('/x', 1, 'write'));
  assert.throws(() => outsider.set('/x', 2, 'write'), /^Error: denied: /);

  const drained = guarded.auditDrain();
  assert.deepEqual(
    drained.events.map((e) => [e.context.agent_id, e.operation, e.outcome.kind]),
    [
      ['agent/alice', 'set_json', 'allowed'],
      ['agent/alice', 'set_json', 'succeeded'],
      ['agent/mallory', 'set_json', 'denied'],
    ],
  );
  assert.equal(drained.dropped, 0);
  assert.deepEqual(guarded.auditDrain().events, []);
});

test('guard options are checked', () => {
  const asg = new AgentStateGraph();
  assert.throws(() => asg.guarded({}), /authorizer/);
  assert.throws(() => asg.guarded({ authorizer: 'own_namespace', audti: true }), /unknown guard option/);
});
