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


const canonical = value => typeof value === 'string' && /^(?:0|[1-9]\d{0,19})$/.test(value) && BigInt(value) < 1n << 64n;
const uuid = value => typeof value === 'string' && /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(value);

// The independent workload reads only telemetry. A receipt is derived from
// the state installed by this reader, never by echoing a received header.
export class MonitorReader {
  constructor(id, channel, device) {
    this.id = id;
    this.device = device;
    this.channel = channel;
    this.entries = new Map();
    this.version = null;
    this.pending = null;
  }

  grant(reply) {
    if (this.subscription || !uuid(reply.subscription_id) || reply.request_id !== this.id ||
        reply.type !== 'subscribed' || reply.devices.length !== 1) throw new Error('Invalid reader grant');
    const [window] = reply.devices;
    if (window.device_id !== this.device || window.channel_id !== this.channel ||
        !canonical(window.activation_generation) || window.activation_generation === '0' ||
        !Number.isInteger(window.selected) || window.selected < 1 || window.selected > 100000 ||
        window.selected !== window.matched) throw new Error('Invalid reader selection');
    this.subscription = reply.subscription_id;
    this.generation = window.activation_generation;
    this.selected = window.selected;
  }

  apply(message) {
    const {header: h, changes, boundary} = message;
    if (!this.subscription || message.type !== 'fragment' || h.request_id !== this.id ||
        h.subscription_id !== this.subscription || h.activation_generation !== this.generation ||
        h.meta.id !== this.device || h.meta.channel_id !== this.channel || !uuid(h.transfer_id) ||
        !canonical(h.version) || !['snapshot', 'delta'].includes(h.transfer.kind) ||
        !['last', 'more'].includes(boundary) || !Array.isArray(changes) ||
        h.totals.client !== 0 || h.totals.server !== 0 || h.totals.shared !== 0 ||
        !Number.isInteger(h.totals.telemetry) || h.totals.telemetry < 0 ||
        h.totals.telemetry > this.selected || h.part >= 4096) throw new Error('Invalid monitor identity or coverage');
    const delta = h.transfer.kind === 'delta';
    const total = h.totals.telemetry;
    if ((delta && (!total || this.version === null || this.version !== h.transfer.base_version)) ||
        (this.version !== null && BigInt(h.version) <= BigInt(this.version)) ||
        this.last === h.transfer_id) throw new Error('Invalid monitor version or transfer');
    const state = this.pending ?? {
      part: 0, offset: 0, total, delta, version: h.version, transfer: h.transfer_id,
      lastSlot: -1, entries: delta ? new Map(this.entries) : new Map(), name: h.meta.device_name,
      time: h.last_update,
    };
    if (state.transfer !== h.transfer_id || state.version !== h.version || state.part !== h.part ||
        state.offset !== h.offset || state.total !== total || state.delta !== delta ||
        state.name !== h.meta.device_name || state.time !== h.last_update ||
        (!changes.length && (total || h.part))) throw new Error('Noncontiguous monitor transfer');
    for (const change of changes) {
      const {op, slot, scope, sample} = change;
      if (op !== 'upsert' || scope !== 'telemetry' || !Number.isInteger(slot) ||
          slot <= state.lastSlot || slot >= this.selected || typeof sample.point_key !== 'string' ||
          !Number.isInteger(sample.point_id) || sample.point_id <= 0 ||
          sample.freshness !== 'current' || !Number.isInteger(sample.value) ||
          sample.value < 0 || sample.value > 65535) throw new Error('Invalid current register observation');
      const old = state.entries.get(slot);
      if (old && (old.point_id !== sample.point_id || old.point_key !== sample.point_key)) {
        throw new Error('Register identity changed inside a generation');
      }
      state.entries.set(slot, sample);
      state.lastSlot = slot;
      state.offset++;
    }
    if (state.offset > total || (boundary === 'last') !== (state.offset === total)) {
      throw new Error('Truncated or excessive monitor coverage');
    }
    const evidence = {
      activation_generation: this.generation, subscription_id: this.subscription,
      transfer_id: state.transfer, version: state.version, base_version: delta ? this.version : null,
      offset: h.offset, part: state.part++, entries: changes.length, total,
    };
    let value = null;
    if (boundary === 'last') {
      const keys = new Set();
      const ids = new Set();
      for (const entry of state.entries.values()) {
        if (keys.has(entry.point_key) || ids.has(entry.point_id)) throw new Error('Duplicate monitored point');
        keys.add(entry.point_key);
        ids.add(entry.point_id);
        if (entry.point_key === POINT_KEY) value = entry.value;
      }
      this.version = state.version;
      this.last = state.transfer;
      this.entries = state.entries;
      this.pending = null;
    } else {
      this.pending = state;
    }
    const receipt = {transfer_id: state.transfer, part: h.part, state: this.pending ? 'staged' : 'applied'};
    return {receipt, value, evidence: {...evidence, state: receipt.state}};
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
    const receiver = role === 'candidate' ? new MonitorReader(id, channel, device) : null;
    if (receiver && ticket.protocol !== 'ng-gateway-stream.v2') {
      client.close();
      throw new Error('Expected the current monitor subprotocol');
    }
    const reader = {client, number, id, requestKey, receiver, sequence: 0n, subscribed: false, batches: []};
    readers.push(reader);
    const reply = once(client, 'message', {signal: AbortSignal.timeout(4000)});
    client.addEventListener('open', () => client.send(JSON.stringify({
      type: 'subscribe', [requestKey]: id, [channelKey]: channel, [devicesKey]: [device],
      ...(receiver ? {selection: {kind: 'all'}} : {}),
    })));
    client.addEventListener('error', () => { reader.error = 'The authorized WebSocket transport failed'; });
    client.addEventListener('close', event => { reader.close = event.code; });
    client.addEventListener('message', event => {
      try {
        if (reader.error) return;
        const bytes = Buffer.byteLength(event.data, 'utf8');
        if (receiver && (bytes > 1048576 || client.protocol !== ticket.protocol)) throw new Error('Invalid candidate transport');
        const frame = JSON.parse(event.data);
        if (frame.type === 'error') throw new Error(String(frame.code) + ' ' + String(frame.message ?? '').slice(0, 400));
        if (frame.type === 'subscribed') {
          if (frame[requestKey] === id + '-retire') {
            reader.unsubscribed = receiver ? frame.devices.length === 0 && !receiver.pending :
              frame[devicesKey].length === 0;
          } else if (receiver) {
            receiver.grant(frame);
            reader.subscribed = true;
          } else {
            reader.subscribed = frame[requestKey] === id && frame[devicesKey].length === 1 &&
              frame[devicesKey][0] === device;
          }
        } else if (frame.type === 'batch') {
          if (!reader.subscribed || reader.unsubscribed || !canonical(frame.sequence) ||
              BigInt(frame.sequence) !== reader.sequence + 1n || frame.messages.length !== 1 ||
              reader.batches.length >= MAX_BATCHES) {
            throw new Error('An original monitor sequence exceeded its observed coordinate');
          }
          const [frameMsg] = frame.messages;
          const received_ns = process.hrtime.bigint().toString();
          let accepted;
          let ack;
          if (receiver) {
            const {receipt, value, evidence} = receiver.apply(frameMsg);
            accepted = {value, evidence};
            ack = {type: 'ack', sequence: frame.sequence, receipts: [receipt]};
          } else {
            // The immutable benchmark reference is intentionally measured in its original grammar.
            if (frameMsg.type !== 'snapshot' || frameMsg[requestKey] !== id ||
                frameMsg.meta.id !== device || !frameMsg.telemetry) throw new Error('Unexpected historical reference');
            const sample = frameMsg.telemetry[POINT_KEY];
            if (sample && (sample.freshness !== 'current' || !Number.isInteger(sample.value))) {
              throw new Error('Archived reference omitted the physical register');
            }
            accepted = {value: sample?.value ?? null};
            ack = {type: 'ack', sequence: frame.sequence};
          }
          reader.batches.push({sequence: frame.sequence, bytes, received_ns, ...accepted});
          reader.sequence = BigInt(frame.sequence);
          client.send(JSON.stringify(ack));
        } else throw new Error('Unexpected monitor control frame');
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
    await waitFor(() => ready() && readers.every((reader, index) => reader.sequence > last[index] && !reader.receiver?.pending), 3000,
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
