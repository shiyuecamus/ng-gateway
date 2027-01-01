import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { configureReference } from '../verification/performance/archive/observer.mjs';
import { MonitorReader, monitorRequestId } from '../verification/performance/monitor-actor.mjs';
import { MonitorWindow, verifyMonitorExits } from './fixtures/monitor-window.mjs';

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

const registerTransfer = '6dc692e7-6e32-42bc-9bef-35b365660419';
const nextTransfer = 'ba8fdeb3-c107-4da6-ae6c-3337d9354a23';
const subscription = '229203a1-4113-4dbe-8e52-46b81d99172e';
const grant = {request_id:'reader', type:'subscribed', subscription_id:subscription, devices:[
  {device_id:42,channel_id:7,activation_generation:'901',matched:2,selected:2},
]};

function part(index, value = 13) {
  const header = {
    request_id: 'reader', subscription_id:subscription, transfer_id:registerTransfer,
    meta:{id:42,channel_id:7,device_name:'D'}, version:'9007199254740993', activation_generation:'901',
    totals:{telemetry:2,shared:0,client:0,server:0}, transfer:{kind:'snapshot'},last_update:null,
    part:index,offset:index,
  };
  return {type:'fragment',header,boundary:index===0?'more':'last',
    changes:[{slot:index,scope:'telemetry',op:'upsert',sample:{
      point_id:1+index,point_key:index===0?'slow-sink-register':'second',value,freshness:'current',
    }}]};
}

test('candidate reader does not promote staged, missed, mixed, stale or regressing transfers',()=>{
  for (const change of [
    m=>m.header.part++, m=>m.header.offset++, m=>m.header.version='9007199254740994',
    m=>m.header.transfer_id=nextTransfer, m=>m.header.request_id='old',
    m=>m.changes[0].slot=0,m=>m.header.activation_generation='902',m=>m.header.totals.telemetry=1,
  ]) {
    const reader=new MonitorReader('reader',7,42);
    reader.grant(grant);
    const first=reader.apply(part(0));
    assert.equal(first.receipt.state,'staged');
    assert.equal(first.value,null);
    const last=part(1);
    change(last);
    assert.throws(()=>reader.apply(last));
    assert.equal(reader.version,null);
  }
  const reader=new MonitorReader('reader',7,42);
  reader.grant(grant);
  reader.apply(part(0));
  const result=reader.apply(part(1));
  assert.equal(result.receipt.state,'applied');
  assert.equal(result.value,13);
  assert.equal(reader.version,'9007199254740993');
  assert.throws(()=>reader.apply(part(0,99)));
  const delta=part(0,15);
  delta.header.transfer_id=nextTransfer;
  delta.header.transfer={kind:'delta',base_version:reader.version};
  delta.header.totals.telemetry=1;
  delta.boundary='last';
  delta.header.version='9007199254740992';
  assert.throws(()=>reader.apply(delta));
  delta.header.version='9007199254740999';
  assert.equal(reader.apply(delta).value,15);
  assert.equal(reader.version,'9007199254740999');
});

const request = { request_id: 'foundation-61', device_ids: [101], channel_id: 7 };
const window = {
  type: 'subscribed',
  request_id: request.request_id,
  subscription_id: 'subscribed-window',
  devices: [{ activation_generation: '4', device_id: 101, channel_id: 7, selected: 100 }],
};
const slots = Array.from({ length: 100 }, (_, i) => i);

// Independent station schedule. The rejected write to [0,75) keeps the
// previous samples, changes freshness and is followed by a new source value.
function required(version, slot) {
  assert.ok(['4024', '4026', '4030'].includes(version));
  const affected = slot < 75;
  return {
    id: 101 + slot,
    key: 'p' + slot,
    type: 3,
    quality: 'good',
    freshness: affected && version === '4026' ? 'stale' : 'current',
    value: affected ? slot + (version === '4030' ? 1270 : 1016) : slot,
  };
}
function page(version, begin = 0, end = 100) {
  const changes = slots.slice(begin, end).map((slot) => ({
    op: 'upsert',
    scope: 'telemetry',
    slot,
    sample: {
      point_id: slot + 101,
      point_key: 'p' + slot,
      value_type: 3,
      source_quality: { validity: 'good' },
      freshness: version === '4026' && slot <= 74 ? 'stale' : 'current',
      value: (slot + (slot > 74 ? 0 : 127 * (version === '4030' ? 10 : 8))) % 32749,
    },
  }));
  return {
    type: 'fragment',
    changes,
    boundary: end === 100 ? 'last' : 'more',
    header: {
      meta: { id: 101, channel_id: 7 },
      request_id: request.request_id,
      subscription_id: window.subscription_id,
      version,
      transfer_id: 'transfer-' + version,
      activation_generation: '4',
      transfer: { kind: 'snapshot' },
      totals: { telemetry: 100, client: 0, shared: 0, server: 0 },
      part: begin === 0 ? 0 : 1,
      offset: begin,
    },
  };
}
function applyPage(reader, item) {
  reader.receive(item);
  return reader.acknowledge({
    part: item.header.part,
    transfer_id: item.header.transfer_id,
    state: item.boundary === 'more' ? 'staged' : 'applied',
  });
}

