import assert from 'node:assert/strict';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { isIP } from 'node:net';
import { join } from 'node:path';
import Ajv2020 from 'ajv/dist/2020.js';
import { compile } from 'json-schema-to-typescript';

const [resource, schemaDir, outputDir, declarationDir] = process.argv.slice(2);
const rootName = new Map([
  ['lifecycle', 'Lifecycle'],
  ['role', 'Role'], ['user', 'User'], ['app-sub', 'AppSub'], ['point', 'Point'],
  ['device', 'Device'], ['driver', 'Driver'], ['plugin', 'Plugin'], ['action', 'Action'],
  ['action-create', 'ActionCreate'], ['action-update','ActionUpdate'], ['action-detail','ActionDetail'], ['action-list','ActionList'],
  ['channel', 'Channel'], ['app', 'App'], ['control-history', 'ControlHistory'],
  ['app-sub-create', 'AppSubCreate'], ['app-sub-update', 'AppSubUpdate'], ['app-delete', 'AppDelete'],
  ['app-queue-change', 'AppQueueChange'],
  ['auth-login', 'AuthLogin'], ['auth-password', 'AuthPassword'], ['auth-ticket', 'AuthTicket'], ['auth-profile', 'AuthProfile'],
  ['certificate', 'CertificatePreview'],
  ['device-directory', 'DeviceDirectory'], ['device-create', 'DeviceCreate'], ['device-detail', 'DeviceDetail'], ['device-list', 'DeviceList'],
  ['device-update', 'DeviceUpdate'], ['point-update', 'PointUpdate'],
  ['point-create', 'PointCreate'], ['point-detail', 'PointDetail'], ['point-list', 'PointList'],
  ['channel-update', 'ChannelUpdate'], ['channel-create', 'ChannelCreate'], ['channel-detail','ChannelDetail'], ['channel-list','ChannelList'],
  ['control-detail', 'ControlDetail'], ['control-cancel', 'ControlCancel'],
  ['control-reconcile', 'ControlReconcile'],
  ['system-logs', 'SystemLogs'], ['system-log-cleanup', 'SystemLogCleanup'],
  ['system-log-download', 'SystemLogDownload'],
  ['ws-monitor', 'WsMonitor'], ['ws-metrics', 'WsMetrics'], ['network', 'Network'],
  ['commissioning-operation', 'CommissioningOperation'], ['engineering-commit', 'EngineeringCommit'],
  ['engineering-mapping', 'EngineeringMapping'],
  ['engineering-publication', 'EngineeringPublication'],
  ['control-submit','ControlSubmit'],
  ['commissioning-options', 'CommissioningOptions'],
  ['commissioning-create', 'CommissioningCreate'],
  ['commissioning-list', 'CommissioningList'],
  ['commissioning-draft', 'CommissioningDraft'],
  ['commissioning-update', 'CommissioningUpdate'],
  ['commissioning-workbook', 'CommissioningWorkbook'],
  ['commissioning-comparison', 'CommissioningComparison'],
  ['commissioning-inventory', 'CommissioningInventory'],
  ['commissioning-versions', 'CommissioningVersions'],
  ['commissioning-edit', 'CommissioningEdit'],
  ['commissioning-source', 'CommissioningSource'],
  ['commissioning-entries', 'CommissioningEntries'],
  ['commissioning-select', 'CommissioningSelect'],
  ['commissioning-start', 'CommissioningStart'],
  ['commissioning-review', 'CommissioningReview'],
  ['commissioning-change', 'CommissioningChange'],
  ['commissioning-grant', 'CommissioningGrant'],
  ['commissioning-access', 'CommissioningAccess'],
  ['commissioning-recheck', 'CommissioningRecheck'],
  ['commissioning-verification', 'CommissioningVerification'],
  ['commissioning-inspect', 'CommissioningInspect'],
  ['engineering-contract', 'EngineeringContract'],
  ['engineering-worksheet', 'EngineeringWorksheet'],
  ['engineering-preview', 'EngineeringPreview'], ['engineering-browse', 'EngineeringBrowse'], ['engineering-compare', 'EngineeringCompare'],
]).get(resource);
assert.ok(rootName && schemaDir && outputDir, 'Resource, schema and output directories are required');
const isArtifact = resource === 'driver' || resource === 'plugin';
const isChannelRead = ['channel-detail', 'channel-list'].includes(resource);
const isActionAccess = ['action-create', 'action-update', 'action-detail', 'action-list'].includes(resource);
const isDeviceAccess = ['device-create', 'device-detail', 'device-list'].includes(resource);
const isPointAccess = ['point-create', 'point-detail', 'point-list'].includes(resource);
const isIdentity = ['auth-login', 'auth-password', 'auth-ticket', 'auth-profile'].includes(resource);
const isCertificate = resource === 'certificate';
const isTopologyUpdate = ['channel-update', 'device-update', 'point-update'].includes(resource);
const isControl = ['control-detail', 'control-cancel', 'control-reconcile'].includes(resource);
const isLogging = ['system-logs', 'system-log-cleanup', 'system-log-download'].includes(resource);
const isMonitor = resource === 'ws-monitor';
const isMetrics = resource === 'ws-metrics';
const isNetwork = resource === 'network';
const isEngineeringPublication = [
  'engineering-mapping', 'engineering-publication', 'engineering-contract', 'engineering-worksheet',
].includes(resource);
const isEngineeringCompare = resource === 'engineering-compare';
const isEngineeringBrowse = resource === 'engineering-browse';
const commissionedInputs=new Map([
  ['commissioning-edit',{"request_id":"00000000-0000-0000-0000-000000000027","expected":"1@9007199254740993"}],
  ['commissioning-versions',{"head":"9007199254740993","before":"42"}],
  ['commissioning-inventory',{"expected_draft_rev":"9007199254740993","source_id":"00000000-0000-0000-0000-000000000027","device_ref":"rtu"}],
  ['commissioning-comparison',{"draft_rev":"9007199254740993","category":"changed","preview_id":"00000000-0000-0000-0000-000000000027"}],
  ['commissioning-workbook',{"expected_draft_rev":"9007199254740993","label":"Plant 2"}],
  ['commissioning-options',null],
  ['commissioning-create',{"request_id":"00000000-0000-0000-0000-000000000027","protocol":"opcua","devices":[]}],
  ['commissioning-list',{"scope":"editable"}],
  ['commissioning-draft',"00000000-0000-0000-0000-000000000027"],
  ['commissioning-update',{"expected_draft_rev":"9007199254740993","channel":null,"devices":[]}],
  ['commissioning-source',{"expected_draft_rev":"9007199254740993","label":"site","asset_digest":"0505050505050505050505050505050505050505050505050505050505050505"}],
  ['commissioning-entries',{"draft_rev":"9007199254740993","source_id":"00000000-0000-0000-0000-000000000027","count":64,"purpose":"point"}],
  ['commissioning-select',{"expected_draft_rev":"9007199254740993","source_id":"00000000-0000-0000-0000-000000000027","filter":{"purpose":"point"},"intent":"add","choice":{"device_ref":"A","offset":0,"unit":null,"negate":false}}],
  ['commissioning-start',{"expected_draft_rev":"9007199254740993","mode":"observe","duration_secs":15}],
  ['commissioning-review',{"expected_draft_rev":"9007199254740993"}],
  ['commissioning-change',{"draft_id":"00000000-0000-0000-0000-000000000027","draft_rev":"9007199254740993","change_id":"00000000-0000-0000-0000-000000000027","preview_id":"00000000-0000-0000-0000-000000000027","preview_digest":"1212121212121212121212121212121212121212121212121212121212121212","confirmed_reconnect_channels":[1]}],
  ['commissioning-grant',{"channel_id":1,"device_id":2,"operation":"point_write","target_id":17,"expected_digest":"1010101010101010101010101010101010101010101010101010101010101010","applications":[],"feedback":[],"reason":"Lab withdrawal"}],
  ['commissioning-access',{"channel_id":1,"device_id":2,"operation":"point_write","target_id":17}],
  ['commissioning-recheck',{"channel_id":1,"revision":"9007199254740993","points":[10,11],"applications":[3]}],
  ['commissioning-verification',{"point_id":17,"app_id":3,"limit":1}],
  ['commissioning-inspect',{"check_id":"00000000-0000-0000-0000-000000000027","delivery_id":"00000000-0000-0000-0000-000000000027","app_id":3,"point_id":17}],
  ['control-submit',{operation:'point_write',target_id:3,expected_channel_id:1,expected_device_id:2,expected_configuration_revision:'9007199254740993',input:false,idempotency_key:'operator-intent'}],
]);
const isCommissioning=commissionedInputs.has(resource);
const isEngineeringAsset = [
  'commissioning-operation', 'engineering-commit', 'engineering-preview',
].includes(resource);
const isBinaryResponse = resource === 'system-log-download';
const isMutation = resource === 'device-directory' || isChannelRead || isActionAccess || resource === 'channel-create' || isDeviceAccess || isPointAccess || isIdentity || isTopologyUpdate || ['app-sub-create', 'app-sub-update', 'app-delete', 'app-queue-change'].includes(resource);
const uiRoot = process.cwd();
const requireUi = createRequire(join(uiRoot, 'package.json'));
const { ESLint } = requireUi('eslint');
const lint = new ESLint({ cwd: uiRoot, fix: true });

