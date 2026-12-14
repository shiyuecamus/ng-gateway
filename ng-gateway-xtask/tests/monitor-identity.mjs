import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { configureReference } from '../verification/performance/archive/observer.mjs';
import { monitorRequestId } from '../verification/performance/monitor-actor.mjs';

const path = new URL('../verification/performance/workloads.json', import.meta.url);
const observers = JSON.parse(readFileSync(path, 'utf8')).baseline_reference.observer_sources;

test('the archived readers and retained snapshot receive their exact protocol IDs', () => {
  for (const scope of ['websocket', 'snapshot']) {
    const object = observers[scope];
    assert.match(object, /^[0-9a-f]{40}$/);
    const source = execFileSync('git', ['--no-replace-objects', 'cat-file', 'blob', object], { encoding: 'utf8' });
    const [, prefix] = source.match(/strip_prefix\("([^"]+)"\)/);
    assert.equal(monitorRequestId('baseline', 0), prefix + '0');
    assert.equal(monitorRequestId('baseline', 127), prefix + '127');
    if (scope === 'snapshot') {
      assert.ok(source.includes('request_id == "' + monitorRequestId('baseline', 0) + '"'));
    }
    assert.notEqual(monitorRequestId('candidate', 0), prefix + '0');
  }
});

test('current labels select both real observers and no unknown role can fall through', () => {
  for (const name of ['observation.rs', 'snapshot_observation.rs']) {
    const file = new URL('../../ng-gateway-web/src/' + name, import.meta.url);
    const [, prefix] = readFileSync(file, 'utf8').match(/strip_prefix\("([^"]+)"\)/);
    assert.equal(monitorRequestId('candidate', 0), prefix + '0');
  }
  for (const n of [-1, 0.5, 128, NaN]) assert.throws(() => monitorRequestId('candidate', n));
  assert.throws(() => monitorRequestId('reference', 0));
});

test('the reference environment and schema are derived from pinned observers', () => {
  const contract = JSON.parse(readFileSync(new URL('./archive/observer-protocol.json', path), 'utf8'));
  const {zero_rules: ingress, ...patches} = observers;
  assert.equal(ingress, 'ng-gateway-core/src/performance_observer.rs');
  const source = [...new Set(Object.values(patches))].map((object) => {
    assert.match(object, /^[0-9a-f]{40}$/);
    return execFileSync('git', ['--no-replace-objects', 'cat-file', 'blob', object], { encoding: 'utf8' });
  });
  source.push(readFileSync(new URL('./archive/ingress-observer.patch', path), 'utf8'));
  const names = new Set(source.flatMap(text => text.match(/NG_[A-Z0-9_]+/g) ?? []));
  assert.deepEqual(new Set(Object.values(contract.signals)), names);
  assert.ok(source.some(text => text.includes(contract.preparation_schema)));
  for (const [key, original] of Object.entries(contract.signals)) {
    const env = { [key]: 'trace' };
    configureReference(env);
    assert.deepEqual(env, { [original]: 'trace' });
  }
  assert.throws(() => configureReference({ NG_MEASURE_UNKNOWN: 'trace' }));
});