test('every selected point must cross the loss and recovery boundary even when slot zero agrees', () => {
  const healthy = new MonitorWindow(request, window, slots, required);
  // An earlier in-flight version is still legitimate before the loss receipt.
  assert.equal(applyPage(healthy, page('4024')), '4024');
  assert.equal(applyPage(healthy, page('4026')), '4026');
  assert.equal(applyPage(healthy, page('4030')), '4030');
  assert.equal(healthy.finish(), '4030');
  for (const [slot, patch] of [
    [1, { freshness: 'current' }],
    [74, { freshness: 'current' }],
    [1, { freshness: 'current', value: 28912 }],
    [76, { freshness: 'stale' }],
    [74, { freshness: 'stale', value: 80 }],
  ]) {
    const reader = new MonitorWindow(request, window, slots, required);
    applyPage(reader, page('4024'));
    const wrong = page('4026');
    Object.assign(wrong.changes[slot].sample, patch);
    assert.throws(() => applyPage(reader, wrong), new RegExp('Slot ' + slot + ' at 4026'));
    assert.throws(() => applyPage(reader, page('4030')));
    assert.throws(() => reader.finish());
  }
});

test('a partial page keeps its prior cursor and cannot hide an omitted stale row in a delta', () => {
  const reader = new MonitorWindow(request, window, slots, required);
  assert.equal(applyPage(reader, page('4024', 0, 40)), null);
  assert.equal(applyPage(reader, page('4024', 40)), '4024');
  assert.equal(applyPage(reader, page('4026', 0, 75)), '4024');
  assert.equal(applyPage(reader, page('4026', 75)), '4026');
  assert.throws(() => applyPage(reader, page('4024')));
  const missing = new MonitorWindow(request, window, slots, required);
  applyPage(missing, page('4024'));
  const delta = page('4026');
  delta.header.transfer = { kind: 'delta', base_version: '4024' };
  delta.changes = delta.changes.slice(0, 74);
  delta.header.totals.telemetry = 74;
  assert.throws(() => applyPage(missing, delta), /Slot 74 at 4026/);
  const unconfirmed = new MonitorWindow(request, window, slots, required);
  unconfirmed.receive(page('4024'));
  assert.throws(() => unconfirmed.finish());
  assert.throws(() => unconfirmed.acknowledge({ part: 0, transfer_id: 'other', state: 'applied' }));
  assert.throws(() => unconfirmed.finish());
});

test('wire request, activation, pending errors and transport retirement are separate obligations', () => {
  for (const replacement of [
    { request_id: 'foundation-60' },
    { activation_generation: '3' },
    { subscription_id: 'old' },
  ]) {
    const reader = new MonitorWindow(request, window, slots, required);
    const initial = page('4024');
    Object.assign(initial.header, replacement);
    assert.throws(() => reader.receive(initial));
    assert.throws(() => reader.finish());
  }
  const done = ['closed', '178', '61', '4', '7', '20', 'false', 'true'];
  const expired = ['closed', '179', '73', '5', '7', '1', 'true', 'true'];
  const check = (rows) => verifyMonitorExits(rows, ['61', '73'], ['73']);
  check([done, expired]);
  for (const field of [2, 6, 7]) {
    const altered = done.slice();
    altered[field] = field === 2 ? '60' : field === 6 ? 'true' : 'false';
    assert.throws(() => check([altered, expired]));
  }
  assert.throws(() => check([expired]));
  assert.throws(() => check([done, done, expired]));
});
