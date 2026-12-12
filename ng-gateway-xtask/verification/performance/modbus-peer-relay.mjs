// Own the Gateway-facing listener and the connections to the independent Modbus peer.
import { once } from 'node:events';
import { createConnection, createServer } from 'node:net';

export async function openModbusPeerRelay(peer, scanFence) {
  let forwarding = false;
  const parked = new Set();
  const sockets = new Set();
  const server = createServer({ pauseOnConnect: true }, client => {
    sockets.add(client);
    client.once('error', () => client.destroy());
    client.once('close', () => {
      sockets.delete(client);
      parked.delete(client);
    });
    if (!forwarding) {
      parked.add(client);
      return;
    }

    const upstream = createConnection({ host: '127.0.0.1', port: peer.port });
    sockets.add(upstream);
    upstream.once('error', () => {
      upstream.destroy();
      client.destroy();
    });
    upstream.once('close', () => {
      sockets.delete(upstream);
      client.destroy();
    });
    client.once('close', () => upstream.destroy());
    if (scanFence) {
      const frames = scanFence.requests();
      frames.once('error', () => { client.destroy(); upstream.destroy(); });
      client.once('close', () => frames.destroy());
      client.pipe(frames).pipe(upstream);
    } else {
      client.pipe(upstream);
    }
    upstream.pipe(client);
  });

  async function listen(port) {
    const ready = once(server, 'listening');
    server.listen(port, '127.0.0.1');
    await ready;
  }

  function disconnect() {
    forwarding = false;
    for (const socket of sockets) socket.destroy();
  }

  async function retireListener() {
    if (!server.listening) return;
    const retired = once(server, 'close');
    // Stop accepting first. A parked TCP connection would already be a new Gateway session.
    server.close();
    disconnect();
    await retired;
  }

  await listen(0);
  const port = server.address().port;
  const coordinates = { name: peer.name, port, physical_peer_port: peer.port };
  return {
    coordinates,
    scanFence,
    release() {
      scanFence?.open();
      forwarding = true;
      const discarded = parked.size;
      for (const client of parked) client.destroy();
      return { ...coordinates, retired_before_release: discarded };
    },
    disconnect,
    async suspend() {
      if (!server.listening) throw new Error('The Modbus relay is already suspended');
      await retireListener();
    },
    async resume() {
      if (server.listening) throw new Error('The Modbus relay is already listening');
      scanFence?.open();
      forwarding = true;
      await listen(port);
    },
    async close() {
      scanFence?.cancel(new Error('The fixture retired during an outstanding physical cut'));
      await retireListener();
    },
  };
}