const json = async (file) => JSON.parse(await readFile(join(schemaDir, file), 'utf8'));
const input = await json('input.schema.json');
const output = isBinaryResponse ? null : await json('output.schema.json');
const response = isBinaryResponse ? null : await json('response.json');
assert.equal(input.$schema, 'https://json-schema.org/draft/2020-12/schema');
if (output) assert.equal(output.$schema, input.$schema);

const validator = new Ajv2020({ strict: true, allErrors: true });
for (const [name, min, max] of [
  ['uint8', 0, 255],
  ['uint16', 0, 65_535],
  ['int16', -32_768, 32_767],
  ['int32', -2_147_483_648, 2_147_483_647],
  ['uint32', 0, 4_294_967_295],
]) {
  validator.addFormat(name, {
    type: 'number',
    validate: (value) => Number.isInteger(value) && value >= min && value <= max,
  });
}
validator.addFormat('double', { type: 'number', validate: Number.isFinite });
validator.addFormat('int64', { type: 'number', validate: Number.isSafeInteger });
validator.addFormat('uint64', { type: 'number', validate: (value) => Number.isSafeInteger(value) && value >= 0 });
validator.addFormat('uint', { type: 'number', validate: (value) => Number.isSafeInteger(value) && value >= 0 });
validator.addFormat('gateway-uint64-decimal', {
  type: 'string',
  validate: (text) => /^(0|[1-9][0-9]{0,19})$/.test(text) && BigInt(text) <= 18_446_744_073_709_551_615n,
});
validator.addFormat('gateway-int64-decimal', {
  type: 'string',
  validate: (text) => /^(0|-?[1-9][0-9]{0,18})$/.test(text) &&
    BigInt(text) >= -9_223_372_036_854_775_808n && BigInt(text) <= 9_223_372_036_854_775_807n,
});
if (isCertificate || resource === 'engineering-commit') {
  validator.addFormat('binary', { type: 'string', validate: (sample) => sample.length > 0 });
  validator.addKeyword({ keyword: 'tsType', schemaType: 'string' });
}
if (isMonitor) {
  validator.addFormat('gateway-int128-decimal', {
    type: 'string',
    validate: (text) => /^(0|-?[1-9][0-9]{0,38})$/.test(text) &&
      BigInt(text) >= -(1n << 127n) && BigInt(text) < (1n << 127n),
  });
}
if (isNetwork) {
  validator.addFormat('ip', {
    type: 'string',
    validate: (text) => !text.includes('%') && isIP(text) !== 0,
  });
}
const validateInput = validator.compile(input);
const validateOutput = output ? validator.compile(output) : null;

if(isCommissioning){
  const body=commissionedInputs.get(resource);
  assert.ok(validateInput(body),JSON.stringify(validateInput.errors));
  assert.ok(validateOutput(response),JSON.stringify(validateOutput.errors));
  assert.equal(validateInput({...body,principal:'forged'}),false);
  assert.equal(validateOutput({...response,asserted_success:true}),false);
  for(const name of ['draft_rev','expected_draft_rev','revision','expected_configuration_revision']){
    if(body?.[name]!==undefined)assert.equal(validateInput({...body,[name]:9007199254740992}),false);
    if(response?.[name]!==undefined)assert.equal(validateOutput({...response,[name]:9007199254740992}),false);
  }
  if (resource === 'commissioning-review' || resource === 'commissioning-edit') {
    checkPublicationSpace();
  }
  if (resource === 'commissioning-options') {
    const capacity = response.capacity;
    assert.equal(capacity.publication_ceiling, '807200');
    assert.equal(capacity.onboarding_available, '888832');
    assert.equal(capacity.edit_available, '901408');
    for (const publication_ceiling of [undefined, null, 807200, false]) {
      assert.equal(validateOutput({ ...response, capacity: { ...capacity, publication_ceiling } }), false);
    }
  }
  if (resource === 'commissioning-entries') {
    const row = response.entries[0];
    const original = row.sample;
    assert.deepEqual(original, {
      acquisition: { kind: 'iec104', cause: 20, originator: 3, negative: false },
      value: false, value_present: true, origin: null, source_time: null,
      quality: { validity: 'questionable', test: false, raw: { protocol: 'iec104-siq', bytes: [16], bit_len: 8 } },
      received_ms: '1788991234567',
    });
    const accept = (fields) => validateOutput({ ...response, entries: [{ ...row, sample: { ...original, ...fields } }] });
    const monitored = {
      kind: 'opcua_subscription', requested_sampling_ms: 75, requested_publishing_ms: 250,
      requested_queue_size: 4, revised_sampling_ms: 250.125,
      revised_publishing_ms: 250, revised_queue_size: 1, discard_oldest: false,
    };
    for (const acquisition of [monitored, ...['opcua_read', 'mms_read', 'mms_report', 'goose'].map((kind) => ({ kind }))]) {
      assert.ok(accept({ acquisition, quality: null, value: null, value_present: false }), JSON.stringify(validateOutput.errors));
    }
    for (const fields of [
      { quality: '{"validity":"good"}' }, { quality: { ...original.quality, validity: 'accepted' } },
      { received_ms: 1788991234567 }, { acquisition: { ...original.acquisition, cause: 84 } },
      { acquisition: { ...monitored, revised_sampling_ms: -1 } },
      { acquisition: { ...monitored, revised_queue_size: 0 } },
      { acquisition: { ...monitored, revised_queue_size: undefined } },
      { acquisition: { kind: 'mms_report', revised_queue_size: 4 } },
      { acquisition: { kind: 'acknowledged' } },
    ]) assert.equal(accept(fields), false);
  }
  if(resource==='commissioning-change'){
    assert.equal(response.channels[0].state,'failed');
    assert.equal(response.channels[0].applied,'1');
    assert.equal(response.channels[0].target_revision,'9007199254740993');
    assert.equal(validateInput({proposal:{},preview_digest:'00'.repeat(32)}),false);
  }
  if(resource==='control-submit'){
    assert.ok(validateInput({...body,operation:'action',input:{}}));
    assert.equal(validateInput({...body,operation:'debug'}),false);
    assert.equal(validateInput({...body,input:undefined}),false);
  }
} else if (resource === 'device-directory') {
  for (const valid of [{}, { after_id: 7, page_size: 500 }, { channel_id: 4, page_size: 1 }]) {
    assert.ok(validateInput(valid), JSON.stringify(validateInput.errors));
  }
  for (const invalid of [{ channelId: 4 }, { afterId: 7 }, { page_size: 0 }, { page_size: 501 }]) {
    assert.equal(validateInput(invalid), false);
  }
  assert.ok(validateOutput(response));
  assert.ok(validateOutput({ records: [], next_after_id: null }));
  assert.equal(validateOutput([{ id: 4, name: 'Channel', devices: [] }]), false);
  assert.equal(validateOutput({ ...response, records: [{ ...response.records[0], devices: [] }] }), false);
} else if (isChannelRead) {
  if (resource === 'channel-detail') {
    assert.ok(validateInput({ id: 4 }));
    assert.equal(validateInput({channel_id: 4}),false);
    assert.ok(validateOutput(response),JSON.stringify(validateOutput.errors));
    assert.equal(validateOutput({ ...response, canActivate: true }), false);
    for (const field of ['collection_type', 'report_type', 'status']) {
      assert.equal(validateOutput({ ...response, [field]: 2 }), false);
    }
  } else {
    assert.ok(validateInput({sort_by:'name',sort_order:'asc'}));
    assert.equal(validateInput({sortOrder:'desc'}),false);
    assert.ok(validateOutput(response),JSON.stringify(validateOutput.errors));
    assert.ok(validateOutput([]));
    assert.equal(validateOutput([{...response[0],driverId:1}]),false);
  }
} else if (isActionAccess) {
  checkActionAccess();
} else if (resource === 'channel-create') {
  const config = { name: 'Remote', driver_id: 3, collection_type: 1, period: 400, report_type: 0, connection_policy: { connect_timeout_ms: '500' }, driver_config: { wireByteOrder: 1 } };
  for (const body of [config, { ...config, status: 0 }, { ...config, status: 1 }, Object.values(config), [...Object.values(config), 1]]) {
    assert.ok(validateInput(body), JSON.stringify(validateInput.errors));
  }
  for (const body of [{ ...config, status: -1 }, { ...config, status: 2 }, { ...config, status: null }, { ...config, can_activate: true }, { ...config, driverId: 3 }, { ...config, connection_policy: { connect_timeout_ms: 500 } }]) {
    assert.equal(validateInput(body), false, JSON.stringify(body));
  }
  checkEditReview();
} else if (isDeviceAccess) {
  checkDeviceAccess();
} else if (isPointAccess) {
  checkPointAccess();
} else if (isIdentity) {
  checkIdentity();
} else if (isCertificate) {
  checkCertificate();
} else if (isMonitor) {
  checkMonitor();
} else if (isMetrics) {
  checkMetrics();
} else if (isNetwork) {
  checkNetwork();
} else if (isEngineeringPublication) {
  checkEngineeringPublication();
} else if (isEngineeringCompare) {
  checkEngineeringCompare();
} else if (isEngineeringBrowse) {
  checkEngineeringBrowse();
} else if (isEngineeringAsset) {
  checkEngineeringAsset();
} else if (isControl) {
  checkControl();
} else if (isLogging) {
  checkLogging();
} else if (isTopologyUpdate) {
  checkTopologyUpdate();
} else if (resource === 'lifecycle') {
  assert.ok(validateInput(null) && !validateInput({}));
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.equal(response.previous_run.outcome, 'unconfirmed');
  assert.equal(response.driver_model_bytes_used, '3072');
  assert.equal(response.driver_model_bytes_limit, '7168');
  assert.equal(validateOutput({ ...response, driver_model_bytes_used: 3072 }), false);
  const { driver_model_bytes_limit: limit, ...withoutModelLimit } = response;
  assert.equal(limit, '7168');
  assert.equal(validateOutput(withoutModelLimit), false);
  assert.equal(response.previous_run.forwarding.publication_wakes, '18446744073709551615');
  assert.equal(validateOutput({ ...response, channels: 2 }), false);
  assert.equal(validateOutput({ ...response, runId: response.run_id }), false);
} else if (resource === 'app-sub-create') {
  const create = { app_id: 17, all_devices: false, device_ids: [9, 3], priority: -7 };
  assert.ok(validateInput(create), JSON.stringify(validateInput.errors));
  assert.ok(validateInput({ app_id: 17, all_devices: true, priority: 0 }));
  for (const wrong of ['appId', 'allDevices', 'deviceIds']) {
    assert.equal(validateInput({ ...create, [wrong]: 0 }), false, wrong);
  }
  assert.ok(validateOutput(response) && response === true);
} else if (resource === 'app-sub-update') {
  checkSubscriptionUpdate();
} else if (resource === 'app-delete') {
  checkAppDelete();
} else if (resource === 'app-queue-change') {
  checkAppQueueChange();
} else if (resource === 'control-history') {
  checkHistory();
} else {
  checkNumberedPage();
}

