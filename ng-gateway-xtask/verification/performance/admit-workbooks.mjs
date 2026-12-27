#!/usr/bin/env node
// Admit registered Modbus inputs and observe the selected workload.
import { execFile, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { createReadStream } from 'node:fs';
import { mkdir, mkdtemp, open, readdir, readFile, rename, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { basename, join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { promisify } from 'node:util';
import { configureReference } from './archive/observer.mjs';
import { installDestinations, observeDelivery } from './fanout-actor.mjs';
import { drainMapping, installMapping, observeMapping } from './mapping-actor.mjs';
import { monitorResults, observeMonitor, subscribeMonitor } from './monitor-actor.mjs';
import { openModbusPeerRelay } from './modbus-peer-relay.mjs';
import { ModbusScanFence } from './modbus-scan-fence.mjs';

const command = promisify(execFile);
const [request, outputArg] = process.argv.slice(2);
if (request === '--check-thermal') {
  const state = process.platform === 'linux' && await linuxThermalState();
  if (!state) throw new Error('No complete Linux thermal counter set on this measurement host');
  console.log(state);
  process.exit(0);
}
const output = resolve(outputArg);
const plan = JSON.parse(await readFile(request, 'utf8'));
const roles = new Set(['baseline', 'candidate']);
if (plan.gateway_contract !== (plan.role === 'candidate' ? 'installed-v3' : undefined)) {
  throw new Error('Gateway actor and installation contract do not match');
}
const contractRole = plan.role;
const mapping = plan.mapping;
const fieldReadTimeoutMs = 1000;
const fanout = plan.fanout;
const monitor = plan.monitor;
const snapshot = plan.snapshot;
const dirty = plan.dirty;
const sinks = fanout ?? dirty;
const singleDevice = mapping || fanout || monitor;
const scales = snapshot ? [100] : fanout || monitor ? [1] : mapping ? [1, 100, 1000] : [1000, 10_000, 100_000];
const pointsPerChannel = singleDevice || snapshot ? plan.points : plan.points === 1000 ? 1000 : 10_000;
const devicesPerChannel = snapshot ? 2 : singleDevice ? 1 : pointsPerChannel / 1000;
if (!roles.has(plan.role) || !scales.includes(plan.points) ||
    plan.channels.length * pointsPerChannel !== plan.points || plan.period_ms !== 100) {
  throw new Error('Invalid registered Modbus coordinates');
}
const window = plan.observation;
const nativeAbi = plan.native_abi ?? false;
if (typeof nativeAbi !== 'boolean' || nativeAbi && (!window || singleDevice || snapshot || dirty || plan.points !== 1000)) {
  throw new Error('The registered ABI workload needs one full 1,000-point collection');
}
const preparation = plan.preparation;
if (dirty && (!window || preparation || singleDevice || snapshot ||
    !((dirty.scope === 'sparse_dirty' && plan.points === 1000 && dirty.changed === 1) ||
      (dirty.scope === 'fixed_dirty' && [1, 100].includes(dirty.changed))) ||
    dirty.ports.length !== 1 || !Number.isInteger(dirty.ports[0]) || dirty.ports[0] <= 0 || dirty.ports[0] > 65535 ||
    !/^foundation[0-9a-f]{16}$/.test(dirty.client_prefix))) {
  throw new Error('Change-only delivery requires the registered fixed physical and broker coordinates');
}
if (window && (window.warmup_seconds !== 5 || window.measurement_seconds !== 20 || !plan.align_peer_start)) {
  throw new Error('The observed zero-rule workload requires the registered aligned measurement window');
}
if (preparation && (window || plan.points !== 1000 || !plan.align_peer_start ||
    preparation.warmup_seconds !== 5 || preparation.measurement_seconds !== 20 ||
    (preparation.image_allocations && contractRole !== 'candidate'))) {
  throw new Error('Collection preparation requires the registered one-channel observation');
}
if (mapping && (window || preparation || !plan.align_peer_start ||
    mapping.warmup_seconds !== 5 || mapping.measurement_seconds !== 20 ||
    !/^127\.0\.0\.1:[1-9]\d{0,4}$/.test(mapping.broker) ||
    !/^[0-9a-f]{64}$/.test(mapping.broker_container) ||
    !/^foundation-mapped-[0-9a-f]{32}$/.test(mapping.topic))) {
  throw new Error('Mapped JSON requires the registered single-device loopback broker workload');
}
if (fanout) {
  const {scope, destinations, slow_ack_delay_ms: delay, ports} = fanout;
  const validShape = (scope === 'fan_out' && [1, 4, 16].includes(destinations) && delay === 0) ||
    (scope === 'slow_sink' && destinations === 2 && delay === 500);
  if (!validShape || window || preparation || mapping || !plan.align_peer_start ||
      fanout.warmup_seconds !== 5 || fanout.measurement_seconds !== 20 ||
      !/^foundation[0-9a-f]{16}$/.test(fanout.client_prefix) ||
      ports.length !== destinations || new Set(ports).size !== destinations ||
      ports.some(port => !Number.isInteger(port) || port < 1 || port > 65535)) {
    throw new Error('Delivery requires the registered independent loopback destinations');
  }
}
if (monitor && (window || preparation || mapping || fanout || !plan.align_peer_start ||
    monitor.warmup_seconds !== 5 || monitor.measurement_seconds !== 20 ||
    ![0, 1, 32, 128].includes(monitor.subscribers))) {
  throw new Error('The monitor workload requires the registered authorized subscriber count');
}
if (snapshot && (window || preparation || mapping || fanout || monitor || !plan.align_peer_start ||
    snapshot.warmup_seconds !== 5 || snapshot.measurement_seconds !== 20)) {
  throw new Error('The snapshot workload requires two devices in the registered single physical group');
}
const limit = plan.template_max_cells;
if (limit !== undefined && (!Number.isSafeInteger(limit) || limit <= 0 ||
    Math.max(...Object.values(plan.observed_native_dense_cells)) !== limit ||
    plan.template_import?.limits?.max_cells !== limit)) {
  throw new Error('The disposable workbook limit does not match its native dense cells');
}
await mkdir(output, { mode: 0o700 });

/** Calculate the actual input digest before admission and after the owned process retires. */
async function checksum(file) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest('hex');
}

const evidence = [plan.host, plan.image, plan.peer, plan.validator, ...plan.channels];
if (mapping) evidence.push(mapping.image);
if (sinks) evidence.push(sinks.image);
async function checkArtifacts() {
  for (const artifact of evidence) {
    if (await checksum(artifact.path) !== artifact.sha256) {
      throw new Error(`Actual fixture digest changed: ${artifact.path}`);
    }
  }
}

async function writeJson(name, value) {
  await writeFile(join(output, name), JSON.stringify(value, null, 2) + '\n', { flag: 'wx', mode: 0o600 });
}

// The kernel exposes core and package thermal changes as cumulative counters.
async function linuxThermalState(cpuRoot = '/sys/devices/system/cpu') {
  try {
    const onlinePath = join(cpuRoot, 'online');
    const online = (await readFile(onlinePath, 'utf8')).trim();
    const ranges = online.split(',');
    if (ranges.some(range => !/^\d+(?:-\d+)?$/.test(range))) return null;
    const intervals = ranges.map(range => range.split('-').map(Number));
    if (intervals.some(([first, last = first]) => !Number.isSafeInteger(first) ||
                      !Number.isSafeInteger(last) || first > last)) {
      return null;
    }
    const expected = intervals.reduce((count, [first, last = first]) => count + last - first + 1, 0);
    const cpus = (await readdir(cpuRoot)).filter(name => {
      if (!/^cpu\d+$/.test(name)) return false;
      const id = Number(name.slice(3));
      return intervals.some(([first, last = first]) => first <= id && id <= last);
    }).sort();
    if (!cpus.length || cpus.length !== expected) return null;

    const metrics = [
      'core_throttle_count',
      'core_throttle_total_time_ms',
      'package_throttle_count',
      'package_throttle_total_time_ms',
    ];
    const readings = await Promise.all(cpus.map(async (cpu) => {
      const counters = await Promise.all(metrics.map(async metric =>
        (await readFile(join(cpuRoot, cpu, 'thermal_throttle', metric), 'utf8')).trim()));
      return [cpu, ...counters];
    }));
    if (readings.some(([, ...counters]) => counters.some(value => !/^\d+$/.test(value))) ||
        (await readFile(onlinePath, 'utf8')).trim() !== online) {
      return null;
    }
    return `linux-throttle ${JSON.stringify(readings)}`;
  } catch (error) {
    if (['ENOENT', 'ENOTDIR', 'EACCES', 'EPERM'].includes(error.code)) return null;
    throw error;
  }
}

/** Observe only the owned Gateway's process and its actual descriptor and thread counts. */
async function processResources(pid) {
  const id = String(pid);
  const time = await command('ps', ['-p', id, '-o', 'time=,rss='], { timeout: 5000 });
  const [cpuTime, residentKiB] = time.stdout.trim().split(/\s+/);
  const cpuSeconds = cpuTime.split(':').reduce((total, part) => total * 60 + Number(part), 0);
  const snapshot = {
    monotonic_ns: process.hrtime.bigint().toString(),
    cpu_time_ns: Math.round(cpuSeconds * 1e9),
    rss_bytes: Number(residentKiB) * 1024,
  };
  if (!Number.isFinite(snapshot.cpu_time_ns) || !Number.isSafeInteger(snapshot.rss_bytes) || snapshot.rss_bytes <= 0) {
    throw new Error('The owned process did not yield usable CPU and RSS samples');
  }
  if (process.platform === 'darwin') {
    const [threads, descriptors, thermal] = await Promise.all([
      command('ps', ['-M', '-p', id], { timeout: 5000 }),
      command('lsof', ['-n', '-P', '-p', id, '-Ff'], { timeout: 5000 }),
      command('pmset', ['-g', 'therm'], { timeout: 5000 }),
    ]);
    snapshot.threads = threads.stdout.trim().split('\n').length - 1;
    snapshot.open_file_descriptors = [...descriptors.stdout.matchAll(/^f[0-9]+$/gm)].length;
    snapshot.thermal_state = thermal.stdout.trim();
  } else {
    const [threads, descriptors, thermal] = await Promise.all([
      readdir(`/proc/${id}/task`), readdir(`/proc/${id}/fd`), linuxThermalState(),
    ]);
    snapshot.threads = threads.length;
    snapshot.open_file_descriptors = descriptors.length;
    snapshot.thermal_state = thermal;
  }
  if (!snapshot.threads || !snapshot.open_file_descriptors) {
    throw new Error('The owned process did not yield usable thread and descriptor counts');
  }
  return snapshot;
}

function outcome(child) {
  return new Promise(resolveExit => {
    child.once('error', error => resolveExit({ error: error.code }));
    child.once('close', (code, signal) => resolveExit({ code, signal }));
  });
}

const gatewayShutdownMs = 60_000;
// The Gateway starts its deadline upon receipt of SIGTERM. Let it report the
// terminal result before the fixture can forcefully reap the process.
const gatewayExitWaitMs = gatewayShutdownMs + 5_000;

async function stop(actor, waitMs = 15_000) {
  if (actor.child.exitCode === null && actor.child.signalCode === null && actor.child.pid !== undefined) {
    actor.child.kill('SIGTERM');
  }
  const timer = new AbortController();
  try {
    return await Promise.race([
      actor.done,
      sleep(waitMs, null, { signal: timer.signal }).then(async () => {
        actor.child.kill('SIGKILL');
        return await actor.done;
      }),
    ]);
  } finally {
    timer.abort();
  }
}

async function waitFor(check, milliseconds, name) {
  const deadline = process.hrtime.bigint() + BigInt(milliseconds) * 1_000_000n;
  while (process.hrtime.bigint() < deadline) {
    const value = await check();
    if (value) return value;
    await sleep(150);
  }
  throw new Error(`Timed out waiting for ${name}`);
}

async function loopbackPort() {
  const server = createServer();
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const bound = server.address();
  const closed = once(server, 'close');
  server.close();
  await closed;
  return bound.port;
}

const peers = [];
const relays = [];
async function startPeer(number) {
  const name = `channel-${number}-peer`;
  const trace = join(output, `${name}.jsonl`);
  const stdout = await open(trace, 'wx', 0o600);
  const stderr = await open(join(output, `${name}.stderr`), 'wx', 0o600);
  const changes = dirty && number === 1 ? dirty.changed : snapshot ? 100 : fanout || monitor ? 1 : 0;
  const args = changes ? ['--changed-registers', String(changes)] : [];
  // The independent process writes its own trace without blocking the TCP relay.
  const child = spawn(plan.peer.path, args, { cwd: output, stdio: ['ignore', stdout.fd, stderr.fd] });
  const peer = { child, done: outcome(child), stdout, stderr, name, trace };
  peers.push(peer);
  const input = await open(trace, 'r');
  try {
    const buffer = Buffer.alloc(4096);
    const ready = await waitFor(async () => {
      if (child.pid === undefined || child.exitCode !== null || child.signalCode !== null) {
        throw new Error('Independent Modbus peer exited before listening');
      }
      const { bytesRead } = await input.read(buffer, 0, buffer.length, 0);
      const header = buffer.subarray(0, bytesRead);
      const newline = header.indexOf(10);
      return newline !== -1 && JSON.parse(header.subarray(0, newline).toString('utf8'));
    }, 5000, 'independent Modbus peer readiness');
    if (ready.mode !== 'tcp' || ready.library !== '3.2.0' ||
        !Number.isInteger(ready.port) || ready.port <= 0) {
      throw new Error('The actual loopback peer reports a different transport');
    }
    return { port: ready.port, name };
  } finally {
    await input.close();
  }
}

async function holdPhysicalInput(peer) {
  const input = await open(peer.trace, 'r');
  try {
    let offset = (await input.stat()).size;
    let fragment = '';
    const buffer = Buffer.alloc(64 * 1024);
    const signalAt = process.hrtime.bigint();
    if (!peer.child.kill('SIGUSR1')) throw new Error('The original independent peer could not hold the stimulus');
    const held = await waitFor(async () => {
      const { bytesRead } = await input.read(buffer, 0, buffer.length, offset);
      if (bytesRead === 0) return false;
      offset += bytesRead;
      const rows = (fragment + buffer.toString('utf8', 0, bytesRead)).split('\n');
      fragment = rows.pop();
      if (fragment.length > buffer.length) throw new Error('Independent Modbus peer emitted an oversized trace row');
      const original = rows.find(line => line.includes('"held":true'));
      return original && JSON.parse(original);
    }, 5000, 'an actual held-register response from the original peer');
    await writeJson('peer-hold.json', {requested_ns: signalAt.toString(), reply: held});
  } finally {
    await input.close();
  }
}

async function lastTraceRecord(path, matches) {
  const lines = (await readFile(path, 'utf8')).split('\n');
  lines.pop(); // The peer may still be writing its final line.
  return lines.map(line => JSON.parse(line)).findLast(matches);
}

async function awaitDeliveryWindowTail(peer, acknowledgements) {
  const watermark = await lastTraceRecord(peer.trace, row => row.function === 3);
  if (!watermark || !Number.isInteger(watermark.firstValue)) {
    throw new Error('The completed delivery window has no original physical reply');
  }
  const lane = join(acknowledgements, 'lane-0.jsonl');
  const after = await waitFor(async () => {
    const latest = await lastTraceRecord(lane, row => {
      const payload = JSON.parse(row.payload);
      const sample = payload['slow-sink-meter']?.[0]?.values?.['slow-sink-register'];
      return sample?.updateKind === 'observation' && sample.value < watermark.firstValue;
    });
    if (!latest) return false;
    const sample = JSON.parse(latest.payload)['slow-sink-meter'][0].values['slow-sink-register'];
    return {value: sample.value, connection: latest.connection, packet: latest.packet};
  }, 5000, 'a real MQTT acknowledgement for a physical reply after the completed window');
  await writeJson('delivery-window-tail.json', {
    watermark: {generation: watermark.generation, value: watermark.firstValue},
    after,
  });
}

async function observePeerDrain(peer) {
  return waitFor(async () => {
    const raw = await readFile(join(output, `${peer.name}.jsonl`), 'utf8');
    const end = raw.lastIndexOf('\n');
    if (end < 0) return false;
    const last = raw.slice(raw.lastIndexOf('\n', end - 1) + 1, end);
    if (!last) return false;
    const event = JSON.parse(last);
    return event.active === 0 && Number.isInteger(event.reads) && Number.isInteger(event.writes);
  }, 5000, `original TCP connections to drain for ${peer.name}`);
}

/** Keep the original route/header and retain only diagnostics that contain no credentials. */
function apiClient(origin) {
  const api = async (method, path, data, token, signal = AbortSignal.timeout(30_000)) => {
    const headers = new Headers({ Origin: origin, 'X-Gateway-Contract': 'boot' });
    if (token) headers.set('Authorization', `Bearer ${token}`);
    let body;
    if (data instanceof FormData) {
      body = data;
    } else if (data !== undefined) {
      headers.set('Content-Type', 'application/json');
      body = JSON.stringify(data);
    }
    const response = await fetch(`${origin}${path}`, { method, body, headers, signal });
    if (!response.ok) {
      const failure = path.startsWith('/api/auth') ? '' : (await response.text()).slice(0, 1600);
      const error = new Error(`${method} ${path} rejected with HTTP ${response.status}. ${failure}`);
      error.status = response.status;
      throw error;
    }
    const envelope = await response.json();
    if (envelope.code !== 0) {
      const message = path.startsWith('/api/auth') ? '' : String(envelope.message ?? '').slice(0, 1600);
      throw new Error(`${method} ${path} rejected with Gateway code ${envelope.code}. ${message}`);
    }
    // Both binary roles feed the same registered benchmark evidence format.
    if (method === 'GET' && /^\/api\/channel\/detail\/\d+$/.test(path) &&
        contractRole === 'candidate' && envelope.data.configuration) {
      const { channel_id, desired_revision, applied_revision, state, last_error, updated_at } = envelope.data.configuration;
      if (!Number.isInteger(channel_id) || typeof desired_revision !== 'string' ||
          (applied_revision !== null && typeof applied_revision !== 'string')) {
        throw new Error('Invalid candidate channel revision observation');
      }
      envelope.data.configuration = {
        channelId: channel_id, desiredRevision: desired_revision, appliedRevision: applied_revision,
        state, lastError: last_error, updatedAt: updated_at,
      };
    }
    return envelope.data;
  };

  // This isolated fixture is the only editor. Preserve its acknowledged head so
  // another writer or an unexpected reconnect invalidates the trial.
  const installed = new Map();
  async function publish(token, method, route, body, channelId, impact) {
    const original = installed.get(channelId);
    if (channelId !== undefined && !original) throw new Error('Unknown registered channel');
    const expected = original ? channelId + '@' + original.revision : 'new';
    const address = route + '?' + new URLSearchParams({request_id: randomUUID(), expected});
    const review = await api(method, address, body, token);
    const target = review?.channels?.[0];
    const id = target?.channel_id;
    const reconnect = original?.enabled ? [id] : [];
    const activation = impact.enabled ? (original?.enabled ? 'reconnect' : 'start') : 'disabled';
    if (!Number.isInteger(id) || id <= 0 || review.channels.length !== 1 ||
        (original ? id !== channelId : installed.has(id)) ||
        target.expected !== (original?.revision ?? null) ||
        target.target !== String(BigInt(original?.revision ?? '0') + 1n) ||
        target.activation !== activation ||
        review.control_targets !== 0 || review.stale_feedback !== 0 || review.retired_grants !== 0 ||
        JSON.stringify(review.reconnect_channels) !== JSON.stringify(reconnect) ||
        target.devices.added !== (impact.devices ?? 0) || target.points.added !== (impact.points ?? 0) ||
        target.actions.added !== 0 ||
        [target.devices,target.points,target.actions].some(counts => counts.changed !== 0 || counts.removed !== 0)) {
      throw new Error('The actual revision or edit impact differs from the registered physical workload');
    }
    const change_id = randomUUID();
    const changes = '/api/commissioning/changes';
    const result = await api('POST', changes, {
      change_id, draft_id: review.draft_id, draft_rev: review.draft_rev,
      preview_id: review.preview_id, preview_digest: review.preview_digest,
      confirmed_reconnect_channels: reconnect,
    }, token);
    for (const receipt of [result, await api('GET', changes + '/' + change_id, undefined, token)]) {
      const applied = receipt?.channels?.[0];
      if (receipt?.change_id !== change_id || receipt.draft_id !== review.draft_id ||
          receipt.draft_rev !== review.draft_rev || receipt.channels.length !== 1 ||
          applied?.channel_id !== id || applied.target_revision !== target.target ||
          applied.desired !== target.target) {
        throw new Error('Physical fixture receipt changed after durable confirmation');
      }
    }
    installed.set(id, {revision:target.target,enabled:impact.enabled});
    return result;
  }

  // The immutable historical host has its own runner contract. Never try a
  // second route when a candidate refuses its registered input.
  api.createChannel = (token, input) => contractRole === 'baseline'
    ? api('POST','/api/channel',input,token)
    : publish(token,'POST','/api/channel',input,undefined,{enabled:true});
  api.installWorkbook = (token, id, file) => contractRole === 'baseline'
    ? api('POST', `/api/channel/${id}/import-device-points-commit`, file,token)
    : publish(token,'POST',`/api/channel/${id}/import-device-points-review`,file,id,
        {enabled:true,devices:devicesPerChannel,points:pointsPerChannel});
  api.configure = (token, input) => contractRole === 'baseline'
    ? api('PUT','/api/channel',input,token)
    : publish(token,'PUT','/api/channel',{...input,retained_driver_fields:[]},input.id,{enabled:true});
  api.setCollection = (token,id,status) => contractRole === 'baseline'
    ? api('PUT','/api/channel/change-status',{id,status},token)
    : publish(token,'PUT','/api/channel/change-status',{id,status},id,{enabled:status===0});
  return api;
}

async function upload(path) {
  const form = new FormData();
  form.set('file', new Blob([await readFile(path)]), basename(path));
  return form;
}

async function bootstrap(api, runtime) {
  const path = join(runtime, 'data/ng-gateway.db.identity/bootstrap-admin.json');
  const { password: temporary } = JSON.parse(await readFile(path, 'utf8'));
  const login = password => api('POST', '/api/auth/login', {
    username: 'system_admin', password, [contractRole === 'baseline' ? 'requestId' : 'request_id']: randomUUID(),
  });
  const password = `Isolated baseline administrator ${randomUUID()}`;
  await api('PUT', '/api/auth/password', contractRole === 'baseline'
    ? { oldPassword: temporary, newPassword: password }
    : { old_password: temporary, new_password: password }, (await login(temporary)).token);
  return (await login(password)).token;
}

const preparationMarker = join(output, 'preparation-phase');
const preparationTrace = join(output, 'preparation.tsv');
const preparationImageTrace = join(output, 'preparation-image.tsv');

async function markPreparation(phase) {
  const temporary = `${preparationMarker}.next`;
  await writeFile(temporary, `${phase}\n`, { flag: 'wx', mode: 0o600 });
  await rename(temporary, preparationMarker);
}

async function physicalReads(peer) {
  const raw = await readFile(join(output, `${peer.name}.jsonl`), 'utf8');
  return raw.slice(0, raw.lastIndexOf('\n')).split('\n').filter(Boolean)
    .map(line => JSON.parse(line)).filter(entry => entry.function === 3).at(-1)?.reads ?? 0;
}

async function preparationMetrics(channelId) {
  const response = await fetch(`${origin}/metrics`, { signal: AbortSignal.timeout(3000) });
  if (!response.ok) throw new Error('Could not read the original collector metrics');
  const raw = await response.text();
  let accepted = 0;
  for (const line of raw.split('\n')) {
    const match = /^ng_gateway_southward_point_read_total\{([^}]*)\}\s+([\d.eE+]+)$/.exec(line);
    if (match && match[1].includes(`channel_id="${channelId}"`) && match[1].includes('result="success"')) {
      accepted += Number(match[2]);
    }
  }
  if (!Number.isSafeInteger(accepted)) throw new Error('Invalid accepted Modbus sample count');
  return { accepted, raw, observed_ns: process.hrtime.bigint().toString() };
}

async function capturePreparation(api, token, pid, selected, configuration) {
  const peer = peers[0];
  const relay = relays[0];
  const active = newerThan => waitFor(async () => {
    const { configuration: value } = await api('GET', `/api/channel/detail/${selected.id}`, undefined, token);
    return value?.state === 'active' && value.appliedRevision === value.desiredRevision &&
      (newerThan === undefined || BigInt(value.desiredRevision) > newerThan) && value;
  }, 25_000, 'the collection preparation configuration to become active');
  const initialReads = await physicalReads(peer);
  if (initialReads <= 0) throw new Error('The independent peer did not observe the initial collection');
  const phases = [{ phase: 'initial', configuration: await active(), first_peer_read: 1, last_peer_read: initialReads }];
  await markPreparation('off');
  await sleep(preparation.warmup_seconds * 1000);
  const mark = async (phase, extra = {}) => {
    const previous = await physicalReads(peer);
    await markPreparation(phase);
    const start = await preparationMetrics(selected.id);
    if (phase === 'steady') {
      await sleep(preparation.measurement_seconds * 1000);
    } else {
      // One batch may already be in flight when the marker changes.
      await waitFor(async () => (await preparationMetrics(selected.id)).accepted >= start.accepted + 2 * plan.points,
        25_000, `a newly prepared batch in the ${phase} phase`);
    }
    const final = await preparationMetrics(selected.id);
    const last = await physicalReads(peer);
    await markPreparation('off');
    if (last <= previous || final.accepted <= start.accepted) throw new Error(`No accepted ${phase} collection interval`);
    const configuration = await active();
    phases.push({ phase, configuration, first_peer_read: previous + 1, last_peer_read: last, ...extra });
    await writeFile(join(output, `${phase}-start.prom`), start.raw, { flag: 'wx' });
    await writeFile(join(output, `${phase}-end.prom`), final.raw, { flag: 'wx' });
    return { started_ns: start.observed_ns, finished_ns: final.observed_ns, accepted_samples: final.accepted - start.accepted };
  };
  const resourcesStart = await processResources(pid);
  const throughput = await mark('steady');
  await relay.suspend();
  await observePeerDrain(peer);
  const readyForReconnect = await physicalReads(peer);
  if (preparation.persistent_plan) await markPreparation('reconnect');
  await relay.resume();
  try {
    await waitFor(async () => await physicalReads(peer) > readyForReconnect, 25_000, 'a real Modbus read after reconnect');
  } catch (failure) {
    const current = await api('GET', `/api/channel/detail/${selected.id}`, undefined, token);
    const metrics = await preparationMetrics(selected.id);
    await writeFile(join(output, 'reconnect-failure.prom'), metrics.raw, { flag: 'wx' });
    await writeJson('reconnect-failure.json', {
      configuration: current.configuration, state: current.connectionState,
      accepted: metrics.accepted, previousPeerRead: readyForReconnect, peerReads: await physicalReads(peer),
    });
    throw failure;
  }
  await mark('reconnect', {retired_peer_read: readyForReconnect});
  const oldRevision = BigInt(phases.at(-1).configuration.desiredRevision);
  const updated = contractRole === 'baseline' ? {
    ...configuration, id: selected.id,
    connectionPolicy: { ...configuration.connectionPolicy, readTimeoutMs: 1100 },
  } : {
    id: selected.id, name: configuration.name, period: configuration.period,
    driver_id: configuration.driverId, collection_type: configuration.collectionType,
    report_type: configuration.reportType, driver_config: configuration.driverConfig,
    connection_policy: {
      connect_timeout_ms: String(configuration.connectionPolicy.connectTimeoutMs),
      read_timeout_ms: '1100',
      write_timeout_ms: String(configuration.connectionPolicy.writeTimeoutMs),
    },
  };
  if (preparation.persistent_plan) await markPreparation('reconfigured');
  if (!await api.configure(token, updated)) throw new Error('The changed collection configuration was refused');
  await active(oldRevision);
  await mark('reconfigured');
  await writeJson('preparation-phases.json', phases);
  await writeJson('preparation-throughput.json', throughput);
  await writeJson('process-resources.json', { start: resourcesStart, end: await processResources(pid) });
}

await checkArtifacts();
const runtime = await mkdtemp(join(tmpdir(), 'ng-foundation-modbus-scale-'));
const port = await loopbackPort();
const origin = `http://127.0.0.1:${port}`;
function numericTable(path, fields) {
  return `[${path}]\n` + Object.entries(fields).map(([key, value]) => {
    if (!/^[a-z_]+$/.test(key) || !Number.isSafeInteger(value) || value <= 0) {
      throw new Error('The deployed workload policy contains an invalid numeric setting');
    }
    return `${key} = ${value}\n`;
  }).join('');
}
let importPolicy = '';
if (plan.template_import) {
  const { limits, ...properties } = plan.template_import;
  importPolicy = numericTable('web.template_import', properties) + numericTable('web.template_import.limits', limits);
}
const runtimePolicy = plan.runtime_storage_bytes === undefined ? '' :
  numericTable('general.runtime', { storage_bytes: plan.runtime_storage_bytes });
const monitorPolicy = monitor ? 'max_ws_tickets_per_session = 128\nmax_ws_connections_per_session = 128\n' : '';
const config = `[general]
runtime_dir = ${JSON.stringify(runtime)}
shutdown_timeout_ms = ${gatewayShutdownMs}
${runtimePolicy}[general.engineering]
validator_path = ${JSON.stringify(plan.validator.path)}
[web]
host = "127.0.0.1"
port = ${port}
workers = 2
[web.ui]
enabled = false
[web.authentication]
request_timeout_ms = 15000
login_account_burst = 64
login_burst = 128
${monitorPolicy}${importPolicy}
`;
const cfg = join(runtime, 'gateway.toml');
await writeFile(cfg, config, { mode: 0o600 });
const configurationSha256 = await checksum(cfg);
await writeFile(join(output, 'gateway.toml'), config, { flag: 'wx', mode: 0o600 });
const log = await open(join(output, 'gateway.log'), 'wx', 0o600);
const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('NG_')));
env.RUST_LOG = 'warn';
if (contractRole === 'candidate') {
  await command(plan.host.path, ['--init-empty', '--config', cfg], { cwd: runtime, env, timeout: 60_000 });
}
const ingress = join(output, 'ingress.tsv');
const codecTrace = join(output, 'mapping-codec.tsv');
const allocatorTrace = join(output, 'mapping-allocations.tsv');
const deliveryTrace = join(output, 'delivery-actor.tsv');
const monitorTrace = join(output, 'monitor-transport.tsv');
const snapshotPublications = join(output, 'snapshot-publications.tsv');
const snapshotReads = join(output, 'snapshot-readers.tsv');
const abiTrace = join(output, 'native-abi.tsv');
const dirtyTrace = join(output, 'dirty-delivery.tsv');
const mappedDeliveryTrace = join(output, 'mapping-delivery.tsv');
const hostMeasurement = contractRole === 'candidate' &&
  Boolean(mapping || window || preparation || fanout || monitor || snapshot || dirty || nativeAbi);
