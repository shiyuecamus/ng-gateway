import assert from 'node:assert/strict';
import { once } from 'node:events';
import test from 'node:test';
import { ModbusScanFence } from '../verification/performance/modbus-scan-fence.mjs';

function read(transaction, address, quantity) {
  const bytes = Buffer.alloc(12);
  bytes.writeUInt16BE(transaction);
  bytes.writeUInt16BE(6, 4);
  bytes[6] = 1;
  bytes[7] = 3;
  bytes.writeUInt16BE(address, 8);
  bytes.writeUInt16BE(quantity, 10);
  return bytes;
}

test('the complete final scan crosses the relay once and the next scan stays sealed', async () => {
  const gate = new ModbusScanFence(200);
  const pipe = gate.requests();
  const seen = [];
  pipe.on('data', bytes => seen.push(bytes.readUInt16BE(0)));
  const first = read(1, 0, 120);
  pipe.write(first.subarray(0, 3));
  pipe.write(first.subarray(3));
  const cut = gate.park();
  const next = Buffer.concat([read(2, 120, 80), read(3, 0, 120), read(4, 120, 80), read(5, 0, 120)]);
  pipe.write(next.subarray(0, 17));
  pipe.write(next.subarray(17));
  const witness = await cut;
  assert.deepEqual([witness.first_read, witness.last_read], [3, 4]);
  assert.ok(witness.next_scan_ms >= witness.first_request_ms);
  pipe.write(read(6, 120, 80));
  assert.deepEqual(seen, [1, 2, 3, 4]);
  pipe.destroy();
  gate.open();
  const reopened = gate.requests();
  reopened.on('data', bytes => seen.push(bytes.readUInt16BE(0)));
  reopened.end(read(7, 0, 120));
  assert.deepEqual(seen, [1, 2, 3, 4, 7]);
});

test('a gap in the physical final scan rejects the pending cutoff', async () => {
  const gate = new ModbusScanFence(200);
  const pipe = gate.requests();
  pipe.resume();
  const failed = once(pipe, 'error');
  const cut = assert.rejects(gate.park(), /gap or repeated register/);
  pipe.write(Buffer.concat([read(1, 0, 120), read(2, 121, 79)]));
  await cut;
  const [error] = await failed;
  assert.match(error.message, /gap or repeated register/);
});


test('invalid MBAP input cannot be erased by reopening the fixture', async () => {
  const gate = new ModbusScanFence(100);
  const pipe = gate.requests();
  pipe.resume();
  const failed = once(pipe, 'error');
  const bad = read(1, 0, 100);
  bad.writeUInt16BE(7, 4);
  pipe.write(bad);
  await failed;
  assert.throws(() => gate.open(), /Invalid MBAP/);
  assert.throws(() => gate.park(), /Invalid MBAP/);
});
