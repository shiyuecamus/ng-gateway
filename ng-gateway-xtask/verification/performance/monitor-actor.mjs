import { once } from 'node:events';
import { setTimeout as sleep } from 'node:timers/promises';

import { referenceReader } from './archive/observer.mjs';

const POINT_KEY = 'slow-sink-register';
const MAX_BATCHES = 192;

// A frozen binary records only labels understood by its compiled observer.
export function monitorRequestId(role, number) {
  if (!Number.isSafeInteger(number) || number < 0 || number >= 128) {
    throw new RangeError('Unexpected monitor reader ordinal');
  }
  switch (role) {
    case 'baseline': return referenceReader(number);
    case 'candidate': return 'foundation-' + number;
    default: throw new Error('Unknown monitor observer role');
  }
}

export async function subscribeMonitor(api, token, origin, channel, device, subscribers, role, offset = 0) {
  const [requestKey, channelKey, devicesKey] = role === 'baseline'
    ? ['requestId', 'channelId', 'deviceIds']
    : ['request_id', 'channel_id', 'device_ids'];
  const readers = [];
  async function openReader(number) {
    const ticket = await api('POST', '/api/auth/ws-ticket', {endpoint: 'monitor'}, token);
    const client = new WebSocket(origin.replace('http:', 'ws:') + '/api/ws/monitor', {
      protocols: [ticket.protocol, role === 'baseline' ? ticket.ticketProtocol : ticket.ticket_protocol], headers: {Origin: origin},
    });
    const id = monitorRequestId(role, number);
    const reader = {client, number, id, requestKey, sequence: 0n, subscribed: false, batches: []};
    readers.push(reader);
    const reply = once(client, 'message', {signal: AbortSignal.timeout(4000)});
    client.addEventListener('open', () => client.send(JSON.stringify({
      type: 'subscribe', [requestKey]: id, [channelKey]: channel, [devicesKey]: [device],
    })));
    client.addEventListener('error', () => { reader.error = 'The authorized WebSocket transport failed'; });
    client.addEventListener('close', event => { reader.close = event.code; });
    client.addEventListener('message', event => {
      try {
        const frame = JSON.parse(event.data);
        if (frame.type === 'error') throw new Error(String(frame.code) + ' ' + String(frame.message ?? '').slice(0, 400));
        if (frame.type === 'subscribed') {
          if (frame[requestKey] === id + '-retire') {
            reader.unsubscribed = frame[devicesKey].length === 0;
          } else {
            reader.subscribed = frame[requestKey] === id && frame[devicesKey].length === 1 &&
              frame[devicesKey][0] === device;
          }
        } else if (frame.type === 'batch') {
          if (BigInt(frame.sequence) !== reader.sequence + 1n || frame.messages.length !== 1 ||
              reader.batches.length >= MAX_BATCHES) {
            throw new Error('An original monitor sequence exceeded its observed coordinate');
          }
          const [frameMsg] = frame.messages;
          const isCurrentUpdate = frameMsg.type === 'snapshot' || (role !== 'baseline' && frameMsg.type === 'delta');
          if (!isCurrentUpdate || frameMsg[requestKey] !== id || frameMsg.meta.id !== device) {
            throw new Error('Monitor received a different authorized device or lease');
          }
          const telemetryMap = frameMsg.type === 'delta' ? frameMsg.telemetry_upserts : frameMsg.telemetry;
          const sample = telemetryMap[POINT_KEY];
          if (sample && (sample.freshness !== 'current' || !Number.isInteger(sample.value))) {
            throw new Error('Monitor lost the actual current register sample');
          }
          reader.batches.push({
            sequence: frame.sequence, bytes: Buffer.byteLength(event.data, 'utf8'), value: sample?.value ?? null,
            received_ns: process.hrtime.bigint().toString(),
          });
          reader.sequence = BigInt(frame.sequence);
          client.send(JSON.stringify({type: 'ack', sequence: frame.sequence}));
        }
      } catch (error) {
        reader.error = String(error.message);
      }
    });
    await reply;
    if (reader.error || !reader.subscribed) {
      throw new Error(reader.error ?? 'The original monitor did not confirm its subscription');
    }
  }
  try {
    for (let index = 0; index < subscribers; ++index) await openReader(offset + index);
    return readers;
  } catch (error) {
    for (const reader of readers) reader.client.close(1000);
    throw error;
  }
}

export async function observeMonitor(readers, fixture, waitFor, resources) {
  const ready = () => {
    const fault = readers.find(reader => reader.error || reader.close !== undefined);
    if (fault) throw new Error(fault.error ?? 'An authorized monitor left before retiring');
    return readers.every(reader => reader.batches.some(batch => batch.value !== null));
  };
  try {
    await waitFor(ready, 8000, 'original current register values on every approved monitor');
    await sleep(fixture.warmup_seconds * 1000);
    const start = await resources();
    await sleep(fixture.measurement_seconds * 1000);
    const end = await resources();
    ready();
    const last = readers.map(reader => reader.sequence);
    await waitFor(() => ready() && readers.every((reader, index) => reader.sequence > last[index]), 3000,
      'a final original monitor batch after the measured window');
    for (const reader of readers) {
      reader.client.send(JSON.stringify({type: 'unsubscribe', [reader.requestKey]: reader.id + '-retire'}));
    }
    await waitFor(() => ready() && readers.every(reader => reader.unsubscribed), 5000,
      'authorized monitor unsubscribe with every preceding acknowledgement processed');
    return {start, end};
  } finally {
    for (const reader of readers) reader.client.close(1000);
    await waitFor(() => readers.every(reader => reader.client.readyState === WebSocket.CLOSED),
      6000, 'the original independent monitor transports to retire');
  }
}

export function monitorResults(readers) {
  const result = readers.map(({number, id, sequence, subscribed, unsubscribed, error, close, batches}) => ({
    number, id, sequence: sequence.toString(), subscribed, unsubscribed, error: error ?? null, close, batches,
  })).sort((first, second) => first.number - second.number);
  if (result.some(reader => reader.error !== null || reader.close !== 1000)) {
    throw new Error('An original monitor client did not close successfully');
  }
  return result;
}