const measurementStatus = join(output, 'host-observation.status');
if (hostMeasurement) env.NG_GATEWAY_OBSERVATION_STATUS = measurementStatus;
const imageWitness = join(output, 'image-observation.status');
if (mapping && contractRole === 'candidate') {
  await writeFile(imageWitness, 'valid\n', { flag: 'wx', mode: 0o600 });
  env.NG_GATEWAY_IMAGE_OBSERVATION_VALID = imageWitness;
  env.NG_GATEWAY_MAPPING_DELIVERY_TRACE = mappedDeliveryTrace;
}
if (dirty) env.NG_MEASURE_DIRTY_TRACE = dirtyTrace;
if (nativeAbi) env.NG_MEASURE_NATIVE_ABI_TRACE = abiTrace;
if (window || fanout || monitor || snapshot) env.NG_MEASURE_INGRESS_SAMPLES = ingress;
if (fanout) env.NG_MEASURE_FANOUT_ACTOR_TRACE = deliveryTrace;
if (monitor || snapshot) env.NG_MEASURE_MONITOR_TRACE = monitorTrace;
if (snapshot) {
  env.NG_MEASURE_SNAPSHOT_PUBLICATIONS = snapshotPublications;
  env.NG_MEASURE_SNAPSHOT_READERS = snapshotReads;
}
if (preparation) {
  await markPreparation('off');
  env.NG_MEASURE_COLLECTION_PREPARE_PHASE = preparationMarker;
  env.NG_MEASURE_COLLECTION_PREPARE_TSV = preparationTrace;
  if (preparation.image_allocations) env.NG_MEASURE_COLLECTION_IMAGE_TSV = preparationImageTrace;
}
if (mapping) {
  await writeFile(codecTrace, '', { flag: 'wx', mode: 0o600 });
  await writeFile(allocatorTrace, '', { flag: 'wx', mode: 0o600 });
  env.NG_MEASURE_MAPPING_OBSERVATION = codecTrace;
  env.NG_MEASURE_MAPPING_ALLOCATION_TRACE = allocatorTrace;
}
if (contractRole === 'baseline') configureReference(env);
const child = spawn(plan.host.path, ['--config', cfg], { cwd: runtime, env, stdio: ['ignore', log.fd, log.fd] });
const gateway = { child, done: outcome(child) };
const admitted = [];
let preparedConfiguration;
let settled;
let peerExits = [];
let observationComplete = false;
try {
  await waitFor(async () => {
    if (child.exitCode !== null || child.signalCode !== null) throw new Error('Owned Gateway exited before accepting HTTP');
    try {
      const response = await fetch(`${origin}/api/user/userinfo`, {
        headers: { 'X-Gateway-Contract': 'boot' }, signal: AbortSignal.timeout(500),
      });
      return response.status === 401;
    } catch {
      return false;
    }
  }, 30_000, 'owned Gateway HTTP');
  const api = apiClient(origin);
  const token = await bootstrap(api, runtime);
  const residentOwners = async () => {
    const timeout = 3000;
    const signal = AbortSignal.timeout(timeout);
    const snapshot = await waitFor(async () => {
      try {
        return await api('GET', '/api/system/resource-quotas', undefined, token, signal);
      } catch (error) {
        if (error.status !== 503) throw error;
        console.warn(error.message);
        return false;
      }
    }, timeout, 'a live resource quota snapshot from the owned Gateway');
    return { native: snapshot.nativeLibraries, retained: snapshot.southwardRetainedState };
  };
  const sampleQuotas = async (channel, phase) => {
    if (!plan.capture_quota_snapshots) return;
    let observed;
    try {
      observed = { state: 'PASSED', snapshot: await api('GET', '/api/system/resource-quotas', undefined, token) };
    } catch (error) {
      observed = { state: 'UNAVAILABLE', detail: error.message };
    }
    await writeJson(`channel-${channel}-quota-${phase}.json`, observed);
  };
  if (!(await api('POST', '/api/driver/install', await upload(plan.image.path), token))) {
    throw new Error('The exact original Modbus image did not install');
  }
  const driver = (await api('GET', '/api/driver/list', undefined, token)).find(entry => entry.driverType === 'modbus');
  if (!driver) throw new Error('Installed Modbus driver is absent from the active catalogue');
  for (const [index, input] of plan.channels.entries()) {
    if (input.channel !== index + 1 || input.point_rows !== pointsPerChannel) {
      throw new Error('Workbook is assigned to a different registered channel');
    }
    const physical = await startPeer(input.channel);
    let peer = physical;
    if (plan.align_peer_start) {
      const scanFence = mapping ? new ModbusScanFence(plan.points) : undefined;
      const relay = await openModbusPeerRelay(physical, scanFence);
      relays.push(relay);
      peer = relay.coordinates;
      if (preparation) relay.release();
    }
    const name = `foundation-scale-${input.channel}`;
    const configuration = {
      name, driverId: driver.id, collectionType: 1, period: plan.period_ms, reportType: singleDevice || snapshot ? 1 : 0,
      connectionPolicy: { connectTimeoutMs: 1000, readTimeoutMs: fieldReadTimeoutMs, writeTimeoutMs: 1000 },
      driverConfig: {
        byteOrder: 0, wordOrder: 0,
        connection: { kind: 'tcp', host: '127.0.0.1', port: peer.port },
      },
    };
    const create = contractRole === 'baseline' ? configuration : {
      name, driver_id: driver.id, collection_type: configuration.collectionType, period: configuration.period,
      report_type: configuration.reportType, connection_policy: {
        connect_timeout_ms: '1000', read_timeout_ms: '1000', write_timeout_ms: '1000',
      }, driver_config: configuration.driverConfig,
    };
    const created = await api.createChannel(token, create);
    if (!created) throw new Error(`Actual channel create refused for ${name}`);
    const channel = (await api('GET', '/api/channel/list', undefined, token)).find(entry => entry.name === name);
    if (!channel) throw new Error(`Actual channel list omitted ${name}`);
    await sampleQuotas(input.channel, 'before');
    if (preparation) {
      if (await physicalReads(peers[0]) !== 0) throw new Error('Modbus collection started before any points were applied');
      await markPreparation('initial');
    }
    let imported;
    try {
      imported = await api.installWorkbook(token, channel.id, await upload(input.path));
    } catch (error) {
      await sampleQuotas(input.channel, 'rejected');
      throw error;
    }
    const devices = await api('GET', `/api/channel/${channel.id}/sub-devices`, undefined, token);
    if (devices.length !== devicesPerChannel) {
      throw new Error(`Actual channel admits ${devices.length} devices instead of ${devicesPerChannel}`);
    }
    const current = await waitFor(async () => {
      const detail = await api('GET', `/api/channel/detail/${channel.id}`, undefined, token);
      return detail.configuration?.state === 'active' &&
        detail.configuration?.appliedRevision === detail.configuration?.desiredRevision && detail.configuration;
    }, 30_000, `matched durable and active revision for ${name}`);
    const item = { id: channel.id, peer: peer.name, actual_devices: devices.map(value => value.id), imported, current, workbook_sha256: input.sha256 };
    if (snapshot || dirty) item.roster = devices.map(row => ({id: row.id, name: contractRole === 'baseline' ? row.deviceName : row.device_name}));
    if (preparation) preparedConfiguration = configuration;
    await writeJson(`channel-${input.channel}-applied.json`, item);
    await sampleQuotas(input.channel, 'applied');
    admitted.push(item);
  }
  const subscribeDevices = (appId, deviceIds) => api('POST', '/api/northward-sub',
    contractRole === 'baseline'
      ? {appId, allDevices: false, deviceIds, priority: 0}
      : {app_id: appId, all_devices: false, device_ids: deviceIds, priority: 0},
    token);
  const app = mapping
    ? await installMapping(api, token, mapping, admitted[0].actual_devices, upload, subscribeDevices)
    : null;
  const dirtyDevice = dirty ? admitted[0].roster.find(row => row.name === 'Modbus reference 1/1') : null;
  if (dirty && !dirtyDevice) throw new Error('The actual change-only device is absent from the registered topology');
  const destinations = sinks
    ? await installDestinations(api, token, sinks, dirtyDevice ? [dirtyDevice.id] : admitted[0].actual_devices, upload, waitFor, subscribeDevices, contractRole)
    : null;
  const readers = monitor ? await subscribeMonitor(api, token, origin, admitted[0].id,
    admitted[0].actual_devices[0], monitor.subscribers, contractRole) : [];
  if (snapshot) {
    const devices = ['snapshot-first', 'snapshot-second'].map(name => admitted[0].roster.find(row => row.name === name));
    if (devices.some(device => !device)) throw new Error('The original two-device roster is incomplete');
    for (const [reader, device] of devices.entries()) {
      readers.push(...await subscribeMonitor(api, token, origin, admitted[0].id, device.id, 1, contractRole, reader));
    }
  }
  const initialResidency = window || preparation || singleDevice || snapshot ? await residentOwners() : null;
  if (relays.length > 0 && !preparation) {
    const before = await Promise.all(peers.map(async peer => {
      const raw = await readFile(join(output, `${peer.name}.jsonl`), 'utf8');
      const early = raw.split('\n').filter(Boolean).map(line => JSON.parse(line))
        .filter(item => item.function !== undefined);
      return { peer: peer.name, requests_before_release: early.length };
    }));
    if (before.some(peer => peer.requests_before_release !== 0)) {
      throw new Error('A physical peer received work before all topologies were active');
    }
    await writeJson('peer-release.json', {
      monotonic_ns: process.hrtime.bigint().toString(),
      before,
      released: relays.map(relay => relay.release()),
    });
  }
  const metric = /^ng_gateway_southward_point_read_total\{([^}]*)\}\s+([\d.eE+]+)$/;
  const confirmed = await waitFor(async () => {
    const response = await fetch(`${origin}/metrics`, { signal: AbortSignal.timeout(3000) });
    if (!response.ok) return false;
    const raw = await response.text();
    const channels = new Set();
    for (const line of raw.split('\n')) {
      const match = metric.exec(line);
      if (!match || !match[1].includes('result="success"') || Number(match[2]) <= 0) continue;
      const channel = /channel_id="(\d+)"/.exec(match[1]);
      if (channel) channels.add(Number(channel[1]));
    }
    return admitted.every(item => channels.has(item.id)) ? raw : false;
  }, 30_000, 'an actual successful collector series in all configured channels');
  await writeFile(join(output, 'accepted.prom'), confirmed, { flag: 'wx' });
  if (preparation) {
    await capturePreparation(api, token, child.pid, admitted[0], preparedConfiguration);
    await writeJson('resident-owners.json', { start: initialResidency, end: await residentOwners() });
  }
  if (dirty) {
    let sample = 0;
    const residency = {};
    const {resources, ...queues} = await observeDelivery(api, token, {...dirty, ...window}, destinations,
      admitted[0].id, waitFor, async () => {
        const side = sample++ === 0 ? 'start' : 'end';
        const response = await fetch(`${origin}/metrics`, { signal: AbortSignal.timeout(3000) });
        if (!response.ok) throw new Error(`Could not read ${side} change-only collector metrics: HTTP ${response.status}`);
        await writeFile(join(output, side + '.prom'), await response.text(), { flag: 'wx' });
        const observed = await processResources(child.pid);
        residency[side] = await residentOwners();
        return observed;
      }, {holdInput: () => holdPhysicalInput(peers[0])});
    await writeJson('process-resources.json', resources);
    await writeJson('delivery-queues.json', queues);
    await writeJson('resident-owners.json', residency);
  } else if (window) {
    await sleep(window.warmup_seconds * 1000);
    const start = await fetch(`${origin}/metrics`, { signal: AbortSignal.timeout(3000) });
    if (!start.ok) throw new Error(`Could not read warmed collector metrics: HTTP ${start.status}`);
    await writeFile(join(output, 'start.prom'), await start.text(), { flag: 'wx' });
    const resources = await processResources(child.pid);
    await sleep(window.measurement_seconds * 1000);
    const end = await fetch(`${origin}/metrics`, { signal: AbortSignal.timeout(3000) });
    if (!end.ok) throw new Error(`Could not read final collector metrics: HTTP ${end.status}`);
    await writeFile(join(output, 'end.prom'), await end.text(), { flag: 'wx' });
    await writeJson('process-resources.json', { start: resources, end: await processResources(child.pid) });
    await writeJson('resident-owners.json', { start: initialResidency, end: await residentOwners() });
  }
  if (mapping) {
    const relay = relays[0];
    const field = {
      points: plan.points, codecTrace, contractRole, readTimeoutMs: fieldReadTimeoutMs,
      finalScan: () => relay.scanFence.park(), physicalReads: () => physicalReads(peers[0]),
      close: () => relay.disconnect(), open: () => relay.release(),
    };
    const observed = await observeMapping(api, token, mapping, app, admitted[0].id, allocatorTrace, waitFor,
      () => processResources(child.pid), command, contractRole, field);
    await writeJson('mapping-revisions.json', { pid: child.pid, app: app.id, revisions: observed.revisions });
    await writeJson('process-resources.json', observed.resources);
    await writeJson('resident-owners.json', { start: initialResidency, end: await residentOwners() });
    const drained = await drainMapping(api, token, mapping, admitted[0].id, app.id, allocatorTrace, waitFor, command, field);
    await writeJson('mapping-drain.json', {beforeSwitch: observed.beforeSwitch, final: drained.offsets});
    await writeJson('mapping-fences.json', {a: observed.cut, b: drained.cut});
  }
  if (fanout) {
    const {resources, ...queues} = await observeDelivery(api, token, fanout, destinations, admitted[0].id, waitFor,
      () => processResources(child.pid), {awaitWindowTail: () => awaitDeliveryWindowTail(peers[0], fanout.acks)});
    await writeJson('process-resources.json', resources);
    await writeJson('delivery-queues.json', queues);
    await writeJson('resident-owners.json', { start: initialResidency, end: await residentOwners() });
  }
  if (monitor || snapshot) {
    const resources = await observeMonitor(readers, monitor ?? snapshot, waitFor, () => processResources(child.pid));
    await writeJson('process-resources.json', resources);
    await writeJson('monitor-clients.json', monitorResults(readers));
    await writeJson('resident-owners.json', { start: initialResidency, end: await residentOwners() });
  }
  settled = await stop(gateway, gatewayExitWaitMs);
  if (settled.code !== 0) throw new Error(`Owned Gateway failed to join: ${JSON.stringify(settled)}`);
  const database = join(runtime, 'data/ng-gateway.db');
  const sql = 'SELECT device.channel_id AS channel_id, count(DISTINCT device.id) AS devices, count(point.id) AS points FROM device LEFT JOIN point ON point.device_id=device.id GROUP BY device.channel_id ORDER BY device.channel_id';
  const readback = await command('sqlite3', ['-readonly', '-json', database, sql], { timeout: 20_000 });
  await writeFile(join(output, 'sqlite-readback.json'), readback.stdout, { flag: 'wx' });
  if (dirty) {
    if (!Number.isSafeInteger(dirtyDevice.id) || dirtyDevice.id <= 0) throw new Error('Invalid installed device identity');
    const points = await command('sqlite3', ['-readonly', '-json', database,
      `SELECT id, key, device_id FROM point WHERE device_id = ${dirtyDevice.id} ORDER BY id`], {timeout: 20_000});
    await writeFile(join(output, 'dirty-points.json'), points.stdout, {flag: 'wx'});
  }
  const native = JSON.parse(readback.stdout);
  if (native.length !== admitted.length || admitted.some(item => !native.some(row =>
    row.channel_id === item.id && row.devices === devicesPerChannel && row.points === pointsPerChannel,
  ))) {
    throw new Error('Physical SQLite rows and actual admitted configuration differ');
  }
  if (await checksum(cfg) !== configurationSha256) {
    throw new Error('The Gateway configuration changed during the observed run');
  }
  await checkArtifacts();
  observationComplete = Boolean(window || preparation || singleDevice || snapshot);
} finally {
  try {
    settled ??= await stop(gateway, gatewayExitWaitMs);
  } finally {
    await Promise.all(relays.map(relay => relay.close()));
    peerExits = await Promise.all(peers.map(async peer => {
      const drain = observationComplete
        ? await observePeerDrain(peer).catch(error => ({ error: error.message }))
        : null;
      const actual = await stop(peer);
      await peer.stdout.close();
      await peer.stderr.close();
      return { peer: peer.name, ...actual, drain };
    }));
    await log.close();
    try {
      await writeJson('process-retirement.json', { gateway: settled, peers: peerExits });
    } finally {
      await rm(runtime, { recursive: true, force: true });
    }
  }
}
if (peerExits.length !== plan.channels.length || peerExits.some(peer => peer.signal !== 'SIGTERM')) {
  throw new Error('An independent input peer did not retire normally');
}
if (observationComplete && peerExits.some(peer => peer.drain !== true)) {
  throw new Error(`Independent Modbus connection retirement was not observed: ${JSON.stringify(peerExits)}`);
}
if (hostMeasurement && (await readFile(measurementStatus, 'utf8')) !== 'complete\n') {
  throw new Error('The Gateway retired but its host measurement did not complete');
}
if (mapping && contractRole === 'candidate' && (await readFile(imageWitness, 'utf8')) !== 'valid\n') {
  throw new Error('The Kafka image could not record the mapping measurement');
}
await writeJson('report.json', {
  state: 'PASSED', scope: mapping ? 'mapped_json_observation' : preparation ? 'collection_prepare_observation' :
    snapshot ? 'snapshot_observation' : monitor ? 'websocket_observation' : fanout ? fanout.scope + '_observation' :
    dirty ? dirty.scope + '_observation' : nativeAbi ? 'native_abi_observation' :
    window ? 'zero_rule_observation' : 'scaled_modbus_admission_preflight',
  role: plan.role,
  ...(hostMeasurement ? { host_observation_sha256: await checksum(measurementStatus) } : {}),
  source_sha256: plan.source_sha256, points: plan.points, channels: admitted,
  configuration_sha256: configurationSha256, artifacts: evidence,
  measured_pairs: 0, ingress_sha256: window || fanout || monitor || snapshot ? await checksum(ingress) : null,
  ...(nativeAbi ? { native_abi_sha256: await checksum(abiTrace) } : {}),
  ...(dirty ? { dirty_sha256: await checksum(dirtyTrace),
    dirty_queue_sha256: await checksum(join(output, 'delivery-queues.json')) } : {}),
  ...(fanout ? { delivery_sha256: await checksum(deliveryTrace),
    delivery_tail_sha256: await checksum(join(output, 'delivery-window-tail.json')) } : {}),
  ...(monitor || snapshot ? { monitor_sha256: await checksum(monitorTrace) } : {}),
  ...(snapshot ? { publications_sha256: await checksum(snapshotPublications), readers_sha256: await checksum(snapshotReads) } : {}),
  ...(preparation ? { preparation_sha256: await checksum(preparationTrace) } : {}),
  ...(preparation?.image_allocations ? { preparation_image_sha256: await checksum(preparationImageTrace) } : {}),
  ...(mapping ? { codec_sha256: await checksum(codecTrace), allocation_sha256: await checksum(allocatorTrace),
    field_fences_sha256: await checksum(join(output, 'mapping-fences.json')) } : {}),
  ...(mapping && contractRole === 'candidate' ? { delivery_sha256: await checksum(mappedDeliveryTrace) } : {}),
});
console.log(`Real ${plan.role} Gateway admitted and collected from ${plan.points} persisted Modbus points`);