function checkCertificate() {
  for (const request of [{ file: 'DER part' }, { certificate: 'PEM part' }]) {
    assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
  }
  for (const request of [{}, { file: '' }, { file: null }, { file: 'DER', extra: 'PEM' }]) {
    assert.equal(validateInput(request), false, JSON.stringify(request));
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  const { der_base64, ...otherFields } = response;
  assert.equal(validateOutput({ ...otherFields, derBase64: der_base64 }), false);
  assert.equal(validateOutput({ ...response, ip_addresses: '192.0.2.7' }), false);
}

function checkReceipts() {
  const receipt = { transfer_id: 'abc92931-8682-4426-8b06-1c036713e635', part: 1, state: 'staged' };
  const ack = { type: 'ack', sequence: '18446744073709551615', receipts: [receipt] };
  assert.ok(validateInput(ack), JSON.stringify(validateInput.errors));
  assert.ok(validateInput({ ...ack, receipts: [{ ...receipt, state: 'applied' }] }));
  for (const invalid of [
    { type: 'ack', sequence: '1' }, { ...ack, sequence: '01' },
    { ...ack, sequence: '18446744073709551616' }, { ...ack, sequence: 1 },
    { ...ack, receipts: [{ ...receipt, state: 'received' }] },
    { ...ack, receipts: [{ ...receipt, part: -1 }] },
  ]) assert.equal(validateInput(invalid), false);
}

function checkMonitor() {
  checkReceipts();
  const select = { type: 'subscribe', request_id: 'device', device_ids: [7] };
  assert.equal(validateInput(select), false);
  for (const selection of [
    { kind: 'all' }, { kind: 'points', point_ids: [9, 10] },
    { kind: 'page', offset: 0, limit: 20, scope: 'shared', query: '温度' },
  ]) assert.ok(validateInput({ ...select, selection }), JSON.stringify(validateInput.errors));
  assert.ok(validateInput({ type: 'unsubscribe', request_id: 'device' }));
  assert.equal(validateInput({ type: 'subscribe', requestId: 'old', deviceIds: [7] }), false);
  assert.equal(validateInput({ type: 'unsubscribe', request_id: 'device', principal: 1 }), false);
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.ok(validateOutput({
    type: 'subscribed', request_id: 'device', subscription_id: response.header.subscription_id,
    devices: [{device_id: 7, channel_id: 3, activation_generation: '1', matched: 2, selected: 2}],
  }));
  assert.equal(validateOutput({ type: 'subscribed', request_id: 'device', device_ids: [7] }), false);
  assert.equal(validateOutput({ type: 'subscribed', requestId: 'device', deviceIds: [7] }), false);
  const stopped = {
    type: 'device_error', request_id: 'device', subscription_id: response.header.subscription_id,
    device_id: 7, activation_generation: '1', code: 'item_too_large',
  };
  for (const code of ['item_too_large', 'transfer_limit', 'transfer_expired', 'coverage_gap']) {
    assert.ok(validateOutput({ ...stopped, code }), JSON.stringify(validateOutput.errors));
  }
  for (const invalid of [{device_id: undefined}, {code:'applied'}, {subscription_id: undefined}, {part:0}]) {
    assert.equal(validateOutput({ ...stopped, ...invalid }), false);
  }
  const sample = response.changes[0].sample;
  assert.equal(sample.origin.config_epoch, '18446744073709551615');
  assert.equal(sample.value, '9223372036854775807');
  assert.equal(sample.source_quality.raw.bit_len, 4);
  assert.equal(sample.time_quality.clock_failure, true);
  assert.equal(response.changes[1].sample.value.ieee754_bits, '7fc00001');
  const frame = (point) => ({ ...response, changes: [{...response.changes[0], sample: point}] });
  assert.equal(validateOutput(frame({ ...sample, value: 9_007_199_254_740_992 })), false);
  assert.equal(validateOutput(frame({ ...sample, sourceQuality: sample.source_quality })), false);
  assert.equal(validateOutput(frame({
    ...sample, origin: { ...sample.origin, session_epoch: '18446744073709551616' },
  })), false);
  assert.ok(validateOutput(frame({ ...sample, value_type: 14, value: '170141183460469231731687303715884105727' })));
  assert.equal(validateOutput(frame({
    ...sample, value_type: 14, value: '170141183460469231731687303715884105728',
  })), false);
  const delta = {
    ...response,
    header: { ...response.header, transfer: {kind:'delta',base_version:'10'}, version:'12' },
    changes: [{op: 'remove', scope:'telemetry', slot:0, point_id: 9, point_key:'clock'}],
  };
  assert.ok(validateOutput(delta), JSON.stringify(validateOutput.errors));
  for (const invalid of [
    { ...delta, header: { ...delta.header, version: 12 } },
    { ...delta, header: { ...delta.header, transfer:{kind:'delta',base_version:'18446744073709551616'} } },
    { ...delta, boundary:'done' }, { ...delta, unexpected:true }, { ...delta, type:'delta' },
  ]) assert.equal(validateOutput(invalid), false);
}

function checkMetrics() {
  checkReceipts();
  assert.ok(validateInput({ type: 'subscribe', request_id: 'metrics', scope: 'global' }));
  assert.ok(validateInput({
    type: 'subscribe', request_id: 'app', scope: 'app', id: 8, interval_ms: '18446744073709551615',
  }));
  assert.ok(validateInput({ type: 'unsubscribe', request_id: 'clear' }));
  for (const invalid of [
    { type: 'subscribe', requestId: 'legacy', scope: 'global' },
    { type: 'subscribe', request_id: 'metrics', scope: 'global', interval_ms: 1000 },
    { type: 'subscribe', request_id: 'metrics', scope: 'global', interval_ms: '18446744073709551616' },
    { type: 'subscribe', request_id: 'metrics', scope: 'global', authority: 1 },
  ]) {
    assert.equal(validateInput(invalid), false, JSON.stringify(invalid));
  }
  const [global, channel, app, device] = response.snapshots;
  assert.deepEqual(response.snapshots.map((frame) => frame.scope), ['global', 'channel', 'app', 'device']);
  const declarationView = validator.compile(metricsDeclarationSchema(output));
  for (const check of [validateOutput, declarationView]) {
    for (const frame of [response.ack, ...response.snapshots]) {
      assert.ok(check(frame), JSON.stringify(check.errors));
    }
    for (const invalid of [
      { type: 'subscribed', requestId: 'legacy', scope: null, id: null },
      { ...global, ts: 1000 },
      { ...channel, scope: 'device' },
      { ...app, requestId: app.request_id },
    ]) {
      assert.equal(check(invalid), false, JSON.stringify(invalid));
    }
  }
  for (const snapshot of response.snapshots) {
    assert.equal(snapshot.ts, '-9223372036854775808');
  }
  assert.equal(global.data.metrics.total_collections, '18446744073709551615');
  assert.equal(global.data.metrics.network_bytes_sent, '9007199254740993');
  assert.equal(app.data.connection_state.attempt, '18446744073709551615');
  assert.equal(device.data.rows[0].collect_success_total, '18446744073709551615');
}

function metricsDeclarationSchema(schema) {
  // Distribute the flattened Serde scope over the common envelope. The declaration
  // compiler cannot express draft 2020-12 unevaluatedProperties on an intersection.
  const [acknowledgment, snapshot] = schema.oneOf;
  const { oneOf: scopes, unevaluatedProperties, ...header } = snapshot;
  assert.equal(acknowledgment.properties.type.const, 'subscribed');
  assert.equal(header.properties.type.const, 'snapshot');
  assert.equal(unevaluatedProperties, false);
  return {
    ...schema,
    oneOf: [
      acknowledgment,
      ...scopes.map((scope) => {
        assert.equal(scope.type, header.type);
        assert.ok(Object.keys(scope.properties).every((field) => !(field in header.properties)));
        return {
          ...header,
          additionalProperties: false,
          properties: { ...header.properties, ...scope.properties },
          required: [...header.required, ...scope.required],
        };
      }),
    ],
  };
}

function checkNetwork() {
  const leaf = (name) => validator.compile({
    $schema: input.$schema,
    $defs: input.$defs,
    $ref: `#/$defs/${name}`,
  });
  const staticIp = { method: 'static', ip_address: '192.0.2.20', prefix_length: 24 };
  for (const [name, accepted, retired] of [
    [
      'ConfigureInterfaceRequest',
      [{ ip_config: staticIp }, [staticIp]],
      [{ ipConfig: staticIp }, { ip_config: { method: 'disabled', dns: [] } },
       { ip_config: { ...staticIp, ip_address: 'not-an-address' } },
       { ip_config: { ...staticIp, ip_address: 'fe80::1%test0' } }],
    ],
    [
      'WifiConnectRequest',
      [{ ssid: 'test', interface_name: 'test0' }, ['test', null, null, null, null, null]],
      [{ ssid: 'test', interfaceName: 'test0' }, ['test']],
    ],
    [
      'WifiDisconnectRequest',
      [{ disable_autoconnect: true }, [null], ['test0', true]],
      [{ disableAutoconnect: true }, []],
    ],
    [
      'ConfigureApRequest',
      [{ country_code: 'US' }, [null, null, null, 'US', null]],
      [{ countryCode: 'US' }, [null]],
    ],
  ]) {
    const validate = leaf(name);
    for (const value of accepted) {
      assert.ok(validate(value), JSON.stringify(validate.errors));
    }
    for (const value of retired) {
      assert.equal(validate(value), false, JSON.stringify(value));
    }
  }
  for (const value of Object.values(response)) {
    assert.ok(validateOutput(value), JSON.stringify(validateOutput.errors));
  }
  assert.equal(response.detail.rx_packets, '18446744073709551615');
  assert.equal(response.interfaces[0].tx_bytes, '9007199254740993');
  assert.equal(response.station.connected_secs, '18446744073709551615');
  assert.equal(response.profile[0].last_connected, '9007199254740993');
  assert.equal(validateOutput({ ...response.detail, rx_packets: 9007199254740992 }), false);
  assert.equal(validateOutput([{ ...response.profile[0], password: 'unexpected' }]), false);
  assert.equal(validateOutput({ ...response.capabilities, apMode: 'unavailable' }), false);
}

function checkEngineeringPublication() {
  const digest = '02'.repeat(32);
  const field = { domain: 'IEDLD0', logical_node: 'CSWI1', path: [{ name: 'Pos', indices: [] }] };
  const policy = {
    expected_control_model: 2, origin_category: 3, origin_identifier_hex: '01',
    synchronism_check: false, interlocking_check: true, test: false,
    sbo_class: 'operate_once', selection_timeout_ms: '18446744073709551615',
  };
  const mapping = {
    server: 0, access_point: 'AP1',
    points: [{ name: 'Position', key: 'position', type: 1, purpose: { kind: 'control', target: field, policy } }],
    reports: [],
  };
  const contract = {
    domains: ['IEDLD0'], documents: [], parts: [], substitution: [],
  };
  const channel = {
    name: 'Meter', driver_id: 3, status: 0, period: null, report_type: 0,
    connection_policy: { read_timeout_ms: '18446744073709551615' },
    connection_config: { protocol: 'mms', transport: { kind: 'tcp', host: '127.0.0.1', port: 102 } },
  };
  const acquisition = { protocol: 'mms', mapping, contract };
  const target = { kind: 'extend', channel_id: 9, base_revision: '9223372036854775807' };
  const proposal = { target, channel, acquisition };
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  if (resource === 'engineering-worksheet') {
    assert.ok(validateInput({ origin: 'draft' }));
    assert.ok(validateInput({ origin: 'installed' }));
    assert.equal(validateInput({ origin: 'active' }), false);
    assert.equal(validateInput({ origin: 'draft', caller_id: 8 }), false);
    assert.equal(response.acquisition.mapping.points[0].purpose.policy.selection_timeout_ms, '18446744073709551615');
    const corrupted = structuredClone(response);
    corrupted.acquisition.mapping.points[0].purpose.policy.selection_timeout_ms = 1000;
    assert.equal(validateOutput(corrupted), false);
  } else if (resource === 'engineering-contract') {
    assert.ok(validateInput({ channel_id: 9 }));
    assert.equal(validateInput({ channelId: 9 }), false);
    assert.ok(validateOutput(null));
    assert.equal(response.contract.substitution[0].objects[0].path[0].indices[0], 0);
  } else if (resource === 'engineering-mapping') {
    assert.ok(validateInput(mapping), JSON.stringify(validateInput.errors));
    assert.ok(validateInput([0, 'AP1', mapping.points, []]), JSON.stringify(validateInput.errors));
    assert.equal(validateInput({ ...mapping, accessPoint: 'AP1' }), false);
    const invalid = structuredClone(mapping);
    invalid.points[0].purpose.policy.selection_timeout_ms = 1000;
    assert.equal(validateInput(invalid), false);
    assert.equal(response.points[0].device_index, 0);
  } else {
    assert.ok(validateInput(proposal), JSON.stringify(validateInput.errors));
    assert.ok(validateInput([target, channel, acquisition]), JSON.stringify(validateInput.errors));
    assert.equal(validateInput({ ...proposal, target: { kind: 'create', channel_id: 9 } }), false);
    assert.equal(validateInput({ ...proposal, target: { ...target, base_revision: '9223372036854775808' } }), false);
    assert.equal(validateInput({ ...proposal, channel: { ...channel, connectionPolicy: {} } }), false);
    assert.equal(response.current_configuration.desired_revision, target.base_revision);
    assert.deepEqual(response.point_ids, [null]);
  }
}

function checkEngineeringCompare() {
  const declaration = { digest: 'a0'.repeat(32), server: 0 };
  const observation = { digest: 'b1'.repeat(32), server: 1 };
  const domains = ['MeterLD0'];
  const statuses = ['declared_only', 'unknown'];
  const request = { declaration, observation, domains, statuses, offset: 0, limit: 3 };
  assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
  assert.ok(validateInput([[declaration.digest, 0], [observation.digest, 1], domains, statuses, 0, 3]));
  for (const bad of [
    { ...request, statuses: ['declaredOnly'] },
    { ...request, declaration: { ...declaration, digest: 'A0'.repeat(32) } },
    { ...request, domains: ['Meter/LD0'] },
    { ...request, audit: {} },
  ]) {
    assert.equal(validateInput(bad), false);
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.equal(response.observation.source.configuration_epoch, '9007199254740993');
  assert.equal(response.total_facts, 7);
  assert.equal(response.findings[0].status, 'declared_only');
  assert.equal(validateOutput({
    ...response,
    findings: [{ ...response.findings[0], status: 'declaredOnly' }],
  }), false);
}

function checkEngineeringBrowse() {
  const location = {
    kind: 'data', server: 0, domain: 'MeterLD0', logical_node: 'GGIO1',
    path: [{ name: 'Sample', indices: [0] }],
  };
  assert.ok(validateInput({ location, limit: 1, offset: 0 }));
  assert.ok(validateInput([location, 0, 1]));
  assert.ok(validateInput([{ ...location, path: [['Sample', [0]]] }, 0, 1]));
  for (const changed of [
    { ...location, kind: 'accessPoints' },
    { ...location, logical_node: undefined, logicalNode: 'GGIO1' },
    { ...location, path: [{ name: 'Sample', indices: Array(65).fill(0) }] },
  ]) {
    assert.equal(validateInput({ location: changed, offset: 0, limit: 1 }), false);
  }
  for (const view of response) assert.ok(validateOutput(view), JSON.stringify(validateOutput.errors));
  const first = response[0].nodes[0];
  const { child_count, ...node } = first;
  assert.equal(validateOutput({ ...response[0], nodes: [{ ...node, childCount: child_count }] }), false);
  assert.equal(first.declaration.projections[0].component_count, 600);
  const access = response[1].nodes[0].declaration.variable.alternate_access;
  assert.equal(access.entries[0].selection.kind, 'index_range');
  assert.equal(access.entries[0].nested.entries[0].selection.kind, 'component');
}

function checkEngineeringAsset() {
  if (resource === 'engineering-commit') {
    assert.ok(validateInput({ file: 'original' }));
    for (const input of [{}, { name: 'original' }, { file: null }, { file: 'original', profile: '2007B4' }]) {
      assert.equal(validateInput(input), false);
    }
    for (const value of response) {
      assert.ok(validateOutput(value), JSON.stringify(validateOutput.errors));
      assert.equal(value.size_bytes, '18446744073709551615');
    }
    assert.deepEqual(response[0].source, { kind: 'document' });
    assert.equal(response[1].source.encoding, 'utf16_le');
    assert.equal(response[2].source.identity.namespace_type, 'basic');
    assert.equal(validateOutput({ ...response[0], source: { kind: 'document', profile: '2007B4' } }), false);
    return;
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  if (resource === 'engineering-preview') {
    assert.ok(validateInput({}));
    assert.ok(validateInput({ offset: 0, limit: 16 }));
    assert.equal(validateInput({ offset: -1 }), false);
    assert.equal(validateInput({ offset: 0, serverId: 1 }), false);
    assert.equal(response.servers[0].ied_name, 'Meter');
    assert.equal(response.asset.size_bytes, '18446744073709551615');
    assert.equal(validateOutput({ ...response, totalServers: response.total_servers }), false);
    return;
  }

  const body = { draft_id: '00000000-0000-0000-0000-000000000007', expected_draft_rev:'7', operation:'mms', domains:['IEDLD0'] };
  assert.ok(validateInput(body), JSON.stringify(validateInput.errors));
  assert.ok(validateInput([body.draft_id, '7', 'mms', null, null, null, ['IEDLD0']]));
  for (const invalid of [
    { channel_id: 3, configuration_revision: '1', domains: ['IEDLD0'] },
    { ...body, expected_draft_rev: 1 },
    { ...body, domains: ['IED/LD0'] },
    { ...body, domains: [] },
    { ...body, domains: Array.from({length: 257}, () => 'IEDLD0') },
    { ...body, observed: {} },
    { ...body, request: {} },
  ]) assert.equal(validateInput(invalid), false);
  assert.equal(response.generation,'9007199254740993');
  assert.equal(response.mms, true);
  assert.equal(validateOutput({...response, draft_rev:8}),false);
  assert.equal(validateOutput({...response, configuration_revision:'1'}),false);
}

function checkLogging() {
  if (isBinaryResponse) {
    assert.ok(validateInput({ files: ['test.log.1'] }));
    assert.ok(validateInput([['test.log.1']]));
    assert.equal(validateInput({ files: null }), false);
    assert.equal(validateInput({ files: [], directory: '/another' }), false);
    return;
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  if (resource === 'system-logs') {
    assert.ok(validateInput(null));
    assert.equal(validateInput({}), false);
    const [file] = response.files;
    assert.equal(validateOutput({ files: [{ ...file, size: 9007199254740992 }] }), false);
    assert.equal(validateOutput({ files: [{ ...file, modified_at: '9223372036854775808' }] }), false);
    return;
  }
  assert.ok(validateInput({}));
  assert.ok(validateInput({ dry_run: true }));
  assert.ok(validateInput([true]));
  assert.equal(validateInput({ dryRun: true }), false);
  assert.equal(validateInput({ dry_run: null }), false);
  const { protected_active, ...withoutProtected } = response;
  assert.ok(Array.isArray(protected_active));
  assert.ok(validateOutput(withoutProtected));
  assert.equal(validateOutput({ ...response, freed_bytes: 9007199254740992 }), false);
  assert.equal(validateOutput({ ...response, protected_active: true }), false);
  assert.equal(validateOutput({ ...response, protected_active: [] }), false);
}

function checkControl() {
  const fingerprint = 'a'.repeat(64);
  const isDetail = resource === 'control-detail';
  const isCancel = resource === 'control-cancel';
  const canonical = isCancel
    ? { idempotency_key: 'intent', expected_fingerprint: fingerprint, reason: 'Maintenance' }
    : { expected_fingerprint: fingerprint, reason: 'Maintenance', evidence: null };
  const accepted = isDetail ? ['550e8400-e29b-41d4-a716-446655440000']
    : [canonical, Object.values(canonical)];
  const rejected = isDetail ? ['malformed', { id: '550e8400-e29b-41d4-a716-446655440000' }]
    : [{ ...canonical, expectedFingerprint: fingerprint }, { ...canonical, principal: 'user:7' },
      { ...canonical, expected_fingerprint: null }, Object.values(canonical).slice(0, -1)];
  for (const request of accepted) {
    assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
  }
  for (const request of rejected) {
    assert.equal(validateInput(request), false, JSON.stringify(request));
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  const operation = isDetail ? response.operation : response;
  const snapshot = operation.target_snapshot;
  const valid = (target_snapshot) => {
    const candidate = { ...operation, target_snapshot };
    return validateOutput(isDetail ? { ...response, operation: candidate } : candidate);
  };
  const { resolution } = snapshot;
  const { target } = resolution;
  assert.equal(target.kind, 'point');
  assert.equal(target.input.logical.value, '00abff');
  for (const invalid of [null, {}, { ...snapshot, format: 'legacy' }, { pointId: 5 },
    { ...snapshot, resolution: { ...resolution, deviceId: 0 } },
    { ...snapshot, resolution: { ...resolution, association: { configEpoch: '1', sessionEpoch: '0' } } },
  ]) assert.equal(valid(invalid), false);
  for (const invalid of [{ ...target, kind: 'other' }, { ...target, input: { ...target.input, actionId: 7 } },
    ...['f', 'Ab', '0xab', 'ab ', 'gg', 12].map(value =>
      ({ ...target, input: { ...target.input, logical: { dataType: 12, value } } })),
  ]) assert.equal(valid({ ...snapshot, resolution: { ...resolution, target: invalid } }), false);
  const invalid = { ...operation, authority_binding_revision: 9007199254740992 };
  assert.equal(validateOutput(isDetail ? { ...response, operation: invalid } : invalid), false);
  const retired = { ...operation, operationId: operation.operation_id };
  delete retired.operation_id;
  assert.equal(validateOutput(isDetail ? { ...response, operation: retired } : retired), false);
  if (isDetail) {
    assert.ok(validateOutput({ ...response, current_observation: null }));
    const { current_observation: observation } = response;
    assert.equal(validateOutput({ ...response, current_observation: {
      ...observation, origin: { ...observation.origin, config_epoch: 7 },
    } }), false);
  }
}

function checkTopologyUpdate() {
  const channel = { id: 7, name: 'line', driver_id: 3, collection_type: 0, period: null,
    report_type: 0, connection_policy: {}, driver_config: { connection: { kind: 'tcp' } },
    retained_driver_fields: [] };
  const device = { id: 7, channel_id: 3, device_name: 'line', device_type: 'demo' };
  const point = { id: 7, device_id: 3, name: 'Temperature', key: 'temp', type: 1,
    data_type: 14, access_mode: 0, transform_negate: false, driver_config: { register: 4 } };
  const cases = {
    'channel-update': {
      accepted: [channel, { ...channel, connection_policy: { read_timeout_ms: '9007199254740993',
        backoff: { max_attempts: 0, max_elapsed_time_ms: '18446744073709551615' } } },
        { ...channel, retained_driver_fields: ['reportSources','limits'] },
        [7, 'line', 3, 1, 20, 0, [], {}, []]],
      rejected: [{ ...channel, retained_driver_fields: undefined }, { ...channel, retained_driver_fields: [0] },
        [7, 'line', 3, 1, 20, 0, [], {}], { ...channel, period: undefined }, { ...channel, status: 0 }, { ...channel, collection_type: 2 },
        { ...channel, connection_policy: { read_timeout_ms: 12 } },
        { ...channel, connection_policy: { read_timeout_ms: '18446744073709551616' } },
        { ...channel, connection_policy: { read_timeout_ms: null } },
        { ...channel, connection_policy: { readTimeoutMs: '12' } }],
    },
    'device-update': {
    accepted: [device, { ...device, driver_config: null }, { ...device, driver_config: { address: 4 } },
      [7, 3, 'line', 'demo'], [7, 3, 'line', 'demo', null]],
    rejected: [{ ...device, status: 1 }, { ...device, device_type: null }, { ...device, channel_id: '3' },
      { ...device, driverConfig: null },
      [7, 3, 'line'], [7, 3, 'line', 'demo', 1, null]],
    },
    'point-update': {
    accepted: [point, { ...point, unit: null, min_value: -12.5, transform_scale: 0 },
      [7, 3, 'Temperature', 'temp', 1, 14, 0, null, null, null, null, null, null, false, { register: 4 }]],
    rejected: [{ ...point, type: 2 }, { ...point, access_mode: 3 }, { ...point, data_type: 15 },
      { ...point, transform_negate: null }, { ...point, minValue: 3 }, { ...point, driver_config: undefined }],
    },
  };
  const { accepted, rejected } = cases[resource];
  for (const request of accepted) {
    assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
  }
  for (const request of rejected) {
    assert.equal(validateInput(request), false, JSON.stringify(request));
  }
  checkEditReview();
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.equal(validateOutput('true'), false);
}

function draftSevenTuples(schema) {
  if (Array.isArray(schema)) return schema.map(draftSevenTuples);
  if (schema === null || typeof schema !== 'object') return schema;
  const { prefixItems, items, ...other } = schema;
  const values = prefixItems ? { ...other, items: prefixItems, additionalItems: items } : schema;
  return Object.fromEntries(Object.entries(values).map(([key, value]) => [key, draftSevenTuples(value)]));
}

function checkActionAccess() {
  const input = { name: 'Value', key: 'v', data_type: 5, required: true, default_value: null, max_value: null, min_value: -2.5, transform_data_type: 10, transform_scale: 0.5, transform_offset: 2, transform_negate: false, driver_config: { nativeRegister: 5 } };
  const action = { device_id: 3, name: 'Set', command: 'set', inputs: [input],target:{kind:'parameters'} };
  const record = { id: 7, ...action };
  if (resource === 'action-create' || resource === 'action-update') {
    const body = resource === 'action-create' ? action : record;
    assert.ok(validateInput(body), JSON.stringify(validateInput.errors));
    assert.ok(validateInput(Object.values(body)), JSON.stringify(validateInput.errors));
    assert.equal(validateInput({...body,target:undefined}),false);
    assert.equal(validateInput({...body,target:{kind:'opcua_method'}}),false);
    assert.ok(validateInput({ ...body, inputs: [{ name: 'Value', key: 'v', data_type: 5, required: true, driver_config: {} }] }), JSON.stringify(validateInput.errors));
    assert.equal(validateInput({ ...body, deviceId: 3 }), false);
    assert.equal(validateInput({ ...body, inputs: [{ ...input, driverConfig: {} }] }), false);
    assert.equal(validateInput({ ...body, inputs: [{ ...input, data_type: 15 }] }), false);
    checkEditReview();
  } else if (resource === 'action-detail') {
    assert.ok(validateInput({ id: 7 }));
    assert.equal(validateInput({ id: 7, action_id: 7 }), false);
    assert.ok(validateOutput(record), JSON.stringify(validateOutput.errors));
    assert.equal(validateOutput({ ...record, deviceId: 3 }), false);
  } else {
    assert.ok(validateInput({ sort_by: 'name', sort_order: 'asc' }));
    assert.equal(validateInput({ sortOrder: 'desc' }), false);
    assert.ok(validateOutput([record]), JSON.stringify(validateOutput.errors));
    assert.ok(validateOutput([]));
    assert.equal(validateOutput([{ ...record, inputs: [{ ...input, maxValue: 3 }] }]), false);
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
}

function checkDeviceAccess() {
  const device = { channel_id: 21, device_name: 'Meter', device_type: 'native', driver_config: { slaveId: 3 } };
  if (resource === 'device-create') {
    for (const sample of [device, Object.values(device), { ...device, driver_config: null }]) {
      assert.ok(validateInput(sample), JSON.stringify(validateInput.errors));
    }
    for (const sample of [{ ...device, id: 1 }, { ...device, deviceName: 'misspelled' }, { ...device, status: 0 }]) {
      assert.equal(validateInput(sample), false);
    }
    checkEditReview();
  } else {
    const row = { id: 4, status: 0, ...device };
    if (resource === 'device-detail') {
      assert.ok(validateInput({ id: 4 }));
      assert.equal(validateInput({ deviceId: 4 }), false);
      assert.ok(validateOutput(row), JSON.stringify(validateOutput.errors));
      assert.equal(validateOutput({ ...row, driverConfig: {} }), false);
    } else {
      assert.ok(validateInput({ sort_by: 'device_name', sort_order: 'asc' }));
      assert.equal(validateInput({ sortOrder: 'desc' }), false);
      assert.ok(validateOutput([row]), JSON.stringify(validateOutput.errors));
      assert.ok(validateOutput([]));
      assert.equal(validateOutput([{ ...row, deviceName: 'obsolete' }]), false);
    }
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
}

function checkPointAccess() {
  const point = {
    device_id: 21, name: 'Temperature', key: 'temp', type: 1, data_type: 5, access_mode: 2,
    unit: 'C', min_value: -12.5, max_value: 99.75, transform_data_type: 10,
    transform_scale: 0.25, transform_offset: 3.5, transform_negate: true,
    driver_config: { nativeAddress: 132 },
  };
  if (resource === 'point-create') {
    for (const sample of [point, Object.values(point)]) assert.ok(validateInput(sample), JSON.stringify(validateInput.errors));
    for (const sample of [{ ...point, minValue: 4 }, { ...point, id: 1 }, { ...point, data_type: 15 }, { ...point, type: 2 }]) {
      assert.equal(validateInput(sample), false);
    }
    checkEditReview();
    assert.ok(validateOutput(response));
    return;
  }
  const record = { id: 7, ...point };
  if (resource === 'point-detail') {
    assert.ok(validateInput({ id: 7 }));
    assert.equal(validateInput({ id: 7, point_id: 7 }), false);
    assert.ok(validateOutput(record), JSON.stringify(validateOutput.errors));
    assert.equal(validateOutput({ ...record, minValue: 4 }), false);
  } else {
    assert.ok(validateInput(null));
    assert.ok(validateOutput([record]), JSON.stringify(validateOutput.errors));
    assert.ok(validateOutput([]));
    assert.equal(validateOutput([{ ...record, driverConfig: {} }]), false);
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
}

function checkIdentity() {
  const id = 'a9cc24da-96dc-4bfa-94b4-66cc27e59c1b';
  const cases = {
    'auth-login': {
      accepted: [{ request_id: id }, { request_id: '{' + id + '}', username: null }, ['URN:UUID:' + id, 'example', null]],
      rejected: [{}, { requestId: id }, { request_id: 'invalid' }, { request_id: id, role: 'admin' }, [id, 'example']],
      invalidResponse: { ...response, mustChangePassword: false },
    },
    'auth-password': {
      accepted: [{ old_password: 'old', new_password: 'new' }, ['old', 'new']],
      rejected: [{ oldPassword: 'old', new_password: 'new' }, { old_password: 'old', newPassword: 'new' }, { old_password: 'old' }, ['old'], ['old', null]],
      invalidResponse: 'true',
    },
    'auth-ticket': {
      accepted: [{ endpoint: 'metrics' }, { endpoint: 'monitor' }, ['metrics']],
      rejected: [{ endpoint: 'logs' }, { endpoint: 'metrics', origin: 'elsewhere' }, ['metrics', 'monitor']],
      invalidResponse: { ...response, ticketProtocol: 'obsolete' },
    },
    'auth-profile': {
      accepted: [null], rejected: [{}, []],
      invalidResponse: { ...response, mustChangePassword: false },
    },
  }[resource];
  for (const request of cases.accepted) {
    assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
  }
  for (const request of cases.rejected) {
    assert.equal(validateInput(request), false, JSON.stringify(request));
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.equal(validateOutput(cases.invalidResponse), false);
  // Independently check the exact published key set and wire widths for each identity view.
  if (resource === 'auth-password') return;
  const keys = {
    'auth-login': ['must_change_password', 'jti', 'sub', 'iss', 'aud', 'exp', 'nbf', 'iat', 'user_id', 'username', 'token', 'access_token_expire'],
    'auth-ticket': ['protocol', 'ticket_protocol', 'expires_in_ms'],
    'auth-profile': ['must_change_password', 'id', 'username', 'nickname', 'avatar', 'phone', 'email', 'status', 'additional_info', 'roles', 'created_at', 'updated_at'],
  }[resource];
  assert.deepEqual(Object.keys(response).sort(), keys.sort());
  const signed = resource === 'auth-login';
  const fields = signed ? ['exp', 'nbf', 'iat', 'access_token_expire'] : resource === 'auth-ticket' ? ['expires_in_ms'] : [];
  for (const field of fields) {
    const maximum = signed ? '9223372036854775807' : '18446744073709551615';
    const minimum = signed ? '-9223372036854775808' : '0';
    for (const value of [minimum, '0', '9007199254740993', maximum]) {
      assert.ok(validateOutput({ ...response, [field]: value }), field + ' ' + value);
    }
    for (const value of [0, null, '+1', '01', '-0', String(BigInt(maximum) + 1n), String(BigInt(minimum) - 1n)]) {
      assert.equal(validateOutput({ ...response, [field]: value }), false, field + ' ' + value);
    }
  }
}

function checkSubscriptionUpdate() {
  for (const request of [
    { id: 7 },
    { id: 7, device_ids: null },
    { id: 7, device_ids: [] },
    { id: 7, all_devices: false, device_ids: [9, 3, 9], priority: 0 },
  ]) {
    assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
  }
  for (const request of [
    { id: 7, all_devices: null },
    { id: 7, priority: null },
    { id: 7, deviceIds: null },
    { id: 7, app_id: 42 },
    { id: 7, device_ids: [null] },
    { device_ids: [] },
  ]) {
    assert.equal(validateInput(request), false, JSON.stringify(request));
  }
  assert.equal(response, true);
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.equal(validateOutput('true'), false);
}

function checkAppDelete() {
  for (const revision of ['1', '9007199254740993', '9223372036854775807']) {
    assert.ok(validateInput({ expected_revision: revision }), JSON.stringify(validateInput.errors));
  }
  for (const request of [
    {}, { expectedRevision: '1' }, { expected_revision: null }, { expected_revision: 1 },
    { expected_revision: '' }, { expected_revision: '92233720368547758070' },
    { expected_revision: '1', id: 7 },
  ]) {
    assert.equal(validateInput(request), false, JSON.stringify(request));
  }
  assert.equal(response, true);
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.equal(validateOutput('true'), false);
}

function checkAppQueueChange() {
  const request_id = '00000000-0000-0000-0000-000000000001';
  const request = (expected_revision, patch = {}) => ({ request_id, edit: { expected_revision, patch } });
  for (const revision of ['0', '9007199254740992', '9007199254740993', '18446744073709551615']) {
    assert.ok(validateInput(request(revision, { buffer_enabled: false, capacity: '0', drop_policy: 1 })),
      JSON.stringify(validateInput.errors));
  }
  for (const requestValue of [
    request(1), request(null), request('-1'), request('01'), request('+1'), request('18446744073709551616'),
    request('1', { capacity: null }), request('1', { latestMaxBytes: '1' }), request('1', { drop_policy: 2 }),
    { requestId: request_id, edit: { expected_revision: '1', patch: {} } },
    { request_id, edit: { expectedRevision: '1', patch: {} } },
    ['00000000-0000-0000-0000-000000000001', { expected_revision: '1', patch: {} }],
    { ...request('1'), request_id: 'not-a-uuid' },
    { request_id, edit: ['1', {}] }, request('1', ['1']), response,
  ]) {
    assert.equal(validateInput(requestValue), false, JSON.stringify(requestValue));
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.ok(validateOutput({ ...response, running: null }), JSON.stringify(validateOutput.errors));
  assert.equal(validateOutput({ ...response, receipt: { ...response.receipt, createdAtMs: '1' } }), false);
  assert.equal(validateOutput({ ...response, running: { ...response.running, policy_revision: 42 } }), false);
}

function checkHistory() {
  const request = { audience: 'mine', device_id: 42, limit: 2, cursor: response.next_cursor };
  for (const query of [{}, request]) {
    assert.ok(validateInput(query), JSON.stringify(validateInput.errors));
  }
  for (const query of [{ beforeSequence: '42' }, { deviceId: 42 }, { cursor: 42 }, response]) {
    assert.equal(validateInput(query), false, JSON.stringify(query));
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.ok(validateOutput({ items: [], next_cursor: null }));
  assert.equal(validateOutput({ items: [] }), false);
  assert.equal(validateOutput({ ...response, nextCursor: response.next_cursor }), false);
  assert.equal(validateOutput({ ...response, items: [{ ...response.items[0], record_sequence: 42 }] }), false);
}

function checkNumberedPage() {
  const filters = (isArtifact ? { [`${resource}_type`]: 'fixture', source: 0, os_type: 2, os_arch: 1 } : null) ?? {
    'app-sub': { app_id: 42 },
    point: { device_id: '42', data_type: 5, sort_by: 'name', sort_order: 'desc' },
    device: { channel_id: '42', status: 0, sort_by: 'device_name', sort_order: 'asc' },
    action: { device_id: '42', command: 'set', sort_by: 'name', sort_order: 'desc' },
    channel: { name: 'Boiler', status: '1', sort_by: 'name', sort_order: 'asc' },
    app: { plugin_id: '12', start_time: '2026-11-01T00:00:00Z', end_time: '2026-11-02T00:00:00Z' },
  }[resource] ?? { status: '0', start_time: '2026-11-01T00:00:00Z' };
  for (const request of [{}, { page: '1', page_size: '500', ...filters }]) {
    assert.ok(validateInput(request), JSON.stringify(validateInput.errors));
  }
  for (const request of [{ pageSize: '500' }, { page: 1 }, { principal: 1 }, response]) {
    assert.equal(validateInput(request), false, JSON.stringify(request));
  }
  assert.ok(validateOutput(response), JSON.stringify(validateOutput.errors));
  assert.equal(validateOutput({}), false);
  assert.equal(validateOutput({ ...response, pageSize: response.page_size }), false);
  assert.equal(validateOutput({ ...response, records: [{ ...response.records[0], createdAt: null }] }), false);
  if (resource === 'app-sub') {
    assert.equal(validateInput({ appId: 42 }), false);
    assert.equal(validateInput({ start_time: '2026-11-01T00:00:00Z' }), false);
    for (const device_ids of [null, [], [22, -3, 22]]) {
      assert.ok(validateOutput({ ...response, records: [{ ...response.records[0], device_ids }] }), JSON.stringify(validateOutput.errors));
    }
    assert.equal(validateOutput({ ...response, records: [{ ...response.records[0], device_ids: ['22'] }] }), false);
  } else if (resource === 'action') {
    const record = response.records[0];
    const parameter = record.inputs[0];
    for (const request of [{ deviceId: 42 }, { sort_order: 'DESC' }, { inputs: [] }]) {
      assert.equal(validateInput(request), false);
    }
    for (const value of [null, false, [1, { target: [5, null] }], { offset: -1.25 }]) {
      assert.ok(validateOutput({ ...response, records: [{ ...record,
        inputs: [{ ...parameter, default_value: value, driver_config: value }],
      }] }), JSON.stringify(validateOutput.errors));
    }
    assert.equal(validateOutput({ ...response, records: [{ ...record,
      inputs: [{ ...parameter, driverConfig: {} }],
    }] }), false);
  } else {
    const metadata = isArtifact ? 'metadata' :
      ['point', 'device', 'channel'].includes(resource) ? 'driver_config' :
        resource === 'app' ? 'config' : 'additional_info';
    for (const value of [null, true, 0, 'label', [1, false, { a: [null] }], { site: ['north'] }]) {
      assert.ok(validateOutput({ ...response, records: [{ ...response.records[0], [metadata]: value }] }), JSON.stringify(validateOutput.errors));
    }
  }
  if (resource === 'channel' || resource === 'app') {
    const row = response.records[0];
    const connection = row.connection_state;
    for (const attempt of [1, '18446744073709551616', '-1', '001']) {
      assert.equal(validateOutput({ ...response, records: [{ ...row,
        connection_state: { ...connection, attempt },
      }] }), false);
    }
    assert.equal(validateOutput({ ...response, records: [{ ...row,
      connection_state: { ...connection, phase: 'Unknown' },
    }] }), false);
    assert.ok(validateOutput({ ...response, records: [{ ...row, connection_state: null }] }));
    if (resource === 'channel') {
      for (const request of [{ sortBy: 'name' }, { can_activate: true }, { start_time: '2026-11-01' }]) {
        assert.equal(validateInput(request), false);
      }
      assert.equal(validateOutput({ ...response, records: [{ ...row,
        engineering_publication: { ...row.engineering_publication, source_digest: 'AB'.repeat(32) },
      }] }), false);
    } else {
      for (const request of [{ pluginId: 12 }, { startTime: '2026-11-01' }, { queue_policy: {} }]) {
        assert.equal(validateInput(request), false);
      }
      assert.equal(validateOutput({ ...response, records: [{ ...row,
        queue_policy: { ...row.queue_policy, reply_max_bytes: 9_007_199_254_740_994 },
      }] }), false);
    }
  }
  if (isArtifact) {
    for (const request of [{ [`${resource}Type`]: 'fixture' }, { os_type: 4 }, { source: -1 }, { os_arch: '1' }]) {
      assert.equal(validateInput(request), false);
    }
    for (const size of [0, 9_007_199_254_740_994, '9223372036854775808', '-9223372036854775809', '-0', '01', null]) {
      assert.equal(validateOutput({ ...response, records: [{ ...response.records[0], size }] }), false);
    }
    for (const size of ['0', '8589934592134217727', '9223372036854775807', '-9223372036854775808']) {
      assert.ok(validateOutput({ ...response, records: [{ ...response.records[0], size }] }), JSON.stringify(validateOutput.errors));
    }
  }
  if (['point', 'device'].includes(resource)) {
    for (const request of [{ sortBy: 'name' }, { sort_order: 'DESC' }, { start_time: '2026-11-01T00:00:00Z' }]) {
      assert.equal(validateInput(request), false);
    }
  }
  for (const total of [0, 9_007_199_254_740_994, '18446744073709551616', '01', '+1', null]) {
    assert.equal(validateOutput({ ...response, total }), false, String(total));
  }
  for (const total of ['0', '9007199254740993', '18446744073709551615']) {
    assert.ok(validateOutput({ ...response, total }), JSON.stringify(validateOutput.errors));
  }
}

await mkdir(outputDir);
const namedEndpoint = isCommissioning || resource === 'lifecycle' || isMutation || isControl || isLogging || isCertificate || isMonitor || isMetrics || isNetwork || isEngineeringAsset || isEngineeringBrowse || isEngineeringCompare || isEngineeringPublication;
const schemaPrefix = namedEndpoint ? rootName : `${rootName}Page`;
const filePrefix = namedEndpoint ? resource : `${resource}-page`;
const contract = namedEndpoint ? resource : `${resource} page`;
const declarations = [[input, `${schemaPrefix}Request`, `${filePrefix}-request.d.ts`]];
if (output) declarations.push([output, `${schemaPrefix}View`, `${filePrefix}-view.d.ts`]);
for (const [schema, title, file] of declarations) {
  assert.equal(schema.title, title);
  // The declaration generator uses the draft-07 tuple shape. Ajv checked the original 2020-12 schema.
  const declarationSchema = schema === output && isMetrics
    ? metricsDeclarationSchema(schema)
    : schema === input && (isActionAccess || resource === 'channel-create' || isDeviceAccess || isPointAccess || isIdentity || isTopologyUpdate || isControl || isLogging || isNetwork || isEngineeringBrowse || isEngineeringCompare || isEngineeringPublication || resource === 'commissioning-operation')
      ? draftSevenTuples(schema)
      : schema;
  const declaration = await compile(declarationSchema, title, {
    bannerComment: `// Generated from the Rust management ${contract} contract.`,
    format: isActionAccess || resource === 'action' || isCommissioning || isNetwork || isEngineeringAsset || isEngineeringBrowse || isEngineeringCompare || isEngineeringPublication || (schema === output && (isMetrics || isMonitor || isControl || resource === 'control-submit')),
    unknownAny: true,
    strictIndexSignatures: true,
    unreachableDefinitions: false,
  });
  const filePath = join(declarationDir ?? join(uiRoot, 'apps/web-antd/src/api/generated'), file);
  const [checked] = await lint.lintText(declaration, { filePath });
  assert.equal(checked.errorCount + checked.warningCount, 0, JSON.stringify(checked.messages));
  await writeFile(join(outputDir, file), checked.output ?? declaration, { flag: 'wx' });
}

function checkPublicationSpace() {
  assert.deepEqual(response.storage, {
    fits: true, permanent_growth: '1315', permanent_after: '25639',
    projected: '25639', ceiling: '49152', remaining: '23513', shortfall: '0',
    onboarding_reserve: '8192', editing_reserve: '8192',
  });
  assert.equal(validateOutput({ ...response, storage: undefined }), false);
  for (const field of Object.keys(response.storage)) {
    for (const value of [undefined, null, field === 'fits' ? 'true' : 1]) {
      assert.equal(validateOutput({ ...response, storage: { ...response.storage, [field]: value } }), false);
    }
  }
  const denied = { ...response.storage, fits: false, projected: '49153', remaining: '0', shortfall: '1' };
  assert.ok(validateOutput({ ...response, storage: denied }));
}

function checkEditReview(){
  checkPublicationSpace();
  assert.ok(validateOutput(response),JSON.stringify(validateOutput.errors));
  assert.equal(response.channels[0].expected,'9007199254740993');
  assert.equal(response.channels[0].target,'9007199254740994');
  assert.equal(response.channels[0].activation,'reconnect');
  assert.deepEqual(response.reconnect_channels,[1]);
  for(const invalid of [true,false,{...response,preview_id:null},{...response,channels:[{...response.channels[0],expected:1}]}]){
    assert.equal(validateOutput(invalid),false);
  }
}
