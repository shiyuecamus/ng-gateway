// Configure the actual installed Kafka plugin for the two registered mapping revisions.

import { readFile } from 'node:fs/promises';
import { setTimeout as sleep } from 'node:timers/promises';

function kafkaMapping(recipe, route) {
  return {
    connection: { bootstrapServers: recipe.broker },
    uplink: {
      deviceConnected: { enabled: false },
      deviceDisconnected: { enabled: false },
      attributes: { enabled: false },
      telemetry: {
        enabled: true,
        topic: recipe.topic + '-' + route,
        key: '{{device_id}}',
        payload: {
          mode: 'mapped_json',
          config: {
            batchTime: 'ts_ms',
            points: 'length(data.Telemetry.values)',
            registers: 'data.Telemetry.values[*].value',
            revision: "'" + route + "'",
          },
        },
      },
    },
    downlink: { enabled: false },
  };
}

export async function installMapping(api, token, recipe, devices, upload, subscribeDevices) {
  const probed = await api('POST', '/api/plugin/probe', await upload(recipe.image.path), token);
  if (!probed || !await api('POST', '/api/plugin/install', await upload(recipe.image.path), token)) {
    throw new Error('The actual Kafka image refused probe or installation');
  }
  const plugin = (await api('GET', '/api/plugin/list', undefined, token))
    .find(item => item.pluginType === 'kafka');
  if (!plugin) throw new Error('The original Kafka plugin is absent from the Gateway');
  const app = {
    name: 'foundation-mapped-json',
    description: 'Registered native mapped JSON performance input',
    config: kafkaMapping(recipe, 'a'),
    retryPolicy: {},
  };
  await api('POST', '/api/northward-app', {
    ...app,
    pluginId: plugin.id,
    queuePolicy: {
      latestCapacity: 10_000,
      latestMaxBytes: 64 * 1024 * 1024,
      replyMaxBytes: 64 * 1024 * 1024,
      deliveryMaxInFlight: 16,
      deliveryMaxPayloadBytes: 1024 * 1024,
      deliveryTimeoutMs: 30_000,
      deliveryRetryMs: 1000,
    },
  }, token);
  const installed = (await api('GET', '/api/northward-app/list', undefined, token))
    .find(item => item.name === app.name);
  if (!installed) throw new Error('The actual Kafka mapping application is absent');
  if (!await subscribeDevices(installed.id, devices)) {
    throw new Error('The actual Kafka mapping subscription was not installed');
  }
  return { app, id: installed.id };
}

async function traceCounts(trace, appId) {
  const raw = await readFile(trace, 'utf8');
  const routes = {a: 0, b: 0};
  for (const line of raw.slice(0, raw.lastIndexOf('\n')).split('\n').filter(Boolean)) {
    const fields = line.split('\t');
    if (fields[2] !== String(appId) || fields[7] !== '1' || !Object.hasOwn(routes, fields[8])) {
      throw new Error('The selected Kafka application emitted an unsuccessful encoding');
    }
    routes[fields[8]] += 1;
  }
  return routes;
}

async function brokerOffset(command, recipe, route) {
  const topic = recipe.topic + '-' + route;
  const result = await command('docker', ['exec', recipe.broker_container, '/opt/kafka/bin/kafka-get-offsets.sh',
    '--bootstrap-server', 'localhost:9092', '--topic', topic, '--time', '-1'], {timeout: 10000});
  const prefix = topic + ':0:';
  const line = result.stdout.trim();
  if (!line.startsWith(prefix) || !/^\d+$/.test(line.slice(prefix.length))) {
    throw new Error('The independent Kafka CLI did not report the expected partition');
  }
  return Number(line.slice(prefix.length));
}

async function setCollection(api, token, channelId, status, waitFor) {
  const state = status === 0 ? 'active' : 'disabled';
  if (!await api('PUT', '/api/channel/change-status', {id: channelId, status}, token)) {
    throw new Error('The selected fixture channel did not change status');
  }
  await waitFor(async () => {
    const channel = await api('GET', '/api/channel/detail/' + channelId, undefined, token);
    return channel.status === status && channel.configuration?.state === state &&
      channel.configuration.appliedRevision === channel.configuration.desiredRevision;
  }, 20000, 'the fixture channel configuration to become durably ' + state);
}

async function waitForDrain(command, recipe, trace, appId, routes, waitFor) {
  let last;
  try {
    return await waitFor(async () => {
      const entries = await Promise.all(routes.map(async route =>
        [route, await brokerOffset(command, recipe, route)]));
      const offsets = Object.fromEntries(entries);
      const completed = await traceCounts(trace, appId);
      last = {offsets, completed};
      return routes.every(route => offsets[route] > 0 && offsets[route] === completed[route]) && completed;
    }, 25000, 'the original Kafka topics to catch up with their completed encodings');
  } catch (cause) {
    throw new Error('Kafka drain failed. Last observed state ' + JSON.stringify(last ?? {}), {cause});
  }
}

