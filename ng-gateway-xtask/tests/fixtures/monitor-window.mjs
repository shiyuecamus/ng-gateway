// Independent monitor acceptance for one granted telemetry selection.
// The fixture supplies selected physical slots and expected samples by source
// version. Neither the arrival clock nor another device chooses the value.
import assert from 'node:assert/strict';

const decimal = (value) =>
  typeof value === 'string' && /^[1-9]\d{0,19}$/.test(value) && BigInt(value) < 1n << 64n;

export class MonitorWindow {
  #grant;
  #expected;
  #selected;
  #stage;
  #pending;
  #failed;
  #transfers = new Set();
  #view = new Map();
  #version = null;

  constructor(request, grant, selected, expected) {
    assert.equal(grant.type, 'subscribed');
    assert.equal(grant.request_id, request.request_id);
    assert.ok(grant.subscription_id && grant.devices.length === 1);
    const [device] = grant.devices;
    assert.deepEqual(request.device_ids, [device.device_id]);
    assert.equal(request.channel_id, device.channel_id);
    assert.ok(decimal(device.activation_generation));
    this.#grant = {
      request: grant.request_id,
      subscription: grant.subscription_id,
      channel_id: device.channel_id,
      device_id: device.device_id,
      selected: device.selected,
      activation_generation: device.activation_generation,
    };
    this.#selected = new Set(selected);
    assert.equal(this.#selected.size, device.selected);
    assert.ok(this.#selected.size > 0 && this.#selected.size <= 500);
    assert.ok([...this.#selected].every((slot) => Number.isSafeInteger(slot) && slot >= 0));
    this.#expected = expected;
  }

  get version() {
    return this.#version;
  }

  // A failed transition invalidates the observation even if a later baseline
  // would replace the bad row, or if a socket callback catches the exception.
  receive(frame) {
    try {
      assert.ok(!this.#failed && !this.#pending, 'Unresolved window observation');
      const { header: h, changes, boundary } = frame;
      const grant = this.#grant;
      assert.equal(frame.type, 'fragment');
      assert.equal(h.request_id, grant.request);
      assert.equal(h.subscription_id, grant.subscription);
      assert.equal(h.activation_generation, grant.activation_generation);
      assert.equal(h.meta.id, grant.device_id);
      assert.equal(h.meta.channel_id, grant.channel_id);
      assert.ok(decimal(h.version) && BigInt(h.version) > BigInt(this.#version ?? 0));
      assert.ok(['snapshot', 'delta'].includes(h.transfer.kind));
      assert.ok(['more', 'last'].includes(boundary));
      const delta = h.transfer.kind === 'delta';
      if (delta) {
        assert.ok(this.#version);
        assert.equal(h.transfer.base_version, this.#version);
      }
      const total = h.totals.telemetry;
      assert.deepEqual([h.totals.client, h.totals.shared, h.totals.server], [0, 0, 0]);
      assert.ok(Number.isInteger(total) && total > 0 && total <= grant.selected);
      if (!delta) assert.equal(total, grant.selected);
      if (!this.#stage) {
        assert.ok(h.transfer_id && !this.#transfers.has(h.transfer_id));
        this.#transfers.add(h.transfer_id);
        this.#stage = {
          version: h.version,
          transfer: h.transfer_id,
          total,
          delta,
          part: 0,
          offset: 0,
          previous: -1,
          rows: delta ? new Map(this.#view) : new Map(),
        };
      }
      const stage = this.#stage;
      assert.deepEqual(
        [h.version, h.transfer_id, total, delta, h.part, h.offset],
        [stage.version, stage.transfer, stage.total, stage.delta, stage.part, stage.offset],
      );
      assert.ok(changes.length > 0);
      for (const { op, slot, scope, sample } of changes) {
        assert.equal(op, 'upsert');
        assert.equal(scope, 'telemetry');
        assert.ok(this.#selected.has(slot) && slot > stage.previous);
        stage.previous = slot;
        stage.rows.set(slot, {
          id: sample.point_id,
          key: sample.point_key,
          type: sample.value_type,
          quality: sample.source_quality.validity,
          freshness: sample.freshness,
          value: sample.value,
        });
        stage.offset++;
      }
      const last = boundary === 'last';
      assert.ok(stage.offset <= total);
      assert.equal(last, stage.offset === total);
      this.#pending = { transfer_id: stage.transfer, part: stage.part, state: last ? 'applied' : 'staged' };
    } catch (error) {
      this.#failed ??= error;
      throw error;
    }
  }

  acknowledge(receipt) {
    try {
      assert.ok(!this.#failed && this.#pending, 'No matching window fragment');
      assert.deepEqual(receipt, this.#pending);
      const stage = this.#stage;
      this.#pending = null;
      stage.part++;
      if (receipt.state === 'applied') {
        // This includes every unchanged row retained by a delta. A missing
        // transition cannot be concealed by a correct value in slot zero.
        for (const slot of this.#selected) {
          const expected = this.#expected(stage.version, slot);
          assert.ok(expected, 'No independent state at this version');
          assert.deepEqual(stage.rows.get(slot), expected, 'Slot ' + slot + ' at ' + stage.version);
        }
        this.#view = stage.rows;
        this.#version = stage.version;
        this.#stage = null;
      }
      return this.#version;
    } catch (error) {
      this.#failed ??= error;
      throw error;
    }
  }

  finish() {
    if (this.#failed) throw this.#failed;
    assert.ok(!this.#pending && !this.#stage && this.#version, 'Missing applied window');
    return this.#version;
  }
}

// The gateway's transport record includes distinct failure and retirement
// columns. Only an independently nominated slow reader may fail on purpose.
export function verifyMonitorExits(records, requests, timedOut = []) {
  assert.equal(new Set(requests).size, requests.length);
  const open = new Set(requests);
  const blocked = new Set(timedOut);
  for (const row of records) {
    assert.equal(row.length, 8);
    const [event, , reader, , , , failed, retired] = row;
    assert.equal(event, 'closed');
    assert.ok(open.delete(reader), 'Unexpected or duplicate monitor close');
    assert.equal(failed, blocked.delete(reader) ? 'true' : 'false');
    assert.equal(retired, 'true');
  }
  assert.equal(open.size, 0);
  assert.equal(blocked.size, 0);
}
