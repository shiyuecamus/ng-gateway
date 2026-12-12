import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createConnection, createServer } from 'node:net';
import test from 'node:test';
import { openModbusPeerRelay } from '../verification/performance/modbus-peer-relay.mjs';

test('suspending the relay refuses new TCP sessions until the same listener resumes', { timeout: 5_000 }, async () => {
  const physicalSessions = new Set();
  let opened = 0;
  const peer = createServer(socket => {
    opened++;
    physicalSessions.add(socket);
    socket.once('close', () => physicalSessions.delete(socket));
    socket.on('data', data => socket.write(data));
  });
  peer.listen(0, '127.0.0.1');
  await once(peer, 'listening');
  const relay = await openModbusPeerRelay({ name: 'independent-peer', port: peer.address().port });
  const endpoint = { port: relay.coordinates.port, host: '127.0.0.1' };
  const clients = [];
  async function send(message) {
    const client = createConnection(endpoint);
    clients.push(client);
    await once(client, 'connect');
    const echoed = once(client, 'data');
    client.write(message);
    assert.deepEqual((await echoed)[0], Buffer.from(message));
    return client;
  }

  try {
    relay.release();
    const original = await send('original transport');
    const originalClosed = once(original, 'close');
    await relay.suspend();
    await originalClosed;

    const duringCut = createConnection(endpoint);
    clients.push(duringCut);
    const [failure] = await once(duringCut, 'error');
    assert.equal(failure.code, 'ECONNREFUSED');
    assert.equal(opened, 1);

    await relay.resume();
    await send('new transport');
    assert.equal(opened, 2);
  } finally {
    for (const client of clients) client.destroy();
    await relay.close();
    const retired = once(peer, 'close');
    peer.close();
    for (const connection of physicalSessions) connection.destroy();
    await retired;
  }
});
