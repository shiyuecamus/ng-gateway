import { stat } from 'node:fs/promises';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

export async function installDestinations(api, token, fixture, devices, upload, waitFor) {
  if (!await api('POST', '/api/plugin/install', await upload(fixture.image.path), token)) {
    throw new Error('The actual ThingsBoard image failed installation');
  }
  const payloadLimit = ['sparse_dirty', 'fixed_dirty'].includes(fixture.scope) ? 32768 : 262144;
  const plugin = (await api('GET', '/api/plugin/list', undefined, token)).find(row => row.pluginType === 'thingsboard');
  if (!plugin) throw new Error('The installed ThingsBoard image was absent');
  const names = fixture.ports.map((_, index) => 'p01-fan-out-' + index);
  for (let index = 0; index < names.length; ++index) {
    const created = await api('POST', '/api/northward-app', {
      pluginId: plugin.id, name: names[index],
      config: {connection: {mode: 'none', host: '127.0.0.1', port: fixture.ports[index],
        client_id: fixture.client_prefix + '-' + index},
        communication: {qos: 1}},
      retryPolicy: {},
      queuePolicy: {latestCapacity: 10000, latestMaxBytes: 33554432, deliveryMaxInFlight: 16,
        deliveryMaxPayloadBytes: payloadLimit, deliveryTimeoutMs: 30000, deliveryRetryMs: 1000},
    }, token);
    if (!created) throw new Error('The independent ThingsBoard application was refused');
  }
  const apps = (await api('GET', '/api/northward-app/list', undefined, token))
    .filter(row => names.includes(row.name));
  if (apps.length !== names.length) throw new Error('The actual app roster was incomplete');
  for (const app of apps) {
    if (!await api('POST', '/api/northward-sub', {appId: app.id, allDevices: false, deviceIds: devices, priority: 0}, token)) {
      throw new Error('The selected device was not subscribed by the installed application');
    }
  }
  await waitFor(async () => {
    const current = (await api('GET', '/api/northward-app/list', undefined, token))
      .filter(row => names.includes(row.name));
    return current.length === names.length && current.every(row => row.connectionState?.phase === 'Connected');
  }, 15000, 'all actual independent destinations to be connected');
  return names.map(name => {
    const app = apps.find(row => row.name === name);
    return {id: app.id, name};
  });
}

export async function observeDelivery(api, token, fixture, apps, channelId, waitFor, resources, holdInput) {
  async function readQueues() {
    const queues = [];
    for (const {id} of apps) {
      queues.push(await api('GET', '/api/system/resource-quotas/apps/' + id + '/delivery-queue', undefined, token));
    }
    return queues;
  }
  async function atLeastOneAck() {
    const files = await Promise.all(apps.map((_, lane) => stat(join(fixture.acks, `lane-${lane}.jsonl`))));
    return files.every(file => file.isFile() && file.size > 0);
  }
  await waitFor(atLeastOneAck, 20000, 'an original MQTT acknowledgement for every selected destination');
  const initial = await waitFor(async () => {
    const queues = await readQueues();
    return queues.every(row => row?.progress && BigInt(row.progress.completions.brokerAcknowledged) > 0n) && queues;
  }, 3000, 'initial acknowledgement progress in each installed queue');
  await sleep(fixture.warmup_seconds * 1000);
  const start = await resources();
  await sleep(fixture.measurement_seconds * 1000);
  const end = await resources();
  const final = await waitFor(async () => {
    const queues = await readQueues();
    return queues.every(row => row?.progress) && queues;
  }, 3000, 'actual queue snapshots before retiring the input');
  if (holdInput) {
    await holdInput();
  } else {
    if (!await api('PUT', '/api/channel/change-status', {id: channelId, status: 1}, token)) {
      throw new Error('The selected test channel did not stop admitting new input');
    }
    await waitFor(async () => {
      const channel = await api('GET', '/api/channel/detail/' + channelId, undefined, token);
      return channel.status === 1 && channel.configuration?.state === 'disabled' &&
        channel.configuration.desiredRevision === channel.configuration.appliedRevision;
    }, 20000, 'the selected test channel disable to become durable');
  }
  const drained = await waitFor(async () => {
    const queues = await readQueues();
    return queues.every(value => value?.progress?.hasPendingWork === false) && queues;
  }, 25000, 'all original destinations to retire their accepted deliveries');
  return {apps, initial, final, drained, resources: {start, end}};
}