async function finalEncoding(trace, route, appId, cut, field) {
  const allocations = await readFile(trace, 'utf8');
  const active = allocations.slice(0, allocations.lastIndexOf('\n')).split('\n')
    .map(line => line.split('\t')).filter(row => row[2] === String(appId) && row[7] === '1' && row[8] === route
      && Number(row[9]) >= cut.first_request_ms && Number(row[9]) <= cut.next_scan_ms);
  if (field.contractRole === 'baseline') {
    // Each frozen encoder submission contains the complete device.
    return Math.max(0, ...active.map(row => Number(row[9])));
  }
  const encoded = await readFile(field.codecTrace, 'utf8');
  const fragments = new Map();
  for (const line of encoded.slice(0, encoded.lastIndexOf('\n')).split('\n')) {
    const row = line.split('\t');
    if (row[0] === 'encode' && row[3] === String(appId) && Number(row[9]) >= cut.first_request_ms) {
      fragments.set(row[9] + '/' + row[10], Number(row[4]));
    }
  }
  const totals = new Map();
  for (const row of active) {
    const points = fragments.get(row[9] + '/' + row[10]);
    if (points !== undefined) totals.set(row[9], (totals.get(row[9]) ?? 0) + points);
  }
  return Math.max(0, ...[...totals].filter(([, count]) => count === field.points).map(([ts]) => Number(ts)));
}

async function finishSource(api, token, field, appId, channelId, trace, route, waitFor) {
  // Finish one new, independently witnessed scan. Keep the source and its route active
  // while waiting for that exact terminal batch and for the sink's broker acknowledgements.
  const cut = await field.finalScan();
  if (await field.physicalReads() !== cut.last_read) throw new Error('Independent Modbus read counter differs at cutoff');
  const published = await waitFor(async () => {
    const timestamp = await finalEncoding(trace, route, appId, cut, field);
    if (!timestamp) return false;
    const queue = await api('GET', '/api/system/resource-quotas/apps/' + appId + '/delivery-queue', undefined, token);
    if (queue?.progress?.hasPendingWork !== false || BigInt(queue.progress.completions.brokerAcknowledged) === 0n) {
      return false;
    }
    return {timestamp, completions: queue.progress.completions.brokerAcknowledged};
  }, field.readTimeoutMs, 'the last physical scan on active Kafka route ' + route + ' to reach broker confirmation');
  try {
    await setCollection(api, token, channelId, 1, waitFor);
  } finally {
    // The field input is already sealed. Let the governed channel stop own the disconnect.
    field.close();
  }
  return {...cut, confirmed_timestamp_ms: published.timestamp, acknowledged_operations: String(published.completions)};
}

export async function observeMapping(api, token, recipe, app, channelId, allocatorTrace, waitFor, sampleResources, command, contractRole, field) {
  const state = async () => {
    const row = await api('GET', '/api/northward-app/detail/' + app.id, undefined, token);
    if (contractRole === 'baseline') return row;
    return {desiredRevision: row.desired_revision, appliedRevision: row.applied_revision,
      configurationState: row.configuration_state};
  };
  const emitted = async route => (await traceCounts(allocatorTrace, app.id))[route] > 0;
  await waitFor(() => emitted('a'), 25_000, 'the original mapped Kafka encoding');
  await sleep(recipe.warmup_seconds * 1000);
  const start = await sampleResources();
  await sleep(recipe.measurement_seconds * 1000);
  const end = await sampleResources();
  const before = await state();
  if (before.configurationState !== 'active' ||
      before.appliedRevision !== before.desiredRevision) {
    throw new Error('The first mapped Kafka configuration does not match its durable revision');
  }
  const revision = before.desiredRevision;
  // Retire the first route's work before replacing its application owner.
  const cut = await finishSource(api, token, field, app.id, channelId, allocatorTrace, 'a', waitFor);
  const beforeSwitch = await waitForDrain(command, recipe, allocatorTrace, app.id, ['a'], waitFor);
  if (!await api('PUT', '/api/northward-app', {
    ...app.app, id: app.id, expectedRevision: revision, config: kafkaMapping(recipe, 'b'),
  }, token)) throw new Error('The changed Kafka route revision was refused');
  const after = await waitFor(async () => {
    const current = await state();
    return current?.configurationState === 'active' && current.appliedRevision === current.desiredRevision &&
      BigInt(current.desiredRevision) > BigInt(revision) && current;
  }, 30_000, 'the changed Kafka configuration to become durable and active');
  field.open();
  await setCollection(api, token, channelId, 0, waitFor);
  await waitFor(() => emitted('b'), 25_000, 'the changed mapped Kafka encoding');
  await waitFor(async () => (await brokerOffset(command, recipe, 'b')) > 0,
    25_000, 'the independent broker to persist a mapped record for the new revision');
  return { revisions: [before, after].map(({ desiredRevision, appliedRevision, configurationState }) =>
    ({ desiredRevision, appliedRevision, configurationState })), beforeSwitch: beforeSwitch.a, cut,
    resources: { start, end } };
}

export async function drainMapping(api, token, recipe, channelId, appId, trace, waitFor, command, field) {
  const cut = await finishSource(api, token, field, appId, channelId, trace, 'b', waitFor);
  const offsets = await waitForDrain(command, recipe, trace, appId, ['a', 'b'], waitFor);
  return {cut, offsets};
}
